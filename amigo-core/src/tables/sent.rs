use amigo_proto::Sealed;
use sha2::{Digest, Sha256};

use crate::types::SentRow;

/// The encrypted packets that we sent last, to recognise one that somebody sends back.
///
/// Two nodes share one key for both directions. So with its two address bytes exchanged, our own
/// message would open, and its packet hash would be new. Its check bytes and ciphertext cannot be
/// changed, so they give it away. MeshCore does this for answers to commands only
/// (`ReplyEchoGuard.h`).
///
/// A ring: after as many packets as there are rows, an old one is forgotten.
#[derive(Debug)]
pub struct Sent<'r> {
    rows: &'r mut [SentRow],
    next: usize,
}

impl<'r> Sent<'r> {
    /// Starts empty.
    pub fn new(rows: &'r mut [SentRow]) -> Self {
        rows.fill(SentRow::EMPTY);
        Self { rows, next: 0 }
    }

    /// Remembers a packet to one other node. To be called for each one that we encrypt.
    pub fn add(&mut self, sealed: &Sealed<'_>) {
        if let Some(oldest) = self.rows.get_mut(self.next) {
            *oldest = fingerprint(sealed);
            self.next += 1;
        }
        if self.next >= self.rows.len() {
            self.next = 0;
        }
    }

    /// Whether we sent this ourselves. To be asked before a packet from the air is opened.
    pub fn contains(&self, sealed: &Sealed<'_>) -> bool {
        let wanted = fingerprint(sealed);
        wanted != SentRow::EMPTY && self.rows.contains(&wanted)
    }
}

fn fingerprint(sealed: &Sealed<'_>) -> SentRow {
    let hash = Sha256::new()
        .chain_update(sealed.mac)
        .chain_update(sealed.ciphertext)
        .finalize();
    let [a, b, c, d, e, f, g, h, ..] = <[u8; 32]>::from(hash);
    SentRow([a, b, c, d, e, f, g, h])
}
