//! When a packet is handled or sent, and which goes first.
//!
//! Nothing here reads a clock. Random numbers come from the caller.

use amigo_proto::{Packet, PayloadType};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Db, Duration, LoraParams};
use rand_chacha::rand_core::Rng;

use crate::airtime::whole;
use crate::settings::Settings;

// ---- Received floods ----

/// How well a packet was received, from 0 to 1 (`RadioLibWrappers.cpp:226-245`). `len` is that of
/// the whole frame.
#[allow(
    clippy::cast_possible_truncation,
    reason = "MeshCore keeps it with this precision, and the delay follows from it"
)]
pub fn score(snr: Db, sf: u8, len: usize) -> f32 {
    let threshold = match sf {
        7 => -7.5,
        8 => -10.0,
        9 => -12.5,
        10 => -15.0,
        11 => -17.5,
        12 => -20.0,
        _ => return 0.0,
    };
    let above = f64::from(snr.0) / 4.0 - threshold;
    if above < 0.0 {
        return 0.0;
    }
    let shorter_is_better = 1.0 - len as f64 / 256.0;
    (above / 10.0 * shorter_is_better).clamp(0.0, 1.0) as f32
}

/// How long a received flood waits before it is handled, so that the nodes that heard it well
/// relay it first (`simple_repeater/MyMesh.cpp:670-673`, `Dispatcher.cpp:243-253`).
///
/// `base` is [`Settings::rx_delay_base`], and `airtime` that of the whole frame. Zero means to
/// handle it now. Direct packets never wait.
pub fn rx_delay(base: f32, score: f32, airtime: Duration) -> Duration {
    const SHORTEST: u32 = 50;
    const LONGEST: u32 = 32_000;

    if base <= 0.0 {
        return Duration::ZERO;
    }
    let factor = libm::pow(base.into(), (0.85 - score).into()) - 1.0;
    let delay = whole(factor * airtime.as_millis() as f64);
    if delay < SHORTEST {
        return Duration::ZERO;
    }
    Duration::from_millis(delay.min(LONGEST).into())
}

// ---- Packets to relay ----

/// A random delay, of which only the range is known yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelayRange {
    /// In steps.
    most: u32,
    /// In milliseconds.
    step: u32,
}

impl DelayRange {
    /// The longest possible delay. The shortest is zero.
    pub fn longest(self) -> Duration {
        Duration::from_millis(self.most.into()) * self.step
    }

    /// Every step from zero to the longest is equally likely.
    pub fn pick(self, rng: &mut impl Rng) -> Duration {
        Duration::from_millis(up_to(self.most, rng).into()) * self.step
    }
}

/// The delay before a packet is relayed (`simple_repeater/MyMesh.cpp:675-682`).
///
/// A flood has our hash in its path already, and a trace our signal strength. Any other direct
/// packet still has our hash, as it was received.
pub fn relay_delay(packet: &Packet<'_>, lora: &LoraParams, settings: &Settings) -> DelayRange {
    let factor = if packet.route.is_flood() {
        settings.tx_delay_factor
    } else {
        settings.direct_tx_delay_factor
    };
    delay_range(packet, lora, factor, 1)
}

/// The delay before we answer a search for neighbours. It is four times that of a flood, because
/// all neighbours answer (`simple_repeater/MyMesh.cpp:950`).
pub fn discovery_delay(packet: &Packet<'_>, lora: &LoraParams, settings: &Settings) -> DelayRange {
    delay_range(packet, lora, settings.tx_delay_factor, 4)
}

fn delay_range(packet: &Packet<'_>, lora: &LoraParams, factor: f32, step: u32) -> DelayRange {
    // MeshCore leaves out the 4 bytes of the region codes.
    let len = 2 + packet.path.as_bytes().len() + packet.payload.len();
    let airtime = time_on_air(lora, len).as_millis();
    let delay = whole((airtime as f32 * factor).into());
    DelayRange {
        most: delay.saturating_mul(5),
        step,
    }
}

/// A whole number from 0 to `most`. Unlike a plain remainder, no number is more likely.
fn up_to(most: u32, rng: &mut impl Rng) -> u32 {
    let Some(count) = most.checked_add(1) else {
        return rng.next_u32();
    };
    let end = u32::MAX - u32::MAX % count;
    loop {
        let number = rng.next_u32();
        if number < end {
            return number % count;
        }
    }
}

// ---- Acknowledgements ----

/// Time between two copies of an acknowledgement (`Mesh.cpp:389`).
pub const ACK_GAP: Duration = Duration::from_millis(300);

/// The delay before the acknowledgement in a multipart packet is relayed. `delay` is that of a
/// direct packet, and `remaining` counts the copies that are still to come (`Mesh.cpp:373`).
pub fn multipart_ack_delay(delay: Duration, remaining: u8) -> Duration {
    delay + ACK_GAP * (u32::from(remaining) + 1)
}

/// The copies in which an acknowledgement is relayed: how many more follow each, and its delay.
/// `extra` of them are multipart packets, and the last is a plain one (`Mesh.cpp:379-402`).
pub fn ack_copies(extra: u8, delay: Duration) -> impl Iterator<Item = (u8, Duration)> {
    (0..=extra).map(move |n| (extra - n, delay + ACK_GAP * n.into()))
}

// ---- A busy channel ----

/// Send anyway when the channel has been busy for **longer** than this
/// (`Dispatcher.cpp:62-64,294`).
pub const BUSY_LIMIT: Duration = Duration::from_millis(4000);

/// Time until the next try when the channel is busy: 120, 240 or 360 ms (`Mesh.cpp:29-31`).
pub fn busy_retry(rng: &mut impl Rng) -> Duration {
    Duration::from_millis(120) * (up_to(2, rng) + 1)
}

// ---- Priorities. Lower goes first. ----

/// Of our own packet to the nodes in range (`Mesh.cpp:725,738`).
pub const ZERO_HOP_PRIORITY: u8 = 0;

/// Of a packet to relay, as it goes out. A flood counts the hops behind it, with ours
/// (`Mesh.cpp:64,106,354`).
pub fn relay_priority(packet: &Packet<'_>) -> u8 {
    if packet.route.is_flood() {
        // At most 63.
        return u8::try_from(packet.path.count()).unwrap_or(u8::MAX);
    }
    match packet.payload_type {
        PayloadType::Trace => 5,
        _ => 0,
    }
}

/// Of our own flood (`Mesh.cpp:654-661`).
pub const fn flood_priority(payload_type: PayloadType) -> u8 {
    match payload_type {
        PayloadType::Path => 2,
        PayloadType::Advert => 3,
        _ => 1,
    }
}

/// Of our own packet along a path, even an empty one (`Mesh.cpp:697-714`).
pub const fn direct_priority(payload_type: PayloadType) -> u8 {
    match payload_type {
        PayloadType::Trace => 5,
        PayloadType::Path => 1,
        _ => 0,
    }
}
