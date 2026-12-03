#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    missing_docs
)]
//! Finding the log file on synthetic FAT32 cards.

use futures_executor::block_on;
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};
use tel_logfmt::block::{Block, BLOCK_SIZE};
use tel_logfmt::records::Kind;
use tel_logfmt::recovery::Geometry;
use tel_logfmt::writer::PushError;
use tel_store::fat::{find_log_file, LogFile, Unusable, LOG_FILE_NAME};
use tel_store::{holds_log_blocks, prepare, recover, BlockDevice, CardLog, Service};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DevError;

/// A card where unwritten blocks read as zero.
#[derive(Default)]
struct Card {
    blocks: HashMap<u32, Block>,
    read_fail: HashSet<u32>,
    written: Vec<u32>,
}

impl BlockDevice for Card {
    type Error = DevError;
    async fn read_block(&mut self, lba: u32, buf: &mut Block) -> Result<(), DevError> {
        if self.read_fail.contains(&lba) {
            return Err(DevError);
        }
        *buf = self.blocks.get(&lba).copied().unwrap_or([0; BLOCK_SIZE]);
        Ok(())
    }
    async fn write_block(&mut self, lba: u32, data: &Block) -> Result<(), DevError> {
        self.written.push(lba);
        self.blocks.insert(lba, *data);
        Ok(())
    }
}

const CARD_BLOCKS: u32 = 1_000_000;
const SPC: u32 = 8;
const RESERVED: u32 = 32;
const FAT_SIZE: u32 = 1024;
const EOC: u32 = 0x0FFF_FFFF;

impl Card {
    fn put(&mut self, lba: u32, at: usize, bytes: &[u8]) {
        let b = self.blocks.entry(lba).or_insert([0; BLOCK_SIZE]);
        b[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn fat(&mut self, base: u32, cluster: u32, value: u32) {
        for copy in 0..2 {
            let lba = base + RESERVED + copy * FAT_SIZE + cluster / 128;
            self.put(lba, (cluster % 128) as usize * 4, &value.to_le_bytes());
        }
    }

    /// A volume starting at `base`, with an empty root directory in cluster 2.
    fn format(&mut self, base: u32) {
        let total = 900_000_u32;
        self.put(base, 11, &512_u16.to_le_bytes());
        self.put(base, 13, &[SPC as u8]);
        self.put(base, 14, &(RESERVED as u16).to_le_bytes());
        self.put(base, 16, &[2]);
        self.put(base, 32, &total.to_le_bytes());
        self.put(base, 36, &FAT_SIZE.to_le_bytes());
        self.put(base, 44, &2_u32.to_le_bytes());
        self.put(base, 82, b"FAT32   ");
        self.put(base, 510, &[0x55, 0xAA]);
        self.fat(base, 2, EOC);
    }

    fn mbr(&mut self, start: u32) {
        self.put(0, 446 + 4, &[0x0C]);
        self.put(0, 446 + 8, &start.to_le_bytes());
        self.put(0, 510, &[0x55, 0xAA]);
    }

    fn entry(&mut self, lba: u32, index: usize, name: &[u8; 11], attr: u8, cluster: u32, size: u32) {
        let at = index * 32;
        self.put(lba, at, name);
        self.put(lba, at + 11, &[attr]);
        self.put(lba, at + 20, &((cluster >> 16) as u16).to_le_bytes());
        self.put(lba, at + 26, &(cluster as u16).to_le_bytes());
        self.put(lba, at + 28, &size.to_le_bytes());
    }

    fn chain(&mut self, base: u32, clusters: &[u32]) {
        for pair in clusters.windows(2) {
            self.fat(base, pair[0], pair[1]);
        }
        self.fat(base, *clusters.last().unwrap(), EOC);
    }
}

fn data_lba(base: u32, cluster: u32) -> u32 {
    base + RESERVED + 2 * FAT_SIZE + (cluster - 2) * SPC
}

/// 300 clusters from cluster 70000, so the high half of the cluster number and
/// several FAT blocks are used.
const FIRST: u32 = 70_000;
const CLUSTERS: u32 = 300;
const SIZE: u32 = CLUSTERS * SPC * 512;

fn card_with_file(base: u32) -> Card {
    let mut c = Card::default();
    if base != 0 {
        c.mbr(base);
    }
    c.format(base);
    c.entry(data_lba(base, 2), 0, b"MYCARD     ", 0x08, 0, 0);
    c.entry(data_lba(base, 2), 1, &LOG_FILE_NAME, 0x20, FIRST, SIZE);
    let chain: Vec<u32> = (FIRST..FIRST + CLUSTERS).collect();
    c.chain(base, &chain);
    c
}

fn find(c: &mut Card) -> Result<LogFile, DevError> {
    block_on(find_log_file(c, CARD_BLOCKS))
}

fn expected(base: u32) -> LogFile {
    LogFile::Found(Geometry { start_lba: data_lba(base, FIRST), blocks: CLUSTERS * SPC })
}

#[test]
fn finds_the_file_with_and_without_a_partition_table() {
    for base in [0, 8192] {
        let mut c = card_with_file(base);
        assert_eq!(find(&mut c), Ok(expected(base)), "volume at {base}");
        assert!(c.written.is_empty());
    }
}

#[test]
fn blank_and_raw_cards_are_free_and_exfat_is_left_alone() {
    assert_eq!(find(&mut Card::default()), Ok(LogFile::Absent));

    let mut raw = Card::default();
    block_on(prepare(&mut raw, Geometry { start_lba: 0, blocks: CARD_BLOCKS }, 7)).unwrap();
    assert_eq!(find(&mut raw), Ok(LogFile::Absent));

    let mut exfat = Card::default();
    exfat.put(0, 3, b"EXFAT   ");
    exfat.put(0, 510, &[0x55, 0xAA]);
    assert_eq!(find(&mut exfat), Ok(LogFile::InUse));
}

#[test]
fn a_volume_with_somebody_elses_files_is_left_alone() {
    for (name, attributes) in [(b"PHOTO   JPG", 0x20), (b"DCIM       ", 0x10), (&LOG_FILE_NAME, 0x10)] {
        for base in [0, 8192] {
            let mut c = Card::default();
            if base != 0 {
                c.mbr(base);
            }
            c.format(base);
            c.entry(data_lba(base, 2), 0, name, attributes, 5, 100);
            assert_eq!(find(&mut c), Ok(LogFile::InUse), "{name:?}");
            assert!(c.written.is_empty());
        }
    }
}

#[test]
fn a_freshly_formatted_volume_is_free() {
    let mut c = Card::default();
    c.format(0);
    assert_eq!(find(&mut c), Ok(LogFile::Absent));
    // A volume label, a deleted file and the folder Windows makes do not count.
    c.entry(data_lba(0, 2), 0, b"MYCARD     ", 0x08, 0, 0);
    let mut deleted = LOG_FILE_NAME;
    deleted[0] = 0xE5;
    c.entry(data_lba(0, 2), 1, &deleted, 0x20, FIRST, SIZE);
    c.entry(data_lba(0, 2), 2, b"SYSTEM~1   ", 0x16, 3, 0);
    c.fat(0, 3, EOC);
    assert_eq!(find(&mut c), Ok(LogFile::Absent));
}

#[test]
fn a_lost_directory_is_not_taken_for_an_empty_card() {
    let mut c = Card::default();
    c.format(0);
    // The directory is blank but the FAT still shows a large file.
    c.chain(0, &(3..300).collect::<Vec<_>>());
    assert_eq!(find(&mut c), Ok(LogFile::InUse));
}

#[test]
fn looks_through_a_root_directory_of_several_clusters() {
    let mut c = Card::default();
    c.format(0);
    c.chain(0, &[2, 40]);
    // Fill the first cluster with deleted entries.
    for sector in 0..SPC {
        for i in 0..16 {
            c.entry(data_lba(0, 2) + sector, i, b"\xE5OLD    TXT", 0x20, 0, 0);
        }
    }
    for i in 0..5 {
        c.entry(data_lba(0, 40), i, b"\xE5OLD    TXT", 0x20, 0, 0);
    }
    c.entry(data_lba(0, 40), 5, &LOG_FILE_NAME, 0x20, FIRST, SIZE);
    c.chain(0, &(FIRST..FIRST + CLUSTERS).collect::<Vec<_>>());
    assert_eq!(find(&mut c), Ok(expected(0)));
}

#[test]
fn a_fragmented_file_is_refused() {
    let mut c = card_with_file(0);
    c.fat(0, FIRST + 200, FIRST + 5000);
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::Fragmented)));
    // A chain that ends early is just as unusable.
    let mut c = card_with_file(0);
    c.fat(0, FIRST + 200, EOC);
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::Fragmented)));
}

#[test]
fn a_tiny_or_impossible_file_is_refused() {
    let mut c = card_with_file(0);
    c.entry(data_lba(0, 2), 1, &LOG_FILE_NAME, 0x20, FIRST, 4096);
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::TooSmall)));
    c.entry(data_lba(0, 2), 1, &LOG_FILE_NAME, 0x20, 0, SIZE);
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::BadVolume)));
    c.entry(data_lba(0, 2), 1, &LOG_FILE_NAME, 0x20, 112_000, SIZE);
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::BadVolume)));
}

#[test]
fn a_looping_root_directory_ends() {
    let mut c = Card::default();
    c.format(0);
    c.fat(0, 2, 2);
    for sector in 0..SPC {
        for i in 0..16 {
            c.entry(data_lba(0, 2) + sector, i, b"A       TXT", 0x20, 0, 0);
        }
    }
    assert_eq!(find(&mut c), Ok(LogFile::Unusable(Unusable::BadVolume)));
}

#[test]
fn a_read_error_is_an_error_not_an_empty_card() {
    for bad in [0, RESERVED + FIRST / 128, data_lba(0, 2)] {
        let mut c = card_with_file(0);
        c.read_fail.insert(bad);
        assert_eq!(find(&mut c), Err(DevError), "block {bad}");
    }
}

#[test]
fn logging_stays_inside_the_file() {
    let mut c = card_with_file(8192);
    let before = c.blocks.clone();
    let Ok(LogFile::Found(geo)) = find(&mut c) else { panic!("file not found") };
    assert!(!block_on(holds_log_blocks(&mut c, geo)).unwrap());
    block_on(prepare(&mut c, geo, 0xABCD)).unwrap();
    let rec = block_on(recover(&mut c, geo)).unwrap();
    let mut log = CardLog::<8>::open(geo, &rec).unwrap();
    // More than the file holds, so the end of the region is reached.
    for _ in 0..8000 {
        let pushed = log.push(Kind::Event, &[0x5A; 200]);
        assert!(!matches!(block_on(log.service(&mut c)), Service::Faulted));
        if pushed == Err(PushError::Full) {
            break;
        }
    }
    assert_eq!(log.push(Kind::Event, &[1]), Err(PushError::Full), "the end of the file was never reached");
    let end = geo.start_lba + geo.blocks;
    assert!(c.written.len() > 100);
    assert!(c.written.iter().all(|&lba| (geo.start_lba..end).contains(&lba)), "wrote outside the file");
    for (lba, block) in &before {
        assert_eq!(c.blocks.get(lba), Some(block), "filesystem block {lba} changed");
    }
    // The filesystem still points at the same place, and the log is found again.
    assert_eq!(find(&mut c), Ok(LogFile::Found(geo)));
    assert_eq!(block_on(recover(&mut c, geo)).unwrap().last_session, 1);
}

proptest! {
    /// Damage anywhere in the boot sector, FAT or directory never panics, and
    /// never yields a region outside the card.
    #[test]
    fn damaged_filesystems_are_handled(
        hits in prop::collection::vec((0_usize..4, 0_usize..512, any::<u8>()), 1..24),
    ) {
        let mut c = card_with_file(0);
        let targets = [0, RESERVED, RESERVED + FIRST / 128, data_lba(0, 2)];
        for (which, at, value) in hits {
            c.put(targets[which], at, &[value]);
        }
        if let Ok(LogFile::Found(g)) = find(&mut c) {
            prop_assert!(u64::from(g.start_lba) + u64::from(g.blocks) <= u64::from(CARD_BLOCKS));
            prop_assert!(g.start_lba >= RESERVED + 2);
        }
    }
}
