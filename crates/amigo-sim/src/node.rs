//! What a node in the simulation is, what it is told, and what it reports.

use std::any::Any;
use std::collections::BTreeMap;

use amigo_radio::{Access, Db, Dbm, Duration, Instant, RadioConfig};
use serde::{Deserialize, Serialize};

use crate::checks::{Check, Rules, Scope};
use crate::clock::Seed;
use crate::fault::{Fault, Player};

/// One node. All calls come from one thread, in the order of virtual time.
///
/// A node acts only by what it puts into [`NodeOut`]. It must not read a real clock or draw random numbers
/// from anywhere but [`Boot::seed`].
pub trait SimNode: Any {
    /// Starts the node, or starts it again after a reboot: everything it held in memory is gone, and
    /// `boot.disk` holds what it had saved. It must set its radio with [`NodeOut::configure`] to hear
    /// anything.
    fn boot(&mut self, now: Instant, boot: &Boot<'_>, out: &mut NodeOut);

    /// Something happened on a link.
    fn on_radio(&mut self, now: Instant, link: Link, event: AirEvent<'_>, out: &mut NodeOut);

    /// Called at [`Self::next_wake`].
    fn run(&mut self, now: Instant, out: &mut NodeOut);

    /// When it next needs [`Self::run`]. Asked after every call.
    ///
    /// After [`Self::run`] it must be later than now, unless the node said [`NodeOut::more_work`] there.
    fn next_wake(&self) -> Option<Instant>;

    /// What its radio would report at this moment. Called before every other call, for nodes that decide by
    /// themselves when the channel is clear. Others leave that to [`Access::IfClear`].
    fn channel(&mut self, _view: ChannelView) {}

    /// Bytes from outside, for example from the USB port. What they mean is up to the node.
    fn on_app(&mut self, _now: Instant, _bytes: &[u8], _out: &mut NodeOut) {
        panic!("this node takes no input");
    }

    /// The end of a save asked for with [`NodeOut::save`]. `ok` is false if nothing was saved.
    fn on_saved(&mut self, _now: Instant, _tag: SaveTag, _ok: bool, _out: &mut NodeOut) {
        panic!("this node saves nothing");
    }

    /// A fault that only the node itself can play, or that it must know of. The answer says who plays it.
    fn on_fault(&mut self, _now: Instant, fault: &Fault, _out: &mut NodeOut) -> Player {
        fault.usual_player()
    }

    /// The checks for which this node cannot report what they need. The log says so. Without a word here, a
    /// node that reports nothing fails.
    fn cannot_report(&self) -> &'static [Check] {
        &[]
    }
}

/// What a node finds when it starts.
#[derive(Clone, Copy, Debug)]
pub struct Boot<'a> {
    pub name: &'a str,
    /// Its own source of randomness. Differs for each node and each start.
    pub seed: Seed,
    /// The same at every start of this node.
    pub first_seed: Seed,
    pub disk: &'a Disk,
    /// The true time of day, in seconds since 1970.
    pub unix_time: u32,
}

/// Saved records: name to bytes.
pub type Disk = BTreeMap<String, Vec<u8>>;

/// How a frame travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Link {
    /// The LoRa radio.
    Radio,
    /// A second link, which never collides and takes no airtime. See [`crate::World::wire`].
    Wire,
}

/// A number that a node gives to each of its transmissions. It must not repeat before a reboot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TxTag(pub u64);

/// A number that a node gives to each of its saves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SaveTag(pub u64);

/// A number for each message that an application asked a node to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SendTag(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AirEvent<'a> {
    /// A frame arrived whole.
    Received {
        frame: &'a [u8],
        snr: Db,
        rssi: Dbm,
        airtime: Duration,
    },
    /// A frame arrived with a wrong checksum.
    Damaged { airtime: Duration },
    /// The end of a transmission.
    TxDone(TxTag),
    /// It was not sent, or not to its end.
    TxFailed(TxTag),
    /// It was not sent, because the channel was in use.
    ChannelBusy(TxTag),
    /// The radio was reset from outside. A transmission that was under way has no result: the node has to
    /// count it as failed.
    Reset,
}

/// What a radio reports about the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelView {
    /// The preamble or header of a frame has been seen, and the frame has not ended.
    pub arriving: bool,
    /// The result of a channel scan.
    pub scan_busy: bool,
    pub rssi: Dbm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxResult {
    Sent,
    Failed,
    Busy,
}

/// What a node does and reports in one call, in order.
#[derive(Debug, Default)]
pub struct NodeOut {
    pub(crate) acts: Vec<Act>,
}

#[derive(Clone, Debug)]
pub(crate) enum Act {
    Transmit(Transmit),
    Configure(RadioConfig),
    ResetRadio,
    Save {
        tag: SaveTag,
        key: String,
        bytes: Vec<u8>,
    },
    Sleep(Option<Instant>),
    Reboot,
    App(Vec<u8>),
    Say(String),
    Missed(&'static str),
    Note(Note),
}

#[derive(Clone, Debug)]
pub(crate) struct Transmit {
    pub link: Link,
    pub tag: TxTag,
    pub frame: Vec<u8>,
    pub access: Access,
    pub airtime: Option<Duration>,
    pub region: Option<Scope>,
}

/// Facts for the checks. They change nothing in the run.
#[derive(Clone, Debug)]
pub(crate) enum Note {
    Rules(Box<Rules>),
    TxResult(TxTag, TxResult),
    Delivered {
        to: String,
        from: Vec<u8>,
        id: Vec<u8>,
    },
    Table {
        name: &'static str,
        used: usize,
        bound: usize,
    },
    Effect {
        needs: SaveTag,
        what: String,
    },
    Handled {
        actions: usize,
        room: usize,
        key_operations: u32,
        slow: bool,
    },
    MoreWork,
    SendAccepted(SendTag),
    SendEnded(SendTag, String),
}

/// The name under which a node reports its outgoing packets with [`NodeOut::table`].
pub const OUTGOING: &str = "outgoing";

impl NodeOut {
    fn note(&mut self, note: Note) {
        self.acts.push(Act::Note(note));
    }

    // What the node does.

    /// Hands a frame to the radio. The result comes as an [`AirEvent`].
    pub fn transmit(&mut self, link: Link, tag: TxTag, frame: Vec<u8>, access: Access) {
        self.acts.push(Act::Transmit(Transmit {
            link,
            tag,
            frame,
            access,
            airtime: None,
            region: None,
        }));
    }

    /// Adds the node's own figure for the airtime of the frame it just handed over. The run stops if it
    /// differs from the simulator's.
    pub fn with_airtime(&mut self, airtime: Duration) {
        self.last_transmit().airtime = Some(airtime);
    }

    /// Says that an application chose the region of the frame just handed over.
    pub fn with_region(&mut self, region: Scope) {
        self.last_transmit().region = Some(region);
    }

    fn last_transmit(&mut self) -> &mut Transmit {
        match self.acts.last_mut() {
            Some(Act::Transmit(transmit)) => transmit,
            _ => panic!("call this directly after `transmit`"),
        }
    }

    pub fn configure(&mut self, config: RadioConfig) {
        self.acts.push(Act::Configure(config));
    }

    /// Resets the radio, which cures a stuck one. A transmission that is under way is cut off and has no
    /// result.
    pub fn reset_radio(&mut self) {
        self.acts.push(Act::ResetRadio);
    }

    /// Saves a record. It takes a while, and can fail. The end comes as [`SimNode::on_saved`].
    pub fn save(&mut self, tag: SaveTag, key: &str, bytes: Vec<u8>) {
        self.acts.push(Act::Save {
            tag,
            key: key.to_owned(),
            bytes,
        });
    }

    /// Sleeps with the radio off until then, or until a [`Fault::Wake`].
    pub fn sleep(&mut self, until: Option<Instant>) {
        self.acts.push(Act::Sleep(until));
    }

    /// Restarts, once all saves have ended.
    pub fn reboot(&mut self) {
        self.acts.push(Act::Reboot);
    }

    /// Output to whoever listens at the node: [`crate::World::take_app`].
    pub fn app(&mut self, bytes: Vec<u8>) {
        self.acts.push(Act::App(bytes));
    }

    /// A line for the log.
    pub fn say(&mut self, line: impl Into<String>) {
        self.acts.push(Act::Say(line.into()));
    }

    /// The frame of this call did not get as far as the node's program.
    pub fn missed(&mut self, why: &'static str) {
        self.acts.push(Act::Missed(why));
    }

    // What the checks need to know.

    /// The rules this node goes by from now on. They stay when it reboots.
    pub fn rules(&mut self, rules: Rules) {
        self.note(Note::Rules(Box::new(rules)));
    }

    /// The node has taken in the result of a transmission, or has given it up.
    pub fn tx_result(&mut self, tag: TxTag, result: TxResult) {
        self.note(Note::TxResult(tag, result));
    }

    /// A message was given to a subscription. `from` and `id` together name the message: its sender, and
    /// for example its time and text, or its number.
    pub fn delivered(&mut self, to: &str, from: &[u8], id: &[u8]) {
        self.note(Note::Delivered {
            to: to.to_owned(),
            from: from.to_vec(),
            id: id.to_vec(),
        });
    }

    /// How full a table is. Report every table after every call.
    pub fn table(&mut self, name: &'static str, used: usize, bound: usize) {
        self.note(Note::Table { name, used, bound });
    }

    /// Something took effect that had to wait for a save.
    pub fn effect(&mut self, needs: SaveTag, what: impl Into<String>) {
        self.note(Note::Effect {
            needs,
            what: what.into(),
        });
    }

    /// The node's program handled one event: how many actions came out, how many there was room for, and how
    /// many operations with public keys it did.
    pub fn handled(&mut self, actions: usize, room: usize, key_operations: u32) {
        self.note(Note::Handled {
            actions,
            room,
            key_operations,
            slow: false,
        });
    }

    /// The same for one piece of the slow work that is kept apart, where one operation is allowed.
    pub fn worked(&mut self, actions: usize, room: usize, key_operations: u32) {
        self.note(Note::Handled {
            actions,
            room,
            key_operations,
            slow: true,
        });
    }

    /// Work remains, so [`SimNode::next_wake`] may be now.
    pub fn more_work(&mut self) {
        self.note(Note::MoreWork);
    }

    /// An application asked for a message to be sent.
    pub fn send_accepted(&mut self, tag: SendTag) {
        self.note(Note::SendAccepted(tag));
    }

    /// The final outcome of that message.
    pub fn send_ended(&mut self, tag: SendTag, outcome: impl Into<String>) {
        self.note(Note::SendEnded(tag, outcome.into()));
    }
}
