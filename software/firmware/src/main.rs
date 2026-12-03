//! Telemetry logger.
//!
//! Records the GNSS fix (10 Hz), the IMU, and both CAN buses to the two SD
//! cards. All the decisions are made by the tested crates in `../crates`; this
//! file connects them to the peripherals.
//!
//! Layout, highest priority first:
//!
//! * High priority executor (interrupt `UART5`): GNSS, PPS capture, IMU, both
//!   CAN receivers, the supervisor and the watchdog. Hardware timers stamp the
//!   PPS edge and CAN frames are buffered from interrupt, so neither depends on
//!   task latency.
//! * Middle executor (interrupt `USART6`): the SDMMC card. The HAL polls without
//!   yielding while the card programs, so it must not share a level with the
//!   sensors.
//! * Thread executor: the SPI-mode card (blocking) and the GNSS lock LED.
//!
//! Failure handling: the watchdog runs from the start of `main`; a panic or hard
//! fault resets at once; the reset cause is logged in each session's boot event;
//! cards, IMU, GNSS module and LED drivers are retried for as long as the board
//! runs.
//!
//! Records flow through one queue per card (`shared::CARD_RECS`); both cards
//! get every record. The supervisor (`tel_core::supervisor`) decides when
//! sessions open and when the watchdog may be fed.
//!
//! Plug and play: flash this, fit a microSD card in each slot, power up. A FAT32 card holding
//! a `TELEM.LOG` file (see `make-card.py`) is logged to inside that file and stays readable on a
//! PC. Any other card with no log region is formatted for logging the first time it is seen
//! (`auto-prepare`, on by default). The GNSS module is checked and `$PQTMTAR` switched on. Logging starts as soon as a card is
//! ready; it does not wait for a fix (samples carry their own validity flags).
//!
//! Normally started by the boot loader (`../boot`), which falls back to the golden build of
//! this program if the main one is corrupt or keeps crashing. The golden build (feature
//! `golden`) leaves out the LEDs, the second card, all GNSS module writes and restarts, the
//! buffered CAN receiver and card formatting (it may still start a log inside `TELEM.LOG`).
//!
//! Status: see `BENCH-NOTES.md` for what has and has not run on hardware.

#![no_std]
#![no_main]
#![deny(unsafe_code)]
#![allow(clippy::too_many_arguments)]

mod board;
mod sd;
mod shared;

use core::sync::atomic::{AtomicU32, Ordering};
use defmt::{info, warn};
use embassy_executor::{InterruptExecutor, Spawner};
use embassy_futures::select::{select, Either};
use embassy_stm32::exti::ExtiInput;
use embassy_stm32::gpio::{Flex, Input, Level, Output, Pull, Speed};
use embassy_stm32::interrupt::{InterruptExt, Priority};
use embassy_stm32::mode::Async;
use embassy_stm32::time::{khz, mhz};
use embassy_stm32::timer::input_capture::{CapturePin, InputCapture};
use embassy_stm32::timer::low_level::CountingMode;
use embassy_stm32::timer::Channel;
use embassy_stm32::usart::{RingBufferedUartRx, UartTx};
use embassy_stm32::wdg::IndependentWatchdog;
use embassy_stm32::{bind_interrupts, can, exti, interrupt, peripherals, sdmmc, spi, timer, usart, Peri};
use embassy_time::{with_timeout, Delay, Duration, Instant, Timer};
use embedded_hal_bus::spi::ExclusiveDevice;
use static_cell::StaticCell;
use tel_asm330::{Asm330, Config as ImuConfig};
use tel_can_sbg::{SbgKeys, CATALOG as SBG_CATALOG};
use tel_core::epoch::{stamp_epoch, stamp_now, Epoch, Epochs, Stamp};
use tel_core::fusion::{Context, Fusion};
use tel_core::supervisor::{
    Action, Card, CardState, Config as SupConfig, Event, GnssHealth, Supervisor, Task,
};
use tel_core::time::rmc_unix_ms;
use tel_logfmt::records::{
    event, flags, CanFrame, CanRawBatch, Event as LogEvent, Kind, SessionInfo, SignalsBatch, SCHEMA_VERSION,
};
use tel_logfmt::recovery::Geometry;
use tel_logfmt::writer::PushError;
use tel_nmea::config::{Action as CfgAction, Configurator, Target};
use tel_nmea::{parse, Command, LineAssembler, Message};
use tel_store::fat::LogFile;
use tel_logfmt::block::Block;
use tel_store::{recover, BlockDevice, CardLog, Service};
use tel_tlc59108::leds::Bank;
use {defmt_rtt as _, panic_probe as _};

use shared::{card_index, publish, send_event, with, CardCmd, CARD_CMD, CARD_RECS, GNSS_START, GPS_LOCK, SUP_EVENTS};

bind_interrupts!(struct Irqs {
    EXTI4 => exti::InterruptHandler<interrupt::typelevel::EXTI4>;
    TIM1_CC => timer::CaptureCompareInterruptHandler<peripherals::TIM1>;
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
    FDCAN2_IT0 => can::IT0InterruptHandler<peripherals::FDCAN2>;
    FDCAN2_IT1 => can::IT1InterruptHandler<peripherals::FDCAN2>;
    SDMMC1 => sdmmc::InterruptHandler<peripherals::SDMMC1>;
    UART4 => usart::InterruptHandler<peripherals::UART4>;
    GPDMA1_CHANNEL0 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH0>;
    GPDMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<peripherals::GPDMA1_CH1>;
});

static EXECUTOR_HIGH: InterruptExecutor = InterruptExecutor::new();
static EXECUTOR_MID: InterruptExecutor = InterruptExecutor::new();

// The `unsafe` in this program is the executors' interrupt hooks, as the embassy
// documentation prescribes, and the fault handler.
#[allow(unsafe_code)]
#[interrupt]
unsafe fn UART5() {
    EXECUTOR_HIGH.on_interrupt();
}

#[allow(unsafe_code)]
#[interrupt]
unsafe fn USART6() {
    EXECUTOR_MID.on_interrupt();
}

/// A panic ends in a hard fault. Reset straight away rather than sit until the
/// watchdog expires; the next session records a software reset.
#[allow(unsafe_code)]
#[cortex_m_rt::exception]
unsafe fn HardFault(_frame: &cortex_m_rt::ExceptionFrame) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}

/// This is the fallback build (see `crates/tel-boot`).
const GOLDEN: bool = cfg!(feature = "golden");

/// Staying up this long with every task alive proves the image good: the boot
/// loader's crash count is cleared.
const HEALTHY_AFTER_MS: u64 = 60_000;

/// Why the MCU last reset, logged as the argument of each session's boot event:
/// 1 independent watchdog, 2 window watchdog, 4 software (panic or fault),
/// 8 power-on or brown-out, 16 reset pin; plus 256 when the golden image wrote it.
static RESET_CAUSE: AtomicU32 = AtomicU32::new(0);

fn read_reset_cause() -> u32 {
    use embassy_stm32::pac::{PWR, RCC, TAMP};
    // Open the backup registers shared with the boot loader.
    RCC.apb3enr().modify(|w| w.set_rtcapben(true));
    let _ = RCC.apb3enr().read();
    PWR.dbpcr().modify(|w| w.set_dbp(true));
    // The boot loader reads and clears the reset flags, and leaves the answer here.
    let left = TAMP.bkpr(tel_boot::BKP_CAUSE).read();
    let cause = if left & tel_boot::CAUSE_VALID != 0 {
        TAMP.bkpr(tel_boot::BKP_CAUSE).write_value(0);
        left & !tel_boot::CAUSE_VALID
    } else {
        // Running without the boot loader.
        let rsr = RCC.rsr();
        let s = rsr.read();
        let cause = u32::from(s.iwdgrstf())
            | (u32::from(s.wwdgrstf()) << 1)
            | (u32::from(s.sftrstf()) << 2)
            | (u32::from(s.borrstf()) << 3)
            | (u32::from(s.pinrstf()) << 4);
        rsr.modify(|w| w.set_rmvf(true));
        cause
    };
    cause | if GOLDEN { 256 } else { 0 }
}

/// Tell the boot loader this image works. The golden image leaves the count
/// alone, so that it stays in charge until a power cycle or new firmware.
fn confirm_healthy() {
    if !GOLDEN {
        embassy_stm32::pac::TAMP.bkpr(tel_boot::BKP_STRIKES).write_value(0);
    }
}

fn now_us() -> u64 {
    Instant::now().as_micros()
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// Sends a heartbeat for a task at most every 100 ms.
struct Beacon {
    task: Task,
    last_ms: u64,
}

impl Beacon {
    const fn new(task: Task) -> Self {
        Self { task, last_ms: 0 }
    }

    fn tick(&mut self) {
        let now = now_ms();
        if now.saturating_sub(self.last_ms) >= 100 || self.last_ms == 0 {
            self.last_ms = now.max(1);
            send_event(Event::Heartbeat { task: self.task, now_ms: now });
        }
    }
}

// ------------------------------------------------------------------ PPS

/// Time-stamps the pulse per second of the GNSS module on the supervisor clock.
/// The timer latches the counter at the edge; the age of that capture is
/// subtracted from the monotonic clock read a moment later, so the answer does
/// not depend on interrupt latency (as long as it is under 65 ms).
#[embassy_executor::task]
async fn pps_task(tim1: Peri<'static, peripherals::TIM1>, pa9: Peri<'static, peripherals::PA9>) {
    let pin = CapturePin::new(pa9, Pull::Down);
    let mut ic = InputCapture::new(tim1, None, Some(pin), None, None, Irqs, mhz(1), CountingMode::EdgeAlignedUp);
    loop {
        let captured = ic.wait_for_rising_edge(Channel::Ch2).await;
        let counter = embassy_stm32::pac::TIM1.cnt().read();
        let now = now_us();
        let age = u64::from((counter.0 as u16).wrapping_sub(captured));
        let at = now.saturating_sub(age);
        with(|s| {
            s.clock.on_pps(at);
        });
    }
}

// ------------------------------------------------------------------ GNSS

/// Receives NMEA, keeps the clock and the fusion state, and publishes the
/// periodic sample.
struct Stream {
    asm: LineAssembler,
    epochs: Epochs,
    keys: SbgKeys,
    /// When the last record, and the last record made from a fix, were written.
    last_sample_us: u64,
    last_fix_us: u64,
    last_t_us: u64,
    health: GnssHealth,
    frames_ok: u32,
    /// Baud rate the GNSS UART is currently set to (it starts at `board::GNSS_BAUD`).
    uart_baud: u32,
    /// When the last good sentence, and the last `$PQTMTAR`, arrived.
    last_frame: Instant,
    last_tar: Instant,
}

impl Stream {
    fn new() -> Option<Self> {
        let keys = SbgKeys::resolve(&SBG_CATALOG).ok()?;
        Some(Self {
            asm: LineAssembler::new(),
            epochs: Epochs::new(),
            keys,
            last_sample_us: 0,
            last_fix_us: 0,
            last_t_us: 0,
            health: GnssHealth::default(),
            frames_ok: 0,
            uart_baud: board::GNSS_BAUD,
            last_frame: Instant::now(),
            last_tar: Instant::now(),
        })
    }

    /// Run bytes through the framer and decoder.
    fn feed(&mut self, bytes: &[u8], at_us: u64, mut cfg: Option<&mut Configurator>) {
        for &byte in bytes {
            let parsed = match self.asm.push(byte) {
                Some(Ok(sentence)) => Some(parse(&sentence)),
                Some(Err(_)) | None => None,
            };
            let Some(Ok(msg)) = parsed else { continue };
            self.frames_ok = self.frames_ok.saturating_add(1);
            self.last_frame = Instant::now();
            if let Some(c) = cfg.as_deref_mut() {
                c.on_message(&msg);
            }
            self.handle(msg, at_us);
            self.emit_ready(at_us);
        }
    }

    fn handle(&mut self, msg: Message, at_us: u64) {
        match msg {
            Message::Rmc(r) => {
                // The time of this sentence names the pulse that just happened.
                if let Some(ms) = rmc_unix_ms(&r) {
                    with(|s| s.clock.on_time_message(ms, at_us));
                }
                if let Some(done) = self.epochs.on_rmc(r, at_us) {
                    self.publish_epoch(done);
                }
            }
            Message::Gga(g) => {
                if let Some(done) = self.epochs.on_gga(g, at_us) {
                    self.publish_epoch(done);
                }
            }
            Message::Tar(t) => {
                self.last_tar = Instant::now();
                self.epochs.on_tar(t, at_us);
            }
            _ => {}
        }
    }

    /// Write the records whose fix is complete, or has waited long enough.
    fn emit_ready(&mut self, now: u64) {
        while let Some(done) = self.epochs.pop_ready(now) {
            self.publish_epoch(done);
        }
    }

    /// Called from every loop that reads the module: writes finished fixes, and keeps the log
    /// carrying IMU and CAN data at 5 Hz when no fixes are arriving.
    fn publish_if_due(&mut self) {
        let t = now_us();
        self.emit_ready(t);
        if t.saturating_sub(self.last_fix_us) >= 400_000 && t.saturating_sub(self.last_sample_us) >= 200_000 {
            let stamp = with(|s| stamp_now(&s.clock, t));
            self.publish_sample(stamp, None);
        }
    }

    /// One record for one fix.
    fn publish_epoch(&mut self, epoch: Epoch) {
        let stamp = with(|s| stamp_epoch(&epoch, &s.clock, now_us()));
        self.publish_sample(stamp, Some(epoch));
        self.last_fix_us = self.last_sample_us;
    }

    /// Build one sample and queue it, together with the newest SBG signals.
    fn publish_sample(&mut self, stamp: Stamp, epoch: Option<Epoch>) {
        let now = now_us();
        self.last_sample_us = now;
        // Rows stay in time order even across the moment the clock locks.
        let at_us = stamp.t_us.max(self.last_t_us.saturating_add(1));
        self.last_t_us = at_us;
        // A fusion of its own per record, so nothing is carried over from another fix.
        let mut fusion = Fusion::new(board::FIX_INTERVAL_MS);
        if let Some(e) = epoch {
            if let Some(r) = e.rmc {
                fusion.on_rmc(r, at_us);
            }
            if let Some(g) = e.gga {
                fusion.on_gga(g, at_us);
            }
            if let Some(t) = e.tar {
                fusion.on_tar(t, at_us);
            }
        }
        let nmea_errors = self.asm.stats().checksum_errors;
        let ctx = with(|s| {
            let mut f = s.ext_flags;
            if s.can_alive.first().copied().unwrap_or(false) {
                f |= flags::CAN1_ALIVE;
            }
            if s.can_alive.get(1).copied().unwrap_or(false) {
                f |= flags::CAN2_ALIVE;
            }
            if s.clock.is_locked(now) {
                f |= flags::PPS_LOCKED;
            }
            Context {
                now_us: at_us,
                // Only a clock locked to the pulse vouches for the time.
                utc_unix_ms: stamp.utc_ms,
                imu: s.imu.take(),
                flags: f,
                nmea_errors,
                overruns: s.overruns.iter().fold(0_u32, |a, b| a.saturating_add(*b)),
                can1_frames: s.can_frames.first().copied().unwrap_or(0),
                can2_frames: s.can_frames.get(1).copied().unwrap_or(0),
            }
        });
        let sample = fusion.build(&ctx);
        let mut body = [0_u8; 255];
        if let Ok(n) = sample.encode(&mut body) {
            publish(Kind::Sample, body.get(..n).unwrap_or(&[]));
        }

        let mut batch = SignalsBatch::new(2, now);
        with(|s| {
            for id in self.keys.all() {
                if let Some(v) = s.sbg.get(id) {
                    batch.try_push(id.0, v.raw);
                }
            }
        });
        if !batch.is_empty() {
            let mut sig = [0_u8; 255];
            if let Ok(n) = batch.encode(&mut sig) {
                publish(Kind::Signals, sig.get(..n).unwrap_or(&[]));
            }
        }

        let health = GnssHealth {
            configured: self.health.configured,
            fix: sample.flags & flags::GNSS_VALID != 0,
            rtk_fixed: sample.fix_quality == 4,
            heading: sample.flags & flags::HEADING_VALID != 0,
        };
        self.set_health(health);
    }

    fn set_health(&mut self, health: GnssHealth) {
        if health != self.health {
            self.health = health;
            GPS_LOCK.store(health.fix, Ordering::Relaxed);
            send_event(Event::Gnss(health));
        }
    }
}

const CMD_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Longest a loop waits before it reports that it is alive.
const BEAT_SLICE: Duration = Duration::from_millis(100);

async fn send_command(tx: &mut UartTx<'static, Async>, cmd: Command<'_>) {
    let mut out = [0_u8; 96];
    if let Ok(n) = cmd.encode(&mut out) {
        let _ = tx.write(out.get(..n).unwrap_or(&[])).await;
    }
}

/// Drive a [`Configurator`] to completion.
async fn run_configurator(
    c: &mut Configurator,
    ring: &mut RingBufferedUartRx<'static>,
    tx: &mut UartTx<'static, Async>,
    st: &mut Stream,
    beacon: &mut Beacon,
) -> Result<tel_nmea::config::Outcome, tel_nmea::config::ConfigError> {
    let mut deadline = Instant::now();
    let mut buf = [0_u8; 128];
    loop {
        beacon.tick();
        match c.poll() {
            CfgAction::Send(cmd) => {
                send_command(tx, cmd).await;
                deadline = Instant::now() + CMD_TIMEOUT;
            }
            CfgAction::Done(o) => return Ok(o),
            CfgAction::Failed(e) => return Err(e),
            CfgAction::Wait => {
                let now = Instant::now();
                if now >= deadline {
                    c.on_timeout();
                    continue;
                }
                match with_timeout((deadline - now).min(BEAT_SLICE), ring.read(&mut buf)).await {
                    Ok(Ok(n)) => st.feed(buf.get(..n).unwrap_or(&[]), now_us(), Some(&mut *c)),
                    Ok(Err(_)) => {}
                    // Only a timeout of the whole command counts, not one slice of the wait.
                    Err(_) if Instant::now() >= deadline => c.on_timeout(),
                    Err(_) => {}
                }
                st.publish_if_due();
            }
        }
    }
}

/// Time to ignore the receiver after a baud rate change. Measured on the real board with the
/// ring buffer on UART4: after `set_baudrate` away from 460800 and back, the first 2 s window
/// held only about 44 percent of the normal bytes (3225 of 7320, and 3339 of 7385 on a repeat)
/// and the next window, with nothing changed, was complete; a 1.5 s window straight after the
/// change saw no sentences at all. Restarting the UART (`start_uart`, `set_config`) was not
/// needed. So the first stretch after a change is unreliable and must never be judged.
const BAUD_SETTLE: Duration = Duration::from_millis(1_500);

/// Switch the GNSS UART to `baud`. True if the rate changed, in which case the caller must let
/// the receiver settle (`BAUD_SETTLE`) before judging anything it hears.
fn set_baud(ring: &mut RingBufferedUartRx<'static>, tx: &mut UartTx<'static, Async>, st: &mut Stream, baud: u32) -> bool {
    if st.uart_baud == baud {
        return false;
    }
    let _ = ring.set_baudrate(baud);
    let _ = tx.set_baudrate(baud);
    st.uart_baud = baud;
    true
}

/// Read and decode for `span` without judging anything.
async fn pump(ring: &mut RingBufferedUartRx<'static>, st: &mut Stream, beacon: &mut Beacon, span: Duration) {
    let mut buf = [0_u8; 128];
    let end = Instant::now() + span;
    loop {
        beacon.tick();
        let now = Instant::now();
        if now >= end {
            break;
        }
        if let Ok(Ok(n)) = with_timeout((end - now).min(BEAT_SLICE), ring.read(&mut buf)).await {
            st.feed(buf.get(..n).unwrap_or(&[]), now_us(), None);
        }
        st.publish_if_due();
    }
}

/// Look for the baud rate the module is talking at.
async fn find_baud(
    ring: &mut RingBufferedUartRx<'static>,
    tx: &mut UartTx<'static, Async>,
    st: &mut Stream,
    beacon: &mut Beacon,
) -> Option<u32> {
    let mut buf = [0_u8; 128];
    for baud in [board::GNSS_BAUD, 115_200, 9_600, 38_400] {
        // The UART already runs at `GNSS_BAUD` the first time, so that common path has no change
        // and no delay. After a change, skip the unreliable first stretch (`BAUD_SETTLE`) so a
        // module that is present is not taken for absent.
        if set_baud(ring, tx, st, baud) {
            pump(ring, st, beacon, BAUD_SETTLE).await;
        }
        let before = st.frames_ok;
        let end = Instant::now() + Duration::from_millis(1_200);
        while Instant::now() < end {
            beacon.tick();
            let left = (end - Instant::now()).min(BEAT_SLICE);
            if let Ok(Ok(n)) = with_timeout(left, ring.read(&mut buf)).await {
                st.feed(buf.get(..n).unwrap_or(&[]), now_us(), None);
            }
            st.publish_if_due();
        }
        if st.frames_ok.saturating_sub(before) >= 3 {
            return Some(baud);
        }
    }
    None
}

/// Verify (and if needed apply) the module settings. True when the module ends
/// up configured as required.
async fn configure_module(
    baud: u32,
    ring: &mut RingBufferedUartRx<'static>,
    tx: &mut UartTx<'static, Async>,
    reset: &mut Output<'static>,
    st: &mut Stream,
    beacon: &mut Beacon,
) -> bool {
    use tel_nmea::config::Outcome;
    let target = Target { fix_interval_ms: board::FIX_INTERVAL_MS, baud: board::GNSS_BAUD, tar_rate: board::TAR_RATE };
    let Ok(mut c) = Configurator::new(target, baud) else { return false };
    match run_configurator(&mut c, ring, tx, st, beacon).await {
        Ok(Outcome::AlreadyConfigured) => true,
        Ok(Outcome::RateChanged) => {
            // The usual case after a power cycle: only `$PQTMTAR` was off, and it is on now.
            info!("GNSS: $PQTMTAR output switched on");
            true
        }
        Ok(Outcome::Applied { new_baud }) => {
            info!("GNSS: settings written, restarting the module at {} baud", new_baud);
            // Restart (PC6 is active high through Q2: the module is silent while it is high and
            // talks again about 100 ms after release, confirmed on hardware), then verify.
            reset.set_high();
            Timer::after_millis(100).await;
            reset.set_low();
            // The 3 s wait below is longer than `BAUD_SETTLE`, so it also covers the settle
            // after this baud change: nothing is judged until it is over.
            set_baud(ring, tx, st, new_baud);
            let end = Instant::now() + Duration::from_millis(3_000);
            let mut buf = [0_u8; 128];
            while Instant::now() < end {
                beacon.tick();
                let left = (end - Instant::now()).min(BEAT_SLICE);
                if let Ok(Ok(n)) = with_timeout(left, ring.read(&mut buf)).await {
                    st.feed(buf.get(..n).unwrap_or(&[]), now_us(), None);
                }
                st.publish_if_due();
            }
            let Ok(mut verify) = Configurator::new(target, new_baud) else { return false };
            // A message rate that did not survive the restart is switched on again here.
            matches!(
                run_configurator(&mut verify, ring, tx, st, beacon).await,
                Ok(Outcome::AlreadyConfigured | Outcome::RateChanged)
            )
        }
        Err(e) => {
            warn!("GNSS: configuration failed: {}", defmt::Debug2Format(&e));
            false
        }
    }
}

#[embassy_executor::task]
async fn gnss_task(
    uart4: Peri<'static, peripherals::UART4>,
    rx: Peri<'static, peripherals::PA1>,
    tx: Peri<'static, peripherals::PA0>,
    dma_tx: Peri<'static, peripherals::GPDMA1_CH0>,
    dma_rx: Peri<'static, peripherals::GPDMA1_CH1>,
    reset: Peri<'static, peripherals::PC6>,
) {
    let mut cfg = usart::Config::default();
    cfg.baudrate = board::GNSS_BAUD;
    let uart = match usart::Uart::new(uart4, rx, tx, dma_tx, dma_rx, Irqs, cfg) {
        Ok(u) => u,
        Err(_) => {
            warn!("GNSS: UART4 configuration rejected");
            send_event(Event::GnssFailed);
            return;
        }
    };
    let (mut utx, urx) = uart.split();
    static RING: StaticCell<[u8; 4096]> = StaticCell::new();
    let mut ring = urx.into_ring_buffered(RING.init([0; 4096]));
    ring.start_uart();
    let mut reset = Output::new(reset, Level::Low, Speed::Low);
    let mut beacon = Beacon::new(Task::Gnss);
    let Some(mut st) = Stream::new() else {
        warn!("GNSS: SBG signal table does not resolve");
        send_event(Event::GnssFailed);
        return;
    };

    // Find out how the module is talking, then stream until asked to configure it.
    let mut baud = find_baud(&mut ring, &mut utx, &mut st, &mut beacon).await;
    match baud {
        Some(b) => info!("GNSS: module found at {} baud", b),
        None => warn!("GNSS: no module output heard yet"),
    }
    // `want_config` is raised by the supervisor once; the module is configured as soon as its
    // baud rate is known and retried (bounded) after a failure, so a module that was slow to power
    // up, or that needed a restart, still ends up with `$PQTMTAR` on.
    const CONFIG_TRIES: u32 = 2;
    // A module that goes quiet for this long is restarted, at most once per `RESET_SPACING`.
    const SILENCE_LIMIT: Duration = Duration::from_secs(10);
    const RESET_SPACING: Duration = Duration::from_secs(30);
    // `$PQTMTAR` is lost if the module alone restarts; ask for it again.
    const TAR_LIMIT: Duration = Duration::from_secs(10);
    let mut last_reset = Instant::now();
    let mut last_tar_request = Instant::now();
    let mut want_config = false;
    let mut configured = false;
    let mut failed_sent = false;
    let mut tries = 0_u32;
    let mut buf = [0_u8; 128];
    loop {
        beacon.tick();
        // The golden build only listens to the module: it is already saved at the right
        // baud rate, and no write means nothing to get wrong.
        if !GOLDEN && GNSS_START.signaled() {
            GNSS_START.reset();
            want_config = true;
            if baud.is_none() {
                // Nothing to configure yet: let the supervisor carry on without waiting for us.
                send_event(Event::GnssFailed);
                failed_sent = true;
            }
        }
        if want_config && !configured && tries < CONFIG_TRIES {
            if let Some(b) = baud {
                tries += 1;
                if configure_module(b, &mut ring, &mut utx, &mut reset, &mut st, &mut beacon).await {
                    baud = Some(board::GNSS_BAUD);
                    let mut h = st.health;
                    h.configured = true;
                    st.set_health(h);
                    configured = true;
                    info!("GNSS: configured for {} ms fixes", board::FIX_INTERVAL_MS);
                } else {
                    // Tell the supervisor first: the restart and the baud search below take several
                    // seconds and must not hold up the start of logging.
                    if !failed_sent {
                        send_event(Event::GnssFailed);
                        failed_sent = true;
                    }
                    // The apply sequence powers the GNSS engine down before it changes anything, so a
                    // failure part way through can leave the module silent. Restart it and find out how
                    // it is talking now; the next pass retries the configuration.
                    warn!("GNSS: restarting the module after a failed configuration (try {} of {})", tries, CONFIG_TRIES);
                    reset.set_high();
                    Timer::after_millis(100).await;
                    reset.set_low();
                    baud = find_baud(&mut ring, &mut utx, &mut st, &mut beacon).await;
                }
            }
        }
        if !GOLDEN && st.last_frame.elapsed() >= SILENCE_LIMIT && last_reset.elapsed() >= RESET_SPACING {
            warn!("GNSS: module silent, restarting it");
            reset.set_high();
            Timer::after_millis(100).await;
            reset.set_low();
            last_reset = Instant::now();
            baud = None;
            configured = false;
            tries = 0;
        }
        if baud.is_none() {
            // Keep looking; the module may simply have been slow to power up.
            baud = find_baud(&mut ring, &mut utx, &mut st, &mut beacon).await;
        }
        if configured
            && board::TAR_RATE > 0
            && st.last_frame.elapsed() < Duration::from_secs(1)
            && st.last_tar.elapsed() >= TAR_LIMIT
            && last_tar_request.elapsed() >= TAR_LIMIT
        {
            warn!("GNSS: $PQTMTAR stopped, switching it on again");
            let on = Command::PqtmCfgMsgRateSet { name: "PQTMTAR", rate: board::TAR_RATE, version: 1 };
            send_command(&mut utx, on).await;
            last_tar_request = Instant::now();
        }
        match with_timeout(Duration::from_millis(15), ring.read(&mut buf)).await {
            Ok(Ok(n)) => st.feed(buf.get(..n).unwrap_or(&[]), now_us(), None),
            // A receive error (noise, overrun): give the rest of the system a turn.
            Ok(Err(_)) => Timer::after_millis(1).await,
            // Nothing for 15 ms: fall through to write any fix that is due.
            Err(_) => {}
        }
        st.publish_if_due();
    }
}

// ------------------------------------------------------------------ IMU

#[embassy_executor::task]
async fn imu_task(
    spi1: Peri<'static, peripherals::SPI1>,
    sck: Peri<'static, peripherals::PA5>,
    mosi: Peri<'static, peripherals::PA7>,
    miso: Peri<'static, peripherals::PA6>,
    cs: Peri<'static, peripherals::PA4>,
    int1: Peri<'static, peripherals::PC4>,
    exti4: Peri<'static, peripherals::EXTI4>,
) {
    let mut cfg = spi::Config::default();
    cfg.mode = spi::MODE_3;
    // 4 MHz is what the bench programs used; the sample rate needs far less.
    cfg.frequency = mhz(4);
    let bus = spi::Spi::new_blocking(spi1, sck, mosi, miso, cfg);
    let cs = Output::new(cs, Level::High, Speed::VeryHigh);
    let Ok(dev) = ExclusiveDevice::new_no_delay(bus, cs);
    let mut imu = Asm330::new(dev);
    let mut pin = ExtiInput::new(int1, exti4, Pull::None, Irqs);
    let mut beacon = Beacon::new(Task::Imu);
    let mut ok = false;
    let mut failures = 0_u32;
    let mut last_data = Instant::now();
    Timer::after_millis(u64::from(tel_asm330::TURN_ON_MS) + 5).await;
    loop {
        beacon.tick();
        if !ok {
            match imu.init(ImuConfig::default(), &mut Delay) {
                Ok(()) => {
                    // The first samples after switch-on are not valid: the first reads full scale on
                    // every axis and the gyroscope takes about 25 ms to settle (seen on hardware with
                    // `imu_capture`). Read and drop 60 ms of data so the window never sees them.
                    let settle_end = Instant::now() + Duration::from_millis(60);
                    while Instant::now() < settle_end {
                        beacon.tick();
                        if matches!(imu.status(), Ok(s) if s.accel_ready || s.gyro_ready) {
                            let _ = imu.read_scaled();
                        }
                        Timer::after_micros(500).await;
                    }
                    ok = true;
                    failures = 0;
                    last_data = Instant::now();
                    send_event(Event::ImuOk { ok: true });
                    info!("IMU: configured");
                }
                Err(_) => {
                    send_event(Event::ImuOk { ok: false });
                    Timer::after_millis(200).await;
                }
            }
            continue;
        }
        // Data-ready wakes us; a timeout means the line is dead, so poll instead.
        let _ = with_timeout(Duration::from_millis(50), pin.wait_for_rising_edge()).await;
        match imu.status() {
            Ok(s) if s.accel_ready || s.gyro_ready => match imu.read_scaled() {
                Ok(v) => {
                    failures = 0;
                    last_data = Instant::now();
                    with(|sh| sh.imu.add(&v));
                }
                Err(_) => failures = failures.saturating_add(1),
            },
            Ok(_) => {}
            Err(_) => failures = failures.saturating_add(1),
        }
        // Errors, or a part that answers but never has data.
        if failures >= 20 || last_data.elapsed() >= Duration::from_millis(500) {
            ok = false;
            send_event(Event::ImuOk { ok: false });
            warn!("IMU: lost, reinitialising");
        }
    }
}

// ------------------------------------------------------------------ CAN

/// Frames held per bus between the receive interrupt and the task.
const CAN_RX_DEPTH: usize = 64;

/// A CAN controller whose receive interrupt fills a queue.
#[cfg(not(feature = "golden"))]
type CanPort = can::BufferedCan<'static, 1, CAN_RX_DEPTH>;

#[cfg(not(feature = "golden"))]
fn buffer_can(
    port: can::Can<'static>,
    tx: &'static StaticCell<can::TxBuf<1>>,
    rx: &'static StaticCell<can::RxBuf<CAN_RX_DEPTH>>,
) -> CanPort {
    port.buffered(tx.init(can::TxBuf::new()), rx.init(can::RxBuf::new()))
}

/// The golden build reads the controller directly.
#[cfg(feature = "golden")]
type CanPort = can::Can<'static>;

#[cfg(feature = "golden")]
fn buffer_can(
    port: can::Can<'static>,
    _tx: &'static StaticCell<can::TxBuf<1>>,
    _rx: &'static StaticCell<can::RxBuf<CAN_RX_DEPTH>>,
) -> CanPort {
    port
}

/// Receives one bus, never transmits. CAN1 only listens. CAN2 runs in restricted operation mode:
/// it acknowledges valid frames (an Ellipse needs a listener to acknowledge it) but cannot send
/// anything.
#[embassy_executor::task(pool_size = 2)]
async fn can_task(bus: u8, mut can: CanPort) {
    let index = usize::from(bus.saturating_sub(1)).min(1);
    let mut batch = CanRawBatch::new(bus);
    let mut batch_started = Instant::now();
    let mut last_rx: Option<Instant> = None;
    let mut alive = false;
    loop {
        if let Ok(Ok(env)) = with_timeout(Duration::from_millis(25), can.read()).await {
            {
                let t = now_us();
                last_rx = Some(Instant::now());
                let (id, extended) = match env.frame.id() {
                    embedded_can::Id::Standard(s) => (u32::from(s.as_raw()), false),
                    embedded_can::Id::Extended(e) => (e.as_raw(), true),
                };
                let data = env.frame.data();
                with(|s| {
                    if let Some(c) = s.can_frames.get_mut(index) {
                        *c = c.saturating_add(1);
                    }
                    if bus == 2 {
                        tel_can::ingest(&SBG_CATALOG, &mut s.sbg, id, extended, data, t);
                    }
                });
                let mut bytes = [0_u8; 8];
                let n = data.len().min(8);
                if let (Some(dst), Some(src)) = (bytes.get_mut(..n), data.get(..n)) {
                    dst.copy_from_slice(src);
                }
                let frame = CanFrame { t_us: t, id, extended, dlc: u8::try_from(n).unwrap_or(8), data: bytes };
                if batch.is_empty() {
                    batch_started = Instant::now();
                }
                if !batch.try_push(&frame) {
                    flush_batch(&mut batch);
                    batch_started = Instant::now();
                    let _ = batch.try_push(&frame);
                }
            }
        }
        if !batch.is_empty() && batch_started.elapsed() >= Duration::from_millis(100) {
            flush_batch(&mut batch);
        }
        let now_alive = last_rx.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
        if now_alive != alive {
            alive = now_alive;
            with(|s| {
                if let Some(a) = s.can_alive.get_mut(index) {
                    *a = alive;
                }
            });
            send_event(Event::CanAlive { bus, alive });
        }
    }
}

fn flush_batch(batch: &mut CanRawBatch) {
    let mut body = [0_u8; 255];
    if let Ok(n) = batch.encode(&mut body) {
        publish(Kind::CanRaw, body.get(..n).unwrap_or(&[]));
    }
    batch.clear();
}

// ------------------------------------------------------------------ cards

/// Finished 512 byte blocks each card may have waiting.
const LOG_DEPTH: usize = 16;

/// Wait for a command while still reporting that the logger is alive.
async fn wait_cmd(card: Card, beacon: &mut Beacon) -> CardCmd {
    let signal = &CARD_CMD[card_index(card)];
    loop {
        beacon.tick();
        if let Ok(cmd) = with_timeout(Duration::from_millis(200), signal.wait()).await {
            return cmd;
        }
    }
}

/// Wait for the supervisor to ask for a new mount attempt.
async fn wait_mount(card: Card, beacon: &mut Beacon) {
    while wait_cmd(card, beacon).await != CardCmd::Mount {}
}

fn push_event(log: &mut CardLog<LOG_DEPTH>, code: u16, arg: u32) {
    let ev = LogEvent { t_us: now_us(), code, arg };
    let mut body = [0_u8; 32];
    if let Ok(n) = ev.encode(&mut body) {
        let _ = log.push(Kind::Event, body.get(..n).unwrap_or(&[]));
    }
}

/// Write the records of one session. Returns when the card can no longer be
/// written (fault, or the region is full).
async fn run_session<D: BlockDevice>(card: Card, dev: &mut D, geo: Geometry, beacon: &mut Beacon) {
    session(card, dev, geo, beacon).await;
    let index = card_index(card);
    with(|s| {
        if let Some(r) = s.recording.get_mut(index) {
            *r = false;
        }
    });
}

async fn session<D: BlockDevice>(card: Card, dev: &mut D, geo: Geometry, beacon: &mut Beacon) {
    let index = card_index(card);
    let rec = match recover(dev, geo).await {
        Ok(r) => r,
        Err(_) => return,
    };
    let Ok(mut log) = CardLog::<LOG_DEPTH>::open(geo, &rec) else { return };
    // Anything queued before the session opened belongs to no session.
    while CARD_RECS[index].try_receive().is_ok() {}
    with(|s| {
        if let Some(r) = s.recording.get_mut(index) {
            *r = true;
        }
    });

    let utc = with(|s| stamp_now(&s.clock, now_us()).utc_ms).unwrap_or(0);
    let info = SessionInfo {
        schema: SCHEMA_VERSION,
        firmware: board::FIRMWARE,
        fix_interval_ms: board::FIX_INTERVAL_MS,
        can1_bitrate: board::CAN1_BITRATE,
        can2_bitrate: board::CAN2_BITRATE,
        imu_odr_hz: board::IMU_ODR_HZ,
        t_us: now_us(),
        utc_unix_ms: utc,
    };
    let mut body = [0_u8; 64];
    if let Ok(n) = info.encode(&mut body) {
        let _ = log.push(Kind::SessionInfo, body.get(..n).unwrap_or(&[]));
    }
    push_event(&mut log, event::BOOT, RESET_CAUSE.load(Ordering::Relaxed));
    info!("card {}: session {} open", card.number(), log.session());

    let mut last_flush = Instant::now();
    loop {
        beacon.tick();
        let first = with_timeout(Duration::from_millis(200), CARD_RECS[index].receive()).await.ok();
        let mut next = first;
        while let Some(r) = next {
            beacon.tick();
            if !push_record(&mut log, dev, &r).await {
                return;
            }
            next = CARD_RECS[index].try_receive().ok();
        }
        // Bound the data at risk in a power cut: close the open block once a second.
        if last_flush.elapsed() >= Duration::from_secs(1) {
            let _ = log.flush();
            last_flush = Instant::now();
        }
        if matches!(log.service(dev).await, Service::Faulted) {
            return;
        }
    }
}

/// Append a record, writing out blocks if the ring is full. False when the
/// session can no longer continue.
async fn push_record<D: BlockDevice>(log: &mut CardLog<LOG_DEPTH>, dev: &mut D, rec: &shared::Rec) -> bool {
    for _ in 0..2 {
        match log.push(rec.kind, rec.bytes()) {
            Ok(()) => return true,
            Err(PushError::Overrun) => {
                if matches!(log.service(dev).await, Service::Faulted) {
                    return false;
                }
            }
            // Region full, faulted or closed: the session is over.
            Err(PushError::Full | PushError::Faulted | PushError::Closed) => return false,
            // A record too large for the format cannot be stored; skip it.
            Err(PushError::TooLarge) => return true,
        }
    }
    // Still full after writing: the card is too slow. Drop this record.
    true
}

/// Identity written into the header of a newly prepared card. It mixes the card's own serial
/// number (SD1 only; SD2 passes 0), its size and the time since boot, so a card that is prepared
/// again gets a different identity and blocks from its earlier use are not mistaken for new ones.
/// The device unique id is not used: reading it faulted on the first board.
fn new_card_id(seed: u32, total_blocks: u64, card: Card) -> u32 {
    let mut h = 0x811C_9DC5_u32 ^ seed ^ card.number();
    for b in now_us().to_le_bytes().iter().chain(total_blocks.to_le_bytes().iter()) {
        h = (h ^ u32::from(*b)).wrapping_mul(0x0100_0193);
    }
    h
}

/// A card that keeps the logger's heartbeat going while it is read. Following a large file's
/// FAT chain takes longer than the watchdog allows between heartbeats.
struct Beating<'a, D> {
    dev: &'a mut D,
    beacon: &'a mut Beacon,
}

impl<D: BlockDevice> BlockDevice for Beating<'_, D> {
    type Error = D::Error;

    async fn read_block(&mut self, lba: u32, buf: &mut Block) -> Result<(), D::Error> {
        self.beacon.tick();
        self.dev.read_block(lba, buf).await
    }

    async fn write_block(&mut self, lba: u32, data: &Block) -> Result<(), D::Error> {
        self.beacon.tick();
        self.dev.write_block(lba, data).await
    }
}

/// Report a card that must not be used, then wait to be asked to mount again.
async fn refuse_card(card: Card, beacon: &mut Beacon) {
    CARD_CMD[card_index(card)].reset();
    SUP_EVENTS.send(Event::CardMounted { card, ok: false }).await;
    wait_mount(card, beacon).await;
}

/// What happens on one card from mount to fault. Returns when the card must be
/// mounted again.
async fn card_cycle<D: BlockDevice>(
    card: Card,
    dev: &mut D,
    total_blocks: u64,
    id_seed: u32,
    first_mount: bool,
    beacon: &mut Beacon,
) {
    let whole = u32::try_from(total_blocks).unwrap_or(u32::MAX);
    // An ordinary FAT32 card with a TELEM.LOG file is logged to inside that file, and the PC can
    // still read the card. A blank or empty card is used as raw blocks. A card with other files
    // on it is refused.
    let found = tel_store::fat::find_log_file(&mut Beating { dev: &mut *dev, beacon: &mut *beacon }, whole).await;
    let (geo, in_file) = match found {
        Ok(LogFile::Found(file)) => {
            info!("card {}: logging into TELEM.LOG ({} MB)", card.number(), file.blocks / 2048);
            (file, true)
        }
        Ok(LogFile::Absent) => (Geometry { start_lba: 0, blocks: whole }, false),
        // Something else is on the card. Only a log of ours that already starts at block 0 is
        // carried on; anything else is somebody's files and is not touched.
        Ok(LogFile::InUse) => {
            let raw = Geometry { start_lba: 0, blocks: whole };
            if recover(&mut Beating { dev: &mut *dev, beacon: &mut *beacon }, raw).await.is_err() {
                warn!("card {}: has files but no TELEM.LOG, NOT recording and not touching it", card.number());
                return refuse_card(card, beacon).await;
            }
            (raw, false)
        }
        Ok(LogFile::Unusable(why)) => {
            warn!(
                "card {}: TELEM.LOG cannot be used ({}), card left alone: format it and run make-card.py again",
                card.number(),
                defmt::Debug2Format(&why)
            );
            return refuse_card(card, beacon).await;
        }
        Err(_) => {
            warn!("card {}: could not read the filesystem, card left alone", card.number());
            return refuse_card(card, beacon).await;
        }
    };
    let mut mounted = recover(dev, geo).await;
    // Plug and play: a card or file that has never held a log gets a log header. Every doubt
    // leaves it alone:
    // * a whole card only with `auto-prepare` and only on the first mount after power-up (a card
    //   that lost its header while logging is suspect, for example a fake-capacity card that
    //   wrapped a write onto block 0). Writing inside TELEM.LOG destroys nothing else, so every
    //   build may do that at any mount;
    // * `recover` says `NotPrepared` (a read error, or a header of another size, is not that);
    // * none of the first four blocks carries the log's magic. `NotPrepared` also covers a damaged
    //   header, a wrong format version and a card a PC re-initialised, and all of those still have
    //   hint or data blocks of ours behind them.
    let may_prepare = in_file || (cfg!(feature = "auto-prepare") && first_mount);
    if may_prepare
        && matches!(mounted, Err(tel_store::StoreError::Recovery(tel_logfmt::recovery::RecoveryError::NotPrepared)))
    {
        match tel_store::holds_log_blocks(dev, geo).await {
            Ok(false) => {
                if !in_file {
                    warn!("card {}: no log region, formatting the whole card for logging (auto-prepare)", card.number());
                }
                match tel_store::prepare(dev, geo, new_card_id(id_seed, total_blocks, card)).await {
                    Ok(()) => mounted = recover(dev, geo).await,
                    Err(_) => {
                        warn!("card {}: could not write the log header (write-protected or faulty card)", card.number());
                    }
                }
            }
            Ok(true) => warn!(
                "card {}: its log header is damaged but log blocks are still on it, so it is NOT being formatted;                  prepare it with `tel-decode prepare` if you are sure",
                card.number()
            ),
            Err(_) => warn!("card {}: could not read the first blocks, not formatting", card.number()),
        }
    }
    // Drop any retry request that arrived while this attempt was running.
    CARD_CMD[card_index(card)].reset();
    match mounted {
        Ok(r) => {
            info!("card {}: log region found, last session {}", card.number(), r.last_session);
            SUP_EVENTS.send(Event::CardMounted { card, ok: true }).await;
        }
        Err(e) => {
            warn!(
                "card {}: no usable log region ({}); run `tel-decode prepare` or fit a blank card",
                card.number(),
                defmt::Debug2Format(&e)
            );
            SUP_EVENTS.send(Event::CardMounted { card, ok: false }).await;
            wait_mount(card, beacon).await;
            return;
        }
    }
    match wait_cmd(card, beacon).await {
        CardCmd::Mount => {}
        CardCmd::Open => {
            run_session(card, dev, geo, beacon).await;
            warn!("card {}: session ended", card.number());
            SUP_EVENTS.send(Event::WriteFailed { card }).await;
            wait_mount(card, beacon).await;
        }
    }
}

#[embassy_executor::task]
async fn sd1_task(
    sdmmc1: Peri<'static, peripherals::SDMMC1>,
    clk: Peri<'static, peripherals::PC12>,
    cmd: Peri<'static, peripherals::PD2>,
    d0: Peri<'static, peripherals::PC8>,
    d1: Peri<'static, peripherals::PC9>,
    d2: Peri<'static, peripherals::PC10>,
    d3: Peri<'static, peripherals::PC11>,
) {
    let mut bus = sdmmc::Sdmmc::new_4bit(sdmmc1, Irqs, clk, cmd, d0, d1, d2, d3, Default::default());
    let mut cmd_block = sdmmc::sd::CmdBlock::new();
    let mut beacon = Beacon::new(Task::Logger);
    let mut first_mount = true;
    loop {
        let init = sdmmc::sd::StorageDevice::new_sd_card(&mut bus, &mut cmd_block, mhz(25));
        match with_timeout(Duration::from_secs(2), init).await {
            Ok(Ok(dev)) => {
                let mut card = sd::Sd1::new(dev);
                let blocks = card.size_blocks();
                let seed = card.serial();
                card_cycle(Card::Sd1, &mut card, blocks, seed, first_mount, &mut beacon).await;
                first_mount = false;
            }
            Ok(Err(_)) | Err(_) => {
                warn!("card 1: did not initialise");
                SUP_EVENTS.send(Event::CardMounted { card: Card::Sd1, ok: false }).await;
                wait_mount(Card::Sd1, &mut beacon).await;
            }
        }
    }
}

#[embassy_executor::task]
async fn sd2_task(
    spi2: Peri<'static, peripherals::SPI2>,
    sck: Peri<'static, peripherals::PB2>,
    mosi: Peri<'static, peripherals::PB15>,
    miso: Peri<'static, peripherals::PB14>,
    cs: Peri<'static, peripherals::PB0>,
) {
    let mut cfg = spi::Config::default();
    cfg.mode = spi::MODE_0;
    cfg.frequency = khz(400);
    let mut bus = spi::Spi::new_blocking(spi2, sck, mosi, miso, cfg);
    // The card needs 74 clocks at a low rate with chip select high before the first command.
    let _ = bus.blocking_write(&[0xFF_u8; 10]);
    let cs = Output::new(cs, Level::High, Speed::VeryHigh);
    let Ok(dev) = ExclusiveDevice::new_no_delay(bus, cs);
    let mut card = sd::Sd2::new(dev, Delay);
    let mut beacon = Beacon::new(Task::Logger);
    let mut first_mount = true;
    loop {
        // Identification needs the slow clock and 74 clocks with chip select high. The first pass
        // already has them; after a fault or a card swap the bus is still at the data rate.
        card.with_spi(|d| {
            let mut slow = spi::Config::default();
            slow.mode = spi::MODE_0;
            slow.frequency = khz(400);
            let _ = d.bus_mut().set_config(&slow);
            let _ = d.bus_mut().blocking_write(&[0xFF_u8; 10]);
        });
        card.mark_uninit();
        match card.size_blocks() {
            Ok(blocks) => {
                // Identification is done: raise the clock for data.
                let mut fast = spi::Config::default();
                fast.mode = spi::MODE_0;
                fast.frequency = mhz(12);
                card.with_spi(|d| {
                    let _ = d.bus_mut().set_config(&fast);
                });
                card_cycle(Card::Sd2, &mut card, blocks, 0, first_mount, &mut beacon).await;
                first_mount = false;
            }
            Err(_) => {
                warn!("card 2: did not initialise");
                SUP_EVENTS.send(Event::CardMounted { card: Card::Sd2, ok: false }).await;
                wait_mount(Card::Sd2, &mut beacon).await;
            }
        }
    }
}

// ------------------------------------------------------------------ LED

/// The one LED used: LED2, the GNSS position (channel 1 on both drivers).
const LOCK_LED_CHANNEL: u8 = 1;
/// Half a bit on the LED bus: 500 us, about 1 kHz.
const LED_HALF: Duration = Duration::from_micros(500);

/// The LED drivers' I2C bus, bit-banged. On the first board SDA has a poor connection: normal
/// I2C gets no answer, while a very slow clock with SDA driven push-pull does reach the drivers.
/// So the writes are blind (acknowledges are not checked) and are repeated to heal any bad one.
struct LedBus {
    scl: Flex<'static>,
    sda: Flex<'static>,
}

impl LedBus {
    fn drive(&mut self, high: bool) {
        self.sda.set_level(if high { Level::High } else { Level::Low });
        self.sda.set_as_output(Speed::Low);
    }

    async fn clock(&mut self) {
        Timer::after(LED_HALF).await;
        self.scl.set_high();
        Timer::after(LED_HALF).await;
        self.scl.set_low();
        Timer::after(LED_HALF).await;
    }

    /// One write transaction. SDA is released for each acknowledge bit.
    async fn write(&mut self, bytes: &[u8]) {
        self.drive(true);
        self.scl.set_high();
        Timer::after(LED_HALF).await;
        self.drive(false); // start
        Timer::after(LED_HALF).await;
        self.scl.set_low();
        for &byte in bytes {
            for bit in (0..8).rev() {
                self.drive((byte >> bit) & 1 == 1);
                self.clock().await;
            }
            self.sda.set_as_input(Pull::Up);
            self.clock().await;
        }
        self.drive(false);
        Timer::after(LED_HALF).await;
        self.scl.set_high();
        Timer::after(LED_HALF).await;
        self.drive(true); // stop
        Timer::after(LED_HALF).await;
    }

    /// Set one driver: the lock LED's die lit or dark, every other output off.
    async fn set(&mut self, address: u8, lit: bool) {
        let level = if lit { board::LED_LEVEL } else { 0 };
        let outputs = if lit { 0b10 << (2 * LOCK_LED_CHANNEL) } else { 0 };
        // MODE1 = 0 turns the oscillator on; then this channel's duty and the output modes.
        self.write(&[address << 1, 0x00, 0x00]).await;
        self.write(&[address << 1, 0x02 + LOCK_LED_CHANNEL, level]).await;
        self.write(&[address << 1, 0x80 | 0x0C, outputs, 0x00]).await;
    }
}

/// LED2 is red without a GNSS fix and green with one. It is solid while a session is being
/// recorded and blinks when nothing is. Dark means this task is not running: no power, or the
/// golden logger (which leaves the LEDs alone).
#[embassy_executor::task]
async fn led_task(mut bus: LedBus, mut reset: Output<'static>) {
    let (red, green) = match board::RED_BANK {
        Bank::Pin1 => (0x40_u8, 0x41_u8),
        Bank::Pin3 => (0x41, 0x40),
    };
    reset.set_low();
    Timer::after_millis(10).await;
    reset.set_high();
    Timer::after_millis(10).await;
    let mut phase = false;
    loop {
        let locked = GPS_LOCK.load(Ordering::Relaxed);
        let recording = with(|s| s.recording.contains(&true));
        phase = !phase;
        // Dark die first, so the two are never lit together.
        let (off, on) = if locked { (red, green) } else { (green, red) };
        bus.set(off, false).await;
        // Solid while recording; blinking means nothing is being written to a card.
        bus.set(on, recording || phase).await;
        Timer::after_millis(500).await;
    }
}

// ------------------------------------------------------------------ supervisor, watchdog

fn apply_action(a: Action) {
    match a {
        Action::StartGnssSetup => GNSS_START.signal(()),
        Action::RetryMount(card) => CARD_CMD[card_index(card)].signal(CardCmd::Mount),
        Action::OpenSession(card) => CARD_CMD[card_index(card)].signal(CardCmd::Open),
        Action::LogEvent { code, arg } => {
            let ev = LogEvent { t_us: now_us(), code, arg };
            let mut body = [0_u8; 32];
            if let Ok(n) = ev.encode(&mut body) {
                publish(Kind::Event, body.get(..n).unwrap_or(&[]));
            }
        }
    }
}

/// Race timing: log from the moment a card is ready, never wait for GNSS, and keep
/// retrying whatever is missing.
fn supervisor_config() -> SupConfig {
    SupConfig {
        boot_wait_ms: 5_000,
        setup_wait_ms: 0,
        fix_wait_ms: 0,
        fault_retry_ms: 2_000,
        absent_retry_ms: 10_000,
        ..SupConfig::default()
    }
}

#[embassy_executor::task]
async fn supervisor_task(mut wdg: IndependentWatchdog<'static, peripherals::IWDG>) {
    let mut sup = Supervisor::new(supervisor_config());
    let mut beacon = Beacon::new(Task::Supervisor);
    let mut last_overruns = 0_u32;
    let mut confirmed = false;
    wdg.pet();
    for a in sup.step(Event::Tick { now_ms: now_ms() }).iter() {
        apply_action(a);
    }
    loop {
        // Wake for an event, or after 100 ms for the periodic tick.
        let first = match select(SUP_EVENTS.receive(), Timer::after_millis(100)).await {
            Either::First(ev) => Some(ev),
            Either::Second(()) => None,
        };
        let mut pending = first;
        while let Some(ev) = pending {
            for a in sup.step(ev).iter() {
                apply_action(a);
            }
            pending = SUP_EVENTS.try_receive().ok();
        }
        beacon.tick();
        let now = now_ms();
        for a in sup.step(Event::Tick { now_ms: now }).iter() {
            apply_action(a);
        }

        // Flags every sample should carry.
        let mut f = 0_u32;
        if sup.no_fix_start() {
            f |= flags::NO_FIX_START;
        }
        if sup.card_state(Card::Sd1) == CardState::Faulted || sup.card_state(Card::Sd2) == CardState::Faulted {
            f |= flags::CARD_FAULT;
        }
        let overruns = sup.overruns();
        if overruns != last_overruns {
            f |= flags::OVERRUN;
            last_overruns = overruns;
        }
        with(|s| s.ext_flags = f);

        if sup.should_kick_watchdog(now) {
            wdg.pet();
            if !confirmed && now >= HEALTHY_AFTER_MS {
                confirm_healthy();
                confirmed = true;
                info!("healthy for {} s", HEALTHY_AFTER_MS / 1000);
            }
        }
        #[cfg(feature = "crash-test")]
        if now >= 20_000 {
            panic!("crash-test build: deliberate panic");
        }
        #[cfg(feature = "hang-test")]
        if now >= 20_000 {
            warn!("hang-test build: hanging on purpose");
            loop {
                cortex_m::asm::nop();
            }
        }
    }
}

// ------------------------------------------------------------------ main

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let hse_ok = board::probe_hse();
    let p = embassy_stm32::init(board::clock_config(hse_ok));
    // The watchdog first, so that a hang anywhere in start-up also ends in a reset.
    let mut wdg = IndependentWatchdog::new(p.IWDG, 3_000_000);
    wdg.unleash();
    let cause = read_reset_cause();
    RESET_CAUSE.store(cause, Ordering::Relaxed);
    info!(
        "telemetry {} starting (crystal {}, reset cause {})",
        if GOLDEN { "GOLDEN fallback logger" } else { "logger" },
        if hse_ok { "ok" } else { "FAILED, using internal oscillator" },
        cause
    );

    // The GNSS lock LED, driven by `led_task`.
    let led_reset = Output::new(p.PB5, Level::Low, Speed::Low);
    let mut scl = Flex::new(p.PA8);
    scl.set_high();
    scl.set_as_input_output(Speed::Low); // open drain, R24 pulls it up
    let led_bus = LedBus { scl, sda: Flex::new(p.PB4) };

    // CAN: receive only. CAN1 (the car) is in bus monitoring mode: it never drives the bus, not
    // even to acknowledge. CAN2 acknowledges, which the Ellipse needs. SIL (PA10) low keeps the
    // CAN2 transceiver in normal mode (polarity unverified).
    let sil = Output::new(p.PA10, Level::Low, Speed::Low);
    core::mem::forget(sil);
    static TX1: StaticCell<can::TxBuf<1>> = StaticCell::new();
    static RX1: StaticCell<can::RxBuf<CAN_RX_DEPTH>> = StaticCell::new();
    static TX2: StaticCell<can::TxBuf<1>> = StaticCell::new();
    static RX2: StaticCell<can::RxBuf<CAN_RX_DEPTH>> = StaticCell::new();
    let mut c1 = can::CanConfigurator::new(p.FDCAN1, p.PB8, p.PB7, Irqs);
    c1.set_bitrate(board::CAN1_BITRATE);
    let can1 = buffer_can(c1.start(can::OperatingMode::BusMonitoringMode), &TX1, &RX1);
    let mut c2 = can::CanConfigurator::new(p.FDCAN2, p.PB12, p.PB13, Irqs);
    c2.set_bitrate(board::CAN2_BITRATE);
    let can2 = buffer_can(c2.start(can::OperatingMode::RestrictedOperationMode), &TX2, &RX2);

    // The card detect pins are not used: a mount attempt shows whether a card is there.
    let _ = Input::new(p.PC7, Pull::Up);
    let _ = Input::new(p.PB1, Pull::Up);

    // High priority executor: sensors, supervisor, watchdog.
    interrupt::UART5.set_priority(Priority::P6);
    let high = EXECUTOR_HIGH.start(interrupt::UART5);
    high.spawn(supervisor_task(wdg).unwrap());
    high.spawn(pps_task(p.TIM1, p.PA9).unwrap());
    high.spawn(gnss_task(p.UART4, p.PA1, p.PA0, p.GPDMA1_CH0, p.GPDMA1_CH1, p.PC6).unwrap());
    high.spawn(imu_task(p.SPI1, p.PA5, p.PA7, p.PA6, p.PA4, p.PC4, p.EXTI4).unwrap());
    high.spawn(can_task(1, can1).unwrap());
    high.spawn(can_task(2, can2).unwrap());

    // Middle executor: the SDMMC card, below the sensors.
    interrupt::USART6.set_priority(Priority::P10);
    let mid = EXECUTOR_MID.start(interrupt::USART6);
    mid.spawn(sd1_task(p.SDMMC1, p.PC12, p.PD2, p.PC8, p.PC9, p.PC10, p.PC11).unwrap());

    // Thread mode: the blocking card and the blocking LED bus. The golden build uses neither.
    if GOLDEN {
        let _ = SUP_EVENTS.try_send(Event::CardMounted { card: Card::Sd2, ok: false });
        core::mem::forget((led_bus, led_reset));
    } else {
        spawner.spawn(sd2_task(p.SPI2, p.PB2, p.PB15, p.PB14, p.PB0).unwrap());
        spawner.spawn(led_task(led_bus, led_reset).unwrap());
    }
}
