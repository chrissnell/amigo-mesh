//! Regions and channels.

use amigo_core::event::StoredRegion;
use amigo_core::settings::Trial;
use amigo_core::{ChannelId, ChannelKeyLen, ChannelRow, RegionId, RegionMeta, RegionRow, ShortStr};
use amigo_proto::{ChannelHash, SharedSecret};

use super::super::decide::Read;
use super::config::{trial_phase, trial_tag};
use super::{
    Coded, DecodeError, EncodeError, Fields, Form, HEADER_SIZE, MAX_RECORD_SIZE, field_size as size,
};

// ---- Regions ----

/// As many as MeshCore has.
pub const MAX_REGIONS: usize = 32;

mod region_tag {
    pub const WILDCARD_FLOODS: u8 = 1;
    pub const HOME: u8 = 2;
    pub const DEFAULT: u8 = 3;
    pub const NEXT_ID: u8 = 4;
    pub const TRIAL: u8 = 5;
    pub const ROW: u8 = 6;

    pub const ID: u8 = 1;
    pub const PARENT: u8 = 2;
    pub const ALLOW_FLOODS: u8 = 3;
    pub const NAME: u8 = 4;
}

const REGION_ROW_SIZE: usize = size(size(2) + size(2) + size(1) + size(RegionRow::NAME));
pub(super) const REGIONS_SIZE: usize = HEADER_SIZE
    + size(1)
    + 3 * size(2)
    + size(2 * size(2) + size(1))
    + MAX_REGIONS * REGION_ROW_SIZE;
pub(super) const REGIONS: Form = Form::new(1, 2048, REGIONS_SIZE);

pub fn encode_regions<'b>(
    meta: &RegionMeta,
    rows: &[Option<RegionRow>],
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let RegionMeta {
        wildcard_floods,
        home,
        default,
        next_id,
        trial,
    } = meta;
    if rows.iter().flatten().count() > MAX_REGIONS {
        return Err(EncodeError::TooLong);
    }
    REGIONS.encode(buffer, rev, |e| {
        e.put(region_tag::WILDCARD_FLOODS, *wildcard_floods)?;
        e.put(region_tag::HOME, home.0)?;
        if let Some(default) = default {
            e.put(region_tag::DEFAULT, default.0)?;
        }
        e.put(region_tag::NEXT_ID, *next_id)?;
        if let Some(Trial { old, new, phase }) = trial {
            e.put_group(region_tag::TRIAL, |e| {
                if let Some(old) = old {
                    e.put(trial_tag::OLD, old.0)?;
                }
                if let Some(new) = new {
                    e.put(trial_tag::NEW, new.0)?;
                }
                e.put(trial_tag::PHASE, phase.code())
            })?;
        }
        for row in rows.iter().flatten() {
            // The key follows from the name.
            let RegionRow {
                id,
                parent,
                key: _,
                name,
                allow_floods,
            } = row;
            e.put_group(region_tag::ROW, |e| {
                e.put(region_tag::ID, id.0)?;
                e.put(region_tag::PARENT, parent.0)?;
                e.put(region_tag::ALLOW_FLOODS, *allow_floods)?;
                e.put(region_tag::NAME, name.as_str())
            })?;
        }
        Ok(())
    })
}

/// Regions as they were saved. Whether they make sense together is for the core to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionsRecord<'a> {
    pub meta: RegionMeta,
    fields: Fields<'a>,
}

impl<'a> RegionsRecord<'a> {
    /// At most [`MAX_REGIONS`], in the order of the table.
    pub fn rows(&self) -> impl Iterator<Item = StoredRegion<'a>> {
        self.fields
            .all(region_tag::ROW)
            .filter_map(|row| region(&row.ok()?).ok())
    }
}

pub fn read_regions(bytes: &[u8]) -> Read<RegionsRecord<'_>> {
    REGIONS.read(bytes, |fields| {
        let trial = match fields.get::<Fields>(region_tag::TRIAL)? {
            None => None,
            Some(trial) => Some(Trial {
                old: trial.get(trial_tag::OLD)?.map(RegionId),
                new: trial.get(trial_tag::NEW)?.map(RegionId),
                phase: trial_phase(&trial)?,
            }),
        };
        let mut count = 0;
        for row in fields.all(region_tag::ROW) {
            region(&row?)?;
            count += 1;
        }
        if count > MAX_REGIONS {
            return Err(DecodeError::Corrupt);
        }
        Ok(RegionsRecord {
            meta: RegionMeta {
                wildcard_floods: fields.need(region_tag::WILDCARD_FLOODS)?,
                home: RegionId(fields.need(region_tag::HOME)?),
                default: fields.get(region_tag::DEFAULT)?.map(RegionId),
                next_id: fields.need(region_tag::NEXT_ID)?,
                trial,
            },
            fields,
        })
    })
}

fn region<'a>(row: &Fields<'a>) -> Result<StoredRegion<'a>, DecodeError> {
    let name: &str = row.need(region_tag::NAME)?;
    if name.len() > RegionRow::NAME {
        return Err(DecodeError::Corrupt);
    }
    Ok(StoredRegion {
        id: RegionId(row.need(region_tag::ID)?),
        parent: RegionId(row.need(region_tag::PARENT)?),
        name,
        allow_floods: row.need(region_tag::ALLOW_FLOODS)?,
    })
}

// ---- Channels ----

mod channel_tag {
    pub const ROW: u8 = 1;

    pub const NUMBER: u8 = 1;
    /// 16 or 32 bytes, which also says how long the key is.
    pub const SECRET: u8 = 2;
    pub const HASH: u8 = 3;
    pub const NAME: u8 = 4;
}

const CHANNEL_ROW_SIZE: usize = size(size(1) + size(32) + size(1) + size(ChannelRow::NAME));
/// The most channels that fit, if all have the longest name.
pub const MAX_CHANNELS: usize = (MAX_RECORD_SIZE - HEADER_SIZE) / CHANNEL_ROW_SIZE;
pub(super) const CHANNELS_SIZE: usize = HEADER_SIZE + MAX_CHANNELS * CHANNEL_ROW_SIZE;
pub(super) const CHANNELS: Form = Form::new(1, MAX_RECORD_SIZE, CHANNELS_SIZE);

/// `changed` takes the place of the row with its number.
pub fn encode_channels<'b>(
    rows: &[Option<ChannelRow>],
    changed: Option<(ChannelId, Option<&ChannelRow>)>,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    if changed.is_some_and(|(id, _)| usize::from(id.0) >= rows.len()) {
        return Err(EncodeError::NoSuchRow);
    }
    CHANNELS.encode(buffer, rev, |e| {
        for (number, row) in (0..=u8::MAX).zip(rows) {
            let row = match changed {
                Some((id, new)) if id.0 == number => new,
                _ => row.as_ref(),
            };
            let Some(ChannelRow {
                secret: SharedSecret(secret),
                key_len,
                hash,
                name,
            }) = row
            else {
                continue;
            };
            e.put_group(channel_tag::ROW, |e| {
                e.put(channel_tag::NUMBER, number)?;
                match key_len {
                    ChannelKeyLen::Bytes16 => {
                        let (key, _) = secret.split_at(16);
                        e.put(channel_tag::SECRET, key)?;
                    }
                    ChannelKeyLen::Bytes32 => e.put(channel_tag::SECRET, *secret)?,
                }
                e.put(channel_tag::HASH, hash.0)?;
                e.put(channel_tag::NAME, name.as_str())
            })?;
        }
        Ok(())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelsRecord<'a>(Fields<'a>);

impl ChannelsRecord<'_> {
    /// Each with a different number.
    pub fn rows(&self) -> impl Iterator<Item = (ChannelId, ChannelRow)> {
        self.0
            .all(channel_tag::ROW)
            .filter_map(|row| channel(&row.ok()?).ok())
    }
}

pub fn read_channels(bytes: &[u8]) -> Read<ChannelsRecord<'_>> {
    CHANNELS.read(bytes, |fields| {
        let mut last = None;
        for row in fields.all(channel_tag::ROW) {
            let (number, _) = channel(&row?)?;
            // They are saved in order, so this also finds a number that is there twice.
            if last >= Some(number) {
                return Err(DecodeError::Corrupt);
            }
            last = Some(number);
        }
        Ok(ChannelsRecord(fields))
    })
}

fn channel(row: &Fields<'_>) -> Result<(ChannelId, ChannelRow), DecodeError> {
    let bytes: &[u8] = row.need(channel_tag::SECRET)?;
    let key_len = match bytes.len() {
        16 => ChannelKeyLen::Bytes16,
        32 => ChannelKeyLen::Bytes32,
        _ => return Err(DecodeError::Corrupt),
    };
    let mut secret = SharedSecret([0; 32]);
    for (to, from) in secret.0.iter_mut().zip(bytes) {
        *to = *from;
    }
    let number = ChannelId(row.need(channel_tag::NUMBER)?);
    let row = ChannelRow {
        secret,
        key_len,
        hash: ChannelHash(row.need(channel_tag::HASH)?),
        name: ShortStr::new(row.need(channel_tag::NAME)?).ok_or(DecodeError::Corrupt)?,
    };
    Ok((number, row))
}
