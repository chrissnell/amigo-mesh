use crate::Seq;

/// What a [`FullPolicy`] can judge a record by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordInfo {
    /// Its number.
    pub seq: Seq,
    /// As given to `push`.
    pub time: Option<u32>,
    /// How many times it has been kept already when space was needed.
    pub level: u8,
    /// Length of the application's bytes.
    pub len: usize,
}

/// Decides what happens when the flash is full.
pub trait FullPolicy {
    /// Whether to keep this record. Called for each record of the oldest page, in the order
    /// they were written. If too little would go, the oldest go as well.
    ///
    /// If this is interrupted by a power cut, the choice stands, and the records that were kept
    /// are not asked about again until their next turn. Two exceptions: if the cut came while the
    /// choice was being written, those not reached are kept too, and if nothing was to go, all
    /// are asked about again.
    fn keep(&mut self, info: &RecordInfo) -> bool;

    /// If true, nothing is removed, and `push` fails with `Full` instead.
    fn refuse_new(&self) -> bool {
        false
    }
}

/// Removes every second record of the oldest page. Records that stay are thinned again when
/// their turn comes back, so the older a period is, the fewer of its records remain.
#[derive(Debug, Clone, Default)]
pub struct ThinOlder {
    keep_next: bool,
}

impl ThinOlder {
    /// Starts by removing.
    pub const fn new() -> Self {
        Self { keep_next: false }
    }
}

impl FullPolicy for ThinOlder {
    fn keep(&mut self, _: &RecordInfo) -> bool {
        let keep = self.keep_next;
        self.keep_next = !keep;
        keep
    }
}

/// Removes the oldest page of records.
#[derive(Debug, Clone, Copy, Default)]
pub struct DropOldest;

impl FullPolicy for DropOldest {
    fn keep(&mut self, _: &RecordInfo) -> bool {
        false
    }
}

/// Removes nothing. New records are refused until older ones are confirmed.
#[derive(Debug, Clone, Copy, Default)]
pub struct RefuseNew;

impl FullPolicy for RefuseNew {
    fn keep(&mut self, _: &RecordInfo) -> bool {
        true
    }

    fn refuse_new(&self) -> bool {
        true
    }
}
