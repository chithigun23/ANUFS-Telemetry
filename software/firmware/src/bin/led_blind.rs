//! Last-resort LED test for a damaged SDA connection: write the TLC59108 registers "blind".
//!
//! SDA (PB4) is driven push-pull at a very slow clock, so a poor (high resistance) joint to the
//! drivers may still get the bits through. ACKs are only reported, never required. SDA is released
//! during each ACK bit so a driver can pull it low without contention.
//!
//! Pattern, repeating: after a 5 s dark gap, LED1 to LED5 light one at a time on U8; after a 3 s
//! gap, the same on U9. Brightness is `LED_LEVEL` PWM at the default current (about 10 mA peak).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse, LED_LEVEL};
use defmt::info;
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Flex, Level, Output, Pull, Speed};
use embassy_time::{block_for, Duration, Timer};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

/// Half a bit: 500 us, about 1 kHz.
const HALF: Duration = Duration::from_micros(500);

struct Bus<'d> {
    scl: Flex<'d>,
    sda: Flex<'d>,
}

impl Bus<'_> {
    fn drive(&mut self, high: bool) {
        self.sda.set_level(if high { Level::High } else { Level::Low });
        self.sda.set_as_output(Speed::Low);
    }

    fn clock(&mut self) {
        block_for(HALF);
        self.scl.set_high();
        block_for(HALF);
        self.scl.set_low();
        block_for(HALF);
    }

    /// One write transaction. Returns how many bytes were acknowledged.
    fn write(&mut self, bytes: &[u8]) -> u32 {
        let mut acks = 0;
        self.drive(true);
        self.scl.set_high();
        block_for(HALF);
        self.drive(false); // START
        block_for(HALF);
        self.scl.set_low();
        block_for(HALF);
        for &byte in bytes {
            for bit in (0..8).rev() {
                self.drive((byte >> bit) & 1 == 1);
                self.clock();
            }
            self.sda.set_as_input(Pull::Up);
            block_for(HALF);
            self.scl.set_high();
            block_for(HALF);
            if self.sda.is_low() {
                acks += 1;
            }
            self.scl.set_low();
            block_for(HALF);
        }
        self.drive(false);
        block_for(HALF);
        self.scl.set_high();
        block_for(HALF);
        self.drive(true); // STOP
        block_for(HALF);
        acks
    }

    /// Wake one driver and set every channel's PWM duty to `level`.
    fn prepare(&mut self, addr: u8, level: u8) -> u32 {
        let l = level;
        // MODE1 = 0 (oscillator on), then PWM0..PWM7 with auto-increment.
        self.write(&[addr << 1, 0x00, 0x00]) + self.write(&[addr << 1, 0x80 | 0x02, l, l, l, l, l, l, l, l])
    }

    /// Light one channel (in PWM mode) on one driver, or none.
    fn only(&mut self, addr: u8, channel: Option<u8>) -> u32 {
        let mut out = [0_u8; 2];
        if let Some(c) = channel {
            out[usize::from(c / 4)] = 0b10 << (2 * (c % 4));
        }
        self.write(&[addr << 1, 0x80 | 0x0C, out[0], out[1]])
    }
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let p = embassy_stm32::init(clock_config(probe_hse()));
    let mut scl = Flex::new(p.PA8);
    scl.set_high();
    scl.set_as_input_output(Speed::Low); // open drain, R24 pulls it up
    let mut bus = Bus { scl, sda: Flex::new(p.PB4) };

    let mut reset = Output::new(p.PB5, Level::Low, Speed::Low);
    Timer::after_millis(10).await;
    reset.set_high();
    Timer::after_millis(10).await;

    info!("one LED at a time: LED1..LED5 on U8 (0x40), pause, then LED1..LED5 on U9 (0x41)");
    // Control: nothing sits at 0x23 or 0x65, so a real bus acknowledges none of these.
    info!("control, empty addresses: {} {} bytes acknowledged (expect 0 of 3 each)", bus.write(&[0x23 << 1, 0, 0]), bus.write(&[0x65 << 1, 0, 0]));
    let a = bus.prepare(0x40, LED_LEVEL) + bus.only(0x40, None);
    let b = bus.prepare(0x41, LED_LEVEL) + bus.only(0x41, None);
    info!("real addresses: U8 {} U9 {} of 17 bytes acknowledged", a, b);
    loop {
        for addr in [0x40_u8, 0x41] {
            Timer::after_secs(3).await; // all dark: the long gap before U8 marks the start
            if addr == 0x40 {
                Timer::after_secs(2).await;
            }
            for channel in 0..5_u8 {
                bus.only(addr, Some(channel));
                Timer::after_millis(1500).await;
            }
            bus.only(addr, None);
        }
    }
}
