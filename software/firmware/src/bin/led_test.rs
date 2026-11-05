//! Status LED pattern test.
//!
//! Drives the five bi-colour LEDs through a repeating red and green show so a
//! person can see at a glance that both TLC59108 drivers, all ten cathode
//! channels and the +5V LED rail work. Nothing else on the board is touched.
//!
//! Patterns, repeated forever:
//! 1. Scanner: a red head sweeps along the five LEDs over a faint green glow.
//! 2. Wave: red and green cross-fade, with a phase offset per LED so the
//!    colour appears to travel along the row.
//! 3. Flash: even and odd LEDs swap between red and green.
//!
//! Each die is driven on its own PWM channel, so the colours are real mixes and
//! not only on/off. Brightness is capped at `LED_LEVEL` from `board.rs`.
//!
//! Which driver pin is red is the unverified `RED_BANK` constant in `board.rs`.
//! If red and green look swapped on the board, flip it and rebuild.
//!
//! Run: `cargo run --release --bin led_test` (probe on J12, board powered).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse, LED_LEVEL, RED_BANK};
use defmt::{info, warn, Debug2Format};
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::i2c;
use embassy_stm32::mode::Blocking;
use embassy_stm32::time::khz;
use embassy_time::{Delay, Timer};
use tel_tlc59108::leds::{Bank, LED_COUNT};
use tel_tlc59108::{Output as Drive, Tlc59108};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

/// Time between animation frames.
const FRAME_MS: u64 = 12;

/// The two driver chips with the colour assignment applied.
struct Strip {
    bus: i2c::I2c<'static, Blocking, i2c::Master>,
    red: Tlc59108,
    green: Tlc59108,
    errors: u32,
}

fn clamp8(v: i32) -> u8 {
    u8::try_from(v.clamp(0, 255)).unwrap_or(255)
}

/// Scale a 0..=255 request down to the configured brightness ceiling.
fn scale(v: u8) -> u8 {
    let s = u16::from(v).saturating_mul(u16::from(LED_LEVEL)) / 255;
    u8::try_from(s).unwrap_or(LED_LEVEL)
}

fn drive(v: u8) -> Drive {
    match scale(v) {
        0 => Drive::Off,
        l => Drive::Pwm(l),
    }
}

impl Strip {
    /// Set both dies of one LED in the shadow (0..=255 each).
    fn set(&mut self, led: usize, red: u8, green: u8) {
        let _ = self.red.set(led, drive(red));
        let _ = self.green.set(led, drive(green));
    }

    /// Send the shadow to both chips, counting failures instead of stopping.
    fn show(&mut self) {
        if self.red.flush(&mut self.bus).is_err() {
            self.errors = self.errors.saturating_add(1);
        }
        if self.green.flush(&mut self.bus).is_err() {
            self.errors = self.errors.saturating_add(1);
        }
    }
}

/// Triangle wave: 0 at 0, 254 at 127 and 128, back to 0 at 255.
fn triangle(x: u32) -> u8 {
    let x = x & 0xFF;
    let v = if x < 128 { x.saturating_mul(2) } else { 255_u32.saturating_sub(x).saturating_mul(2) };
    u8::try_from(v).unwrap_or(254)
}

/// A red head sweeps back and forth over a dim green background.
async fn scanner(s: &mut Strip, sweeps: u32) {
    // Head position in 1/16 LED steps: 0..=64 forward, then back.
    for _ in 0..sweeps {
        for step in (0..=64_i32).chain((0..64_i32).rev()) {
            for led in 0..LED_COUNT {
                let centre = i32::try_from(led).unwrap_or(0).saturating_mul(16);
                let dist = centre.saturating_sub(step).abs();
                let head = 255_i32.saturating_sub(dist.saturating_mul(10)).max(0);
                let glow = 255_i32.saturating_sub(head) / 5;
                s.set(led, clamp8(head), clamp8(glow));
            }
            s.show();
            Timer::after_millis(FRAME_MS).await;
        }
    }
}

/// Red and green cross-fade, offset per LED so the colour travels along the row.
async fn wave(s: &mut Strip, frames: u32) {
    for t in 0..frames {
        for led in 0..LED_COUNT {
            let offset = u32::try_from(led).unwrap_or(0).saturating_mul(51);
            let red = triangle(t.wrapping_mul(3).wrapping_add(offset));
            s.set(led, red, 255_u8.saturating_sub(red));
        }
        s.show();
        Timer::after_millis(FRAME_MS).await;
    }
}

/// Even and odd LEDs swap between full red and full green.
async fn flash(s: &mut Strip, rounds: u32) {
    for round in 0..rounds {
        for led in 0..LED_COUNT {
            let red_on = (led % 2 == 0) == (round % 2 == 0);
            if red_on {
                s.set(led, 255, 0);
            } else {
                s.set(led, 0, 255);
            }
        }
        s.show();
        Timer::after_millis(150).await;
    }
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    info!("ANUFS telemetry LED pattern test");
    if !hse_ok {
        warn!("24 MHz crystal did not start; running from the internal oscillator");
    }

    // Both drivers share one reset line: release it by driving it high.
    let mut reset = Output::new(p.PB5, Level::Low, Speed::Low);
    Timer::after_millis(2).await;
    reset.set_high();
    Timer::after_millis(60).await;

    let mut cfg = i2c::Config::default();
    cfg.frequency = khz(100);
    let bus = i2c::I2c::new_blocking(p.I2C3, p.PA8, p.PB4, cfg);

    // U8 (0x40) is bank Pin1, U9 (0x41) is bank Pin3.
    let (red, green) = match RED_BANK {
        Bank::Pin1 => (Tlc59108::from_pins_masked(0), Tlc59108::from_pins_masked(1)),
        Bank::Pin3 => (Tlc59108::from_pins_masked(1), Tlc59108::from_pins_masked(0)),
    };
    let mut strip = Strip { bus, red, green, errors: 0 };

    let mut delay = Delay;
    match strip.red.init(&mut strip.bus, &mut delay) {
        Ok(()) => info!("red driver (0x{:02x}) initialised", strip.red.address()),
        Err(e) => warn!("red driver (0x{:02x}) init failed: {}", strip.red.address(), Debug2Format(&e)),
    }
    match strip.green.init(&mut strip.bus, &mut delay) {
        Ok(()) => info!("green driver (0x{:02x}) initialised", strip.green.address()),
        Err(e) => warn!("green driver (0x{:02x}) init failed: {}", strip.green.address(), Debug2Format(&e)),
    }

    let mut cycle = 0_u32;
    loop {
        info!("pattern: scanner");
        scanner(&mut strip, 3).await;
        info!("pattern: wave");
        wave(&mut strip, 330).await;
        info!("pattern: flash");
        flash(&mut strip, 10).await;

        cycle = cycle.wrapping_add(1);
        let red_ok = strip.red.verify(&mut strip.bus);
        let green_ok = strip.green.verify(&mut strip.bus);
        // The shadow equals the last frame sent, so a mismatch means a driver
        // lost its state (brown-out or reset) or the bus is failing.
        info!(
            "cycle {}: i2c errors so far {}, readback red {}, green {}",
            cycle,
            strip.errors,
            red_ok.is_ok(),
            green_ok.is_ok()
        );
    }
}
