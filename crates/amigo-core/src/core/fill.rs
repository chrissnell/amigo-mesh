//! What the application has in its code, added to the tables at every start.

use amigo_proto::PublicKey;

use crate::change::channel_row;
use crate::config::{CodeChannel, CodeContact};
use crate::tables::{Channels, Contacts};
use crate::types::SignerSource;
use crate::types::{ContactEntry, ContactFlags, EpochSecs, ShortStr, SignerList, SignerRow};

/// How many entries of [`NodeConfig`](crate::NodeConfig) cannot be used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    pub contacts: usize,
    /// Also those whose name is empty or too long.
    pub channels: usize,
    pub signers: usize,
}

/// A known contact keeps its path and times. None of them is ever evicted.
pub(super) fn contacts(contacts: &mut Contacts<'_>, code: &[CodeContact]) -> usize {
    let keep = |contacts: &mut Contacts<'_>, contact: &CodeContact, id| {
        let row = contacts.get_mut(id)?;
        row.flags = row.flags.with(contact.flags()).with(ContactFlags::IN_USE);
        Some(())
    };
    // The known ones first, so that a new one cannot push them out.
    for contact in code {
        let known = contacts.find(&contact.key);
        known.and_then(|id| keep(contacts, contact, id));
    }
    let mut add = |contact: &CodeContact| {
        let new = ContactEntry::new(contact.key, contact.node_type, EpochSecs(0));
        let id = contacts.insert(new).ok()?.slot();
        keep(contacts, contact, id)
    };
    code.iter().filter(|new| add(new).is_none()).count()
}

/// A channel that is there already keeps its row and name.
pub(super) fn channels(channels: &mut Channels<'_>, code: &[CodeChannel]) -> usize {
    let mut add = |new: &CodeChannel| {
        let name = ShortStr::new(new.name).filter(|name| !name.is_empty())?;
        let row = channel_row(name, &new.secret, new.key_len);
        if channels.iter().any(|(_, old)| old.secret == row.secret) {
            return Some(());
        }
        channels.set(channels.free()?, Some(row)).then_some(())
    };
    code.iter().filter(|new| add(new).is_none()).count()
}

/// A known signer keeps its number, so that old commands stay refused, and so does one that is no
/// longer in the code. No row is ever freed for another signer.
///
/// A new one starts at the time, as one that a command adds. Its key can have been in the list before.
/// Without a clock that went on, `time` is the saved mark, and no time before the start was later.
pub(super) fn signers(list: &mut SignerList, code: &[PublicKey], time: EpochSecs) -> usize {
    for row in list.rows.iter_mut().flatten() {
        if row.source == SignerSource::Code && !code.contains(&row.key) {
            row.removed = true;
        }
    }
    let start = list.floor.max(time.0);
    let mut add = |key: &PublicKey| {
        let known = list.rows.iter_mut().flatten().find(|row| row.key == *key);
        if let Some(row) = known {
            (row.source, row.removed) = (SignerSource::Code, false);
            return Some(());
        }
        let free = list.rows.iter_mut().find(|row| row.is_none())?;
        *free = Some(SignerRow {
            key: *key,
            source: SignerSource::Code,
            removed: false,
            last_number: start,
            last_signature: [0; 4],
        });
        Some(())
    };
    code.iter().filter(|key| add(key).is_none()).count()
}
