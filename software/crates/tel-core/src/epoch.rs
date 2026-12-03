//! Groups GNSS sentences into one record per position fix, and times it.
//!
//! The module sends GGA, RMC and `$PQTMTAR` for each fix, with other sentences
//! mixed in and no reliable gap between fixes. So rows are keyed by the UTC
//! time **inside** the sentences, never by when the link went quiet:
//!
//! * GGA and RMC with the same time field form one [`Epoch`].
//! * At most two epochs are open. They always leave in time order.
//! * An epoch leaves when it has everything expected, when it has waited
//!   [`DEADLINE_US`], or when a third one needs its place.
//! * A sentence for an epoch that has already left is dropped, never made into
//!   a second row.
//!
//! `$PQTMTAR` never starts an epoch. Its time field is the rover's, which
//! matches the base's only once the rover has the time (without it the field
//! counts from the rover's start), so it is matched by time when possible and
//! otherwise joins the newest epoch still waiting for a heading.

use crate::clock::PpsClock;
use tel_nmea::{Gga, Rmc, Tar, UtcTime};

/// Longest an epoch waits for its missing sentences.
pub const DEADLINE_US: u64 = 250_000;
/// `$PQTMTAR` is waited for only if one arrived this recently.
const TAR_RECENT_US: u64 = 2_000_000;
/// A time field this far behind the newest epoch is not a late sentence but a
/// module whose clock was set back (a restart, or a leap second correction).
const RESTART_MS: u32 = 500;
/// Largest believable delay between a fix and its first sentence.
const MAX_LATENCY_US: u64 = 1_500_000;
const DAY_MS: u32 = 86_400_000;

/// Milliseconds since midnight.
pub fn time_of_day_ms(t: UtcTime) -> u32 {
    u32::from(t.hour)
        .saturating_mul(3_600_000)
        .saturating_add(u32::from(t.minute).saturating_mul(60_000))
        .saturating_add(u32::from(t.second).saturating_mul(1_000))
        .saturating_add(u32::from(t.millis))
}

/// How far `a` is after `b` on a 24 hour circle.
fn after_ms(a: u32, b: u32) -> u32 {
    let a = a.checked_rem(DAY_MS).unwrap_or(0);
    let b = b.checked_rem(DAY_MS).unwrap_or(0);
    if a >= b {
        a.saturating_sub(b)
    } else {
        DAY_MS.saturating_sub(b.saturating_sub(a))
    }
}

/// True when `a` is later than `b` (within half a day).
fn later(a: u32, b: u32) -> bool {
    let d = after_ms(a, b);
    d != 0 && d < DAY_MS / 2
}

/// Everything received for one fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Epoch {
    /// The time field of the sentences, milliseconds since midnight UTC.
    pub tod_ms: u32,
    /// When its first sentence arrived, monotonic microseconds.
    pub first_us: u64,
    /// Its RMC.
    pub rmc: Option<Rmc>,
    /// Its GGA.
    pub gga: Option<Gga>,
    /// Its heading.
    pub tar: Option<Tar>,
}

/// Collects sentences into epochs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Epochs {
    /// Oldest first. `open[1]` is only used when `open[0]` is.
    open: [Option<Epoch>; 2],
    last_out: Option<u32>,
    tar_us: Option<u64>,
    dropped: u32,
}

impl Epochs {
    /// An empty collector.
    pub const fn new() -> Self {
        Self { open: [None, None], last_out: None, tar_us: None, dropped: 0 }
    }

    /// Sentences dropped because their epoch had already left.
    pub const fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Add a GGA. Returns an epoch pushed out to make room.
    pub fn on_gga(&mut self, gga: Gga, at_us: u64) -> Option<Epoch> {
        let tod = time_of_day_ms(gga.time?);
        let (slot, out) = self.slot_for(tod, at_us);
        if let Some(e) = slot.and_then(|i| self.open.get_mut(i)).and_then(Option::as_mut) {
            e.gga = Some(gga);
        }
        out
    }

    /// Add an RMC. Returns an epoch pushed out to make room.
    pub fn on_rmc(&mut self, rmc: Rmc, at_us: u64) -> Option<Epoch> {
        let tod = time_of_day_ms(rmc.time?);
        let (slot, out) = self.slot_for(tod, at_us);
        if let Some(e) = slot.and_then(|i| self.open.get_mut(i)).and_then(Option::as_mut) {
            e.rmc = Some(rmc);
        }
        out
    }

    /// Add a `$PQTMTAR`.
    pub fn on_tar(&mut self, tar: Tar, at_us: u64) {
        self.tar_us = Some(at_us);
        let tod = tar.time.map(time_of_day_ms);
        if let Some(t) = tod {
            if let Some(e) = self.open.iter_mut().flatten().find(|e| e.tod_ms == t) {
                e.tar = Some(tar);
                return;
            }
            if self.last_out == Some(t) {
                self.dropped = self.dropped.saturating_add(1);
                return;
            }
        }
        // The rover's time is not the base's: take the newest epoch without a heading.
        match self.open.iter_mut().rev().flatten().find(|e| e.tar.is_none()) {
            Some(e) => e.tar = Some(tar),
            None => self.dropped = self.dropped.saturating_add(1),
        }
    }

    /// The oldest epoch, if it is complete or has waited long enough.
    pub fn pop_ready(&mut self, now_us: u64) -> Option<Epoch> {
        let e = self.open.first().copied().flatten()?;
        let want_tar = self.tar_us.is_some_and(|t| now_us.saturating_sub(t) <= TAR_RECENT_US);
        let complete = e.gga.is_some() && e.rmc.is_some() && (e.tar.is_some() || !want_tar);
        if complete || now_us.saturating_sub(e.first_us) >= DEADLINE_US {
            return self.pop_oldest();
        }
        None
    }

    fn pop_oldest(&mut self) -> Option<Epoch> {
        let out = self.open.first().copied().flatten()?;
        self.open = [self.open.get(1).copied().flatten(), None];
        self.last_out = Some(out.tod_ms);
        Some(out)
    }

    /// The slot holding the epoch of `tod`, opening one if needed.
    fn slot_for(&mut self, tod: u32, at_us: u64) -> (Option<usize>, Option<Epoch>) {
        if let Some(i) = self.open.iter().position(|e| e.is_some_and(|e| e.tod_ms == tod)) {
            return (Some(i), None);
        }
        let newest = self.open.iter().rev().flatten().next().map(|e| e.tod_ms).or(self.last_out);
        let mut out = None;
        if let Some(n) = newest {
            if !later(tod, n) {
                if after_ms(n, tod) < RESTART_MS {
                    self.dropped = self.dropped.saturating_add(1);
                    return (None, None);
                }
                // The module's clock was set back: start again from here.
                out = self.pop_oldest();
                self.open = [None, None];
                self.last_out = None;
            }
        }
        if self.open.iter().all(Option::is_some) {
            out = self.pop_oldest();
        }
        let fresh = Epoch { tod_ms: tod, first_us: at_us, rmc: None, gga: None, tar: None };
        let free = self.open.iter().position(Option::is_none);
        if let Some(s) = free.and_then(|i| self.open.get_mut(i)) {
            *s = Some(fresh);
        }
        (free, out)
    }
}

/// When a record's data was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// Monotonic microseconds.
    pub t_us: u64,
    /// UTC in Unix milliseconds, only when the clock is locked to the pulse.
    pub utc_ms: Option<i64>,
}

/// The instant with time of day `tod_ms` that is nearest to `around_ms`.
fn utc_near(tod_ms: u32, around_ms: i64) -> Option<i64> {
    let day = i64::from(DAY_MS);
    let midnight = around_ms.checked_sub(around_ms.checked_rem_euclid(day)?)?;
    let t = midnight.checked_add(i64::from(tod_ms))?;
    let half = day / 2;
    if t.checked_sub(around_ms)? > half {
        t.checked_sub(day)
    } else if around_ms.checked_sub(t)? > half {
        t.checked_add(day)
    } else {
        Some(t)
    }
}

/// Time an epoch. With the clock locked to the pulse this is the instant the
/// fix was measured; otherwise it is when its first sentence arrived, and no
/// UTC is claimed.
pub fn stamp_epoch(epoch: &Epoch, clock: &PpsClock, now_us: u64) -> Stamp {
    let arrival = Stamp { t_us: epoch.first_us, utc_ms: None };
    if !clock.is_locked(now_us) {
        return arrival;
    }
    let locked = (|| {
        let around = clock.utc_unix_ms_at(epoch.first_us)?;
        let utc = utc_near(epoch.tod_ms, around)?;
        let t_us = clock.mono_us_at(utc)?;
        (t_us.abs_diff(epoch.first_us) <= MAX_LATENCY_US).then_some(Stamp { t_us, utc_ms: Some(utc) })
    })();
    locked.unwrap_or(arrival)
}

/// Time a record that has no GNSS fix behind it.
pub fn stamp_now(clock: &PpsClock, now_us: u64) -> Stamp {
    let utc_ms = if clock.is_locked(now_us) { clock.utc_unix_ms_at(now_us) } else { None };
    Stamp { t_us: now_us, utc_ms }
}
