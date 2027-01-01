//! An SX1262 at the far end of the SPI bus: its commands, registers, buffer, flags, BUSY
//! and DIO1. It panics on anything the data sheet forbids, and can fail in many ways.
//! Time is a manual clock, which every look at a pin or at the clock moves by 1 µs.

use std::cell::{RefCell, RefMut};
use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use amigo_radio::mock::ManualClock;
use amigo_radio::{
    Clock, Db, Dbm, DelayNs, Duration, FrontEnd, FrontEndMode, Hertz, Instant, LoraParams,
    RadioConfig,
};
use amigo_sx126x::{Bus, Pins, PowerSwitch, Sx126x, TcxoVoltage, Wiring};
use embedded_hal::digital::{ErrorType as PinErrorType, InputPin, OutputPin};
use embedded_hal::spi::{ErrorKind, ErrorType as SpiErrorType};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{Operation, SpiDevice};

pub const TX_DONE: u16 = 1 << 0;
pub const RX_DONE: u16 = 1 << 1;
pub const PREAMBLE: u16 = 1 << 2;
pub const HEADER_VALID: u16 = 1 << 4;
pub const HEADER_ERROR: u16 = 1 << 5;
pub const CRC_ERROR: u16 = 1 << 6;
pub const CAD_DONE: u16 = 1 << 7;
pub const CAD_DETECTED: u16 = 1 << 8;

pub const XOSC_ERROR: u16 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    ColdSleep,
    WarmSleep,
    Standby,
    Rx,
    Tx,
    Cad,
}

/// Settings that commands make and no register shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub lora: bool,
    pub modulation: Vec<u8>,
    pub packet: Vec<u8>,
    pub frequency: Vec<u8>,
    pub image: Vec<u8>,
    pub pa: Vec<u8>,
    pub tx_params: Vec<u8>,
    pub tcxo: Vec<u8>,
    pub fallback: u8,
    pub regulator: u8,
    pub rf_switch: u8,
    pub buffer_base: Vec<u8>,
}

impl Settings {
    fn after_reset() -> Self {
        Self {
            lora: false,
            modulation: vec![],
            packet: vec![],
            frequency: vec![],
            image: vec![0xE1, 0xE9],
            pa: vec![],
            tx_params: vec![],
            tcxo: vec![],
            fallback: 0x20,
            regulator: 0,
            rf_switch: 0,
            buffer_base: vec![0, 0],
        }
    }
}

/// What happened, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A whole transfer, with what was sent.
    Spi(Vec<u8>),
    ResetLow,
    ResetHigh,
    FrontEnd(FrontEndMode),
    ReceiveGain(bool),
    Power(bool),
}

/// Ways to fail. All are off at first.
#[derive(Debug, Default)]
pub struct Faults {
    /// BUSY stays high.
    pub busy_stuck: bool,
    /// Every byte from the chip reads as this.
    pub miso: Option<u8>,
    /// The bus itself reports an error.
    pub spi_error: bool,
    /// The bus reports an error for the next command with this opcode.
    pub spi_error_at: Option<u8>,
    /// The chip answers "failed" to this command, as many times as given.
    pub refuse: Option<(u8, u32)>,
    pub cad_never_ends: bool,
    pub tx_never_ends: bool,
    /// `SetRx` leaves the chip in standby, with no error.
    pub deaf: bool,
    /// The oscillator on DIO3 does not start; a crystal would.
    pub no_tcxo: bool,
    pub wrong_version: bool,
    /// Dead until this many resets.
    pub resets_needed: u32,
    pub dio1_error: bool,
}

pub struct Chip {
    clock: ManualClock,
    pub registers: Vec<u8>,
    pub buffer: [u8; 256],
    pub mode: Mode,
    pub settings: Settings,
    pub irq: u16,
    irq_mask: u16,
    dio1_mask: u16,
    command_status: u8,
    pub device_errors: u16,
    busy_until: Instant,
    /// When the present transmission or scan ends.
    ends: Option<Instant>,
    in_reset: bool,
    powered: bool,
    rx_pointer: u8,
    rx_status: [u8; 2],
    packet_status: [u8; 3],
    pub rssi_now: u8,
    pub signal_in_scan: bool,
    pub time_on_air: Duration,
    /// Frames that have gone out whole.
    pub sent: Vec<Vec<u8>>,
    pub log: Vec<Event>,
    pub faults: Faults,
    /// SPI must not happen now.
    pub silent: bool,
    pub resets: u32,
    pub power_cuts: u32,
}

impl Chip {
    fn new(clock: ManualClock) -> Self {
        let mut chip = Self {
            clock,
            registers: vec![0; 0x1000],
            buffer: [0; 256],
            mode: Mode::Standby,
            settings: Settings::after_reset(),
            irq: 0,
            irq_mask: 0,
            dio1_mask: 0,
            command_status: 0,
            device_errors: XOSC_ERROR,
            busy_until: Instant::from_micros(0),
            ends: None,
            in_reset: false,
            powered: true,
            rx_pointer: 0,
            rx_status: [0; 2],
            packet_status: [0; 3],
            rssi_now: 220,
            signal_in_scan: false,
            time_on_air: Duration::from_millis(100),
            sent: vec![],
            log: vec![],
            faults: Faults::default(),
            silent: false,
            resets: 0,
            power_cuts: 0,
        };
        chip.forget_settings();
        chip
    }

    /// Reset values from data sheet table 12-1.
    fn forget_settings(&mut self) {
        self.registers.fill(0);
        for (address, value) in [
            (0x0736, 0x0D),
            (0x0740, 0x14),
            (0x0741, 0x24),
            (0x0889, 0x01),
            (0x08AC, 0x94),
            (0x08D8, 0xC8),
            (0x08E7, 0x18),
        ] {
            self.registers[address] = value;
        }
        let version = if self.faults.wrong_version {
            b"LR1110"
        } else {
            b"SX1261"
        };
        self.registers[0x0320..0x0326].copy_from_slice(version);
        self.settings = Settings::after_reset();
        self.irq = 0;
        self.irq_mask = 0;
        self.dio1_mask = 0;
        self.command_status = 0;
        self.device_errors = XOSC_ERROR;
        self.ends = None;
        self.buffer = [0; 256];
        self.mode = Mode::Standby;
    }

    /// A reset that the driver did not ask for, as after a dip in the supply.
    pub fn restart_by_itself(&mut self) {
        self.forget_settings();
    }

    fn now(&self) -> Instant {
        self.clock.now()
    }

    fn raise(&mut self, flags: u16) {
        self.irq |= flags & self.irq_mask;
    }

    fn catch_up(&mut self) {
        if self.ends.is_none_or(|ends| self.now() < ends) {
            return;
        }
        self.ends = None;
        match self.mode {
            Mode::Tx => {
                let len = usize::from(self.settings.packet[3]);
                self.sent.push(self.buffer[..len].to_vec());
                self.raise(TX_DONE);
            }
            Mode::Cad => {
                let detected = if self.signal_in_scan { CAD_DETECTED } else { 0 };
                self.raise(CAD_DONE | detected);
            }
            _ => return,
        }
        self.mode = Mode::Standby;
    }

    pub fn dio1(&mut self) -> bool {
        self.catch_up();
        self.irq & self.dio1_mask != 0
    }

    pub fn is_dead(&self) -> bool {
        self.in_reset || !self.powered || self.faults.resets_needed > 0
    }

    fn is_busy(&mut self) -> bool {
        self.catch_up();
        self.faults.busy_stuck
            || matches!(self.mode, Mode::ColdSleep | Mode::WarmSleep)
            || self.now() < self.busy_until
    }

    /// A packet as the chip stores it. `flags` are those besides RX done.
    pub fn receive_with(&mut self, data: &[u8], flags: u16, has_crc: bool) -> bool {
        self.catch_up();
        if self.mode != Mode::Rx || self.is_dead() {
            return false;
        }
        let start = self.rx_pointer;
        for &byte in data {
            self.buffer[usize::from(self.rx_pointer)] = byte;
            self.rx_pointer = self.rx_pointer.wrapping_add(1);
        }
        self.rx_status = [data.len().try_into().unwrap(), start];
        self.registers[0x076B] = if has_crc { 0x10 } else { 0 };
        self.raise(RX_DONE | flags);
        true
    }

    pub fn receive(&mut self, data: &[u8]) -> bool {
        self.receive_with(data, PREAMBLE | HEADER_VALID, true)
    }

    /// Average strength, SNR and strength of the signal, as raw bytes.
    pub fn set_packet_status(&mut self, raw: [u8; 3]) {
        self.packet_status = raw;
    }

    fn status_byte(&self) -> u8 {
        let mode = match self.mode {
            Mode::Rx => 5,
            Mode::Tx => 6,
            _ => 2,
        };
        mode << 4 | self.command_status << 1
    }

    fn wake(&mut self) {
        match self.mode {
            Mode::ColdSleep => self.forget_settings(),
            Mode::WarmSleep => {
                let kept = [0x08AC, 0x08D8, 0x08E7, 0x0740, 0x0741].map(|a| (a, self.registers[a]));
                let settings = self.settings.clone();
                let listed = self.registers[0x029F..0x02A2] == [0x01, 0x08, 0xAC];
                self.forget_settings();
                self.settings = settings;
                for (address, value) in kept {
                    // The gain is only kept if it is listed.
                    if address != 0x08AC || listed {
                        self.registers[address] = value;
                    }
                }
            }
            _ => unreachable!(),
        }
        self.busy_until = self.now() + Duration::from_micros(3_500);
    }

    /// One transfer: what went out, replaced by what comes in.
    fn transfer(&mut self, bytes: &mut [u8], waited_ns: u32) -> Result<(), ErrorKind> {
        assert!(
            !self.silent,
            "a transfer that must not happen: {bytes:02X?}"
        );
        self.log.push(Event::Spi(bytes.to_vec()));
        if self.faults.spi_error {
            return Err(ErrorKind::Other);
        }
        if self.faults.spi_error_at == Some(bytes[0]) {
            self.faults.spi_error_at = None;
            return Err(ErrorKind::Other);
        }
        if let Some(level) = self.faults.miso {
            // The chip still hears.
            let mut heard = bytes.to_vec();
            if !self.is_dead() {
                self.answer(&mut heard, waited_ns);
            }
            bytes.fill(level);
            return Ok(());
        }
        if self.is_dead() {
            bytes.fill(0);
            return Ok(());
        }
        self.answer(bytes, waited_ns);
        Ok(())
    }

    fn answer(&mut self, bytes: &mut [u8], waited_ns: u32) {
        if matches!(self.mode, Mode::ColdSleep | Mode::WarmSleep) {
            assert_eq!(bytes, [0x00], "only a NOP wakes the chip");
            assert!(waited_ns >= 100_000, "NSS must be low for 100 µs first");
            return self.wake();
        }
        assert!(
            !self.is_busy(),
            "command {bytes:02X?} while BUSY is high, mode {:?}",
            self.mode
        );
        let sent = bytes.to_vec();
        let status = self.status_byte();
        bytes.fill(status);
        if self.read(&sent, bytes) {
            return;
        }
        self.command_status = 1;
        if let Some((opcode, times)) = &mut self.faults.refuse
            && *opcode == sent[0]
            && *times > 0
        {
            *times -= 1;
            self.command_status = 5;
            return;
        }
        let busy = self.carry_out(&sent);
        self.busy_until = self.now() + Duration::from_micros(busy);
    }

    /// Commands that only read. The data sheet gives the place of each byte.
    fn read(&mut self, sent: &[u8], answer: &mut [u8]) -> bool {
        self.catch_up();
        let data: Vec<u8> = match sent[0] {
            0x1D => {
                let address = usize::from(u16::from_be_bytes([sent[1], sent[2]]));
                self.registers[address..address + sent.len() - 4].to_vec()
            }
            0x1E => {
                let offset = usize::from(sent[1]);
                assert!(
                    offset + sent.len() - 3 <= 256,
                    "reading past the buffer's end"
                );
                self.buffer[offset..offset + sent.len() - 3].to_vec()
            }
            0x12 => self.irq.to_be_bytes().to_vec(),
            0x13 => self.rx_status.to_vec(),
            0x14 => self.packet_status.to_vec(),
            0x15 => vec![self.rssi_now],
            0x17 => self.device_errors.to_be_bytes().to_vec(),
            0xC0 => vec![self.status_byte()],
            0x11 => vec![self.settings.lora.into()],
            _ => return false,
        };
        let header = match sent[0] {
            0x1D => 4,
            0x1E => 3,
            0xC0 => 1,
            _ => 2,
        };
        assert_eq!(sent.len(), header + data.len(), "length of {sent:02X?}");
        answer[header..].copy_from_slice(&data);
        true
    }

    /// Carries out a command, and says for how many µs the chip is busy with it.
    pub fn carry_out(&mut self, sent: &[u8]) -> u64 {
        let parameters = &sent[1..];
        let expected = match sent[0] {
            0x0D => sent.len().max(4),
            0x0E => sent.len().max(3),
            0xC5 => 1,
            0x84 | 0x80 | 0x96 | 0x89 | 0x93 | 0x9D | 0x8A => 2,
            0x98 | 0x02 | 0x8E | 0x8F | 0x07 => 3,
            0x83 | 0x82 => 4,
            0x95 | 0x97 | 0x86 | 0x8B => 5,
            0x8C => 7,
            0x88 => 8,
            0x08 => 9,
            opcode => panic!("unknown command {opcode:02X}"),
        };
        assert_eq!(sent.len(), expected, "length of {sent:02X?}");

        let in_standby = self.mode == Mode::Standby;
        let needs_standby = matches!(
            sent[0],
            0x84 | 0x96
                | 0x89
                | 0x98
                | 0x8A
                | 0x8B
                | 0x8C
                | 0x86
                | 0x95
                | 0x8E
                | 0x0E
                | 0x97
                | 0xC5
        );
        assert!(
            in_standby || !needs_standby,
            "{sent:02X?} in mode {:?}",
            self.mode
        );
        // An oscillator on DIO3 is started for each of these.
        let oscillator = if self.settings.tcxo.is_empty() {
            0
        } else {
            5_000
        };
        let settings = &mut self.settings;
        match sent[0] {
            0x84 => {
                self.mode = if parameters[0] & 0x04 != 0 {
                    Mode::WarmSleep
                } else {
                    Mode::ColdSleep
                };
                self.buffer = [0; 256];
            }
            0x80 => {
                assert_eq!(parameters, [0]);
                self.mode = Mode::Standby;
                self.ends = None;
            }
            0x83 => {
                assert!(settings.lora && !settings.pa.is_empty() && !settings.frequency.is_empty());
                assert_eq!(parameters, [0; 3]);
                self.mode = Mode::Tx;
                let ends = self.now() + Duration::from_micros(oscillator) + self.time_on_air;
                self.ends = (!self.faults.tx_never_ends).then_some(ends);
                return oscillator + 326;
            }
            0x82 => {
                assert_eq!(parameters, [0xFF; 3]);
                assert!(settings.lora && !settings.frequency.is_empty());
                if !self.faults.deaf {
                    self.mode = Mode::Rx;
                    self.rx_pointer = settings.buffer_base[1];
                }
                return oscillator + 83;
            }
            0xC5 => {
                self.mode = Mode::Cad;
                let ends = self.now() + Duration::from_micros(oscillator + 20_000);
                self.ends = (!self.faults.cad_never_ends).then_some(ends);
                return oscillator + 83;
            }
            0x96 => settings.regulator = parameters[0],
            0x89 => {
                assert_eq!(parameters, [0x7F]);
                settings.image = vec![0xE1, 0xE9];
                if self.faults.no_tcxo && !settings.tcxo.is_empty() {
                    self.device_errors |= XOSC_ERROR;
                }
                return oscillator + 3_500;
            }
            0x98 => {
                settings.image = parameters.to_vec();
                return oscillator + 1_000;
            }
            0x95 => {
                assert!(
                    parameters[0] <= 4 && parameters[1] <= 7,
                    "{sent:02X?} can do damage"
                );
                assert_eq!(parameters[2..], [0, 1]);
                settings.pa = parameters.to_vec();
                self.registers[0x08E7] = 0x38;
            }
            0x93 => settings.fallback = parameters[0],
            0x0D => {
                let address = usize::from(u16::from_be_bytes([sent[1], sent[2]]));
                self.registers[address..address + sent.len() - 3].copy_from_slice(&sent[3..]);
            }
            0x0E => {
                for (i, &byte) in sent[2..].iter().enumerate() {
                    self.buffer[(usize::from(sent[1]) + i) % 256] = byte;
                }
            }
            0x08 => {
                self.irq_mask = u16::from_be_bytes([parameters[0], parameters[1]]);
                self.dio1_mask = u16::from_be_bytes([parameters[2], parameters[3]]);
                assert_eq!(parameters[4..], [0; 4], "DIO2 and DIO3 have other uses");
            }
            0x02 => self.irq &= !u16::from_be_bytes([parameters[0], parameters[1]]),
            0x9D => settings.rf_switch = parameters[0],
            0x97 => settings.tcxo = parameters.to_vec(),
            0x86 => settings.frequency = parameters.to_vec(),
            0x8A => settings.lora = parameters == [1],
            0x8E => settings.tx_params = parameters.to_vec(),
            0x8B => {
                assert!(settings.lora, "the packet type comes first");
                settings.modulation = parameters.to_vec();
            }
            0x8C => {
                assert!(
                    !settings.modulation.is_empty(),
                    "the modulation comes first"
                );
                settings.packet = parameters.to_vec();
                // The worst that the command could do to it.
                self.registers[0x0736] &= !0x04;
            }
            0x88 => {}
            0x8F => settings.buffer_base = parameters.to_vec(),
            0x07 => self.device_errors = 0,
            _ => unreachable!(),
        }
        20
    }

    /// Opcodes sent since the log was last emptied, without those that only read.
    pub fn commands(&self) -> Vec<u8> {
        self.log
            .iter()
            .filter_map(|event| match event {
                Event::Spi(bytes) if !is_read(bytes[0]) => Some(bytes[0]),
                _ => None,
            })
            .collect()
    }
}

pub fn is_read(opcode: u8) -> bool {
    (0x10..=0x1E).contains(&opcode) || opcode == 0xC0
}

/// The chip, shared by the test and by each part of the bus.
#[derive(Clone)]
pub struct Sim {
    chip: Rc<RefCell<Chip>>,
    pub clock: ManualClock,
}

impl Sim {
    pub fn new() -> Self {
        // Not at 0, which could hide a mistake.
        let clock = ManualClock::new(Instant::from_micros(1_000_000));
        Self {
            chip: Rc::new(RefCell::new(Chip::new(clock.clone()))),
            clock,
        }
    }

    pub fn chip(&self) -> RefMut<'_, Chip> {
        self.chip.borrow_mut()
    }

    pub fn advance(&self, time: Duration) {
        self.clock.advance(time);
    }

    pub fn irq_and_mode(&self) -> (u16, Mode) {
        let chip = self.chip();
        (chip.irq, chip.mode)
    }

    pub fn clock_us(&self) -> u64 {
        self.clock.now().as_micros()
    }

    pub fn dio1(&self) -> bool {
        self.chip().dio1()
    }

    fn tick(&self) {
        self.clock.advance(Duration::from_micros(1));
    }
}

impl SpiErrorType for Sim {
    type Error = ErrorKind;
}

impl SpiDevice for Sim {
    async fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
        let mut bytes = Vec::new();
        let mut waited = 0;
        for operation in operations.iter() {
            match operation {
                Operation::Write(data) => bytes.extend_from_slice(data),
                Operation::TransferInPlace(data) => bytes.extend_from_slice(data),
                Operation::DelayNs(ns) => {
                    assert!(bytes.is_empty());
                    waited += ns;
                }
                other => panic!("not used by the driver: {other:?}"),
            }
        }
        // 2 MHz, so 4 µs for each byte.
        self.advance(Duration::from_micros(4 * bytes.len() as u64));
        self.chip().transfer(&mut bytes, waited)?;
        let mut answer = bytes.into_iter();
        for operation in operations {
            match operation {
                Operation::Write(data) => drop(answer.by_ref().take(data.len()).count()),
                Operation::TransferInPlace(data) => {
                    data.iter_mut()
                        .zip(answer.by_ref())
                        .for_each(|(to, from)| *to = from);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Clock for Sim {
    fn now(&self) -> Instant {
        self.tick();
        self.clock.now()
    }
}

/// Late by as much as told, as a timer is when a long task holds it up.
pub struct Delay {
    sim: Sim,
    pub late: Duration,
}

impl DelayNs for Delay {
    async fn delay_ns(&mut self, ns: u32) {
        self.sim.clock.delay_ns(ns).await;
        self.sim.advance(self.late);
    }
}

pub struct ResetPin(Sim);
pub struct BusyPin(Sim);
pub struct Dio1Pin(Sim);

impl PinErrorType for ResetPin {
    type Error = Infallible;
}

impl OutputPin for ResetPin {
    fn set_low(&mut self) -> Result<(), Infallible> {
        let mut chip = self.0.chip();
        chip.log.push(Event::ResetLow);
        chip.in_reset = true;
        chip.forget_settings();
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Infallible> {
        let mut chip = self.0.chip();
        chip.log.push(Event::ResetHigh);
        if chip.in_reset {
            chip.in_reset = false;
            chip.resets += 1;
            chip.faults.resets_needed = chip.faults.resets_needed.saturating_sub(1);
            chip.forget_settings();
            chip.busy_until = chip.now() + Duration::from_micros(3_500);
        }
        Ok(())
    }
}

impl PinErrorType for BusyPin {
    type Error = Infallible;
}

impl InputPin for BusyPin {
    fn is_high(&mut self) -> Result<bool, Infallible> {
        self.0.tick();
        let mut chip = self.0.chip();
        Ok(chip.is_busy())
    }

    fn is_low(&mut self) -> Result<bool, Infallible> {
        self.is_high().map(|high| !high)
    }
}

impl PinErrorType for Dio1Pin {
    type Error = ErrorKindOfPin;
}

pub type ErrorKindOfPin = embedded_hal::digital::ErrorKind;

impl Dio1Pin {
    fn level(&mut self) -> Result<bool, ErrorKindOfPin> {
        self.0.tick();
        let mut chip = self.0.chip();
        if chip.faults.dio1_error {
            return Err(ErrorKindOfPin::Other);
        }
        Ok(chip.dio1())
    }
}

impl InputPin for Dio1Pin {
    fn is_high(&mut self) -> Result<bool, ErrorKindOfPin> {
        self.level()
    }

    fn is_low(&mut self) -> Result<bool, ErrorKindOfPin> {
        self.level().map(|high| !high)
    }
}

impl Wait for Dio1Pin {
    async fn wait_for_high(&mut self) -> Result<(), ErrorKindOfPin> {
        poll_fn(|_| match self.level() {
            Ok(false) => Poll::Pending,
            Ok(true) => Poll::Ready(Ok(())),
            Err(e) => Poll::Ready(Err(e)),
        })
        .await
    }

    async fn wait_for_low(&mut self) -> Result<(), ErrorKindOfPin> {
        panic!("not used by the driver")
    }

    async fn wait_for_rising_edge(&mut self) -> Result<(), ErrorKindOfPin> {
        panic!("an edge can be missed")
    }

    async fn wait_for_falling_edge(&mut self) -> Result<(), ErrorKindOfPin> {
        panic!("not used by the driver")
    }

    async fn wait_for_any_edge(&mut self) -> Result<(), ErrorKindOfPin> {
        panic!("an edge can be missed")
    }
}

/// A front end that writes into the chip's log, and fails the test if the chip sends
/// into the receive path.
pub struct LoggedFrontEnd {
    sim: Sim,
    pub gain: Db,
    amplifier: bool,
}

impl FrontEnd for LoggedFrontEnd {
    fn max_output(&self) -> Dbm {
        Dbm::from_whole(22)
    }

    fn chip_power(&self, at_antenna: Dbm) -> Dbm {
        at_antenna - Db::from_whole(12)
    }

    fn receive_gain(&self) -> Db {
        if self.amplifier { self.gain } else { Db(0) }
    }

    fn set_receive_gain(&mut self, on: bool) -> Option<bool> {
        self.sim.chip().log.push(Event::ReceiveGain(on));
        self.amplifier = on;
        Some(on)
    }

    async fn set_mode(&mut self, mode: FrontEndMode) {
        let mut chip = self.sim.chip();
        assert!(
            mode == FrontEndMode::Transmit || chip.mode != Mode::Tx || chip.is_dead(),
            "the chip still sends"
        );
        chip.log.push(Event::FrontEnd(mode));
    }
}

/// A switch for the chip's power that may not exist.
pub struct Power {
    sim: Sim,
    exists: bool,
}

impl PowerSwitch for Power {
    fn set_power(&mut self, on: bool) -> bool {
        if self.exists {
            let mut chip = self.sim.chip();
            chip.log.push(Event::Power(on));
            chip.power_cuts += u32::from(!on);
            chip.powered = on;
            chip.forget_settings();
        }
        self.exists
    }
}

pub type SimBus = Bus<Sim, ResetPin, BusyPin, Dio1Pin, Delay, Sim>;
pub type Driver = Sx126x<SimBus, LoggedFrontEnd, Power>;

pub const WIRING: Wiring = Wiring {
    tcxo: Some(TcxoVoltage::V1_8),
    dio2_rf_switch: true,
    dc_dc: true,
    reception_patch: true,
};

pub fn driver(sim: &Sim) -> Driver {
    build(sim, false, Duration::ZERO, Db(0))
}

pub fn build(sim: &Sim, power_switch: bool, late: Duration, gain: Db) -> Driver {
    let front_end = LoggedFrontEnd {
        sim: sim.clone(),
        gain,
        amplifier: false,
    };
    let power = Power {
        sim: sim.clone(),
        exists: power_switch,
    };
    Sx126x::with_power_switch(bus(sim, late), front_end, WIRING, power)
}

pub fn bus(sim: &Sim, late: Duration) -> SimBus {
    let pins = Pins {
        reset: ResetPin(sim.clone()),
        busy: BusyPin(sim.clone()),
        dio1: Dio1Pin(sim.clone()),
    };
    let delay = Delay {
        sim: sim.clone(),
        late,
    };
    Bus::new(sim.clone(), pins, delay, sim.clone())
}

/// Stock's default settings.
pub fn config() -> RadioConfig {
    RadioConfig {
        frequency: Hertz(869_618_000),
        lora: LoraParams {
            bandwidth: Hertz(62_500),
            sf: 8,
            cr: 5,
        },
        power: Dbm::from_whole(22),
        cad: false,
        int_thresh: 0,
        rx_boosted: true,
        fem_rx_gain: true,
        recalibrate_every: None,
    }
}

/// Runs a future that never has to wait for anything but time, which moves by itself.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    ready(future).expect("it waits for an event")
}

/// Polls a future once, and drops it.
pub fn ready<T>(future: impl Future<Output = T>) -> Option<T> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}
