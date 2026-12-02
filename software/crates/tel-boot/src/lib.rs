//! Flash layout, image check and fallback rules.
//!
//! The flash holds a small boot loader, the **main** logger and a **golden**
//! logger: a simpler build that is made once, proven, and left alone. On every
//! reset the boot loader checks the images' checksums and picks one
//! ([`decide`]). The main image runs unless it is corrupt or has crashed
//! [`MAX_STRIKES`] times without ever staying up long enough to call itself
//! healthy.
//!
//! No I/O here, so all of it is tested on the PC.

#![no_std]

use tel_logfmt::crc::Crc32;

/// Start of flash, where the boot loader lives.
pub const BOOT_BASE: u32 = 0x0800_0000;
/// Room for the boot loader (one 8 KB sector).
pub const BOOT_LEN: u32 = 0x2000;
/// Start of the main image.
pub const APP_BASE: u32 = 0x0800_2000;
/// Room for the main image, footer included (144 KB).
pub const APP_LEN: u32 = 0x2_4000;
/// Start of the golden image.
pub const GOLDEN_BASE: u32 = 0x0802_6000;
/// Room for the golden image, footer included (104 KB).
pub const GOLDEN_LEN: u32 = 0x1_A000;

/// The footer is the last bytes of each slot: magic, length, CRC-32 and the
/// inverted length, each a little-endian `u32`.
pub const FOOTER_LEN: usize = 16;
/// "TLM1".
pub const MAGIC: u32 = 0x314D_4C54;

/// Crashes in a row after which the main image is no longer trusted.
pub const MAX_STRIKES: u32 = 3;

/// Backup register holding the crash count.
pub const BKP_STRIKES: usize = 0;
/// Backup register holding the CRC of the main image the count belongs to.
pub const BKP_APP_CRC: usize = 1;
/// Backup register in which the boot loader leaves the reset cause: [`CAUSE_VALID`] plus
/// 1 independent watchdog, 2 window watchdog, 4 software, 8 power-on or brown-out, 16 reset pin.
pub const BKP_CAUSE: usize = 2;
/// Backup register naming slots that raised a flash error while being checked.
pub const BKP_BAD: usize = 3;
/// Set in [`BKP_CAUSE`] when the boot loader wrote it.
pub const CAUSE_VALID: u32 = 0x8000_0000;

/// A reset caused by the program: watchdogs or a software (panic, fault) reset.
const CAUSE_FAULT: u32 = 1 | 2 | 4;
/// Power was off or dipped.
const CAUSE_POWER: u32 = 8;

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

/// Check a whole slot. Returns the image's CRC when the footer is sound and the
/// checksum matches.
pub fn check_slot(slot: &[u8]) -> Option<u32> {
    let room = slot.len().checked_sub(FOOTER_LEN)?;
    let footer = slot.get(room..)?;
    let len = word(footer, 4)?;
    let crc = word(footer, 8)?;
    if word(footer, 0)? != MAGIC || word(footer, 12)? != !len {
        return None;
    }
    let len = usize::try_from(len).ok()?;
    // The vector table needs at least a stack pointer and a reset vector.
    if len < 8 || len > room {
        return None;
    }
    let mut sum = Crc32::new();
    sum.update(slot.get(..len)?);
    (sum.finish() == crc).then_some(crc)
}

/// True when the first two vectors could belong to an image in this slot: a
/// stack pointer in RAM and a Thumb reset vector inside the slot.
pub fn vectors_ok(initial_sp: u32, reset: u32, base: u32, len: u32) -> bool {
    let sp_ok = initial_sp > 0x2000_0000 && initial_sp <= 0x2004_4000 && initial_sp & 7 == 0;
    let entry = reset & !1;
    let end = base.saturating_add(len);
    sp_ok && reset & 1 == 1 && entry >= base && entry < end
}

/// Which image to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The main logger.
    App,
    /// The fallback logger.
    Golden,
}

/// What the boot loader knows at reset.
#[derive(Clone, Copy, Debug, Default)]
pub struct Input {
    /// Reset cause bits (see [`BKP_CAUSE`]).
    pub cause: u32,
    /// CRC of the main image, if it passed its check.
    pub app_crc: Option<u32>,
    /// The golden image passed its check.
    pub golden_ok: bool,
    /// Crash count kept from before the reset.
    pub strikes: u32,
    /// CRC of the main image that count belongs to.
    pub strikes_crc: u32,
}

/// The decision, and the values to keep for next time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// Image to start, or `None` if neither is usable.
    pub slot: Option<Slot>,
    /// New crash count.
    pub strikes: u32,
    /// CRC the count now belongs to.
    pub strikes_crc: u32,
}

/// Choose an image.
pub fn decide(i: Input) -> Decision {
    let crc = i.app_crc.unwrap_or(i.strikes_crc);
    // A different main image, or a power cycle, starts with a clean record.
    let strikes = if crc != i.strikes_crc || i.cause & CAUSE_POWER != 0 {
        0
    } else if i.cause & CAUSE_FAULT != 0 {
        i.strikes.saturating_add(1)
    } else {
        i.strikes
    };
    // If the golden image keeps crashing too, give the main one another chance.
    let strikes = if strikes >= MAX_STRIKES.saturating_mul(2) { 0 } else { strikes };
    let slot = match (i.app_crc.is_some(), i.golden_ok) {
        (true, true) => Some(if strikes < MAX_STRIKES { Slot::App } else { Slot::Golden }),
        (true, false) => Some(Slot::App),
        (false, true) => Some(Slot::Golden),
        (false, false) => None,
    };
    Decision { slot, strikes, strikes_crc: crc }
}
