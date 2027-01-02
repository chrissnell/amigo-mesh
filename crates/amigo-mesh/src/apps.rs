//! Connects the [handle](crate::handle) of the applications with the [loop](crate::mesh_task)
//! that runs the core.
//!
//! Nothing here calls code of an application: that code runs only in the tasks of the
//! applications, which are woken from here.

use amigo_core::core::Core;
use amigo_core::event::{
    Area as CoreArea, Category, ChangeError, CommandReply, Delivery, DeliveryBody, EditDone,
    Outcome as CoreOutcome, ReplyRequest, TelemetryUpdate,
};
use amigo_core::limits::{ANSWER_TIME, PORTS, SENSOR_NAME, SENSOR_SETTINGS, SENSOR_VALUE};
use amigo_core::{
    ChannelId, ContactRow, EditToken, Event, IdentitySlot, Port, QuestionId, ReplyHandle,
    SendToken, ShortBytes, ShortStr, TimeSource, Trust,
};
use amigo_proto::PublicKey;
use amigo_radio::{Duration, Frame, Instant};

use crate::handle::shared::{self, QUESTIONS};
use crate::handle::telemetry::{SettingId, Update};
use crate::handle::{
    Answer, AppResources, Applications, KvRequests, Mesh, Question, ReadingKind, StartKind,
    StayAwake,
};
use crate::mesh_task::{Apps, Facts};
use crate::send::{FailReason, MAX_REPLY, Outcome, Reply, Request};
use crate::snapshot::{Area, Channel, Contact, Status};
use crate::start::{BoardCell, Interface};
use crate::subscribe::{Direction, PortRoom, RawPacket, Received, ReplyError, Signal};

/// Applications are told of another voltage only if it differs by this much. Each measurement is a
/// bit different, and would wake them for nothing.
const VOLTAGE_STEP: u16 = 50;

impl<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize> Interface
    for &'static AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    type Handle = Applications;
    type Apps = MeshSide;

    fn kv_requests(&self) -> Option<KvRequests> {
        Some(KvRequests::new(Mesh::new(self)))
    }

    fn split(self, start: StartKind, board: &'static BoardCell) -> (Applications, MeshSide) {
        let mesh = Mesh::new(self);
        (
            Applications::new(mesh),
            MeshSide {
                mesh,
                start,
                board,
                taken: Taken::Nothing,
                reply: None,
                ports: [None; PORTS],
                texts: false,
                naming: None,
                asked: [const { None }; SENSOR_SETTINGS],
                status: None,
                told: None,
                closing: false,
            },
        )
    }
}

/// The side of the mesh task. See [`Interface`].
pub struct MeshSide {
    mesh: Mesh,
    start: StartKind,
    board: &'static BoardCell,
    /// What the last event was made of.
    taken: Taken,
    /// A reply that the core waits for.
    reply: Option<(ReplyHandle, ShortBytes<MAX_REPLY>)>,
    /// What the core knows of each port. `None` in the second place if that is not certain.
    ports: [Option<(Port, Option<PortRoom>)>; PORTS],
    /// The same for texts.
    texts: bool,
    naming: Option<Naming>,
    asked: [Option<Asked>; SENSOR_SETTINGS],
    /// What applications can read.
    status: Option<Status>,
    /// What they were woken for.
    told: Option<Status>,
    closing: bool,
}

enum Taken {
    Nothing,
    Send(SendToken, Request),
    Reply(ReplyHandle, ShortBytes<MAX_REPLY>),
    Setting(ShortStr<SENSOR_NAME>, ShortStr<SENSOR_VALUE>),
}

/// An application has asked for a contact, and its name is being read.
struct Naming {
    id: shared::QuestionId,
    question: Question,
    row: ContactRow,
    contact: Contact,
    is_read: bool,
}

/// Somebody waits for an application to take the new value of a setting.
struct Asked {
    setting: SettingId,
    question: QuestionId,
    /// `None` until the next [`Apps::look`], which knows the time.
    until: Option<Instant>,
}

impl MeshSide {
    // ---- To the core ----

    /// How an application listens, if the core does not know it yet.
    fn listeners(&mut self) -> Option<Event<'static>> {
        let report = |port, now: PortRoom| Event::PortRoom {
            port,
            room: now.room,
            signed_only: now.signed_only,
        };
        // First those that are gone, so that the core has room for new ones.
        for place in &mut self.ports {
            let Some((port, known)) = *place else {
                continue;
            };
            let now = self.mesh.port_room(port);
            if known != Some(now) {
                *place = (now != PortRoom::default()).then_some((port, Some(now)));
                return Some(report(port, now));
            }
        }
        for subscription in 0..self.mesh.subscriptions() {
            let Some(port) = self.mesh.port_of(subscription) else {
                continue;
            };
            let is_known = self.ports.iter().flatten().any(|(known, _)| *known == port);
            let now = self.mesh.port_room(port);
            if !is_known
                && now != PortRoom::default()
                && let Some(place) = self.ports.iter_mut().find(|place| place.is_none())
            {
                *place = Some((port, Some(now)));
                return Some(report(port, now));
            }
        }
        let texts = self.mesh.text_listeners();
        (texts != self.texts).then(|| {
            self.texts = texts;
            Event::TextListeners(texts)
        })
    }

    fn setting_answer(&mut self) -> Option<Event<'static>> {
        while let Some((id, accepted)) = self.mesh.take_setting_answer() {
            let mut asked = self.asked.iter_mut();
            let asked = asked.find_map(|place| place.take_if(|asked| asked.setting == id));
            if let Some(asked) = asked {
                return Some(Event::Answer {
                    question: asked.question,
                    text: if accepted { Ok("ok") } else { Err(()) },
                });
            }
        }
        None
    }

    /// A value, or a setting in [`Taken`].
    fn telemetry(&mut self) -> Option<Event<'_>> {
        let update = match self.mesh.take_telemetry()? {
            Update::Set(channel, reading, max_age) => TelemetryUpdate::Set {
                channel,
                reading,
                category: category(reading.kind()),
                max_age: max_age.map(shared::to_core),
            },
            Update::Clear(channel, kind) => TelemetryUpdate::Clear { channel, kind },
            Update::Setting(name, value) => {
                self.taken = Taken::Setting(name, value);
                let Taken::Setting(name, value) = &self.taken else {
                    return None;
                };
                TelemetryUpdate::SensorSetting {
                    name: name.as_str(),
                    value: value.as_str(),
                }
            }
        };
        Some(Event::Telemetry(update))
    }

    // ---- To the applications ----

    fn answer_questions(&mut self, core: &Core<'_>) {
        if let Some(naming) = self.naming.take_if(|naming| naming.is_read) {
            match find_contact(core, &naming.question) {
                Some((row, contact)) if row == naming.row && contact.key == naming.contact.key => {
                    let saved = naming.contact.name;
                    let name = if saved.is_empty() {
                        name_in_code(core, &contact.key)
                    } else {
                        saved
                    };
                    let contact = Contact { name, ..contact };
                    let answer = Answer::Contact(Some((row.0, contact)));
                    self.mesh.answer(naming.id, answer);
                }
                // The contact went while its name was read.
                _ => self.answer(core, naming.id, naming.question),
            }
        }
        // Only as many as can wait now. New ones wake the loop again.
        for _ in 0..QUESTIONS {
            if self.reply.is_some() {
                // The core takes it first. This is called again after that.
                break;
            }
            // An answer to a request has little time, and does not wait for a name.
            let only_replies = self.naming.is_some();
            let Some((id, question)) = self.mesh.take_question(only_replies) else {
                break;
            };
            self.answer(core, id, question);
        }
    }

    fn answer(&mut self, core: &Core<'_>, id: shared::QuestionId, question: Question) {
        let mut channels = (0..=u8::MAX).map(ChannelId).filter_map(|id| {
            let name = core.channel(id)?.name;
            Some(Channel { id, name })
        });
        let answer = match question {
            Question::ContactFrom(_) | Question::Contact(_) => {
                if let Some((row, contact)) = find_contact(core, &question) {
                    self.naming = Some(Naming {
                        id,
                        question,
                        row,
                        contact,
                        is_read: false,
                    });
                    return;
                }
                Answer::Contact(None)
            }
            Question::ChannelFrom(row) => {
                Answer::Channel(channels.find(|channel| u16::from(channel.id.0) >= row))
            }
            Question::ChannelNamed(name) => {
                Answer::Channel(channels.find(|channel| channel.name == name))
            }
            Question::Reply { to, bytes } => Answer::Reply(if core.awaits_reply(to) {
                self.reply = Some((to, bytes));
                Ok(())
            } else {
                Err(ReplyError::TooLate)
            }),
        };
        self.mesh.answer(id, answer);
    }

    /// Ends the requests for a setting that nobody has answered. The core does the same.
    fn end_old_settings(&mut self, now: Instant) {
        for place in &mut self.asked {
            if let Some(asked) = place {
                let until = *asked.until.get_or_insert(now + ANSWER_TIME);
                if now >= until {
                    self.mesh.end_setting(asked.setting);
                    *place = None;
                }
            }
        }
    }

    fn show_status(&mut self, core: &Core<'_>, facts: &Facts) {
        let of_core = core.status();
        let (time, time_source) = of_core.time;
        let is_known = time_source != TimeSource::Unknown;
        self.mesh.set_time(is_known.then_some(time));

        // This is a lock of its own, and never inside the one of the handle.
        let board = self.board.state();
        let [endpoint, _] = &core.settings().identities;
        let status = Status {
            key: core.public_key(IdentitySlot::Endpoint).copied(),
            name: endpoint.name,
            radio: of_core.radio.into(),
            radio_repairs: facts.radio.repairs(),
            battery_millivolts: board.battery_millivolts,
            external_power: board.external_power,
            storage_fault: facts.storage_fault.is_some(),
            time_source,
            trial_left: of_core
                .trials
                .iter()
                .flatten()
                .map(|trial| trial.left)
                .min()
                .map(from_core),
            start: self.start,
        };
        if self.status == Some(status) {
            return;
        }
        self.status = Some(status);
        let is_news = self.told.is_none_or(|told| is_news(&told, &status));
        if is_news {
            self.told = Some(status);
        }
        self.mesh.set_status(status, is_news);
    }

    /// The node does not know yet how to prepare for sleep, so it says that it must stay awake.
    fn sleep(&self, now: Instant) {
        // The radio was never off.
        let _ = self.mesh.goes_on();
        if self.mesh.sleep_request(now).is_some() {
            // If nobody waits for it, nothing has changed.
            let _ = self.mesh.answer_sleep(now, Err(StayAwake::NotAllowed));
        }
    }
}

impl Apps<Core<'_>> for MeshSide {
    async fn wait(&mut self) {
        // Otherwise `next` has looked at everything since the last work.
        if self.reply.is_none() {
            core::future::poll_fn(|cx| self.mesh.poll_work(cx)).await;
        }
    }

    fn next(&mut self) -> Option<Event<'_>> {
        self.taken = Taken::Nothing;
        // Before everything else, because the core refuses what nobody listens for.
        if let Some(event) = self.listeners() {
            return Some(event);
        }
        if let Some((to, bytes)) = self.reply.take() {
            self.taken = Taken::Reply(to, bytes);
        } else if let Some(event) = self.setting_answer() {
            return Some(event);
        } else if let Some(token) = self.mesh.take_cancel() {
            return Some(Event::Cancel(token));
        } else if let Some((token, request)) =
            (!self.closing).then(|| self.mesh.take_send()).flatten()
        {
            self.taken = Taken::Send(token, request);
        } else {
            return self.telemetry();
        }
        match &self.taken {
            Taken::Send(token, request) => Some(Event::Send(request.to_core(*token))),
            Taken::Reply(to, bytes) => Some(Event::Reply(ReplyRequest {
                to: *to,
                bytes: bytes.as_slice(),
            })),
            _ => None,
        }
    }

    fn heard(&mut self, frame: &Frame, airtime: Duration, now: Instant) {
        let signal = Signal {
            snr: frame.snr,
            rssi: frame.rssi,
        };
        self.feed(Direction::Heard(signal), frame.bytes(), airtime, now);
    }

    fn sent(&mut self, frame: &[u8], airtime: Duration, now: Instant) {
        self.feed(Direction::Sent, frame, airtime, now);
    }

    fn deliver(&mut self, message: Delivery<'_>) {
        let Some(received) = Received::from_core(&message) else {
            return;
        };
        self.mesh.deliver(&received);
        // The core has counted down the room for commands itself. An application may already have
        // read this one, and then the room looks as it did before.
        if let (Trust::Signed, DeliveryBody::Port { port, .. }) = (message.trust, message.body) {
            let mut known = self.ports.iter_mut().flatten();
            if let Some((_, room)) = known.find(|(known, _)| *known == port) {
                *room = None;
            }
        }
    }

    fn outcome(&mut self, token: SendToken, outcome: CoreOutcome, reply: Option<Delivery<'_>>) {
        let outcome = match (outcome, reply.map(|reply| reply.body)) {
            (CoreOutcome::Replied(_), Some(DeliveryBody::Response { bytes, more, .. })) => {
                // No answer is longer. If one were, it has arrived all the same.
                Reply::new(bytes, more).map_or(Outcome::Delivered, Outcome::Replied)
            }
            (CoreOutcome::Replied(_) | CoreOutcome::Delivered, _) => Outcome::Delivered,
            (CoreOutcome::Relayed, _) => Outcome::Relayed,
            (CoreOutcome::Sent, _) => Outcome::Sent,
            (CoreOutcome::Failed(reason), _) => Outcome::Failed(reason.into()),
        };
        // False if the node has begun to restart, and has ended it already.
        let _ = self.mesh.end_send(token, outcome);
    }

    fn wanted_name(&self) -> Option<(ContactRow, PublicKey)> {
        let naming = self.naming.as_ref().filter(|naming| !naming.is_read)?;
        Some((naming.row, naming.contact.key))
    }

    fn name(&mut self, name: Option<&[u8]>) {
        if let Some(naming) = &mut self.naming {
            naming.contact.name = readable(name.unwrap_or_default());
            naming.is_read = true;
        }
    }

    /// Applications change nothing like this.
    fn edited(&mut self, _: EditToken, _: Result<EditDone, ChangeError>) {}

    fn changed(&mut self, area: CoreArea) {
        match area {
            CoreArea::Contacts => self.mesh.changed(Area::Contacts),
            CoreArea::Channels => self.mesh.changed(Area::Channels),
            // `look` compares the status itself.
            _ => {}
        }
    }

    /// Applications send no commands to their own node.
    fn reply(&mut self, _: CommandReply<'_>) {}

    fn set_sensor(&mut self, question: QuestionId, text: &str) -> bool {
        let Some((name, value)) = text.split_once(' ') else {
            return false;
        };
        let Some(place) = self.asked.iter_mut().find(|place| place.is_none()) else {
            return false;
        };
        *place = self.mesh.request_setting(name, value).map(|setting| Asked {
            setting,
            question,
            until: None,
        });
        place.is_some()
    }

    fn look(&mut self, now: Instant, core: &Core<'_>, facts: &Facts) {
        self.show_status(core, facts);
        self.end_old_settings(now);
        self.answer_questions(core);
        if self.closing {
            self.mesh.end_all_sends(FailReason::ShuttingDown);
        }
        self.sleep(now);
    }

    fn closing(&mut self) {
        self.closing = true;
        self.mesh.end_all_sends(FailReason::ShuttingDown);
    }
}

impl MeshSide {
    fn feed(&self, direction: Direction, bytes: &[u8], airtime: Duration, now: Instant) {
        let at = Duration::from_micros(now.as_micros());
        if let Some(packet) = RawPacket::new(direction, bytes, from_core(airtime), from_core(at)) {
            self.mesh.feed(packet);
        }
    }
}

/// The contact that a question is about, without its name.
fn find_contact(core: &Core<'_>, question: &Question) -> Option<(ContactRow, Contact)> {
    let (first, key) = match question {
        Question::ContactFrom(row) => (u8::try_from(*row).ok()?, None),
        Question::Contact(key) => (0, Some(key)),
        _ => return None,
    };
    (first..=u8::MAX).map(ContactRow).find_map(|row| {
        let (_, contact) = core.contact(row)?;
        let contact = Contact {
            key: contact.key,
            name: ShortStr::EMPTY,
            node_type: contact.node_type,
        };
        key.is_none_or(|key| *key == contact.key)
            .then_some((row, contact))
    })
}

/// For a contact without an advert so far, if the firmware has it in its code.
fn name_in_code(core: &Core<'_>, key: &PublicKey) -> ShortStr<{ Contact::NAME }> {
    let mut contacts = core.node().contacts.iter();
    let contact = contacts.find(|contact| contact.key == *key);
    contact.map_or(ShortStr::EMPTY, |contact| ShortStr::cut(contact.name))
}

/// A name that is not UTF-8 gets a `?` for each part that is not.
fn readable(name: &[u8]) -> ShortStr<{ Contact::NAME }> {
    let mut text = heapless::String::<{ Contact::NAME }>::new();
    for chunk in name.utf8_chunks() {
        let end = if chunk.invalid().is_empty() { "" } else { "?" };
        // It is never longer than before.
        if text.push_str(chunk.valid()).is_err() || text.push_str(end).is_err() {
            break;
        }
    }
    ShortStr::cut(&text)
}

/// A position belongs to those who may know where the node is, as in MeshCore.
fn category(kind: ReadingKind) -> Category {
    match kind {
        ReadingKind::Gps => Category::Location,
        _ => Category::Environment,
    }
}

/// Whether applications are woken for it. Others see the newest values when they look.
fn is_news(told: &Status, status: &Status) -> bool {
    let has_same_voltage = match (told.battery_millivolts, status.battery_millivolts) {
        (Some(told), Some(new)) => told.abs_diff(new) < VOLTAGE_STEP,
        (told, new) => told == new,
    };
    let like_before = Status {
        battery_millivolts: told.battery_millivolts,
        radio_repairs: told.radio_repairs,
        trial_left: told.trial_left,
        ..*status
    };
    !has_same_voltage
        || told.trial_left.is_some() != status.trial_left.is_some()
        || like_before != *told
}

fn from_core(time: Duration) -> core::time::Duration {
    core::time::Duration::from_micros(time.as_micros())
}

#[cfg(test)]
mod tests;
