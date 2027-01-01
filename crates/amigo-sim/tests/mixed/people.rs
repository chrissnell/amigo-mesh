//! People who use a mesh: they wait for an answer, and try again if none comes.

use amigo_proto::PublicKey;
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
