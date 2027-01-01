//! Time on air compared with RadioLib's own code, from the stock library that
//! `make stock` builds.

use amigo_radio::airtime::{preamble_symbols, time_on_air};
use amigo_radio::{Hertz, LoraParams};
use amigo_stock::{Functions, Version};

#[test]
fn airtime_matches_radiolib() {
    // Without the library this fails, and the message has the command that builds it.
    let stock = Functions::open(Version::Current).unwrap();
    let mut compared = 0;
    for bandwidth in LoraParams::BANDWIDTHS {
        let Hertz(hz) = bandwidth;
        let khz = hz as f32 / 1_000.0;
        for sf in 5..=12 {
            for cr in 5..=8 {
                let lora = LoraParams { bandwidth, sf, cr };
                for len in 1..=255 {
                    let radiolib = stock.time_on_air_us(khz, sf, cr, preamble_symbols(sf), len);
                    let ours = time_on_air(&lora, len).as_micros();
                    assert_eq!(ours, u64::from(radiolib), "{lora:?}, {len} bytes");
                    compared += 1;
                }
            }
        }
    }
    assert_eq!(compared, 10 * 8 * 4 * 255);
}
