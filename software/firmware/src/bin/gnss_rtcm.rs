//! Does the GNSS module U10 output raw RTCM3 observations next to its NMEA?
//!
//! PPK needs raw carrier-phase observations. This listens on UART4 for three
//! windows and decodes RTCM3 frames (preamble 0xD3, CRC-24Q checked) mixed in
//! with the NMEA, counting frames per message type:
//! 1. baseline, nothing changed,
//! 2. after `$PAIR432,1` (RTCM3 MSM7 observations),
//! 3. after `$PAIR436,1` (reported on the Quectel forum to add ephemeris).
//!
//! The commands are not saved, so a power cycle of the modules undoes them. The
//! receiver mode is not touched. Run:
//! `cargo run --release --bin gnss_rtcm` (probe on J12, antennas connected).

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

/// RTCM3 CRC-24Q (polynomial 0x1864CFB, initial value 0).
fn crc24q(data: &[u8]) -> u32 {
    let mut crc = 0_u32;
    for &b in data {
        crc ^= u32::from(b) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100_0000 != 0 {
                crc ^= 0x186_4CFB;
            }
        }
    }
    crc & 0xFF_FFFF
}

/// What one listening window saw.
struct Window {
    bytes: u32,
    nmea_ok: u32,
    nmea_bad: u32,
    good: u32,
    bad: u32,
    types: [(u16, u32); 14],
    ntypes: usize,
    active: bool,
    buf: [u8; 1040],
    got: usize,
    total: usize,
}

impl Window {
    fn new() -> Self {
        Self {
            bytes: 0,
            nmea_ok: 0,
            nmea_bad: 0,
            good: 0,
            bad: 0,
            types: [(0, 0); 14],
            ntypes: 0,
            active: false,
            buf: [0; 1040],
            got: 0,
            total: 0,
        }
    }

    fn note_type(&mut self, t: u16) {
        for e in self.types.iter_mut().take(self.ntypes) {
            if e.0 == t {
                e.1 += 1;
                return;
            }
        }
        if let Some(slot) = self.types.get_mut(self.ntypes) {
            *slot = (t, 1);
            self.ntypes += 1;
        }
    }

    /// Returns true if the byte belongs to an RTCM frame (NMEA is ASCII, so 0xD3 never starts NMEA).
    fn feed_rtcm(&mut self, b: u8) -> bool {
        if !self.active {
            if b != 0xD3 {
                return false;
            }
            self.active = true;
            self.got = 0;
            self.total = 0;
        }
        if let Some(s) = self.buf.get_mut(self.got) {
            *s = b;
        }
        self.got += 1;
        if self.got == 3 {
            let hi = usize::from(self.buf.get(1).copied().unwrap_or(0) & 3);
            let len = (hi << 8) | usize::from(self.buf.get(2).copied().unwrap_or(0));
            if len == 0 || len + 6 > self.buf.len() {
                self.bad += 1;
                self.active = false;
                return true;
            }
            self.total = len + 6;
        }
        if self.total != 0 && self.got == self.total {
            let body = self.buf.get(..self.total - 3).unwrap_or(&[]);
            let crc = crc24q(body);
            let tail = self.buf.get(self.total - 3..self.total).unwrap_or(&[]);
            let want = tail.iter().fold(0_u32, |a, &x| (a << 8) | u32::from(x));
            if crc == want {
                self.good += 1;
                let b3 = u16::from(self.buf.get(3).copied().unwrap_or(0));
                let b4 = u16::from(self.buf.get(4).copied().unwrap_or(0));
                self.note_type((b3 << 4) | (b4 >> 4));
            } else {
                self.bad += 1;
            }
            self.active = false;
        }
        true
    }
}

async fn listen(ring: &mut RingBufferedUartRx<'static>, secs: u64, w: &mut Window) {
    let end = Instant::now() + Duration::from_secs(secs);
    let mut asm = LineAssembler::new();
    let mut buf = [0_u8; 128];
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, ring.read(&mut buf)).await {
            Ok(Ok(n)) => {
                w.bytes = w.bytes.saturating_add(u32::try_from(n).unwrap_or(0));
                for &b in buf.get(..n).unwrap_or(&[]) {
                    if w.feed_rtcm(b) {
                        continue;
                    }
                    match asm.push(b) {
                        Some(Ok(s)) => {
                            w.nmea_ok += 1;
                            if s.address().starts_with(b"PAIR") {
                                info!("<- {=[u8]:a}", s.payload());
                            }
                        }
                        Some(Err(_)) => w.nmea_bad += 1,
                        None => {}
                    }
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
    }
}

fn report(label: &str, secs: u32, w: &Window) {
    info!(
        "{} ({} s): {} bytes, NMEA {} ok {} bad, RTCM frames {} good {} bad CRC",
        label, secs, w.bytes, w.nmea_ok, w.nmea_bad, w.good, w.bad
    );
    for (t, c) in w.types.iter().take(w.ntypes) {
        info!("   RTCM message type {}: {} frames", t, c);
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
    info!("ANUFS telemetry GNSS RTCM test");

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

    let mut w = Window::new();
    listen(&mut ring, 3, &mut w).await;
    report("baseline", 3, &w);

    info!("-> $PAIR432,1 (MSM7 observations, not saved)");
    send_raw(&mut utx, "PAIR432,1").await;
    let mut w = Window::new();
    listen(&mut ring, 8, &mut w).await;
    report("after PAIR432,1", 8, &w);

    info!("-> $PAIR436,1 (ephemeris, not saved)");
    send_raw(&mut utx, "PAIR436,1").await;
    let mut w = Window::new();
    listen(&mut ring, 8, &mut w).await;
    report("after PAIR436,1", 8, &w);

    info!("done; power-cycle the GNSS modules to undo the unsaved settings");
    loop {
        Timer::after_secs(1).await;
    }
}
