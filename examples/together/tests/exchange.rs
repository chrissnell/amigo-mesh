//! A test, and not an example: what the applications say to each other arrives.

mod common;

use amigo_mesh::handle::{Outcome, Outgoing};
// The shared parts find each other here.
use common::{Lights, Together, start};
use common::{node_common, storage_common};
use messenger::{Input, Text};
use node_common::{ms, secs};
use rgb_sign::{Answer, Style};

#[test]
fn all_three_work_on_real_nodes() {
    let Together {
        mut world,
        device,
        lights,
        stored,
        tool,
        field,
        ..
    } = start();

    // The first report arrives by itself.
    world.advance(secs(60));
    assert_eq!(*stored.borrow(), [1000]);

    // Ann writes to the channel, and the sign shows it.
    device.press(Input::NextPeer);
    device.press(Input::Send(Text::new("Zo\u{eb}!").unwrap()));
    world.advance(secs(20));
    assert_eq!(*device.lines.borrow(), ["to sign: Zo\u{eb}! (sent)"]);
    let text = |lights: &Lights| lights.0.borrow().as_ref().unwrap().0.clone();
    assert!("Zo\u{eb}!".ends_with(&text(&lights)));

    // She is its operator too.
    let red = Style {
        colour: [255, 0, 0],
        brightness: 200,
        moving: false,
    };
    let answer = world.finish(secs(60), async move {
        let bytes = red.to_bytes();
        let command = Outgoing::command(field, rgb_sign::PORT, &bytes).want_reply();
        tool.send_and_wait(command).await
    });
    let Outcome::Replied(answer) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(answer.bytes(), [Answer::Done as u8]);
    world.advance(ms(100));
    assert_eq!(*lights.0.borrow(), Some(("Zo\u{eb}!".to_owned(), red)));

    // The sensor goes on, and the texts of Ann have not disturbed it.
    world.advance(secs(1000));
    assert_eq!(*stored.borrow(), [1000, 1001]);
}
