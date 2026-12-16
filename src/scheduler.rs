//! Five-field cron expressions, evaluated in a named time zone.
//!
//! Local times that do not exist because clocks go forward run an hour later;
//! local times that exist twice run once, the first time.

use anyhow::{Context, Result, bail, ensure};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};

/// Sets of permitted values, one bit each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minute: u64,
    hour: u64,
    day: u64,
    month: u64,
    weekday: u64,
    /// Both day fields are restricted: one match is enough, as in cron.
    either_day: bool,
}

impl Cron {
    pub fn parse(text: &str) -> Result<Self> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            bail!("expected five fields, got {}", fields.len());
        };
        // 7 is another name for Sunday.
        let weekdays = field(weekday, 0, 7).context("weekday")?;
        Ok(Self {
            minute: field(minute, 0, 59).context("minute")?,
            hour: field(hour, 0, 23).context("hour")?,
            day: field(day, 1, 31).context("day")?,
            month: field(month, 1, 12).context("month")?,
            weekday: (weekdays | weekdays >> 7) & 0x7f,
            either_day: !day.starts_with('*') && !weekday.starts_with('*'),
        })
    }

    /// First matching time after `after_ms`, both in milliseconds since 1970.
    pub fn next(&self, after_ms: i64, tz: &TimeZone) -> Option<i64> {
        let after = Timestamp::from_millisecond(after_ms).ok()?;
        let mut date = tz.to_datetime(after).date();
        // Nine years, because 29 February can be that rare.
        for _ in 0..366 * 9 {
            if self.matches(date) {
                for hour in bits(self.hour) {
                    for minute in bits(self.minute) {
                        let time = tz.to_timestamp(date.at(hour, minute, 0, 0)).ok()?;
                        if time > after {
                            return Some(time.as_millisecond());
                        }
                    }
                }
            }
            date = date.checked_add(1.day()).ok()?;
        }
        None
    }

    fn matches(&self, date: Date) -> bool {
        let has = |set: u64, value: i8| set >> value & 1 == 1;
        let day = has(self.day, date.day());
        let weekday = has(self.weekday, date.weekday().to_sunday_zero_offset());
        has(self.month, date.month()) && if self.either_day { day || weekday } else { day && weekday }
    }
}

fn bits(set: u64) -> impl Iterator<Item = i8> {
    (0..64).filter(move |i| set >> i & 1 == 1)
}

/// `*`, `5`, `1-5`, `*/15`, `8-18/2`, and lists of these.
fn field(text: &str, min: u32, max: u32) -> Result<u64> {
    let mut set = 0;
    for part in text.split(',') {
        let (range, step) = part.split_once('/').unwrap_or((part, "1"));
        let number = |s: &str| s.parse::<u32>().with_context(|| format!("{part:?} is not understood"));
        let step = number(step)?;
        ensure!(step > 0, "a step of 0");
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (number(from)?, number(to)?),
            None if part.contains('/') => (number(range)?, max),
            None => (number(range)?, number(range)?),
        };
        ensure!(min <= from && from <= to && to <= max, "{part:?} is outside {min}-{max}");
        set |= (from..=to).step_by(usize::try_from(step)?).fold(0, |set, i| set | 1 << i);
    }
    Ok(set)
}

/// `Thu 17 Dec 08:00 GMT`
pub fn show(ms: i64, tz: &TimeZone) -> String {
    Timestamp::from_millisecond(ms)
        .map(|t| t.to_zoned_datetime(tz.clone()).strftime("%a %d %b %H:%M %Z").to_string())
        .unwrap_or_else(|_| "never".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn london() -> TimeZone {
        TimeZone::get("Europe/London").unwrap()
    }

    fn ms(utc: &str) -> i64 {
        utc.parse::<Timestamp>().unwrap().as_millisecond()
    }

    proptest::proptest! {
        #[test]
        fn a_schedule_is_refused_or_moves_forward(text in "[0-9*/,-]{1,5}( [0-9*/,-]{1,4}){4}", after in 0i64..4_000_000_000_000) {
            if let Ok(cron) = Cron::parse(&text)
                && let Some(next) = cron.next(after, &london())
            {
                proptest::prop_assert!(next > after && next % 60_000 == 0, "{text}");
            }
        }
    }

    /// The next `n` runs as UTC times.
    fn runs(cron: &str, after: &str, n: usize) -> Vec<String> {
        let (cron, tz, mut at) = (Cron::parse(cron).unwrap(), london(), ms(after));
        (0..n)
            .map(|_| {
                at = cron.next(at, &tz).unwrap();
                Timestamp::from_millisecond(at).unwrap().to_string()
            })
            .collect()
    }

    #[test]
    fn ordinary_expressions() {
        // 16 December 2026 is a Wednesday.
        assert_eq!(runs("0 8 * * 1-5", "2026-12-17T08:00:00Z", 2), ["2026-12-18T08:00:00Z", "2026-12-21T08:00:00Z"]);
        assert_eq!(
            runs("*/20 9-10/1 * * *", "2026-12-16T09:30:00Z", 2),
            ["2026-12-16T09:40:00Z", "2026-12-16T10:00:00Z"]
        );
        assert_eq!(runs("30 7 1,15 1 *", "2026-12-16T00:00:00Z", 2), ["2027-01-01T07:30:00Z", "2027-01-15T07:30:00Z"]);
        assert_eq!(runs("0 0 29 2 *", "2026-12-16T00:00:00Z", 1), ["2028-02-29T00:00:00Z"]);
        assert_eq!(runs("0 12 * * 7", "2026-12-16T00:00:00Z", 1), runs("0 12 * * 0", "2026-12-16T00:00:00Z", 1));
        // Both day fields given: the 20th or any Friday.
        assert_eq!(runs("0 0 20 * 5", "2026-12-16T00:00:00Z", 2), ["2026-12-18T00:00:00Z", "2026-12-20T00:00:00Z"]);
    }

    #[test]
    fn local_time_follows_the_clock_changes() {
        // 08:00 in London is 08:00 UTC in winter and 07:00 UTC in summer.
        assert_eq!(runs("0 8 * * *", "2027-03-27T00:00:00Z", 2), ["2027-03-27T08:00:00Z", "2027-03-28T07:00:00Z"]);
        // 01:30 does not exist on 28 March 2027: it runs once, at 02:30 local time.
        assert_eq!(runs("30 1 * * *", "2027-03-27T12:00:00Z", 2), ["2027-03-28T01:30:00Z", "2027-03-29T00:30:00Z"]);
        // 01:30 happens twice on 31 October 2027: it runs the first time only.
        assert_eq!(runs("30 1 * * *", "2027-10-30T12:00:00Z", 2), ["2027-10-31T00:30:00Z", "2027-11-01T01:30:00Z"]);
        // Asking in the repeated hour must not return a time in the past.
        assert_eq!(runs("30 1 * * *", "2027-10-31T01:10:00Z", 1), ["2027-11-01T01:30:00Z"]);
    }

    #[test]
    fn nonsense_is_refused() {
        for bad in [
            "",
            "* * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "-1 * * * *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Cron::parse("0 0 31 2 *").unwrap().next(ms("2026-12-16T00:00:00Z"), &london()), None);
    }
}
