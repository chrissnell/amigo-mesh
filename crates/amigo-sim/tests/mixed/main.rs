//! Whole meshes of MeshCore's programs, in every mix of versions, and with ours in their places.
//!
//! `make mixed` runs them with 30 seeds and both versions, `make verify` with one of each. Each run is made
//! twice, and must give the same log.

mod admin;
mod delivery;
mod letters;
mod mesh;
mod people;
mod region;
mod relaying;
mod room;

use amigo_sim::{World, check_repeatable, seeds, stock_versions};
use amigo_stock::Version;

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
