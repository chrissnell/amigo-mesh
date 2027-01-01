//! The driver against a simulated chip.

mod common;

use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::MockFrontEnd;
use amigo_radio::{
    Access, Db, Dbm, Duration, Frame, FrontEndMode, Hertz, LoraParams, MAX_FRAME, Radio,
    RadioConfig, RadioEvent, TxStart, Verdict,
};
use amigo_stock::{Functions, Version};
use amigo_sx126x::{Error, Sx126x};
use common::*;
use proptest::prelude::*;

/// A chip that receives, with an empty log.
fn receiving(config: &RadioConfig) -> (Sim, Driver) {
    let sim = Sim::new();
    let mut radio = driver(&sim);
    run(radio.configure(config)).unwrap();
    sim.chip().log.clear();
    (sim, radio)
}

fn service(radio: &mut Driver) -> (Result<RadioEvent, Error>, Frame) {
    let mut frame = Frame::new();
    (run(radio.service(&mut frame)), frame)
}

fn received(len: usize) -> RadioEvent {
    RadioEvent::Received {
        airtime: time_on_air(&config().lora, len),
    }
}

fn damaged(len: usize) -> RadioEvent {
    RadioEvent::Damaged {
        airtime: time_on_air(&config().lora, len),
    }
}

/// Bytes that show where they were.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
        .collect()
}

fn position(log: &[Event], wanted: &Event) -> usize {
    log.iter()
        .position(|e| e == wanted)
        .unwrap_or_else(|| panic!("no {wanted:02X?} in {log:02X?}"))
}

// ---- Start-up ----

/// Applies stock's own commands to a chip with the same registers, and compares.
#[test]
fn init_writes_golden() {
    let stock = Functions::open(Version::Current).unwrap();
    for (hz, bandwidth, sf, cr) in [
        (869_618_000, 62_500, 8, 5),
        (869_618_000, 62_500, 7, 5),
        (910_525_000, 62_500, 7, 5),
        (915_800_000, 250_000, 10, 5),
        (433_650_000, 250_000, 11, 5),
        (917_375_000, 500_000, 5, 8),
        (869_495_000, 62_500, 12, 7),
    ] {
        let lora = LoraParams {
            bandwidth: Hertz(bandwidth),
            sf,
            cr,
        };
        let (ours, _radio) = receiving(&RadioConfig {
            frequency: Hertz(hz),
            lora,
            ..config()
        });

        // Stock's log was made with registers that start at 0, and with the reset values
        // here a write of a whole register would be wrong. So only set bits are compared.
        let theirs = Sim::new();
        let mut commands = stock.chip_start_commands();
        commands.extend(stock.chip_params_commands(
            (f64::from(hz) / 1e6) as f32,
            bandwidth as f32 / 1e3,
            sf,
            cr,
        ));
        let mut chip = theirs.chip();
        chip.registers.fill(0);
        for command in commands {
            // Stock wakes a chip that is awake.
            if command != [0x00] {
                chip.carry_out(&command);
            }
            // Its write to the IQ register comes before the command, ours after.
            chip.registers[0x0736] |= 0x04;
        }

        let ours = ours.chip();
        let mut expected = chip.settings.clone();
        // RadioLib leaves the length at whatever it was; receiving sets it to 255.
        expected.packet[3] = 0xFF;
        assert_eq!(ours.settings, expected, "{hz} {lora:?}");
        for (address, value) in [
            (0x0736, 0x04),
            (0x0740, 0x14),
            (0x0741, 0x24),
            (0x08AC, 0x96),
            (0x029F, 0x01),
            (0x02A0, 0x08),
            (0x02A1, 0xAC),
            (0x08B5, 0x01),
            (0x08D8, 0x1E),
            (0x08E7, 0x38),
        ] {
            assert_eq!(chip.registers[address], value, "stock {address:04X}");
            assert_eq!(ours.registers[address] & value, value, "ours {address:04X}");
        }
        assert_eq!(ours.registers[0x08D8], 0xC8 | 0x1E, "other bits stay");
    }
}

/// Every command from reset to receiving, in order.
#[test]
fn init_sends_these_bytes() {
    let sim = Sim::new();
    run(driver(&sim).configure(&config())).unwrap();
    let chip = sim.chip();
    let writes: Vec<&[u8]> = chip
        .log
        .iter()
        .filter_map(|event| match event {
            Event::Spi(bytes) if !is_read(bytes[0]) => Some(&bytes[..]),
            _ => None,
        })
        .collect();
    let expected: [&[u8]; 30] = [
        &[0x80, 0x00],
        &[0x07, 0x00, 0x00],
        &[0x97, 0x02, 0x00, 0x01, 0x40],
        &[0x8F, 0x00, 0x00],
        &[0x8A, 0x01],
        &[0x93, 0x20],
        &[0x02, 0x43, 0xFF],
        &[0x89, 0x7F],
        &[0x96, 0x01],
        &[0x9D, 0x01],
        &[0x0D, 0x07, 0x40, 0x14, 0x24],
        &[0x8B, 0x08, 0x03, 0x01, 0x00],
        &[0x8C, 0x00, 0x20, 0x00, 0xFF, 0x01, 0x00],
        &[0x0D, 0x07, 0x36, 0x0D],
        &[0x98, 0xD7, 0xDB],
        &[0x86, 0x36, 0x59, 0xE3, 0x40],
        &[0x0D, 0x08, 0xD8, 0xDE],
        &[0x95, 0x01, 0x02, 0x00, 0x01],
        &[0x8E, 0x16, 0x04],
        &[0x0D, 0x08, 0xE7, 0x38],
        &[0x0D, 0x08, 0xAC, 0x96],
        &[0x0D, 0x02, 0x9F, 0x01, 0x08, 0xAC],
        &[0x0D, 0x08, 0xB5, 0x01],
        &[0x80, 0x00],
        &[0x08, 0x02, 0x76, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00],
        &[0x8F, 0x00, 0x00],
        &[0x02, 0x43, 0xFF],
        &[0x8C, 0x00, 0x20, 0x00, 0xFF, 0x01, 0x00],
        &[0x0D, 0x07, 0x36, 0x0D],
        &[0x82, 0xFF, 0xFF, 0xFF],
    ];
    assert_eq!(writes, expected);
    assert_eq!(chip.mode, Mode::Rx);
}

#[test]
fn iq_fix_after_packet_params() {
    // The chip in the simulation clears the bit with every `SetPacketParams`.
    let (sim, mut radio) = receiving(&config());
    assert_eq!(sim.chip().registers[0x0736] & 0x04, 0x04);
    run(radio.transmit(&[1], Access::Force)).unwrap();
    assert_eq!(sim.chip().registers[0x0736] & 0x04, 0x04);
}

#[test]
fn ocp_written_after_pa_config() {
    let sim = Sim::new();
    let mut radio = driver(&sim);
    for power in -5..=30 {
        sim.chip().log.clear();
        let applied = run(radio.configure(&RadioConfig {
            power: Dbm::from_whole(power),
            ..config()
        }))
        .unwrap();
        let chip = sim.chip();
        let pa = chip
            .log
            .iter()
            .position(|e| matches!(e, Event::Spi(b) if b[0] == 0x95))
            .unwrap();
        let limit = position(&chip.log, &Event::Spi(vec![0x0D, 0x08, 0xE7, 0x38]));
        assert!(pa < limit);
        assert_eq!(applied.power, Dbm::from_whole(power.clamp(3, 22)));
        assert_eq!(applied.chip_power, applied.power - Db::from_whole(12));
    }
}

#[test]
fn settings_change_without_a_reset() {
    let (sim, mut radio) = receiving(&config());
    let resets = sim.chip().resets;
    // Within 20 MHz the image calibration still holds.
    let near = RadioConfig {
        frequency: Hertz(868_000_000),
        ..config()
    };
    run(radio.configure(&near)).unwrap();
    assert!(!sim.chip().commands().contains(&0x98));
    let far = RadioConfig {
        frequency: Hertz(915_000_000),
        ..config()
    };
    run(radio.configure(&far)).unwrap();
    assert_eq!(sim.chip().settings.image, [0xE1, 0xE9]);
    assert_eq!(sim.chip().resets, resets);
    // Small steps add up: it counts from the last calibration, not the last setting.
    for hz in (0..=20).map(|mhz| 915_000_000 - mhz * 1_000_000) {
        run(radio.configure(&RadioConfig {
            frequency: Hertz(hz),
            ..config()
        }))
        .unwrap();
    }
    assert_eq!(sim.chip().settings.image, [0xDD, 0xE1]);
}

#[test]
fn crystal_is_tried_when_the_oscillator_does_not_start() {
    let sim = Sim::new();
    sim.chip().faults.no_tcxo = true;
    let mut radio = driver(&sim);
    run(radio.configure(&config())).unwrap();
    assert!(sim.chip().settings.tcxo.is_empty());
    assert_eq!(
        {
            let chip = sim.chip();
            (chip.resets, chip.mode)
        },
        (2, Mode::Rx)
    );
}

#[test]
fn wrong_chip_is_refused() {
    let sim = Sim::new();
    sim.chip().faults.wrong_version = true;
    assert_eq!(run(driver(&sim).configure(&config())), Err(Error::NoChip));
}

// ---- Receiving ----

#[test]
fn a_frame_is_received() {
    let sim = Sim::new();
    let mut radio = build(&sim, false, Duration::ZERO, Db::from_whole(17));
    run(radio.configure(&config())).unwrap();
    assert!(ready(radio.wait()).is_none());
    // Average -50 dBm, SNR -7.25 dB, signal -101.5 dBm.
    sim.chip()
        .set_packet_status([100, (-29_i8).cast_unsigned(), 203]);
    let data = pattern(40, 3);
    assert!(sim.chip().receive(&data));
    run(radio.wait());

    let (event, frame) = service(&mut radio);
    assert_eq!(event, Ok(received(40)));
    assert_eq!(frame.bytes(), data);
    assert_eq!(frame.snr, Db(-29));
    assert_eq!(frame.rssi, Dbm(-406) - Db::from_whole(17));
    assert_eq!(sim.chip().mode, Mode::Rx);
    assert!(ready(radio.wait()).is_none());
}

#[test]
fn rx_reads_start_pointer() {
    let (sim, mut radio) = receiving(&config());
    // Two packets before the first read: the chip reports the last one.
    for (first, second) in [
        (10, 20),
        (200, 100),
        (255, 255),
        (255, 1),
        (156, 100),
        (157, 100),
    ] {
        let data = pattern(second, 99);
        assert!(sim.chip().receive(&pattern(first, 1)));
        assert!(sim.chip().receive(&data));
        let (event, frame) = service(&mut radio);
        assert_eq!(event, Ok(received(second)));
        assert_eq!(frame.bytes(), data, "{second} bytes at {first}");
    }
}

#[test]
fn every_length_is_received() {
    let (sim, mut radio) = receiving(&config());
    for len in 1..=MAX_FRAME {
        let data = pattern(len, 5);
        assert!(sim.chip().receive(&data));
        let (event, frame) = service(&mut radio);
        assert_eq!((event, frame.bytes()), (Ok(received(len)), &data[..]));
    }
}

#[test]
fn no_crc_header_is_damaged() {
    let (sim, mut radio) = receiving(&config());
    assert!(sim.chip().receive_with(&[1; 30], HEADER_VALID, false));
    assert_eq!(service(&mut radio).0, Ok(damaged(30)));
    assert_eq!(sim.chip().mode, Mode::Rx);
}

#[test]
fn crc_error_is_damaged() {
    let (sim, mut radio) = receiving(&config());
    for (flags, event) in [
        (HEADER_VALID | CRC_ERROR, damaged(30)),
        (CRC_ERROR, damaged(30)),
        (HEADER_ERROR, damaged(30)),
        // RadioLib believes the packet if a header was valid.
        (HEADER_ERROR | HEADER_VALID, received(30)),
    ] {
        assert!(sim.chip().receive_with(&[1; 30], flags, true));
        assert_eq!(service(&mut radio).0, Ok(event), "{flags:04X}");
        assert_eq!(sim.chip().mode, Mode::Rx);
    }
}

#[test]
fn len_zero_ignored() {
    let (sim, mut radio) = receiving(&config());
    assert!(sim.chip().receive(&[]));
    run(radio.wait());
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
    assert!(!sim.dio1());
    assert_eq!(sim.chip().mode, Mode::Rx);
}

#[test]
fn service_clears_all_routed_flags() {
    let quiet = |sim: &Sim, radio: &mut Driver, what: &str| {
        assert!(!sim.dio1(), "{what}");
        assert!(ready(radio.wait()).is_none(), "{what}");
        assert_eq!(service(radio).0, Ok(RadioEvent::Idle), "{what}");
    };
    let (sim, mut radio) = receiving(&config());
    for (flags, has_crc) in [
        (PREAMBLE | HEADER_VALID, true),
        (PREAMBLE | HEADER_VALID, false),
        (PREAMBLE | HEADER_VALID | CRC_ERROR, true),
        (PREAMBLE | HEADER_ERROR, true),
    ] {
        for len in [0, 1, 255] {
            assert!(sim.chip().receive_with(&vec![9; len], flags, has_crc));
            assert!(sim.dio1());
            service(&mut radio).0.unwrap();
            quiet(&sim, &mut radio, "a packet");
        }
    }
    run(radio.transmit(&[1, 2, 3], Access::Force)).unwrap();
    sim.advance(Duration::from_secs(1));
    assert!(sim.dio1());
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxDone));
    quiet(&sim, &mut radio, "a transmission");

    sim.chip().faults.tx_never_ends = true;
    run(radio.transmit(&[1, 2, 3], Access::Force)).unwrap();
    sim.advance(Duration::from_secs(10));
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxFailed));
    quiet(&sim, &mut radio, "a failed transmission");
    sim.chip().faults.tx_never_ends = false;

    let cad = RadioConfig {
        cad: true,
        ..config()
    };
    run(radio.configure(&cad)).unwrap();
    for never_ends in [false, true] {
        sim.chip().signal_in_scan = true;
        sim.chip().faults.cad_never_ends = never_ends;
        assert_eq!(
            run(radio.transmit(&[1], Access::IfClear)),
            Ok(TxStart::Busy)
        );
        quiet(&sim, &mut radio, "a busy channel");
    }

    // An error ends in a state where DIO1 is ignored.
    assert!(sim.chip().receive(&[1; 9]));
    sim.chip().faults.spi_error_at = Some(0x13);
    assert_eq!(service(&mut radio).0, Err(Error::Spi));
    assert!(ready(radio.wait()).is_none());
}

#[test]
fn a_frame_is_reported_even_if_receiving_does_not_start_again() {
    let (sim, mut radio) = receiving(&config());
    assert!(sim.chip().receive(&[7; 12]));
    sim.chip().faults.refuse = Some((0x82, 1));
    let (event, frame) = service(&mut radio);
    assert_eq!((event, frame.bytes()), (Ok(received(12)), &[7; 12][..]));
    // The error comes at once with the next call, and only once.
    run(radio.wait());
    assert!(matches!(
        service(&mut radio).0,
        Err(Error::Refused { opcode: 0x82, .. })
    ));
    assert!(ready(radio.wait()).is_none());
    run(radio.configure(&config())).unwrap();
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
}

#[test]
fn wait_can_be_dropped() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().silent = true;
    for _ in 0..100 {
        assert!(ready(radio.wait()).is_none());
    }
    assert!(sim.chip().receive(&[1; 4]));
    // The event stays until it is read, however often somebody looks.
    for _ in 0..3 {
        run(radio.wait());
    }
    sim.chip().silent = false;
    assert_eq!(service(&mut radio).0, Ok(received(4)));
}

#[test]
fn a_broken_dio1_is_reported() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().faults.dio1_error = true;
    run(radio.wait());
    assert_eq!(service(&mut radio).0, Err(Error::Pin));
    assert!(ready(radio.wait()).is_none());
}

// ---- Is a packet arriving ----

#[test]
fn arriving_follows_the_flags() {
    let (sim, mut radio) = receiving(&config());
    assert_eq!(run(radio.arriving()), Ok(false));
    sim.chip().irq = PREAMBLE;
    assert_eq!(run(radio.arriving()), Ok(true));
    sim.advance(Duration::from_millis(150));
    sim.chip().irq = PREAMBLE | HEADER_VALID;
    assert_eq!(run(radio.arriving()), Ok(true));
    // A packet that has ended does not count, though its header flag is still up.
    sim.chip().irq |= RX_DONE;
    assert_eq!(run(radio.arriving()), Ok(false));
    assert_eq!(sim.chip().irq, PREAMBLE | HEADER_VALID | RX_DONE);
}

#[test]
fn old_flags_are_cleared_but_never_the_end_of_a_packet() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().irq = PREAMBLE | CRC_ERROR;
    assert_eq!(run(radio.arriving()), Ok(true));
    sim.advance(Duration::from_millis(183));
    assert_eq!(run(radio.arriving()), Ok(false));
    assert_eq!(sim.chip().irq, CRC_ERROR);
    assert_eq!(sim.chip().mode, Mode::Rx);
}

#[test]
fn arriving_leaves_a_radio_alone_that_does_not_receive() {
    let sim = Sim::new();
    let mut radio = driver(&sim);
    sim.chip().silent = true;
    assert_eq!(run(radio.arriving()), Ok(false));
    sim.chip().silent = false;
    run(radio.configure(&config())).unwrap();
    run(radio.transmit(&[1], Access::Force)).unwrap();
    sim.chip().silent = true;
    assert_eq!(run(radio.arriving()), Ok(false));
    sim.chip().silent = false;
    run(radio.sleep()).unwrap();
    sim.chip().silent = true;
    assert_eq!(run(radio.arriving()), Ok(false));
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::NotReceiving);
    run(radio.recalibrate()).unwrap();
}

// ---- Sending ----

#[test]
fn a_frame_is_sent() {
    let (sim, mut radio) = receiving(&config());
    let data = pattern(100, 8);
    let airtime = time_on_air(&config().lora, 100);
    let start = run(radio.transmit(&data, Access::IfClear)).unwrap();
    assert_eq!(start, TxStart::Started { airtime });
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
    assert!(ready(radio.wait()).is_none());
    sim.advance(Duration::from_millis(100));
    run(radio.wait());
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxDone));
    assert_eq!(sim.chip().sent, std::slice::from_ref(&data));
    assert_eq!(sim.chip().mode, Mode::Rx);

    let chip = sim.chip();
    let log = &chip.log;
    let mut load = vec![0x0E, 0x00];
    load.extend(&data);
    let transmit = position(log, &Event::FrontEnd(FrontEndMode::Transmit));
    let loaded = position(log, &Event::Spi(load));
    let started = position(log, &Event::Spi(vec![0x83, 0, 0, 0]));
    let receive = position(log, &Event::FrontEnd(FrontEndMode::Receive));
    assert!(transmit < loaded && loaded < started && started < receive);
    let standby = Event::Spi(vec![0x80, 0]);
    assert!(position(log, &standby) < transmit);
    assert!(log[started..receive].contains(&standby));
}

#[test]
fn wrong_lengths_do_nothing() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().silent = true;
    for frame in [&[][..], &[0; 256]] {
        for access in [Access::IfClear, Access::Force] {
            assert_eq!(run(radio.transmit(frame, access)), Err(Error::BadLength));
        }
    }
    sim.chip().silent = false;
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
}

#[test]
fn a_second_transmission_does_not_cut_off_the_first() {
    let (sim, mut radio) = receiving(&config());
    run(radio.transmit(&[1; 10], Access::Force)).unwrap();
    sim.chip().silent = true;
    assert_eq!(
        run(radio.transmit(&[2; 10], Access::Force)),
        Err(Error::NotReceiving)
    );
    sim.chip().silent = false;
    sim.advance(Duration::from_secs(1));
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxDone));
    assert_eq!(sim.chip().sent, [[1; 10]]);
}

#[test]
fn modulation_quality_follows_the_bandwidth() {
    for bandwidth in LoraParams::BANDWIDTHS {
        let lora = LoraParams {
            bandwidth,
            ..config().lora
        };
        let (sim, mut radio) = receiving(&RadioConfig { lora, ..config() });
        sim.chip().registers[0x0889] = 0x05;
        run(radio.transmit(&[1], Access::Force)).unwrap();
        let expected = if bandwidth == Hertz(500_000) {
            0x01
        } else {
            0x05
        };
        assert_eq!(sim.chip().registers[0x0889], expected);
    }
}

#[test]
fn checks_before_sending() {
    let (sim, mut radio) = receiving(&config());
    // A packet that is arriving, or has ended and was not read, is not destroyed.
    for flags in [
        PREAMBLE,
        PREAMBLE | HEADER_VALID,
        RX_DONE,
        RX_DONE | HEADER_VALID,
    ] {
        sim.chip().irq = flags;
        assert_eq!(
            run(radio.transmit(&[1], Access::IfClear)),
            Ok(TxStart::Busy)
        );
        assert_eq!(sim.irq_and_mode(), (flags, Mode::Rx));
    }
    sim.chip().irq = PREAMBLE;
    assert!(matches!(
        run(radio.transmit(&[1], Access::Force)),
        Ok(TxStart::Started { .. })
    ));
}

#[test]
fn threshold_is_above_the_noise_floor() {
    let (sim, mut radio) = receiving(&RadioConfig {
        int_thresh: 10,
        ..config()
    });
    // Nothing has been measured, so the floor is 0, as in stock.
    sim.chip().rssi_now = 2;
    run(radio.transmit(&[1], Access::IfClear)).unwrap();
    sim.advance(Duration::from_secs(1));
    service(&mut radio).0.unwrap();

    measure_noise(&sim, &mut radio, 220);
    assert_eq!(
        run(radio.check()).unwrap().noise_floor,
        Some(Dbm::from_whole(-110))
    );
    sim.chip().rssi_now = 199;
    assert_eq!(
        run(radio.transmit(&[1], Access::IfClear)),
        Ok(TxStart::Busy)
    );
    assert_eq!(sim.chip().mode, Mode::Rx);
    sim.chip().rssi_now = 200;
    assert!(matches!(
        run(radio.transmit(&[1], Access::IfClear)),
        Ok(TxStart::Started { .. })
    ));
}

fn measure_noise(sim: &Sim, radio: &mut Driver, raw: u8) {
    sim.chip().rssi_now = raw;
    for _ in 0..20 {
        assert_eq!(service(radio).0, Ok(RadioEvent::Idle));
        sim.advance(Duration::from_millis(250));
    }
}

#[test]
fn noise_is_not_measured_while_a_packet_arrives() {
    let (sim, mut radio) = receiving(&config());
    for _ in 0..40 {
        sim.chip().irq = PREAMBLE | HEADER_VALID;
        assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
        sim.advance(Duration::from_millis(50));
    }
    let asked = |e: &Event| matches!(e, Event::Spi(bytes) if bytes[0] == 0x15);
    assert!(!sim.chip().log.iter().any(asked));
    assert_eq!(run(radio.check()).unwrap().noise_floor, None);
}

#[test]
fn a_noise_floor_is_forgotten_when_reception_changes() {
    let (sim, mut radio) = receiving(&config());
    measure_noise(&sim, &mut radio, 220);
    let floor = |radio: &mut Driver| run(radio.check()).unwrap().noise_floor;
    run(radio.configure(&RadioConfig {
        power: Dbm(0),
        ..config()
    }))
    .unwrap();
    assert!(floor(&mut radio).is_some());
    run(radio.configure(&RadioConfig {
        fem_rx_gain: false,
        ..config()
    }))
    .unwrap();
    assert_eq!(floor(&mut radio), None);
}

#[test]
fn a_scan_decides() {
    let cad = RadioConfig {
        cad: true,
        ..config()
    };
    let (sim, mut radio) = receiving(&cad);
    sim.chip().signal_in_scan = true;
    assert_eq!(
        run(radio.transmit(&[1], Access::IfClear)),
        Ok(TxStart::Busy)
    );
    assert_eq!(sim.chip().mode, Mode::Rx);
    let scan = Event::Spi(vec![0x88, 0x02, 21, 10, 0, 0, 0, 0]);
    assert!(sim.chip().log.contains(&scan));

    sim.chip().log.clear();
    assert!(matches!(
        run(radio.transmit(&[1], Access::Force)),
        Ok(TxStart::Started { .. })
    ));
    assert!(!sim.chip().log.contains(&scan));
    sim.advance(Duration::from_secs(1));
    service(&mut radio).0.unwrap();

    sim.chip().signal_in_scan = false;
    assert!(matches!(
        run(radio.transmit(&[1], Access::IfClear)),
        Ok(TxStart::Started { .. })
    ));
    assert!(sim.chip().log.contains(&scan));
}

#[test]
fn cad_never_finishes_is_busy() {
    for sf in 5..=12 {
        let lora = LoraParams {
            sf,
            ..config().lora
        };
        let (sim, mut radio) = receiving(&RadioConfig {
            cad: true,
            lora,
            ..config()
        });
        sim.chip().faults.cad_never_ends = true;
        let before = sim.clock_us();
        assert_eq!(
            run(radio.transmit(&[1], Access::IfClear)),
            Ok(TxStart::Busy)
        );
        let took = sim.clock_us() - before;
        let symbols = 4 * (16 << sf);
        assert!(
            (symbols + 20_000..symbols + 45_000).contains(&took),
            "SF{sf}: {took} µs"
        );
        assert_eq!(sim.chip().mode, Mode::Rx);
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    }
}

#[test]
fn a_transmission_that_never_ends_fails_in_time() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().faults.tx_never_ends = true;
    let TxStart::Started { airtime } = run(radio.transmit(&[1; 50], Access::Force)).unwrap() else {
        panic!("not started");
    };
    let limit = Duration::from_micros(airtime.as_micros() * 3 / 2) + Duration::from_millis(50);
    sim.advance(limit - Duration::from_millis(1));
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
    sim.advance(Duration::from_millis(2));
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxFailed));
    assert_eq!(sim.chip().mode, Mode::Rx);
}

#[test]
fn a_frame_that_is_reported_late_was_still_sent() {
    let (sim, mut radio) = receiving(&config());
    run(radio.transmit(&[1; 50], Access::Force)).unwrap();
    sim.advance(Duration::from_secs(60));
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::TxDone));
}

#[test]
fn a_refused_transmission_goes_back_to_receiving() {
    let (sim, mut radio) = receiving(&config());
    for opcode in [0x8C, 0x08, 0x0E, 0x83] {
        sim.chip().faults.refuse = Some((opcode, 1));
        let error = run(radio.transmit(&[1], Access::Force)).unwrap_err();
        assert!(
            matches!(error, Error::Refused { opcode: o, .. } if o == opcode),
            "{error:?}"
        );
        assert_eq!(sim.chip().mode, Mode::Rx);
        assert!(sim.chip().receive(&[5; 5]));
        assert_eq!(service(&mut radio).0, Ok(received(5)));
    }
    assert!(sim.chip().sent.is_empty());
}

/// The front end of the simulation fails the test if the chip still sends.
#[test]
fn a_chip_that_does_not_stop_is_held_in_reset_before_the_front_end_turns() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().faults.tx_never_ends = true;
    run(radio.transmit(&[1], Access::Force)).unwrap();
    sim.chip().log.clear();
    sim.advance(Duration::from_secs(9));
    sim.chip().faults.spi_error = true;
    assert_eq!(service(&mut radio).0, Err(Error::Spi));
    let chip = sim.chip();
    assert!(chip.is_dead());
    assert!(
        position(&chip.log, &Event::ResetLow)
            < position(&chip.log, &Event::FrontEnd(FrontEndMode::Receive))
    );
}

// ---- Faults ----

#[test]
fn busy_stuck_high_returns_error() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().faults.busy_stuck = true;
    let before = sim.clock_us();
    assert_eq!(run(radio.arriving()), Err(Error::Busy));
    assert_eq!(service(&mut radio).0, Err(Error::Busy));
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::NoAnswer);
    assert!(sim.clock_us() - before < 100_000);

    let before = sim.clock_us();
    assert_eq!(run(radio.configure(&config())), Err(Error::Busy));
    assert_eq!(run(radio.reset()), Err(Error::Busy));
    assert!(sim.clock_us() - before < 2_500_000);
    sim.chip().faults.busy_stuck = false;
    run(radio.reset()).unwrap();
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
}

/// Most waits are short, and must not depend on a timer.
#[test]
fn short_waits_do_not_use_the_timer() {
    let sim = Sim::new();
    let late = Duration::from_millis(500);
    let mut radio = build(&sim, false, late, Db(0));
    // Even though every pause takes half a second, no wait is taken for a stuck chip.
    run(radio.configure(&config())).unwrap();
    assert!(sim.chip().receive(&[1; 20]));
    let before = sim.clock_us();
    assert_eq!(service(&mut radio).0, Ok(received(20)));
    // Only the start of the oscillator, for receiving again.
    assert!(sim.clock_us() - before < 510_000);
}

#[test]
fn chip_absent_ff_and_00() {
    for level in [0x00, 0xFF] {
        let sim = Sim::new();
        sim.chip().faults.miso = Some(level);
        let mut radio = driver(&sim);
        assert_eq!(run(radio.configure(&config())), Err(Error::NoChip));
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::NoAnswer);

        // The line breaks while the radio works. It must not read as a packet.
        let (sim, mut radio) = receiving(&config());
        sim.chip().faults.miso = Some(level);
        assert_eq!(run(radio.arriving()), Err(Error::NoChip));
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::NoAnswer);
        assert_eq!(service(&mut radio).0, Err(Error::NoChip));
        sim.chip().faults.miso = None;
        run(radio.reset()).unwrap();
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    }
}

#[test]
fn configure_failure_is_faulted() {
    // Each command in turn is refused, during a start and during a change.
    let opcodes = [
        0x80, 0x07, 0x8F, 0x8A, 0x93, 0x02, 0x89, 0x96, 0x9D, 0x0D, 0x8B, 0x8C, 0x98, 0x86, 0x95,
        0x8E, 0x08, 0x82,
    ];
    for opcode in opcodes {
        let sim = Sim::new();
        let mut radio = driver(&sim);
        sim.chip().faults.refuse = Some((opcode, u32::MAX));
        assert!(run(radio.configure(&config())).is_err(), "{opcode:02X}");
        is_faulted(&sim, &mut radio);
        sim.chip().faults.refuse = None;
        run(radio.configure(&config())).unwrap();
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    }
    for opcode in [
        0x80, 0x07, 0x8F, 0x02, 0x0D, 0x8B, 0x8C, 0x98, 0x86, 0x95, 0x8E, 0x08, 0x82,
    ] {
        let (sim, mut radio) = receiving(&config());
        sim.chip().faults.refuse = Some((opcode, 1));
        let far = RadioConfig {
            frequency: Hertz(433_000_000),
            ..config()
        };
        assert!(run(radio.configure(&far)).is_err(), "{opcode:02X}");
        is_faulted(&sim, &mut radio);
        // A reset brings the settings that were asked for.
        run(radio.reset()).unwrap();
        assert_eq!(sim.chip().settings.image, [0x6B, 0x6F]);
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    }
}

fn is_faulted(sim: &Sim, radio: &mut Driver) {
    assert_ne!(sim.chip().mode, Mode::Rx);
    sim.chip().silent = true;
    assert!(ready(radio.wait()).is_none());
    assert_eq!(service(radio).0, Ok(RadioEvent::Idle));
    assert_eq!(
        run(radio.transmit(&[1], Access::Force)),
        Err(Error::NotReceiving)
    );
    assert_eq!(run(radio.arriving()), Ok(false));
    sim.chip().silent = false;
}

#[test]
fn settings_the_chip_does_not_have_stop_the_radio() {
    let (sim, mut radio) = receiving(&config());
    let lora = LoraParams {
        bandwidth: Hertz(100_000),
        ..config().lora
    };
    let wrong = RadioConfig { lora, ..config() };
    assert_eq!(run(radio.configure(&wrong)), Err(Error::BadSettings));
    is_faulted(&sim, &mut radio);
    // The last settings are the last good ones.
    run(radio.reset()).unwrap();
    assert_eq!(sim.chip().settings.modulation, [0x08, 0x03, 0x01, 0x00]);
}

#[test]
fn deaf_chip_is_an_error() {
    let sim = Sim::new();
    sim.chip().faults.deaf = true;
    let mut radio = driver(&sim);
    assert!(matches!(
        run(radio.configure(&config())),
        Err(Error::Refused { opcode: 0x82, .. })
    ));
}

// ---- Health ----

#[test]
fn check_reads_only() {
    let (sim, mut radio) = receiving(&config());
    sim.chip().irq = PREAMBLE;
    let registers = sim.chip().registers.clone();
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    let chip = sim.chip();
    assert!(chip.commands().is_empty());
    assert_eq!((chip.irq, &chip.registers), (PREAMBLE, &registers));
}

#[test]
fn check_finds_each_fault() {
    let verdict = |radio: &mut Driver| run(radio.check()).unwrap().verdict;

    let (sim, mut radio) = receiving(&config());
    sim.chip().mode = Mode::Standby;
    assert_eq!(verdict(&mut radio), Verdict::NotReceiving);
    run(radio.configure(&config())).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);

    sim.chip().device_errors = 0x0040;
    let health = run(radio.check()).unwrap();
    assert_eq!(
        (health.verdict, health.device_errors),
        (Verdict::NotReceiving, 0x0040)
    );
    run(radio.configure(&config())).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);

    sim.chip().registers[0x0741] = 0x44;
    assert_eq!(verdict(&mut radio), Verdict::ConfigLost);
    run(radio.reset()).unwrap();
    assert_eq!(verdict(&mut radio), Verdict::Ok);

    // The sync word after a reset is the right one, so it alone would not show this.
    sim.chip().restart_by_itself();
    assert_eq!(verdict(&mut radio), Verdict::ConfigLost);
}

#[test]
fn second_reset_cuts_power_if_possible() {
    for possible in [true, false] {
        let sim = Sim::new();
        let mut radio = build(&sim, possible, Duration::ZERO, Db(0));
        run(radio.configure(&config())).unwrap();
        let cuts = || sim.chip().power_cuts;

        run(radio.reset()).unwrap();
        assert_eq!(cuts(), 0);
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
        run(radio.reset()).unwrap();
        assert_eq!(cuts(), 0, "the check in between was good");

        sim.chip().mode = Mode::Standby;
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::NotReceiving);
        run(radio.reset()).unwrap();
        assert_eq!(cuts(), u32::from(possible));
        run(radio.reset()).unwrap();
        assert_eq!(cuts(), 2 * u32::from(possible));
        assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
        run(radio.reset()).unwrap();
        assert_eq!(cuts(), 2 * u32::from(possible));
    }
}

#[test]
fn reset_restores_and_receives() {
    let (sim, mut radio) = receiving(&config());
    let before = sim.chip().settings.clone();
    sim.chip().faults.resets_needed = 2;
    assert_eq!(run(radio.reset()), Err(Error::NoChip));
    run(radio.reset()).unwrap();
    assert_eq!(sim.chip().settings, before);
    assert_eq!(sim.chip().mode, Mode::Rx);
}

#[test]
fn reset_before_any_settings_only_starts_the_chip() {
    let sim = Sim::new();
    let mut radio = driver(&sim);
    run(radio.reset()).unwrap();
    assert_eq!(sim.chip().mode, Mode::Standby);
    sim.chip().silent = true;
    assert_eq!(
        run(radio.transmit(&[1], Access::Force)),
        Err(Error::NotReceiving)
    );
}

#[test]
fn recalibrate_skips_when_receiving() {
    let (sim, mut radio) = receiving(&config());
    for flags in [
        PREAMBLE,
        PREAMBLE | HEADER_VALID,
        RX_DONE,
        RX_DONE | HEADER_VALID,
    ] {
        sim.chip().irq = flags;
        run(radio.recalibrate()).unwrap();
        assert_eq!(sim.irq_and_mode(), (flags, Mode::Rx));
        assert!(sim.chip().commands().is_empty());
    }
    run(radio.transmit(&[1], Access::Force)).unwrap();
    run(radio.recalibrate()).unwrap();
    assert_eq!(sim.chip().mode, Mode::Tx);
}

#[test]
fn recalibrate_restores_image_and_patch() {
    let (sim, mut radio) = receiving(&config());
    measure_noise(&sim, &mut radio, 220);
    let settings = sim.chip().settings.clone();
    let registers = sim.chip().registers.clone();
    sim.chip().log.clear();
    run(radio.recalibrate()).unwrap();

    let chip = sim.chip();
    assert_eq!(chip.settings, settings);
    assert_eq!(chip.registers, registers);
    assert_eq!(chip.registers[0x08B5] & 1, 1);
    assert_eq!((chip.mode, chip.device_errors), (Mode::Rx, 0));
    let commands = chip.commands();
    let at = |opcode| commands.iter().position(|c| *c == opcode).unwrap();
    assert!(at(0x84) < at(0x89) && at(0x89) < at(0x98) && at(0x98) < at(0x82));
    drop(chip);
    let health = run(radio.check()).unwrap();
    assert_eq!((health.verdict, health.noise_floor), (Verdict::Ok, None));
}

#[test]
fn sleep_and_wake() {
    let (sim, mut radio) = receiving(&config());
    run(radio.sleep()).unwrap();
    assert_eq!(sim.chip().mode, Mode::ColdSleep);
    assert_eq!(sim.chip().log.last(), Some(&Event::Spi(vec![0x84, 0x00])));
    assert!(sim.chip().log.contains(&Event::FrontEnd(FrontEndMode::Off)));
    sim.chip().silent = true;
    run(radio.sleep()).unwrap();
    assert!(ready(radio.wait()).is_none());
    assert_eq!(service(&mut radio).0, Ok(RadioEvent::Idle));
    sim.chip().silent = false;
    run(radio.configure(&config())).unwrap();
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);

    run(radio.sleep()).unwrap();
    run(radio.reset()).unwrap();
    assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    // Also before any settings.
    let sim = Sim::new();
    run(driver(&sim).sleep()).unwrap();
    assert_eq!(sim.chip().mode, Mode::ColdSleep);
}

#[test]
fn works_with_another_front_end() {
    let sim = Sim::new();
    let front_end = MockFrontEnd::new(Db::from_whole(12), None);
    let mut radio = Sx126x::new(bus(&sim, Duration::ZERO), front_end.clone(), WIRING);
    let applied = run(radio.configure(&config())).unwrap();
    assert_eq!(applied.fem_rx_gain, None);
    run(radio.transmit(&[1], Access::Force)).unwrap();
    assert_eq!(front_end.mode(), FrontEndMode::Transmit);
    sim.advance(Duration::from_secs(1));
    run(radio.service(&mut Frame::new())).unwrap();
    assert_eq!(front_end.mode(), FrontEndMode::Receive);
}

// ---- Everything at once ----

#[derive(Clone, Copy, Debug)]
enum Step {
    Service,
    Configure,
    Transmit(bool),
    Arriving,
    Check,
    Recalibrate,
    Reset,
    Sleep,
    Packet(u8, bool),
    Preamble,
    Time(u16),
    Fault(u8),
    Heal,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        6 => Just(Step::Service),
        1 => Just(Step::Configure),
        3 => any::<bool>().prop_map(Step::Transmit),
        1 => Just(Step::Arriving),
        1 => Just(Step::Check),
        1 => Just(Step::Recalibrate),
        1 => Just(Step::Reset),
        1 => Just(Step::Sleep),
        3 => any::<(u8, bool)>().prop_map(|(len, crc)| Step::Packet(len, crc)),
        1 => Just(Step::Preamble),
        3 => any::<u16>().prop_map(Step::Time),
        1 => (0..8_u8).prop_map(Step::Fault),
        2 => Just(Step::Heal),
    ];
    proptest::collection::vec(step, 1..80)
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(3_000) })]

    /// Any calls in any order, with faults: the simulated chip sees no forbidden command,
    /// no call hangs, DIO1 never stays up after `service`, and a reset cures all.
    #[test]
    fn any_order_of_calls(steps in steps(), cad: bool) {
        let sim = Sim::new();
        let mut radio = driver(&sim);
        let config = RadioConfig { cad, int_thresh: 10, ..config() };
        run(radio.configure(&config)).unwrap();
        for step in steps {
            match step {
                Step::Service => {
                    let sending = sim.chip().mode == Mode::Tx;
                    let _ = service(&mut radio);
                    if !sending && ready(radio.wait()).is_some() {
                        // Only an error that came late, and it ends the noise.
                        prop_assert!(service(&mut radio).0.is_err());
                        prop_assert!(ready(radio.wait()).is_none());
                    }
                }
                Step::Configure => drop(run(radio.configure(&config))),
                Step::Transmit(force) => {
                    let access = if force { Access::Force } else { Access::IfClear };
                    let _ = run(radio.transmit(&[1; 20], access));
                }
                Step::Arriving => drop(run(radio.arriving())),
                Step::Check => drop(run(radio.check())),
                Step::Recalibrate => drop(run(radio.recalibrate())),
                Step::Reset => drop(run(radio.reset())),
                Step::Sleep => drop(run(radio.sleep())),
                Step::Packet(len, crc) => {
                    sim.chip().receive_with(&vec![1; len.into()], HEADER_VALID, crc);
                }
                Step::Preamble => {
                    let mut chip = sim.chip();
                    if chip.mode == Mode::Rx {
                        chip.irq |= PREAMBLE;
                    }
                }
                Step::Time(ms) => sim.advance(Duration::from_millis(ms.into())),
                Step::Fault(which) => {
                    let mut chip = sim.chip();
                    let faults = &mut chip.faults;
                    match which {
                        0 => faults.busy_stuck = true,
                        1 => faults.miso = Some(0x00),
                        2 => faults.miso = Some(0xFF),
                        3 => faults.spi_error = true,
                        4 => faults.refuse = Some((0x82, 1)),
                        5 => faults.cad_never_ends = true,
                        6 => faults.tx_never_ends = true,
                        _ => faults.resets_needed = 1,
                    }
                }
                Step::Heal => sim.chip().faults = Faults::default(),
            }
        }
        sim.chip().faults = Faults::default();
        run(radio.reset()).unwrap();
        prop_assert_eq!(run(radio.check()).unwrap().verdict, Verdict::Ok);
    }
}
