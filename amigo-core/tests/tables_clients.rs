//! Who has logged in: eviction as in stock MeshCore, signers, rights, restoring.

use amigo_core::tables::{Clients, Full, Lookup, Placed, RestoreError};
use amigo_core::{
    ClientEntry, ClientId, ClientRow, EpochSecs, IdentitySlot, Permissions, RowStore,
};
use amigo_proto::PublicKey;
use amigo_stock::{Functions, Version};
use proptest::prelude::*;

const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
const RELAY: IdentitySlot = IdentitySlot::Relay;
const GUEST: Permissions = Permissions(0);
const READER: Permissions = Permissions(1);
const WRITER: Permissions = Permissions(2);
const ADMIN: Permissions = Permissions(3);

fn key(n: u32) -> PublicKey {
    let mut key = [0x55; 32];
    key[28..].copy_from_slice(&n.to_le_bytes());
    PublicKey(key)
}

fn active(clients: &mut Clients<'_>, id: ClientId, time: u32) {
    clients.get_mut(id).unwrap().last_active = EpochSecs(time);
}

/// Fills an empty table, each client active later than the one before.
fn fill(clients: &mut Clients<'_>, rows: &[(Permissions, bool)]) -> Vec<ClientId> {
    (1..)
        .zip(rows)
        .map(|(n, &(permissions, shared))| {
            let placed = clients.login(RELAY, &key(n), permissions, shared);
            let id = placed.unwrap().slot();
            active(clients, id, n);
            id
        })
        .collect()
}

fn replaced(placed: Result<Placed<ClientEntry>, Full>) -> PublicKey {
    match placed {
        Ok(Placed::Replaced { old, .. }) => old,
        other => panic!("{other:?}"),
    }
}

#[test]
fn slot_stable_after_removals() {
    let mut store = RowStore::<ClientEntry, 4>::new();
    let mut clients = Clients::new(store.rows());
    let ids = fill(&mut clients, &[(ADMIN, false); 4]);
    clients.revoke(ids[0]);
    clients.revoke(ids[2]);
    for (n, id) in [(2, ids[1]), (4, ids[3])] {
        assert_eq!(clients.find(RELAY, &key(n)), Some(id));
        assert_eq!(clients.get(id).unwrap().key, key(n));
    }
    assert_eq!(clients.find(RELAY, &key(1)), None);
    let id = clients.login(RELAY, &key(5), ADMIN, false).unwrap().slot();
    assert_eq!(clients.in_row(ClientRow(0)), Some(id));
    assert_eq!(clients.in_row(ClientRow(2)), None);
}

#[test]
fn gen_catches_reuse() {
    let mut store = RowStore::<ClientEntry, 1>::new();
    let mut clients = Clients::new(store.rows());
    let old = clients.login(RELAY, &key(1), GUEST, true).unwrap().slot();
    let new = clients.login(RELAY, &key(2), ADMIN, false).unwrap().slot();
    assert_eq!(old.index(), new.index());
    assert_eq!(clients.get(old), None);
    clients.revoke(old);
    clients.unpin(old);
    assert_eq!(clients.get(new).unwrap().key, key(2), "still there");
}

#[test]
fn new_client_starts_empty() {
    let mut store = RowStore::<ClientEntry, 1>::new();
    let mut clients = Clients::new(store.rows());
    let id = clients.login(RELAY, &key(1), READER, true).unwrap().slot();
    let old = clients.get_mut(id).unwrap();
    old.last_command = EpochSecs(7);
    old.failures = 3;
    let placed = clients.login(ENDPOINT, &key(2), ADMIN, false).unwrap();
    let expected = ClientEntry {
        permissions: ADMIN,
        ..ClientEntry::new(ENDPOINT, key(2))
    };
    let new = clients.get(placed.slot()).unwrap();
    assert_eq!(new, &expected);
    assert_eq!((&new.path, &new.secret), (&None, &None));
    assert_eq!(new.last_command, EpochSecs(0));
}

#[test]
fn known_client_is_unchanged_by_login() {
    let mut store = RowStore::<ClientEntry, 2>::new();
    let mut clients = Clients::new(store.rows());
    let id = fill(&mut clients, &[(WRITER, false)])[0];
    let before = clients.get(id).unwrap().clone();
    for (permissions, shared) in [(GUEST, true), (READER, true), (ADMIN, false)] {
        let placed = clients.login(RELAY, &key(1), permissions, shared);
        assert_eq!(placed, Ok(Placed::Known(id)));
        assert_eq!(clients.get(id), Some(&before));
    }
}

#[test]
fn rights_belong_to_one_identity() {
    let mut store = RowStore::<ClientEntry, 4>::new();
    let mut clients = Clients::new(store.rows());
    let relay = clients.login(RELAY, &key(1), ADMIN, false).unwrap().slot();
    assert_eq!(clients.find(ENDPOINT, &key(1)), None);
    assert_eq!(clients.by_prefix(ENDPOINT, &key(1).0), Lookup::Unknown);
    assert_eq!(clients.candidates(ENDPOINT, key(1).node_hash()).count(), 0);

    let placed = clients.grant(ENDPOINT, &key(1), READER).unwrap();
    assert!(matches!(placed, Placed::New(_)));
    assert_eq!(clients.get(relay).unwrap().permissions, ADMIN);
    clients.revoke(placed.slot());
    assert_eq!(clients.find(RELAY, &key(1)), Some(relay));
}

/// Guests and shared logins go first, then others by activity. A table that is full of rows with
/// rights of their own refuses a shared login.
#[test]
fn shared_login_never_evicts_saved() {
    let mut store = RowStore::<ClientEntry, 4>::new();
    let mut clients = Clients::new(store.rows());
    fill(
        &mut clients,
        &[
            (WRITER, false),
            (READER, true),
            (ADMIN, false),
            (GUEST, true),
        ],
    );
    for (n, gone) in [(5, 2), (6, 4)] {
        let placed = clients.login(RELAY, &key(n), READER, true);
        active(&mut clients, placed.as_ref().unwrap().slot(), n);
        assert_eq!(replaced(placed), key(gone));
    }
    clients.grant(RELAY, &key(5), READER).unwrap();
    clients.grant(RELAY, &key(6), WRITER).unwrap();

    let before = clients.values().to_vec();
    for permissions in [GUEST, READER] {
        assert_eq!(clients.login(RELAY, &key(7), permissions, true), Err(Full));
    }
    assert_eq!(clients.values(), before);
    assert_eq!(
        replaced(clients.login(RELAY, &key(7), ADMIN, false)),
        key(1),
        "one with a password of its own may"
    );
    assert_eq!(replaced(clients.grant(RELAY, &key(8), READER)), key(5));
}

#[test]
fn only_admins_refuses() {
    let mut store = RowStore::<ClientEntry, 3>::new();
    let mut clients = Clients::new(store.rows());
    // The other bits do not matter.
    let rows = [(ADMIN, false), (Permissions(0x83), false), (ADMIN, false)];
    let ids = fill(&mut clients, &rows);
    assert_eq!(clients.login(RELAY, &key(9), ADMIN, false), Err(Full));
    assert_eq!(clients.login(RELAY, &key(9), GUEST, true), Err(Full));
    assert_eq!(clients.grant(RELAY, &key(9), WRITER), Err(Full));
    assert_eq!(clients.pin(RELAY, &key(9)), Err(Full));
    assert!(ids.iter().all(|&id| clients.get(id).is_some()));
    let known = clients.login(RELAY, &key(2), ADMIN, false);
    assert_eq!(known, Ok(Placed::Known(ids[1])), "a known one still can");
}

/// One row for each identity, without any rights, and nobody can push it out.
#[test]
fn signer_never_evicted() {
    let mut store = RowStore::<ClientEntry, 3>::new();
    let mut clients = Clients::new(store.rows());
    let ids = IdentitySlot::ALL.map(|slot| clients.pin(slot, &key(1)).unwrap().slot());
    for id in ids {
        assert_eq!(clients.get(id).unwrap().permissions, GUEST);
    }
    for n in 2..50 {
        clients.login(RELAY, &key(n), READER, n < 20).unwrap();
    }
    assert_eq!(
        IdentitySlot::ALL.map(|slot| clients.find(slot, &key(1))),
        ids.map(Some)
    );

    // Taking away its rights as a client must not cut it off.
    clients.grant(RELAY, &key(1), WRITER).unwrap();
    clients.revoke(ids[1]);
    let row = clients.get(ids[1]).unwrap();
    assert_eq!((row.permissions, row.pinned), (GUEST, true));

    clients.unpin(ids[1]);
    assert_eq!(clients.get(ids[1]), None, "nothing else kept it");
    clients.grant(ENDPOINT, &key(1), READER).unwrap();
    clients.unpin(ids[0]);
    let row = clients.get(ids[0]).unwrap();
    assert_eq!((row.permissions, row.pinned), (READER, false));
    clients.revoke(ids[0]);
    assert_eq!(clients.get(ids[0]), None);
}

#[test]
fn grant_ends_a_shared_login() {
    let mut store = RowStore::<ClientEntry, 1>::new();
    let mut clients = Clients::new(store.rows());
    let id = clients.login(RELAY, &key(1), READER, true).unwrap().slot();
    assert_eq!(clients.grant(RELAY, &key(1), WRITER), Ok(Placed::Known(id)));
    let row = clients.get(id).unwrap();
    assert_eq!((row.permissions, row.shared_login), (WRITER, false));
}

#[test]
fn prefix_of_two_is_refused() {
    let mut store = RowStore::<ClientEntry, 3>::new();
    let mut clients = Clients::new(store.rows());
    let ids = fill(&mut clients, &[(ADMIN, false); 2]);
    clients.grant(ENDPOINT, &key(3), ADMIN).unwrap();
    assert_eq!(clients.by_prefix(RELAY, &[0x55]), Lookup::Ambiguous);
    assert_eq!(
        clients.by_prefix(RELAY, &key(1).0[..29]),
        Lookup::Unique(ids[0])
    );
    assert!(matches!(
        clients.by_prefix(ENDPOINT, &[0x55]),
        Lookup::Unique(_)
    ));
    assert_eq!(clients.by_prefix(RELAY, &[]), Lookup::Unknown);
}

#[test]
fn restored_in_its_row_with_its_times() {
    let mut store = RowStore::<ClientEntry, 4>::new();
    let mut clients = Clients::new(store.rows());
    let saved = ClientEntry {
        permissions: ADMIN,
        last_request: EpochSecs(50),
        ..ClientEntry::new(RELAY, key(1))
    };
    let replay = |clients: &mut Clients<'_>, row, command, request| {
        clients.restore_replay(ClientRow(row), EpochSecs(command), EpochSecs(request))
    };
    let missing = Err(RestoreError::NoSuchRow);
    assert_eq!(replay(&mut clients, 2, 1, 1), missing, "before its client");
    assert_eq!(clients.restore(ClientRow(2), &saved), Ok(()));
    assert_eq!(clients.values()[2].as_ref(), Some(&saved));
    assert_eq!(clients.restore(ClientRow(4), &saved), missing);

    assert_eq!(replay(&mut clients, 2, 30, 40), Ok(()));
    let row = clients.values()[2].as_ref().unwrap();
    assert_eq!(row.last_command, EpochSecs(30));
    assert_eq!(row.last_request, EpochSecs(50), "never back");
    assert_eq!(replay(&mut clients, 2, 20, 60), Ok(()));
    let row = clients.values()[2].as_ref().unwrap();
    assert_eq!(row.last_command, EpochSecs(30));
    assert_eq!(row.last_request, EpochSecs(60));
    assert_eq!(replay(&mut clients, 3, 1, 1), missing);
    assert_eq!(replay(&mut clients, 4, 1, 1), missing);
}

/// Left behind by a power cut between two saves.
#[test]
fn restored_twice_keeps_one() {
    let client = |permissions, time| ClientEntry {
        permissions,
        last_active: EpochSecs(time),
        ..ClientEntry::new(RELAY, key(1))
    };
    let cases = [
        // The one that stays, and the one that goes.
        (client(READER, 20), client(ADMIN, 10)),
        (client(ADMIN, 20), client(READER, 10)),
        (client(READER, 0), client(ADMIN, 0)),
    ];
    for (stays, goes) in cases {
        for stays_first in [true, false] {
            let mut store = RowStore::<ClientEntry, 4>::new();
            let mut clients = Clients::new(store.rows());
            // The other identity's client has nothing to do with it.
            let other = ClientEntry::new(ENDPOINT, key(1));
            assert_eq!(clients.restore(ClientRow(1), &other), Ok(()));
            let mut rows = [(ClientRow(0), &stays), (ClientRow(3), &goes)];
            if !stays_first {
                rows.reverse();
            }
            let [first, second] = rows.map(|(row, client)| clients.restore(row, client));
            assert_eq!(first, Ok(()));
            assert_eq!(second, Err(RestoreError::Duplicate(3)));
            let left = [Some(stays.clone()), Some(other), None, None];
            assert_eq!(clients.values(), left);
        }
    }
}

/// A small generator, so that a failure names a round that can be run again.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32 % end
    }
}

type Row = (PublicKey, u8, bool, u32);

fn stock_rows(stock: &Functions) -> Vec<Row> {
    let clients = stock.clients();
    clients
        .iter()
        .map(|c| (c.key.into(), c.permissions, c.shared_login, c.last_activity))
        .collect()
}

fn our_rows(clients: &Clients<'_>) -> Vec<Row> {
    clients
        .iter()
        .map(|(_, c)| (c.key, c.permissions.0, c.shared_login, c.last_active.0))
        .collect()
}

/// Random logins, rights and activity, in stock's `ClientACL` and in ours.
///
/// Stock moves rows when it removes one, so afterwards rows with the same time go in another
/// order. Half of the rounds have no removals: there every row is in the same place, also with
/// equal times. The others have a new time for each step, and the same clients.
#[test]
fn client_eviction_matches_stock() {
    let mut stock = Functions::open(Version::Current).unwrap();
    let (mut evicted, mut refused, mut removed) = (0, 0, 0);
    for round in 1..=120 {
        let mut random = Random(0x9E37_79B9_7F4A_7C15 ^ round);
        let removals = round % 2 == 0;
        // Few admins in some rounds, or the table is soon full of them.
        let admins = [1, 5, 30][round as usize % 3];
        let keys: [PublicKey; 70] =
            core::array::from_fn(|_| PublicKey(core::array::from_fn(|_| random.below(256) as u8)));
        stock.clients_reset();
        let mut store = RowStore::<ClientEntry, 32>::new();
        let mut clients = Clients::new(store.rows());
        let mut now = 1;
        for step in 0..400 {
            let at = format!("round {round}, step {step}");
            now += if removals { 1 } else { random.below(2) };
            let key = keys[random.below(70) as usize];
            let admin = random.below(100) < admins;
            let placed = match random.below(10) {
                0..5 => {
                    let permissions = if admin {
                        ADMIN
                    } else {
                        Permissions(random.below(2) as u8)
                    };
                    // Also without a shared password, which leaves a row without rights.
                    let shared = !admin && random.below(4) > 0;
                    let accepted = stock.client_put(&key.0, permissions.0, shared);
                    let placed = clients.login(RELAY, &key, permissions, shared);
                    assert_eq!(placed.is_ok(), accepted, "{at}");
                    if let Ok(placed) = &placed {
                        active(&mut clients, placed.slot(), now);
                        assert!(stock.client_set_activity(&key.0, now), "{at}");
                    }
                    Some(placed)
                }
                5..7 => {
                    let role = if admin { 3 } else { 1 + random.below(2) as u8 };
                    let permissions = Permissions(role | (random.below(64) as u8) << 2);
                    let accepted = stock.client_set_permissions(&key.0, permissions.0);
                    let placed = clients.grant(RELAY, &key, permissions);
                    assert_eq!(placed.is_ok(), accepted, "{at}");
                    if let (Ok(placed), true) = (&placed, removals) {
                        active(&mut clients, placed.slot(), now);
                        assert!(stock.client_set_activity(&key.0, now), "{at}");
                    }
                    Some(placed)
                }
                7 if removals => {
                    let prefix = &key.0[..1 + random.below(32) as usize];
                    match clients.by_prefix(RELAY, prefix) {
                        Lookup::Unknown => {
                            assert!(!stock.client_set_permissions(prefix, 0xF0), "{at}");
                        }
                        Lookup::Unique(id) => {
                            assert!(stock.client_set_permissions(prefix, 0xF0), "{at}");
                            clients.revoke(id);
                            removed += 1;
                        }
                        // Stock takes the first, and we refuse.
                        Lookup::Ambiguous => {}
                    }
                    None
                }
                _ => {
                    let known = clients.find(RELAY, &key);
                    assert_eq!(
                        stock.client_set_activity(&key.0, now),
                        known.is_some(),
                        "{at}"
                    );
                    if let Some(id) = known {
                        active(&mut clients, id, now);
                    }
                    None
                }
            };
            match placed {
                Some(Ok(Placed::Replaced { .. })) => evicted += 1,
                Some(Err(Full)) => refused += 1,
                _ => {}
            }
            let (mut theirs, mut ours) = (stock_rows(&stock), our_rows(&clients));
            if removals {
                theirs.sort();
                ours.sort();
            }
            assert_eq!(ours, theirs, "{at}");
        }
    }
    assert!(
        evicted > 1000 && refused > 1000 && removed > 500,
        "{evicted} {refused} {removed}"
    );
}

#[derive(Clone, Debug)]
enum Op {
    Login(u8, bool),
    Grant(u8),
    Pin,
    Unpin,
    Revoke,
    Active,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..2u8).prop_map(|role| Op::Login(role, true)),
        2 => Just(Op::Login(3, false)),
        3 => (1..4u8).prop_map(Op::Grant),
        1 => Just(Op::Pin),
        1 => Just(Op::Unpin),
        1 => Just(Op::Revoke),
        2 => Just(Op::Active),
    ]
}

proptest! {
    /// Against a plain list of the clients that should be there, with the slot that each got.
    #[test]
    fn table_never_exceeds_bound(
        ops in prop::collection::vec((op(), 0..6u32, 0..2usize, 0..3u32), 1..120)
    ) {
        const ROWS: usize = 4;
        let mut store = RowStore::<ClientEntry, ROWS>::new();
        let mut clients = Clients::new(store.rows());
        let mut model: Vec<(ClientEntry, ClientId)> = Vec::new();
        let mut now = 0;
        for (op, n, identity, later) in ops {
            now += later;
            let identity = IdentitySlot::ALL[identity];
            let known = model.iter().position(|(c, _)| (c.key, c.identity) == (key(n), identity));
            let fresh = ClientEntry::new(identity, key(n));
            let (new, placed) = match op {
                Op::Login(role, shared) => {
                    let permissions = Permissions(role);
                    let placed = clients.login(identity, &key(n), permissions, shared);
                    (ClientEntry { permissions, shared_login: shared, ..fresh }, placed)
                }
                Op::Grant(role) => {
                    let permissions = Permissions(role);
                    let placed = clients.grant(identity, &key(n), permissions);
                    if let Some(i) = known {
                        model[i].0.permissions = permissions;
                        model[i].0.shared_login = false;
                    }
                    (ClientEntry { permissions, ..fresh }, placed)
                }
                Op::Pin => {
                    let placed = clients.pin(identity, &key(n));
                    if let Some(i) = known {
                        model[i].0.pinned = true;
                    }
                    (ClientEntry { pinned: true, ..fresh }, placed)
                }
                Op::Unpin | Op::Revoke | Op::Active => {
                    let Some(i) = known else { continue };
                    let (client, id) = &mut model[i];
                    let stays = match op {
                        Op::Unpin => {
                            clients.unpin(*id);
                            client.pinned = false;
                            client.permissions != GUEST || client.shared_login
                        }
                        Op::Revoke => {
                            clients.revoke(*id);
                            client.permissions = GUEST;
                            client.shared_login = false;
                            client.pinned
                        }
                        _ => {
                            active(&mut clients, *id, now);
                            client.last_active = EpochSecs(now);
                            true
                        }
                    };
                    if !stays {
                        let (_, id) = model.remove(i);
                        prop_assert!(clients.get(id).is_none());
                    }
                    continue;
                }
            };
            let mut may_go: Vec<_> = (0..model.len())
                .filter(|&i| !model[i].0.pinned && model[i].0.permissions != ADMIN)
                .map(|i| {
                    let (client, id) = &model[i];
                    let own_rights = client.permissions != GUEST && !client.shared_login;
                    (own_rights, client.last_active, id.index(), i)
                })
                .filter(|(own_rights, ..)| !(new.shared_login && *own_rights))
                .collect();
            may_go.sort();
            match placed {
                Ok(Placed::Known(id)) => prop_assert_eq!(Some(id), known.map(|i| model[i].1)),
                Ok(Placed::New(id)) => {
                    prop_assert!(known.is_none() && model.len() < ROWS);
                    model.push((new, id));
                }
                Ok(Placed::Replaced { slot, old }) => {
                    prop_assert!(known.is_none() && model.len() == ROWS);
                    let (client, id) = model.remove(may_go[0].3);
                    prop_assert_eq!((old, slot.index()), (client.key, id.index()));
                    prop_assert!(clients.get(id).is_none());
                    model.push((new, slot));
                }
                Err(Full) => {
                    prop_assert!(known.is_none() && model.len() == ROWS && may_go.is_empty());
                }
            }
            prop_assert_eq!(clients.iter().count(), model.len());
            for (client, id) in &model {
                prop_assert_eq!(clients.find(client.identity, &client.key), Some(*id));
                prop_assert_eq!(clients.get(*id), Some(client));
            }
        }
    }
}
