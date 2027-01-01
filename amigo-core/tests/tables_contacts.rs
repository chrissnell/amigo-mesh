//! The endpoint's contacts: lookup, eviction, old adverts, restoring.

use amigo_core::tables::{Clients, Contacts, Full, Lookup, Placed, RestoreError, peers};
use amigo_core::{
    ContactEntry, ContactFlags, ContactId, ContactRow, CoreResources, EpochSecs, IdentitySlot,
    PeerId, Permissions, RowStore,
};
use amigo_proto::{NodeHash, NodeType, PublicKey, SharedSecret};
use proptest::prelude::*;

const PROTECTED: [ContactFlags; 3] = [
    ContactFlags::FAVOURITE,
    ContactFlags::ADMIN,
    ContactFlags::IN_USE,
];

/// The first byte is `n` modulo 251 plus 1, so never 0, and many numbers share it.
fn key(n: u32) -> PublicKey {
    let mut key = [0x55; 32];
    key[0] = (n % 251 + 1) as u8;
    key[28..].copy_from_slice(&n.to_le_bytes());
    PublicKey(key)
}

fn contact(n: u32, heard: u32) -> ContactEntry {
    ContactEntry::new(key(n), NodeType::CHAT, EpochSecs(heard))
}

fn with_flags(n: u32, heard: u32, flags: ContactFlags) -> ContactEntry {
    ContactEntry {
        flags,
        ..contact(n, heard)
    }
}

#[test]
fn slot_stable_after_removals() {
    let mut store = RowStore::<ContactEntry, 4>::new();
    let mut contacts = Contacts::new(store.rows());
    let ids = [1, 2, 3, 4].map(|n| contacts.insert(contact(n, n)).unwrap().slot());
    assert_eq!(ids.map(|id| id.index()), [0, 1, 2, 3]);

    assert_eq!(contacts.remove(ids[0]).unwrap().key, key(1));
    assert_eq!(contacts.remove(ids[2]).unwrap().key, key(3));
    assert_eq!(contacts.remove(ids[2]), None);
    for n in [2, 4] {
        assert_eq!(contacts.find(&key(n)), Some(ids[n as usize - 1]));
        assert_eq!(contacts.get(ids[n as usize - 1]).unwrap().key, key(n));
    }
    let id = contacts.insert(contact(5, 5)).unwrap().slot();
    assert_eq!(id.index(), 0, "the first empty row");
    assert_eq!(contacts.in_row(ContactRow(0)), Some(id));
    assert_eq!(contacts.in_row(ContactRow(2)), None);
}

#[test]
fn gen_catches_reuse() {
    let mut store = RowStore::<ContactEntry, 1>::new();
    let mut contacts = Contacts::new(store.rows());
    let first = contacts.insert(contact(1, 1)).unwrap().slot();
    let placed = contacts.insert(contact(2, 2)).unwrap();
    let second = placed.slot();
    assert_eq!(
        placed,
        Placed::Replaced {
            slot: second,
            old: key(1)
        }
    );
    assert_eq!(second.index(), first.index());
    assert_eq!(contacts.get(first), None, "evicted");
    assert_eq!(contacts.get_mut(first), None);
    contacts.heard(first, EpochSecs(99));
    assert!(!contacts.accept_advert(first, EpochSecs(99), EpochSecs(99)));
    assert_eq!(contacts.get(second), Some(&contact(2, 2)), "untouched");

    contacts.remove(second).unwrap();
    let third = contacts.insert(contact(2, 2)).unwrap().slot();
    assert_ne!(second, third, "the same node, added again");
}

#[test]
fn known_contact_is_unchanged() {
    let mut store = RowStore::<ContactEntry, 2>::new();
    let mut contacts = Contacts::new(store.rows());
    let id = contacts
        .insert(with_flags(1, 5, ContactFlags::FAVOURITE))
        .unwrap()
        .slot();
    assert_eq!(contacts.insert(contact(1, 9)), Ok(Placed::Known(id)));
    assert_eq!(
        contacts.get(id),
        Some(&with_flags(1, 5, ContactFlags::FAVOURITE))
    );
    assert_eq!(contacts.iter().count(), 1);
}

#[test]
fn contact_heard_longest_ago_goes() {
    let mut store = RowStore::<ContactEntry, 3>::new();
    let mut contacts = Contacts::new(store.rows());
    for (n, heard) in [(1, 30), (2, 10), (3, 20)] {
        contacts.insert(contact(n, heard)).unwrap();
    }
    let second = contacts.find(&key(2)).unwrap();
    contacts.heard(second, EpochSecs(40));
    for (n, gone) in [(4, 3), (5, 1), (6, 2)] {
        match contacts.insert(contact(n, 50)).unwrap() {
            Placed::Replaced { old, .. } => assert_eq!(old, key(gone)),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn contact_protected_never_evicted() {
    let mut store = RowStore::<ContactEntry, 4>::new();
    let mut contacts = Contacts::new(store.rows());
    for (n, flags) in (1..).zip(PROTECTED) {
        contacts.insert(with_flags(n, 0, flags)).unwrap();
    }
    let others = ContactFlags(!PROTECTED.iter().fold(0, |all, flag| all | flag.0));
    contacts.insert(with_flags(4, 1000, others)).unwrap();

    let placed = contacts.insert(contact(5, 1)).unwrap();
    assert!(matches!(placed, Placed::Replaced { old, .. } if old == key(4)));
    contacts.get_mut(placed.slot()).unwrap().flags = ContactFlags::FAVOURITE;

    // Also for one that would be protected itself.
    for flags in [ContactFlags(0), ContactFlags::IN_USE] {
        assert_eq!(contacts.insert(with_flags(6, 2000, flags)), Err(Full));
    }
    for n in [1, 2, 3, 5] {
        assert!(contacts.find(&key(n)).is_some());
    }
}

/// In the real size: invented nodes only push out each other, and whoever is not protected and
/// silent for longer.
#[test]
fn contact_flood_of_fake_adverts() {
    let mut store = Box::new(CoreResources::<200>::new());
    let mut contacts = Contacts::new(store.tables().contacts);
    for n in 0..150 {
        let flags = PROTECTED[n as usize % 3];
        contacts.insert(with_flags(n, n, flags)).unwrap();
    }
    let friend = contacts.insert(contact(150, 1)).unwrap().slot();
    for n in 1000..21_000 {
        contacts.insert(contact(n, n)).unwrap();
        contacts.heard(friend, EpochSecs(n));
        assert!(contacts.iter().count() <= 200);
    }
    for n in 0..=150 {
        let id = contacts.find(&key(n)).unwrap();
        assert_eq!(u32::from(id.index()), n);
    }
    // The newest of the others.
    for n in 21_000 - 49..21_000 {
        assert!(contacts.find(&key(n)).is_some(), "{n}");
    }
}

#[test]
fn old_advert_refused() {
    let mut store = RowStore::<ContactEntry, 1>::new();
    let mut contacts = Contacts::new(store.rows());
    let id = contacts.insert(contact(1, 5)).unwrap().slot();
    assert!(!contacts.accept_advert(id, EpochSecs(0), EpochSecs(6)));
    assert!(contacts.accept_advert(id, EpochSecs(100), EpochSecs(7)));
    for sent in [100, 99] {
        assert!(!contacts.accept_advert(id, EpochSecs(sent), EpochSecs(8)));
    }
    let row = contacts.get(id).unwrap();
    assert_eq!(
        (row.last_advert, row.last_heard),
        (EpochSecs(100), EpochSecs(7))
    );
}

#[test]
fn hash_collision_tries_all() {
    let (endpoint, relay) = (IdentitySlot::Endpoint, IdentitySlot::Relay);
    let mut store = Box::new(CoreResources::<40, 8>::new());
    let tables = store.tables();
    let mut contacts = Contacts::new(tables.contacts);
    let mut clients = Clients::new(tables.clients);

    // 30 contacts with the same first byte, more than MeshCore tries, and one with another.
    let same = |n: u32| key(n * 251);
    for n in 0..30 {
        let new = ContactEntry::new(same(n), NodeType::CHAT, EpochSecs(0));
        contacts.insert(new).unwrap();
    }
    contacts.insert(contact(1, 0)).unwrap();
    for (identity, n) in [(endpoint, 5), (endpoint, 40), (relay, 40), (relay, 41)] {
        let placed = clients.login(identity, &same(n), Permissions(3), false);
        let client = clients.get_mut(placed.unwrap().slot()).unwrap();
        client.secret = Some(SharedSecret([n as u8; 32]));
    }
    clients
        .login(relay, &key(1), Permissions(3), false)
        .unwrap();

    let hash = same(0).node_hash();
    let found = |identity| {
        peers(&contacts, &clients, identity, hash)
            .map(|peer| (matches!(peer.id, PeerId::Contact(_)), *peer.key))
            .collect::<Vec<_>>()
    };
    let mut expected: Vec<_> = (0..30).map(|n| (true, same(n))).collect();
    expected.extend([(false, same(5)), (false, same(40))]);
    assert_eq!(found(endpoint), expected, "one of them in both tables");
    assert_eq!(found(relay), [(false, same(40)), (false, same(41))]);

    for peer in peers(&contacts, &clients, endpoint, hash) {
        match peer.id {
            PeerId::Contact(id) => {
                assert_eq!(contacts.get(id).unwrap().key, *peer.key);
                assert_eq!(peer.secret, None);
            }
            PeerId::Client(id) => {
                let client = clients.get(id).unwrap();
                assert_eq!((client.key, client.identity), (*peer.key, endpoint));
                assert_eq!(peer.secret, client.secret.as_ref());
                assert!(peer.secret.is_some());
            }
            PeerId::Own(_) => panic!("has no row"),
        }
    }
    assert_eq!(
        peers(&contacts, &clients, relay, NodeHash([0xFF])).count(),
        0
    );
}

#[test]
fn key_of_zeros_never_matches() {
    let zeros = PublicKey([0; 32]);
    let mut store = Box::new(CoreResources::<2, 2>::new());
    let tables = store.tables();
    let mut contacts = Contacts::new(tables.contacts);
    let mut clients = Clients::new(tables.clients);
    let new = |key| ContactEntry::new(key, NodeType::CHAT, EpochSecs(0));
    contacts.insert(new(zeros)).unwrap();
    for identity in IdentitySlot::ALL {
        clients
            .login(identity, &zeros, Permissions(3), false)
            .unwrap();
        assert_eq!(
            peers(&contacts, &clients, identity, NodeHash([0])).count(),
            0
        );
    }
    let mut almost = zeros;
    almost.0[31] = 1;
    contacts.insert(new(almost)).unwrap();
    assert_eq!(contacts.candidates(NodeHash([0])).count(), 1);
}

#[test]
fn prefix_finds_one_or_says_why_not() {
    let mut store = RowStore::<ContactEntry, 4>::new();
    let mut contacts = Contacts::new(store.rows());
    let first = contacts.insert(contact(0, 0)).unwrap().slot();
    contacts.insert(contact(251, 0)).unwrap();
    assert_eq!(contacts.by_prefix(&key(0).0), Lookup::Unique(first));
    assert_eq!(contacts.by_prefix(&key(0).0[..29]), Lookup::Unique(first));
    assert_eq!(contacts.by_prefix(&key(0).0[..28]), Lookup::Ambiguous);
    assert_eq!(contacts.by_prefix(&[0x77]), Lookup::Unknown);
    assert_eq!(contacts.by_prefix(&[]), Lookup::Unknown);
}

#[test]
fn restored_in_its_row() {
    let mut store = RowStore::<ContactEntry, 4>::new();
    let mut contacts = Contacts::new(store.rows());
    let saved = with_flags(1, 7, ContactFlags::FAVOURITE);
    assert_eq!(contacts.restore(ContactRow(2), &saved), Ok(()));
    assert_eq!(contacts.restore(ContactRow(2), &saved), Ok(()), "again");
    assert_eq!(contacts.values()[2].as_ref(), Some(&saved));
    assert_eq!(
        contacts.restore(ContactRow(4), &saved),
        Err(RestoreError::NoSuchRow)
    );
    assert_eq!(contacts.iter().count(), 1);
}

/// Left behind by a power cut between two saves. Whichever row comes first, the same one stays.
#[test]
fn restored_twice_keeps_the_one_heard_last() {
    let rows = [(ContactRow(0), 10), (ContactRow(3), 20)];
    for rows in [rows, [rows[1], rows[0]]] {
        let mut store = RowStore::<ContactEntry, 4>::new();
        let mut contacts = Contacts::new(store.rows());
        let [first, second] = rows.map(|(row, heard)| contacts.restore(row, &contact(1, heard)));
        assert_eq!(first, Ok(()));
        assert_eq!(second, Err(RestoreError::Duplicate(0)));
        let left: Vec<_> = contacts.iter().map(|(id, row)| (id.index(), row)).collect();
        assert_eq!(left, [(3, &contact(1, 20))]);
    }
}

#[derive(Clone, Debug)]
enum Op {
    Insert(u32, u8),
    Heard(u32),
    Flags(u32, u8),
    Remove(u32),
}

fn op() -> impl Strategy<Value = Op> {
    let flags =
        prop_oneof![3 => Just(0), 1 => Just(1), 1 => Just(0x40), 1 => Just(0x80), 1 => Just(0x0E)];
    let n = 0..12u32;
    prop_oneof![
        5 => (n.clone(), flags.clone()).prop_map(|(n, flags)| Op::Insert(n, flags)),
        2 => n.clone().prop_map(Op::Heard),
        1 => (n.clone(), flags).prop_map(|(n, flags)| Op::Flags(n, flags)),
        1 => n.prop_map(Op::Remove),
    ]
}

struct Known {
    n: u32,
    flags: u8,
    heard: u32,
    id: ContactId,
}

proptest! {
    /// Against a plain list, which remembers the slot that each contact got.
    #[test]
    fn table_never_exceeds_bound(ops in prop::collection::vec((op(), 0..3u32), 1..120)) {
        const ROWS: usize = 5;
        let mut store = RowStore::<ContactEntry, ROWS>::new();
        let mut contacts = Contacts::new(store.rows());
        let mut model: Vec<Known> = Vec::new();
        let mut gone: Vec<ContactId> = Vec::new();
        let mut now = 0;
        for (op, later) in ops {
            now += later;
            match op {
                Op::Insert(n, flags) => {
                    let placed = contacts.insert(with_flags(n, now, ContactFlags(flags)));
                    let known = model.iter().find(|row| row.n == n).map(|row| row.id);
                    let mut oldest: Vec<_> = (0..model.len())
                        .filter(|&i| model[i].flags & 0xC1 == 0)
                        .collect();
                    oldest.sort_by_key(|&i| (model[i].heard, model[i].id.index()));
                    match placed {
                        Ok(Placed::Known(id)) => prop_assert_eq!(known, Some(id)),
                        Ok(Placed::New(id)) => {
                            prop_assert!(known.is_none() && model.len() < ROWS);
                            model.push(Known { n, flags, heard: now, id });
                        }
                        Ok(Placed::Replaced { slot, old }) => {
                            prop_assert!(known.is_none() && model.len() == ROWS);
                            let out = model.remove(oldest[0]);
                            prop_assert_eq!(old, key(out.n));
                            prop_assert_eq!(slot.index(), out.id.index());
                            gone.push(out.id);
                            model.push(Known { n, flags, heard: now, id: slot });
                        }
                        Err(Full) => {
                            prop_assert!(known.is_none() && model.len() == ROWS);
                            prop_assert!(oldest.is_empty());
                        }
                    }
                }
                Op::Heard(n) => if let Some(row) = model.iter_mut().find(|row| row.n == n) {
                    contacts.heard(row.id, EpochSecs(now));
                    row.heard = now;
                },
                Op::Flags(n, flags) => if let Some(row) = model.iter_mut().find(|row| row.n == n) {
                    contacts.get_mut(row.id).unwrap().flags = ContactFlags(flags);
                    row.flags = flags;
                },
                Op::Remove(n) => if let Some(i) = model.iter().position(|row| row.n == n) {
                    let out = model.remove(i);
                    prop_assert!(contacts.remove(out.id).is_some());
                    gone.push(out.id);
                },
            }
            prop_assert_eq!(contacts.iter().count(), model.len());
            for row in &model {
                prop_assert_eq!(contacts.find(&key(row.n)), Some(row.id));
                let expected = with_flags(row.n, row.heard, ContactFlags(row.flags));
                prop_assert_eq!(contacts.get(row.id), Some(&expected));
            }
            prop_assert!(gone.iter().all(|&id| contacts.get(id).is_none()));
        }
    }
}
