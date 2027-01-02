//! Measured values: what applications supply, and how it goes on air.
//!
//! MeshCore writes values with CayenneLPP 1.6.1: channel, type, and the value with its high byte
//! first. The sizes here are that library's. MeshCore's own table says 2 bytes for humidity
//! (`LPPDataHelpers.h:91`), but what it sends, and what its readers expect, is one.

use core::fmt;

use amigo_proto::Buf;
use amigo_radio::Instant;

use super::request::Answer;
use crate::airtime::whole;
use crate::event::{BoardState, Category, Location, Note, Reading, ReadingKind, TelemetryUpdate};
use crate::limits::{SENSOR_NAME, SENSOR_SETTINGS, SENSOR_VALUE, TELEMETRY_VALUES};
use crate::types::{ShortStr, Uptime};

/// The channel for what belongs to the node itself (`SensorManager.h:10`).
const SELF: u8 = 1;

/// Which values somebody may see (`SensorManager.h:6-8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Allowed(pub u8);

impl Allowed {
    pub const BASE: Self = Self(1);
    pub const LOCATION: Self = Self(2);

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    const fn has(self, category: Category) -> bool {
        let bit = match category {
            Category::Base => 1,
            Category::Location => 2,
            Category::Environment => 4,
        };
        self.0 & bit != 0
    }
}

#[derive(Clone, Copy)]
struct Value {
    channel: u8,
    reading: Reading,
    category: Category,
    until: Option<Uptime>,
}

#[derive(Clone, Copy)]
struct SensorSetting {
    name: ShortStr<SENSOR_NAME>,
    value: ShortStr<SENSOR_VALUE>,
}

/// What applications have supplied.
pub(super) struct Telemetry {
    /// A value keeps its place until it is cleared, also when it is too old.
    values: [Option<Value>; TELEMETRY_VALUES],
    pub location: Option<Location>,
    settings: [Option<SensorSetting>; SENSOR_SETTINGS],
    /// It was said that there is no place, and none was found since.
    values_full: bool,
    settings_full: bool,
}

/// Without the values, like [`TelemetryUpdate`].
impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let values = self.values.iter().flatten().count();
        let settings = self.settings.iter().flatten().count();
        write!(f, "Telemetry({values} values, {settings} settings)")
    }
}

impl Telemetry {
    pub const fn new() -> Self {
        Self {
            values: [None; TELEMETRY_VALUES],
            location: None,
            settings: [None; SENSOR_SETTINGS],
            values_full: false,
            settings_full: false,
        }
    }

    /// Returns what the operator should know.
    pub fn update(&mut self, update: &TelemetryUpdate<'_>, now: Instant) -> Option<Note> {
        match *update {
            TelemetryUpdate::Set {
                channel,
                reading,
                category,
                max_age,
            } => {
                let value = Value {
                    channel,
                    reading,
                    category,
                    until: max_age.map(|age| Uptime::at(now + age)),
                };
                return self.set(value);
            }
            TelemetryUpdate::Clear { channel, kind } => {
                if let Some(place) = self.place(channel, kind) {
                    *place = None;
                }
            }
            TelemetryUpdate::Location(location) => self.location = location,
            TelemetryUpdate::SensorSetting { name, value } => return self.setting(name, value),
        }
        None
    }

    fn place(&mut self, channel: u8, kind: ReadingKind) -> Option<&mut Option<Value>> {
        let is_it = |value: &Value| (value.channel, value.reading.kind()) == (channel, kind);
        let mut places = self.values.iter_mut();
        places.find(|place| place.as_ref().is_some_and(is_it))
    }

    fn set(&mut self, value: Value) -> Option<Note> {
        if value.channel <= SELF {
            return None;
        }
        if let Some(place) = self.place(value.channel, value.reading.kind()) {
            *place = Some(value);
            return None;
        }
        put(&mut self.values, value, &mut self.values_full).then_some(Note::TelemetryFull)
    }

    fn setting(&mut self, name: &str, value: &str) -> Option<Note> {
        let setting = ShortStr::new(name).zip(ShortStr::new(value));
        let setting = setting.filter(|(name, _)| !name.is_empty());
        let setting = setting.map(|(name, value)| SensorSetting { name, value });
        let mut places = self.settings.iter_mut();
        let known = places.find(|place| place.is_some_and(|known| known.name.as_str() == name));
        match (setting, known) {
            (Some(setting), Some(place)) => {
                *place = (!setting.value.is_empty()).then_some(setting);
                None
            }
            (Some(setting), None) if setting.value.is_empty() => None,
            (Some(setting), None) => {
                let full = put(&mut self.settings, setting, &mut self.settings_full);
                full.then_some(Note::SensorSettingsFull)
            }
            (None, _) => {
                let told = core::mem::replace(&mut self.settings_full, true);
                (!told).then_some(Note::SensorSettingsFull)
            }
        }
    }

    /// The names and values for `sensor list`.
    pub fn settings(&self) -> impl Iterator<Item = (&str, &str)> {
        let settings = self.settings.iter().flatten();
        settings.map(|setting| (setting.name.as_str(), setting.value.as_str()))
    }

    /// Adds the values that somebody may see, in MeshCore's order: battery, position, sensors by
    /// channel, and the temperature of the chip (`simple_sensor/SensorMesh.cpp:214-226`). Those
    /// without room are left out.
    pub fn write(&self, answer: &mut Answer, allowed: Allowed, board: &BoardState, now: Instant) {
        let mut add = |channel, reading: Reading| {
            if let Some(entry) = encode(channel, reading) {
                answer.add(entry.as_slice());
            }
        };
        if let Some(millivolts) = board.battery_millivolts {
            add(SELF, Reading::Voltage(f32::from(millivolts) / 1000.0));
        }
        if let Some(location) = self.location
            && allowed.has(Category::Location)
        {
            add(SELF, Reading::Gps(location));
        }
        let mut values = self.values;
        // Stable, so values on one channel keep their order.
        for channel in 0..=u8::MAX {
            let of_channel = values.iter_mut().filter(|value| {
                value.is_some_and(|value| value.channel == channel && allowed.has(value.category))
            });
            for value in of_channel.filter_map(Option::take) {
                if value.until.is_none_or(|until| Uptime::at(now) <= until) {
                    add(channel, value.reading);
                }
            }
        }
        if let Some(celsius) = board.chip_temperature {
            add(SELF, Reading::Temperature(celsius));
        }
    }
}

/// Uses a free place. Returns whether it has to be said that there is none.
fn put<T>(places: &mut [Option<T>], item: T, told: &mut bool) -> bool {
    let Some(free) = places.iter_mut().find(|place| place.is_none()) else {
        return !core::mem::replace(told, true);
    };
    *free = Some(item);
    *told = false;
    false
}

/// One value as it is on air. `None` if it is no number.
///
/// As in CayenneLPP, the fraction is cut off after a multiplication with 32 bits, and a value
/// that is too large loses its high bytes (`CayenneLPP.cpp:593-640`).
fn encode(channel: u8, reading: Reading) -> Option<Buf<11>> {
    let scaled = |value: f32, factor: f32, signed: bool| {
        let size = whole(f64::from(value.abs() * factor));
        let negative = signed && value < 0.0;
        value
            .is_finite()
            .then_some(if negative { size.wrapping_neg() } else { size })
    };
    let (len, number) = match reading {
        Reading::Gps(location) => return gps(channel, location),
        Reading::Analog(value) => (2, scaled(value, 100.0, true)?),
        Reading::Generic(value) => (4, value),
        Reading::Presence(value) => (1, value.into()),
        Reading::Temperature(value) => (2, scaled(value, 10.0, true)?),
        Reading::Humidity(value) => (1, scaled(value, 2.0, false)?),
        Reading::Pressure(value) => (2, scaled(value, 10.0, false)?),
        Reading::Voltage(value) => (2, scaled(value, 100.0, true)?),
        Reading::Current(value) => (2, scaled(value, 1000.0, true)?),
        Reading::Percentage(value) => (1, value.into()),
        Reading::Altitude(value) => (2, scaled(value, 1.0, true)?),
        Reading::Distance(value) => (4, scaled(value, 1000.0, false)?),
    };
    let bytes = number.to_be_bytes();
    let mut entry = Buf::from_slice(&[channel, reading.kind().code()]).ok()?;
    entry.extend(bytes.get(bytes.len() - len..)?).ok()?;
    Some(entry)
}

/// `CayenneLPP.cpp:847-873`
fn gps(channel: u8, location: Location) -> Option<Buf<11>> {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "MeshCore calculates with 32 bits, and cuts the fraction off"
    )]
    let degrees = |degrees: f64| (degrees as f32 * 10_000.0) as i32;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the fraction is cut off, and a value out of range becomes the nearest"
    )]
    let altitude = (location.altitude * 100.0) as i32;
    let (latitude, longitude) = location.position.to_degrees();
    let mut entry = Buf::from_slice(&[channel, ReadingKind::Gps.code()]).ok()?;
    for number in [degrees(latitude), degrees(longitude), altitude] {
        let [_, bytes @ ..] = number.to_be_bytes();
        entry.extend(&bytes).ok()?;
    }
    Some(entry)
}

#[cfg(test)]
mod tests;
