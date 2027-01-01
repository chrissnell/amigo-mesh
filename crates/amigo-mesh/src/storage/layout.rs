//! The partitions, as in `partitions/16mb.csv` and `partitions/8mb.csv`.
//!
//! Partitions are found by type and subtype, not by name or address, so one program works with
//! both tables.

use core::fmt;
use core::ops::Range;

/// Smallest unit of an erase, in bytes. Every partition is a whole number of these.
pub const SECTOR_SIZE: u32 = 0x1000;

/// The chip maps flash in pages of this size, so a program must start on one.
pub const APP_ALIGNMENT: u32 = 0x1_0000;

/// The partition type of our own data. The types from 0x40 are free for applications.
pub const DATA_TYPE: u8 = 0x40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Partition {
    /// Which of the two programs to start. Read by the bootloader.
    OtaData,
    /// Last known good settings.
    LastKnownGood,
    Ota0,
    Ota1,
    /// Identities, settings, signers, clients and the clock mark.
    CoreA,
    /// The second copy of the same.
    CoreB,
    Contacts,
    /// Reserved for Bluetooth pairings.
    Bonds,
    /// Crash records, events and boot flags.
    Diagnostics,
    /// The application's key-value store.
    KeyValue,
    Outbox,
    /// Free for the application. The only one that may be left out.
    App,
}

impl Partition {
    /// In the order of the table.
    pub const ALL: [Self; 12] = [
        Self::OtaData,
        Self::LastKnownGood,
        Self::Ota0,
        Self::Ota1,
        Self::CoreA,
        Self::CoreB,
        Self::Contacts,
        Self::Bonds,
        Self::Diagnostics,
        Self::KeyValue,
        Self::Outbox,
        Self::App,
    ];

    /// The name in the partition table.
    pub const fn name(self) -> &'static str {
        match self {
            Self::OtaData => "otadata",
            Self::LastKnownGood => "lkg",
            Self::Ota0 => "ota_0",
            Self::Ota1 => "ota_1",
            Self::CoreA => "core_a",
            Self::CoreB => "core_b",
            Self::Contacts => "contacts",
            Self::Bonds => "bonds",
            Self::Diagnostics => "diag",
            Self::KeyValue => "kv",
            Self::Outbox => "outbox",
            Self::App => "app",
        }
    }

    /// Type and subtype. These identify the partition in every version, so they never change.
    pub const fn id(self) -> (u8, u8) {
        match self {
            Self::Ota0 => (0x00, 0x10),
            Self::Ota1 => (0x00, 0x11),
            Self::OtaData => (0x01, 0x00),
            Self::CoreA => (DATA_TYPE, 0x01),
            Self::CoreB => (DATA_TYPE, 0x02),
            Self::LastKnownGood => (DATA_TYPE, 0x03),
            Self::Contacts => (DATA_TYPE, 0x04),
            Self::Bonds => (DATA_TYPE, 0x05),
            Self::Diagnostics => (DATA_TYPE, 0x06),
            Self::KeyValue => (DATA_TYPE, 0x07),
            Self::Outbox => (DATA_TYPE, 0x08),
            Self::App => (DATA_TYPE, 0x09),
        }
    }

    /// The smallest size that [`Layout::find`] accepts, in bytes.
    pub const fn min_size(self) -> u32 {
        match self {
            Self::OtaData => 0x2000,
            Self::LastKnownGood => 0x5000,
            // The slots of the 8 MB table.
            Self::Ota0 | Self::Ota1 => 0x2C_0000,
            Self::CoreA | Self::CoreB => 0x1_0000,
            Self::Contacts => 0x2_0000,
            Self::Bonds | Self::Diagnostics => 0x8000,
            // The storage library needs two sectors: one in use and one to move into.
            Self::KeyValue => 2 * SECTOR_SIZE,
            // Two for the record numbers, one with records, and one kept free.
            Self::Outbox => 4 * SECTOR_SIZE,
            Self::App => SECTOR_SIZE,
        }
    }

    const fn alignment(self) -> u32 {
        match self {
            Self::Ota0 | Self::Ota1 => APP_ALIGNMENT,
            _ => SECTOR_SIZE,
        }
    }
}

impl fmt::Display for Partition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One line of the partition table on the device. It may be a partition we do not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableEntry {
    pub kind: u8,
    pub subtype: u8,
    pub offset: u32,
    pub size: u32,
}

#[cfg(feature = "esp32s3")]
impl From<esp_bootloader_esp_idf::partitions::PartitionEntry> for TableEntry {
    fn from(entry: esp_bootloader_esp_idf::partitions::PartitionEntry) -> Self {
        Self {
            kind: entry.raw_type(),
            subtype: entry.raw_subtype(),
            offset: entry.offset(),
            size: entry.len(),
        }
    }
}

/// Where a partition is. Its end never passes the range of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    offset: u32,
    size: u32,
}

impl Region {
    pub const fn offset(self) -> u32 {
        self.offset
    }

    pub const fn size(self) -> u32 {
        self.size
    }

    /// Addresses in the whole flash.
    pub const fn range(self) -> Range<u32> {
        self.offset..self.offset.saturating_add(self.size)
    }
}

/// Why the partition table on the device cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    Missing(Partition),
    /// Two entries have this type and subtype.
    Duplicate(Partition),
    TooSmall {
        partition: Partition,
        size: u32,
        min: u32,
    },
    /// The bootloader's data must have one exact size.
    WrongSize {
        partition: Partition,
        size: u32,
        expected: u32,
    },
    NotAligned(Partition),
    /// It ends after the end of the flash.
    OutOfBounds(Partition),
    Overlap(Partition, Partition),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(p) => write!(f, "partition {p} is missing"),
            Self::Duplicate(p) => write!(f, "partition {p} is there twice"),
            Self::TooSmall {
                partition,
                size,
                min,
            } => write!(
                f,
                "partition {partition} has {size:#x} bytes, but needs at least {min:#x}"
            ),
            Self::WrongSize {
                partition,
                size,
                expected,
            } => write!(
                f,
                "partition {partition} has {size:#x} bytes, but must have exactly {expected:#x}"
            ),
            Self::NotAligned(p) => write!(f, "partition {p} is not aligned"),
            Self::OutOfBounds(p) => write!(f, "partition {p} ends after the end of the flash"),
            Self::Overlap(a, b) => write!(f, "partitions {a} and {b} overlap"),
        }
    }
}

impl core::error::Error for LayoutError {}

/// Where each partition is on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub ota_data: Region,
    pub last_known_good: Region,
    pub ota_0: Region,
    pub ota_1: Region,
    pub core_a: Region,
    pub core_b: Region,
    pub contacts: Region,
    pub bonds: Region,
    pub diagnostics: Region,
    pub key_value: Region,
    pub outbox: Region,
    pub app: Option<Region>,
}

impl Layout {
    /// Finds our partitions in the table read from the device, and checks them. Entries of other
    /// types are ignored. `flash_size` is in bytes.
    pub fn find(
        entries: impl IntoIterator<Item = TableEntry>,
        flash_size: u32,
    ) -> Result<Self, LayoutError> {
        let mut found = [None; Partition::ALL.len()];
        for entry in entries {
            for (partition, slot) in Partition::ALL.into_iter().zip(&mut found) {
                if partition.id() == (entry.kind, entry.subtype) {
                    if slot.is_some() {
                        return Err(LayoutError::Duplicate(partition));
                    }
                    *slot = Some(check(partition, entry, flash_size)?);
                }
            }
        }

        let regions = || Partition::ALL.into_iter().zip(found);
        for (index, (a, region_a)) in regions().enumerate() {
            for (b, region_b) in regions().skip(index + 1) {
                if let (Some(x), Some(y)) = (region_a, region_b)
                    && x.range().start < y.range().end
                    && y.range().start < x.range().end
                {
                    return Err(LayoutError::Overlap(a, b));
                }
            }
        }

        let get = |wanted| {
            regions()
                .find_map(|(partition, region)| region.filter(|_| partition == wanted))
                .ok_or(LayoutError::Missing(wanted))
        };
        Ok(Self {
            ota_data: get(Partition::OtaData)?,
            last_known_good: get(Partition::LastKnownGood)?,
            ota_0: get(Partition::Ota0)?,
            ota_1: get(Partition::Ota1)?,
            core_a: get(Partition::CoreA)?,
            core_b: get(Partition::CoreB)?,
            contacts: get(Partition::Contacts)?,
            bonds: get(Partition::Bonds)?,
            diagnostics: get(Partition::Diagnostics)?,
            key_value: get(Partition::KeyValue)?,
            outbox: get(Partition::Outbox)?,
            app: get(Partition::App).ok(),
        })
    }
}

fn check(partition: Partition, entry: TableEntry, flash_size: u32) -> Result<Region, LayoutError> {
    let TableEntry { offset, size, .. } = entry;
    let min = partition.min_size();
    if partition == Partition::OtaData && size != min {
        return Err(LayoutError::WrongSize {
            partition,
            size,
            expected: min,
        });
    }
    if size < min {
        return Err(LayoutError::TooSmall {
            partition,
            size,
            min,
        });
    }
    if !offset.is_multiple_of(partition.alignment()) || !size.is_multiple_of(SECTOR_SIZE) {
        return Err(LayoutError::NotAligned(partition));
    }
    if offset.checked_add(size).is_none_or(|end| end > flash_size) {
        return Err(LayoutError::OutOfBounds(partition));
    }
    Ok(Region { offset, size })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::vec::Vec;

    use super::*;

    const MB: u32 = 0x10_0000;
    const TABLES: [(&str, u32); 2] = [
        (include_str!("../../partitions/16mb.csv"), 16 * MB),
        (include_str!("../../partitions/8mb.csv"), 8 * MB),
    ];

    fn number(text: &str) -> u32 {
        match text.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).unwrap(),
            None => text.parse().unwrap(),
        }
    }

    fn parse(csv: &str) -> Vec<(&str, TableEntry)> {
        let lines = csv.lines().filter(|line| !line.starts_with('#'));
        lines
            .map(|line| {
                let fields: Vec<&str> = line.split(',').map(str::trim).collect();
                let [name, kind, subtype, offset, size] = fields[..] else {
                    panic!("not five fields: {line}");
                };
                let kind = match kind {
                    "app" => 0,
                    "data" => 1,
                    other => u8::try_from(number(other)).unwrap(),
                };
                let subtype = match (kind, subtype) {
                    (0, "ota_0") => 0x10,
                    (0, "ota_1") => 0x11,
                    (1, "ota") => 0,
                    (_, other) => u8::try_from(number(other)).unwrap(),
                };
                let entry = TableEntry {
                    kind,
                    subtype,
                    offset: number(offset),
                    size: number(size),
                };
                (name, entry)
            })
            .collect()
    }

    fn entries(csv: &str) -> Vec<TableEntry> {
        parse(csv).into_iter().map(|(_, entry)| entry).collect()
    }

    /// The 16 MB table with one entry changed.
    fn with(partition: Partition, change: impl Fn(&mut TableEntry)) -> Vec<TableEntry> {
        let mut entries = entries(TABLES[0].0);
        for entry in &mut entries {
            if (entry.kind, entry.subtype) == partition.id() {
                change(entry);
            }
        }
        entries
    }

    #[test]
    fn layout_no_overlap_and_ends_at_flash_size() {
        for (csv, flash_size) in TABLES {
            // The table itself takes one sector at 0x8000.
            let mut end = 0x9000;
            for (name, entry) in parse(csv) {
                assert_eq!(entry.offset, end, "gap or overlap before {name}");
                end += entry.size;
            }
            assert_eq!(end, flash_size);
        }
    }

    #[test]
    fn tables_have_every_partition_in_order() {
        for (csv, _) in TABLES {
            let table: Vec<_> = parse(csv)
                .into_iter()
                .map(|(name, entry)| (name, (entry.kind, entry.subtype)))
                .collect();
            let expected: Vec<_> = Partition::ALL.map(|p| (p.name(), p.id())).to_vec();
            assert_eq!(table, expected);
        }
    }

    /// Written out again, because boards in use depend on these numbers.
    #[test]
    fn addresses_never_change() {
        let expected_16 = [
            0x9000, 0xB000, 0x1_0000, 0x41_0000, 0x81_0000, 0x82_0000, 0x83_0000, 0x85_0000,
            0x85_8000, 0x86_0000,
        ];
        let expected_8 = [
            0x9000, 0xB000, 0x1_0000, 0x2D_0000, 0x59_0000, 0x5A_0000, 0x5B_0000, 0x5D_0000,
            0x5D_8000, 0x5E_0000,
        ];
        for ((csv, _), expected) in TABLES.into_iter().zip([expected_16, expected_8]) {
            let offsets: Vec<u32> = entries(csv).iter().map(|entry| entry.offset).collect();
            assert_eq!(offsets[..expected.len()], expected);
        }
    }

    #[test]
    fn app_slots_are_equal_and_aligned() {
        for (csv, flash_size) in TABLES {
            let layout = Layout::find(entries(csv), flash_size).unwrap();
            assert_eq!(layout.ota_0.size(), layout.ota_1.size());
            for slot in [layout.ota_0, layout.ota_1] {
                assert!(slot.offset().is_multiple_of(APP_ALIGNMENT));
                assert!(slot.size().is_multiple_of(APP_ALIGNMENT));
            }
        }
    }

    #[test]
    fn finds_both_tables() {
        let [(csv_16, size_16), (csv_8, size_8)] = TABLES;
        let layout = Layout::find(entries(csv_16), size_16).unwrap();
        assert_eq!(layout.ota_data.range(), 0x9000..0xB000);
        assert_eq!(layout.core_b.range(), 0x82_0000..0x83_0000);
        assert_eq!(layout.app.unwrap().range(), 0x97_0000..16 * MB);

        let layout = Layout::find(entries(csv_8), size_8).unwrap();
        assert_eq!(layout.ota_1.range(), 0x2D_0000..0x59_0000);
        assert_eq!(layout.app.unwrap().range(), 0x6F_0000..8 * MB);
    }

    #[test]
    fn order_and_unknown_entries_do_not_matter() {
        let (csv, size) = TABLES[0];
        let expected = Layout::find(entries(csv), size).unwrap();
        let mut table = entries(csv);
        table.reverse();
        table.push(TableEntry {
            kind: 1,
            subtype: 2,
            offset: 0,
            size: 1,
        });
        assert_eq!(Layout::find(table, size), Ok(expected));
    }

    #[test]
    fn missing_partition_is_named() {
        let (csv, size) = TABLES[0];
        for partition in Partition::ALL {
            let table = entries(csv)
                .into_iter()
                .filter(|entry| (entry.kind, entry.subtype) != partition.id());
            let result = Layout::find(table, size);
            if partition == Partition::App {
                assert_eq!(result.unwrap().app, None);
            } else {
                assert_eq!(result, Err(LayoutError::Missing(partition)));
            }
        }
        let error = LayoutError::Missing(Partition::Diagnostics);
        assert_eq!(error.to_string(), "partition diag is missing");
    }

    #[test]
    fn small_partition_is_named() {
        for partition in Partition::ALL {
            let min = partition.min_size();
            let size = min - SECTOR_SIZE;
            let table = with(partition, |entry| entry.size = size);
            let expected = if partition == Partition::OtaData {
                LayoutError::WrongSize {
                    partition,
                    size,
                    expected: min,
                }
            } else {
                LayoutError::TooSmall {
                    partition,
                    size,
                    min,
                }
            };
            assert_eq!(Layout::find(table, 16 * MB), Err(expected));
        }
    }

    #[test]
    fn boot_data_must_have_its_exact_size() {
        let table = with(Partition::OtaData, |entry| entry.size = 0x3000);
        let error = Layout::find(table, 16 * MB).unwrap_err();
        assert_eq!(
            error.to_string(),
            "partition otadata has 0x3000 bytes, but must have exactly 0x2000"
        );
    }

    #[test]
    fn bad_positions_are_refused() {
        let find = |table| Layout::find(table, 16 * MB).unwrap_err();
        let table = with(Partition::Ota1, |entry| entry.offset += SECTOR_SIZE);
        assert_eq!(find(table), LayoutError::NotAligned(Partition::Ota1));

        let table = with(Partition::KeyValue, |entry| entry.size += 1);
        assert_eq!(find(table), LayoutError::NotAligned(Partition::KeyValue));

        let table = with(Partition::App, |entry| entry.size += SECTOR_SIZE);
        assert_eq!(find(table), LayoutError::OutOfBounds(Partition::App));

        let table = with(Partition::App, |entry| entry.offset = 0xFFFF_F000);
        assert_eq!(find(table), LayoutError::OutOfBounds(Partition::App));

        let table = with(Partition::CoreA, |entry| entry.size += SECTOR_SIZE);
        let overlap = LayoutError::Overlap(Partition::CoreA, Partition::CoreB);
        assert_eq!(find(table), overlap);

        let mut table = entries(TABLES[0].0);
        table.push(table[4]);
        assert_eq!(find(table), LayoutError::Duplicate(Partition::CoreA));
    }

    #[test]
    fn a_table_for_larger_flash_is_refused() {
        let table = entries(TABLES[0].0);
        let error = Layout::find(table, 8 * MB).unwrap_err();
        assert_eq!(error, LayoutError::OutOfBounds(Partition::Ota1));
    }
}
