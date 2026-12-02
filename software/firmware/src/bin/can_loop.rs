//! Buffered CAN receive check, using each controller's internal loopback.
//!
//! The logger reads both buses through the interrupt-filled `BufferedCan` queue.
//! This sends frames to itself through that same path: one at a time, then in
//! bursts that sit in the queue before being read. In internal loopback the RX
//! pin is disconnected and TX stays recessive, so nothing reaches the bus.
//!
//! It does NOT check the transceivers, connectors or the bit rate against a real
//! bus. Flashing it overwrites the boot loader: run `python flash.py` afterwards.
//! Run: `cargo run --release --bin can_loop`.

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::info;
use embassy_executor::Spawner;
use embassy_stm32::{bind_interrupts, can, peripherals};
use embassy_time::{with_timeout, Duration, Timer};
use static_cell::StaticCell;
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
    FDCAN2_IT0 => can::IT0InterruptHandler<peripherals::FDCAN2>;
    FDCAN2_IT1 => can::IT1InterruptHandler<peripherals::FDCAN2>;
});

const DEPTH: usize = 64;
const SINGLES: u32 = 1000;
const BURSTS: u32 = 20;
const BURST: u32 = 48;

type Port = can::BufferedCan<'static, 1, DEPTH>;

/// Frame number `n`: alternating standard and extended identifiers, payload = `n`.
fn frame(n: u32) -> Option<can::frame::Frame> {
    let b = n.to_le_bytes();
    let data = [b[0], b[1], b[2], b[3], !b[0], !b[1], !b[2], !b[3]];
    if n % 2 == 0 {
        can::frame::Frame::new_standard((n % 0x700) as u16, &data).ok()
    } else {
        can::frame::Frame::new_extended(0x0100_0000 + n, &data).ok()
    }
}

/// True if the next received frame is number `n`.
async fn expect(bus: &mut Port, n: u32) -> bool {
    let Ok(Ok(env)) = with_timeout(Duration::from_millis(100), bus.read()).await else { return false };
    let Some(want) = frame(n) else { return false };
    env.frame.id() == want.id() && env.frame.data() == want.data()
}

async fn check(name: &str, bus: &mut Port) {
    let mut singles = 0_u32;
    for n in 0..SINGLES {
        let Some(f) = frame(n) else { continue };
        bus.write(f).await;
        if !expect(bus, n).await {
            break;
        }
        singles += 1;
    }
    let mut burst = 0_u32;
    'bursts: for k in 0..BURSTS {
        let first = SINGLES + k * BURST;
        for n in first..first + BURST {
            let Some(f) = frame(n) else { continue };
            bus.write(f).await;
            // Slower than one frame time, so the single TX slot keeps its order.
            Timer::after_micros(300).await;
        }
        for n in first..first + BURST {
            if !expect(bus, n).await {
                break 'bursts;
            }
            burst += 1;
        }
    }
    let pass = singles == SINGLES && burst == BURSTS * BURST;
    info!(
        "[{}] {}: {}/{} single frames, {}/{} burst frames",
        if pass { "PASS" } else { "FAIL" },
        name,
        singles,
        SINGLES,
        burst,
        BURSTS * BURST
    );
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    info!("buffered CAN loopback check (crystal {})", if hse_ok { "ok" } else { "FAILED" });

    static TX1: StaticCell<can::TxBuf<1>> = StaticCell::new();
    static RX1: StaticCell<can::RxBuf<DEPTH>> = StaticCell::new();
    static TX2: StaticCell<can::TxBuf<1>> = StaticCell::new();
    static RX2: StaticCell<can::RxBuf<DEPTH>> = StaticCell::new();

    let mut c1 = can::CanConfigurator::new(p.FDCAN1, p.PB8, p.PB7, Irqs);
    c1.set_bitrate(board::CAN1_BITRATE);
    let mut bus1 = c1
        .start(can::OperatingMode::InternalLoopbackMode)
        .buffered(TX1.init(can::TxBuf::new()), RX1.init(can::RxBuf::new()));
    let mut c2 = can::CanConfigurator::new(p.FDCAN2, p.PB12, p.PB13, Irqs);
    c2.set_bitrate(board::CAN2_BITRATE);
    let mut bus2 = c2
        .start(can::OperatingMode::InternalLoopbackMode)
        .buffered(TX2.init(can::TxBuf::new()), RX2.init(can::RxBuf::new()));

    check("can1", &mut bus1).await;
    check("can2", &mut bus2).await;
    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
