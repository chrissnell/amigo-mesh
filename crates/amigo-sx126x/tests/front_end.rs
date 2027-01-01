//! The Heltec V4's front end, on pins that remember their level. Its code is part of the
//! firmware, which cannot run tests on a computer.

#[allow(dead_code, reason = "the firmware uses all of it")]
#[path = "../../../apps/heltec-v4/src/board/front_end.rs"]
mod front_end;

use std::cell::Cell;
use std::convert::Infallible;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use amigo_radio::{Db, Dbm, FrontEnd, FrontEndMode};
use embedded_hal::digital::{ErrorType, OutputPin};
use front_end::{Amplifier, HeltecFrontEnd};

#[derive(Clone, Default)]
struct Pin(Rc<Cell<bool>>);

impl ErrorType for Pin {
    type Error = Infallible;
}

impl OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.set(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Infallible> {
        self.0.set(true);
        Ok(())
    }
}

struct Board {
    enable: Pin,
    mode: Pin,
    led: Pin,
    front_end: HeltecFrontEnd<Pin>,
}

impl Board {
    fn new(amplifier: Amplifier) -> Self {
        let [enable, mode, led] = [(); 3].map(|()| Pin::default());
        let front_end = HeltecFrontEnd::new(amplifier, enable.clone(), mode.clone(), led.clone());
        Self {
            enable,
            mode,
            led,
            front_end,
        }
    }

    fn set_mode(&mut self, mode: FrontEndMode) {
        let future = pin!(self.front_end.set_mode(mode));
        let done = future.poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(done, Poll::Ready(()));
    }

    /// Enable, mode, LED.
    fn levels(&self) -> [bool; 3] {
        [&self.enable, &self.mode, &self.led].map(|pin| pin.0.get())
    }
}

const HIGH: bool = true;
const LOW: bool = false;

#[test]
fn front_end_tables() {
    use Amplifier::{Gc1109, Kct8103l};
    use FrontEndMode::{Off, Receive, Transmit};
    for (amplifier, receive_amplifier, mode, levels) in [
        (Gc1109, false, Transmit, [HIGH, HIGH, HIGH]),
        (Gc1109, false, Receive, [HIGH, LOW, LOW]),
        (Gc1109, false, Off, [LOW, LOW, LOW]),
        (Gc1109, true, Transmit, [HIGH, HIGH, HIGH]),
        (Gc1109, true, Receive, [HIGH, LOW, LOW]),
        (Kct8103l, false, Transmit, [HIGH, HIGH, HIGH]),
        (Kct8103l, false, Receive, [HIGH, HIGH, LOW]),
        (Kct8103l, true, Transmit, [HIGH, HIGH, HIGH]),
        (Kct8103l, true, Receive, [HIGH, LOW, LOW]),
    ] {
        for before in [Transmit, Receive, Off] {
            let mut board = Board::new(amplifier);
            board.front_end.set_receive_gain(receive_amplifier);
            board.set_mode(before);
            board.set_mode(mode);
            assert_eq!(
                board.levels(),
                levels,
                "{amplifier:?} {before:?} to {mode:?}"
            );
        }
    }
    for before in [Transmit, Receive] {
        let mut board = Board::new(Kct8103l);
        board.set_mode(before);
        board.set_mode(Off);
        assert_eq!((board.levels()[0], board.levels()[2]), (LOW, LOW));
    }
}

#[test]
fn starts_in_receive_with_the_amplifier_bypassed() {
    assert_eq!(Board::new(Amplifier::Kct8103l).levels(), [HIGH, HIGH, LOW]);
    assert_eq!(Board::new(Amplifier::Gc1109).levels(), [HIGH, LOW, LOW]);
    assert_eq!(Amplifier::from_enable_pin(HIGH), Amplifier::Kct8103l);
    assert_eq!(Amplifier::from_enable_pin(LOW), Amplifier::Gc1109);
}

#[test]
fn receive_gain_waits_until_a_frame_has_gone_out() {
    let mut board = Board::new(Amplifier::Kct8103l);
    assert_eq!(board.front_end.set_receive_gain(true), Some(true));
    assert_eq!(board.levels(), [HIGH, LOW, LOW]);
    board.set_mode(FrontEndMode::Transmit);
    for on in [false, true] {
        assert_eq!(board.front_end.set_receive_gain(on), Some(on));
        assert_eq!(board.levels(), [HIGH, HIGH, HIGH]);
    }
    board.set_mode(FrontEndMode::Receive);
    assert_eq!(board.levels(), [HIGH, LOW, LOW]);

    // Off means off, whatever is asked for meanwhile.
    board.set_mode(FrontEndMode::Off);
    board.front_end.set_receive_gain(true);
    assert_eq!(board.levels()[0], LOW);

    let mut board = Board::new(Amplifier::Gc1109);
    assert_eq!(board.front_end.set_receive_gain(true), None);
    assert_eq!(board.levels(), [HIGH, LOW, LOW]);
}

#[test]
fn chip_power_never_above_limit() {
    for amplifier in [Amplifier::Gc1109, Amplifier::Kct8103l] {
        let board = Board::new(amplifier);
        let mut last = Dbm(i16::MIN);
        for quarters in i16::MIN..=i16::MAX {
            let at_chip = board.front_end.chip_power(Dbm(quarters));
            assert!((Dbm::from_whole(-9)..=Dbm::from_whole(10)).contains(&at_chip));
            assert!(at_chip >= last && at_chip.0 % 4 == 0);
            if (Dbm::from_whole(3)..=Dbm::from_whole(22)).contains(&Dbm(quarters)) {
                let exact = Dbm(quarters) - Db::from_whole(12);
                assert!(at_chip <= exact && exact - at_chip < Db::from_whole(1));
            }
            last = at_chip;
        }
        assert_eq!(board.front_end.max_output(), Dbm::from_whole(22));
        assert_eq!(
            board.front_end.chip_power(Dbm::from_whole(22)),
            Dbm::from_whole(10)
        );
        assert_eq!(board.front_end.receive_gain(), Db(0));
    }
}
