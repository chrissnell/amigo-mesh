//! The sign on a computer, with a fake mesh.

use std::cell::RefCell;
use std::pin::pin;
use std::rc::Rc;

use amigo_mesh::fake::{FakeDelay, FakeKv, FakeMesh, Incoming, SenderSees};
use amigo_mesh::handle::{FailReason, KvError, NodeType, Outcome, Outgoing, PublicKey, Radio};
use rgb_sign::{Answer, CHANNEL, PORT, Panel, Style, run};

const OPERATOR: PublicKey = PublicKey([0x11; 32]);
const RED: Style = Style {
    colour: [255, 0, 0],
    brightness: 200,
    moving: false,
};

/// Remembers what the lights show.
#[derive(Clone, Default)]
struct Lights(Rc<RefCell<Option<(String, Style)>>>);

impl Lights {
    fn text(&self) -> String {
        self.0.borrow().as_ref().unwrap().0.clone()
    }

    fn style(&self) -> Style {
        self.0.borrow().as_ref().unwrap().1
    }
}

impl Panel for Lights {
    async fn show(&mut self, text: &str, style: Style) {
        *self.0.borrow_mut() = Some((text.to_owned(), style));
    }
}

/// A node that knows the operator.
fn node() -> FakeMesh {
    let mut fake = FakeMesh::new();
    fake.add_contact(OPERATOR, "Operator", NodeType::CHAT);
    fake
}

/// Starts the sign as `$app`, and lets it run until it waits.
macro_rules! start {
    ($app:ident, $fake:expr, $flash:expr, $lights:expr, $delay:expr) => {
        let kv = $flash.handle("rgb-sign");
        let mut $app = pin!(run($fake.mesh(), kv, $lights.clone(), $delay.clone()));
        assert!($fake.run($app.as_mut()).is_pending());
    };
}

fn command(style: Style) -> Incoming {
    Incoming::command(OPERATOR, PORT, &style.to_bytes()).wants_reply()
}

#[test]
fn main_path() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    let other = fake.add_channel("other");
    start!(app, fake, flash, lights, delay);
    assert_eq!(lights.text(), "");

    // The operator adds the channel while the sign is running.
    let channel = fake.add_channel(CHANNEL);
    assert!(fake.run(app.as_mut()).is_pending());
    let _ = fake.receive(Incoming::channel_text(other, "Ann", "not for the sign"));
    let _ = fake.receive(Incoming::channel_text(channel, "Ann", "Zoë!"));
    assert!(fake.run(app.as_mut()).is_pending());

    // The text moves.
    for expected in ["Zoë!", "oë!", "ë!", "!", "Zoë!"] {
        assert_eq!(lights.text(), expected);
        delay.elapse();
        assert!(fake.run(app.as_mut()).is_pending());
    }

    assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(fake.take_replies(), [[Answer::Done as u8]]);
    assert_eq!((lights.text(), lights.style()), ("Zoë!".to_owned(), RED));
    assert_eq!(delay.waiting(), None);
}

#[test]
fn commands_work_before_there_is_a_channel() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    start!(app, fake, flash, lights, delay);
    assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(fake.take_replies(), [[Answer::Done as u8]]);
    assert_eq!(lights.style(), RED);
}

#[test]
fn only_a_signed_command_changes_it() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    let channel = fake.add_channel(CHANNEL);
    start!(app, fake, flash, lights, delay);
    let before = lights.style();

    let unsigned = Incoming::data(OPERATOR, PORT, &RED.to_bytes());
    assert_eq!(fake.receive(unsigned), SenderSees::Refused);
    let _ = fake.receive(Incoming::channel_data(channel, PORT, &RED.to_bytes()));
    let wrong = Incoming::command(OPERATOR, PORT, &[9, 9]).wants_reply();
    assert_eq!(fake.receive(wrong), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(fake.take_replies(), [[Answer::NotUnderstood as u8]]);
    assert_eq!(lights.style(), before);
}

#[test]
fn style_outlasts_a_restart() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    fake.add_channel(CHANNEL);
    {
        start!(app, fake, flash, lights, delay);
        assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
        assert!(fake.run(app.as_mut()).is_pending());
    }
    let mut fake = fake.restart();
    let lights = Lights::default();
    start!(_app, fake, flash, lights, delay);
    assert_eq!(lights.style(), RED);
}

/// The restart comes after the command was accepted, and before the sign has answered it.
#[test]
fn restart_before_the_answer() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    fake.add_channel(CHANNEL);
    {
        start!(_app, fake, flash, lights, delay);
        assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
    }
    let mut fake = fake.restart();
    let lights = Lights::default();
    start!(app, fake, flash, lights, delay);
    assert_ne!(lights.style(), RED);
    // The operator got no answer, and sends it again.
    assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(fake.take_replies(), [[Answer::Done as u8]]);
}

#[test]
fn style_that_cannot_be_saved_is_used_and_reported() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    fake.add_channel(CHANNEL);
    start!(app, fake, flash, lights, delay);
    flash.set_fault(Some(KvError::Full));
    assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(fake.take_replies(), [[Answer::NotSaved as u8]]);
    assert_eq!(lights.style(), RED);
}

#[test]
fn full_queue_keeps_the_newest_text_and_every_command() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    let channel = fake.add_channel(CHANNEL);
    start!(app, fake, flash, lights, delay);
    for number in 0..9 {
        let _ = fake.receive(Incoming::channel_text(channel, "Ann", &number.to_string()));
    }
    for brightness in 0..4 {
        let style = Style { brightness, ..RED };
        assert_eq!(fake.receive(command(style)), SenderSees::Delivered);
    }
    assert_eq!(fake.receive(command(RED)), SenderSees::Busy);
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(lights.text(), "8");
    assert_eq!(lights.style().brightness, 3);
    assert_eq!(fake.take_replies().len(), 4);
    assert_eq!(fake.receive(command(RED)), SenderSees::Delivered);
}

/// Without a radio the sign goes on, and so does its text.
#[test]
fn radio_failed() {
    let (mut fake, flash) = (node(), FakeKv::new());
    let (lights, delay) = (Lights::default(), FakeDelay::new());
    let channel = fake.add_channel(CHANNEL);
    start!(app, fake, flash, lights, delay);
    let _ = fake.receive(Incoming::channel_text(channel, "Ann", "ab"));
    assert!(fake.run(app.as_mut()).is_pending());
    fake.set_radio(Radio::Failed);
    delay.elapse();
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(lights.text(), "b");
    fake.set_radio(Radio::Ready);
    let _ = fake.receive(Incoming::channel_text(channel, "Ann", "back"));
    assert!(fake.run(app.as_mut()).is_pending());
    assert_eq!(lights.text(), "back");
}

/// The other end: what an operator's application sends, and what it learns.
#[test]
fn operator_sends_a_style() {
    let sign = PublicKey([0x22; 32]);
    let mut fake = FakeMesh::new();
    fake.add_contact(sign, "Sign", NodeType::CHAT);
    let (mesh, bytes) = (fake.mesh(), RED.to_bytes());
    let message = Outgoing::command(sign, PORT, &bytes).want_reply();
    let mut change = pin!(mesh.send_and_wait(message));
    assert!(fake.run(change.as_mut()).is_pending());
    let sent = fake.take_sent();
    assert!(sent[0].signed);
    assert_eq!(Style::from_bytes(&sent[0].bytes), Some(RED));
    fake.end(sent[0].id, Outcome::Failed(FailReason::Refused));
    assert!(fake.run(change.as_mut()).is_ready());
}
