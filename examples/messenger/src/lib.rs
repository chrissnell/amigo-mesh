//! A hand-held device that sends texts to people and channels, and shows what comes in.
//!
//! What it shows is only in memory, and gone after a restart.
//!
//! It never reports that it can sleep, so it keeps its node awake.

#![no_std]

use core::time::Duration;

use amigo_mesh::handle::{
    Channel, Contact, Either3, Filter, Mesh, Message, NodeType, Outcome, Outgoing, Sender,
    ShortStr, Status, SubscribeError, Ticket, select3,
};

/// Lines that are kept.
pub const LINES: usize = 12;

/// How long a text waits for somebody who is not there.
const WAIT_FOR_PEER: Duration = Duration::from_secs(24 * 3600);

/// The screen and the keys. The board implements it.
pub trait Terminal {
    /// Waits for the user. No input may be lost if this is dropped before it returns.
    fn next_input(&mut self) -> impl Future<Output = Input>;
    fn show(&mut self, screen: &Screen) -> impl Future<Output = ()>;
}

pub type Name = ShortStr<{ Contact::NAME }>;
pub type Text = ShortStr<{ Outgoing::MAX_TEXT }>;

/// What the user wants.
pub enum Input {
    /// To write to the next person or channel.
    NextPeer,
    Send(Text),
    /// To send it when the other is heard again. For a channel, it is sent now.
    SendWhenHeard(Text),
    /// To stop the newest text that is still waiting.
    Cancel,
}

/// Whom the user writes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Person(Contact),
    Channel(Channel),
}

impl Peer {
    pub fn name(&self) -> &str {
        match self {
            Self::Person(contact) => contact.name.as_str(),
            Self::Channel(channel) => channel.name.as_str(),
        }
    }

    /// The name can change, and this stays.
    fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Person(one), Self::Person(other)) => one.key == other.key,
            (Self::Channel(one), Self::Channel(other)) => one.id == other.id,
            _ => false,
        }
    }
}

/// Everything there is to draw.
pub struct Screen {
    pub status: Status,
    /// `None` if there is nobody to write to.
    pub peer: Option<Peer>,
    /// From the newest to the oldest.
    pub lines: [Option<Line>; LINES],
}

pub enum Line {
    Received {
        from: Name,
        /// `None` if it was only for this node.
        channel: Option<Channel>,
        text: Text,
    },
    Sent {
        to: Peer,
        text: Text,
        state: State,
    },
    /// This many texts came too fast.
    Missed(u32),
}

pub enum State {
    Waiting(Ticket),
    Ended(Outcome),
}

/// Runs the messenger. It returns only if the node has no room for it.
pub async fn run<T: Terminal>(mesh: Mesh, mut terminal: T) -> Result<(), SubscribeError> {
    let mut texts = mesh.subscribe(Filter::text())?;
    let mut changes = mesh.changes()?;
    let mut screen = Screen {
        status: mesh.status(),
        peer: None,
        lines: [const { None }; LINES],
    };
    loop {
        match select3(terminal.next_input(), texts.next(), changes.next()).await {
            Either3::First(Input::NextPeer) => screen.peer = peer(mesh, screen.peer, true).await,
            Either3::First(Input::Send(text)) => screen.send(mesh, text, None),
            Either3::First(Input::SendWhenHeard(text)) => {
                screen.send(mesh, text, Some(WAIT_FOR_PEER));
            }
            Either3::First(Input::Cancel) => screen.cancel(),
            Either3::Second(message) => {
                let missed = texts.missed();
                if missed > 0 {
                    screen.add(Line::Missed(missed));
                }
                screen.add(Line::Received {
                    from: sender(mesh, &message).await,
                    channel: match message.channel() {
                        Some(id) => mesh.channel(id).await,
                        None => None,
                    },
                    text: cut(message.text()),
                });
            }
            Either3::Third(changed) => {
                if changed.contacts || changed.channels {
                    screen.peer = peer(mesh, screen.peer, false).await;
                }
            }
        }
        screen.status = mesh.status();
        screen.update();
        terminal.show(&screen).await;
    }
}

impl Screen {
    fn add(&mut self, line: Line) {
        self.lines.rotate_right(1);
        self.lines[0] = Some(line);
    }

    fn send(&mut self, mesh: Mesh, text: Text, wait: Option<Duration>) {
        let Some(to) = self.peer else { return };
        let message = match (&to, wait) {
            (Peer::Channel(channel), _) => Outgoing::channel_text(channel.id, text.as_str()),
            (Peer::Person(person), None) => Outgoing::text(person.key, text.as_str()),
            (Peer::Person(person), Some(limit)) => {
                Outgoing::text(person.key, text.as_str()).hold_until_heard(limit)
            }
        };
        let state = match mesh.send(message) {
            Ok(ticket) => State::Waiting(ticket),
            Err(reason) => State::Ended(Outcome::Failed(reason)),
        };
        self.add(Line::Sent { to, text, state });
    }

    /// The states of what was sent, the newest first.
    fn sent(&mut self) -> impl Iterator<Item = &mut State> {
        self.lines
            .iter_mut()
            .flatten()
            .filter_map(|line| match line {
                Line::Sent { state, .. } => Some(state),
                _ => None,
            })
    }

    fn cancel(&mut self) {
        for state in self.sent() {
            if let State::Waiting(ticket) = state {
                ticket.cancel();
                return;
            }
        }
    }

    /// An ended ticket is dropped here, which makes room for another message.
    fn update(&mut self) {
        for state in self.sent() {
            if let State::Waiting(ticket) = state
                && let Some(outcome) = ticket.try_outcome()
            {
                *state = State::Ended(outcome);
            }
        }
    }
}

/// The same peer as before, or the one after it. The first if there is no such peer.
async fn peer(mesh: Mesh, before: Option<Peer>, after: bool) -> Option<Peer> {
    let mut contacts = mesh.contacts();
    let mut channels = mesh.channels();
    let (mut first, mut found) = (None, false);
    loop {
        let peer = match contacts.next().await {
            Some(contact) if contact.node_type != NodeType::CHAT => continue,
            Some(contact) => Peer::Person(contact),
            None => match channels.next().await {
                Some(channel) => Peer::Channel(channel),
                None => return first,
            },
        };
        let same = before.is_some_and(|before| before.is(&peer));
        if found || (same && !after) {
            return Some(peer);
        }
        found = same;
        first = first.or(Some(peer));
    }
}

/// The name of who wrote this, or of the room that it was written in. In a channel, anyone can use
/// any name.
async fn sender(mesh: Mesh, message: &Message) -> Name {
    match message.sender() {
        Sender::Node(key) | Sender::Room { room: key, .. } => match mesh.contact(key).await {
            Some(contact) => contact.name,
            None => cut("(removed)"),
        },
        Sender::Claimed(name) => cut(name),
        _ => cut("?"),
    }
}

/// As much as fits, without half a character.
fn cut<const N: usize>(text: &str) -> ShortStr<N> {
    let start = text.get(..text.floor_char_boundary(N));
    start.and_then(ShortStr::new).unwrap_or_default()
}
