extern crate std;

use std::vec;
use std::vec::Vec;

use amigo_proto::Position;
use amigo_radio::Duration;
use amigo_stock::{Functions, Version};

use super::*;
use crate::types::EpochSecs;

const START: Instant = Instant::from_micros(1_000_000);

fn set(channel: u8, reading: Reading) -> TelemetryUpdate<'static> {
    TelemetryUpdate::Set {
        channel,
        reading,
        category: Category::Environment,
        max_age: None,
    }
}

fn written(telemetry: &Telemetry, allowed: u8, board: BoardState, now: Instant) -> Vec<u8> {
    let mut answer = Answer::new(EpochSecs(0), 167);
    telemetry.write(&mut answer, Allowed(allowed), &board, now);
    answer.as_slice()[4..].to_vec()
}

#[track_caller]
fn same(make: impl Fn(f32) -> Reading, values: &[f64]) {
    let stock = Functions::open(Version::Current).unwrap();
    for value in values {
        let reading = make(*value as f32);
        let expected = stock.telemetry(7, reading.kind().code(), [*value, 0.0, 0.0]);
        let ours = encode(7, reading).unwrap();
        assert_eq!(ours.as_slice(), expected.unwrap(), "{reading:?}");
    }
}

const SIGNED: [f64; 12] = [
    0.0, 0.04, 1.0, 3.3, 21.57, 100.05, 320.0, -0.01, -0.1, -1.0, -21.57, -300.3,
];
const UNSIGNED: [f64; 8] = [0.0, 0.3, 0.5, 1.0, 45.5, 63.2, 100.0, 127.5];

#[test]
fn lpp_equals_stock_analog() {
    same(Reading::Analog, &SIGNED);
}

#[test]
fn lpp_equals_stock_generic() {
    same(
        |value| Reading::Generic(value as u32),
        &[0.0, 1.0, 65_536.0, 16_777_216.0],
    );
}

/// MeshCore calculates with an `f32`, which has no room for all digits of a large number.
#[test]
fn large_generic_is_exact() {
    let entry = encode(2, Reading::Generic(16_777_217)).unwrap();
    assert_eq!(entry.as_slice(), [2, 100, 1, 0, 0, 1]);
}

#[test]
fn lpp_equals_stock_presence() {
    same(|value| Reading::Presence(value != 0.0), &[0.0, 1.0]);
}

#[test]
fn lpp_equals_stock_temperature() {
    same(Reading::Temperature, &SIGNED);
}

/// One byte, in steps of half a percent.
#[test]
fn lpp_equals_stock_humidity() {
    same(Reading::Humidity, &UNSIGNED);
    let entry = encode(2, Reading::Humidity(45.5)).unwrap();
    assert_eq!(entry.as_slice(), [2, 104, 91]);
}

#[test]
fn lpp_equals_stock_pressure() {
    same(Reading::Pressure, &[0.0, 300.0, 1013.25, 1100.0]);
}

#[test]
fn lpp_equals_stock_voltage() {
    same(Reading::Voltage, &SIGNED);
}

#[test]
fn lpp_equals_stock_current() {
    same(
        Reading::Current,
        &[0.0, 0.001, 0.25, 1.5, 32.0, -0.001, -0.25, -12.345],
    );
}

#[test]
fn lpp_equals_stock_percentage() {
    same(
        |value| Reading::Percentage(value as u8),
        &[0.0, 1.0, 50.0, 100.0],
    );
}

#[test]
fn lpp_equals_stock_altitude() {
    same(
        Reading::Altitude,
        &[0.0, 0.9, 1.0, 2500.0, 32_000.0, -0.9, -1.0, -430.0],
    );
}

#[test]
fn lpp_equals_stock_distance() {
    same(Reading::Distance, &[0.0, 0.001, 1.25, 4000.0]);
}

#[test]
fn lpp_equals_stock_gps() {
    let stock = Functions::open(Version::Current).unwrap();
    for (latitude, longitude, altitude) in [
        (0, 0, 0.0),
        (47_123_456, 8_765_432, 431.27),
        (-33_856_784, 151_215_297, -12.5),
        (89_999_999, -179_999_999, 8848.86),
    ] {
        let location = Location {
            position: Position {
                latitude,
                longitude,
            },
            altitude,
        };
        let (north, east) = location.position.to_degrees();
        let expected = stock.telemetry(1, 136, [north, east, altitude.into()]);
        let ours = encode(1, Reading::Gps(location)).unwrap();
        assert_eq!(ours.as_slice(), expected.unwrap(), "{location:?}");
    }
}

#[test]
fn no_number_is_left_out() {
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(encode(2, Reading::Temperature(value)).is_none());
    }
}

/// Each category has a bit, and the battery and the chip are always there.
#[test]
fn mask_matrix() {
    let mut telemetry = Telemetry::new();
    let mut add = |channel, category| {
        let update = TelemetryUpdate::Set {
            channel,
            reading: Reading::Percentage(channel),
            category,
            max_age: None,
        };
        assert_eq!(telemetry.update(&update, START), None);
    };
    add(2, Category::Base);
    add(3, Category::Location);
    add(4, Category::Environment);
    let location = Location {
        position: Position {
            latitude: 0,
            longitude: 0,
        },
        altitude: 0.0,
    };
    telemetry.update(&TelemetryUpdate::Location(Some(location)), START);
    let board = BoardState {
        battery_millivolts: Some(3700),
        chip_temperature: Some(25.0),
        ..BoardState::default()
    };
    for mask in 0..8_u8 {
        let mut expected = vec![1, 116, 1, 114];
        if mask & 2 != 0 {
            expected.extend([1, 136, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        for (bit, channel) in [(1, 2), (2, 3), (4, 4)] {
            if mask & bit != 0 {
                expected.extend([channel, 120, channel]);
            }
        }
        expected.extend([1, 103, 0, 250]);
        assert_eq!(written(&telemetry, mask, board, START), expected, "{mask}");
    }
}

/// It keeps its place, so that no other value can take it.
#[test]
fn old_value_is_left_out() {
    let mut telemetry = Telemetry::new();
    let update = TelemetryUpdate::Set {
        channel: 2,
        reading: Reading::Percentage(50),
        category: Category::Base,
        max_age: Some(Duration::from_secs(60)),
    };
    telemetry.update(&update, START);
    let board = BoardState::default();
    let after = |secs| START + Duration::from_secs(secs);
    assert_eq!(written(&telemetry, 7, board, after(60)), [2, 120, 50]);
    assert!(written(&telemetry, 7, board, after(62)).is_empty());

    for channel in 3..2 + TELEMETRY_VALUES as u8 {
        assert_eq!(
            telemetry.update(&set(channel, Reading::Percentage(0)), after(62)),
            None
        );
    }
    let one_more = set(100, Reading::Percentage(0));
    assert_eq!(
        telemetry.update(&one_more, after(62)),
        Some(Note::TelemetryFull)
    );
    // Said once.
    assert_eq!(telemetry.update(&one_more, after(62)), None);
    telemetry.update(&update, after(62));
    assert!(written(&telemetry, 1, board, after(62)).starts_with(&[2, 120, 50]));
    let clear = TelemetryUpdate::Clear {
        channel: 2,
        kind: ReadingKind::Percentage,
    };
    telemetry.update(&clear, after(62));
    assert_eq!(telemetry.update(&one_more, after(62)), None);
    let again = set(101, Reading::Percentage(0));
    assert_eq!(
        telemetry.update(&again, after(62)),
        Some(Note::TelemetryFull)
    );
}

/// Set, clear, set: what comes last counts.
#[test]
fn updates_work_in_their_order() {
    let mut telemetry = Telemetry::new();
    let clear = TelemetryUpdate::Clear {
        channel: 2,
        kind: ReadingKind::Temperature,
    };
    let board = BoardState::default();
    telemetry.update(&set(2, Reading::Temperature(1.0)), START);
    telemetry.update(&clear, START);
    assert!(written(&telemetry, 7, board, START).is_empty());
    telemetry.update(&set(2, Reading::Temperature(2.0)), START);
    telemetry.update(&set(2, Reading::Humidity(2.0)), START);
    telemetry.update(&clear, START);
    telemetry.update(&set(2, Reading::Temperature(3.0)), START);
    let both = [2, 103, 0, 30, 2, 104, 4];
    assert_eq!(written(&telemetry, 7, board, START), both);
}

/// Channel 1 is the node itself, and no sensor has 0.
#[test]
fn own_channel_is_refused() {
    let mut telemetry = Telemetry::new();
    for channel in [0, 1] {
        telemetry.update(&set(channel, Reading::Voltage(1.0)), START);
    }
    assert!(written(&telemetry, 7, BoardState::default(), START).is_empty());
}

/// Values without room are left out whole.
#[test]
fn many_values_are_cut() {
    let mut telemetry = Telemetry::new();
    for channel in 2..2 + TELEMETRY_VALUES as u8 {
        telemetry.update(&set(channel, Reading::Distance(1.0)), START);
    }
    let mut answer = Answer::new(EpochSecs(0), 4 + 6 * 3 + 5);
    telemetry.write(&mut answer, Allowed(7), &BoardState::default(), START);
    assert_eq!(answer.as_slice().len(), 4 + 6 * 3);
}

#[test]
fn sensor_settings_are_kept_by_name() {
    let mut telemetry = Telemetry::new();
    let mut set =
        |name, value| telemetry.update(&TelemetryUpdate::SensorSetting { name, value }, START);
    assert_eq!(set("gps", "on"), None);
    assert_eq!(set("rate", "5"), None);
    assert_eq!(set("gps", "off"), None);
    assert_eq!(set("rate", ""), None);
    assert_eq!(set("none", ""), None);
    let names = ["a", "b", "c", "d", "e", "f", "g"];
    for name in names {
        assert_eq!(set(name, "1"), None);
    }
    assert_eq!(set("h", "1"), Some(Note::SensorSettingsFull));
    assert_eq!(set("h", "1"), None);
    let all: Vec<_> = telemetry.settings().collect();
    assert_eq!(all.len(), SENSOR_SETTINGS);
    assert!(all.contains(&("gps", "off")));
    assert!(!all.iter().any(|(name, _)| *name == "rate" || *name == "h"));
}

/// `Debug` shows no measured values.
#[test]
fn debug_is_short() {
    let mut telemetry = Telemetry::new();
    telemetry.update(&set(2, Reading::Temperature(21.5)), START);
    assert_eq!(
        std::format!("{telemetry:?}"),
        "Telemetry(1 values, 0 settings)"
    );
}
