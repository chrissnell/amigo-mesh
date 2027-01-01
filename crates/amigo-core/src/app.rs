//! Messages to and from applications.

use amigo_proto::{GroupData, GroupText, Text};
use amigo_radio::Instant;

use crate::change::Config;
use crate::config::BootState;
use crate::core::{Ctx, Peer, Rx};
use crate::event::{Area, Delivery, ReplyRequest};
use crate::tables::{Clients, Contacts};
use crate::types::{ChannelId, InboxRow, Port, ReplyHandle};

/// Whether a text is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextResult {
    Accepted,
    /// It is not confirmed, so its sender does not believe that somebody has read it.
    Refused,
}

/// What came in a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMessage<'a> {
    Text(GroupText<'a>),
    Data(GroupData<'a>),
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {}
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// A request that [`server`](crate::server) did not take, to the endpoint or from a client of
/// either
/// identity. Signed commands come this way too. `data` still has its padding.
pub fn on_request(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _data: &[u8]) {}

/// The first copy of a text to the endpoint that [`server`](crate::server) did not take.
pub fn on_text(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _text: &Text<'_>) -> TextResult {
    TextResult::Refused
}

/// A message in a channel, which is ours or from anybody who has its key.
pub fn on_group(
    _ctx: &mut Ctx<'_, '_>,
    _rx: &Rx<'_>,
    _channel: ChannelId,
    _message: &GroupMessage<'_>,
) {
}

/// A packet in a format of its own. Only direct ones, as in MeshCore.
pub fn on_raw(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _data: &[u8]) {}

/// An application answers a request.
pub fn on_reply(_ctx: &mut Ctx<'_, '_>, _reply: &ReplyRequest<'_>) {}

/// See [`Event::PortRoom`](crate::Event::PortRoom). No actions.
pub fn on_port_room(_ctx: &mut Ctx<'_, '_>, _port: Port, _room: Option<u8>, _signed_only: bool) {}

/// See [`Event::TextListeners`](crate::Event::TextListeners). No actions.
pub fn on_text_listeners(_ctx: &mut Ctx<'_, '_>, _any: bool) {}

/// Whether this request is delivered and its answer would still be sent.
pub fn awaits_reply(_state: &State, _to: ReplyHandle) -> bool {
    false
}

/// Reads a row of the inbox as the application gets it.
pub fn delivery<'a>(
    _row: &'a InboxRow,
    _cfg: &'a Config<'_>,
    _contacts: &'a Contacts<'_>,
    _clients: &'a Clients<'_>,
) -> Delivery<'a> {
    Delivery::EMPTY
}
