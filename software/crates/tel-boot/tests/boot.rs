#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    missing_docs
)]

use tel_boot::{check_slot, decide, vectors_ok, Input, Slot, APP_BASE, APP_LEN, FOOTER_LEN, MAGIC, MAX_STRIKES};
use tel_logfmt::crc::Crc32;

fn slot_with(image: &[u8], size: usize) -> Vec<u8> {
    let mut slot = vec![0xFF_u8; size];
    slot[..image.len()].copy_from_slice(image);
    let mut sum = Crc32::new();
    sum.update(image);
    let len = image.len() as u32;
    let at = size - FOOTER_LEN;
    for (i, w) in [MAGIC, len, sum.finish(), !len].into_iter().enumerate() {
        slot[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    slot
}

#[test]
fn a_sound_slot_passes_and_any_flipped_bit_fails() {
    let image: Vec<u8> = (0..200_u32).map(|v| v as u8).collect();
    let good = slot_with(&image, 256);
    assert!(check_slot(&good).is_some());
    // Every bit of the image and of the footer matters.
    for byte in (0..image.len()).chain(256 - FOOTER_LEN..256) {
        for bit in 0..8 {
            let mut bad = good.clone();
            bad[byte] ^= 1 << bit;
            assert_eq!(check_slot(&bad), None, "byte {byte} bit {bit}");
        }
    }
}

#[test]
fn erased_short_or_oversized_slots_fail() {
    assert_eq!(check_slot(&[0xFF; 256]), None);
    assert_eq!(check_slot(&[0; 256]), None);
    assert_eq!(check_slot(&[0; 8]), None);
    assert_eq!(check_slot(&slot_with(&[1, 2, 3, 4], 256)), None);
    let mut s = slot_with(&[7; 64], 256);
    s[244..248].copy_from_slice(&1000_u32.to_le_bytes());
    s[252..256].copy_from_slice(&(!1000_u32).to_le_bytes());
    assert_eq!(check_slot(&s), None);
}

#[test]
fn vector_table_sanity() {
    let reset = APP_BASE + 0x255;
    assert!(vectors_ok(0x2004_4000, reset, APP_BASE, APP_LEN));
    assert!(!vectors_ok(0xFFFF_FFFF, reset, APP_BASE, APP_LEN));
    assert!(!vectors_ok(0x2004_4000, reset & !1, APP_BASE, APP_LEN));
    assert!(!vectors_ok(0x2004_4000, 0x0800_0101, APP_BASE, APP_LEN));
    assert!(!vectors_ok(0x2004_4000, 0xFFFF_FFFF, APP_BASE, APP_LEN));
}

const IWDG: u32 = 1;
const SOFT: u32 = 4;
const POWER: u32 = 8;
const PIN: u32 = 16;

/// Boot repeatedly with the given reset causes, keeping the counters like the hardware does.
fn run(causes: &[u32], app_crc: Option<u32>, golden_ok: bool) -> Vec<Option<Slot>> {
    let (mut strikes, mut strikes_crc) = (0, 0);
    causes
        .iter()
        .map(|&cause| {
            let d = decide(Input { cause, app_crc, golden_ok, strikes, strikes_crc });
            strikes = d.strikes;
            strikes_crc = d.strikes_crc;
            d.slot
        })
        .collect()
}

#[test]
fn three_crashes_in_a_row_fall_back_to_golden() {
    let got = run(&[POWER, IWDG, SOFT, IWDG, IWDG], Some(0xABCD), true);
    let want = [Slot::App, Slot::App, Slot::App, Slot::Golden, Slot::Golden];
    assert_eq!(got, want.map(Some));
}

#[test]
fn a_power_cycle_gives_the_main_image_another_chance() {
    let got = run(&[POWER, IWDG, IWDG, IWDG, POWER], Some(1), true);
    assert_eq!(got[3], Some(Slot::Golden));
    assert_eq!(got[4], Some(Slot::App));
}

#[test]
fn the_reset_button_alone_never_counts() {
    let got = run(&[PIN; 20], Some(1), true);
    assert!(got.iter().all(|s| *s == Some(Slot::App)));
}

#[test]
fn a_crashing_golden_image_hands_back_to_the_main_one() {
    let mut causes = vec![POWER];
    causes.extend([IWDG; 6]);
    let got = run(&causes, Some(1), true);
    assert_eq!(got[5], Some(Slot::Golden));
    assert_eq!(got[6], Some(Slot::App));
}

#[test]
fn corrupt_images() {
    assert_eq!(run(&[POWER], None, true), [Some(Slot::Golden)]);
    assert_eq!(run(&[POWER], None, false), [None]);
    // With no golden image the main one is all there is, however often it crashes.
    assert!(run(&[IWDG; 10], Some(1), false).iter().all(|s| *s == Some(Slot::App)));
}

#[test]
fn new_firmware_starts_with_a_clean_record() {
    let d = decide(Input { cause: SOFT, app_crc: Some(2), golden_ok: true, strikes: MAX_STRIKES, strikes_crc: 1 });
    assert_eq!(d.slot, Some(Slot::App));
    assert_eq!(d.strikes, 0);
}
