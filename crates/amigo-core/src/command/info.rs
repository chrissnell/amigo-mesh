//! Commands that show how the node is.

use amigo_radio::{Dbm, RadioState};

use super::reply::Reply;
use crate::core::Ctx;
use crate::server;
use crate::types::Counters;

/// Whole dBm. What is not known is 0, as the answers have no other way to say so.
fn whole(power: Option<Dbm>) -> i16 {
    power.map_or(0, |Dbm(quarters)| quarters / 4)
}

pub(super) fn version(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let node = ctx.node;
    reply.push_args(format_args!(
        "{} (Build: {})",
        node.version, node.build_date
    ));
}

/// `CommonCLI.cpp:316-330`
pub(super) fn power(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let board = &ctx.health.board;
    let yes_no = |yes| if yes { "yes" } else { "no" };
    let known = |state: Option<bool>| state.map_or("n/a", yes_no);
    reply.push_args(format_args!(
        "batt:{} mV usb:{} solar_chg:{} ext:{} charger:{}",
        board.battery_millivolts.unwrap_or(0),
        known(board.usb),
        known(board.solar_charging),
        yes_no(board.external_power),
        yes_no(board.charging),
    ));
}

/// `StatsFormatHelper.h`, like the next two.
pub(super) fn core(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    reply.push_args(format_args!(
        r#"{{"battery_mv":{},"uptime_secs":{},"errors":{},"queue_len":{}}}"#,
        ctx.health.board.battery_millivolts.unwrap_or(0),
        ctx.now.as_micros() / 1_000_000,
        ctx.health.counters.errors,
        ctx.tx.queued(),
    ));
}

pub(super) fn radio(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let noise_floor = match ctx.health.radio {
        RadioState::Ready { noise_floor, .. } => noise_floor,
        _ => None,
    };
    let (snr, rssi) = ctx.health.last_signal.unzip();
    let counters = &ctx.health.counters;
    reply.push_args(format_args!(
        r#"{{"noise_floor":{},"last_rssi":{},"last_snr":{:.2},"tx_air_secs":{},"rx_air_secs":{}}}"#,
        whole(noise_floor),
        whole(rssi),
        snr.map_or(0.0, |snr| f32::from(snr.0) / 4.0),
        counters.tx_airtime.as_secs(),
        counters.rx_airtime.as_secs(),
    ));
}

pub(super) fn packets(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let Counters {
        received_flood,
        received_direct,
        sent_flood,
        sent_direct,
        damaged,
        ..
    } = ctx.health.counters;
    reply.push_args(format_args!(
        r#"{{"recv":{},"sent":{},"flood_tx":{sent_flood},"direct_tx":{sent_direct},"flood_rx":{received_flood},"direct_rx":{received_direct},"recv_errors":{damaged}}}"#,
        received_flood.saturating_add(received_direct),
        sent_flood.saturating_add(sent_direct),
    ));
}

/// `radio status`, which MeshCore does not have.
pub(super) fn radio_status(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let board = &ctx.health.board;
    reply.push_args(format_args!(
        "{}, faults {}, resets {}, forced sends {}",
        match ctx.health.radio {
            RadioState::Starting => "starting",
            RadioState::Ready { .. } => "ready",
            RadioState::Recovering => "recovering",
            RadioState::Failed => "failed",
        },
        board.radio_faults,
        board.radio_resets,
        ctx.health.counters.forced,
    ));
    if board.storage_fault {
        reply.push(", storage fault");
    }
}

/// `sensor get`
pub(super) fn sensor(ctx: &Ctx<'_, '_>, name: &str, reply: &mut Reply) {
    match server::sensor_setting(&ctx.m.server, name) {
        Some(value) => reply.push_args(format_args!("> {value}")),
        None => reply.push("null"),
    }
}

/// `sensor list`, from this number on (`CommonCLI.cpp:327-359`).
pub(super) fn sensors(ctx: &Ctx<'_, '_>, start: u32, reply: &mut Reply) {
    /// MeshCore's buffer, without the room for `... next:` and the 0 at the end.
    const ROOM: usize = 160 - 16 - 1;

    let settings = || (0_u32..).zip(server::sensor_settings(&ctx.m.server));
    let count = settings().count();
    if settings().all(|(number, _)| number < start) {
        return reply.push("no custom var");
    }
    reply.push_args(format_args!("{count} vars"));
    for (number, (name, value)) in settings().skip_while(|(number, _)| *number < start) {
        // With `=` and a line break. The first one always fits.
        let needed = name.len() + value.len() + 2;
        if reply.text().len() + 1 + needed > ROOM {
            return reply.push_args(format_args!("\n... next:{number}"));
        }
        reply.push_args(format_args!("\n{name}={value}"));
    }
}
