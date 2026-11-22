//! Hold PB4 (SDA_LED) low so the real voltage on the SDA net can be measured with a meter.
//!
//! `led_diag` reads the pin back and sees HIGH while PB4 drives it low. This program drives PB4
//! low as a push-pull output and keeps it there, printing what the pin reads once a second.
//! Measure the right-hand pad of R25 against TP4 (GND) while it runs:
//! - near 0 V: the net does follow PB4, so the MCU read-back (not the net) is what is odd;
//! - near 3.3 V: something other than the MCU holds the net high.
//!
//! PA8 (SCL) and PB5 (RESET) are left alone. Run: `cargo run --release --bin sda_hold`.

#![no_std]
#![no_main]

use defmt::info;
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Flex, Speed};
use embassy_time::Timer;
use {defmt_rtt as _, panic_probe as _};

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let p = embassy_stm32::init(Default::default());
    info!("PB4 held low (push-pull). Measure R25 right pad against TP4.");
    let mut sda = Flex::new(p.PB4);
    sda.set_low();
    sda.set_as_output(Speed::Low);
    sda.set_low();
    loop {
        info!("PB4 driven low; the pad reads {}", if sda.is_low() { "low" } else { "HIGH" });
        Timer::after_secs(1).await;
    }
}
