//! Values and settings that other nodes can ask for.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_core::ShortStr;
pub use amigo_core::event::{Location, Reading, ReadingKind};
use amigo_core::limits::{SENSOR_NAME, SENSOR_VALUE};
pub use amigo_proto::Position;

use super::Mesh;
use super::shared::wake;

/// Values that the node reports when it is asked, such as a temperature. The official MeshCore
/// apps can show them.
///
/// The application sets them ahead of time. A request never waits for it.
#[derive(Clone, Copy, Debug)]
pub struct Telemetry {
    mesh: Mesh,
}

/// Why a value was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TelemetryError {
    /// There are 16 others. They keep their places until they are cleared.
    Full,
    /// Channels 0 and 1 belong to the node. The first for an application is 2.
    BadChannel,
}

impl fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "no room for another value",
            Self::BadChannel => "the channel belongs to the node",
        })
    }
}

impl core::error::Error for TelemetryError {}

/// The newest value of one kind on one channel, until the mesh task has taken it. The place stays
/// in use after that, so this table is full exactly when the core's is.
pub(crate) struct ValueSlot {
    state: ValueState,
    /// What was here before, which the core must forget. It has not heard of the new value then.
    cleared: Option<(u8, ReadingKind)>,
}

#[derive(Clone, Copy)]
enum ValueState {
    Free,
    Set(Value, Option<Duration>),
    /// The core has it.
    Known(u8, ReadingKind),
}

#[derive(Clone, Copy)]
pub(crate) struct Value {
    channel: u8,
    reading: Reading,
}

impl ValueSlot {
    pub(crate) const FREE: Self = Self {
        state: ValueState::Free,
        cleared: None,
    };

    const fn name(&self) -> Option<(u8, ReadingKind)> {
        match self.state {
            ValueState::Free => None,
            ValueState::Set(value, _) => Some((value.channel, value.reading.kind())),
            ValueState::Known(channel, kind) => Some((channel, kind)),
        }
    }
}

impl Mesh {
    pub const fn telemetry(&self) -> Telemetry {
        Telemetry { mesh: *self }
    }
}

impl Telemetry {
    /// Sets a value, or replaces the one of the same kind on the same channel.
    ///
    /// The channel, 2 to 255, tells values of the same kind apart. After `max_age` the value is
    /// left out of reports, so that nobody takes an old one for a new one. `None` keeps it until
    /// it is replaced.
    pub fn set(
        &self,
        channel: u8,
        reading: Reading,
        max_age: Option<Duration>,
    ) -> Result<(), TelemetryError> {
        if channel < 2 {
            return Err(TelemetryError::BadChannel);
        }
        let name = Some((channel, reading.kind()));
        let stored = self.mesh.hand_over(|tables| {
            let values = &mut tables.common.values;
            let place = values.iter().position(|slot| slot.name() == name);
            let place = place.or_else(|| values.iter().position(|slot| slot.name().is_none()));
            let slot = place.and_then(|place| values.get_mut(place));
            slot.map(|slot| slot.state = ValueState::Set(Value { channel, reading }, max_age))
        });
        stored.ok_or(TelemetryError::Full)
    }

    /// Removes a value, which makes room for another.
    pub fn clear(&self, channel: u8, kind: ReadingKind) {
        self.mesh.hand_over(|tables| {
            let mut values = tables.common.values.iter_mut();
            if let Some(slot) = values.find(|slot| slot.name() == Some((channel, kind))) {
                slot.state = ValueState::Free;
                slot.cleared = slot.cleared.or(Some((channel, kind)));
            }
        });
    }

    /// Offers a setting that an admin of this node can read and change from afar, with the
    /// commands `sensor list`, `sensor get NAME` and `sensor set NAME VALUE`. An admin is somebody
    /// with the password; for more, use signed commands.
    ///
    /// The name has no spaces and at most 15 bytes. The value is a number, or anything else with a
    /// text of at most 47 bytes.
    pub fn setting(
        &self,
        name: &str,
        value: impl fmt::Display,
    ) -> Result<SensorSetting, SettingError> {
        let good = !name.is_empty() && !name.contains(char::is_whitespace);
        let name = ShortStr::new(name)
            .filter(|_| good)
            .ok_or(SettingError::BadName)?;
        let value = shown(value)?;
        let place = self.mesh.hand_over(|tables| {
            let settings = &mut tables.common.settings;
            if settings.iter().any(|slot| slot.used && slot.name == name) {
                return Some(Err(SettingError::NameInUse));
            }
            // The same place again, or the mesh task would see the end of the last one after the
            // start of this one. Any other place must not be waiting for it.
            let same = settings.iter().position(|slot| slot.name == name);
            let free = |slot: &SettingSlot| {
                !slot.used && !slot.changed && matches!(slot.request, Request::None)
            };
            let place = same.or_else(|| settings.iter().position(free))?;
            let slot = settings.get_mut(place)?;
            slot.used = true;
            slot.changed = true;
            slot.name = name;
            slot.value = value;
            slot.application = self.mesh.application;
            Some(Ok(place))
        });
        let place = place.ok_or(SettingError::NoSlot)??;
        Ok(SensorSetting {
            mesh: self.mesh,
            place,
        })
    }
}

/// The text of a value. An empty one would remove the setting.
fn shown(value: impl fmt::Display) -> Result<ShortStr<SENSOR_VALUE>, SettingError> {
    struct Text([u8; SENSOR_VALUE], usize);
    impl fmt::Write for Text {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            let end = self.1 + part.len();
            let place = self.0.get_mut(self.1..end).ok_or(fmt::Error)?;
            place.copy_from_slice(part.as_bytes());
            self.1 = end;
            Ok(())
        }
    }
    let mut text = Text([0; SENSOR_VALUE], 0);
    fmt::write(&mut text, format_args!("{value}")).map_err(|_| SettingError::BadValue)?;
    let bytes = text.0.get(..text.1).unwrap_or_default();
    core::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.is_empty())
        .and_then(ShortStr::new)
        .ok_or(SettingError::BadValue)
}

/// Why a setting was not offered or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SettingError {
    /// There are 8 others.
    NoSlot,
    /// Another one is offered under this name.
    NameInUse,
    /// Empty, longer than 15 bytes, or with a space.
    BadName,
    /// Empty or longer than 47 bytes.
    BadValue,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSlot => "no room for another setting",
            Self::NameInUse => "the name is in use",
            Self::BadName => "the name is empty, too long or has a space",
            Self::BadValue => "the value is empty or too long",
        })
    }
}

impl core::error::Error for SettingError {}

/// A setting that the application offers. Dropping it takes it back.
#[must_use = "dropped, it is not offered any more"]
pub struct SensorSetting {
    mesh: Mesh,
    place: usize,
}

pub(crate) struct SettingSlot {
    used: bool,
    /// The core does not know the newest state yet.
    changed: bool,
    name: ShortStr<SENSOR_NAME>,
    value: ShortStr<SENSOR_VALUE>,
    request: Request,
    /// Of the request, so that a late answer does not reach the next one.
    number: u32,
    /// Whose it is, see [`Applications`](super::Applications).
    application: usize,
    waker: Option<Waker>,
}

/// Names a request to change a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SettingId {
    place: usize,
    number: u32,
}

enum Request {
    None,
    /// For the application, which has not seen it yet.
    New(ShortStr<SENSOR_VALUE>),
    /// The application has it.
    Seen,
    Answered(bool),
}

impl SettingSlot {
    /// Whether the application still owes the answer to this request.
    const fn waits_for(&self, number: u32) -> bool {
        self.number == number && matches!(self.request, Request::Seen)
    }

    pub(crate) const FREE: Self = Self {
        used: false,
        changed: false,
        name: ShortStr::EMPTY,
        value: ShortStr::EMPTY,
        request: Request::None,
        number: 0,
        application: 0,
        waker: None,
    };

    /// Whether an admin waits for an answer of this application. The node must not go to sleep
    /// before the mesh task has taken it.
    pub(crate) fn keeps_awake(&self, application: usize) -> bool {
        self.application == application && !matches!(self.request, Request::None)
    }
}

/// An admin wants to change a setting. Answer within 3 seconds, or the admin is told that it
/// failed. Dropped without an answer, it is refused.
#[must_use = "dropped, it is refused"]
pub struct SettingRequest<'a> {
    setting: &'a mut SensorSetting,
    number: u32,
    value: ShortStr<SENSOR_VALUE>,
}

/// The admin waits no longer, and was told that it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TooLate;

impl fmt::Display for TooLate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too late")
    }
}

impl core::error::Error for TooLate {}

impl SensorSetting {
    /// Waits until an admin wants to change it. No request is lost if this is dropped before it
    /// returns.
    pub async fn next(&mut self) -> SettingRequest<'_> {
        let (number, value) = poll_fn(|cx| {
            self.take(Some(cx.waker().clone()))
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        SettingRequest {
            setting: self,
            number,
            value,
        }
    }

    /// The request that waits, if there is one.
    pub fn try_next(&mut self) -> Option<SettingRequest<'_>> {
        let (number, value) = self.take(None)?;
        Some(SettingRequest {
            setting: self,
            number,
            value,
        })
    }

    /// Shows another value, which the application itself has chosen.
    pub fn show(&mut self, value: impl fmt::Display) -> Result<(), SettingError> {
        let value = shown(value)?;
        self.update(|slot| {
            slot.value = value;
            slot.changed = true;
        });
        Ok(())
    }

    /// With the number of the request.
    fn take(&self, mut waker: Option<Waker>) -> Option<(u32, ShortStr<SENSOR_VALUE>)> {
        self.mesh.with(|tables| {
            let slot = tables.common.settings.get_mut(self.place)?;
            if let Request::New(value) = slot.request {
                slot.request = Request::Seen;
                let number = slot.number;
                tables.common.sleep.busy(self.mesh.application);
                return Some((number, value));
            }
            if waker.is_some() {
                core::mem::swap(&mut slot.waker, &mut waker);
            }
            None
        })
    }

    fn update<R>(&self, f: impl FnOnce(&mut SettingSlot) -> R) -> Option<R> {
        self.mesh
            .hand_over(|tables| tables.common.settings.get_mut(self.place).map(f))
    }
}

impl Drop for SensorSetting {
    fn drop(&mut self) {
        let _old = self.mesh.hand_over(|tables| {
            let slot = tables.common.settings.get_mut(self.place)?;
            slot.used = false;
            slot.changed = true;
            if matches!(slot.request, Request::New(_) | Request::Seen) {
                slot.request = Request::Answered(false);
            }
            slot.waker.take()
        });
    }
}

impl SettingRequest<'_> {
    /// The new value, as the admin has typed it.
    pub fn value(&self) -> &str {
        self.value.as_str()
    }

    /// Takes the new value and tells the admin. Save it first, if it must outlast a restart.
    ///
    /// After an error the setting has its old value, and the application should keep it too.
    pub fn accept(self) -> Result<(), TooLate> {
        let (value, number) = (self.value, self.number);
        let accepted = self.setting.update(|slot| {
            if !slot.waits_for(number) {
                return Err(TooLate);
            }
            slot.value = value;
            slot.changed = true;
            slot.request = Request::Answered(true);
            Ok(())
        });
        accepted.unwrap_or(Err(TooLate))
    }

    /// Keeps the old value and tells the admin.
    pub fn refuse(self) {}
}

impl Drop for SettingRequest<'_> {
    fn drop(&mut self) {
        self.setting.update(|slot| {
            if slot.waits_for(self.number) {
                slot.request = Request::Answered(false);
            }
        });
    }
}

impl fmt::Debug for SensorSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SensorSetting")
    }
}

/// What the core must be told.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "read by the mesh task")
)]
pub(crate) enum Update {
    Set(u8, Reading, Option<Duration>),
    Clear(u8, ReadingKind),
    /// With an empty value if it is not offered any more.
    Setting(ShortStr<SENSOR_NAME>, ShortStr<SENSOR_VALUE>),
}

/// The side of the mesh task.
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "called by the mesh task")
)]
impl Mesh {
    pub(crate) fn take_telemetry(self) -> Option<Update> {
        self.with(|tables| {
            // First all that goes, so that the core has room. A value can also have moved to
            // another place.
            let mut slots = tables.common.values.iter_mut();
            if let Some((channel, kind)) = slots.find_map(|slot| slot.cleared.take()) {
                return Some(Update::Clear(channel, kind));
            }
            let value = tables.common.values.iter_mut().find_map(|slot| {
                let ValueState::Set(Value { channel, reading }, max_age) = slot.state else {
                    return None;
                };
                slot.state = ValueState::Known(channel, reading.kind());
                Some(Update::Set(channel, reading, max_age))
            });
            value.or_else(|| {
                let mut settings = tables.common.settings.iter_mut();
                let slot = settings.find(|slot| slot.changed)?;
                slot.changed = false;
                let value = if slot.used {
                    slot.value
                } else {
                    ShortStr::EMPTY
                };
                Some(Update::Setting(slot.name, value))
            })
        })
    }

    /// `None` if nobody offers this setting, the last request for it has no answer yet, or the node
    /// sleeps without asking the applications. After
    /// [`ANSWER_TIME`](amigo_core::limits::ANSWER_TIME), call [`end_setting`](Self::end_setting).
    pub(crate) fn request_setting(self, name: &str, value: &str) -> Option<SettingId> {
        let value = shown(value).ok()?;
        let (id, waker) = self.with(|tables| {
            if tables.common.sleep.refuses_commands() {
                return (None, None);
            }
            let mut settings = tables.common.settings.iter_mut().enumerate();
            let slot = settings.find(|(_, slot)| slot.used && slot.name.as_str() == name);
            match slot {
                Some((place, slot)) if matches!(slot.request, Request::None) => {
                    slot.request = Request::New(value);
                    slot.number = slot.number.wrapping_add(1);
                    let number = slot.number;
                    (Some(SettingId { place, number }), slot.waker.take())
                }
                _ => (None, None),
            }
        });
        wake(waker);
        id
    }

    /// The admin waits no longer. Take the answers that are there first. An application that has
    /// not seen the request never will, and one that accepts it now is told that it is too late.
    pub(crate) fn end_setting(self, id: SettingId) {
        self.with(|tables| {
            let slot = tables.common.settings.get_mut(id.place);
            if let Some(slot) = slot.filter(|slot| slot.number == id.number) {
                slot.request = Request::None;
            }
        });
    }

    /// Whether a request was accepted, once the application has answered it.
    pub(crate) fn take_setting_answer(self) -> Option<(SettingId, bool)> {
        self.with(|tables| {
            let mut settings = tables.common.settings.iter_mut().enumerate();
            settings.find_map(|(place, slot)| {
                let Request::Answered(accepted) = slot.request else {
                    return None;
                };
                slot.request = Request::None;
                let number = slot.number;
                Some((SettingId { place, number }, accepted))
            })
        })
    }
}
