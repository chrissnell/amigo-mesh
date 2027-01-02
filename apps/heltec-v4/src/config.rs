//! What this firmware fixes in code.

use amigo_core::config::{BoardLimits, EndpointKind, Profile};
use amigo_core::{EpochSecs, NodeConfig};
use amigo_radio::{Dbm, Hertz};

/// What differs from build to build.
pub struct Build {
    pub version: &'static str,
    pub board: &'static str,
    pub date: &'static str,
    pub time: EpochSecs,
}

/// A new node has no frequency, and so its radio stays off until somebody sets one. It has no
/// password either, so nobody can log in. Its name is the start of its public key.
pub const fn node(build: Build) -> NodeConfig {
    NodeConfig {
        profile: Profile::Combined(EndpointKind::Chat),
        relay_allowed: true,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            // The chip's range from -9 to 10 dBm and the amplifier's nominal 12 dB. MeshCore has
            // the same default.
            min_power: Dbm::from_whole(3),
            max_power: Dbm::from_whole(22),
            default_power: Dbm::from_whole(22),
            fem_rx_gain: true,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: &[],
        version: build.version,
        board_name: build.board,
        build_date: build.date,
        build_time: build.time,
    }
}
