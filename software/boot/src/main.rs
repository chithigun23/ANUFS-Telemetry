//! Boot loader: check both logger images and start one of them.
//!
//! The rules are in the `tel-boot` crate (and tested there). This file does the
//! hardware: read the reset cause, keep the crash count in the backup registers,
//! start the watchdog and jump. It leaves the clocks at their reset values and
//! never writes flash, so there is nothing here that a bad reset can damage.

#![no_std]
#![no_main]

use cortex_m_rt::{entry, exception, ExceptionFrame};
use stm32_metapac::{iwdg, IWDG, PWR, RCC, TAMP};
use tel_boot::*;

fn bkp_read(n: usize) -> u32 {
    TAMP.bkpr(n).read()
}

fn bkp_write(n: usize, v: u32) {
    TAMP.bkpr(n).write_value(v);
}

/// Start the independent watchdog at about 8 s, so that an image which hangs
/// before it sets up its own watchdog still ends in a reset.
fn start_watchdog() {
    IWDG.kr().write(|w| w.set_key(iwdg::vals::Key::START));
    IWDG.kr().write(|w| w.set_key(iwdg::vals::Key::ENABLE));
    IWDG.pr().write(|w| w.set_pr(iwdg::vals::Pr::DIVIDE_BY64)); // 32 kHz / 64 = 500 Hz
    IWDG.rlr().write(|w| w.set_rl(4000));
    // Bounded: if the update never finishes the default period still applies.
    for _ in 0..1_000_000 {
        if IWDG.sr().read().0 == 0 {
            break;
        }
    }
    IWDG.kr().write(|w| w.set_key(iwdg::vals::Key::RESET));
}

/// The reset cause since the last boot, then cleared so causes do not pile up.
fn reset_cause() -> u32 {
    let s = RCC.rsr().read();
    let cause = u32::from(s.iwdgrstf())
        | (u32::from(s.wwdgrstf()) << 1)
        | (u32::from(s.sftrstf()) << 2)
        | (u32::from(s.borrstf()) << 3)
        | (u32::from(s.pinrstf()) << 4);
    RCC.rsr().modify(|w| w.set_rmvf(true));
    cause
}

/// A slot as bytes, or `None` if reading it has faulted before.
fn check(bad: u32, bit: u32, base: u32, len: u32) -> Option<u32> {
    if bad & bit != 0 {
        return None;
    }
    // Remember which slot is being read, for the NMI handler.
    bkp_write(BKP_BAD, bad | (bit << 8));
    // SAFETY: the slot is a fixed, always mapped region of this chip's flash.
    let slot = unsafe { core::slice::from_raw_parts(base as *const u8, len as usize) };
    let crc = check_slot(slot);
    bkp_write(BKP_BAD, bad);
    let sp = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]);
    let reset = u32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]]);
    crc.filter(|_| vectors_ok(sp, reset, base, len))
}

/// Hand over to the image at `base`.
fn start(base: u32) -> ! {
    // SAFETY: `base` holds a checked vector table; nothing of the boot loader is
    // used after this, and no interrupt is enabled.
    unsafe {
        (*cortex_m::peripheral::SCB::PTR).vtor.write(base);
        cortex_m::asm::dsb();
        cortex_m::asm::isb();
        cortex_m::asm::bootload(base as *const u32)
    }
}

#[entry]
fn main() -> ! {
    start_watchdog();

    // The backup registers keep their contents through every reset.
    RCC.apb3enr().modify(|w| w.set_rtcapben(true));
    let _ = RCC.apb3enr().read();
    PWR.dbpcr().modify(|w| w.set_dbp(true));
    while !PWR.dbpcr().read().dbp() {}

    let cause = reset_cause();
    bkp_write(BKP_CAUSE, CAUSE_VALID | cause);
    // A power cycle forgets which slots faulted.
    let bad = if cause & 8 != 0 { 0 } else { bkp_read(BKP_BAD) & 0xFF };

    let app_crc = check(bad, 1, APP_BASE, APP_LEN);
    let golden_ok = check(bad, 2, GOLDEN_BASE, GOLDEN_LEN).is_some();
    let d = decide(Input {
        cause,
        app_crc,
        golden_ok,
        strikes: bkp_read(BKP_STRIKES),
        strikes_crc: bkp_read(BKP_APP_CRC),
    });
    bkp_write(BKP_STRIKES, d.strikes);
    bkp_write(BKP_APP_CRC, d.strikes_crc);

    match d.slot {
        Some(Slot::App) => start(APP_BASE),
        Some(Slot::Golden) => start(GOLDEN_BASE),
        // Nothing to run. Wait for the watchdog; a probe can reflash meanwhile.
        None => loop {
            cortex_m::asm::nop();
        },
    }
}

/// A flash ECC error raises NMI. If it happened while checking a slot, mark that
/// slot bad and start again.
#[exception]
unsafe fn NonMaskableInt() -> ! {
    let v = bkp_read(BKP_BAD);
    bkp_write(BKP_BAD, (v & 0xFF) | (v >> 8));
    cortex_m::peripheral::SCB::sys_reset()
}

#[exception]
unsafe fn HardFault(_frame: &ExceptionFrame) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}
