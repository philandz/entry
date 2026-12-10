//! Read-only audit of recurring series (plan 2026-12-01 M0.3).
//!
//! Compares the entries a recurring template has produced with the anchored
//! schedule v2 would produce, so data written by the v1 scheduler can be
//! reviewed before `RECURRING_V2` is turned on. Nothing here writes.

use std::collections::BTreeMap;

use chrono::NaiveDate;

use super::rule::{self, Rule};

/// One finding for a series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// An entry falls in the template's own period: the first occurrence was recorded twice (v1, R1).
    DuplicateFirst { entry_id: String, date: NaiveDate },
    /// More than one entry in the same period.
    DuplicatePeriod {
        period_date: NaiveDate,
        entry_ids: Vec<String>,
    },
    /// The only entry of a period is not on the anchored date (v1 drift or late catch-up, R2/R3).
    WrongDate {
        entry_id: String,
        date: NaiveDate,
        expected: NaiveDate,
    },
    /// A due period has no entry.
    Missing { expected: NaiveDate },
}

/// Audit result for one template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesReport {
    pub expected: usize,
    pub found: usize,
    pub findings: Vec<Finding>,
}

/// `spawned` are the entries attributed to the series (id, date), excluding the template.
/// `today` bounds the periods that should already exist.
pub fn audit_series(
    anchor: NaiveDate,
    rule: Rule,
    spawned: &[(String, NaiveDate)],
    today: NaiveDate,
) -> SeriesReport {
    let mut by_period: BTreeMap<i64, Vec<&(String, NaiveDate)>> = BTreeMap::new();
    for e in spawned {
        by_period
            .entry(rule::period_index(anchor, rule, e.1))
            .or_default()
            .push(e);
    }

    let mut findings = Vec::new();
    // Period 0 belongs to the template itself.
    if let Some(list) = by_period.get(&0) {
        for (id, date) in list {
            findings.push(Finding::DuplicateFirst {
                entry_id: id.clone(),
                date: *date,
            });
        }
    }

    let mut expected = 0usize;
    let mut n: i64 = 1;
    while let Some(due) = rule::occurrence_at(anchor, rule, n) {
        if due > today {
            break;
        }
        expected += 1;
        match by_period.get(&n) {
            None => findings.push(Finding::Missing { expected: due }),
            Some(list) if list.len() > 1 => findings.push(Finding::DuplicatePeriod {
                period_date: due,
                entry_ids: list.iter().map(|e| e.0.clone()).collect(),
            }),
            Some(list) => {
                let (id, date) = list[0];
                if *date != due {
                    findings.push(Finding::WrongDate {
                        entry_id: id.clone(),
                        date: *date,
                        expected: due,
                    });
                }
            }
        }
        n += 1;
        if n > 5000 {
            break; // daily series over many years; the report would be unreadable anyway
        }
    }
    // Entries in periods after today (future-dated) are not judged.
    SeriesReport {
        expected,
        found: spawned.len(),
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }
    fn e(id: &str, s: &str) -> (String, NaiveDate) {
        (id.to_string(), d(s))
    }

    #[test]
    fn clean_series_has_no_findings() {
        let r = rule::parse("FREQ=MONTHLY").unwrap();
        let spawned = [e("a", "2026-02-28"), e("b", "2026-03-31")];
        let rep = audit_series(d("2026-01-31"), r, &spawned, d("2026-04-15"));
        assert_eq!(rep.expected, 2);
        assert!(rep.findings.is_empty(), "{:?}", rep.findings);
    }

    #[test]
    fn detects_v1_damage() {
        let r = rule::parse("FREQ=MONTHLY").unwrap();
        // v1: template on 31/01, duplicate written on 31/01, then 28/02, drifted 28/03, nothing in April
        let spawned = [
            e("dup", "2026-01-31"),
            e("feb", "2026-02-28"),
            e("mar", "2026-03-28"),
        ];
        let rep = audit_series(d("2026-01-31"), r, &spawned, d("2026-05-01"));
        assert_eq!(rep.expected, 3);
        assert_eq!(
            rep.findings,
            vec![
                Finding::DuplicateFirst {
                    entry_id: "dup".into(),
                    date: d("2026-01-31")
                },
                Finding::WrongDate {
                    entry_id: "mar".into(),
                    date: d("2026-03-28"),
                    expected: d("2026-03-31")
                },
                Finding::Missing {
                    expected: d("2026-04-30")
                },
            ]
        );
    }

    #[test]
    fn detects_two_entries_in_one_period() {
        let r = rule::parse("FREQ=MONTHLY").unwrap();
        let spawned = [e("x", "2026-02-10"), e("y", "2026-02-11")];
        let rep = audit_series(d("2026-01-10"), r, &spawned, d("2026-02-20"));
        assert_eq!(
            rep.findings,
            vec![Finding::DuplicatePeriod {
                period_date: d("2026-02-10"),
                entry_ids: vec!["x".into(), "y".into()]
            }]
        );
    }
}
