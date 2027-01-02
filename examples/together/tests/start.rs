//! A test, and not an example: the applications start on real nodes, and go on without an answer.

mod common;

use amigo_mesh::handle::Radio;
use common::{Together, start};
// The shared parts find each other here.
use common::{node_common, storage_common};
use messenger::{Input, Text};
use node_common::secs;

#[test]
fn all_three_go_on_while_nobody_hears_them() {
    let Together {
        mut world,
        device,
        lights,
        stored,
        measured,
        tool,
        ..
    } = start();
    world.devices[0].is_away = true;
    world.advance(secs(5));
    assert_eq!(tool.status().radio, Radio::Ready);
    assert_eq!(lights.0.borrow().as_ref().unwrap().0, "");

    // The sign is no person, so there is only the channel to write to.
    device.press(Input::Send(Text::new("hello").unwrap()));
    world.advance(secs(1));
    assert_eq!(*device.lines.borrow(), ["to sign: hello"]);
    world.advance(secs(120));
    assert_eq!(*device.lines.borrow(), ["to sign: hello (sent)"]);

    // The sensor measures again when it is time, though nobody stores anything.
    assert_eq!(measured.get(), 1);
    world.advance(secs(900));
    assert_eq!(measured.get(), 2);
    assert!(stored.borrow().is_empty());
    for device in &world.devices {
        assert!(!device.chip.watchdog_bites());
    }
}
