//! Things that go wrong.

use amigo_radio::Duration;
use serde::{Deserialize, Serialize};

/// A fault at one node. Links are cut with [`crate::World::cut`] and [`crate::World::cut_in`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Restarts at once. Saves under way still reach the disk.
    Reboot,
    /// Restarts at once. Each save under way may have reached the disk or not, but never half.
    PowerCut,
    /// Stops the node and its radio until `Wake`. Its memory stays.
    Sleep,
    Wake,
    /// Resets the radio from outside, which cuts a transmission off.
    RadioReset,
    /// Transmissions go out, but their end is never reported, until the radio is reset.
    SendsStuck,
    /// Transmissions fail at once, until `RadioWorks`.
    SendsFail,
    /// Nothing is sent or received, whatever the node does, until `RadioWorks`.
    RadioDead,
    RadioWorks,
    /// The radio reports a frame that never ends.
    BusyHeld(bool),
    /// Saves fail.
    SavesFail(bool),
    /// The node's clock jumps by this many seconds.
    ClockStep(i32),
    /// The battery's voltage, in millivolts.
    Battery(u16),
}

/// Who plays a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Player {
    /// The simulator, by what it does to the node or its radio.
    World,
    /// The node.
    Node,
    /// Neither can. The run stops, rather than go on without the fault.
    Nobody,
}

impl Fault {
    /// Who plays it for a node that leaves its radio to the simulator.
    pub fn usual_player(&self) -> Player {
        match self {
            Fault::ClockStep(_) | Fault::Battery(_) => Player::Nobody,
            _ => Player::World,
        }
    }
}

/// Faults at random times. See [`crate::World::plan_faults`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultPlan {
    /// The mean time between two faults.
    pub every: Duration,
    /// One of these is chosen each time.
    pub faults: Vec<Planned>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Planned {
    pub fault: Fault,
    /// What ends it, and after how long at most.
    pub then: Option<(Fault, Duration)>,
}

impl From<Fault> for Planned {
    fn from(fault: Fault) -> Self {
        Planned { fault, then: None }
    }
}
