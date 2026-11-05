//! Average the GNSS position over a couple of minutes.
//!
//! A single standalone fix wanders by several metres; averaging many fixes taken
//! while the board stays still removes the random part of that error (not any
//! bias from reflections, which matters indoors). This reads GGA from U10 on
//! UART4, keeps a running mean and spread of every fix with quality above 0, and
//! prints a summary every 10 s. Positions are printed in 1e-7 degrees (divide by
//! 1e7 for degrees). Keep the board still while it runs.
//!
//! The metre conversion assumes latitude 35.28 degrees south (Canberra).
//! Run: `cargo run --release --bin gnss_position`.
//!
//! NOTE (2026-11-03): written but NEVER RUN on the board. It builds. Run it after
//! the GNSS modules have had several minutes of sky view, because a power cycle
//! also means a cold start with no fix. See `BENCH-NOTES.md` in this crate.

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::usart::{self, RingBufferedUartRx};
use embassy_stm32::{bind_interrupts, peripherals};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use static_cell::StaticCell;
use tel_nmea::{LineAssembler, Message};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    UART4 => usart::InterruptHandler<peripherals::UART4>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

const WINDOWS: u32 = 12;
const WINDOW_SECS: u64 = 10;
/// Millimetres per 1e-9 degree of latitude, times 1e6 (0.111195 mm).
const MM_PER_E9_LAT_X1E6: i64 = 111_195;
/// Same for longitude at latitude 35.28 degrees: 0.111195 mm times cos(35.28 deg) = 0.09081 mm.
const MM_PER_E9_LON_X1E6: i64 = 90_810;

/// Running statistics of the fixes, as deviations from the first fix (1e-9 degrees).
struct Stats {
    n: i64,
    first: Option<(i64, i64)>,
    sum_n: i128,
    sum_e: i128,
    sumsq_n: i128,
    sumsq_e: i128,
    sum_hdop: i64,
    sum_sv: i64,
    sum_alt_mm: i64,
    nalt: i64,
    best_quality: u8,
}

fn isqrt(v: i128) -> i64 {
    if v <= 0 {
        return 0;
    }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    i64::try_from(x).unwrap_or(i64::MAX)
}

impl Stats {
    fn new() -> Self {
        Self {
            n: 0,
            first: None,
            sum_n: 0,
            sum_e: 0,
            sumsq_n: 0,
            sumsq_e: 0,
            sum_hdop: 0,
            sum_sv: 0,
            sum_alt_mm: 0,
            nalt: 0,
            best_quality: 0,
        }
    }

    fn add(&mut self, lat: i64, lon: i64, hdop_e2: Option<u16>, sv: u8, alt_mm: Option<i32>, quality: u8) {
        let (flat, flon) = *self.first.get_or_insert((lat, lon));
        let dn = i128::from(lat - flat);
        let de = i128::from(lon - flon);
        self.n += 1;
        self.sum_n += dn;
        self.sum_e += de;
        self.sumsq_n += dn * dn;
        self.sumsq_e += de * de;
        self.sum_hdop += i64::from(hdop_e2.unwrap_or(0));
        self.sum_sv += i64::from(sv);
        if let Some(a) = alt_mm {
            self.sum_alt_mm += i64::from(a);
            self.nalt += 1;
        }
        self.best_quality = self.best_quality.max(quality);
    }

    fn print(&self, label: &str) {
        let (Some((flat, flon)), true) = (self.first, self.n > 0) else {
            info!("{}: no fix yet", label);
            return;
        };
        let n = i128::from(self.n);
        let mean_lat = flat + i64::try_from(self.sum_n / n).unwrap_or(0);
        let mean_lon = flon + i64::try_from(self.sum_e / n).unwrap_or(0);
        let var_n = self.sumsq_n / n - (self.sum_n / n) * (self.sum_n / n);
        let var_e = self.sumsq_e / n - (self.sum_e / n) * (self.sum_e / n);
        let std_n_mm = isqrt(var_n) * MM_PER_E9_LAT_X1E6 / 1_000_000;
        let std_e_mm = isqrt(var_e) * MM_PER_E9_LON_X1E6 / 1_000_000;
        let alt = if self.nalt > 0 { self.sum_alt_mm / self.nalt } else { 0 };
        info!(
            "{}: {} fixes, mean lat {} lon {} (1e-7 deg), spread N {} mm E {} mm, mean HDOP x100 {}, mean sats {}, mean alt {} mm, best quality {}",
            label,
            self.n,
            mean_lat / 100,
            mean_lon / 100,
            std_n_mm,
            std_e_mm,
            self.sum_hdop / self.n,
            self.sum_sv / self.n,
            alt,
            self.best_quality
        );
    }
}

async fn listen(ring: &mut RingBufferedUartRx<'static>, secs: u64, window: &mut Stats, total: &mut Stats) {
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
                for &byte in buf.get(..n).unwrap_or(&[]) {
                    let Some(Ok(sentence)) = asm.push(byte) else { continue };
                    let Ok(Message::Gga(g)) = tel_nmea::msg::parse(&sentence) else { continue };
                    let (Some(lat), Some(lon)) = (g.lat_e9, g.lon_e9) else { continue };
                    let q = g.quality.as_u8();
                    if q == 0 {
                        continue;
                    }
                    window.add(lat, lon, g.hdop_e2, g.num_sv, g.alt_mm, q);
                    total.add(lat, lon, g.hdop_e2, g.num_sv, g.alt_mm, q);
                }
            }
            Ok(Err(_)) => {}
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
    info!("ANUFS telemetry position averaging (keep the board still)");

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

    let mut total = Stats::new();
    for i in 0..WINDOWS {
        let mut window = Stats::new();
        listen(&mut ring, WINDOW_SECS, &mut window, &mut total).await;
        info!("t+{}s", (i + 1) * WINDOW_SECS as u32);
        window.print("  this window");
        total.print("  cumulative ");
    }
    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
