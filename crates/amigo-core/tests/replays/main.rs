//! Faults that showed in a simulated mesh, each as the few events that one node needs to show it again.
//!
//! How a new one is made:
//!
//! 1. Run the failing simulation with `AMIGO_RECORD=<name of a node>`. It writes what this node was given
//!    beside its log, one JSON object on each line.
//! 2. `amigo-sim replay` gives that to a new node, without the rest of the mesh. With the fault in the code
//!    it does the same again, and without the fault it says where the first difference is.
//! 3. Keep the lines that matter, without `did`: the start, commands, and received frames. Results of
//!    transmissions, saves and the passing of time are left out, because [`Node`] makes them itself.
#![cfg(feature = "record")]

use amigo_core::config::{BoardLimits, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::event::owned::OwnedEvent;
use amigo_core::settings::Rules;
use amigo_core::types::{ClockMark, EpochSecs, IdentityKeys, Link, TimeSource, TxToken};
use amigo_core::{Action, Actions, BootState, CoreResources, Event, NodeConfig, Settings};
use amigo_proto::{Packet, PayloadType};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Db, Dbm, Duration, Hertz, Instant, LoraParams, RadioState};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// A line of a recording.
#[derive(Deserialize)]
struct Step {
    at: Instant,
    input: Input,
}

#[derive(Deserialize)]
enum Input {
    Boot {
        seed: u64,
        first_seed: u64,
        unix_time: u32,
    },
    /// An [`OwnedEvent`] as JSON.
    App(Vec<u8>),
    Received {
        frame: Vec<u8>,
        snr: Db,
        rssi: Dbm,
        airtime: Duration,
    },
}

/// The random numbers that the simulation takes from a seed.
fn random(seed: u64, name: &str) -> ChaCha20Rng {
    let hash = Sha256::new()
        .chain_update(seed.to_le_bytes())
        .chain_update(name);
    ChaCha20Rng::from_seed(hash.finalize().into())
}

/// A repeater with the settings that it has in the simulation, on a channel that is always clear.
struct Node {
    core: Core<'static>,
    actions: Actions,
    sending: Option<(TxToken, Instant)>,
    sent: Vec<Vec<u8>>,
}

impl Node {
    fn boot(now: Instant, seed: u64, first_seed: u64, unix_time: u32) -> Node {
        let config = NodeConfig {
            profile: Profile::Repeater,
            relay_allowed: true,
            sleeps: false,
            board: BoardLimits {
                min_frequency: Hertz(863_000_000),
                max_frequency: Hertz(928_000_000),
                min_power: Dbm::from_whole(-9),
                max_power: Dbm::from_whole(22),
                default_power: Dbm::from_whole(10),
                fem_rx_gain: false,
                fem_tx_gain: false,
                adc_multiplier: false,
            },
            settings: &[],
            channels: &[],
            signers: &[],
            contacts: &[],
            version: "",
            board_name: "",
            build_date: "",
            build_time: EpochSecs(1_790_000_000),
        };
        let mut settings = Settings::new(Rules::new(&config, true));
        settings.radio.frequency = Some(Hertz(869_618_000));
        settings.radio.lora = LoraParams {
            bandwidth: Hertz(62_500),
            sf: 8,
            cr: 5,
        };
        let keys = IdentityKeys::try_create(&mut random(first_seed, "identities"), None);
        let state = BootState {
            config,
            settings,
            keys: [None, Some(keys.unwrap())],
            keys_created: [config.build_time; 2],
            clock_mark: ClockMark::default(),
            time: Some((EpochSecs(unix_time), TimeSource::Network)),
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let resources: &'static mut CoreResources = Box::leak(Box::new(CoreResources::new()));
        let mut node = Node {
            core: Core::new(resources, state, random(seed, "core"), now),
            actions: Actions::new(),
            sending: None,
            sent: Vec::new(),
        };
        node.handle(now, Event::Tick);
        node
    }

    fn handle(&mut self, now: Instant, event: Event<'_>) {
        self.core.handle(now, event, &mut self.actions);
        self.carry_out(now);
        while self.core.work(now, &mut self.actions) {
            self.carry_out(now);
        }
        self.carry_out(now);
    }

    fn carry_out(&mut self, now: Instant) {
        assert_eq!(self.actions.lost(), 0);
        let mut saved = Vec::new();
        for action in self.actions.iter() {
            match action {
                Action::Transmit { token, slot, .. } => {
                    let frame = self.core.frame(slot).to_vec();
                    let airtime = time_on_air(&self.core.settings().radio.lora, frame.len());
                    let before = self.sending.replace((token, now + airtime));
                    assert!(before.is_none(), "two transmissions at once");
                    self.sent.push(frame);
                }
                Action::Persist { token, .. } => saved.push(token),
                _ => {}
            }
        }
        self.actions.clear();
        for token in saved {
            let result = Ok(());
            self.handle(now, Event::Persisted { token, result });
        }
    }

    /// Lets the time pass.
    fn run_until(&mut self, end: Instant) {
        loop {
            let sent = self.sending.map(|(_, at)| at);
            let Some(next) = sent.into_iter().chain(self.core.next_deadline()).min() else {
                return;
            };
            if next > end {
                return;
            }
            match self.sending.take_if(|(_, at)| *at == next) {
                Some((token, _)) => self.handle(next, Event::TxDone(token)),
                None => self.handle(next, Event::Tick),
            }
        }
    }
}

/// Gives a recording to a new node. Returns the frames that it has sent, up to a minute after the last line.
fn replay(recording: &str) -> Vec<Vec<u8>> {
    let mut node = None;
    let mut last = Instant::from_micros(0);
    for line in recording.lines() {
        let Step { at, input } = serde_json::from_str(line).unwrap();
        last = at;
        if let Input::Boot {
            seed,
            first_seed,
            unix_time,
        } = input
        {
            node = Some(Node::boot(at, seed, first_seed, unix_time));
            continue;
        }
        let node = node.as_mut().expect("a recording begins with the start");
        node.run_until(at);
        match input {
            Input::Boot { .. } => unreachable!(),
            Input::App(event) => {
                let event: OwnedEvent = serde_json::from_slice(&event).unwrap();
                event.with(|event| node.handle(at, event));
            }
            Input::Received {
                frame,
                snr,
                rssi,
                airtime,
            } => {
                let received = Event::Received {
                    link: Link::LORA,
                    bytes: &frame,
                    snr,
                    rssi,
                    airtime,
                };
                node.handle(at, received);
            }
        }
    }
    let mut node = node.expect("an empty recording");
    node.run_until(last + Duration::from_secs(60));
    node.sent
}

/// Five floods that have passed this repeater once, twice, and up to five times, with one byte of path for
/// each hop. With `loop.detect minimal`, MeshCore's repeater sends on those with fewer than four.
///
/// With a limit of five, the mixed simulation of a ring of four repeaters failed.
#[test]
fn flood_that_has_passed_four_times_goes_no_further() {
    let sent = replay(include_str!("loop_of_four.jsonl"));
    let hops: Vec<usize> = sent
        .iter()
        .map(|frame| Packet::parse(frame).unwrap())
        .filter(|packet| packet.payload_type == PayloadType::GrpTxt)
        .map(|packet| packet.path.count())
        .collect();
    // Each has one more hop than when it was received.
    assert_eq!(hops, [2, 3, 4]);
}
