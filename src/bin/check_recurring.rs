//! Read-only report on recurring series (plan 2026-12-01 M0.3).
//!
//! Lists, per recurring template, the entries it has produced and how they
//! differ from the anchored schedule that `RECURRING_V2` uses: first occurrence
//! recorded twice, two entries in one period, entries on a drifted date, missing
//! periods. It never writes; fix anything it finds by hand in the app.
//!
//! ```bash
//! DATABASE_URL=mysql://user:pass@host:3306/philandz \
//!   cargo run --bin check_recurring -- [--today YYYY-MM-DD] [--budget <id>] > report.md
//! ```
//!
//! Entries are attributed to a template when they share its budget, kind, amount,
//! description and creator, are not recurring themselves and are dated on or after
//! the template. Entries a person typed by hand with exactly the same fields are
//! counted too, so read the report before changing data.

use chrono::NaiveDate;
use entry::manager::scheduler::audit::{audit_series, Finding};
use entry::manager::scheduler::{rule, today_vn};
use sqlx::Row;

struct Args {
    today: String,
    budget: Option<String>,
}

fn parse_args() -> anyhow::Result<Args> {
    let mut today = today_vn();
    let mut budget = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--today" => {
                today = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--today needs a date"))?
            }
            "--budget" => budget = it.next(),
            "-h" | "--help" => {
                println!("check_recurring [--today YYYY-MM-DD] [--budget <budget_id>]  (needs DATABASE_URL)");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    NaiveDate::parse_from_str(&today, "%Y-%m-%d")?;
    Ok(Args { today, budget })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    let url = std::env::var("DATABASE_URL").map_err(|_| anyhow::anyhow!("DATABASE_URL not set"))?;
    let pool = sqlx::MySqlPool::connect(&url).await?;
    let today = NaiveDate::parse_from_str(&args.today, "%Y-%m-%d")?;

    let templates = sqlx::query(
        "SELECT id, budget_id, kind, amount_minor, description, created_by, recurrence_rule,
                DATE_FORMAT(entry_date, '%Y-%m-%d') AS entry_date,
                DATE_FORMAT(next_occurrence, '%Y-%m-%d') AS next_occurrence
         FROM entries
         WHERE is_recurring = TRUE AND recurrence_rule IS NOT NULL AND deleted_at IS NULL
           AND (? IS NULL OR budget_id = ?)
         ORDER BY budget_id, entry_date",
    )
    .bind(args.budget.as_deref())
    .bind(args.budget.as_deref())
    .fetch_all(&pool)
    .await?;

    println!("# Recurring entries audit\n");
    println!(
        "- Today: {}\n- Templates: {}\n",
        args.today,
        templates.len()
    );

    let (mut clean, mut with_findings, mut unsupported) = (0usize, 0usize, 0usize);
    for t in &templates {
        let id: String = t.try_get("id")?;
        let budget: String = t.try_get("budget_id")?;
        let desc: String = t.try_get("description")?;
        let rrule: String = t.try_get("recurrence_rule")?;
        let anchor_s: String = t.try_get("entry_date")?;
        let next: Option<String> = t.try_get("next_occurrence")?;
        let amount: i64 = t.try_get("amount_minor")?;

        let Some(rule) = rule::parse(&rrule) else {
            unsupported += 1;
            println!(
                "## `{id}` — {desc}\n\n- Rule `{rrule}` is not supported; v2 will cancel it.\n"
            );
            continue;
        };
        let anchor = NaiveDate::parse_from_str(&anchor_s, "%Y-%m-%d")?;

        let rows = sqlx::query(
            "SELECT id, DATE_FORMAT(entry_date, '%Y-%m-%d') AS d FROM entries
             WHERE budget_id = ? AND kind = ? AND amount_minor = ? AND description = ? AND created_by = ?
               AND is_recurring = FALSE AND deleted_at IS NULL AND id <> ? AND entry_date >= ?
             ORDER BY entry_date, created_at",
        )
        .bind(&budget)
        .bind(t.try_get::<String, _>("kind")?)
        .bind(amount)
        .bind(&desc)
        .bind(t.try_get::<String, _>("created_by")?)
        .bind(&id)
        .bind(&anchor_s)
        .fetch_all(&pool)
        .await?;
        let spawned: Vec<(String, NaiveDate)> = rows
            .iter()
            .filter_map(|r| {
                let eid: String = r.try_get("id").ok()?;
                let d: String = r.try_get("d").ok()?;
                Some((eid, NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()?))
            })
            .collect();

        let rep = audit_series(anchor, rule, &spawned, today);
        if rep.findings.is_empty() {
            clean += 1;
            continue;
        }
        with_findings += 1;
        println!("## `{id}` — {desc}\n");
        println!(
            "- Budget `{budget}` · amount {amount} · rule `{rrule}` · anchor {anchor_s} · next_occurrence {}",
            next.as_deref().unwrap_or("—")
        );
        println!(
            "- Expected occurrences up to today: {} · entries found: {}\n",
            rep.expected, rep.found
        );
        for f in rep.findings {
            match f {
                Finding::DuplicateFirst { entry_id, date } => {
                    println!("- First occurrence recorded twice: entry `{entry_id}` on {date}")
                }
                Finding::DuplicatePeriod {
                    period_date,
                    entry_ids,
                } => println!(
                    "- {} entries for the period of {period_date}: {}",
                    entry_ids.len(),
                    entry_ids
                        .iter()
                        .map(|e| format!("`{e}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Finding::WrongDate {
                    entry_id,
                    date,
                    expected,
                } => {
                    println!("- Entry `{entry_id}` on {date}, expected {expected}")
                }
                Finding::Missing { expected } => println!("- Missing occurrence on {expected}"),
            }
        }
        println!();
    }

    println!("---\n\n- Clean: {clean}\n- With findings: {with_findings}\n- Unsupported rule: {unsupported}");
    Ok(())
}
