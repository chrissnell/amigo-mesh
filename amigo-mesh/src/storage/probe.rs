//! Looks at stores before the storage library may touch them.
//!
//! The library can erase a page while it only looks for a value, and reports erased flash and
//! damaged flash alike as "nothing there". Whether a store was ever used must therefore be
//! known before.

use core::time::Duration;

use embedded_storage_async::nor_flash::ReadNorFlash;

use super::decide::{Contents, Stores};

/// How often a failing read is tried before the store counts as [`Contents::Failed`].
pub const READ_TRIES: u32 = 3;
/// How long `pause` should wait between two tries.
pub const RETRY_PAUSE: Duration = Duration::from_millis(100);

const CHUNK: usize = 256;

/// Reads a store until something in it is not blank. It changes nothing.
///
/// `pause` waits for [`RETRY_PAUSE`]. The caller supplies it because no timer may be running
/// yet while a node starts.
pub async fn probe<F: ReadNorFlash>(flash: &mut F, mut pause: impl AsyncFnMut()) -> Contents {
    let mut offset = 0;
    let mut left = flash.capacity();
    while left > 0 {
        let mut buffer = [0; CHUNK];
        let (chunk, _) = buffer.split_at_mut(left.min(CHUNK));
        let mut tries = 1;
        while flash.read(offset, chunk).await.is_err() {
            if tries == READ_TRIES {
                return Contents::Failed;
            }
            tries += 1;
            pause().await;
        }
        if chunk.iter().any(|byte| *byte != 0xFF) {
            return Contents::Used;
        }
        offset += chunk.len() as u32;
        left -= chunk.len();
    }
    Contents::Blank
}

/// Probes the three stores that decide whether this is a first start.
///
/// If all are blank, they are read a second time, because the answer decides whether the node
/// silently gets a new identity.
pub async fn probe_stores<F: ReadNorFlash>(
    core_a: &mut F,
    core_b: &mut F,
    last_known_good: &mut F,
    mut pause: impl AsyncFnMut(),
) -> Stores {
    let mut stores = Stores::BLANK;
    for _ in 0..2 {
        stores = Stores {
            core_a: probe(core_a, &mut pause).await,
            core_b: probe(core_b, &mut pause).await,
            last_known_good: probe(last_known_good, &mut pause).await,
        };
        if stores != Stores::BLANK {
            break;
        }
    }
    stores
}
