use amigo_sim::app::{Event, console, console_expect, key_of};
use amigo_sim::{App, Stock, World, secs};

use crate::people::{command, log_in, log_in_in_vain, text, until};
use crate::{Versions, every_mix};

/// Alice - R1 - R2 - Bob, and Sens at R2. Adverts, texts, administration over the air, telemetry, a trace,
/// and a reboot.
fn admin(w: &mut World, versions: Versions) {
    let Versions { relay, rest } = versions;
    let alice = w.add("Alice", (0, 0), Stock::companion(rest));
    let r1 = w.add("R1", (0, 0), Stock::repeater(relay));
    let r2 = w.add("R2", (0, 0), Stock::repeater(rest));
    let sens = w.add("Sens", (0, 0), Stock::sensor(rest));
    let bob = w.add("Bob", (0, 0), Stock::companion(rest));
    w.only_links(&[(alice, r1), (r1, r2), (r2, sens), (r2, bob)]);
    w.run_for(secs(3));
    let servers = [r1, r2, sens];
    for i in servers {
        console_expect(w, i, "ver", "-> v1.");
        let line = format!("set name {}", w.name(i));
        console_expect(w, i, &line, "OK");
    }
    let [a, b] = [alice, bob].map(|i| App::open(w, i));
    w.run_for(secs(30));
    // Twice, because an advert has no acknowledgement.
    for _ in 0..2 {
        for i in servers {
            console_expect(w, i, "advert", "OK");
            w.run_for(secs(15));
        }
        for app in [a, b] {
            app.advert(w, true);
            w.run_for(secs(15));
        }
    }
    let [k1, k2, ks, kb] = [r1, r2, sens, bob].map(|i| key_of(w, i));

    for line in ["hello bob", "second, direct"] {
        text(w, a, b, &kb, line);
    }

    log_in_in_vain(w, a, &k2, "nope");
    log_in(w, a, &k2, "password");
    for (line, reply) in [
        ("ver", "v1."),
        ("get name", "R2"),
        ("clock", "2027"),
        ("neighbors", ""),
        ("set flood.max 32", "OK"),
        ("get flood.max", "32"),
        ("region", "*"),
    ] {
        command(w, a, &k2, line, reply);
    }
    let status = |e: &Event| matches!(e, Event::Status(_));
    until(w, a, "status", 15, |w| a.ask_status(w, &k2), status);

    log_in(w, a, &ks, "password");
    let telemetry = |e: &Event| matches!(e, Event::Telemetry(_));
    until(
        w,
        a,
        "telemetry",
        15,
        |w| a.ask_telemetry(w, &ks),
        telemetry,
    );
    command(w, a, &ks, "magic", "");

    let route = [k1.0[0], k2.0[0], k1.0[0]];
    let trace = |e: &Event| matches!(e, Event::Trace(_));
    until(w, a, "trace", 15, |w| a.trace(w, 1, &route), trace);

    a.command(w, &k2, "reboot");
    w.run_for(secs(15));
    if w.node::<Stock>(r2).inner().reboots() == 0 {
        console(w, r2, "reboot"); // the command got lost
        w.run_for(secs(15));
    }
    assert_eq!(w.node::<Stock>(r2).inner().reboots(), 1);
    assert_eq!(key_of(w, r2), k2);
    console_expect(w, r2, "get flood.max", "32");
    command(w, a, &k2, "get name", "R2");
}

#[test]
fn administration_over_the_air() {
    every_mix(admin);
}
