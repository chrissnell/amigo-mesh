//! Whole runs between stock nodes, for each version and for both mixes of the two. The runs check
//! themselves.

use amigo_stock::{
    Version,
    mini::World,
    scenario::{self, Versions},
};

fn all_mixes(name: &str, check: impl Fn(&World)) {
    let (current, previous) = (Version::Current, Version::Previous);
    for (rest, relay) in [
        (current, current),
        (previous, previous),
        (current, previous),
        (previous, current),
    ] {
        let world = scenario::run(name, Versions { rest, relay }, 1).unwrap();
        check(&world);
    }
}

#[test]
fn admin_over_two_hops() {
    all_mixes("admin", |world| {
        assert!(world.sent.iter().any(|s| s.kind() == 9), "no trace");
        assert_eq!(world.collisions, 0);
    });
}

#[test]
fn room_server_login_and_post() {
    all_mixes("room", |world| {
        assert!(world.log.contains("Bob app <- signed message"))
    });
}

#[test]
fn region_and_two_byte_path() {
    all_mixes("region", |world| {
        assert!(world.log.contains("route=TFLOOD hops=2 hash=2B"))
    });
}
