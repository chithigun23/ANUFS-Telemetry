//! LED driver bus diagnostic.
//!
//! Finds out why the TLC59108 drivers do not answer on I2C3 without using the
//! I2C peripheral at all. It reads the raw levels of SCL (PA8), SDA (PB4) and
//! RESET (PB5) and then scans every 7-bit address with a bit-banged I2C master.
//! Nothing else on the board is touched.
//!
//! Reading the result:
//! - SCL or SDA low with RESET low or high: a short, a missing 3.3 V, or a part
//!   holding the line. Check R24/R25 and the U8/U9 pins 17 to 20 for bridges.
//! - SCL and SDA high only with the internal pull-ups on: R24/R25 are missing
//!   or open.
//! - Lines idle high but no ACK at 0x40/0x41: the drivers are not powered, are
//!   held in reset, or their SCL/SDA pins are not soldered.
//! - ACK at 0x40/0x41 here but not from `led_test`: the I2C peripheral setup is
//!   at fault, not the board.
//!
//! Run: `cargo run --release --bin led_diag` (probe on J12, board powered).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Flex, Level, Pull, Speed};
use embassy_time::{block_for, Duration, Timer};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

/// Half a bit time: about 50 kHz, well inside what the drivers accept.
const HALF: Duration = Duration::from_micros(10);

struct Bus<'d> {
    scl: Flex<'d>,
    sda: Flex<'d>,
}

impl Bus<'_> {
    /// Open-drain outputs that can also be read back, with the chosen pull.
    fn open_drain(&mut self, pull: Pull) {
        self.scl.set_high();
        self.sda.set_high();
        self.scl.set_as_input_output_pull(Speed::Low, pull);
        self.sda.set_as_input_output_pull(Speed::Low, pull);
        self.scl.set_high();
        self.sda.set_high();
        block_for(HALF);
    }

    fn start(&mut self) {
        self.sda.set_high();
        self.scl.set_high();
        block_for(HALF);
        self.sda.set_low();
        block_for(HALF);
        self.scl.set_low();
        block_for(HALF);
    }

    fn stop(&mut self) {
        self.sda.set_low();
        block_for(HALF);
        self.scl.set_high();
        block_for(HALF);
        self.sda.set_high();
        block_for(HALF);
    }

    /// Clock one byte out and return whether the slave pulled SDA low for ACK.
    fn write_byte(&mut self, byte: u8) -> bool {
        for bit in (0..8).rev() {
            self.sda.set_level(if (byte >> bit) & 1 == 1 { Level::High } else { Level::Low });
            block_for(HALF);
            self.scl.set_high();
            block_for(HALF);
            self.scl.set_low();
            block_for(HALF);
        }
        self.sda.set_high();
        block_for(HALF);
        self.scl.set_high();
        block_for(HALF);
        let ack = self.sda.is_low();
        self.scl.set_low();
        block_for(HALF);
        ack
    }

    fn release(&mut self) {
        self.scl.set_high();
        self.sda.set_high();
        block_for(HALF);
    }

    /// Nine clocks with SDA released, to free a slave that stopped mid-byte.
    fn clear(&mut self) {
        for _ in 0..9 {
            self.scl.set_low();
            block_for(HALF);
            self.scl.set_high();
            block_for(HALF);
        }
        self.stop();
    }

    /// Every address that ACKs a write, as a bitmap over 0x00..=0x7F.
    fn scan(&mut self) -> [bool; 128] {
        let mut found = [false; 128];
        for addr in 0x08_u8..=0x77 {
            self.start();
            let ack = self.write_byte(addr << 1);
            self.stop();
            if let Some(slot) = found.get_mut(usize::from(addr)) {
                *slot = ack;
            }
            block_for(HALF);
        }
        found
    }

    fn levels(&self) -> (bool, bool) {
        (self.scl.is_high(), self.sda.is_high())
    }
}

fn report(label: &str, bus: &Bus<'_>) {
    let (scl, sda) = bus.levels();
    info!("{}: SCL {} SDA {}", label, if scl { "high" } else { "LOW" }, if sda { "high" } else { "LOW" });
}

fn report_scan(label: &str, found: &[bool; 128]) {
    let mut n = 0_u32;
    for (addr, hit) in found.iter().enumerate() {
        if *hit {
            n = n.saturating_add(1);
            info!("{}: ACK at {=u8:#04x}", label, u8::try_from(addr).unwrap_or(0));
        }
    }
    if n == 0 {
        warn!("{}: no device answered", label);
    }
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    info!("ANUFS telemetry LED bus diagnostic");

    let mut bus = Bus { scl: Flex::new(p.PA8), sda: Flex::new(p.PB4) };
    let mut reset = Flex::new(p.PB5);
    reset.set_low();
    reset.set_as_output(Speed::Low);
    Timer::after_millis(5).await;

    // Phase 0: each pin must be able to move its own net, or it is shorted.
    info!("RESET driven low reads {}", if reset.is_low() { "low (ok)" } else { "HIGH (net shorted high?)" });
    bus.open_drain(Pull::None);
    bus.scl.set_low();
    bus.sda.set_low();
    block_for(HALF);
    let (scl, sda) = bus.levels();
    info!("SCL driven low reads {}, SDA driven low reads {}", if scl { "HIGH (short?)" } else { "low (ok)" }, if sda { "HIGH (short?)" } else { "low (ok)" });
    // Same test with PB4 as a push-pull output, in case open-drain is the problem.
    bus.sda.set_low();
    bus.sda.set_as_output(Speed::Low);
    bus.sda.set_low();
    block_for(HALF);
    info!("PB4 push-pull low reads {}", if bus.sda.is_low() { "low (ok)" } else { "HIGH (PB4 does not reach the SDA net)" });
    bus.sda.set_high();
    block_for(HALF);
    info!("PB4 push-pull high reads {}", if bus.sda.is_high() { "high" } else { "LOW" });
    bus.open_drain(Pull::None);
    bus.release();
    reset.set_high();
    Timer::after_millis(1).await;
    info!("RESET driven high reads {}", if reset.is_high() { "high (ok)" } else { "LOW (net shorted low?)" });
    reset.set_low();
    Timer::after_millis(5).await;

    // Phase A: drivers held in reset, so only the pull-ups and board wiring show.
    for (name, pull) in [("reset low, no pull", Pull::None), ("reset low, internal up", Pull::Up), ("reset low, internal down", Pull::Down)] {
        bus.scl.set_as_input(pull);
        bus.sda.set_as_input(pull);
        Timer::after_millis(2).await;
        report(name, &bus);
    }

    // Phase B: release the drivers and scan with only the board's own pull-ups.
    reset.set_high();
    Timer::after_millis(60).await;
    info!("RESET (PB5) released; scanning with external pull-ups only");
    bus.open_drain(Pull::None);
    report("idle, no internal pull", &bus);
    let (scl, sda) = bus.levels();
    if scl && !sda {
        warn!("SDA held low at idle; sending 9 clocks to free it");
        bus.clear();
        report("after bus clear", &bus);
    }
    let found = bus.scan();
    report_scan("external pull-ups", &found);

    // Phase C: same scan with the internal pull-ups added, to expose missing R24/R25.
    bus.open_drain(Pull::Up);
    report("idle, internal up", &bus);
    let found = bus.scan();
    report_scan("with internal pull-ups", &found);

    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
