//! Anchored recurrence (ADR-0003, plan 2026-12-01 M0.2).
//!
//! The n-th occurrence is always computed from the series' first date (the
//! anchor) and only then clamped to the end of a short month, so a series
//! that starts on the 31st returns to the 31st after February:
//! 31/01 → 28/02 → 31/03 → 30/04.
//!
//! Supported rules are the same subset the v1 scheduler understood:
//! `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY` with an optional `INTERVAL=N`.

use chrono::{Datelike, Duration, NaiveDate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub freq: Freq,
    pub interval: i64,
}

/// Parses `FREQ=…;INTERVAL=…`. Unknown FREQ or a non-positive interval → `None`.
pub fn parse(rrule: &str) -> Option<Rule> {
    let mut freq = None;
    let mut interval: i64 = 1;
    for part in rrule.split(';') {
        let mut kv = part.splitn(2, '=');
        match (kv.next().map(str::trim), kv.next().map(str::trim)) {
            (Some("FREQ"), Some(v)) => {
                freq = match v {
                    "DAILY" => Some(Freq::Daily),
                    "WEEKLY" => Some(Freq::Weekly),
                    "MONTHLY" => Some(Freq::Monthly),
                    "YEARLY" => Some(Freq::Yearly),
                    _ => None,
                }
            }
            (Some("INTERVAL"), Some(v)) => interval = v.parse().ok()?,
            _ => {}
        }
    }
    if interval < 1 {
        return None;
    }
    freq.map(|freq| Rule { freq, interval })
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let first_next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    first_next
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

fn add_months_clamped(anchor: NaiveDate, months: i64) -> Option<NaiveDate> {
    let total = anchor.year() as i64 * 12 + (anchor.month0() as i64) + months;
    let year = i32::try_from(total.div_euclid(12)).ok()?;
    let month = (total.rem_euclid(12) + 1) as u32;
    let day = anchor.day().min(days_in_month(year, month));
    NaiveDate::from_ymd_opt(year, month, day)
}

/// The n-th occurrence of the series (n = 0 is the anchor itself).
pub fn occurrence_at(anchor: NaiveDate, rule: Rule, n: i64) -> Option<NaiveDate> {
    let step = n.checked_mul(rule.interval)?;
    match rule.freq {
        Freq::Daily => anchor.checked_add_signed(Duration::days(step)),
        Freq::Weekly => anchor.checked_add_signed(Duration::weeks(step)),
        Freq::Monthly => add_months_clamped(anchor, step),
        Freq::Yearly => add_months_clamped(anchor, step.checked_mul(12)?),
    }
}

/// First occurrence strictly after `after` (never the anchor itself).
pub fn next_after(anchor: NaiveDate, rule: Rule, after: NaiveDate) -> Option<NaiveDate> {
    // Estimate n from the elapsed time, then step forward; at most a few iterations.
    let elapsed = match rule.freq {
        Freq::Daily => (after - anchor).num_days(),
        Freq::Weekly => (after - anchor).num_days() / 7,
        Freq::Monthly => {
            (after.year() as i64 - anchor.year() as i64) * 12 + after.month() as i64
                - anchor.month() as i64
        }
        Freq::Yearly => after.year() as i64 - anchor.year() as i64,
    };
    // occurrence_at(k - 1) is always <= `after`, so starting there finds the smallest n.
    let start = (elapsed / rule.interval - 1).max(1);
    for n in (start..).take(8) {
        let occ = occurrence_at(anchor, rule, n)?;
        if occ > after {
            return Some(occ);
        }
    }
    None
}

/// How many whole periods (FREQ × INTERVAL) lie between the anchor and `date`,
/// counted on the calendar (months by month number, years by year number).
/// Dates before the anchor count as period 0.
pub fn period_index(anchor: NaiveDate, rule: Rule, date: NaiveDate) -> i64 {
    let units = match rule.freq {
        Freq::Daily => (date - anchor).num_days(),
        Freq::Weekly => (date - anchor).num_days().div_euclid(7),
        Freq::Monthly => {
            (date.year() as i64 - anchor.year() as i64) * 12 + date.month() as i64
                - anchor.month() as i64
        }
        Freq::Yearly => date.year() as i64 - anchor.year() as i64,
    };
    units.div_euclid(rule.interval).max(0)
}

/// The occurrence of the period after the one `occ` falls in. For dates on the
/// anchored grid this is simply the next occurrence; for an off-grid date left
/// by the v1 scheduler (e.g. the 28th of a 31st series) it moves on to the next
/// period instead of recording a second entry in the same month.
pub fn next_period(anchor: NaiveDate, rule: Rule, occ: NaiveDate) -> Option<NaiveDate> {
    occurrence_at(anchor, rule, period_index(anchor, rule, occ) + 1)
}

/// String wrapper over [`next_period`].
pub fn next_period_str(anchor: &str, rrule: &str, occ: &str) -> Option<String> {
    let anchor = NaiveDate::parse_from_str(anchor, "%Y-%m-%d").ok()?;
    let occ = NaiveDate::parse_from_str(occ, "%Y-%m-%d").ok()?;
    let rule = parse(rrule)?;
    next_period(anchor, rule, occ).map(|d| d.format("%Y-%m-%d").to_string())
}

/// String wrapper over [`next_after`] using the API's `YYYY-MM-DD` dates.
pub fn next_after_str(anchor: &str, rrule: &str, after: &str) -> Option<String> {
    let anchor = NaiveDate::parse_from_str(anchor, "%Y-%m-%d").ok()?;
    let after = NaiveDate::parse_from_str(after, "%Y-%m-%d").ok()?;
    let rule = parse(rrule)?;
    next_after(anchor, rule, after).map(|d| d.format("%Y-%m-%d").to_string())
}

/// `RECURRING_V2=1|true` turns on the anchored, transactional scheduler.
pub fn v2_enabled() -> bool {
    matches!(
        std::env::var("RECURRING_V2").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn series(anchor: &str, rrule: &str, count: i64) -> Vec<String> {
        let rule = parse(rrule).unwrap();
        (0..count)
            .map(|n| occurrence_at(d(anchor), rule, n).unwrap().to_string())
            .collect()
    }

    #[test]
    fn parses_supported_rules() {
        assert_eq!(
            parse("FREQ=MONTHLY"),
            Some(Rule {
                freq: Freq::Monthly,
                interval: 1
            })
        );
        assert_eq!(
            parse("FREQ=WEEKLY;INTERVAL=2"),
            Some(Rule {
                freq: Freq::Weekly,
                interval: 2
            })
        );
        assert_eq!(parse("FREQ=HOURLY"), None);
        assert_eq!(parse("FREQ=DAILY;INTERVAL=0"), None);
        assert_eq!(parse("FREQ=DAILY;INTERVAL=x"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn monthly_keeps_the_anchor_day() {
        assert_eq!(
            series("2026-01-31", "FREQ=MONTHLY", 5),
            [
                "2026-01-31",
                "2026-02-28",
                "2026-03-31",
                "2026-04-30",
                "2026-05-31"
            ]
        );
        assert_eq!(series("2028-01-31", "FREQ=MONTHLY", 2)[1], "2028-02-29");
    }

    #[test]
    fn yearly_leap_day() {
        assert_eq!(
            series("2024-02-29", "FREQ=YEARLY", 5),
            [
                "2024-02-29",
                "2025-02-28",
                "2026-02-28",
                "2027-02-28",
                "2028-02-29"
            ]
        );
    }

    #[test]
    fn intervals() {
        assert_eq!(
            series("2026-01-15", "FREQ=MONTHLY;INTERVAL=3", 3),
            ["2026-01-15", "2026-04-15", "2026-07-15"]
        );
        assert_eq!(
            series("2026-12-01", "FREQ=WEEKLY;INTERVAL=2", 3),
            ["2026-12-01", "2026-12-15", "2026-12-29"]
        );
        assert_eq!(
            series("2026-12-30", "FREQ=DAILY", 3),
            ["2026-12-30", "2026-12-31", "2027-01-01"]
        );
    }

    #[test]
    fn next_after_is_strictly_later() {
        let r = parse("FREQ=MONTHLY").unwrap();
        // first occurrence after the anchor is the second one, not the anchor
        assert_eq!(
            next_after(d("2026-01-31"), r, d("2026-01-31")),
            Some(d("2026-02-28"))
        );
        // after a clamped occurrence the series returns to the anchor day
        assert_eq!(
            next_after(d("2026-01-31"), r, d("2026-02-28")),
            Some(d("2026-03-31"))
        );
        // a date between occurrences
        assert_eq!(
            next_after(d("2026-01-31"), r, d("2026-03-05")),
            Some(d("2026-03-31"))
        );
        // far in the future (catch-up start point)
        assert_eq!(
            next_after(d("2020-01-10"), r, d("2026-12-01")),
            Some(d("2026-12-10"))
        );
        let w = parse("FREQ=WEEKLY;INTERVAL=2").unwrap();
        assert_eq!(
            next_after(d("2026-12-01"), w, d("2026-12-14")),
            Some(d("2026-12-15"))
        );
        assert_eq!(
            next_after(d("2026-12-01"), w, d("2026-12-15")),
            Some(d("2026-12-29"))
        );
        let y = parse("FREQ=YEARLY").unwrap();
        assert_eq!(
            next_after(d("2024-02-29"), y, d("2027-03-01")),
            Some(d("2028-02-29"))
        );
    }

    #[test]
    fn walking_next_after_reproduces_the_series() {
        for (anchor, rrule) in [
            ("2026-01-31", "FREQ=MONTHLY"),
            ("2024-02-29", "FREQ=YEARLY"),
            ("2026-03-29", "FREQ=WEEKLY;INTERVAL=3"),
            ("2026-08-31", "FREQ=MONTHLY;INTERVAL=6"),
        ] {
            let want = series(anchor, rrule, 30);
            let mut got = vec![anchor.to_string()];
            while got.len() < 30 {
                let last = got.last().unwrap().clone();
                got.push(next_after_str(anchor, rrule, &last).unwrap());
            }
            assert_eq!(got, want, "{anchor} {rrule}");
        }
    }

    #[test]
    fn next_period_follows_the_grid_and_absorbs_v1_drift() {
        let m = parse("FREQ=MONTHLY").unwrap();
        let a = d("2026-01-31");
        // on the grid: same as next_after
        assert_eq!(next_period(a, m, d("2026-01-31")), Some(d("2026-02-28")));
        assert_eq!(next_period(a, m, d("2026-02-28")), Some(d("2026-03-31")));
        // v1 drift left next_occurrence on the 28th of March: March is that period, next is April
        assert_eq!(next_period(a, m, d("2026-03-28")), Some(d("2026-04-30")));
        // a late v1 posting (10th series posted on the 15th) moves on to the next 10th
        assert_eq!(
            next_period(d("2026-01-10"), m, d("2026-04-15")),
            Some(d("2026-05-10"))
        );
        let w = parse("FREQ=WEEKLY;INTERVAL=2").unwrap();
        assert_eq!(
            next_period(d("2026-12-01"), w, d("2026-12-03")),
            Some(d("2026-12-15"))
        );
        let y = parse("FREQ=YEARLY").unwrap();
        assert_eq!(
            next_period(d("2024-02-29"), y, d("2026-03-01")),
            Some(d("2027-02-28"))
        );
        // walking next_period from the anchor reproduces the series
        let want = series("2026-01-31", "FREQ=MONTHLY", 24);
        let mut got = vec!["2026-01-31".to_string()];
        while got.len() < 24 {
            let last = got.last().unwrap().clone();
            got.push(next_period_str("2026-01-31", "FREQ=MONTHLY", &last).unwrap());
        }
        assert_eq!(got, want);
    }

    #[test]
    fn string_wrapper_rejects_bad_input() {
        assert_eq!(
            next_after_str("2026-13-01", "FREQ=DAILY", "2026-12-01"),
            None
        );
        assert_eq!(
            next_after_str("2026-12-01", "FREQ=SECONDLY", "2026-12-01"),
            None
        );
    }
}
