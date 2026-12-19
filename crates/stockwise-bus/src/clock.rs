//! Exchange-independent clocks (`Clock`, `WallClock`, `SimulatedClock`) and pure DST timezone rules (`TzRule`).

use crate::BusError;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveTime, Utc, Weekday};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicI64, Ordering};

const MAX_OFFSET_MINUTES: i64 = 1_439;

/// Monotonic or wall-clock time source returning UTC nanoseconds and [`DateTime<Utc>`].
pub trait Clock: Send + Sync {
    /// Current timestamp in UTC nanoseconds since the Unix epoch.
    fn now_ns(&self) -> i64;

    /// Current timestamp as a UTC [`DateTime`].
    fn now_utc(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_nanos(self.now_ns())
    }
}

/// Real-time system UTC clock backed by [`Utc::now`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WallClock;

impl WallClock {
    /// Construct a new [`WallClock`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Clock for WallClock {
    fn now_ns(&self) -> i64 {
        let now = Utc::now();
        now.timestamp_nanos_opt()
            .unwrap_or_else(|| now.timestamp().saturating_mul(1_000_000_000))
    }

    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Deterministic atomic simulation clock that rejects backward time travel.
#[derive(Debug)]
pub struct SimulatedClock(AtomicI64);

impl SimulatedClock {
    /// Create a [`SimulatedClock`] initialized to `start_ns` UTC nanoseconds.
    #[must_use]
    pub const fn new(start_ns: i64) -> Self {
        Self(AtomicI64::new(start_ns))
    }

    /// Advance the clock to `ts_ns`, returning [`BusError::BackwardTimeTravel`] if `ts_ns < self.now_ns()`.
    pub fn advance_to(&self, ts_ns: i64) -> Result<(), BusError> {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            if ts_ns < current {
                return Err(BusError::BackwardTimeTravel {
                    current_ns: current,
                    requested_ns: ts_ns,
                });
            }
            if ts_ns == current {
                return Ok(());
            }
            match self
                .0
                .compare_exchange_weak(current, ts_ns, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    /// Advance the clock forward by `delta_ns >= 0`, returning the updated timestamp.
    pub fn advance_by(&self, delta_ns: i64) -> Result<i64, BusError> {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            let target = current.saturating_add(delta_ns);
            if delta_ns < 0 {
                return Err(BusError::BackwardTimeTravel {
                    current_ns: current,
                    requested_ns: target,
                });
            }
            if target == current {
                return Ok(current);
            }
            match self
                .0
                .compare_exchange_weak(current, target, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(target),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Default for SimulatedClock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Clock for SimulatedClock {
    fn now_ns(&self) -> i64 {
        self.0.load(Ordering::Acquire)
    }
}

/// Pure UTC offset and daylight-saving rule for global trading venues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TzRule {
    /// Fixed offset in minutes east of UTC (e.g. `+330` for IST, `+540` for JST, `0` for UTC).
    FixedMinutes(i32),
    /// US Eastern (`EST` `-05:00` / `EDT` `-04:00`: 2nd Sunday of March 02:00 local to 1st Sunday of November 02:00 local).
    UsEastern,
    /// European summer time on a standard offset in hours (`0` for London, `1` for Frankfurt: last Sunday of March 01:00 UTC to last Sunday of October 01:00 UTC).
    Eu(i32),
    /// Australian Eastern / Sydney (`AEST` `+10:00` / `AEDT` `+11:00`: 1st Sunday of October to 1st Sunday of April, switching at 16:00 UTC the day before).
    AuEastern,
}

impl TzRule {
    /// Coordinated Universal Time (`+00:00`).
    pub const UTC: Self = Self::FixedMinutes(0);
    /// Indian Standard Time (`+05:30`).
    pub const IST: Self = Self::FixedMinutes(330);

    fn offset_minutes_at(self, utc: DateTime<Utc>) -> i64 {
        let year = utc.year();
        match self {
            Self::FixedMinutes(minutes) => i64::from(minutes),
            Self::UsEastern => us_eastern_offset_minutes(utc),
            Self::Eu(std_hours) => {
                let start = last_sunday(year, 3).and_time(hm(1, 0)).and_utc();
                let end = last_sunday(year, 10).and_time(hm(1, 0)).and_utc();
                i64::from(std_hours)
                    .saturating_add(i64::from(utc >= start && utc < end))
                    .saturating_mul(60)
            }
            Self::AuEastern => {
                // Summer time ends in April and starts again in October (16:00 UTC the day before).
                let end = (nth_weekday(year, 4, Weekday::Sun, 1) - Duration::days(1))
                    .and_time(hm(16, 0))
                    .and_utc();
                let start = (nth_weekday(year, 10, Weekday::Sun, 1) - Duration::days(1))
                    .and_time(hm(16, 0))
                    .and_utc();
                if utc < end || utc >= start {
                    11 * 60
                } else {
                    10 * 60
                }
            }
        }
    }

    fn offset_minutes_on_local_date(self, date: NaiveDate) -> i64 {
        let year = date.year();
        match self {
            Self::FixedMinutes(minutes) => i64::from(minutes),
            Self::UsEastern => us_offset_minutes_for_local_date(date),
            Self::Eu(std_hours) => i64::from(std_hours)
                .saturating_add(i64::from(
                    date >= last_sunday(year, 3) && date < last_sunday(year, 10),
                ))
                .saturating_mul(60),
            Self::AuEastern => {
                let summer = date < nth_weekday(year, 4, Weekday::Sun, 1)
                    || date >= nth_weekday(year, 10, Weekday::Sun, 1);
                if summer { 11 * 60 } else { 10 * 60 }
            }
        }
    }

    /// Compute the validated UTC [`FixedOffset`] at `utc`.
    pub fn try_offset_at(self, utc: DateTime<Utc>) -> Result<FixedOffset, BusError> {
        validated_offset(self.offset_minutes_at(utc))
    }

    /// Compute the UTC [`FixedOffset`] at `utc` (clamping out-of-range offsets to `chrono` bounds).
    #[must_use]
    pub fn offset_at(self, utc: DateTime<Utc>) -> FixedOffset {
        clamped_offset(self.offset_minutes_at(utc))
    }

    /// Compute the validated UTC [`FixedOffset`] in force on exchange-local calendar `date`.
    pub fn try_offset_on_local_date(self, date: NaiveDate) -> Result<FixedOffset, BusError> {
        validated_offset(self.offset_minutes_on_local_date(date))
    }

    /// Compute the UTC [`FixedOffset`] in force on exchange-local calendar `date`.
    #[must_use]
    pub fn offset_on_local_date(self, date: NaiveDate) -> FixedOffset {
        clamped_offset(self.offset_minutes_on_local_date(date))
    }

    /// Convert `utc` into exchange-local [`DateTime<FixedOffset>`], validating offset bounds.
    pub fn try_local_at(self, utc: DateTime<Utc>) -> Result<DateTime<FixedOffset>, BusError> {
        Ok(utc.with_timezone(&self.try_offset_at(utc)?))
    }

    /// Convert `utc` into exchange-local [`DateTime<FixedOffset>`].
    #[must_use]
    pub fn local_at(self, utc: DateTime<Utc>) -> DateTime<FixedOffset> {
        utc.with_timezone(&self.offset_at(utc))
    }
}

fn validated_offset(minutes: i64) -> Result<FixedOffset, BusError> {
    if !(-MAX_OFFSET_MINUTES..=MAX_OFFSET_MINUTES).contains(&minutes) {
        return Err(BusError::InvalidTimezoneOffset { minutes });
    }
    let secs =
        i32::try_from(minutes * 60).map_err(|_| BusError::InvalidTimezoneOffset { minutes })?;
    FixedOffset::east_opt(secs).ok_or(BusError::InvalidTimezoneOffset { minutes })
}

fn clamped_offset(minutes: i64) -> FixedOffset {
    let clamped = minutes.clamp(-MAX_OFFSET_MINUTES, MAX_OFFSET_MINUTES);
    let secs = i32::try_from(clamped * 60).expect("clamped offset fits i32 seconds");
    FixedOffset::east_opt(secs).expect("clamped offset within chrono bounds")
}

fn hm(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).expect("valid time")
}

/// The `n`th (1-based) `weekday` of `month`.
fn nth_weekday(year: i32, month: u32, weekday: Weekday, n: u32) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid date");
    let shift = (7 + weekday.num_days_from_monday() - first.weekday().num_days_from_monday()) % 7;
    first + Duration::days(i64::from(shift + 7 * (n - 1)))
}

/// The last Sunday of `month`.
fn last_sunday(year: i32, month: u32) -> NaiveDate {
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .expect("valid date");
    let last = next - Duration::days(1);
    last - Duration::days(i64::from(last.weekday().num_days_from_sunday()))
}

/// US Eastern offset in minutes for a local calendar date (EDT `-240` / EST `-300`),
/// using the rule in force since 2007.
fn us_offset_minutes_for_local_date(date: NaiveDate) -> i64 {
    let start = nth_weekday(date.year(), 3, Weekday::Sun, 2);
    let end = nth_weekday(date.year(), 11, Weekday::Sun, 1);
    if date >= start && date < end {
        -4 * 60
    } else {
        -5 * 60
    }
}

/// US Eastern offset in minutes at a UTC instant (EDT `-240` / EST `-300`).
fn us_eastern_offset_minutes(utc: DateTime<Utc>) -> i64 {
    let year = utc.year();
    // Changes happen at 02:00 local: 07:00 UTC in March (EST), 06:00 UTC in November (EDT).
    let start = nth_weekday(year, 3, Weekday::Sun, 2)
        .and_time(hm(7, 0))
        .and_utc();
    let end = nth_weekday(year, 11, Weekday::Sun, 1)
        .and_time(hm(6, 0))
        .and_utc();
    if utc >= start && utc < end {
        -4 * 60
    } else {
        -5 * 60
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveTime, Timelike};
    use std::sync::Arc;
    use std::thread;

    fn utc(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn simulated_clock_rejects_backward_time_travel() {
        let clock = SimulatedClock::new(5_000);
        assert!(matches!(
            clock.advance_to(4_999),
            Err(BusError::BackwardTimeTravel {
                current_ns: 5_000,
                requested_ns: 4_999,
            })
        ));
        assert_eq!(clock.now_ns(), 5_000);
    }

    #[test]
    fn simulated_clock_advances_monotonically_and_converts_utc() {
        let clock = SimulatedClock::new(1_700_000_000_123_456_789);
        assert_eq!(clock.now_ns(), 1_700_000_000_123_456_789);
        assert_eq!(clock.now_utc().timestamp(), 1_700_000_000);
        assert_eq!(clock.now_utc().nanosecond(), 123_456_789);

        // Advancing to equal timestamp is a valid no-op.
        clock.advance_to(1_700_000_000_123_456_789).unwrap();
        assert_eq!(clock.now_ns(), 1_700_000_000_123_456_789);

        // Advancing forward updates the timestamp.
        clock.advance_to(1_700_000_001_000_000_000).unwrap();
        assert_eq!(clock.now_ns(), 1_700_000_001_000_000_000);

        // advance_by moves forward and rejects negative deltas.
        let updated = clock.advance_by(500).unwrap();
        assert_eq!(updated, 1_700_000_001_000_000_500);
        assert!(matches!(
            clock.advance_by(-1),
            Err(BusError::BackwardTimeTravel { .. })
        ));
    }

    #[test]
    fn simulated_clock_concurrent_advances_never_regress() {
        let clock = Arc::new(SimulatedClock::new(0));
        let mut handles = Vec::new();
        for t in 1..=16_i64 {
            let c = Arc::clone(&clock);
            handles.push(thread::spawn(move || {
                for step in 1..=200_i64 {
                    let target = t * step * 10;
                    let _ = c.advance_to(target);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(clock.now_ns(), 16 * 200 * 10);
    }

    #[test]
    fn wall_clock_reports_live_utc_time() {
        let wall = WallClock::new();
        let ns = wall.now_ns();
        let dt = wall.now_utc();
        // 2024-01-01T00:00:00Z in nanoseconds
        assert!(ns > 1_704_067_200_000_000_000);
        assert!(dt.timestamp() > 1_704_067_200);
    }

    #[test]
    fn tz_rule_tracks_fixed_us_eastern_eu_and_sydney_dst() {
        // IST (+05:30 = +330m): 03:45 UTC = 09:15 IST
        let nse_open = utc("2026-10-21T03:45:00Z");
        assert_eq!(TzRule::IST.offset_at(nse_open).local_minus_utc(), 330 * 60);
        assert_eq!(
            TzRule::IST.local_at(nse_open).time(),
            NaiveTime::from_hms_opt(9, 15, 0).unwrap()
        );

        // US Eastern 2026: DST switches Sun 8 Mar 07:00 UTC and Sun 1 Nov 06:00 UTC
        assert_eq!(
            TzRule::UsEastern
                .offset_at(utc("2026-03-08T06:59:00Z"))
                .local_minus_utc(),
            -5 * 3600
        );
        assert_eq!(
            TzRule::UsEastern
                .offset_at(utc("2026-03-08T07:00:00Z"))
                .local_minus_utc(),
            -4 * 3600
        );
        assert_eq!(
            TzRule::UsEastern
                .offset_at(utc("2026-11-01T05:59:00Z"))
                .local_minus_utc(),
            -4 * 3600
        );
        assert_eq!(
            TzRule::UsEastern
                .offset_at(utc("2026-11-01T06:00:00Z"))
                .local_minus_utc(),
            -5 * 3600
        );
        assert_eq!(
            TzRule::UsEastern
                .offset_on_local_date(date(2026, 7, 1))
                .local_minus_utc(),
            -4 * 3600
        );
        assert_eq!(
            TzRule::UsEastern
                .offset_on_local_date(date(2026, 1, 15))
                .local_minus_utc(),
            -5 * 3600
        );

        // European Summer Time 2026: switches Sun 29 Mar 01:00 UTC and Sun 25 Oct 01:00 UTC
        let uk = TzRule::Eu(0);
        let de = TzRule::Eu(1);
        assert_eq!(
            uk.offset_at(utc("2026-03-29T00:59:00Z")).local_minus_utc(),
            0
        );
        assert_eq!(
            uk.offset_at(utc("2026-03-29T01:00:00Z")).local_minus_utc(),
            3600
        );
        assert_eq!(
            uk.offset_at(utc("2026-10-25T00:59:00Z")).local_minus_utc(),
            3600
        );
        assert_eq!(
            uk.offset_at(utc("2026-10-25T01:00:00Z")).local_minus_utc(),
            0
        );
        assert_eq!(
            de.local_at(utc("2026-07-01T07:00:00Z")).time(),
            NaiveTime::from_hms_opt(9, 0, 0).unwrap()
        );

        // Sydney (AuEastern) 2026: switches Sat 4 Apr 16:00 UTC (+11 -> +10) and Sat 3 Oct 16:00 UTC (+10 -> +11)
        assert_eq!(
            TzRule::AuEastern
                .offset_at(utc("2026-04-04T15:59:00Z"))
                .local_minus_utc(),
            11 * 3600
        );
        assert_eq!(
            TzRule::AuEastern
                .offset_at(utc("2026-04-04T16:00:00Z"))
                .local_minus_utc(),
            10 * 3600
        );
        assert_eq!(
            TzRule::AuEastern
                .offset_at(utc("2026-10-03T15:59:00Z"))
                .local_minus_utc(),
            10 * 3600
        );
        assert_eq!(
            TzRule::AuEastern
                .offset_at(utc("2026-10-03T16:00:00Z"))
                .local_minus_utc(),
            11 * 3600
        );

        // Out-of-bounds offsets return BusError via try_offset_at and never panic via offset_at
        assert!(matches!(
            TzRule::FixedMinutes(1_440).try_offset_at(nse_open),
            Err(BusError::InvalidTimezoneOffset { minutes: 1_440 })
        ));
        assert!(matches!(
            TzRule::Eu(30).try_offset_on_local_date(date(2026, 7, 1)),
            Err(BusError::InvalidTimezoneOffset { .. })
        ));
        let _clamped = TzRule::FixedMinutes(i32::MAX).offset_at(nse_open);
        let _clamped_min = TzRule::FixedMinutes(i32::MIN).offset_at(nse_open);
    }
}
