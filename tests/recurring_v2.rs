//! Recurring scheduler v2 (plan 2026-12-01 M0.2, ADR-0003): anchored dates, catch-up with the
//! right dates, no duplicate first occurrence, one transaction per occurrence, permission
//! re-check. Needs MySQL:
//! `DATABASE_URL=... cargo test --test recurring_v2 -- --ignored`.

use std::future::Future;
use std::pin::Pin;

use entry::manager::repository::EntryRepository;
use entry::manager::scheduler::{tick_v2, RecurringGuard};
use entry::pb::service::entry::EntryKind;

/// The scheduler scans every due template in the database, so these tests run one at a time.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Allow;
impl RecurringGuard for Allow {
    fn allows<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }
}

struct DenyBudget(String);
impl RecurringGuard for DenyBudget {
    fn allows<'a>(
        &'a self,
        budget_id: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let deny = budget_id == self.0;
        Box::pin(async move { !deny })
    }
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn setup() -> (EntryRepository, sqlx::MySqlPool) {
    std::env::set_var("RECURRING_V2", "1");
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let repo = EntryRepository::new(&url).await.expect("repo + migrations");
    let pool = sqlx::MySqlPool::connect(&url).await.expect("pool");
    (repo, pool)
}

async fn template(repo: &EntryRepository, budget: &str, date: &str, rule: &str) -> String {
    repo.create_entry_full(
        budget,
        None,
        EntryKind::Expense,
        260_000,
        "Internet",
        date,
        &[],
        None,
        "user-1",
        Some(rule),
        None,
        None,
    )
    .await
    .expect("create template")
    .id
}

/// Dates of the non-template entries of a budget, ascending.
async fn spawned_dates(pool: &sqlx::MySqlPool, budget: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT DATE_FORMAT(entry_date, '%Y-%m-%d') FROM entries
         WHERE budget_id = ? AND is_recurring = FALSE AND deleted_at IS NULL ORDER BY entry_date",
    )
    .bind(budget)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn next_occ(repo: &EntryRepository, id: &str) -> Option<String> {
    repo.get_entry(id).await.unwrap().next_occurrence
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn first_occurrence_is_not_recorded_twice() {
    let _g = LOCK.lock().await;
    let (repo, pool) = setup().await;
    let b = uuid();
    let t = template(&repo, &b, "2026-01-31", "FREQ=MONTHLY").await;
    assert_eq!(next_occ(&repo, &t).await.as_deref(), Some("2026-02-28"));
    tick_v2(&repo, &Allow, "2026-01-31").await.unwrap();
    assert!(spawned_dates(&pool, &b).await.is_empty());
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn catch_up_uses_each_occurrence_date_and_keeps_the_anchor_day() {
    let _g = LOCK.lock().await;
    let (repo, pool) = setup().await;
    let b = uuid();
    let t = template(&repo, &b, "2026-01-31", "FREQ=MONTHLY").await;
    tick_v2(&repo, &Allow, "2026-05-01").await.unwrap();
    assert_eq!(
        spawned_dates(&pool, &b).await,
        ["2026-02-28", "2026-03-31", "2026-04-30"]
    );
    assert_eq!(next_occ(&repo, &t).await.as_deref(), Some("2026-05-31"));
    // running again the same day changes nothing
    tick_v2(&repo, &Allow, "2026-05-01").await.unwrap();
    assert_eq!(spawned_dates(&pool, &b).await.len(), 3);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn concurrent_ticks_never_duplicate() {
    let _g = LOCK.lock().await;
    let (repo, pool) = setup().await;
    let b = uuid();
    template(&repo, &b, "2026-01-10", "FREQ=MONTHLY").await;
    let (r1, r2) = tokio::join!(
        tick_v2(&repo, &Allow, "2026-04-10"),
        tick_v2(&repo, &Allow, "2026-04-10")
    );
    r1.unwrap();
    r2.unwrap();
    assert_eq!(
        spawned_dates(&pool, &b).await,
        ["2026-02-10", "2026-03-10", "2026-04-10"]
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn skips_when_the_creator_may_no_longer_record_entries() {
    let _g = LOCK.lock().await;
    let (repo, pool) = setup().await;
    let b = uuid();
    let t = template(&repo, &b, "2026-01-10", "FREQ=MONTHLY").await;
    tick_v2(&repo, &DenyBudget(b.clone()), "2026-03-10")
        .await
        .unwrap();
    assert!(spawned_dates(&pool, &b).await.is_empty());
    assert_eq!(next_occ(&repo, &t).await.as_deref(), Some("2026-02-10"));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn v1_templates_are_taken_over_without_duplicates() {
    let _g = LOCK.lock().await;
    let (repo, pool) = setup().await;

    // v1 created next_occurrence = the template's own date
    let b1 = uuid();
    let t1 = template(&repo, &b1, "2026-03-15", "FREQ=MONTHLY").await;
    sqlx::query("UPDATE entries SET next_occurrence = entry_date WHERE id = ?")
        .bind(&t1)
        .execute(&pool)
        .await
        .unwrap();
    tick_v2(&repo, &Allow, "2026-03-15").await.unwrap();
    assert!(spawned_dates(&pool, &b1).await.is_empty());
    assert_eq!(next_occ(&repo, &t1).await.as_deref(), Some("2026-04-15"));

    // v1 drift left a 31st series on the 28th of March
    let b2 = uuid();
    let t2 = template(&repo, &b2, "2026-01-31", "FREQ=MONTHLY").await;
    sqlx::query("UPDATE entries SET next_occurrence = '2026-03-28' WHERE id = ?")
        .bind(&t2)
        .execute(&pool)
        .await
        .unwrap();
    tick_v2(&repo, &Allow, "2026-04-30").await.unwrap();
    assert_eq!(
        spawned_dates(&pool, &b2).await,
        ["2026-03-28", "2026-04-30"]
    );
    assert_eq!(next_occ(&repo, &t2).await.as_deref(), Some("2026-05-31"));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn setting_a_rule_schedules_from_today_without_backfill() {
    let _g = LOCK.lock().await;
    let (repo, _pool) = setup().await;
    let b = uuid();
    let e = repo
        .create_entry(
            &b,
            None,
            EntryKind::Expense,
            100_000,
            "Gym",
            "2025-01-10",
            &[],
            None,
            "user-1",
        )
        .await
        .unwrap();
    let today = entry::manager::scheduler::today_vn();
    let updated = repo
        .update_recurrence_rule(&e.id, Some("FREQ=MONTHLY"))
        .await
        .unwrap();
    let next = updated.next_occurrence.expect("scheduled");
    assert!(next >= today, "{next} should not be before {today}");
    assert!(next.ends_with("-10"), "{next} keeps the anchor day");
    let cancelled = repo.update_recurrence_rule(&e.id, None).await.unwrap();
    assert_eq!(cancelled.next_occurrence, None);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn list_recurring_returns_only_live_templates_of_the_budgets() {
    let _g = LOCK.lock().await;
    let (repo, _pool) = setup().await;
    let (b1, b2, other) = (uuid(), uuid(), uuid());
    let t1 = template(&repo, &b1, "2026-01-20", "FREQ=MONTHLY").await;
    let t2 = template(&repo, &b2, "2026-01-05", "FREQ=MONTHLY").await;
    let gone = template(&repo, &b1, "2026-01-01", "FREQ=WEEKLY").await;
    repo.update_recurrence_rule(&gone, None).await.unwrap();
    template(&repo, &other, "2026-01-01", "FREQ=DAILY").await;
    repo.create_entry(
        &b1,
        None,
        EntryKind::Expense,
        1,
        "one-off",
        "2026-01-02",
        &[],
        None,
        "user-1",
    )
    .await
    .unwrap();

    let ids: Vec<String> = repo
        .list_recurring(&[b1.clone(), b2.clone()])
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    // soonest next occurrence first: b2 (05/02) before b1 (20/02)
    assert_eq!(ids, vec![t2, t1]);
    assert!(repo.list_recurring(&[]).await.unwrap().is_empty());
}
