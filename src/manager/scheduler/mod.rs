use chrono::Datelike;
/// Recurring entry scheduler — runs as a background tokio task.
///
/// Every hour it queries `entries` for rows where:
///   - `is_recurring = TRUE`
///   - `next_occurrence <= today (UTC+7)`
///
/// For each due entry it:
///   1. Creates a new entry with the same fields (but a fresh id + today's date)
///   2. Advances `next_occurrence` on the template entry using the RRULE
///
/// RRULE parsing is intentionally minimal for v1 — only FREQ + INTERVAL are
/// supported (DAILY / WEEKLY / MONTHLY / YEARLY).
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::time::{interval, Duration};
use tracing::{error, info, warn};

use crate::converters::kind_from_db;
use crate::manager::repository::{EntryRepository, SpawnOutcome};

pub mod audit;
pub mod rule;

/// Most occurrences one template may catch up on in a single tick (v2).
pub const MAX_CATCH_UP: usize = 24;

/// Re-checks, at spawn time, that the template's creator may still record a
/// manual entry in its budget (role, budget type). Implemented by `EntryBiz`.
pub trait RecurringGuard: Send + Sync {
    fn allows<'a>(
        &'a self,
        budget_id: &'a str,
        user_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

/// Parse a minimal RRULE and return the next date after `current`.
/// Supported: FREQ=DAILY|WEEKLY|MONTHLY|YEARLY with optional INTERVAL=N.
pub fn next_occurrence(current: &str, rrule: &str) -> Option<String> {
    use chrono::NaiveDate;
    let date = NaiveDate::parse_from_str(current, "%Y-%m-%d").ok()?;

    let mut freq = "";
    let mut interval: i64 = 1;

    for part in rrule.split(';') {
        let mut kv = part.splitn(2, '=');
        match (kv.next(), kv.next()) {
            (Some("FREQ"), Some(v)) => freq = v,
            (Some("INTERVAL"), Some(v)) => interval = v.parse().unwrap_or(1),
            _ => {}
        }
    }

    let next = match freq {
        "DAILY" => date + chrono::Duration::days(interval),
        "WEEKLY" => date + chrono::Duration::weeks(interval),
        "MONTHLY" => {
            let months = date.month() as i64 + interval;
            let year = date.year() + ((months - 1) / 12) as i32;
            let month = ((months - 1) % 12 + 1) as u32;
            let day = date.day().min(days_in_month(year, month));
            NaiveDate::from_ymd_opt(year, month, day)?
        }
        "YEARLY" => {
            NaiveDate::from_ymd_opt(date.year() + interval as i32, date.month(), date.day())?
        }
        _ => return None,
    };

    Some(next.format("%Y-%m-%d").to_string())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let next_month = if month == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    next_month
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

/// Runs forever, ticking hourly. `RECURRING_V2` picks the anchored,
/// transactional tick (plan 2026-12-01 M0.2); otherwise the v1 tick runs unchanged.
pub async fn run(repo: Arc<EntryRepository>, guard: Arc<dyn RecurringGuard>) {
    let v2 = rule::v2_enabled();
    info!("Recurring scheduler mode: {}", if v2 { "v2" } else { "v1" });
    let mut ticker = interval(Duration::from_secs(3600)); // every hour
    loop {
        ticker.tick().await;
        let res = if v2 {
            tick_v2(&repo, guard.as_ref(), &today_vn())
                .await
                .map(|_| ())
        } else {
            tick(&repo).await
        };
        if let Err(e) = res {
            error!("Recurring scheduler error: {e}");
        }
    }
}

/// Today's date in Vietnam (UTC+7), as `YYYY-MM-DD`.
pub fn today_vn() -> String {
    use chrono::FixedOffset;
    let tz = FixedOffset::east_opt(7 * 3600).unwrap();
    chrono::Utc::now()
        .with_timezone(&tz)
        .format("%Y-%m-%d")
        .to_string()
}

/// One v2 pass over every due template. Each due occurrence is written with its
/// own date and the template's `next_occurrence` is advanced in the same
/// transaction, guarded by the occurrence being processed, so a crash or a
/// second replica can never record the same occurrence twice.
/// Returns how many entries were created.
pub async fn tick_v2(
    repo: &EntryRepository,
    guard: &dyn RecurringGuard,
    today: &str,
) -> anyhow::Result<usize> {
    let due = repo.list_due_recurring(today).await?;
    let mut created = 0usize;
    for template in due {
        let (Some(rrule), Some(mut occ)) = (
            template.recurrence_rule.clone(),
            template.next_occurrence.clone(),
        ) else {
            continue;
        };
        if rule::parse(&rrule).is_none() {
            warn!(template = %template.id, rule = %rrule, "unsupported recurrence rule; cancelling recurrence");
            let _ = repo.update_recurrence_rule(&template.id, None).await;
            continue;
        }
        if !guard
            .allows(&template.budget_id, &template.created_by)
            .await
        {
            warn!(template = %template.id, budget = %template.budget_id, "recurring entry skipped: creator can no longer record entries in this budget");
            continue;
        }
        // Templates created by v1 start with next_occurrence = their own date, which the
        // template entry already covers: move past it without writing anything.
        if occ.as_str() <= template.entry_date.as_str() {
            let Some(next) =
                rule::next_period_str(&template.entry_date, &rrule, &template.entry_date)
            else {
                continue;
            };
            if !repo
                .advance_next_occurrence_if(&template.id, &occ, &next)
                .await?
            {
                continue;
            }
            occ = next;
        }
        let mut n = 0usize;
        while occ.as_str() <= today && n < MAX_CATCH_UP {
            let Some(next) = rule::next_period_str(&template.entry_date, &rrule, &occ) else {
                warn!(template = %template.id, "could not compute the next occurrence; stopping this template");
                break;
            };
            match repo.spawn_occurrence(&template, &occ, &next).await? {
                SpawnOutcome::Created(id) => {
                    info!(template = %template.id, entry = %id, date = %occ, "spawned recurring entry");
                    created += 1;
                }
                SpawnOutcome::AlreadyHandled => break,
            }
            occ = next;
            n += 1;
        }
        if n == MAX_CATCH_UP && occ.as_str() <= today {
            warn!(template = %template.id, "catch-up limit reached; the rest follows on the next tick");
        }
    }
    Ok(created)
}

async fn tick(repo: &EntryRepository) -> anyhow::Result<()> {
    let today = {
        use chrono::FixedOffset;
        let tz = FixedOffset::east_opt(7 * 3600).unwrap();
        chrono::Utc::now()
            .with_timezone(&tz)
            .format("%Y-%m-%d")
            .to_string()
    };

    let due = repo.list_due_recurring(&today).await?;
    if due.is_empty() {
        return Ok(());
    }

    info!("Recurring scheduler: {} entries due on {today}", due.len());

    for template in due {
        let rule = match &template.recurrence_rule {
            Some(r) => r.clone(),
            None => continue,
        };

        let kind = kind_from_db(&template.kind);
        let tags: Vec<String> = template
            .tags
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.trim().to_string())
            .collect();

        // Create the new occurrence
        match repo
            .create_entry(
                &template.budget_id,
                template.category_id.as_deref(),
                kind,
                template.amount_minor,
                &template.description,
                &today,
                &tags,
                template.notes.as_deref(),
                &template.created_by,
            )
            .await
        {
            Ok(new_entry) => {
                info!(
                    "Spawned recurring entry {} from template {}",
                    new_entry.id, template.id
                );
            }
            Err(e) => {
                error!("Failed to spawn recurring entry from {}: {e}", template.id);
                continue;
            }
        }

        // Advance next_occurrence on the template
        if let Some(next) = next_occurrence(&today, &rule) {
            if let Err(e) = repo.advance_next_occurrence(&template.id, &next).await {
                error!("Failed to advance next_occurrence for {}: {e}", template.id);
            }
        } else {
            // Unrecognised RRULE — cancel recurrence to avoid infinite loop
            let _ = repo.update_recurrence_rule(&template.id, None).await;
        }
    }

    Ok(())
}
