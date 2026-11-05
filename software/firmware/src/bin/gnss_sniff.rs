//! Sniff the U10 to U13 correction link with one jumper wire.
//!
//! U10 sends its corrections to U13 on the `CORRECTION` net (U10 pin 18, the
//! moving base's UART2 transmit) at about 921600 baud. That stream should carry
//! RTCM3 observations, which is what PPK needs, and it shows whether U10 is
//! talking to U13 at all.
//!
//! The MCU has no UART receive pin that is both free and reachable, so this
//! uses LPUART1 in single-wire half-duplex on PC3, which is only ever a
//! receiver here. PC3 is the net `SW_D`, which goes to pin 1 of SW1 and nowhere
//! else. Wire it like this, with the board powered and nothing driving PC3:
//!
//!     CORRECTION (U10 pin 18, or any via or pad on that net) -> 1 kohm -> SW1 pin 1 (PC3)
//!
//! The signal is 2.8 V logic, which this pin reads as high. Never connect the
//! wire to anything that drives 5 V. Nothing is ever transmitted.
//!
//! It decodes RTCM3 frames (CRC-24Q checked), counts them per message type every
//! 10 s for a minute, and shows the first bytes seen so a wrong baud rate is
//! obvious. Run: `cargo run --release --bin gnss_sniff`.
//!
//! It also parses the proprietary frames actually seen on this link (preamble
//! 0xFB 0x53, id u16, length u16, payload, 2-byte check) and lists them by id and
//! length, because the link does not carry plain RTCM3.
//!
//! NOTE (2026-11-03): a patch wire is currently soldered from the CORRECTION net
//! to SW1 pin 1 (PC3) for this program. Remove it when the sniffing is finished
//! and before running `bringup` (its button check reads PC3). Planned next use:
//! move the free end to the HEADING net (U13 pin 20 / U10 pin 19) to see whether
//! U13 replies. See `BENCH-NOTES.md` in this crate for the findings and the to-do list.

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::usart::{self, HalfDuplexReadback, RingBufferedUartRx};
use embassy_stm32::{bind_interrupts, peripherals};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use static_cell::StaticCell;
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    LPUART1 => usart::InterruptHandler<peripherals::LPUART1>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

/// Baud rate of the base to rover link after the base has configured it.
const BAUD: u32 = 921_600;
const WINDOWS: u32 = 6;
const WINDOW_SECS: u64 = 10;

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

/// What the link carries. Between frames the parser looks for either of two
/// preambles: 0xFB 0x53 (a proprietary frame seen on the real link: id u16,
/// length u16, payload, 2-byte check) or 0xD3 (RTCM3). Anything else is stray.
struct Window {
    bytes: u32,
    /// Proprietary frames: (id, length, count).
    ids: [(u16, u16, u32); 16],
    nids: usize,
    frames: u32,
    /// RTCM3 frames with a good and a bad CRC, per message type for the good ones.
    good: u32,
    bad: u32,
    types: [(u16, u32); 16],
    ntypes: usize,
    /// Bytes outside any frame, and how often each value occurred.
    stray: u32,
    stray_hist: [u32; 256],
    first: [u8; 96],
    nfirst: usize,
    mode: u8,
    hdr: [u8; 6],
    hn: usize,
    remaining: usize,
    cur: (u16, u16),
    buf: [u8; 1040],
    got: usize,
    total: usize,
}

impl Window {
    fn new() -> Self {
        Self {
            bytes: 0,
            ids: [(0, 0, 0); 16],
            nids: 0,
            frames: 0,
            good: 0,
            bad: 0,
            types: [(0, 0); 16],
            ntypes: 0,
            stray: 0,
            stray_hist: [0; 256],
            first: [0; 96],
            nfirst: 0,
            mode: 0,
            hdr: [0; 6],
            hn: 0,
            remaining: 0,
            cur: (0, 0),
            buf: [0; 1040],
            got: 0,
            total: 0,
        }
    }

    fn note_id(&mut self, id: u16, len: u16) {
        for e in self.ids.iter_mut().take(self.nids) {
            if e.0 == id && e.1 == len {
                e.2 += 1;
                return;
            }
        }
        if let Some(slot) = self.ids.get_mut(self.nids) {
            *slot = (id, len, 1);
            self.nids += 1;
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

    fn stray_byte(&mut self, b: u8) {
        self.stray = self.stray.saturating_add(1);
        if let Some(c) = self.stray_hist.get_mut(usize::from(b)) {
            *c = c.saturating_add(1);
        }
    }

    fn feed(&mut self, b: u8) {
        self.bytes = self.bytes.saturating_add(1);
        if let Some(slot) = self.first.get_mut(self.nfirst) {
            *slot = b;
            self.nfirst += 1;
        }
        match self.mode {
            // Between frames.
            0 => match b {
                0xFB => {
                    self.hdr = [0; 6];
                    self.hdr[0] = b;
                    self.hn = 1;
                    self.mode = 1;
                }
                0xD3 => {
                    self.got = 0;
                    self.total = 0;
                    self.mode = 3;
                    self.feed_rtcm(b);
                }
                _ => self.stray_byte(b),
            },
            // Proprietary header: preamble, id, length.
            1 => {
                if let Some(s) = self.hdr.get_mut(self.hn) {
                    *s = b;
                }
                self.hn += 1;
                if self.hn == 2 && b != 0x53 {
                    self.stray_byte(0xFB);
                    self.stray_byte(b);
                    self.mode = 0;
                } else if self.hn == 6 {
                    let id = u16::from_le_bytes([self.hdr[2], self.hdr[3]]);
                    let len = u16::from_le_bytes([self.hdr[4], self.hdr[5]]);
                    if len > 1000 {
                        self.stray = self.stray.saturating_add(6);
                        self.mode = 0;
                    } else {
                        self.cur = (id, len);
                        self.remaining = usize::from(len) + 2;
                        self.mode = 2;
                    }
                }
            }
            // Proprietary payload and 2-byte check.
            2 => {
                self.remaining = self.remaining.saturating_sub(1);
                if self.remaining == 0 {
                    self.frames += 1;
                    let (id, len) = self.cur;
                    self.note_id(id, len);
                    self.mode = 0;
                }
            }
            _ => self.feed_rtcm(b),
        }
    }

    fn feed_rtcm(&mut self, b: u8) {
        if let Some(s) = self.buf.get_mut(self.got) {
            *s = b;
        }
        self.got += 1;
        if self.got == 3 {
            let hi = usize::from(self.buf.get(1).copied().unwrap_or(0) & 3);
            let len = (hi << 8) | usize::from(self.buf.get(2).copied().unwrap_or(0));
            if len == 0 || len + 6 > self.buf.len() {
                self.bad += 1;
                self.mode = 0;
                return;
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
            self.mode = 0;
        }
    }

    /// The most frequent stray byte values, as (value, count), most frequent first.
    fn top_stray(&self) -> [(u8, u32); 6] {
        let mut hist = self.stray_hist;
        let mut out = [(0_u8, 0_u32); 6];
        for slot in out.iter_mut() {
            let (mut best, mut count) = (0_usize, 0_u32);
            for (v, c) in hist.iter().enumerate() {
                if *c > count {
                    best = v;
                    count = *c;
                }
            }
            if count == 0 {
                break;
            }
            *slot = (u8::try_from(best).unwrap_or(0), count);
            if let Some(c) = hist.get_mut(best) {
                *c = 0;
            }
        }
        out
    }
}

async fn listen(ring: &mut RingBufferedUartRx<'static>, secs: u64, w: &mut Window, errors: &mut u32) {
    let end = Instant::now() + Duration::from_secs(secs);
    let mut buf = [0_u8; 128];
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, ring.read(&mut buf)).await {
            Ok(Ok(n)) => {
                for &b in buf.get(..n).unwrap_or(&[]) {
                    w.feed(b);
                }
            }
            Ok(Err(_)) => *errors = errors.saturating_add(1),
            Err(_) => break,
        }
    }
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    // Time to attach the log reader after a flash done with another tool.
    Timer::after_secs(6).await;
    info!("ANUFS telemetry correction-link sniffer on PC3 (LPUART1, receive only)");

    let mut cfg = usart::Config::default();
    cfg.baudrate = BAUD;
    let Ok(uart) = usart::Uart::new_half_duplex(
        p.LPUART1,
        p.PC3,
        p.GPDMA1_CH0,
        p.GPDMA1_CH1,
        Irqs,
        cfg,
        HalfDuplexReadback::NoReadback,
    ) else {
        warn!("LPUART1 configuration rejected");
        return;
    };
    let (_utx, urx) = uart.split();
    static RING: StaticCell<[u8; 4096]> = StaticCell::new();
    let mut ring = urx.into_ring_buffered(RING.init([0; 4096]));
    ring.start_uart();

    let (mut total_good, mut total_bad, mut total_bytes) = (0_u32, 0_u32, 0_u32);
    for i in 0..WINDOWS {
        let mut w = Window::new();
        let mut errors = 0_u32;
        listen(&mut ring, WINDOW_SECS, &mut w, &mut errors).await;
        info!(
            "t+{}s: {} bytes, {} FB53 frames, RTCM {} good {} bad CRC, {} stray bytes, {} uart errors",
            (i + 1) * WINDOW_SECS as u32,
            w.bytes,
            w.frames,
            w.good,
            w.bad,
            w.stray,
            errors
        );
        for (id, len, c) in w.ids.iter().take(w.nids) {
            info!("   FB53 frame id {=u16:#06x} length {}: {} frames", id, len, c);
        }
        for (t, c) in w.types.iter().take(w.ntypes) {
            info!("   RTCM message type {}: {} frames", t, c);
        }
        if w.stray > 0 {
            let top = w.top_stray();
            info!(
                "   most common stray bytes (value:count): {=u8:#04x}:{} {=u8:#04x}:{} {=u8:#04x}:{} {=u8:#04x}:{}",
                top[0].0, top[0].1, top[1].0, top[1].1, top[2].0, top[2].1, top[3].0, top[3].1
            );
        }
        if i == 0 || i == 3 {
            info!("   first bytes: {=[u8]:x}", w.first.get(..w.nfirst).unwrap_or(&[]));
        }
        total_good = total_good.saturating_add(w.good);
        total_bad = total_bad.saturating_add(w.bad);
        total_bytes = total_bytes.saturating_add(w.bytes);
    }
    // A stray byte or two at start-up is line noise, not data.
    if total_bytes < 16 {
        warn!("essentially no data ({} bytes): the wire is not connected, or the net is idle (U10 not transmitting)", total_bytes);
    } else if total_good == 0 {
        warn!("data flows but no valid RTCM3 frame was found: see the FB53 frame census and the stray bytes");
    } else {
        info!("RTCM is flowing: {} good frames, {} bad", total_good, total_bad);
    }
    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
