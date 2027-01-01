//! Whether a packet is arriving, as stock's `CustomSX1262::isReceiving` decides it
//! (`CustomSX1262.h:108-149`).

use amigo_radio::airtime::{preamble_symbols, symbol_time, time_on_air};
use amigo_radio::{Duration, Instant, LoraParams, MAX_FRAME};

use crate::regs::irq;

/// Flags of a packet whose header has been seen.
const PACKET_FLAGS: u16 = irq::PREAMBLE | irq::SYNC_WORD | irq::HEADER_VALID | irq::HEADER_ERROR;

/// How long the flags of a packet are believed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketLimits {
    /// From the first look at a preamble until a header must have come.
    pub preamble: Duration,
    /// From the first look at a header until the longest packet must have ended.
    pub payload: Duration,
}

impl PacketLimits {
    /// `RadioLibWrapper::calcMaxPacketMillis` (`RadioLibWrappers.cpp:247-263`), in whole
    /// milliseconds.
    pub fn new(lora: &LoraParams) -> Self {
        let sync_x4 = if matches!(lora.sf, 5 | 6) { 25 } else { 17 };
        let symbols_x4 = (u64::from(preamble_symbols(lora.sf)) + 8) * 4 + sync_x4;
        let preamble = symbols_x4 * symbol_time(lora).as_micros() / 4;
        let mut payload = time_on_air(lora, MAX_FRAME)
            .as_micros()
            .saturating_sub(preamble);
        // The other side may use the slowest coding rate.
        if (5..8).contains(&lora.cr) {
            payload = payload * 8 / u64::from(lora.cr);
        }
        Self {
            preamble: Duration::from_millis(preamble.div_ceil(1_000)),
            payload: Duration::from_millis(payload.div_ceil(1_000)),
        }
    }
}

/// Follows the preamble and header flags from one look to the next.
///
/// Time runs from the first look that sees a flag, not from the flag itself. A restart
/// of reception clears the flags but not this state. Stock does both.
#[derive(Clone, Copy, Debug)]
pub struct ActivityTracker {
    limits: PacketLimits,
    since: Option<Instant>,
    header_seen: bool,
}

impl ActivityTracker {
    pub const fn new() -> Self {
        Self {
            limits: PacketLimits {
                preamble: Duration::ZERO,
                payload: Duration::ZERO,
            },
            since: None,
            header_seen: false,
        }
    }

    pub fn set_limits(&mut self, limits: PacketLimits) {
        self.limits = limits;
    }

    /// Whether a packet is arriving, and which flags to clear in the chip.
    pub fn poll(&mut self, flags: u16, now: Instant) -> (bool, u16) {
        let header = flags & irq::HEADER_VALID != 0;
        if flags & irq::HEADER_ERROR != 0 {
            self.forget();
            return (false, PACKET_FLAGS);
        }
        if !header && self.header_seen {
            // Even with a new preamble. The next look sees that one.
            self.forget();
            return (false, 0);
        }
        if header {
            if !self.header_seen {
                self.header_seen = true;
                self.since = Some(now);
            }
            return self.believe_for(self.limits.payload, PACKET_FLAGS, now);
        }
        if flags & irq::PREAMBLE != 0 {
            return self.believe_for(self.limits.preamble, irq::PREAMBLE, now);
        }
        self.forget();
        (false, 0)
    }

    fn believe_for(&mut self, limit: Duration, flags: u16, now: Instant) -> (bool, u16) {
        let since = *self.since.get_or_insert(now);
        if now.since(since) > limit {
            self.forget();
            return (false, flags);
        }
        (true, 0)
    }

    fn forget(&mut self) {
        self.since = None;
        self.header_seen = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amigo_radio::Hertz;
    use amigo_stock::{Functions, PacketLimits as StockLimits, Version};
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    fn lora(bandwidth: Hertz, sf: u8, cr: u8) -> LoraParams {
        LoraParams { bandwidth, sf, cr }
    }

    fn millis(limits: PacketLimits) -> StockLimits {
        StockLimits {
            preamble_ms: limits.preamble.as_millis().try_into().unwrap(),
            payload_ms: limits.payload.as_millis().try_into().unwrap(),
        }
    }

    #[test]
    fn packet_limits_match_stock() {
        let mut stock = Functions::open(Version::Current).unwrap();
        for bandwidth in LoraParams::BANDWIDTHS {
            for sf in 5..=12 {
                for cr in 5..=8 {
                    let ours = PacketLimits::new(&lora(bandwidth, sf, cr));
                    let theirs = stock.packet_limits(bandwidth.0 as f32 / 1_000.0, sf, cr);
                    assert_eq!(millis(ours), theirs, "{bandwidth:?} SF{sf} CR{cr}");
                }
            }
        }
        let default = PacketLimits::new(&lora(Hertz(62_500), 8, 5));
        assert_eq!(
            (default.preamble.as_millis(), default.payload.as_millis()),
            (182, 2130)
        );
    }

    /// Flags as a chip has them, often kept from one step to the next, and times that
    /// often fall on a limit.
    #[test]
    fn activity_matches_stock() {
        let mut stock = Functions::open(Version::Current).unwrap();
        let relevant = [
            0,
            irq::PREAMBLE,
            irq::PREAMBLE | irq::HEADER_VALID,
            irq::HEADER_VALID,
            irq::PREAMBLE | irq::HEADER_ERROR,
            irq::HEADER_VALID | irq::HEADER_ERROR,
            irq::PREAMBLE | irq::HEADER_VALID | irq::RX_DONE,
        ];
        let flags = prop_oneof![
            4 => Just(None),
            6 => proptest::sample::select(relevant.to_vec()).prop_map(Some),
            1 => (0..0x400_u16).prop_map(Some),
        ];
        let step = prop_oneof![
            Just(Step::Millis(0)),
            Just(Step::Millis(1)),
            (0..400_u32).prop_map(Step::Millis),
            (-1..=1_i32).prop_map(Step::PreambleLimit),
            (-1..=1_i32).prop_map(Step::PayloadLimit),
        ];
        let runs = proptest::collection::vec((flags, step), 1..200);
        let settings = (0..10_usize, 5..=12_u8, 5..=8_u8);

        let mut runner = TestRunner::new(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::with_cases(2_000)
        });
        let stock = core::cell::RefCell::new(&mut stock);
        runner
            .run(&(settings, runs), |((bandwidth, sf, cr), steps)| {
                let stock = &mut **stock.borrow_mut();
                let limits = PacketLimits::new(&lora(LoraParams::BANDWIDTHS[bandwidth], sf, cr));
                let in_ms = millis(limits);
                stock.activity_start(in_ms);
                let mut ours = ActivityTracker::new();
                ours.set_limits(limits);

                // Stock takes the time 0 for "not started".
                let mut now_ms = 1_u32;
                let mut in_chip = 0;
                for (new_flags, step) in steps {
                    now_ms += match step {
                        Step::Millis(ms) => ms,
                        Step::PreambleLimit(d) => in_ms.preamble_ms.saturating_add_signed(d),
                        Step::PayloadLimit(d) => in_ms.payload_ms.saturating_add_signed(d),
                    };
                    in_chip = new_flags.unwrap_or(in_chip);
                    let now = Instant::from_micros(u64::from(now_ms) * 1_000);
                    let (busy, clear) = ours.poll(in_chip, now);
                    let (stock_busy, stock_cleared) = stock.activity(now_ms, in_chip);
                    prop_assert_eq!(
                        (busy, clear & in_chip),
                        (stock_busy, stock_cleared & in_chip)
                    );
                    in_chip &= !clear;
                }
                Ok(())
            })
            .unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Millis(u32),
        PreambleLimit(i32),
        PayloadLimit(i32),
    }

    #[test]
    fn never_clears_the_end_of_a_packet() {
        assert_eq!(PACKET_FLAGS, 0x003C);
        assert_eq!(PACKET_FLAGS & (irq::RX_DONE | irq::CRC_ERROR), 0);
    }
}
