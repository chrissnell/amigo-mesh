//! Acknowledgements.

use amigo_proto::build::PathExtra;
use amigo_proto::{AckCode, Multipart, PayloadType, Text, TextKind};
use amigo_radio::{Duration, Instant};
use rand_chacha::rand_core::Rng;
use sha2::{Digest, Sha256};

use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::crypto::ack_code;
use crate::event::Area;
use crate::path;
#[cfg(not(test))]
use crate::reply;
use crate::send;
#[cfg(test)]
use crate::send::tests::reply;
use crate::timing::ack_copies;
use crate::types::{PeerId, TxExpects, TxOwner};

/// Before an acknowledgement is sent (`BaseChatMesh.cpp:9-11`).
const DELAY: Duration = Duration::from_millis(200);

/// Whether a text was there before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    First,
    /// Another attempt of a text that was delivered. It is confirmed again, and not delivered.
    Again,
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    recent: Recent,
}

/// The texts that were delivered last. The oldest makes room for a new one.
#[derive(Debug)]
struct Recent {
    texts: [Option<TextHash>; Recent::TEXTS],
    next: usize,
}

/// Start of the hash over who sent which text when, whatever the attempt.
type TextHash = [u8; 8];

impl Recent {
    const TEXTS: usize = 32;

    fn contains(&self, text: &TextHash) -> bool {
        self.texts.contains(&Some(*text))
    }

    fn add(&mut self, text: TextHash) {
        if self.contains(&text) {
            return;
        }
        if let Some(oldest) = self.texts.get_mut(self.next) {
            *oldest = Some(text);
        }
        self.next = (self.next + 1) % Self::TEXTS;
    }
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            recent: Recent {
                texts: [None; Recent::TEXTS],
                next: 0,
            },
        }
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

/// Every acknowledgement that is heard, also one for others, possibly several times, and one that
/// comes together with a path. `Yes` if it was ours. Then it is not relayed.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_ack(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, ack: AckCode) -> Handled {
    send::on_confirmed(ctx, rx, ack)
}

/// A text to the endpoint that [`server`](crate::server) did not take, before
/// [`app::on_text`](crate::app::on_text).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
///
/// It counts as there before only once [`confirm`] was called for it. So a text that the
/// application has refused is offered again with the next attempt.
pub fn on_text(ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, peer: &Peer, text: &Text<'_>) -> Repeat {
    if let Some(contact) = peer.contact {
        let now = ctx.time.steady(ctx.now);
        ctx.contacts.heard(contact, now);
    }
    if ctx.m.ack.recent.contains(&text_hash(peer, text)) {
        Repeat::Again
    } else {
        Repeat::First
    }
}

fn text_hash(peer: &Peer, text: &Text<'_>) -> TextHash {
    let kind = match text.kind {
        TextKind::Plain => 0,
        TextKind::CliData => 1,
        TextKind::Signed => 2,
        TextKind::CliCommand => 3,
        TextKind::Other(number) => number,
    };
    let hash = Sha256::new()
        .chain_update(peer.key.0)
        .chain_update(text.timestamp.to_le_bytes())
        .chain_update([kind])
        .chain_update(text.author.unwrap_or_default())
        .chain_update(text.text())
        .finalize();
    let [a, b, c, d, e, f, g, h, ..] = <[u8; 32]>::from(hash);
    [a, b, c, d, e, f, g, h]
}

/// Confirms a text: after `First` if the application has accepted it, and after every `Again`.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
///
/// Commands and their answers are only remembered. They have no acknowledgement
/// (`BaseChatMesh.cpp:268-300`). Without room in the table there is none either, and the sender
/// tries again.
pub fn confirm(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, text: &Text<'_>) {
    ctx.m.ack.recent.add(text_hash(peer, text));
    let covered = text.acknowledged();
    let (code, len) = match text.kind {
        TextKind::Plain => (ack_code(covered, &peer.key), 6),
        TextKind::Signed => {
            let Some(ours) = rx.to.and_then(|slot| ctx.cfg.ids().get(slot)) else {
                return;
            };
            (ack_code(covered, ours.public()), 4)
        }
        TextKind::CliData | TextKind::CliCommand | TextKind::Other(_) => return,
    };
    // Makes every copy another packet, so that relays pass it on.
    let mut random = [0];
    ctx.rng.fill_bytes(&mut random);
    let (AckCode([a, b, c, d]), [random]) = (code, random);
    let ack = [a, b, c, d, text.ack_extra(), random];
    let ack = ack.get(..len).unwrap_or(&ack);
    let Some(to) = peer.ids().next() else {
        return;
    };
    let _ = send_ack(ctx, rx, peer, to, ack);
}

/// `BaseChatMesh.cpp:44-59,260-266`
fn send_ack(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, to: PeerId, ack: &[u8]) -> Option<()> {
    let context = reply::context(ctx, rx, peer)?;
    let sending = |way, delay| reply::Sending {
        owner: TxOwner::Reply,
        way,
        delay,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let flood = reply::Way::Flood {
        region: context.region(),
        hash_size: context.hash_size(),
    };
    if matches!(to, PeerId::Own(_)) {
        // An acknowledgement by itself names no receiver, and would go on air.
        let (extra, way) = (PathExtra::Ack(ack), reply::Way::ZeroHop);
        reply::path_return(ctx, to, rx.path, extra, &sending(way, DELAY)).ok()?;
    } else if rx.flood {
        let extra = PathExtra::Ack(ack);
        reply::path_return(ctx, to, rx.path, extra, &sending(flood, DELAY)).ok()?;
    } else if let Some(path) = path::known(ctx, to) {
        for (remaining, delay) in ack_copies(ctx.cfg.settings().multi_acks, DELAY) {
            let sending = sending(reply::Way::Direct(path.as_ref()), delay);
            if remaining == 0 {
                reply::plain(ctx, PayloadType::Ack, ack, &sending).ok()?;
            } else {
                let copy = Multipart {
                    remaining,
                    inner_type: PayloadType::Ack,
                    inner: ack,
                };
                let copy = copy.to_payload().ok()?;
                reply::plain(ctx, PayloadType::Multipart, copy.as_slice(), &sending).ok()?;
            }
        }
    } else {
        reply::plain(ctx, PayloadType::Ack, ack, &sending(flood, DELAY)).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests;
