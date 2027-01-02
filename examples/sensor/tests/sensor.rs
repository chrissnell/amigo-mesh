//! The sensor on a computer, with a fake mesh and a flash in memory.

use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use amigo_flash_mock::MockFlash;
use amigo_mesh::fake::{FakeDelay, FakeKv, FakeMesh, Sent, reply};
use amigo_mesh::handle::{
    FailReason, KvError, NodeType, Outcome, PublicKey, Radio, Reading, ReadingKind,
};
use amigo_outbox::{Outbox, ThinOlder};
use sensor::{PORT, Probe, RECORD, STORED, run};

const RECEIVER: PublicKey = PublicKey([0x33; 32]);
const LISTEN: Duration = Duration::from_secs(30);
const PAGES: u32 = 4;
const FLASH: u32 = PAGES * 4096;

type Flash = Outbox<MockFlash, ThinOlder, { PAGES as usize }, 64>;

/// Measures 1000, 1001 and so on.
struct Distance(u32);

impl Probe for &mut Distance {
    async fn measure(&mut self) -> Option<u32> {
        self.0 += 1;
        Some(self.0 - 1)
    }
}

/// What outlasts a restart, and the mesh.
struct Device {
    fake: FakeMesh,
    flash: FakeKv,
    outbox: Option<Flash>,
    distance: Distance,
    delay: FakeDelay,
}

impl Device {
    fn new() -> Self {
        let mut device = Self {
            fake: FakeMesh::new(),
            flash: FakeKv::new(),
            outbox: None,
            distance: Distance(1000),
            delay: FakeDelay::new(),
        };
        device.fake.add_contact(RECEIVER, "Base", NodeType::CHAT);
        device.fake.set_time(Some(1_800_000_000));
        device.open(MockFlash::new(FLASH as usize, 1));
        device
    }

    fn open(&mut self, flash: MockFlash) {
        let outbox = Outbox::open(flash, 0..FLASH, ThinOlder::new());
        let Poll::Ready(outbox) = self.fake.run(pin!(outbox)) else {
            panic!("the flash in memory never waits");
        };
        self.outbox = Some(outbox.unwrap());
    }

    /// Everything that is not in flash is gone.
    fn restart(mut self) -> Self {
        self.fake = self.fake.restart();
        let flash = self.outbox.take().unwrap().close();
        self.open(flash);
        self
    }

    fn waiting(&self) -> u32 {
        self.outbox.as_ref().unwrap().stats().waiting
    }

    /// One cycle. `receiver` says what becomes of each report. Returns the time of sleep.
    fn cycle(&mut self, mut receiver: impl FnMut(&Sent) -> Outcome) -> Duration {
        let (mut sleep, [mesh]) = self.fake.split();
        let mut app = pin!(run(
            mesh,
            self.flash.handle("sensor"),
            self.outbox.as_mut().unwrap(),
            &mut self.distance,
            self.delay.clone(),
            RECEIVER,
        ));
        let mut shutdown = pin!(sleep.shutdown(LISTEN, None));
        loop {
            assert!(self.fake.run(app.as_mut()).is_pending());
            if let Poll::Ready(permit) = self.fake.run(shutdown.as_mut()) {
                return permit.unwrap().wake_after().unwrap();
            }
            let sent = self.fake.take_sent();
            assert_eq!(sent.len(), 1, "the sensor waits for something else");
            self.fake.end(sent[0].id, receiver(&sent[0]));
        }
    }
}

/// The distances in a report.
fn distances(sent: &Sent) -> Vec<u32> {
    assert_eq!((sent.port, sent.wants_reply), (Some(PORT), true));
    distances_of(&sent.bytes)
}

fn distances_of(bytes: &[u8]) -> Vec<u32> {
    let (records, rest) = bytes.as_chunks::<RECORD>();
    assert!(rest.is_empty());
    records
        .iter()
        .map(|record| u32::from_le_bytes(record[9..].try_into().unwrap()))
        .collect()
}

#[test]
fn main_path() {
    let mut device = Device::new();
    let mut reports = Vec::new();
    let sleep = device.cycle(|sent| {
        reports.push(distances(sent));
        reply(STORED)
    });
    assert_eq!(sleep, Duration::from_secs(900));
    assert_eq!(reports, [[1000]]);
    assert_eq!(device.waiting(), 0);
    let reading = device.fake.reading(2, ReadingKind::Distance);
    assert_eq!(reading, Some(Reading::Distance(1.0)));
}

#[test]
fn reading_is_kept_until_the_receiver_has_stored_it() {
    let mut device = Device::new();
    // A busy receiver, a lost report, and an answer that is not the right one.
    for outcome in [
        Outcome::Failed(FailReason::Busy),
        Outcome::Failed(FailReason::NoAck),
        Outcome::Delivered,
        reply(&[1]),
    ] {
        device.cycle(|_| outcome.clone());
        device = device.restart();
    }
    assert_eq!(device.waiting(), 4);
    let mut reports = Vec::new();
    let receiver = |sent: &Sent| {
        reports.push(distances(sent));
        reply(STORED)
    };
    device.cycle(receiver);
    assert_eq!(reports, [[1000, 1001, 1002, 1003, 1004]]);
    assert_eq!(device.waiting(), 0);
}

#[test]
fn radio_failed() {
    let mut device = Device::new();
    device.fake.set_radio(Radio::Failed);
    for _ in 0..20 {
        device.cycle(|_| unreachable!("nothing is sent"));
        device = device.restart();
    }
    assert_eq!(device.waiting(), 20);
    device.fake.set_radio(Radio::Ready);
    let mut reports = Vec::new();
    let receiver = |sent: &Sent| {
        reports.push(distances(sent).len());
        reply(STORED)
    };
    device.cycle(receiver);
    assert_eq!(reports, [12, 9]);
}

#[test]
fn full_queue() {
    let mut device = Device::new();
    device.fake.set_queue_full(true);
    device.cycle(|_| unreachable!("nothing is sent"));
    assert_eq!(device.waiting(), 1);
}

/// The receiver has stored the report, and the power fails before its answer comes.
#[test]
fn restart_in_the_middle_of_a_send() {
    let mut device = Device::new();
    let first = {
        let mut app = pin!(run(
            device.fake.mesh(),
            device.flash.handle("sensor"),
            device.outbox.as_mut().unwrap(),
            &mut device.distance,
            device.delay.clone(),
            RECEIVER,
        ));
        assert!(device.fake.run(app.as_mut()).is_pending());
        device.fake.take_sent().remove(0).bytes
    };
    let mut device = device.restart();
    let mut second = Vec::new();
    let receiver = |sent: &Sent| {
        second.clone_from(&sent.bytes);
        reply(STORED)
    };
    device.cycle(receiver);
    // The same number again, so that the receiver can drop it.
    assert_eq!(second[..RECORD], first);
    assert_eq!(distances_of(&second), [1000, 1001]);
}

#[test]
fn admin_changes_the_interval_before_sleep() {
    let mut device = Device::new();
    {
        let (mut sleep, [mesh]) = device.fake.split();
        let mut app = pin!(run(
            mesh,
            device.flash.handle("sensor"),
            device.outbox.as_mut().unwrap(),
            &mut device.distance,
            device.delay.clone(),
            RECEIVER,
        ));
        let mut shutdown = pin!(sleep.shutdown(LISTEN, None));
        let fake = &mut device.fake;
        assert!(fake.run(app.as_mut()).is_pending());
        let sent = fake.take_sent();
        fake.end(sent[0].id, reply(STORED));
        assert!(fake.run(app.as_mut()).is_pending());

        assert_eq!(fake.setting("interval"), Some("900"));
        for (value, accepted) in [("never", false), ("5", false), ("60", true)] {
            assert!(fake.request_setting("interval", value));
            assert!(fake.run(app.as_mut()).is_pending());
            assert_eq!(fake.take_setting_answer("interval"), Some(accepted));
        }
        device.flash.set_fault(Some(KvError::Flash));
        assert!(fake.request_setting("interval", "70"));
        assert!(fake.run(app.as_mut()).is_pending());
        assert_eq!(fake.take_setting_answer("interval"), Some(false));
        device.flash.set_fault(None);

        // Saving takes longer than the admin waits.
        device.flash.hold();
        assert!(fake.request_setting("interval", "80"));
        assert!(fake.run(app.as_mut()).is_pending());
        fake.end_setting_time();
        // The old value must be saved again before the node can sleep.
        assert!(fake.run(shutdown.as_mut()).is_pending());
        device.flash.release();
        assert!(fake.run(app.as_mut()).is_pending());
        assert_eq!(fake.setting("interval"), Some("60"));

        let Poll::Ready(permit) = fake.run(shutdown) else {
            panic!("it does not sleep");
        };
        let sleep = permit.unwrap().wake_after();
        assert_eq!(sleep, Some(Duration::from_secs(60)));
    }
    let mut device = device.restart();
    let sleep = device.cycle(|_| reply(STORED));
    assert_eq!(sleep, Duration::from_secs(60));
}

/// Another application on the same device never agrees.
#[test]
fn goes_on_measuring_while_the_node_stays_awake() {
    let mut device = Device::new();
    let (mut sleep, [mesh, _other]) = device.fake.split();
    let mut app = pin!(run(
        mesh,
        device.flash.handle("sensor"),
        device.outbox.as_mut().unwrap(),
        &mut device.distance,
        device.delay.clone(),
        RECEIVER,
    ));
    let mut shutdown = pin!(sleep.shutdown(LISTEN, None));
    for distance in 1000..1003 {
        assert!(device.fake.run(app.as_mut()).is_pending());
        let sent = device.fake.take_sent();
        assert_eq!(distances(&sent[0]), [distance]);
        device.fake.end(sent[0].id, reply(STORED));
        assert!(device.fake.run(app.as_mut()).is_pending());
        assert_eq!(device.delay.waiting(), Some(Duration::from_secs(900)));
        assert!(device.fake.run(shutdown.as_mut()).is_pending());
        device.delay.elapse();
    }
}
