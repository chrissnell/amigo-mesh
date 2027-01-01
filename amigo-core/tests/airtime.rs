//! The budget, compared with a MeshCore repeater, and the legal limit.

use amigo_core::AirtimeSnapshot;
use amigo_core::airtime::{Budget, HourLog, Permit, legal_limit};
use amigo_core::settings::LegalLimit;
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Duration, Hertz, Instant, LoraParams, MAX_FRAME};
use amigo_stock::{Files, Functions, Program, Run, StockLib, StockNode, Version};
use proptest::prelude::*;

fn at(ms: u64) -> Instant {
    Instant::from_micros(ms * 1000)
}

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn lora(bandwidth: u32, sf: u8, cr: u8) -> LoraParams {
    LoraParams {
        bandwidth: Hertz(bandwidth),
        sf,
        cr,
    }
}

const USUAL: LoraParams = LoraParams {
    bandwidth: Hertz(62_500),
    sf: 8,
    cr: 5,
};

fn all_settings() -> impl Iterator<Item = LoraParams> {
    LoraParams::BANDWIDTHS.into_iter().flat_map(|bandwidth| {
        (5..=12).flat_map(move |sf| (5..=8).map(move |cr| LoraParams { bandwidth, sf, cr }))
    })
}

/// The function that everything here counts with. All lengths are compared in `amigo-radio`.
#[test]
fn airtime_matches_radiolib() {
    let stock = Functions::open(Version::Current).unwrap();
    for lora in all_settings() {
        let khz = lora.bandwidth.0 as f32 / 1000.0;
        let preamble = if lora.sf <= 8 { 32 } else { 16 };
        for len in [1, 2, 20, 100, 184, 254, 255] {
            assert_eq!(
                time_on_air(&lora, len).as_micros(),
                u64::from(stock.time_on_air_us(khz, lora.sf, lora.cr, preamble, len)),
                "{lora:?} {len}"
            );
        }
    }
}

// ---- The budget ----

/// A repeater that always has floods to relay, without delays of its own.
fn busy_repeater(lora: LoraParams, factor: &str) -> StockNode {
    let lib = StockLib::open(Version::Current, Program::Repeater).unwrap();
    let mut node = StockNode::boot(&lib, 1, Files::new()).unwrap();
    let khz = f64::from(lora.bandwidth.0) / 1000.0;
    let radio = format!("set radio 869.618,{khz},{},{}", lora.sf, lora.cr);
    for (n, line) in [&radio, factor, "set txdelay 0"].into_iter().enumerate() {
        node.serial_in(format!("{line}\r").as_bytes());
        for ms in 0..5 {
            assert_eq!(node.run(1 + n as u64 * 5 + ms), Run::Running);
        }
        let reply = String::from_utf8(node.serial_out()).unwrap();
        assert!(reply.contains("OK"), "{line}: {reply}");
    }
    let node = node.reboot().unwrap();
    let now = node.radio();
    assert_eq!((now.bw_khz, now.sf, now.cr), (khz as f32, lora.sf, lora.cr));
    node
}

/// When frames start, from MeshCore and by our budget.
fn starts(lora: LoraParams, command: &str, factor: f32, until: u64) -> [Vec<u64>; 2] {
    let mut node = busy_repeater(lora, command);
    let (mut theirs, mut ours) = (Vec::new(), Vec::new());
    let mut budget = Budget::full(factor, at(0));
    let mut next = 0;
    let mut sending: Option<(u64, u64)> = None;
    let (mut number, mut waiting) = (0_u32, 0);
    for now in 1..until {
        if let Some((start, end)) = sending
            && now == end
        {
            node.send_done();
            next = now + budget.spend(factor, ms(now - start), at(now)).as_millis();
            sending = None;
        }
        // Not at once: MeshCore fills its budget before it reads its settings, and cuts it to
        // them at the first refill.
        if now >= 200 && sending.is_none() && node.queue().waiting < 2 {
            number += 1;
            // A flood to a channel that it does not know.
            let mut frame = vec![0x15, 0x00];
            frame.extend(number.to_le_bytes().repeat(8));
            waiting += u32::from(node.receive(&frame, 8.0, -80.0, true));
        }
        assert_eq!(node.run(now), Run::Running);

        if sending.is_none() && waiting > 0 {
            let wait = budget.wait(factor, &lora, at(now));
            if wait != Duration::ZERO {
                next = now + wait.as_millis();
            } else if now > next {
                ours.push(now);
            }
        }
        if let Some(frame) = node.take_frame() {
            theirs.push(now);
            waiting = waiting.saturating_sub(1);
            sending = Some((now, now + time_on_air(&lora, frame.len()).as_millis()));
        }
        if ours != theirs {
            break;
        }
    }
    [theirs, ours]
}

/// `Dispatcher.cpp:25-53,86-106,275-288`. Until the budget is empty, and for a while after.
#[test]
fn budget_matches_stock() {
    for (lora, command, factor, until) in [
        (lora(62_500, 12, 8), "set af 9", 9.0, 2_000_000),
        (lora(62_500, 12, 8), "set dutycycle 1", 99.0, 4_000_000),
        // So fast that half a frame is less than the reserve of 100 ms.
        (lora(500_000, 5, 5), "set dutycycle 1", 99.0, 400_000),
    ] {
        let [theirs, ours] = starts(lora, command, factor, until);
        assert_eq!(theirs, ours, "{lora:?} {command}");
        let gaps = || theirs.windows(2).map(|pair| pair[1] - pair[0]);
        let waits = gaps()
            .filter(|gap| *gap > 5 * gaps().min().unwrap())
            .count();
        assert!(waits >= 5, "{lora:?} {command}: {waits} waits");
    }
}

/// The one difference from MeshCore, which is silent for good with these settings.
#[test]
fn full_budget_sends_where_stock_never_does() {
    let slow = lora(20_800, 12, 8);
    let [theirs, ours] = starts(slow, "set dutycycle 1", 99.0, 600_000);
    assert_eq!(theirs, [0; 0]);
    assert_eq!(ours.len(), 1, "then the two differ");
}

#[test]
fn full_budget_always_sends() {
    for factor in [0.0, 0.5, 1.0, 9.0, 33.3, 98.9, 99.0] {
        for lora in all_settings() {
            let mut budget = Budget::full(factor, at(0));
            assert_eq!(
                budget.wait(factor, &lora, at(0)),
                Duration::ZERO,
                "{factor} {lora:?}"
            );
            // And it gets there again, after it was empty.
            budget.spend(factor, Duration::from_secs(3600), at(0));
            let mut now = 0;
            loop {
                let wait = budget.wait(factor, &lora, at(now)).as_millis();
                if wait == 0 {
                    break;
                }
                now += wait;
                assert!(now <= 3_700_000, "{factor} {lora:?}");
            }
        }
    }
}

#[test]
fn budget_fraction_not_lost_when_polled_each_ms() {
    for (factor, expected) in [(9.0, 1_000), (99.0, 100), (1.0, 5_000)] {
        let mut budget = Budget::full(factor, at(0));
        budget.spend(factor, Duration::from_secs(3600), at(0));
        for now in 1..=10_000 {
            budget.refill(factor, at(now));
        }
        let left = budget.left().as_millis();
        assert!(
            (expected - 5..=expected).contains(&left),
            "{factor}: {left} ms"
        );
    }
}

#[test]
fn budget_blocks_below_half_max_frame() {
    let half = time_on_air(&USUAL, MAX_FRAME).as_millis() / 2;
    let mut budget = Budget::full(1.0, at(0));
    budget.spend(1.0, ms(1_800_000 - half), at(0));
    assert_eq!(budget.left(), ms(half));
    assert_eq!(budget.wait(1.0, &USUAL, at(0)), Duration::ZERO);

    budget.spend(1.0, ms(1), at(0));
    assert_eq!(budget.wait(1.0, &USUAL, at(0)), ms(2), "1 ms at half speed");
    assert_eq!(budget.wait(1.0, &USUAL, at(1)), ms(2), "too soon to count");
    assert_eq!(budget.wait(1.0, &USUAL, at(2)), Duration::ZERO);
}

#[test]
fn af_0_and_9() {
    // All of the time.
    let mut budget = Budget::full(0.0, at(0));
    assert_eq!(budget.left(), Duration::from_secs(3600));
    assert_eq!(budget.spend(0.0, ms(3_600_000), at(0)), ms(100));
    budget.refill(0.0, at(700));
    assert_eq!(budget.left(), ms(700));

    // A tenth.
    let mut budget = Budget::full(9.0, at(0));
    assert_eq!(budget.left(), Duration::from_secs(360));
    assert_eq!(budget.spend(9.0, ms(359_960), at(0)), ms(600));
    budget.refill(9.0, at(700));
    assert_eq!(budget.left(), ms(110));
    budget.refill(9.0, at(u64::from(u32::MAX) * 9));
    assert_eq!(budget.left(), Duration::from_secs(360), "never more");
}

#[test]
fn budget_goes_on_after_sleep() {
    let mut awake = Budget::full(9.0, at(0));
    awake.spend(9.0, ms(100_000), at(5));
    let (left, age) = (awake.left(), awake.age(at(12)));
    assert_eq!(age, ms(12), "5 ms were too short to count");
    // 12 ms before and 13 ms asleep make 2 ms.
    let woken = Budget::resume(9.0, left, age, ms(13), at(3));
    assert_eq!(woken.left(), left + ms(2));
    assert_eq!(woken.age(at(3)), Duration::ZERO);
    let long = Budget::resume(9.0, left, age, Duration::from_secs(1 << 40), at(3));
    assert_eq!(long.left(), Duration::from_secs(360));
}

// ---- The legal limit ----

fn auto(khz: u32, bandwidth: u32) -> Option<u16> {
    legal_limit(LegalLimit::Auto, Hertz(khz * 1000), Hertz(bandwidth))
}

#[test]
fn limits_by_frequency() {
    for (khz, bandwidth, expected) in [
        (433_650, 250_000, Some(100)),
        (862_500, 250_000, Some(1)),
        (864_000, 250_000, Some(1)),
        (867_500, 125_000, Some(10)),
        (868_100, 125_000, Some(10)),
        (868_300, 250_000, Some(10)),
        (868_950, 250_000, Some(1)),
        // MeshCore's defaults.
        (869_525, 250_000, Some(100)),
        (869_618, 62_500, Some(100)),
        (869_850, 250_000, Some(10)),
        (871_000, 250_000, Some(10)),
        (874_000, 250_000, Some(10)),
        (432_000, 62_500, None),
        (910_525, 62_500, None),
        (915_000, 500_000, None),
        (917_500, 250_000, None),
        (2_450_000, 500_000, None),
    ] {
        assert_eq!(auto(khz, bandwidth), expected, "{khz} {bandwidth}");
    }
}

#[test]
fn whole_signal_must_lie_in_the_band() {
    // 250 kHz fill the band from border to border.
    assert_eq!(auto(869_525, 250_000), Some(100));
    assert_eq!(auto(869_526, 250_000), Some(1));
    assert_eq!(auto(869_524, 250_000), Some(1));
    assert_eq!(auto(869_525, 500_000), Some(1));
    // Across two rows, and across the alarms in 868.6 to 868.7.
    assert_eq!(auto(868_000, 125_000), Some(1));
    assert_eq!(auto(868_650, 62_500), Some(1));
    // Partly outside of everything.
    assert_eq!(auto(433_050, 62_500), Some(100));
    assert_eq!(auto(862_000, 62_500), Some(1));
    assert_eq!(auto(870_000, 62_500), Some(1));
    assert_eq!(auto(874_400, 62_500), Some(10));
    // Beside a band, border to border.
    assert_eq!(auto(861_875, 250_000), None);
    assert_eq!(auto(874_525, 250_000), None);
}

#[test]
fn operator_has_the_last_word() {
    let limit = |setting| legal_limit(setting, Hertz(869_618_000), Hertz(62_500));
    assert_eq!(limit(LegalLimit::Auto), Some(100));
    assert_eq!(limit(LegalLimit::Off), None);
    assert_eq!(limit(LegalLimit::PerMille(25)), Some(25));
}

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;

/// The most time on air in any 60 minutes, in microseconds. Each item is a start and an end.
fn busiest_hour(sent: &[(u64, u64)]) -> u64 {
    let hour = HOUR * 1000;
    // The most is reached where a frame ends at the end of the hour.
    let ends = sent.iter().map(|(_, end)| *end);
    ends.map(|to| {
        let from = to.saturating_sub(hour);
        let inside = |(a, b): &(u64, u64)| (*b).min(to).saturating_sub((*a).max(from));
        sent.iter().map(inside).sum()
    })
    .max()
    .unwrap_or(0)
}

proptest! {
    /// Random traffic, as much as is let through, with sleep in between.
    #[test]
    fn hour_limit_never_exceeded(
        per_mille in prop::sample::select(vec![1_u16, 10, 100, 500]),
        begin in 0..HOUR,
        traffic in prop::collection::vec(
            (0..4 * MINUTE, 1_u64..20_000_000, prop::option::weighted(0.1, 0..3 * HOUR), any::<bool>()),
            1..150,
        ),
    ) {
        let mut now = at(begin);
        let mut log = HourLog::new(now);
        let mut sent = Vec::new();
        for (pause, airtime, sleep, known) in traffic {
            now += ms(pause);
            let airtime = Duration::from_micros(airtime);
            if let Some(sleep) = sleep {
                let age = log.minute_age(now);
                let snapshot = log.snapshot(now);
                now += ms(sleep);
                log = HourLog::resume(&snapshot, known.then_some(ms(sleep) + age), now);
            }
            match log.check(per_mille, airtime, now) {
                Permit::Never => {
                    prop_assert!(airtime.as_micros() + 4_000 > u64::from(per_mille) * 3_600_000);
                    continue;
                }
                Permit::At(time) => {
                    let before = time - Duration::from_micros(1);
                    prop_assert!(time > now);
                    prop_assert!(time.since(now) <= ms(61 * MINUTE));
                    prop_assert!(log.check(per_mille, airtime, before) != Permit::Now);
                    now = time;
                    prop_assert_eq!(log.check(per_mille, airtime, now), Permit::Now);
                }
                Permit::Now => {}
            }
            let start = now;
            now += airtime;
            log.record(airtime, now);
            sent.push((start.as_micros(), now.as_micros()));
        }
        prop_assert!(busiest_hour(&sent) <= u64::from(per_mille) * 3_600_000);
    }
}

#[test]
fn hour_is_forgotten_after_61_minutes() {
    let start = 1_234;
    let mut log = HourLog::new(at(start));
    log.record(ms(3_600), at(start + 30_000));
    let permit = |log: &mut HourLog, now| log.check(1, ms(4), at(now));
    let free = start + 61 * MINUTE;
    assert_eq!(permit(&mut log, start + 30_000), Permit::At(at(free)));
    assert_eq!(permit(&mut log, free - 1), Permit::At(at(free)));
    assert_eq!(permit(&mut log, free), Permit::Now);
}

#[test]
fn limit_is_used_in_full() {
    let mut log = HourLog::new(at(0));
    assert_eq!(log.check(10, ms(36_000), at(0)), Permit::Now);
    assert_eq!(log.check(10, ms(36_004), at(0)), Permit::Never);
    log.record(ms(20_000), at(0));
    assert_eq!(log.check(10, ms(16_000), at(0)), Permit::Now);
    assert!(matches!(log.check(10, ms(16_004), at(0)), Permit::At(_)));
    // Short frames are rounded up.
    assert!(matches!(
        log.check(10, Duration::from_micros(16_000_001), at(0)),
        Permit::At(_)
    ));
}

#[test]
fn hour_limit_survives_sleep() {
    let mut log = HourLog::new(at(0));
    log.record(ms(3_600), at(10 * MINUTE));
    let snapshot = log.snapshot(at(20 * MINUTE));

    // Awake again after 50 minutes, with a clock that starts at 0.
    let mut woken = HourLog::resume(&snapshot, Some(ms(50 * MINUTE)), at(0));
    assert_eq!(woken.check(1, ms(4), at(0)), Permit::At(at(MINUTE)));
    assert_eq!(woken.check(1, ms(4), at(MINUTE)), Permit::Now);
    let mut later = HourLog::resume(&snapshot, Some(ms(51 * MINUTE)), at(0));
    assert_eq!(later.check(1, ms(4), at(0)), Permit::Now);
}

#[test]
fn short_sleeps_add_up_with_the_minute_age() {
    let mut log = HourLog::new(at(0));
    log.record(ms(3_600), at(0));
    // 10 s awake and 30 s asleep, for 60 minutes and 40 s.
    for _ in 0..91 {
        let age = log.minute_age(at(10_000));
        let snapshot = log.snapshot(at(10_000));
        log = HourLog::resume(&snapshot, Some(age + ms(30_000)), at(0));
    }
    assert_eq!(log.check(1, ms(4), at(0)), Permit::At(at(20_000)));
    assert_eq!(log.check(1, ms(4), at(20_000)), Permit::Now);
}

#[test]
fn unknown_sleep_frees_nothing() {
    let mut log = HourLog::new(at(0));
    log.record(ms(3_600), at(0));
    let snapshot = log.snapshot(at(59 * MINUTE));
    let mut woken = HourLog::resume(&snapshot, None, at(0));
    assert_eq!(woken.snapshot(at(0)), snapshot);
    assert_eq!(woken.check(1, ms(4), at(0)), Permit::At(at(2 * MINUTE)));
}

/// Memory that survived a restart can hold anything.
#[test]
fn any_snapshot_can_be_loaded() {
    let broken = AirtimeSnapshot {
        bins: [u16::MAX; AirtimeSnapshot::BINS],
        position: u16::MAX,
    };
    let mut log = HourLog::resume(&broken, Some(ms(MINUTE)), at(0));
    log.record(ms(1), at(0));
    assert!(matches!(log.check(1000, ms(4), at(0)), Permit::At(_)));
    assert_eq!(log.check(1000, ms(4), at(61 * MINUTE)), Permit::Now);
}
