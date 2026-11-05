//! Read-only query of the GNSS module U10.
//!
//! Sends a few `$PQTM` query commands to U10 over UART4 and prints every `$PQTM`
//! and `$PAIR` sentence that comes back, plus the first raw `$PQTMTAR` sentences,
//! to find out why the dual-antenna heading is empty. Nothing is written to the
//! module's settings. Run:
//! `cargo run --release --bin gnss_query` (probe on J12, board powered).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::mode::Async;
use embassy_stm32::usart::{RingBufferedUartRx, UartTx};
use embassy_stm32::{bind_interrupts, peripherals, usart};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use static_cell::StaticCell;
use tel_nmea::LineAssembler;
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    UART4 => usart::InterruptHandler<peripherals::UART4>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

/// Queries only: none of these change a setting.
const QUERIES: [&str; 4] = [
    "PAIR865,0,0",
    "PAIR865,0,1",
    "PQTMCFGRCVRMODE,R",
    "PQTMVERNO",
];

/// Print `$PQTM` and `$PAIR` sentences, and the first few raw `$PQTMTAR`.
async fn listen_print(ring: &mut RingBufferedUartRx<'static>, window: Duration, tars: &mut u32) {
    let end = Instant::now() + window;
    let mut asm = LineAssembler::new();
    let mut buf = [0_u8; 128];
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, ring.read(&mut buf)).await {
            Ok(Ok(n)) => {
                for &byte in buf.get(..n).unwrap_or(&[]) {
                    if let Some(Ok(sentence)) = asm.push(byte) {
                        let addr = sentence.address();
                        if addr == b"PQTMTAR" {
                            if *tars < 3 {
                                *tars += 1;
                                info!("<- {=[u8]:a}", sentence.payload());
                            }
                        } else if addr.starts_with(b"PQTM") || addr.starts_with(b"PAIR") {
                            info!("<- {=[u8]:a}", sentence.payload());
                        }
                    }
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
    }
}

/// Send `$body*CS<CR><LF>`.
async fn send_raw(tx: &mut UartTx<'static, Async>, body: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = [0_u8; 96];
    let mut len = 0_usize;
    let mut sum = 0_u8;
    let put = |b: u8, out: &mut [u8; 96], len: &mut usize| {
        if let Some(slot) = out.get_mut(*len) {
            *slot = b;
            *len += 1;
        }
    };
    put(b'$', &mut out, &mut len);
    for &b in body.as_bytes() {
        sum ^= b;
        put(b, &mut out, &mut len);
    }
    put(b'*', &mut out, &mut len);
    put(HEX.get(usize::from(sum >> 4)).copied().unwrap_or(b'0'), &mut out, &mut len);
    put(HEX.get(usize::from(sum & 15)).copied().unwrap_or(b'0'), &mut out, &mut len);
    put(b'\r', &mut out, &mut len);
    put(b'\n', &mut out, &mut len);
    let _ = tx.write(out.get(..len).unwrap_or(&[])).await;
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    // Time to attach the log reader after a flash done with another tool.
    Timer::after_secs(6).await;
    info!("ANUFS telemetry GNSS query (read-only)");

    let mut cfg = usart::Config::default();
    cfg.baudrate = 460_800;
    let Ok(uart) = usart::Uart::new(p.UART4, p.PA1, p.PA0, p.GPDMA1_CH0, p.GPDMA1_CH1, Irqs, cfg) else {
        warn!("UART4 configuration rejected");
        return;
    };
    let (mut utx, urx) = uart.split();
    static RING: StaticCell<[u8; 4096]> = StaticCell::new();
    let mut ring = urx.into_ring_buffered(RING.init([0; 4096]));
    ring.start_uart();

    let mut tars = 0_u32;
    listen_print(&mut ring, Duration::from_millis(1500), &mut tars).await;
    for q in QUERIES {
        info!("-> ${}", q);
        send_raw(&mut utx, q).await;
        listen_print(&mut ring, Duration::from_millis(1500), &mut tars).await;
    }
    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
