//! A small world for stock nodes: a virtual clock, links that always work, and collisions. Enough to run the
//! scenarios here; it does not model signal strength or distance.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::mem;

use crate::{Error, RadioSettings, Run, StockLib, StockNode};
use crate::{Program, node::Files};

/// The time of day when a world starts.
pub const EPOCH: u32 = 1_800_000_000;

/// A frame that was sent.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub at_ms: u64,
    pub node: usize,
    pub radio: RadioSettings,
    pub frame: Vec<u8>,
}

impl Sent {
    pub fn route(&self) -> u8 {
        self.frame[0] & 3
    }

    pub fn kind(&self) -> u8 {
        self.frame[0] >> 2 & 15
    }

    fn path_len(&self) -> u8 {
        self.frame[if matches!(self.route(), 0 | 3) { 5 } else { 1 }]
    }

    pub fn hops(&self) -> u8 {
        self.path_len() & 63
    }

    pub fn hash_size(&self) -> u8 {
        (self.path_len() >> 6) + 1
    }
}

struct Node {
    name: String,
    stock: Option<StockNode>, // empty only during a reboot
    booted_at: u64,
    /// The end of the frame on air, and the frame.
    sending: Option<(u64, Vec<u8>)>,
    serial: Vec<u8>,
}

impl Node {
    fn stock(&mut self) -> &mut StockNode {
        self.stock
            .as_mut()
            .expect("a rebooted node is back before the next step")
    }
}

#[derive(Default)]
pub struct World {
    now: u64,
    nodes: Vec<Node>,
    links: BTreeSet<(usize, usize)>,
    /// What happened, one line each, starting with the time in ms.
    pub log: String,
    pub sent: Vec<Sent>,
    /// Frames from companions to their apps, apart from those that need no attention.
    pub app: Vec<(usize, Vec<u8>)>,
    pub collisions: usize,
}

impl World {
    pub fn new() -> World {
        World::default()
    }

    fn say(&mut self, what: &str) {
        writeln!(self.log, "{} {what}", self.now).expect("writing to a string works");
    }

    pub fn add(&mut self, name: &str, lib: &StockLib, seed: u64) -> Result<usize, Error> {
        let mut stock = StockNode::boot(lib, seed, Files::new())?;
        stock.set_time(self.clock());
        self.nodes.push(Node {
            name: name.to_owned(),
            stock: Some(stock),
            booted_at: self.now,
            sending: None,
            serial: Vec::new(),
        });
        Ok(self.nodes.len() - 1)
    }

    pub fn link(&mut self, a: usize, b: usize) {
        self.links.extend([(a, b), (b, a)]);
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn name(&self, i: usize) -> &str {
        &self.nodes[i].name
    }

    pub fn stock(&mut self, i: usize) -> &mut StockNode {
        self.nodes[i].stock()
    }

    pub fn clock(&self) -> u32 {
        EPOCH + (self.now / 1000) as u32
    }

    pub fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += 1;
            self.step();
        }
    }

    /// The nodes that send and that `to` hears.
    fn heard(&self, to: usize) -> impl Iterator<Item = usize> + '_ {
        let from = |&(_, i): &(usize, usize)| self.nodes[i].sending.is_some().then_some(i);
        self.links.range((to, 0)..(to + 1, 0)).filter_map(from)
    }

    fn step(&mut self) {
        for i in 0..self.nodes.len() {
            let now = self.now;
            if let Some((_, frame)) = self.nodes[i].sending.take_if(|(end, _)| now >= *end) {
                self.nodes[i].stock().send_done();
                self.deliver(i, &frame);
            }
        }
        for i in 0..self.nodes.len() {
            let busy = self.heard(i).next().is_some();
            self.nodes[i]
                .stock()
                .set_channel(busy, busy, if busy { -80.0 } else { -115.0 });
        }
        for i in 0..self.nodes.len() {
            let ms = self.now - self.nodes[i].booted_at;
            let run = self.nodes[i].stock().run(ms);
            if let Some(frame) = self.nodes[i].stock().take_frame() {
                self.start_sending(i, frame);
            }
            let written = self.nodes[i].stock().serial_out();
            self.nodes[i].serial.extend(written);
            if self.nodes[i].stock().lib().program() == Program::Companion {
                self.read_app_frames(i);
            }
            if run == Run::Reboot {
                self.reboot(i);
            }
        }
    }

    fn deliver(&mut self, from: usize, frame: &[u8]) {
        for to in 0..self.nodes.len() {
            if !self.links.contains(&(from, to)) || self.nodes[to].sending.is_some() {
                continue;
            }
            let clash = self.heard(to).next().is_some();
            if clash {
                self.collisions += 1;
                self.say(&format!(
                    "{} lost a frame to a collision",
                    self.nodes[to].name
                ));
            }
            let snr = if clash { -5.0 } else { 8.0 };
            self.nodes[to].stock().receive(frame, snr, -80.0, !clash);
        }
    }

    fn start_sending(&mut self, i: usize, frame: Vec<u8>) {
        let node = self.nodes[i].stock();
        let air_ms = u64::from(node.airtime_us(frame.len())) / 1000;
        let sent = Sent {
            at_ms: self.now,
            node: i,
            radio: node.radio(),
            frame: frame.clone(),
        };
        self.say(&format!(
            "{} TX type={} route={} hops={} hash={}B len={} air={air_ms}ms",
            self.nodes[i].name,
            sent.kind(),
            ["TFLOOD", "FLOOD", "DIRECT", "TDIRECT"][usize::from(sent.route())],
            sent.hops(),
            sent.hash_size(),
            frame.len(),
        ));
        self.sent.push(sent);
        self.nodes[i].sending = Some((self.now + air_ms + 1, frame));
    }

    pub fn reboot(&mut self, i: usize) {
        let clock = self.clock();
        let node = &mut self.nodes[i];
        let stock = node
            .stock
            .take()
            .expect("a rebooted node is back before the next step");
        let mut stock = stock.reboot().expect("a node that ran once starts again");
        stock.set_time(clock);
        let files = stock.files().len();
        node.stock = Some(stock);
        node.booted_at = self.now;
        node.sending = None;
        self.say(&format!(
            "{} rebooted with {files} files",
            self.nodes[i].name
        ));
    }

    /// Types a command at the USB port, and returns what came back.
    pub fn cli(&mut self, i: usize, command: &str) -> String {
        self.nodes[i].serial.clear();
        self.nodes[i]
            .stock()
            .serial_in(format!("{command}\r").as_bytes());
        self.run(5);
        let reply =
            String::from_utf8_lossy(&mem::take(&mut self.nodes[i].serial)).replace("\r\n", "\n");
        self.say(&format!(
            "{} usb> {}",
            self.nodes[i].name,
            reply.replace('\n', "  ").trim()
        ));
        reply
    }

    /// Sends a frame from the app to its companion.
    pub fn app_send(&mut self, i: usize, what: &str, frame: &[u8]) {
        if !what.is_empty() {
            self.say(&format!("{} app -> {what}", self.nodes[i].name));
        }
        let mut bytes = vec![b'<'];
        bytes.extend((frame.len() as u16).to_le_bytes());
        bytes.extend(frame);
        self.nodes[i].stock().serial_in(&bytes);
    }

    /// Opens the app on a companion and names the node.
    pub fn app_start(&mut self, i: usize) {
        self.app_send(i, "", &[&[1, 0, 0, 0, 0, 0, 0, 0], &b"sim"[..]].concat());
        self.run(10);
        let name = [&[8], self.nodes[i].name.as_bytes()].concat();
        self.app_send(i, "", &name);
        self.run(10);
    }

    /// Text of `kind` 0 (plain) or 1 (command) to a contact.
    pub fn app_text(&mut self, i: usize, to: &[u8; 32], kind: u8, text: &str) {
        let time = self.clock().to_le_bytes();
        let frame = [&[2, kind, 0], &time[..], &to[..6], text.as_bytes()].concat();
        self.app_send(i, &format!("text type={kind} {text:?}"), &frame);
    }

    fn read_app_frames(&mut self, i: usize) {
        loop {
            let serial = &mut self.nodes[i].serial;
            // Text for people comes before the first frame.
            let start = serial
                .iter()
                .position(|&b| b == b'>')
                .unwrap_or(serial.len());
            serial.drain(..start);
            let [_, low, high, ..] = serial[..] else {
                return;
            };
            let end = 3 + usize::from(u16::from_le_bytes([low, high]));
            if serial.len() < end {
                return;
            }
            let frame: Vec<u8> = serial.drain(..end).skip(3).collect();
            self.app_frame(i, frame);
        }
    }

    fn app_frame(&mut self, i: usize, frame: Vec<u8>) {
        let what = match frame[0] {
            0x80 | 0x88 => return,
            0x83 => {
                self.app_send(i, "", &[10]);
                "a message is waiting".to_owned()
            }
            7 if frame[8] == 2 => format!(
                "signed message path={:02x}: {:?}",
                frame[7],
                lossy(&frame[17..])
            ),
            7 => format!(
                "message type={} path={:02x}: {:?}",
                frame[8],
                frame[7],
                lossy(&frame[13..])
            ),
            6 => format!("sent, flood={}", frame[1]),
            0x82 => "acknowledged".to_owned(),
            0x85 => "login accepted".to_owned(),
            0x86 => "login refused".to_owned(),
            0x8a => format!(
                "new contact {}",
                lossy(&frame[100..132]).trim_end_matches('\0')
            ),
            other => format!("frame {other:#04x}, {} bytes", frame.len()),
        };
        self.say(&format!("{} app <- {what}", self.nodes[i].name));
        self.app.push((i, frame));
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
