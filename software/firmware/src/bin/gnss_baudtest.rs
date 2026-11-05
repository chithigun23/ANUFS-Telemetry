//! Does the ring-buffered UART keep receiving after the baud rate is changed away and back?
//!
//! The logger switches the GNSS UART between rates while it finds and configures
//! the module (`find_baud`, `configure_module` in `main.rs`). In an earlier test, going
//! back to 460800 after another rate received nothing. This reproduces that on the
//! real module (U10 on UART4, which streams NMEA at 460800) and tries the possible fixes
//! one at a time, counting the bytes received in each step:
//!
//! A. 460800, untouched                      (expect plenty of bytes)
//! B. 115200                                 (garbage or errors, the module is at 460800)
//! C. back to 460800 with `set_baudrate`     (the suspect step)
//! D. C plus `start_uart()`
//! E. C plus `set_config()`                  (full reconfigure)
//!
//! Run: `cargo run --release --bin gnss_baudtest` (probe on J12, board powered).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::usart::{self, RingBufferedUartRx};
use embassy_stm32::{bind_interrupts, peripherals};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use static_cell::StaticCell;
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    UART4 => usart::InterruptHandler<peripherals::UART4>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

/// Bytes that start with `$` (NMEA) and total bytes read in `secs`, plus UART errors.
async fn count(ring: &mut RingBufferedUartRx<'static>, secs: u64) -> (u32, u32, u32) {
    let (mut bytes, mut dollars, mut errs) = (0_u32, 0_u32, 0_u32);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut buf = [0_u8; 128];
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, ring.read(&mut buf)).await {
            Ok(Ok(n)) => {
                bytes = bytes.saturating_add(u32::try_from(n).unwrap_or(0));
                for &b in buf.get(..n).unwrap_or(&[]) {
                    if b == b'$' {
                        dollars += 1;
                    }
                }
            }
            Ok(Err(_)) => errs += 1,
            Err(_) => break,
        }
    }
    (bytes, dollars, errs)
}

fn show(step: &str, r: (u32, u32, u32)) {
    info!("{}: {} bytes, {} sentence starts, {} uart errors", step, r.0, r.1, r.2);
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    // Time to attach the log reader after a flash done with another tool.
    Timer::after_secs(6).await;
    info!("ANUFS telemetry ring-buffer baud change test (UART4, U10)");

    let mut cfg = usart::Config::default();
    cfg.baudrate = 460_800;
    let Ok(uart) = usart::Uart::new(p.UART4, p.PA1, p.PA0, p.GPDMA1_CH0, p.GPDMA1_CH1, Irqs, cfg) else {
        warn!("UART4 configuration rejected");
        return;
    };
    let (_utx, urx) = uart.split();
    static RING: StaticCell<[u8; 4096]> = StaticCell::new();
    let mut ring = urx.into_ring_buffered(RING.init([0; 4096]));
    ring.start_uart();

    show("A  460800 untouched            ", count(&mut ring, 2).await);

    let _ = ring.set_baudrate(115_200);
    show("B  115200                      ", count(&mut ring, 1).await);

    // Every step runs, so the numbers can be compared with step A (the full rate).
    let _ = ring.set_baudrate(460_800);
    show("C  back to 460800              ", count(&mut ring, 2).await);

    // Control: change nothing, so any recovery here is the receiver recovering on its own.
    show("D  nothing changed (1)         ", count(&mut ring, 2).await);
    show("D2 nothing changed (2)         ", count(&mut ring, 2).await);
    show("D3 nothing changed (3)         ", count(&mut ring, 2).await);

    let mut cfg = usart::Config::default();
    cfg.baudrate = 460_800;
    let r = ring.set_config(&cfg);
    info!("set_config returned ok: {}", r.is_ok());
    show("E  + set_config()              ", count(&mut ring, 2).await);

    // Control: nothing changed since E, does the rate keep recovering on its own?
    show("F  control, nothing changed    ", count(&mut ring, 2).await);
    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
