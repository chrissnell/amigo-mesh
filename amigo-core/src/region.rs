//! Regions: how far a flood travels.
//!
//! A flood sent in a region carries a code, and only relays that allow the region pass it on.
//! A mistake here is silent, because others just drop our packets. So all of this follows
//! MeshCore exactly, except where a comment says otherwise.
//!
//! The rows are in the order in which the regions were added, without gaps. The order decides
//! which region wins if two of them have the same code for a packet.

use amigo_proto::hash_input::transport_code;
use amigo_proto::{PayloadType, RegionKey, Route, TransportCode};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::event::{RegionEdit, RegionError, StoredRegion};
use crate::types::{RegionChoice, RegionId, RegionMeta, RegionRow, ShortStr};

/// Name of [`RegionId::WILDCARD`].
pub const WILDCARD_NAME: &str = "*";

/// The key of a region: the first 16 bytes of SHA-256 over its name, with a `#` in front if it
/// has none (`RegionMap.cpp:173-188`, `TransportKeyStore.cpp:44-47`).
pub fn key(name: &str) -> RegionKey {
    let mut hash = Sha256::new();
    if !name.starts_with('#') {
        hash.update(b"#");
    }
    hash.update(name.as_bytes());
    RegionKey(first(&hash.finalize()))
}

/// The code of a packet in a region (`TransportKeyStore.cpp:4-18`).
pub fn code(key: &RegionKey, payload_type: PayloadType, payload: &[u8]) -> TransportCode {
    // HMAC fills up a short key with zeros itself. A key as long as a block cannot be refused.
    let mut block = [0; 64];
    for (to, from) in block.iter_mut().zip(key.as_bytes()) {
        *to = *from;
    }
    let mut mac = Hmac::<Sha256>::new(&block.into());
    for part in transport_code(payload_type, payload).parts() {
        mac.update(part);
    }
    reserve(first(&mac.finalize().into_bytes()))
}

/// The lowest and the highest code have a meaning of their own, so no packet gets them. The low
/// byte goes first on air.
const fn reserve(code: [u8; 2]) -> TransportCode {
    TransportCode(match code {
        [0, 0] => [1, 0],
        [0xFF, 0xFF] => [0xFE, 0xFF],
        other => other,
    })
}

fn first<const N: usize>(hash: &[u8]) -> [u8; N] {
    let mut start = [0; N];
    for (to, from) in start.iter_mut().zip(hash) {
        *to = *from;
    }
    start
}

/// Whether a region can have this name.
///
/// MeshCore also takes an empty name, and cuts a long one. A cut name gives a key that no other
/// node has. It takes names with `$` too, but has no keys for them.
pub fn check_name(name: &str) -> Result<(), RegionError> {
    if name.starts_with('$') {
        return Err(RegionError::Private);
    }
    // `RegionMap.cpp:52-55`. This includes brackets, `_` and all bytes outside ASCII.
    let allowed = |c: u8| matches!(c, b'-' | b'$' | b'#' | b'0'..=b'9' | b'A'..);
    if bare(name).is_empty() || name.len() > RegionRow::NAME || !name.bytes().all(allowed) {
        return Err(RegionError::BadName);
    }
    Ok(())
}

/// A name without the `#` in front, which does not count when names are compared.
fn bare(name: &str) -> &str {
    name.strip_prefix('#').unwrap_or(name)
}

/// The region for a reply by a repeater or sensor, if the reply is flooded
/// (`RoutingPolicy.h:61-67`). `arrived_in` comes from [`Regions::of_packet`].
pub const fn reply_region(arrived_in: Option<RegionId>) -> RegionChoice {
    match arrived_in {
        Some(RegionId::WILDCARD) => RegionChoice::None,
        Some(region) => RegionChoice::Named(region),
        None => RegionChoice::Default,
    }
}

/// The region table, to read.
#[derive(Clone, Copy, Debug)]
pub struct Regions<'t> {
    rows: &'t [Option<RegionRow>],
    meta: &'t RegionMeta,
}

impl<'t> Regions<'t> {
    pub const fn new(rows: &'t [Option<RegionRow>], meta: &'t RegionMeta) -> Self {
        Self { rows, meta }
    }

    pub const fn meta(&self) -> &'t RegionMeta {
        self.meta
    }

    /// All regions in order, without the wildcard.
    pub fn iter(&self) -> impl Iterator<Item = &'t RegionRow> + use<'t> {
        self.rows.iter().flatten()
    }

    /// `None` also for the wildcard, which has no row.
    pub fn get(&self, id: RegionId) -> Option<&'t RegionRow> {
        self.iter().find(|row| row.id == id)
    }

    /// As it was given, so with or without `#`.
    pub fn name(&self, id: RegionId) -> Option<&'t str> {
        if id == RegionId::WILDCARD {
            return Some(WILDCARD_NAME);
        }
        self.get(id).map(|row| row.name.as_str())
    }

    /// Whether floods in this region are relayed. `None` if there is no such region.
    pub fn allows_floods(&self, id: RegionId) -> Option<bool> {
        if id == RegionId::WILDCARD {
            return Some(self.meta.wildcard_floods);
        }
        self.get(id).map(|row| row.allow_floods)
    }

    /// By its whole name, with or without `#` (`RegionMap.cpp:208-217`).
    pub fn find(&self, name: &str) -> Option<RegionId> {
        if name == WILDCARD_NAME {
            return Some(RegionId::WILDCARD);
        }
        find_row(self.rows, name).map(|row| row.id)
    }

    /// By the start of its name. A whole name wins, and then the **last** that starts like this
    /// (`RegionMap.cpp:219-232`).
    pub fn find_prefix(&self, prefix: &str) -> Option<RegionId> {
        self.find(prefix).or_else(|| {
            self.iter()
                .filter(|row| bare(row.name.as_str()).starts_with(bare(prefix)))
                .last()
                .map(|row| row.id)
        })
    }

    /// The number that a region has in another table, such as one that is to replace this one.
    /// It is found by its name. `None` if it is missing there, or here.
    pub fn find_in(&self, id: RegionId, other: &[Option<RegionRow>]) -> Option<RegionId> {
        if id == RegionId::WILDCARD {
            return Some(id);
        }
        find_row(other, self.get(id)?.name.as_str()).map(|row| row.id)
    }

    /// The region that lets a received packet pass, and by which a reply is sent
    /// (`simple_repeater/MyMesh.cpp:684-697`, `RegionMap.cpp:190-206`).
    ///
    /// `None` for a flood that must not be relayed, because its region is unknown or denied. Also
    /// for every direct packet: regions do not limit those.
    pub fn of_packet(
        &self,
        route: Route,
        payload_type: PayloadType,
        payload: &[u8],
    ) -> Option<RegionId> {
        let received = match route {
            Route::Flood | Route::TransportFlood([TransportCode([0, 0]), _]) => {
                return self.meta.wildcard_floods.then_some(RegionId::WILDCARD);
            }
            Route::TransportFlood([received, _]) => received,
            Route::Direct | Route::TransportDirect(_) => return None,
        };
        self.iter()
            .filter(|row| row.allow_floods)
            .find(|row| code(&row.key, payload_type, payload) == received)
            .map(|row| row.id)
    }

    /// The route of a flood that we send. `None` if there is no such region.
    pub fn flood_route(
        &self,
        region: RegionChoice,
        payload_type: PayloadType,
        payload: &[u8],
    ) -> Option<Route> {
        let id = match region {
            RegionChoice::None => None,
            RegionChoice::Default => self.meta.default,
            RegionChoice::Named(id) => Some(id),
        };
        let Some(id) = id.filter(|id| *id != RegionId::WILDCARD) else {
            return Some(Route::Flood);
        };
        let code = code(&self.get(id)?.key, payload_type, payload);
        // The second code is always 0 (`simple_repeater/MyMesh.cpp:1141`).
        Some(Route::TransportFlood([code, TransportCode([0, 0])]))
    }
}

/// What [`RegionsMut::replace`] does with the default region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OldDefault {
    /// There is none afterwards, as in MeshCore. A trial of it ends.
    Reset,
    /// The region with the same name is the default again. So are the two of a trial.
    Keep,
}

/// The region table, to change. An edit that fails changes nothing.
#[derive(Debug)]
pub struct RegionsMut<'t> {
    rows: &'t mut [Option<RegionRow>],
    meta: &'t mut RegionMeta,
}

impl<'t> RegionsMut<'t> {
    pub const fn new(rows: &'t mut [Option<RegionRow>], meta: &'t mut RegionMeta) -> Self {
        Self { rows, meta }
    }

    pub const fn as_ref(&self) -> Regions<'_> {
        Regions::new(self.rows, self.meta)
    }

    /// Makes one change, as MeshCore's commands do. [`RegionEdit::Replace`] resets the default.
    pub fn apply(&mut self, edit: RegionEdit<'_>) -> Result<(), RegionError> {
        match edit {
            RegionEdit::Put { name, parent } => {
                let id = self.put(name, parent)?;
                // `CommonCLI.cpp:890,1003`: for a region that is moved, too.
                self.allow_floods(id, true)
            }
            RegionEdit::Remove(id) => self.remove(id),
            RegionEdit::AllowFloods(id, allow) => self.allow_floods(id, allow),
            RegionEdit::Home(id) => self.set_home(id),
            RegionEdit::Replace(rows) => self.replace(rows, OldDefault::Reset),
        }
    }

    /// Adds a region that denies floods, or moves a known one and changes nothing else about it
    /// (`RegionMap.cpp:147-171`). MeshCore's commands allow floods afterwards.
    pub fn put(&mut self, name: &str, parent: RegionId) -> Result<RegionId, RegionError> {
        self.put_row(name, parent, None)
    }

    /// The same with a number for a new region, as when a table is built that is to replace
    /// another. A known region keeps its own. A number that another region has is
    /// [`RegionError::BadName`].
    pub fn put_with_id(
        &mut self,
        name: &str,
        parent: RegionId,
        id: RegionId,
    ) -> Result<RegionId, RegionError> {
        self.put_row(name, parent, Some(id))
    }

    fn put_row(
        &mut self,
        name: &str,
        parent: RegionId,
        id: Option<RegionId>,
    ) -> Result<RegionId, RegionError> {
        check_name(name)?;
        if parent != RegionId::WILDCARD && self.as_ref().get(parent).is_none() {
            return Err(RegionError::UnknownParent);
        }
        if let Some(known) = self.as_ref().find(name) {
            // MeshCore only sees that a region is its own parent, not a longer loop.
            if is_within(self.rows, parent, known) {
                return Err(RegionError::Loop);
            }
            self.row_mut(known)?.parent = parent;
            return Ok(known);
        }

        let id = id.unwrap_or(RegionId(self.meta.next_id));
        if id == RegionId::WILDCARD {
            return Err(RegionError::Wildcard);
        }
        if self.as_ref().get(id).is_some() {
            return Err(RegionError::BadName);
        }
        let next_id = self.meta.next_id.max(after(id)?);
        let free = self.rows.iter_mut().find(|row| row.is_none());
        *free.ok_or(RegionError::Full)? = Some(new_row(id, parent, name, false)?);
        self.meta.next_id = next_id;
        Ok(id)
    }

    /// Removes a region without regions below it (`RegionMap.cpp:260-281`).
    ///
    /// If it was the home or the default, there is none afterwards. If a trial named it, the
    /// trial ends. In MeshCore, a removed default stays in use until the next start.
    pub fn remove(&mut self, id: RegionId) -> Result<(), RegionError> {
        if id == RegionId::WILDCARD {
            return Err(RegionError::Wildcard);
        }
        if self.as_ref().iter().any(|row| row.parent == id) {
            return Err(RegionError::NotEmpty);
        }
        let is_it = |row: &Option<RegionRow>| row.as_ref().is_some_and(|row| row.id == id);
        let at = self.rows.iter().position(is_it);
        let from = at.and_then(|at| self.rows.get_mut(at..));
        let from = from.ok_or(RegionError::NotFound)?;
        if let Some(row) = from.first_mut() {
            *row = None;
        }
        from.rotate_left(1);

        if self.meta.home == id {
            self.meta.home = RegionId::WILDCARD;
        }
        if self.meta.default == Some(id) {
            self.meta.default = None;
        }
        self.meta.trial = self
            .meta
            .trial
            .filter(|trial| trial.old != Some(id) && trial.new != Some(id));
        Ok(())
    }

    /// Whether to relay floods in a region, or floods without one for the wildcard.
    pub fn allow_floods(&mut self, id: RegionId, allow: bool) -> Result<(), RegionError> {
        if id == RegionId::WILDCARD {
            self.meta.wildcard_floods = allow;
        } else {
            self.row_mut(id)?.allow_floods = allow;
        }
        Ok(())
    }

    /// The home region has no effect on packets. It can be the wildcard.
    pub fn set_home(&mut self, id: RegionId) -> Result<(), RegionError> {
        self.known(id)?;
        self.meta.home = id;
        Ok(())
    }

    /// The region of our own floods. For the wildcard there is none, as in MeshCore. It does not
    /// touch the trial, and does not allow floods in the region.
    pub fn set_default(&mut self, id: Option<RegionId>) -> Result<(), RegionError> {
        if let Some(id) = id {
            self.known(id)?;
        }
        self.meta.default = id.filter(|id| *id != RegionId::WILDCARD);
        Ok(())
    }

    /// Replaces the whole table. There is no home afterwards, and floods without a region are
    /// allowed (`simple_repeater/MyMesh.cpp:1283-1287,1337`).
    ///
    /// With [`OldDefault::Keep`], it is [`RegionError::NotFound`] if the default or a region of
    /// its trial is missing in the new table. To ask before, use [`Regions::find_in`].
    pub fn replace(
        &mut self,
        new: &[Option<RegionRow>],
        old_default: OldDefault,
    ) -> Result<(), RegionError> {
        let mut meta = RegionMeta {
            next_id: self.meta.next_id,
            ..RegionMeta::EMPTY
        };
        if old_default == OldDefault::Keep {
            let old = self.as_ref();
            let keep = |id: Option<RegionId>| match id {
                Some(id) => old.find_in(id, new).map(Some).ok_or(RegionError::NotFound),
                None => Ok(None),
            };
            meta.default = keep(self.meta.default)?;
            if let Some(mut trial) = self.meta.trial {
                trial.old = keep(trial.old)?;
                trial.new = keep(trial.new)?;
                meta.trial = Some(trial);
            }
        }
        let new = new.iter().flatten().map(|row| StoredRegion {
            id: row.id,
            parent: row.parent,
            name: row.name.as_str(),
            allow_floods: row.allow_floods,
        });
        self.fill(new, meta)
    }

    /// Loads a saved table and calculates the keys.
    ///
    /// Besides the rules for names and parents, two rows with the same name or number are
    /// [`RegionError::BadName`], and a home, default or trial that names no region is
    /// [`RegionError::NotFound`]. None of these can come from a table that was changed here.
    pub fn restore(
        &mut self,
        meta: &RegionMeta,
        rows: &[StoredRegion<'_>],
    ) -> Result<(), RegionError> {
        self.fill(rows.iter().copied(), *meta)
    }

    fn fill<'a>(
        &mut self,
        new: impl Iterator<Item = StoredRegion<'a>> + Clone,
        mut meta: RegionMeta,
    ) -> Result<(), RegionError> {
        // All checks come first, because there is no room for a second table.
        if new.clone().count() > self.rows.len() {
            return Err(RegionError::Full);
        }
        let parent_of = |id: RegionId| new.clone().find(|row| row.id == id).map(|row| row.parent);
        for (at, row) in new.clone().enumerate() {
            check_name(row.name)?;
            if row.id == RegionId::WILDCARD {
                return Err(RegionError::Wildcard);
            }
            let same =
                |other: StoredRegion<'_>| other.id == row.id || bare(other.name) == bare(row.name);
            if new.clone().take(at).any(same) {
                return Err(RegionError::BadName);
            }
            let mut above = row.parent;
            // A way up that is longer than the table goes round in a loop.
            for _ in new.clone() {
                if above == RegionId::WILDCARD {
                    break;
                }
                above = parent_of(above).ok_or(RegionError::UnknownParent)?;
            }
            if above != RegionId::WILDCARD {
                return Err(RegionError::Loop);
            }
            meta.next_id = meta.next_id.max(after(row.id)?);
        }
        let trial = meta.trial.map(|trial| [trial.old, trial.new]);
        let named = [Some(meta.home), meta.default].into_iter();
        for id in named.chain(trial.into_iter().flatten()).flatten() {
            if id != RegionId::WILDCARD && parent_of(id).is_none() {
                return Err(RegionError::NotFound);
            }
        }
        meta.default = meta.default.filter(|id| *id != RegionId::WILDCARD);
        meta.next_id = meta.next_id.max(1);

        let mut new = new;
        for to in self.rows.iter_mut() {
            *to = match new.next() {
                Some(row) => Some(new_row(row.id, row.parent, row.name, row.allow_floods)?),
                None => None,
            };
        }
        *self.meta = meta;
        Ok(())
    }

    fn known(&self, id: RegionId) -> Result<(), RegionError> {
        let found = self.as_ref().allows_floods(id);
        found.map(|_| ()).ok_or(RegionError::NotFound)
    }

    fn row_mut(&mut self, id: RegionId) -> Result<&mut RegionRow, RegionError> {
        let mut rows = self.rows.iter_mut().flatten();
        rows.find(|row| row.id == id).ok_or(RegionError::NotFound)
    }
}

fn find_row<'t>(rows: &'t [Option<RegionRow>], name: &str) -> Option<&'t RegionRow> {
    let mut rows = rows.iter().flatten();
    rows.find(|row| bare(row.name.as_str()) == bare(name))
}

/// Whether `id` is `top` or somewhere below it.
fn is_within(rows: &[Option<RegionRow>], mut id: RegionId, top: RegionId) -> bool {
    for _ in rows {
        if id == top {
            return true;
        }
        match rows.iter().flatten().find(|row| row.id == id) {
            Some(row) => id = row.parent,
            None => return false,
        }
    }
    false
}

/// The number after this one. The very last number is never given to a region.
fn after(id: RegionId) -> Result<u16, RegionError> {
    id.0.checked_add(1).ok_or(RegionError::Full)
}

fn new_row(
    id: RegionId,
    parent: RegionId,
    name: &str,
    allow_floods: bool,
) -> Result<RegionRow, RegionError> {
    Ok(RegionRow {
        id,
        parent,
        key: key(name),
        name: ShortStr::new(name).ok_or(RegionError::BadName)?,
        allow_floods,
    })
}
