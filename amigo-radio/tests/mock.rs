//! The scripted radio: its own rules, and every fault its users must handle.
#![cfg(feature = "mock")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::{
    Arrival, Call, CallKind, Cure, FrontEndCall, ManualClock, MockControl, MockError, MockFrontEnd,
    MockRadio,
};
use amigo_radio::{
    Access, Clock, Db, Dbm, DelayNs, Duration, Frame, FrontEnd, FrontEndMode, Hertz, Instant,
    LoraParams, Radio, RadioConfig, RadioEvent, TxStart, Verdict,
};

const LORA: LoraParams = LoraParams {
    bandwidth: Hertz(62_500),
    sf: 8,
    cr: 5,
};
const CONFIG: RadioConfig = RadioConfig {
    frequency: Hertz(869_618_000),
    lora: LORA,
    power: Dbm::from_whole(22),
    cad: false,
    int_thresh: 0,
    rx_boosted: true,
    fem_rx_gain: true,
    recalibrate_every: None,
};
const STARTED: TxStart = TxStart::Started {
    airtime: Duration::from_micros(304_128),
};

fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

/// Runs a call to its end. It must not need time to pass.
fn run<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    for _ in 0..3 {
        if let Poll::Ready(output) = poll(future.as_mut()) {
            return output;
        }
    }
    panic!("the call needs time to pass");
}

fn has_work(radio: &mut MockRadio) -> bool {
    poll(pin!(radio.wait())).is_ready()
}

fn service(radio: &mut MockRadio) -> Result<RadioEvent, MockError> {
    run(radio.service(&mut Frame::new()))
}

fn verdict(radio: &mut MockRadio) -> Verdict {
    run(radio.check()).unwrap().verdict
}

fn frame(bytes: &[u8]) -> Arrival {
    Arrival::Frame(Frame::from_bytes(bytes, Db(-30), Dbm(-481)).unwrap())
}

fn receiving() -> (MockRadio, MockControl, ManualClock) {
    let clock = ManualClock::new(Instant::from_micros(0));
    let (mut radio, control) = MockRadio::new(&clock);
    run(radio.configure(&CONFIG)).unwrap();
    (radio, control, clock)
}

// ---- The radio itself ----

#[test]
fn mock_wait_can_be_dropped() {
    let (mut radio, control, _) = receiving();
    for _ in 0..3 {
        assert!(!has_work(&mut radio));
    }
    control.play(frame(b"kept"));
    for _ in 0..3 {
        assert!(
            has_work(&mut radio),
            "dropping `wait` must not lose the event"
        );
    }
    let mut buf = Frame::new();
    let airtime = time_on_air(&LORA, 4);
    assert_eq!(
        run(radio.service(&mut buf)),
        Ok(RadioEvent::Received { airtime })
    );
    assert_eq!(
        (buf.bytes(), buf.snr, buf.rssi),
        (&b"kept"[..], Db(-30), Dbm(-481))
    );
    assert!(!has_work(&mut radio));
    assert_eq!(control.cancelled(), 0);
}

#[test]
fn mock_counts_cancelled_calls() {
    let (mut radio, control, _) = receiving();
    control.allow_cancelled_calls();
    let mut buf = Frame::new();
    assert!(poll(pin!(radio.service(&mut buf))).is_pending());
    assert!(poll(pin!(radio.configure(&CONFIG))).is_pending());
    assert!(poll(pin!(radio.transmit(b"x", Access::Force))).is_pending());
    assert!(poll(pin!(radio.arriving())).is_pending());
    assert!(poll(pin!(radio.check())).is_pending());
    assert!(poll(pin!(radio.recalibrate())).is_pending());
    assert!(poll(pin!(radio.reset())).is_pending());
    assert!(poll(pin!(radio.sleep())).is_pending());
    assert_eq!(control.cancelled(), 8);

    // A future that never ran has done nothing.
    drop(radio.reset());
    assert_eq!(control.cancelled(), 8);
    assert_eq!(
        verdict(&mut radio),
        Verdict::NotReceiving,
        "a cut transfer stops the radio"
    );
}

#[test]
#[should_panic(expected = "Check was dropped before it had finished")]
fn cancelled_call_panics() {
    let (mut radio, _control, _) = receiving();
    let _ = poll(pin!(radio.check()));
}

#[test]
fn wait_is_woken_by_an_arrival_and_by_the_clock() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    struct Count(AtomicU32);
    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let count = Arc::new(Count(AtomicU32::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    let (mut radio, control, clock) = receiving();
    let mut wait = pin!(radio.wait());

    assert!(
        wait.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    clock.advance(Duration::from_micros(1));
    assert_eq!(count.0.load(Ordering::Relaxed), 1);

    assert!(
        wait.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    control.play(frame(b"x"));
    assert_eq!(count.0.load(Ordering::Relaxed), 2);
    assert!(
        wait.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_ready()
    );
}

#[test]
fn arrivals_come_in_order_of_time() {
    let (mut radio, control, clock) = receiving();
    let at = |us| Instant::from_micros(us);
    control.play_at(at(20), Arrival::Damaged { len: 9 });
    control.play_at(at(10), Arrival::Nothing);
    assert!(!has_work(&mut radio));
    clock.advance(Duration::from_micros(10));
    assert!(has_work(&mut radio));
    assert_eq!(service(&mut radio), Ok(RadioEvent::Idle));
    assert!(!has_work(&mut radio));
    clock.advance(Duration::from_micros(10));
    let airtime = time_on_air(&LORA, 9);
    assert_eq!(service(&mut radio), Ok(RadioEvent::Damaged { airtime }));
}

#[test]
fn unread_frames_are_destroyed_and_counted() {
    let (mut radio, control, clock) = receiving();
    control.play(frame(b"1"));
    run(radio.recalibrate()).unwrap();
    assert_eq!(control.frames_lost(), 0);
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(control.frames_lost(), 1);

    control.play(frame(b"2"));
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    control.play(frame(b"sent while transmitting"));
    clock.advance(Duration::from_micros(304_128));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxDone));
    assert_eq!(control.frames_lost(), 3);

    run(radio.sleep()).unwrap();
    control.play(frame(b"4"));
    assert!(!has_work(&mut radio));
    assert_eq!(control.frames_lost(), 4);
}

#[test]
fn power_is_limited_and_shown() {
    let (mut radio, _, _) = receiving();
    let mut applied = |power| {
        run(radio.configure(&RadioConfig { power, ..CONFIG }))
            .unwrap()
            .power
    };
    assert_eq!(applied(Dbm::from_whole(30)), Dbm::from_whole(22));
    assert_eq!(applied(Dbm::from_whole(-30)), Dbm::from_whole(-9));
    assert_eq!(applied(Dbm(41)), Dbm(41));
}

#[test]
fn bad_settings_stop_the_radio_until_reset() {
    let (mut radio, control, _) = receiving();
    let lora = LoraParams {
        bandwidth: Hertz(100_000),
        ..LORA
    };
    let bad = RadioConfig { lora, ..CONFIG };
    assert_eq!(run(radio.configure(&bad)), Err(MockError::BadSettings));
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    assert_eq!(
        run(radio.transmit(b"x", Access::Force)),
        Err(MockError::NotReceiving)
    );

    // The reset brings back the last settings that worked.
    run(radio.reset()).unwrap();
    control.play(frame(b"x"));
    let airtime = time_on_air(&LORA, 1);
    assert_eq!(service(&mut radio), Ok(RadioEvent::Received { airtime }));
}

#[test]
fn delay_moves_the_clock() {
    let mut clock = ManualClock::new(Instant::from_micros(5));
    run(clock.delay_ms(2));
    run(clock.delay_ns(1));
    assert_eq!(clock.now(), Instant::from_micros(2_006));
}

#[test]
fn halves_can_move_between_threads() {
    fn is_send<T: Send>() {}
    is_send::<MockRadio>();
    is_send::<MockControl>();
}

// ---- A packet that is arriving ----

const HALF: Duration = Duration::from_millis(100);

fn arriving(radio: &mut MockRadio) -> Result<bool, MockError> {
    run(radio.arriving())
}

#[test]
fn arriving_from_begin_to_end_and_consumes_nothing() {
    let (mut radio, control, clock) = receiving();
    assert_eq!(arriving(&mut radio), Ok(false));
    control.play_for(HALF * 2, frame(b"whole"));
    for _ in 0..2 {
        assert_eq!(arriving(&mut radio), Ok(true));
        assert!(!has_work(&mut radio), "it has not ended");
        assert_eq!(service(&mut radio), Ok(RadioEvent::Idle));
        run(radio.recalibrate()).unwrap();
        assert_eq!(verdict(&mut radio), Verdict::Ok);
        clock.advance(HALF);
    }
    for _ in 0..2 {
        assert_eq!(arriving(&mut radio), Ok(false), "it has ended");
        assert!(has_work(&mut radio));
    }

    // One packet waits to be read while the next arrives.
    control.play_for(HALF, Arrival::Damaged { len: 9 });
    assert_eq!(arriving(&mut radio), Ok(true));
    let mut buf = Frame::new();
    let airtime = time_on_air(&LORA, 5);
    assert_eq!(
        run(radio.service(&mut buf)),
        Ok(RadioEvent::Received { airtime })
    );
    assert_eq!(buf.bytes(), b"whole");
    assert_eq!(arriving(&mut radio), Ok(true));
    clock.advance(HALF);
    let airtime = time_on_air(&LORA, 9);
    assert_eq!(service(&mut radio), Ok(RadioEvent::Damaged { airtime }));
    assert_eq!(control.frames_lost(), 0);
}

#[test]
fn arriving_packet_makes_the_channel_busy() {
    let (mut radio, control, clock) = receiving();
    control.play_for(HALF, frame(b"x"));
    assert_eq!(
        run(radio.transmit(&[0; 20], Access::IfClear)),
        Ok(TxStart::Busy)
    );
    assert_eq!(control.frames_lost(), 0);
    assert_eq!(run(radio.transmit(&[0; 20], Access::Force)), Ok(STARTED));
    assert_eq!(control.frames_lost(), 1);
    clock.advance(Duration::from_secs(1));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxDone));
    assert!(!has_work(&mut radio));
}

#[test]
fn busy_channel_is_not_an_arriving_packet() {
    let (mut radio, control, _) = receiving();
    control.busy_for(HALF);
    assert_eq!(arriving(&mut radio), Ok(false));
}

#[test]
fn nothing_arrives_unless_receiving() {
    let clock = ManualClock::new(Instant::from_micros(0));
    let (mut radio, control) = MockRadio::new(&clock);
    let long = Duration::from_secs(60);
    control.play_for(long, frame(b"not configured"));
    assert_eq!(arriving(&mut radio), Ok(false));
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(arriving(&mut radio), Ok(false), "its beginning was missed");

    run(radio.transmit(&[0; 20], Access::Force)).unwrap();
    control.play_for(long, frame(b"while sending"));
    assert_eq!(arriving(&mut radio), Ok(false));
    clock.advance(Duration::from_secs(1));
    assert_eq!(arriving(&mut radio), Ok(false));
    assert_eq!(
        service(&mut radio),
        Ok(RadioEvent::TxDone),
        "the result is still there"
    );
    assert_eq!(arriving(&mut radio), Ok(false));

    run(radio.sleep()).unwrap();
    control.play_for(long, frame(b"asleep"));
    assert_eq!(arriving(&mut radio), Ok(false));

    control.fail_next(CallKind::Configure);
    run(radio.configure(&CONFIG)).unwrap_err();
    control.play_for(long, frame(b"stopped by an error"));
    assert_eq!(arriving(&mut radio), Ok(false));
    clock.advance(long);
    assert_eq!(control.frames_lost(), 4);
}

#[test]
fn what_stops_reception_destroys_an_arriving_packet() {
    let (mut radio, control, clock) = receiving();
    control.play_for(HALF, frame(b"1"));
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(
        (arriving(&mut radio), control.frames_lost()),
        (Ok(false), 1)
    );
    control.play_for(HALF, frame(b"2"));
    run(radio.reset()).unwrap();
    assert_eq!(
        (arriving(&mut radio), control.frames_lost()),
        (Ok(false), 2)
    );
    control.play_for(HALF, frame(b"3"));
    control.deaf();
    assert_eq!(
        (arriving(&mut radio), control.frames_lost()),
        (Ok(false), 3)
    );
    control.heal();
    clock.advance(HALF);
    assert!(!has_work(&mut radio));
    assert_eq!(control.frames_lost(), 3);
}

#[test]
fn arriving_can_fail_without_harm() {
    let (mut radio, control, clock) = receiving();
    control.play_for(HALF, frame(b"x"));
    control.fail_next(CallKind::Arriving);
    assert_eq!(arriving(&mut radio), Err(MockError::Injected));
    assert_eq!(arriving(&mut radio), Ok(true));
    clock.advance(HALF);
    assert!(has_work(&mut radio));

    control.dead_until_reset(1);
    assert_eq!(arriving(&mut radio), Err(MockError::NoAnswer));
    assert_eq!(control.calls().last().unwrap().1, Call::Arriving);
}

// ---- The front end ----

#[test]
fn receive_amplifier_is_switched_and_kept_through_modes() {
    let gain = Db::from_whole(17);
    let mut front_end = MockFrontEnd::new(Db::from_whole(12), Some(gain));
    let seen = front_end.clone();
    assert_eq!(front_end.receive_gain(), Db(0));
    assert_eq!(front_end.set_receive_gain(true), Some(true));
    run(front_end.set_mode(FrontEndMode::Transmit));
    assert_eq!(seen.mode(), FrontEndMode::Transmit);
    run(front_end.set_mode(FrontEndMode::Receive));
    assert_eq!(front_end.receive_gain(), gain);
    assert_eq!(front_end.set_receive_gain(false), Some(false));
    assert_eq!(front_end.receive_gain(), Db(0));
    assert_eq!(
        front_end.chip_power(Dbm::from_whole(30)),
        Dbm::from_whole(10)
    );
    assert_eq!(
        seen.take_calls(),
        [
            FrontEndCall::SetReceiveGain(true),
            FrontEndCall::SetMode(FrontEndMode::Transmit),
            FrontEndCall::SetMode(FrontEndMode::Receive),
            FrontEndCall::SetReceiveGain(false),
        ]
    );
    assert!(seen.calls().is_empty());
}

#[test]
fn board_without_a_receive_amplifier() {
    let mut front_end = MockFrontEnd::new(Db(0), None);
    assert_eq!(front_end.set_receive_gain(true), None);
    assert_eq!(front_end.receive_gain(), Db(0));

    let (mut radio, control, _) = receiving();
    assert_eq!(
        run(radio.configure(&CONFIG)).unwrap().fem_rx_gain,
        Some(true)
    );
    control.no_receive_amplifier();
    assert_eq!(run(radio.configure(&CONFIG)).unwrap().fem_rx_gain, None);
}

// ---- One result for each transmission ----

#[test]
fn tx_done_when_its_airtime_is_over() {
    let (mut radio, control, clock) = receiving();
    assert_eq!(run(radio.transmit(&[7; 20], Access::IfClear)), Ok(STARTED));
    clock.advance(Duration::from_micros(304_127));
    assert!(!has_work(&mut radio));
    assert_eq!(service(&mut radio), Ok(RadioEvent::Idle));
    clock.advance(Duration::from_micros(1));
    assert!(has_work(&mut radio));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxDone));
    assert_eq!(service(&mut radio), Ok(RadioEvent::Idle));
    assert_eq!(verdict(&mut radio), Verdict::Ok);
    assert_eq!(control.tx_cut_off(), 0);
    let calls = control.calls();
    let sent = Call::Transmit {
        frame: vec![7; 20],
        access: Access::IfClear,
    };
    assert_eq!(calls[1], (Instant::from_micros(0), sent));
}

#[test]
fn busy_channel_until_forced_or_over() {
    let (mut radio, control, clock) = receiving();
    control.busy_for(Duration::from_secs(4));
    assert_eq!(
        run(radio.transmit(&[0; 20], Access::IfClear)),
        Ok(TxStart::Busy)
    );
    assert_eq!(verdict(&mut radio), Verdict::Ok, "nothing was sent");
    assert_eq!(run(radio.transmit(&[0; 20], Access::Force)), Ok(STARTED));
    clock.advance(Duration::from_secs(4));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxDone));
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
}

#[test]
fn transmit_error_starts_nothing() {
    let (mut radio, control, _) = receiving();
    control.fail_next(CallKind::Transmit);
    assert_eq!(
        run(radio.transmit(b"x", Access::IfClear)),
        Err(MockError::Injected)
    );
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn transmission_that_fails_on_air() {
    let (mut radio, control, clock) = receiving();
    control.tx_fails();
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    clock.advance(Duration::from_secs(1));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxFailed));
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn transmission_that_never_ends_until_configured() {
    let (mut radio, control, clock) = receiving();
    control.never_finishes();
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    clock.advance(Duration::from_secs(1_000));
    assert!(!has_work(&mut radio));
    assert_eq!(service(&mut radio), Ok(RadioEvent::Idle));
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
    // Only that one transmission was affected.
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    clock.advance(Duration::from_secs(1));
    assert_eq!(service(&mut radio), Ok(RadioEvent::TxDone));
}

#[test]
fn reset_and_configure_cut_off_a_transmission() {
    let (mut radio, control, clock) = receiving();
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    run(radio.reset()).unwrap();
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(control.tx_cut_off(), 2);
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        service(&mut radio),
        Ok(RadioEvent::Idle),
        "its end is never reported"
    );
}

#[test]
fn wrong_length_is_refused() {
    let (mut radio, _, _) = receiving();
    for wrong in [0, 256] {
        assert_eq!(
            run(radio.transmit(&vec![0; wrong], Access::Force)),
            Err(MockError::BadLength)
        );
    }
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

// ---- Repairs ----

#[test]
fn deaf_radio_is_cured_by_configure() {
    let (mut radio, control, _) = receiving();
    control.deaf();
    control.play(frame(b"missed"));
    assert!(!has_work(&mut radio));
    assert_eq!(control.frames_lost(), 1);
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
    control.play(frame(b"heard"));
    assert!(has_work(&mut radio));
}

#[test]
fn failed_configure_leaves_the_repair_to_reset() {
    let (mut radio, control, _) = receiving();
    control.deaf();
    control.fail_next(CallKind::Configure);
    assert_eq!(run(radio.configure(&CONFIG)), Err(MockError::Injected));
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn lost_settings_need_a_reset() {
    let (mut radio, control, _) = receiving();
    control.fault(Verdict::ConfigLost, Cure::Resets(1));
    run(radio.configure(&CONFIG)).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::ConfigLost);
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn check_can_fail_after_a_reset_that_succeeds() {
    let (mut radio, control, _) = receiving();
    control.fault(Verdict::NotReceiving, Cure::Resets(2));
    let _ = control.take_calls();
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
    run(radio.reset()).unwrap();
    let resets: Vec<Call> = control
        .calls()
        .into_iter()
        .map(|(_, call)| call)
        .filter(|call| call.kind() == CallKind::Reset)
        .collect();
    assert_eq!(
        resets,
        [false, true, false].map(|power_cut| Call::Reset { power_cut })
    );
}

#[test]
fn dead_chip_answers_after_n_resets() {
    let (mut radio, control, clock) = receiving();
    assert_eq!(run(radio.transmit(&[0; 20], Access::IfClear)), Ok(STARTED));
    control.dead_until_reset(3);
    clock.advance(Duration::from_secs(1));
    assert!(!has_work(&mut radio));
    assert_eq!(service(&mut radio), Err(MockError::NoAnswer));
    assert_eq!(run(radio.configure(&CONFIG)), Err(MockError::NoAnswer));
    assert_eq!(
        run(radio.transmit(b"x", Access::Force)),
        Err(MockError::NoAnswer)
    );
    assert_eq!(run(radio.recalibrate()), Err(MockError::NoAnswer));
    for _ in 0..2 {
        assert_eq!(run(radio.reset()), Err(MockError::NoAnswer));
        assert_eq!(verdict(&mut radio), Verdict::NoAnswer);
    }
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn dead_for_good_until_healed() {
    let (mut radio, control, _) = receiving();
    control.dead_until_reset(u32::MAX);
    for _ in 0..1_000 {
        assert_eq!(run(radio.reset()), Err(MockError::NoAnswer));
    }
    control.heal();
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);
}

#[test]
fn slow_reset_ends_when_the_clock_says_so() {
    let (mut radio, control, clock) = receiving();
    control.slow_next(CallKind::Reset, Duration::from_secs(12));
    {
        let mut reset = pin!(radio.reset());
        assert!(poll(reset.as_mut()).is_pending());
        clock.advance(Duration::from_millis(11_999));
        assert!(poll(reset.as_mut()).is_pending());
        clock.advance(Duration::from_millis(1));
        assert_eq!(poll(reset.as_mut()), Poll::Ready(Ok(())));
    }
    assert_eq!(run(radio.reset()), Ok(()));
}

// ---- Checks and recalibration ----

#[test]
fn silence_is_healthy() {
    let (mut radio, control, clock) = receiving();
    clock.advance(Duration::from_secs(86_400));
    assert!(!has_work(&mut radio));
    assert_eq!(verdict(&mut radio), Verdict::Ok);
    control.set_health(Some(Dbm::from_whole(-117)), 0x20);
    let health = run(radio.check()).unwrap();
    assert_eq!(
        (health.noise_floor, health.device_errors),
        (Some(Dbm(-468)), 0x20)
    );
}

#[test]
fn every_call_can_fail_once() {
    let (mut radio, control, _) = receiving();
    for call in [
        CallKind::Service,
        CallKind::Check,
        CallKind::Recalibrate,
        CallKind::Sleep,
    ] {
        control.fail_next(call);
    }
    control.play(frame(b"x"));
    assert_eq!(service(&mut radio), Err(MockError::Injected));
    assert_eq!(run(radio.check()), Err(MockError::Injected));
    assert_eq!(run(radio.recalibrate()), Err(MockError::Injected));
    assert_eq!(run(radio.sleep()), Err(MockError::Injected));
    assert!(has_work(&mut radio), "the frame is still there");
    assert_eq!(verdict(&mut radio), Verdict::Ok);

    control.fail_next(CallKind::Reset);
    assert_eq!(run(radio.reset()), Err(MockError::Injected));
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
}
