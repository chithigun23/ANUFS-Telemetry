//! Find the log file on an ordinary FAT32 card.
//!
//! A card formatted by a PC, holding one pre-made file called `TELEM.LOG`, can
//! be read by that PC like any other drive. The logger writes the block log
//! inside the file's sectors. This module **only reads** the filesystem: the
//! partition table, FAT and directory are never written, so a power cut cannot
//! damage them. The file has to be in one contiguous piece, which it is when it
//! is created on a freshly formatted card.
//!
//! It also says whether a card without the file has anything on it, so that a
//! card holding somebody's files is never taken over.

use crate::BlockDevice;
use tel_logfmt::block::{Block, BLOCK_SIZE};
use tel_logfmt::recovery::Geometry;

/// `TELEM.LOG` as it appears in a directory entry.
pub const LOG_FILE_NAME: [u8; 11] = *b"TELEM   LOG";

/// Smallest file worth logging into, in blocks (64 KiB).
const MIN_BLOCKS: u32 = 128;
/// Bound on the root directory walk, so a looping chain cannot hang the card task.
const MAX_ROOT_CLUSTERS: u32 = 1024;
/// A volume with no visible files but more clusters in use than this, among the first 126, has
/// lost its directory rather than being empty (a fresh format uses only a handful).
const EMPTY_CLUSTERS: usize = 64;
/// FAT32 entries from this value up end a chain.
const END_OF_CHAIN: u32 = 0x0FFF_FFF8;

/// What was found on the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFile {
    /// Nothing to lose: no filesystem, or an empty FAT32 volume.
    Absent,
    /// No log file, but something is on the card: files, or a filesystem that cannot be
    /// inspected (exFAT, NTFS, FAT16). It must not be formatted.
    InUse,
    /// Log into these blocks.
    Found(Geometry),
    /// There is a FAT32 filesystem that must be left alone, but its log file cannot be used.
    Unusable(Unusable),
}

/// Why a log file cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// The file is in more than one piece. Format the card and create it again.
    Fragmented,
    /// The file is too small.
    TooSmall,
    /// The filesystem is damaged or inconsistent.
    BadVolume,
}

/// Layout of a FAT32 volume, in absolute block numbers.
#[derive(Clone, Copy)]
struct Volume {
    fat_start: u32,
    data_start: u32,
    per_cluster: u32,
    root_cluster: u32,
    /// One past the highest valid cluster number.
    cluster_end: u32,
}

impl Volume {
    /// Parse a boot sector found at block `base`.
    fn parse(b: &Block, base: u32, card_blocks: u32) -> Option<Self> {
        if !signed(b) || u16_at(b, 11)? != 512 || b.get(82..87)? != b"FAT32".as_slice() {
            return None;
        }
        let per_cluster = u32::from(*b.get(13)?);
        let reserved = u16_at(b, 14)?;
        let fats = u32::from(*b.get(16)?);
        let total = u32_at(b, 32)?;
        let fat_size = u32_at(b, 36)?;
        let root_cluster = u32_at(b, 44)?;
        if !per_cluster.is_power_of_two()
            || reserved == 0
            || !(1..=2).contains(&fats)
            || u16_at(b, 17)? != 0
            || u16_at(b, 22)? != 0
            || fat_size == 0
        {
            return None;
        }
        let data_rel = reserved.checked_add(fats.checked_mul(fat_size)?)?;
        let clusters = total.checked_sub(data_rel)?.checked_div(per_cluster)?;
        // No more clusters than the FAT has entries for, and nothing beyond the card.
        let cluster_end = clusters.checked_add(2)?.min(fat_size.saturating_mul(128));
        if base.checked_add(total)? > card_blocks || !(2..cluster_end).contains(&root_cluster) {
            return None;
        }
        Some(Self {
            fat_start: base.checked_add(reserved)?,
            data_start: base.checked_add(data_rel)?,
            per_cluster,
            root_cluster,
            cluster_end,
        })
    }

    /// First block of a data cluster, if the cluster number is valid.
    fn cluster_lba(&self, cluster: u32) -> Option<u32> {
        if !(2..self.cluster_end).contains(&cluster) {
            return None;
        }
        self.data_start.checked_add(cluster.checked_sub(2)?.checked_mul(self.per_cluster)?)
    }
}

/// The last FAT block read, so that walking a chain reads each block once.
struct FatCache {
    lba: Option<u32>,
    block: Block,
}

impl FatCache {
    /// The FAT entry of `cluster`: the next cluster in its chain.
    async fn next<D: BlockDevice>(&mut self, dev: &mut D, vol: &Volume, cluster: u32) -> Result<Option<u32>, D::Error> {
        let Some(lba) = vol.fat_start.checked_add(cluster >> 7) else { return Ok(None) };
        if self.lba != Some(lba) {
            self.lba = None;
            dev.read_block(lba, &mut self.block).await?;
            self.lba = Some(lba);
        }
        let offset = usize::try_from(cluster & 127).unwrap_or(0).saturating_mul(4);
        Ok(u32_at(&self.block, offset).map(|v| v & 0x0FFF_FFFF))
    }
}

fn signed(b: &Block) -> bool {
    b.get(510..512) == Some([0x55, 0xAA].as_slice())
}

fn u16_at(b: &[u8], at: usize) -> Option<u32> {
    let s: [u8; 2] = b.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u32::from(u16::from_le_bytes(s)))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let s: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(s))
}

/// What block 0 leads to.
enum Layout {
    /// No boot sector or partition table.
    Unsigned,
    /// Signed, but no FAT32 volume was found.
    Other,
    Fat32(Volume),
}

/// The FAT32 volume of a card: the whole card, or the first FAT32 partition.
async fn volume<D: BlockDevice>(dev: &mut D, card_blocks: u32) -> Result<Layout, D::Error> {
    let mut first = [0_u8; BLOCK_SIZE];
    dev.read_block(0, &mut first).await?;
    if !signed(&first) {
        return Ok(Layout::Unsigned);
    }
    if let Some(v) = Volume::parse(&first, 0, card_blocks) {
        return Ok(Layout::Fat32(v));
    }
    let mut sector = [0_u8; BLOCK_SIZE];
    for entry in 0..4_usize {
        let at = entry.saturating_mul(16).saturating_add(446);
        let kind = first.get(at.saturating_add(4)).copied().unwrap_or(0);
        let start = u32_at(&first, at.saturating_add(8)).unwrap_or(0);
        if kind == 0 || start == 0 || start >= card_blocks {
            continue;
        }
        dev.read_block(start, &mut sector).await?;
        if let Some(v) = Volume::parse(&sector, start, card_blocks) {
            return Ok(Layout::Fat32(v));
        }
    }
    Ok(Layout::Other)
}

/// What the root directory holds.
enum Root {
    /// The log file: first cluster and size in bytes.
    Log(u32, u32),
    /// No log file, and no other file or folder a person would miss.
    Empty,
    /// No log file, but other files or folders.
    Files,
}

/// Search the root directory, or `Err` if it cannot be followed to its end.
async fn find_entry<D: BlockDevice>(
    dev: &mut D,
    vol: &Volume,
    fat: &mut FatCache,
) -> Result<Result<Root, Unusable>, D::Error> {
    let mut cluster = vol.root_cluster;
    let mut block = [0_u8; BLOCK_SIZE];
    let mut others = false;
    let rest = |others| if others { Root::Files } else { Root::Empty };
    for _ in 0..MAX_ROOT_CLUSTERS {
        let Some(base) = vol.cluster_lba(cluster) else { return Ok(Err(Unusable::BadVolume)) };
        for sector in 0..vol.per_cluster {
            dev.read_block(base.saturating_add(sector), &mut block).await?;
            for e in block.chunks_exact(32) {
                let first_byte = e.first().copied().unwrap_or(0);
                if first_byte == 0 {
                    return Ok(Ok(rest(others)));
                }
                let attributes = e.get(11).copied().unwrap_or(0);
                // Skip deleted entries, long name parts and volume labels.
                if first_byte == 0xE5 || attributes & 0x08 != 0 {
                    continue;
                }
                if attributes & 0x10 != 0 || e.get(..11) != Some(LOG_FILE_NAME.as_slice()) {
                    // Hidden system entries are the PC's own housekeeping.
                    others |= attributes & 0x06 != 0x06;
                    continue;
                }
                let (Some(high), Some(low), Some(size)) = (u16_at(e, 20), u16_at(e, 26), u32_at(e, 28)) else {
                    return Ok(Err(Unusable::BadVolume));
                };
                return Ok(Ok(Root::Log((high << 16) | low, size)));
            }
        }
        match fat.next(dev, vol, cluster).await? {
            Some(next) if next >= END_OF_CHAIN => return Ok(Ok(rest(others))),
            Some(next) => cluster = next,
            None => return Ok(Err(Unusable::BadVolume)),
        }
    }
    Ok(Err(Unusable::BadVolume))
}

/// Look for the log file on a card of `card_blocks` blocks.
///
/// A read error is returned as an error: nothing is known about the card then, and it must not be
/// formatted.
pub async fn find_log_file<D: BlockDevice>(dev: &mut D, card_blocks: u32) -> Result<LogFile, D::Error> {
    let vol = match volume(dev, card_blocks).await? {
        Layout::Unsigned => return Ok(LogFile::Absent),
        Layout::Other => return Ok(LogFile::InUse),
        Layout::Fat32(v) => v,
    };
    let mut fat = FatCache { lba: None, block: [0; BLOCK_SIZE] };
    let (first, size) = match find_entry(dev, &vol, &mut fat).await? {
        Ok(Root::Log(first, size)) => (first, size),
        Ok(Root::Files) => return Ok(LogFile::InUse),
        Ok(Root::Empty) => {
            let mut used = 0_usize;
            for cluster in 2..128 {
                if fat.next(dev, &vol, cluster).await?.is_some_and(|v| v != 0) {
                    used = used.saturating_add(1);
                }
            }
            return Ok(if used > EMPTY_CLUSTERS { LogFile::InUse } else { LogFile::Absent });
        }
        Err(why) => return Ok(LogFile::Unusable(why)),
    };
    let blocks = size / 512;
    if blocks < MIN_BLOCKS {
        return Ok(LogFile::Unusable(Unusable::TooSmall));
    }
    // Every cluster of the file must follow the one before it.
    let clusters = blocks.div_ceil(vol.per_cluster);
    let (Some(start_lba), Some(last)) = (vol.cluster_lba(first), first.checked_add(clusters.saturating_sub(1))) else {
        return Ok(LogFile::Unusable(Unusable::BadVolume));
    };
    if vol.cluster_lba(last).is_none() {
        return Ok(LogFile::Unusable(Unusable::BadVolume));
    }
    for cluster in first..last {
        if fat.next(dev, &vol, cluster).await? != cluster.checked_add(1) {
            return Ok(LogFile::Unusable(Unusable::Fragmented));
        }
    }
    Ok(LogFile::Found(Geometry { start_lba, blocks }))
}
