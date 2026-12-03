#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    missing_docs
)]
//! One record per fix.

use proptest::prelude::*;
use tel_core::clock::PpsClock;
use tel_core::epoch::{stamp_epoch, stamp_now, time_of_day_ms, Epoch, Epochs, DEADLINE_US};
use tel_nmea::{parse, Gga, Message, Rmc, Sentence, Tar};

fn msg(body: &str) -> Message {
    parse(&Sentence::new(body.as_bytes())).unwrap()
}

fn hms(tod_ms: u32) -> String {
    let (s, ms) = (tod_ms / 1000, tod_ms % 1000);
    format!("{:02}{:02}{:02}.{ms:03}", s / 3600, s / 60 % 60, s % 60)
}

fn gga(tod: u32) -> Gga {
    match msg(&format!("GNGGA,{},3000.000000,S,15000.000000,E,1,28,0.67,54.481,M,-0.337,M,,", hms(tod))) {
        Message::Gga(g) => g,
        m => panic!("{m:?}"),
    }
}

fn rmc(tod: u32) -> Rmc {
    match msg(&format!("GNRMC,{},A,3000.000000,S,15000.000000,E,0.00,237.67,031226,,,A,V", hms(tod))) {
        Message::Rmc(r) => r,
        m => panic!("{m:?}"),
    }
}

fn tar(tod: u32) -> Tar {
    match msg(&format!("PQTMTAR,1,{},4,,0.860,1.124780,,50.968541,0.254125,,0.012547,21", hms(tod))) {
        Message::Tar(t) => t,
        m => panic!("{m:?}"),
    }
}

const T: u32 = 9 * 3_600_000;

/// Feed one fix's sentences and return what leaves.
fn fix(e: &mut Epochs, n: u32, at: u64, with_tar: bool, out: &mut Vec<Epoch>) {
    let tod = T + n * 100;
    out.extend(e.on_gga(gga(tod), at));
    out.extend(e.pop_ready(at));
    out.extend(e.on_rmc(rmc(tod), at + 2_000));
    out.extend(e.pop_ready(at + 2_000));
    if with_tar {
        e.on_tar(tar(tod), at + 20_000);
        out.extend(e.pop_ready(at + 20_000));
    }
}

#[test]
fn one_record_per_fix_with_its_own_sentences() {
    for with_tar in [false, true] {
        let mut e = Epochs::new();
        let mut out = Vec::new();
        for n in 0..200 {
            fix(&mut e, n, u64::from(n) * 100_000, with_tar, &mut out);
        }
        // The very first fix cannot know a heading will follow.
        assert_eq!(out.len(), 200);
        for (n, r) in out.iter().enumerate().skip(1) {
            let tod = T + n as u32 * 100;
            assert_eq!(r.tod_ms, tod);
            assert_eq!(time_of_day_ms(r.gga.unwrap().time.unwrap()), tod);
            assert_eq!(time_of_day_ms(r.rmc.unwrap().time.unwrap()), tod);
            assert_eq!(r.tar.map(|t| time_of_day_ms(t.time.unwrap())), with_tar.then_some(tod));
        }
    }
}

#[test]
fn a_heading_one_fix_late_joins_its_own_fix() {
    let mut e = Epochs::new();
    let mut out = Vec::new();
    e.on_tar(tar(T - 100), 0); // headings are expected
    for n in 0..20_u32 {
        let at = u64::from(n) * 100_000 + 1_000;
        out.extend(e.on_gga(gga(T + n * 100), at));
        out.extend(e.on_rmc(rmc(T + n * 100), at));
        out.extend(e.pop_ready(at));
        if n > 0 {
            e.on_tar(tar(T + (n - 1) * 100), at + 5_000);
            out.extend(e.pop_ready(at + 5_000));
        }
    }
    assert_eq!(out.len(), 19);
    for r in &out {
        assert_eq!(time_of_day_ms(r.tar.unwrap().time.unwrap()), r.tod_ms);
    }
}

#[test]
fn a_heading_with_the_rovers_own_time_joins_the_waiting_fix() {
    // Without GNSS time the rover counts from its own start.
    let mut e = Epochs::new();
    let mut out = Vec::new();
    for n in 0..20_u32 {
        let at = u64::from(n) * 100_000;
        out.extend(e.on_gga(gga(T + n * 100), at));
        out.extend(e.on_rmc(rmc(T + n * 100), at));
        e.on_tar(tar(287_312 + n * 100), at + 20_000);
        out.extend(e.pop_ready(at + 20_000));
    }
    assert_eq!(out.len(), 20);
    assert!(out.iter().all(|r| r.tar.is_some()));
}

#[test]
fn a_lost_sentence_waits_for_the_deadline_and_borrows_nothing() {
    let mut e = Epochs::new();
    assert_eq!(e.on_rmc(rmc(T), 1_000), None);
    assert_eq!(e.pop_ready(1_000 + DEADLINE_US - 1), None);
    let r = e.pop_ready(1_000 + DEADLINE_US).unwrap();
    assert!(r.gga.is_none() && r.rmc.is_some() && r.tar.is_none());
    // Its GGA arriving afterwards does not make a second record.
    assert_eq!(e.on_gga(gga(T), 400_000), None);
    assert_eq!(e.pop_ready(1_000_000), None);
    assert_eq!(e.dropped(), 1);
}

#[test]
fn a_third_fix_pushes_out_the_oldest() {
    let mut e = Epochs::new();
    e.on_gga(gga(T), 0);
    e.on_gga(gga(T + 100), 1);
    assert_eq!(e.on_gga(gga(T + 200), 2).unwrap().tod_ms, T);
}

#[test]
fn midnight_and_a_clock_set_back_carry_on() {
    let mut e = Epochs::new();
    let mut times = Vec::new();
    // Across midnight, then 2 s back (a leap second correction).
    for tod in [86_399_800, 86_399_900, 0, 100, 86_398_200, 86_398_300] {
        times.extend(e.on_gga(gga(tod), 0).map(|r| r.tod_ms));
        e.on_rmc(rmc(tod), 0);
        times.extend(e.pop_ready(0).map(|r| r.tod_ms));
    }
    assert_eq!(times, [86_399_800, 86_399_900, 0, 100, 86_398_200, 86_398_300]);
}

/// 2026-12-03 09:00:00 UTC.
const UTC0: i64 = 1_796_288_400_000;

fn locked_clock(pulse_us: u64) -> PpsClock {
    let mut c = PpsClock::default();
    c.on_pps(pulse_us);
    c.on_time_message(UTC0, pulse_us + 80_000);
    c
}

fn epoch(tod_ms: u32, first_us: u64) -> Epoch {
    Epoch { tod_ms, first_us, rmc: None, gga: None, tar: None }
}

#[test]
fn a_locked_clock_times_the_measurement_not_the_arrival() {
    let c = locked_clock(5_000_000);
    // The fix of 09:00:00.300, heard 90 ms after it was measured.
    let s = stamp_epoch(&epoch(T + 300, 5_390_000), &c, 5_400_000);
    assert_eq!((s.t_us, s.utc_ms), (5_300_000, Some(UTC0 + 300)));
    // The fix of exactly the labelled pulse.
    let s = stamp_epoch(&epoch(T, 5_070_000), &c, 5_100_000);
    assert_eq!((s.t_us, s.utc_ms), (5_000_000, Some(UTC0)));
}

#[test]
fn without_lock_or_with_a_wild_time_no_utc_is_claimed() {
    let unlocked = PpsClock::default();
    let s = stamp_epoch(&epoch(T, 700), &unlocked, 800);
    assert_eq!((s.t_us, s.utc_ms), (700, None));
    assert_eq!(stamp_now(&unlocked, 900).utc_ms, None);

    // Coarse (message arrival only) is not good enough.
    let mut coarse = PpsClock::default();
    coarse.on_time_message(UTC0, 1_000_000);
    assert_eq!(stamp_epoch(&epoch(T, 1_000_000), &coarse, 1_000_000).utc_ms, None);

    // A time field 10 s from the clock is not this fix's instant.
    let c = locked_clock(5_000_000);
    let s = stamp_epoch(&epoch(T + 10_000, 5_100_000), &c, 5_100_000);
    assert_eq!((s.t_us, s.utc_ms), (5_100_000, None));
}

proptest! {
    /// Whatever is lost, delayed or repeated, records leave in time order, at
    /// most one per fix, and never hold another fix's position.
    #[test]
    fn records_are_ordered_unique_and_unmixed(
        events in prop::collection::vec((0_u32..40, 0_u8..4, 0_u64..120_000), 1..300),
    ) {
        let mut e = Epochs::new();
        let mut at = 0;
        let mut out = Vec::new();
        for (k, (step, kind, dt)) in events.iter().enumerate() {
            at += dt;
            // Mostly advancing, with some repeats and small steps back (within 0.5 s).
            let n = (k as u32 / 3).saturating_sub(step % 4);
            let tod = T + n * 100;
            match kind {
                0 => out.extend(e.on_gga(gga(tod), at)),
                1 => out.extend(e.on_rmc(rmc(tod), at)),
                2 => e.on_tar(tar(tod), at),
                _ => {}
            }
            out.extend(e.pop_ready(at));
        }
        for w in out.windows(2) {
            prop_assert!(w[0].tod_ms < w[1].tod_ms);
        }
        for r in &out {
            if let Some(g) = r.gga {
                prop_assert_eq!(time_of_day_ms(g.time.unwrap()), r.tod_ms);
            }
            if let Some(m) = r.rmc {
                prop_assert_eq!(time_of_day_ms(m.time.unwrap()), r.tod_ms);
            }
        }
    }
}
