use amigo_sim::{Channel, Db, Flooder, Stats, World, secs};

/// Two nodes send to a third between them. `linked`: whether they hear each other.
fn two_senders(seed: u64, linked: bool) -> Stats {
    let mut w = World::new(seed);
    let sender = || {
        Flooder::new()
            .every(secs(4))
            .stop_at(secs(900))
            .hourly(secs(3600))
            .no_relay()
    };
    let a = w.add("A", (0, 0), sender());
    let b = w.add("B", (2000, 0), sender());
    let middle = w.add("Middle", (1000, 0), Flooder::new().no_relay());
    let mut links = vec![(a, middle), (b, middle)];
    if linked {
        links.push((a, b));
    }
    w.only_links(&links);
    w.run_for(secs(900));
    w.finish();
    w.stats().clone()
}

#[test]
fn hidden_senders_collide_and_linked_ones_seldom_do() {
    for seed in 1..=5 {
        let (hidden, linked) = (two_senders(seed, false), two_senders(seed, true));
        assert!(hidden.frames > 300 && linked.frames > 300);
        assert!(hidden.collisions > 50, "{hidden:?}");
        assert!(
            linked.collisions * 10 < hidden.collisions,
            "{} of {} left",
            linked.collisions,
            hidden.collisions
        );
    }
}

/// The figure of the model: about 4 km at SF8 with 10 dBm, less or more by the shadow of each link.
#[test]
fn positions_decide_who_hears_whom() {
    let channel = Channel {
        shadowing: Db(0),
        ..Channel::default()
    };
    let mut w = World::with_channel(1, channel);
    let a = w.add(
        "A",
        (0, 0),
        Flooder::new().every(secs(10)).stop_at(secs(100)),
    );
    let near = w.add("Near", (1000, 0), Flooder::new().no_relay());
    let far = w.add("Far", (0, 9000), Flooder::new().no_relay());
    w.run_for(secs(100));
    assert!(w.node::<Flooder>(near).delivered() > 3);
    assert_eq!(w.node::<Flooder>(far).delivered(), 0);
    assert_eq!(w.name(a), "A");
    w.finish();
}
