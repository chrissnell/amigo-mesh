//! A device on a battery that measures a distance, reports it to one node, and sleeps.
//!
//! Every reading is kept in flash until the receiver says that it has stored it. So none is lost
//! while a relay or the radio is away, or if the power fails.
//!
//! [`run`] is one cycle. The board measures again by starting after the sleep.

#![no_std]

use core::time::Duration;

use amigo_mesh::handle::{
    Either, Kv, Mesh, Outcome, Outgoing, Port, PublicKey, Reading, SettingError, SettingRequest,
    SleepPermit, StayAwake, select,
};
use amigo_outbox::{FullPolicy, Outbox, Record, Seq};
use embedded_hal_async::delay::DelayNs;
use embedded_storage_async::nor_flash::MultiwriteNorFlash;

/// For reports. Other applications must not use this port, see `docs/ports.md`.
pub const PORT: Port = Port(17);

/// The receiver answers a report with this, after it has stored it.
pub const STORED: &[u8] = &[0];

/// Of the format of a record. It is the first byte of a report, so that later versions can tell.
const VERSION: u8 = 0;
/// Version, number, time and distance.
pub const RECORD: usize = 13;
const RECORDS: usize = Outgoing::MAX_DATA / RECORD;

/// The channel in telemetry. An application has those from 2.
const DISTANCE: u8 = 2;
/// Key of the seconds between two readings, and the name that an admin uses for them.
const INTERVAL: &str = "interval";
const DEFAULT_INTERVAL: u32 = 900;
/// Time after a report for other nodes to send what they hold for this one.
const LISTEN: Duration = Duration::from_secs(30);

/// What measures. The board implements it.
pub trait Probe {
    /// The distance in millimetres, or `None` if there is no good reading.
    fn measure(&mut self) -> impl Future<Output = Option<u32>>;
}

/// Measures, reports, and returns when the board can sleep. If the node must stay awake, this
/// goes on measuring.
pub async fn run<P, D, F, L, const PAGES: usize, const BUFFER: usize>(
    mesh: Mesh,
    kv: Kv,
    outbox: &mut Outbox<F, L, PAGES, BUFFER>,
    mut probe: P,
    mut delay: D,
    receiver: PublicKey,
) -> Result<SleepPermit, SettingError>
where
    P: Probe,
    D: DelayNs,
    F: MultiwriteNorFlash,
    L: FullPolicy,
{
    let mut interval = load(kv).await;
    let mut setting = mesh.telemetry().setting(INTERVAL, interval)?;
    loop {
        if let Some(distance) = probe.measure().await {
            let metres = Reading::Distance(distance as f32 / 1000.0);
            let max_age = Duration::from_secs(u64::from(interval) * 2);
            // If one of these fails, the other still has the reading.
            let _ = mesh.telemetry().set(DISTANCE, metres, Some(max_age));
            let time = mesh.time().map(|time| time.0);
            let _ = outbox.push(time, &distance.to_le_bytes()).await;
        }
        report(mesh, outbox, receiver).await;

        loop {
            let sleep = Duration::from_secs(interval.into());
            match mesh.shutdown(sleep, LISTEN).await {
                Ok(permit) => return Ok(permit),
                Err(StayAwake::CommandWaits) => match setting.try_next() {
                    Some(request) => change(&mut interval, kv, request).await,
                    // It waits for another application on this device.
                    None => delay.delay_ms(1000).await,
                },
                Err(_) => break,
            }
        }
        let wait = delay.delay_ms(interval.saturating_mul(1000));
        if let Either::First(request) = select(setting.next(), wait).await {
            change(&mut interval, kv, request).await;
        }
    }
}

/// Sends everything that waits, and forgets what the receiver has stored. It stops at the first
/// failure: the rest waits for the next cycle.
async fn report<F: MultiwriteNorFlash, L: FullPolicy, const PAGES: usize, const BUFFER: usize>(
    mesh: Mesh,
    outbox: &mut Outbox<F, L, PAGES, BUFFER>,
    receiver: PublicKey,
) {
    let mut last = Seq::START;
    loop {
        let mut records = [[0; RECORD]; RECORDS];
        let mut count = 0;
        let mut buffer = [0; 16];
        for place in &mut records {
            let Ok(Some(record)) = outbox.next_after(last, &mut buffer).await else {
                break;
            };
            last = record.seq;
            *place = encode(&record);
            count += 1;
        }
        let Some(report) = records.get(..count).filter(|records| !records.is_empty()) else {
            return;
        };
        let message = Outgoing::data(receiver, PORT, report.as_flattened()).want_reply();
        match mesh.send_and_wait(message).await {
            Outcome::Replied(answer) if answer.bytes() == STORED => {
                if outbox.confirm_through(last).await.is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// The number lets the receiver notice a reading that it has already, because the answer to an
/// earlier report was lost. A time of 0 is unknown.
fn encode(record: &Record<'_>) -> [u8; RECORD] {
    let [n0, n1, n2, n3] = record.seq.0.to_le_bytes();
    let [t0, t1, t2, t3] = record.time.unwrap_or(0).to_le_bytes();
    let [d0, d1, d2, d3] = record.bytes.try_into().unwrap_or([0; 4]);
    [VERSION, n0, n1, n2, n3, t0, t1, t2, t3, d0, d1, d2, d3]
}

async fn load(kv: Kv) -> u32 {
    let mut buffer = [0; 4];
    match kv.get(INTERVAL, &mut buffer).await {
        Ok(Some(bytes)) => bytes
            .try_into()
            .map_or(DEFAULT_INTERVAL, u32::from_le_bytes),
        _ => DEFAULT_INTERVAL,
    }
}

/// An admin wants another interval: from 10 seconds to a day. One that cannot be saved is refused.
async fn change(interval: &mut u32, kv: Kv, request: SettingRequest<'_>) {
    let Ok(seconds @ 10..=86_400) = request.value().parse::<u32>() else {
        return request.refuse();
    };
    if kv.set(INTERVAL, &seconds.to_le_bytes()).await.is_err() {
        return request.refuse();
    }
    if request.accept().is_ok() {
        *interval = seconds;
    } else {
        // The admin was told that nothing has changed.
        let _ = kv.set(INTERVAL, &interval.to_le_bytes()).await;
    }
}
