//! IMU capture test.
//!
//! Reads the ASM330LHHX over SPI1 for a few seconds, keeps every sample in a
//! buffer in the MCU's RAM, then prints a summary and the whole buffer as CSV
//! over RTT. Nothing is written to the SD cards or to flash, so it is safe on a
//! board whose other peripherals are untested.
//!
//! Keep the board flat and still for the capture. To see the sensor respond,
//! tilt or tap the board while it runs.
//!
//! Run: `cargo run --release --bin imu_capture` (probe on J12, board powered).
//! CSV columns: t_us, ax, ay, az (micro-g), gx, gy, gz (milli-deg/s), temp (0.01 C).

#![no_std]
#![no_main]

use board::{clock_config, probe_hse};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::spi;
use embassy_stm32::time::mhz;
use embassy_time::{Delay, Instant, Timer};
use embedded_hal_bus::spi::ExclusiveDevice;
use tel_asm330::{Asm330, Config as ImuConfig, Scaled, WHO_AM_I_VALUE};
use {defmt_rtt as _, panic_probe as _};

#[path = "../board.rs"]
#[allow(dead_code)]
mod board;

/// Samples kept in RAM (about 2 s at 416 Hz, 28 bytes each plus a timestamp).
const CAPACITY: usize = 832;

#[derive(Clone, Copy)]
struct Sample {
    t_us: u32,
    v: Scaled,
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let hse_ok = probe_hse();
    let p = embassy_stm32::init(clock_config(hse_ok));
    info!("ANUFS telemetry IMU capture");
    if !hse_ok {
        warn!("24 MHz crystal did not start; running from the internal oscillator");
    }

    // Give the IMU time to finish its power-up.
    Timer::after_millis(60).await;

    let mut cfg = spi::Config::default();
    cfg.mode = spi::MODE_3;
    cfg.frequency = mhz(4);
    let bus = spi::Spi::new_blocking(p.SPI1, p.PA5, p.PA7, p.PA6, cfg);
    let cs = Output::new(p.PA4, Level::High, Speed::VeryHigh);
    let Ok(dev) = ExclusiveDevice::new_no_delay(bus, cs);
    let mut imu = Asm330::new(dev);
    let mut delay = Delay;

    match imu.who_am_i() {
        Ok(id) if id == WHO_AM_I_VALUE => info!("WHO_AM_I = {=u8:#04x} (expected 0x6b)", id),
        Ok(id) => {
            warn!("WHO_AM_I = {=u8:#04x}, expected 0x6b: check SPI1 wiring, CS PA4, U3 soldering", id);
            loop {
                Timer::after_secs(1).await;
            }
        }
        Err(_) => {
            warn!("SPI error reading WHO_AM_I");
            loop {
                Timer::after_secs(1).await;
            }
        }
    }
    if imu.init(ImuConfig::default(), &mut delay).is_err() {
        warn!("IMU configuration failed or did not read back");
        loop {
            Timer::after_secs(1).await;
        }
    }
    info!("IMU configured (+/-16 g, 2000 dps, 416 Hz); capturing {} samples", CAPACITY);

    let mut buf = [Sample { t_us: 0, v: Scaled { accel_micro_g: [0; 3], gyro_mdps: [0; 3], temp_centi_c: 0 } }; CAPACITY];
    let mut n = 0_usize;
    let mut read_errors = 0_u32;
    let start = Instant::now();
    let deadline = start + embassy_time::Duration::from_secs(5);
    while n < CAPACITY && Instant::now() < deadline {
        match imu.status() {
            Ok(s) if s.accel_ready && s.gyro_ready => match imu.read_scaled() {
                Ok(v) => {
                    let t_us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
                    if let Some(slot) = buf.get_mut(n) {
                        *slot = Sample { t_us, v };
                        n += 1;
                    }
                }
                Err(_) => read_errors = read_errors.saturating_add(1),
            },
            Ok(_) => {}
            Err(_) => read_errors = read_errors.saturating_add(1),
        }
        Timer::after_micros(200).await;
    }

    let got = buf.get(..n).unwrap_or(&[]);
    let elapsed_us = got.last().map_or(0, |s| s.t_us);
    info!("captured {} samples in {} us, {} read errors", n, elapsed_us, read_errors);
    if n >= 2 {
        // Rate over the captured span.
        let span = u64::from(elapsed_us).saturating_sub(got.first().map_or(0, |s| u64::from(s.t_us)));
        let rate_mhz = u64::try_from(n.saturating_sub(1)).unwrap_or(0).saturating_mul(1_000_000_000).checked_div(span).unwrap_or(0);
        info!("average output rate {} mHz (416000 expected)", rate_mhz);
    }

    // Per-axis mean, min and max.
    if n > 0 {
        let count = i64::try_from(n).unwrap_or(1);
        let mut sum = [0_i64; 6];
        let mut min = [i32::MAX; 6];
        let mut max = [i32::MIN; 6];
        for s in got {
            let axes = [
                s.v.accel_micro_g[0],
                s.v.accel_micro_g[1],
                s.v.accel_micro_g[2],
                s.v.gyro_mdps[0],
                s.v.gyro_mdps[1],
                s.v.gyro_mdps[2],
            ];
            for (i, a) in axes.iter().enumerate() {
                if let (Some(sm), Some(mn), Some(mx)) = (sum.get_mut(i), min.get_mut(i), max.get_mut(i)) {
                    *sm = sm.saturating_add(i64::from(*a));
                    *mn = (*mn).min(*a);
                    *mx = (*mx).max(*a);
                }
            }
        }
        let names = ["ax ug", "ay ug", "az ug", "gx mdps", "gy mdps", "gz mdps"];
        for i in 0..6 {
            let mean = sum.get(i).copied().unwrap_or(0).checked_div(count).unwrap_or(0);
            info!(
                "{}: mean {} min {} max {}",
                names.get(i).copied().unwrap_or("?"),
                mean,
                min.get(i).copied().unwrap_or(0),
                max.get(i).copied().unwrap_or(0)
            );
        }
        let temp = got.last().map_or(0, |s| s.v.temp_centi_c);
        info!("temperature {} (0.01 C)", temp);
    }

    info!("CSV t_us,ax,ay,az,gx,gy,gz,temp");
    for s in got {
        info!(
            "{},{},{},{},{},{},{},{}",
            s.t_us,
            s.v.accel_micro_g[0],
            s.v.accel_micro_g[1],
            s.v.accel_micro_g[2],
            s.v.gyro_mdps[0],
            s.v.gyro_mdps[1],
            s.v.gyro_mdps[2],
            s.v.temp_centi_c
        );
        // Let the probe drain the RTT buffer so no lines are dropped.
        Timer::after_millis(2).await;
    }
    info!("done; reset the board to capture again");
    loop {
        Timer::after_secs(1).await;
    }
}
