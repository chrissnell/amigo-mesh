use amigo_proto::{NodeHash, PublicKey};

use super::{Full, Lookup, Placed, RestoreError, free_row, matches};
use crate::types::{
    ClientEntry, ClientId, ClientRole, ClientRow, EpochSecs, IdentitySlot, Permissions, Rows,
};

impl ClientEntry {
    /// Without path, secret or rights, and with all times 0 (`ClientACL.cpp:121-126`).
    pub const fn new(identity: IdentitySlot, key: PublicKey) -> Self {
        Self {
            key,
            secret: None,
            path: None,
            identity,
            permissions: Permissions(0),
            shared_login: false,
            pinned: false,
            failures: 0,
            failures_since: 0,
            last_command: EpochSecs(0),
            last_request: EpochSecs(0),
            last_active: EpochSecs(0),
        }
    }

    fn is_evictable(&self) -> bool {
        !self.pinned && self.permissions.role() != ClientRole::Admin
    }

    /// Somebody gave it rights of its own, so others with a shared password cannot push it out
    /// (`ClientACL.cpp:104`).
    fn has_own_rights(&self) -> bool {
        self.permissions != Permissions(0) && !self.shared_login
    }
}

/// The nodes that have logged in to one of our identities, or were given rights.
///
/// Both identities share the rows, but each has clients of its own: rights over one give none
/// over the other.
#[derive(Debug)]
pub struct Clients<'r> {
    rows: Rows<'r, ClientEntry>,
}

impl<'r> Clients<'r> {
    pub const fn new(rows: Rows<'r, ClientEntry>) -> Self {
        Self { rows }
    }

    /// All rows, by number.
    pub const fn values(&self) -> &[Option<ClientEntry>] {
        self.rows.values()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ClientId, &ClientEntry)> {
        self.rows.iter()
    }

    pub fn get(&self, id: ClientId) -> Option<&ClientEntry> {
        self.rows.get(id)
    }

    /// Do not change the key or the identity. Another node is another client.
    pub fn get_mut(&mut self, id: ClientId) -> Option<&mut ClientEntry> {
        self.rows.get_mut(id)
    }

    /// Who is in a row now.
    pub fn in_row(&self, row: ClientRow) -> Option<ClientId> {
        self.rows.slot(row.0)
    }

    fn of(&self, identity: IdentitySlot) -> impl Iterator<Item = (ClientId, &ClientEntry)> {
        self.iter()
            .filter(move |(_, client)| client.identity == identity)
    }

    pub fn find(&self, identity: IdentitySlot, key: &PublicKey) -> Option<ClientId> {
        self.of(identity)
            .find_map(|(id, client)| (client.key == *key).then_some(id))
    }

    /// Every client of this identity whose key starts with this byte. See
    /// [`peers`](super::peers).
    pub fn candidates(
        &self,
        identity: IdentitySlot,
        hash: NodeHash,
    ) -> impl Iterator<Item = (ClientId, &ClientEntry)> {
        self.of(identity)
            .filter(move |(_, client)| matches(&client.key, hash))
    }

    /// For taking rights away, where the start of the key is enough. An empty prefix stands for
    /// nobody. MeshCore takes the first match (`ClientACL.cpp:132`).
    pub fn by_prefix(&self, identity: IdentitySlot, prefix: &[u8]) -> Lookup<ClientId> {
        Lookup::of(
            self.of(identity)
                .filter_map(|(id, client)| client.key.starts_with(prefix).then_some(id)),
        )
    }

    /// The row for a login with a valid password. `shared` means that of guests or readers.
    ///
    /// A new row has `permissions` at once, and all its times are 0. So do not ask for an unknown
    /// sender if the time of its login is 0, which is refused as old. A known client stays as it
    /// is: the caller first checks the time of the login, and a shared password must not change a
    /// row with rights of its own (`simple_repeater/MyMesh.cpp:128-140`).
    ///
    /// If the table is full, guests and shared logins go first, then others without admin rights,
    /// each time the one that was active longest ago. A shared login never removes one with rights
    /// of its own. Admins and signers always stay (`ClientACL.cpp:97-127`).
    pub fn login(
        &mut self,
        identity: IdentitySlot,
        key: &PublicKey,
        permissions: Permissions,
        shared: bool,
    ) -> Result<Placed<ClientEntry>, Full> {
        self.insert(ClientEntry {
            permissions,
            shared_login: shared,
            ..ClientEntry::new(identity, *key)
        })
    }

    /// Gives a client these rights, also if it never logged in. Not for the role of a guest: that
    /// means no rights, which is [`revoke`](Self::revoke) (`ClientACL.cpp:131`).
    pub fn grant(
        &mut self,
        identity: IdentitySlot,
        key: &PublicKey,
        permissions: Permissions,
    ) -> Result<Placed<ClientEntry>, Full> {
        let placed = self.insert(ClientEntry {
            permissions,
            ..ClientEntry::new(identity, *key)
        })?;
        if let Some(client) = self.get_mut(placed.slot()) {
            client.permissions = permissions;
            client.shared_login = false;
        }
        Ok(placed)
    }

    /// Takes all rights away. The row is empty afterwards, except that of a signer, which still
    /// needs its secret. Save the row in both cases.
    pub fn revoke(&mut self, id: ClientId) {
        match self.get_mut(id) {
            Some(client) if client.pinned => {
                client.permissions = Permissions(0);
                client.shared_login = false;
            }
            _ => {
                self.rows.take(id);
            }
        }
    }

    /// The row for a signer, which stays until [`unpin`](Self::unpin). A signer needs one for
    /// each identity of the node. It gives no rights that a password would give.
    pub fn pin(
        &mut self,
        identity: IdentitySlot,
        key: &PublicKey,
    ) -> Result<Placed<ClientEntry>, Full> {
        let placed = self.insert(ClientEntry::new(identity, *key))?;
        if let Some(client) = self.get_mut(placed.slot()) {
            client.pinned = true;
        }
        Ok(placed)
    }

    /// For a signer that was removed. It keeps the row only if it also has logged in or was given
    /// rights.
    pub fn unpin(&mut self, id: ClientId) {
        let Some(client) = self.get_mut(id) else {
            return;
        };
        client.pinned = false;
        if client.permissions == Permissions(0) && !client.shared_login {
            self.rows.take(id);
        }
    }

    fn insert(&mut self, client: ClientEntry) -> Result<Placed<ClientEntry>, Full> {
        if let Some(id) = self.find(client.identity, &client.key) {
            return Ok(Placed::Known(id));
        }
        if let Some(row) = free_row(self.values()) {
            return self.rows.put(row, client).map(Placed::New).ok_or(Full);
        }
        let (row, old) = self
            .least_active(|old| !old.has_own_rights())
            .or_else(|| {
                let any = !client.shared_login;
                any.then(|| self.least_active(|_| true)).flatten()
            })
            .ok_or(Full)?;
        let slot = self.rows.put(row, client).ok_or(Full)?;
        Ok(Placed::Replaced { slot, old })
    }

    fn least_active(&self, may_go: impl Fn(&ClientEntry) -> bool) -> Option<(u8, PublicKey)> {
        self.iter()
            .filter(|(_, client)| client.is_evictable() && may_go(client))
            .min_by_key(|(_, client)| client.last_active)
            .map(|(id, client)| (id.index(), client.key))
    }

    /// Puts a saved client back in its row. If two rows have the same one, that active last
    /// stays, or if that is not known, the one with fewer rights.
    pub fn restore(&mut self, row: ClientRow, client: &ClientEntry) -> Result<(), RestoreError> {
        fn order(client: &ClientEntry) -> (EpochSecs, core::cmp::Reverse<ClientRole>) {
            let role = client.permissions.role();
            (client.last_active, core::cmp::Reverse(role))
        }
        if usize::from(row.0) >= self.values().len() {
            return Err(RestoreError::NoSuchRow);
        }
        let other = self
            .find(client.identity, &client.key)
            .filter(|id| id.index() != row.0);
        let duplicate = match other.and_then(|id| Some((id, order(self.get(id)?)))) {
            Some((_, kept)) if kept >= order(client) => {
                self.in_row(row).and_then(|id| self.rows.take(id));
                return Err(RestoreError::Duplicate(row.0));
            }
            Some((id, _)) => self.rows.take(id).map(|_| id.index()),
            None => None,
        };
        self.rows
            .put(row.0, client.clone())
            .ok_or(RestoreError::NoSuchRow)?;
        duplicate.map_or(Ok(()), |old| Err(RestoreError::Duplicate(old)))
    }

    /// Puts the saved times of a client back, so that its old packets stay refused. The client
    /// itself has to be there. A time never goes back.
    pub fn restore_replay(
        &mut self,
        row: ClientRow,
        last_command: EpochSecs,
        last_request: EpochSecs,
    ) -> Result<(), RestoreError> {
        let client = self.in_row(row).and_then(|id| self.get_mut(id));
        let client = client.ok_or(RestoreError::NoSuchRow)?;
        client.last_command = client.last_command.max(last_command);
        client.last_request = client.last_request.max(last_request);
        Ok(())
    }
}
