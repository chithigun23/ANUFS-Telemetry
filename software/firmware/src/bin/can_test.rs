//! CAN transceiver test for a board with no CAN bus connected.
//!
//! For each of the two TCAN337 transceivers (U4 on CAN1, U7 on CAN2):
//! 1. Pin level: with nothing on the bus, TXD is driven dominant for 100 us and
//!    RXD must follow it down and come back up. This goes through the
//!    transceiver and the open bus lines, and does not use the FDCAN peripheral.
//!    The FAULT pin level is printed too (its polarity is still unverified).
//! 2. Controller: FDCAN is put in normal mode and sends one frame. Nobody
//!    acknowledges it, so the last error code must be ACK error (3) and never
//!    bit error (4, 5). A bit error means the TX to RX loop is broken.
//!
//! This does not test the bus connectors J4 and J5 or real bus levels: that needs
//! J4 joined to J5 (see the `can.cross` check in `bringup`). The GNSS modules are
//! covered by `gnss_test`.
//!
//! Nothing is written to the SD cards or flash. Run:
//! `cargo run --release --bin can_test` (probe on J12, board powered).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::info;
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Input, Level, Output, Pin, Pull, Speed};
use embassy_stm32::{bind_interrupts, can, pac, peripherals, Peri};
use embassy_time::{block_for, Duration, Timer};
use tel_selftest::{Detail, Outcome};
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

fn show(name: &str, res: (Outcome, Detail)) {
    let tag = match res.0 {
        Outcome::Pass => "PASS",
        Outcome::Fail => "FAIL",
        Outcome::Skip => "SKIP",
        Outcome::Info => "INFO",
    };
    info!("[{}] {} - {}", tag, name, res.1.as_str());
}

// ------------------------------------------------------------------ CAN

/// Drive TXD dominant briefly and see RXD follow, with no FDCAN peripheral involved.
async fn pin_check<'a>(name: &str, txd: Peri<'a, impl Pin>, rxd: Peri<'a, impl Pin>, flt: Peri<'a, impl Pin>) {
    let flt = Input::new(flt, Pull::Up);
    let rxd = Input::new(rxd, Pull::None);
    let mut txd = Output::new(txd, Level::High, Speed::High);
    Timer::after_millis(5).await;
    let idle_high = rxd.is_high();
    info!(
        "{}: RXD idles {}, FAULT pin reads {} (assumed active low; unverified)",
        name,
        if idle_high { "high (ok)" } else { "LOW" },
        if flt.is_high() { "high (no fault)" } else { "LOW (fault)" }
    );
    let (mut followed, mut released) = (0_u32, 0_u32);
    for _ in 0..5 {
        txd.set_low();
        block_for(Duration::from_micros(100));
        if rxd.is_low() {
            followed += 1;
        }
        txd.set_high();
        block_for(Duration::from_micros(100));
        if rxd.is_high() {
            released += 1;
        }
        Timer::after_millis(2).await;
    }
    let res = if !idle_high {
        (Outcome::Fail, "RXD low with TXD recessive: transceiver stuck, in silent mode, or RXD shorted low")
    } else if followed == 5 && released == 5 {
        (Outcome::Pass, "RXD follows TXD through the transceiver (5 of 5 pulses)")
    } else if followed == 0 {
        (Outcome::Fail, "RXD never went low when TXD was driven dominant: check TXD, VCC, S pin and the CANH/CANL joints")
    } else {
        (Outcome::Fail, "RXD followed TXD only partly: marginal joint or loaded bus")
    };
    info!("{}: pulses followed {}/5, released {}/5", name, followed, released);
    show(name, (res.0, Detail::text(res.1)));
}

/// Send one frame with no other node on the bus and read the last error code repeatedly.
async fn fdcan_check(name: &str, bus: &mut can::Can<'_>, regs: pac::can::Fdcan) {
    let Ok(frame) = can::frame::Frame::new_standard(0x321, &[1, 2, 3, 4, 5, 6, 7, 8]) else { return };
    let _ = regs.psr().read(); // reading sets LEC to "no change"
    let _ = bus.write(&frame).await;
    let mut seen = [0_u32; 8];
    for _ in 0..200 {
        block_for(Duration::from_micros(50));
        let l = usize::from(regs.psr().read().lec().to_bits());
        if let Some(c) = seen.get_mut(l) {
            *c += 1;
        }
    }
    let ecr = regs.ecr().read();
    let psr = regs.psr().read();
    info!(
        "{}: LEC counts ack {} bit1 {} bit0 {} crc {} form {} stuff {}; TEC {} REC {} error-passive {} bus-off {}",
        name,
        seen.get(3).copied().unwrap_or(0),
        seen.get(4).copied().unwrap_or(0),
        seen.get(5).copied().unwrap_or(0),
        seen.get(6).copied().unwrap_or(0),
        seen.get(2).copied().unwrap_or(0),
        seen.get(1).copied().unwrap_or(0),
        ecr.tec(),
        ecr.rec(),
        psr.ep(),
        psr.bo()
    );
    let ack = seen.get(3).copied().unwrap_or(0);
    let bit = seen.get(4).copied().unwrap_or(0).saturating_add(seen.get(5).copied().unwrap_or(0));
    let res = if bit > 0 {
        (Outcome::Fail, "bit errors: the controller does not read back what it sends (RXD or TXD path, or the transceiver)")
    } else if ack > 0 {
        (Outcome::Pass, "frame reaches the bus and reads back; only ACK errors, as expected with no other node")
    } else {
        (Outcome::Fail, "no transmit attempt seen (controller not started, TXD pin not muxed)")
    };
    show(name, (res.0, Detail::text(res.1)));
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let mut p = embassy_stm32::init(clock_config(hse_ok));
    // Time to attach the log reader after a flash done with another tool.
    Timer::after_secs(6).await;
    info!("ANUFS telemetry CAN test (no bus)");

    // CAN2 transceiver S pin: low is normal mode. CAN1's S pin is tied low by R23.
    let _sil = Output::new(p.PA10, Level::Low, Speed::Low);
    Timer::after_millis(5).await;

    pin_check("can1.pins (U4)", p.PB7.reborrow(), p.PB8.reborrow(), p.PB6.reborrow()).await;
    pin_check("can2.pins (U7)", p.PB13.reborrow(), p.PB12.reborrow(), p.PB10.reborrow()).await;

    {
        let mut cfg = can::CanConfigurator::new(p.FDCAN1.reborrow(), p.PB8.reborrow(), p.PB7.reborrow(), Irqs);
        cfg.set_bitrate(500_000);
        let mut bus = cfg.into_normal_mode();
        fdcan_check("can1.ctrl (U4)", &mut bus, pac::FDCAN1).await;
    }
    {
        let mut cfg = can::CanConfigurator::new(p.FDCAN2.reborrow(), p.PB12.reborrow(), p.PB13.reborrow(), Irqs);
        cfg.set_bitrate(500_000);
        let mut bus = cfg.into_normal_mode();
        fdcan_check("can2.ctrl (U7)", &mut bus, pac::FDCAN2).await;
    }

    info!("done");
    loop {
        Timer::after_secs(1).await;
    }
}
