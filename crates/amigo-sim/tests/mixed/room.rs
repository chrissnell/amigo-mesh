use amigo_sim::app::{Event, console_expect, key_of};
use amigo_sim::{App, Stock, World, secs};

use crate::mesh::{Mix, mixes_of_versions, run_all, swaps};
use crate::people::{log_in, log_in_in_vain, until};

/// Alice - R0 - Room - Bob. Both log in; Alice posts, and the room server passes it on to Bob.
fn room(w: &mut World, mix: &Mix) {
    let r0 = mix.repeater(w, 0).node;
    let alice = mix.companion(w, "Alice");
    let room = w.add("Room", (0, 0), Stock::room(mix.rest));
    let bob = mix.companion(w, "Bob");
    w.only_links(&[(alice, r0), (r0, room), (room, bob)]);
    w.run_for(secs(3));
    let [a, b] = [alice, bob].map(|i| App::open(w, i));
    console_expect(w, room, "set name Room", "OK");
    w.run_for(secs(30));
    for _ in 0..2 {
        console_expect(w, room, "advert", "OK");
        w.run_for(secs(15));
    }
    let [key, author] = [room, alice].map(|i| key_of(w, i));

    log_in_in_vain(w, a, &key, "wrong");
    log_in(w, a, &key, "hello");
    log_in(w, b, &key, "hello");
    b.events(w);
    let post = "first post";
    let confirmed = |e: &Event| matches!(e, Event::Confirmed(_));
    let own = until(w, a, post, 60, |w| a.text(w, &key, post), confirmed);
    assert!(
        !own.iter().any(|e| matches!(e, Event::Text { .. })),
        "Alice got her own post"
    );
    // The server tries again until Bob's companion acknowledges.
    w.run_for(secs(120));
    let expected = [&author.0[..4], post.as_bytes()].concat();
    let pushed = |e: &Event| match e {
        Event::Text {
            from, kind, text, ..
        } => from[..] == key.0[..6] && *kind == 2 && *text == expected,
        _ => false,
    };
    assert!(
        b.events(w).iter().any(|(_, e)| pushed(e)),
        "Bob got no post"
    );
}

#[test]
fn posts_in_a_room() {
    run_all(mixes_of_versions(&swaps(1)), room, |_, _| {});
}
