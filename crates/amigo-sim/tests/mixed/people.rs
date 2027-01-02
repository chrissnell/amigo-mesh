//! People who use a mesh: they wait for an answer, and try again if none comes.

use amigo_proto::{NodeType, PublicKey};
use amigo_sim::app::Event;
use amigo_sim::{App, World, secs};

/// How often a person tries. Frames get lost in collisions, and a text without an acknowledgement is one
/// that the phone app sends again, too.
const TRIES: usize = 4;

/// Does something until its answer comes, and returns the events of the last try.
pub fn until(
    w: &mut World,
    app: App,
    what: &str,
    wait: u64,
    act: impl Fn(&mut World),
    answer: impl Fn(&Event) -> bool,
) -> Vec<Event> {
    app.events(w);
    for n in 1..=TRIES {
        w.say(format!("{what}, try {n}"));
        act(w);
        w.run_for(secs(wait));
        let events: Vec<Event> = app.events(w).into_iter().map(|(_, event)| event).collect();
        if events.iter().any(&answer) {
            return events;
        }
    }
    panic!("no answer to {what} in {TRIES} tries");
}

/// Sends a text until it is acknowledged, and checks that it was shown once.
pub fn text(w: &mut World, from: App, to: App, key: &PublicKey, text: &str) {
    to.events(w);
    let confirmed = |e: &Event| matches!(e, Event::Confirmed(_));
    until(w, from, text, 20, |w| from.text(w, key, text), confirmed);
    let shown = |e: &Event| matches!(e, Event::Text { text: t, .. } if t == text.as_bytes());
    assert!(to.events(w).iter().any(|(_, e)| shown(e)), "{text:?}");
}

/// Gives a companion a contact without a path (`examples/companion_radio/MyMesh.cpp:194-218`).
pub fn add_contact(w: &mut World, app: App, key: &PublicKey, kind: NodeType) {
    let kind = [kind.bits(), 0, 0xFF];
    app.send(w, &[&[9], &key.0[..], &kind, &[0; 64 + 32 + 4]].concat());
    w.run_for(secs(1));
}

/// The types and names of a companion's contacts, sorted.
pub fn contacts(w: &mut World, app: App) -> Vec<(u8, String)> {
    app.events(w);
    app.send(w, &[4]);
    w.run_for(secs(2));
    let events = app.events(w).into_iter();
    let contacts = events.filter_map(|(_, event)| match event {
        Event::Other(frame) if frame[0] == 3 => {
            let name = frame[100..132].split(|byte| *byte == 0).next().unwrap();
            Some((frame[33], String::from_utf8(name.to_vec()).unwrap()))
        }
        _ => None,
    });
    let mut contacts: Vec<_> = contacts.collect();
    contacts.sort_unstable();
    contacts
}

/// Asks until something comes that `pick` takes. `None` if nothing does, which is what a refusal looks like.
pub fn ask<T>(
    w: &mut World,
    app: App,
    act: impl Fn(&mut World),
    pick: impl Fn(Event) -> Option<T>,
) -> Option<T> {
    (0..TRIES).find_map(|_| {
        app.events(w);
        act(w);
        w.run_for(secs(15));
        app.events(w).into_iter().find_map(|(_, event)| pick(event))
    })
}

/// The reply to a command over the air.
pub fn reply(w: &mut World, app: App, to: &PublicKey, line: &str) -> Option<String> {
    let text = |event| match event {
        Event::Text { kind: 1, text, .. } => Some(String::from_utf8(text).unwrap()),
        _ => None,
    };
    ask(w, app, |w| app.command(w, to, line), text)
}

/// Gives a command over the air, and checks the answer.
pub fn command(w: &mut World, app: App, to: &PublicKey, line: &str, expected: &str) {
    let answer = |e: &Event| match e {
        Event::Text { from, text, .. } => {
            from[..] == to.0[..6] && String::from_utf8_lossy(text).contains(expected)
        }
        _ => false,
    };
    until(w, app, line, 15, |w| app.command(w, to, line), answer);
}

pub fn log_in(w: &mut World, app: App, to: &PublicKey, password: &str) {
    let accepted = |e: &Event| matches!(e, Event::LoggedIn(key) if key[..] == to.0[..6]);
    until(
        w,
        app,
        "login",
        20,
        |w| app.log_in(w, to, password),
        accepted,
    );
}

/// Nobody answers a wrong password.
pub fn log_in_in_vain(w: &mut World, app: App, to: &PublicKey, password: &str) {
    app.events(w);
    app.log_in(w, to, password);
    w.run_for(secs(20));
    let events = app.events(w);
    assert!(
        !events.iter().any(|(_, e)| matches!(e, Event::LoggedIn(_))),
        "{password:?} was accepted"
    );
}
