//! GNSS module test.
//!
//! Checks the module U10 that is wired to UART4 and both 1PPS lines: a raw
//! capture (byte count, UART errors, first bytes), NMEA stream health, whether
//! it answers `$PAIR051` (MCU transmit path), the `$PQTMTAR` heading output, and
//! then a 45 s watch that prints the fix state every 5 s while counting the
//! pulses on both PPS pins and comparing the MCU clock with the GNSS second.
//!
//! U13 (the rover) has no connection to the MCU except its 1PPS, so its heading
//! solution is only visible through the `$PQTMTAR` sentences U10 reports. If the
//! heading output is off, this test turns it on for the run without saving it,
//! so a module power cycle undoes it.
//!
//! The reset line was checked earlier and is not repeated here (a reset throws
//! away the fix). Nothing is written to the SD cards.
//! Run: `cargo run --release --bin gnss_test` (probe on J12, board powered,
//! antennas connected, ideally with sky view).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_futures::join::join3;
use embassy_stm32::gpio::Pull;
use embassy_stm32::mode::Async;
use embassy_stm32::usart::{RingBufferedUartRx, UartTx};
use embassy_stm32::{bind_interrupts, exti, interrupt, peripherals, usart, Peri};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use static_cell::StaticCell;
use tel_nmea::{Command, LineAssembler, Message, PqtmResult, Tar};
use tel_selftest::{clock_vs_pps, detail, gnss_fix, gnss_stream, pps, Detail, GnssTally, Outcome};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    EXTI3 => exti::InterruptHandler<interrupt::typelevel::EXTI3>;
    EXTI9 => exti::InterruptHandler<interrupt::typelevel::EXTI9>;
    UART4 => usart::InterruptHandler<peripherals::UART4>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

/// The rate the module is configured for and the UART starts at.
const BAUD: u32 = 460_800;
/// Length of the fix watch and the PPS count, in 5 s windows.
const WATCH_WINDOWS: u32 = 9;

fn show(name: &str, res: (Outcome, Detail)) {
    let tag = match res.0 {
        Outcome::Pass => "PASS",
        Outcome::Fail => "FAIL",
        Outcome::Skip => "SKIP",
        Outcome::Info => "INFO",
    };
    info!("[{}] {} - {}", tag, name, res.1.as_str());
}

#[derive(Default)]
struct Extra {
    fix_interval_ms: Option<u16>,
    acked: bool,
    tar_rate: Option<u8>,
    last_tar: Option<Tar>,
    /// Satellites in view from GSV: GPS, GLONASS, Galileo, BeiDou, other.
    in_view: [u8; 5],
    /// Strongest C/N0 seen in GSV, in dB-Hz.
    best_cn0: u8,
    /// GSV sentences seen.
    gsv: u32,
}

/// A small decimal number, or `None` for an empty or non-numeric field.
fn small(field: &[u8]) -> Option<u8> {
    if field.is_empty() {
        return None;
    }
    let mut v = 0_u32;
    for &b in field {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add(u32::from(b - b'0'));
    }
    u8::try_from(v).ok()
}

async fn listen(ring: &mut RingBufferedUartRx<'static>, window: Duration, t: &mut GnssTally, x: &mut Extra) {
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
                    match asm.push(byte) {
                        Some(Ok(sentence)) => {
                            // GSV is not decoded by tel-nmea: read satellites in view and signal strength here.
                            let addr = sentence.address();
                            if addr.len() == 5 && addr.get(2..) == Some(b"GSV".as_slice()) {
                                x.gsv = x.gsv.saturating_add(1);
                                let idx = match addr.get(..2) {
                                    Some(b"GP") => 0,
                                    Some(b"GL") => 1,
                                    Some(b"GA") => 2,
                                    Some(b"GB" | b"BD") => 3,
                                    _ => 4,
                                };
                                if let (Some(n), Some(c)) = (sentence.field(3).and_then(small), x.in_view.get_mut(idx)) {
                                    *c = (*c).max(n);
                                }
                                let mut k = 7;
                                while let Some(f) = sentence.field(k) {
                                    if let Some(v) = small(f) {
                                        x.best_cn0 = x.best_cn0.max(v);
                                    }
                                    k += 4;
                                }
                            }
                            match tel_nmea::msg::parse(&sentence) {
                                Ok(msg) => {
                                    match &msg {
                                        Message::FixRate { interval_ms } => x.fix_interval_ms = Some(*interval_ms),
                                        Message::PairAck { .. } => x.acked = true,
                                        Message::Pqtm { result: PqtmResult::OkMsgRate { rate, .. }, .. } => {
                                            x.tar_rate = Some(*rate);
                                        }
                                        Message::Tar(tar) => x.last_tar = Some(*tar),
                                        _ => {}
                                    }
                                    t.feed(&msg);
                                }
                                Err(_) => t.feed_unparsed(),
                            }
                        }
                        Some(Err(_)) => t.feed_error(),
                        None => {}
                    }
                }
            }
            Ok(Err(_)) => t.feed_error(),
            Err(_) => break,
        }
    }
}

/// Read for one second and print how much arrived, how many UART errors, and the first bytes.
async fn raw_probe(ring: &mut RingBufferedUartRx<'static>) {
    let (mut bytes, mut errs) = (0_u32, 0_u32);
    let mut first = [0_u8; 60];
    let mut kept = 0_usize;
    let mut buf = [0_u8; 128];
    let end = Instant::now() + Duration::from_millis(1000);
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, ring.read(&mut buf)).await {
            Ok(Ok(n)) => {
                bytes = bytes.saturating_add(u32::try_from(n).unwrap_or(0));
                for &b in buf.get(..n).unwrap_or(&[]) {
                    if let Some(slot) = first.get_mut(kept) {
                        *slot = b;
                        kept += 1;
                    }
                }
            }
            Ok(Err(_)) => errs += 1,
            Err(_) => break,
        }
    }
    info!("raw {} baud: {} bytes, {} uart errors, start: {=[u8]:a}", BAUD, bytes, errs, first.get(..kept).unwrap_or(&[]));
}

async fn send(tx: &mut UartTx<'static, Async>, cmd: Command<'_>) {
    let mut out = [0_u8; 96];
    if let Ok(n) = cmd.encode(&mut out) {
        let _ = tx.write(out.get(..n).unwrap_or(&[])).await;
    }
}

/// Print the fix state every 5 s and return the totals.
async fn watch(ring: &mut RingBufferedUartRx<'static>) -> (GnssTally, [u8; 5], u8, u32) {
    let mut all = GnssTally { baud: BAUD, ..GnssTally::default() };
    let mut view = [0_u8; 5];
    let mut cn0 = 0_u8;
    let mut gsv = 0_u32;
    for i in 0..WATCH_WINDOWS {
        let mut t = GnssTally { baud: BAUD, ..GnssTally::default() };
        let mut x = Extra::default();
        listen(ring, Duration::from_secs(5), &mut t, &mut x).await;
        info!(
            "t+{}s: {} sentences, {} bad, fix quality {}, {} sv, rmc valid {}, {} PQTMTAR",
            (i + 1) * 5,
            t.frames_ok,
            t.checksum_errors,
            t.best_quality,
            t.max_sv,
            t.rmc_valid,
            t.tar
        );
        info!(
            "  in view: GPS {} GLONASS {} Galileo {} BeiDou {}, strongest signal {} dB-Hz",
            x.in_view[0], x.in_view[1], x.in_view[2], x.in_view[3], x.best_cn0
        );
        for (v, n) in view.iter_mut().zip(x.in_view) {
            *v = (*v).max(n);
        }
        cn0 = cn0.max(x.best_cn0);
        gsv = gsv.saturating_add(x.gsv);
        if let Some(tar) = x.last_tar {
            info!(
                "  heading solution: quality {}, baseline {} mm, heading {} e-6 deg (acc {}), pitch {} e-6 deg, {} sv",
                tar.quality.as_u8(),
                tar.baseline_mm,
                tar.heading_e6,
                tar.acc_heading_e6,
                tar.pitch_e6,
                tar.used_sv
            );
        }
        all.frames_ok = all.frames_ok.saturating_add(t.frames_ok);
        all.checksum_errors = all.checksum_errors.saturating_add(t.checksum_errors);
        all.tar = all.tar.saturating_add(t.tar);
        all.best_quality = all.best_quality.max(t.best_quality);
        all.max_sv = all.max_sv.max(t.max_sv);
        all.rmc_valid |= t.rmc_valid;
    }
    (all, view, cn0, gsv)
}

struct PpsCount {
    pulses: u32,
    first: Option<Instant>,
    last: Option<Instant>,
}

async fn count_pps(pin: &mut exti::ExtiInput<'static, Async>, window: Duration) -> PpsCount {
    let mut c = PpsCount { pulses: 0, first: None, last: None };
    let end = Instant::now() + window;
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        match with_timeout(end - now, pin.wait_for_rising_edge()).await {
            Ok(()) => {
                let t = Instant::now();
                c.pulses += 1;
                if c.first.is_none() {
                    c.first = Some(t);
                }
                c.last = Some(t);
            }
            Err(_) => break,
        }
    }
    c
}

async fn gnss_check(
    uart4: Peri<'static, peripherals::UART4>,
    rx: Peri<'static, peripherals::PA1>,
    tx: Peri<'static, peripherals::PA0>,
    dma_tx: Peri<'static, peripherals::GPDMA1_CH0>,
    dma_rx: Peri<'static, peripherals::GPDMA1_CH1>,
    pa9: Peri<'static, peripherals::PA9>,
    exti9: Peri<'static, peripherals::EXTI9>,
    pa3: Peri<'static, peripherals::PA3>,
    exti3: Peri<'static, peripherals::EXTI3>,
    crystal: bool,
) {
    let mut cfg = usart::Config::default();
    cfg.baudrate = BAUD;
    let Ok(uart) = usart::Uart::new(uart4, rx, tx, dma_tx, dma_rx, Irqs, cfg) else {
        warn!("UART4 configuration rejected");
        return;
    };
    // Same receive setup as the logger: a DMA ring buffer, so no bytes are lost between reads.
    // The rate is never changed: going back to 460800 after another rate received nothing in testing.
    let (mut utx, urx) = uart.split();
    static RING: StaticCell<[u8; 4096]> = StaticCell::new();
    let mut ring = urx.into_ring_buffered(RING.init([0; 4096]));
    ring.start_uart();

    raw_probe(&mut ring).await;
    let mut best = GnssTally { baud: BAUD, ..GnssTally::default() };
    let mut x = Extra::default();
    listen(&mut ring, Duration::from_millis(3000), &mut best, &mut x).await;
    show("gnss.u10.stream", gnss_stream(&best));
    if best.frames_ok < 5 {
        return;
    }

    // Transmit path: ask for the fix interval and look for the answer.
    let mut t = GnssTally { baud: BAUD, ..GnssTally::default() };
    let mut x = Extra::default();
    send(&mut utx, Command::Pair051).await;
    listen(&mut ring, Duration::from_millis(1500), &mut t, &mut x).await;
    let res = match (x.fix_interval_ms, x.acked) {
        (Some(ms), _) => (Outcome::Pass, detail!("module answered $PAIR051: fix interval {ms} ms")),
        (None, true) => (Outcome::Pass, Detail::text("module acknowledged $PAIR051")),
        (None, false) => (Outcome::Fail, Detail::text("no answer to $PAIR051: MCU transmit path is broken")),
    };
    show("gnss.u10.tx", res);

    // Heading output: read the setting, and switch it on (not saved) if it is off.
    let mut t = GnssTally { baud: BAUD, ..GnssTally::default() };
    let mut x = Extra::default();
    send(&mut utx, Command::PqtmCfgMsgRateGet { name: "PQTMTAR", version: 1 }).await;
    listen(&mut ring, Duration::from_millis(1500), &mut t, &mut x).await;
    match x.tar_rate {
        Some(rate) => info!("PQTMTAR output rate on U10 is {} (0 = off)", rate),
        None => info!("PQTMTAR rate query was not answered"),
    }
    if x.tar_rate != Some(1) {
        let mut x = Extra::default();
        send(&mut utx, Command::PqtmCfgMsgRateSet { name: "PQTMTAR", rate: 1, version: 1 }).await;
        listen(&mut ring, Duration::from_millis(1500), &mut t, &mut x).await;
        info!("PQTMTAR switched on for this run (not saved)");
    }

    // Fix watch and both PPS lines over the same window.
    let mut p10 = exti::ExtiInput::new(pa9, exti9, Pull::Down, Irqs);
    let mut p13 = exti::ExtiInput::new(pa3, exti3, Pull::Down, Irqs);
    let window = Duration::from_secs(u64::from(WATCH_WINDOWS) * 5);
    info!("watching for {} s", WATCH_WINDOWS * 5);
    let ((all, view, cn0, gsv), c10, c13) = join3(watch(&mut ring), count_pps(&mut p10, window), count_pps(&mut p13, window)).await;

    show("gnss.u10.fix", gnss_fix(&all));
    let in_view = view.iter().fold(0_u32, |a, &n| a.saturating_add(u32::from(n)));
    let sky = if gsv == 0 {
        (Outcome::Info, Detail::text("the module sends no GSV sentences, so satellites in view cannot be shown"))
    } else if in_view == 0 {
        (Outcome::Fail, Detail::text("no satellites in view at all: antenna, bias tee or antenna cable on J7 is not delivering signal"))
    } else if cn0 < 20 {
        (Outcome::Info, detail!("{in_view} satellites in view but the strongest signal is only {cn0} dB-Hz: weak antenna signal or no sky view"))
    } else {
        (Outcome::Pass, detail!("{in_view} satellites in view, strongest signal {cn0} dB-Hz"))
    };
    show("gnss.u10.sky", sky);
    info!("heading sentences during the watch: {}", all.tar);
    let ms = WATCH_WINDOWS * 5000;
    show("gnss.u10.pps", pps(c10.pulses, ms, all.best_quality > 0));
    show("gnss.u13.pps", pps(c13.pulses, ms, false));
    let best_pps = if c10.pulses >= c13.pulses { &c10 } else { &c13 };
    if let (Some(a), Some(b)) = (best_pps.first, best_pps.last) {
        let span = (b - a).as_micros();
        show("sys.clock", clock_vs_pps(span, best_pps.pulses.saturating_sub(1), crystal));
    }
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    // Time to attach the log reader after a flash done with another tool.
    Timer::after_secs(6).await;
    info!("ANUFS telemetry GNSS test (antennas connected)");

    gnss_check(p.UART4, p.PA1, p.PA0, p.GPDMA1_CH0, p.GPDMA1_CH1, p.PA9, p.EXTI9, p.PA3, p.EXTI3, hse_ok).await;

    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
