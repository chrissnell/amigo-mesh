//! The messenger on a computer, with a fake mesh.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use amigo_mesh::fake::{FakeMesh, Incoming, SenderSees, SentTo};
use amigo_mesh::handle::{FailReason, NodeType, Outcome, PublicKey, Radio};
use messenger::{Input, Line, Screen, State, Terminal, Text, run};

const ANN: PublicKey = PublicKey([0xA1; 32]);
const BOB: PublicKey = PublicKey([0xB2; 32]);
const RELAY: PublicKey = PublicKey([0xC3; 32]);

/// What the screen shows, as text.
#[derive(Default)]
struct Shown {
    peer: String,
    lines: Vec<String>,
    radio: Option<Radio>,
}

/// The keys that a test has pressed, and the screen.
#[derive(Clone, Default)]
struct Device {
    input: Rc<RefCell<VecDeque<Input>>>,
    screen: Rc<RefCell<Shown>>,
}

impl Terminal for Device {
    /// `FakeMesh::run` always looks again, so this needs no waker.
    async fn next_input(&mut self) -> Input {
        std::future::poll_fn(|_| match self.input.borrow_mut().pop_front() {
            Some(input) => std::task::Poll::Ready(input),
            None => std::task::Poll::Pending,
        })
        .await
    }

    async fn show(&mut self, screen: &Screen) {
        let lines = screen.lines.iter().flatten().map(|line| match line {
            Line::Received {
                from,
                channel,
                text,
            } => match channel {
                Some(channel) => format!("{from} in {}: {text}", channel.name),
                None => format!("{from}: {text}"),
            },
            Line::Sent { to, text, state } => match state {
                State::Waiting(_) => format!("to {}: {text} (...)", to.name()),
                State::Ended(outcome) => format!("to {}: {text} ({outcome})", to.name()),
            },
            Line::Missed(count) => format!("{count} missed"),
        });
        *self.screen.borrow_mut() = Shown {
            peer: screen
                .peer
                .map_or(String::new(), |peer| peer.name().to_owned()),
            lines: lines.collect(),
            radio: Some(screen.status.radio),
        };
    }
}

impl Device {
    fn press(&self, input: Input) {
        self.input.borrow_mut().push_back(input);
    }

    fn write(&self, text: &str) {
        self.press(Input::Send(Text::new(text).unwrap()));
    }

    fn peer(&self) -> String {
        self.screen.borrow().peer.clone()
    }

    fn lines(&self) -> Vec<String> {
        self.screen.borrow().lines.clone()
    }
}

/// Starts the messenger as `$app`. `step!` lets it run until it waits.
macro_rules! start {
    ($app:ident, $fake:expr, $device:expr) => {
        let mut $app = pin!(run($fake.mesh(), $device.clone()));
        step!($app, $fake);
    };
}
macro_rules! step {
    ($app:ident, $fake:expr) => {
        assert!($fake.run($app.as_mut()).is_pending())
    };
}

fn fake() -> FakeMesh {
    let mut fake = FakeMesh::new();
    fake.add_contact(RELAY, "Hill", NodeType::REPEATER);
    fake.add_contact(ANN, "Ann", NodeType::CHAT);
    fake.add_contact(BOB, "Bob", NodeType::CHAT);
    fake
}

#[test]
fn main_path() {
    let (mut fake, device) = (fake(), Device::default());
    let channel = fake.add_channel("walks");
    start!(app, fake, device);
    assert_eq!(device.peer(), "Ann");

    device.write("hello");
    step!(app, fake);
    assert_eq!(device.lines(), ["to Ann: hello (...)"]);
    let sent = fake.take_sent();
    assert_eq!(
        (sent[0].to, sent[0].text()),
        (SentTo::Contact(ANN), "hello")
    );
    fake.end(sent[0].id, Outcome::Delivered);
    assert_eq!(
        fake.receive(Incoming::text(ANN, "hi")),
        SenderSees::Delivered
    );
    step!(app, fake);
    assert_eq!(device.lines(), ["Ann: hi", "to Ann: hello (delivered)"]);

    for name in ["Bob", "walks"] {
        device.press(Input::NextPeer);
        step!(app, fake);
        assert_eq!(device.peer(), name);
    }
    device.write("tomorrow?");
    step!(app, fake);
    let sent = fake.take_sent();
    assert_eq!(sent[0].to, SentTo::Channel(channel));
    fake.end(sent[0].id, Outcome::Relayed);
    let _ = fake.receive(Incoming::channel_text(channel, "Carol", "yes"));
    step!(app, fake);
    let lines = device.lines();
    assert_eq!(lines[0], "Carol in walks: yes");
    assert_eq!(lines[1], "to walks: tomorrow? (passed on)");
    device.press(Input::NextPeer);
    step!(app, fake);
    assert_eq!(device.peer(), "Ann");
}

#[test]
fn contacts_can_come_later() {
    let (mut fake, device) = (FakeMesh::new(), Device::default());
    start!(app, fake, device);
    device.write("to nobody");
    step!(app, fake);
    assert!(device.lines().is_empty());
    fake.add_contact(ANN, "Ann", NodeType::CHAT);
    step!(app, fake);
    assert_eq!(device.peer(), "Ann");
}

#[test]
fn text_waits_for_the_other_and_can_be_cancelled() {
    let (mut fake, device) = (fake(), Device::default());
    start!(app, fake, device);
    device.press(Input::SendWhenHeard(Text::new("later").unwrap()));
    step!(app, fake);
    let sent = fake.take_sent();
    assert_eq!(sent[0].held_for, Some(Duration::from_secs(24 * 3600)));
    device.press(Input::Cancel);
    step!(app, fake);
    assert!(!fake.is_open(sent[0].id));
    let expected = format!("to Ann: later ({})", FailReason::Cancelled);
    assert_eq!(device.lines(), [expected]);
}

#[test]
fn radio_failed() {
    let (mut fake, device) = (fake(), Device::default());
    start!(app, fake, device);
    device.write("one");
    step!(app, fake);
    fake.set_radio(Radio::Failed);
    device.write("two");
    step!(app, fake);
    let failed = FailReason::RadioFailed;
    let expected = [
        format!("to Ann: two ({failed})"),
        format!("to Ann: one ({failed})"),
    ];
    assert_eq!(device.lines(), expected);
    assert_eq!(device.screen.borrow().radio, Some(Radio::Failed));
}

#[test]
fn full_queue() {
    let (mut fake, device) = (fake(), Device::default());
    start!(app, fake, device);
    for number in 0..6 {
        assert_eq!(
            fake.receive(Incoming::text(ANN, &number.to_string())),
            SenderSees::Delivered
        );
    }
    step!(app, fake);
    assert_eq!(
        device.lines(),
        ["Ann: 5", "Ann: 4", "Ann: 3", "Ann: 2", "2 missed"]
    );

    // No room for the ninth text that has no outcome yet.
    for _ in 0..9 {
        device.write("x");
        step!(app, fake);
    }
    let full = format!("to Ann: x ({})", FailReason::QueueFull);
    assert_eq!(device.lines()[..2], [full, "to Ann: x (...)".to_owned()]);
    for sent in fake.take_sent() {
        fake.end(sent.id, Outcome::Delivered);
    }
    step!(app, fake);
    device.write("y");
    step!(app, fake);
    assert_eq!(device.lines()[0], "to Ann: y (...)");
}

/// A text that scrolls off the screen is still sent.
#[test]
fn old_line_does_not_stop_its_text() {
    let (mut fake, device) = (fake(), Device::default());
    start!(app, fake, device);
    device.write("slow");
    step!(app, fake);
    let sent = fake.take_sent();
    for _ in 0..messenger::LINES {
        assert_eq!(
            fake.receive(Incoming::text(BOB, "news")),
            SenderSees::Delivered
        );
        step!(app, fake);
    }
    assert!(device.lines().iter().all(|line| line == "Bob: news"));
    assert!(fake.is_open(sent[0].id));
}

#[test]
fn restart_in_the_middle_of_a_send() {
    let (mut fake, device) = (fake(), Device::default());
    {
        start!(app, fake, device);
        device.write("hello");
        step!(app, fake);
    }
    let (mut fake, device) = (fake.restart(), Device::default());
    start!(app, fake, device);
    // It does not say that the text arrived, and sends nothing twice.
    assert!(device.lines().is_empty());
    assert!(fake.take_sent().is_empty());
    device.write("again");
    step!(app, fake);
    assert_eq!(fake.take_sent().len(), 1);
}
