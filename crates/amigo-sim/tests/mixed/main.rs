//! Whole meshes of MeshCore's programs, in every mix of versions, and with ours in their places.
//!
//! `make mixed` runs them with 30 seeds and both versions, `make verify` with one of each. Each run is made
//! twice, and must give the same log.

mod admin;
mod combined;
mod day;
mod delivery;
mod differences;
mod finding;
mod letters;
mod mesh;
mod people;
mod region;
mod relaying;
mod room;
mod servers;
mod signed;

use std::env;

use amigo_sim::{World, check_repeatable, stock_versions};
use amigo_stock::Version;

/// The seeds to run with. `SEEDS` is the name in the Makefile, and alone it would mean one seed.
fn seeds() -> Vec<u64> {
    let is_set = |name| env::var_os(name).is_some();
    assert!(
        !is_set("SEEDS") || is_set("AMIGO_SEEDS") || is_set("AMIGO_SEED"),
        "SEEDS does nothing here. Set AMIGO_SEEDS, or use `make mixed SEEDS=...`"
    );
    amigo_sim::seeds()
}

/// The versions of one run.
#[derive(Clone, Copy, Debug)]
struct Versions {
    /// That of the first repeater.
    relay: Version,
    /// That of all other nodes.
    rest: Version,
}

fn every_mix(scenario: impl Fn(&mut World, Versions)) {
    for relay in stock_versions() {
        for rest in stock_versions() {
            let versions = Versions { relay, rest };
            for seed in seeds() {
                check_repeatable(seed, |w| {
                    w.say(format!("{versions:?}"));
                    scenario(w, versions);
                });
            }
        }
    }
}
