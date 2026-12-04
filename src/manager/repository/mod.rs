pub mod transfers;

use anyhow::Result;
use chrono::Utc;
use sqlx::MySqlPool;

use crate::converters::{kind_to_db, DbAttachment, DbComment, DbEntry};
use crate::pb::service::entry::{EntryKind, ListParams, ListSummary, PageMeta};

pub struct EntryRepository {
    pool: MySqlPool,
}

/// Result of [`EntryRepository::spawn_occurrence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// The occurrence was recorded as a new entry (its id).
    Created(String),
    /// The template no longer points at this occurrence (another run handled it,
    /// or it was edited/cancelled meanwhile); nothing was written.
    AlreadyHandled,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub struct ListResult {
    pub entries: Vec<DbEntry>,
    pub meta: PageMeta,
    pub summary: Option<ListSummary>,
}

#[derive(Debug)]
pub struct EntrySummaryTotals {
    pub total_income: i64,
    pub total_expense: i64,
    /// Net of transfers (in − out); transfers are neutral for income/expense
    /// but move the balance.
    pub transfer_net: i64,
}

/// One aggregated row of `get_period_totals`.
#[derive(Debug, sqlx::FromRow)]
pub struct PeriodTotalsDbRow {
    pub budget_id: String,
    pub category_id: String,
    pub day: String,
    pub income: i64,
    pub expense: i64,
    pub transfer_in: i64,
    pub transfer_out: i64,
    pub cnt: i64,
}

/// Escape LIKE wildcards so user text is matched literally.
fn escape_like(q: &str) -> String {
    q.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Parse "1.500.000" / "1,500,000" / "50000" into minor units; None for anything else.
fn parse_amount_query(q: &str) -> Option<i64> {
    let digits: String = q
        .chars()
        .filter(|c| !matches!(c, '.' | ',' | ' ' | '\u{a0}'))
        .collect();
    if digits.is_empty() || digits.len() > 15 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A bind variable for dynamic query conditions — stored as String for sqlx query building.
pub type SqlBind = String;

// ---------------------------------------------------------------------------
// EntryQueryBuilder
// ---------------------------------------------------------------------------

pub struct EntryQueryBuilder<'a> {
    conditions: Vec<String>,
    binds: Vec<SqlBind>,
    params: &'a ListParams,
}

impl<'a> EntryQueryBuilder<'a> {
    pub fn new(params: &'a ListParams) -> Self {
        Self {
            conditions: vec!["e.deleted_at IS NULL".to_string()],
            binds: Vec::new(),
            params,
        }
    }

    pub fn apply_budget(
        mut self,
        bid: Option<&str>,
        bids: &[String],
        creator: Option<&str>,
    ) -> Self {
        if let Some(b) = bid {
            self.conditions.push("e.budget_id = ?".to_string());
            self.binds.push(b.to_string());
        } else if !bids.is_empty() {
            let placeholders = bids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            self.conditions
                .push(format!("e.budget_id IN ({placeholders})"));
            for id in bids {
                self.binds.push(id.clone());
            }
        } else if let Some(uid) = creator {
            self.conditions.push("e.created_by = ?".to_string());
            self.binds.push(uid.to_string());
        }
        self
    }

    pub fn apply_member(mut self) -> Self {
        let member_ids = &self.params.member_ids;
        if member_ids.is_empty() {
            return self;
        }
        let placeholders = member_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        self.conditions
            .push(format!("e.created_by IN ({placeholders})"));
        self.binds.extend(member_ids.iter().cloned());
        self
    }

    /// Free-text search over description, notes and tags. A query that looks
    /// like an amount ("1.500.000", "50,000") also matches that exact amount.
    pub fn apply_text(mut self) -> Self {
        if let Some(ref q) = self.params.q {
            let q = q.trim();
            if !q.is_empty() {
                let like = format!("%{}%", escape_like(q));
                let mut cond =
                    "(e.description LIKE ? OR e.notes LIKE ? OR e.tags LIKE ?".to_string();
                self.binds.extend([like.clone(), like.clone(), like]);
                if let Some(amount) = parse_amount_query(q) {
                    cond.push_str(" OR e.amount_minor = ?");
                    self.binds.push(amount.to_string());
                }
                cond.push(')');
                self.conditions.push(cond);
            }
        }
        self
    }

    pub fn apply_kind(mut self) -> Self {
        if let Some(ref kind) = self.params.kind {
            if kind == "transfer" {
                // Both legs of a transfer; fixed literals, nothing to bind.
                self.conditions
                    .push("e.kind IN ('transfer_out','transfer_in')".to_string());
            } else if !kind.is_empty() {
                self.conditions.push("e.kind = ?".to_string());
                self.binds.push(kind.clone());
            }
        }
        self
    }

    pub fn apply_category(mut self) -> Self {
        // Precedence: singular category_id wins if present; else repeated category_ids.
        let has_singular = self
            .params
            .category_id
            .as_ref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let has_plural = !self.params.category_ids.is_empty();
        if has_singular {
            self.conditions.push("e.category_id = ?".to_string());
            self.binds.push(self.params.category_id.clone().unwrap());
        } else if has_plural {
            let placeholders = self
                .params
                .category_ids
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            self.conditions
                .push(format!("e.category_id IN ({placeholders})"));
            for id in &self.params.category_ids {
                self.binds.push(id.clone());
            }
        }
        self
    }

    pub fn apply_date(mut self) -> Self {
        if let Some(ref df) = self.params.date_from {
            if !df.is_empty() {
                self.conditions.push("e.entry_date >= ?".to_string());
                self.binds.push(df.clone());
            }
        }
        if let Some(ref dt) = self.params.date_to {
            if !dt.is_empty() {
                self.conditions.push("e.entry_date <= ?".to_string());
                self.binds.push(dt.clone());
            }
        }
        self
    }

    pub fn apply_amount(mut self) -> Self {
        if let Some(min) = self.params.amount_min {
            self.conditions.push("e.amount_minor >= ?".to_string());
            self.binds.push(min.to_string());
        }
        if let Some(max) = self.params.amount_max {
            self.conditions.push("e.amount_minor <= ?".to_string());
            self.binds.push(max.to_string());
        }
        self
    }

    /// `tags` is a comma-separated list; an entry must carry EVERY listed tag (AND).
    /// Tags match exactly (not as substrings): tags are stored comma-joined, so FIND_IN_SET.
    pub fn apply_tags(mut self) -> Self {
        if let Some(ref tags) = self.params.tags {
            for tag in tags
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .take(20)
            {
                self.conditions
                    .push("FIND_IN_SET(?, e.tags) > 0".to_string());
                self.binds.push(tag.to_string());
            }
        }
        self
    }

    pub fn build_count(&self) -> (String, Vec<SqlBind>) {
        let where_clause = format!("WHERE {}", self.conditions.join(" AND "));
        let sql = format!("SELECT COUNT(*) as cnt FROM entries e {where_clause}");
        (sql, self.binds.clone())
    }

    pub fn build_summary(&self) -> (String, Vec<SqlBind>) {
        let where_clause = format!("WHERE {}", self.conditions.join(" AND "));
        let sql = format!(
            "SELECT CAST(COUNT(*) AS SIGNED) AS cnt, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'income' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS income, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'expense' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS expense, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'transfer_in' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS transfer_in, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'transfer_out' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS transfer_out \
             FROM entries e {where_clause}"
        );
        (sql, self.binds.clone())
    }

    pub fn build_data(
        &self,
        sort_col: &str,
        sort_dir: &str,
        limit: i64,
        offset: i64,
    ) -> (String, Vec<SqlBind>) {
        let where_clause = format!("WHERE {}", self.conditions.join(" AND "));
        let sql = format!(
            "SELECT e.id, e.budget_id, e.category_id, e.kind, e.amount_minor, e.description, \
                    DATE_FORMAT(e.entry_date, '%Y-%m-%d') AS entry_date, \
                    e.tags, e.notes, e.is_recurring, e.recurrence_rule, \
                    DATE_FORMAT(e.next_occurrence, '%Y-%m-%d') AS next_occurrence, \
                    e.split_group_id, e.split_total, e.transfer_group_id, e.counterparty_budget_id, e.counterparty_kind, \
                    e.created_by, e.created_at, e.updated_at, e.deleted_at, \
                    (SELECT COUNT(*) > 0 FROM entry_attachments a WHERE a.entry_id = e.id) AS has_attachment \
             FROM entries e {where_clause} \
             ORDER BY {sort_col} {sort_dir}, e.created_at {sort_dir}, e.id {sort_dir} \
             LIMIT ? OFFSET ?"
        );
        let mut binds = self.binds.clone();
        binds.push(limit.to_string());
        binds.push(offset.to_string());
        (sql, binds)
    }
}

impl EntryRepository {
    pub async fn new(database_url: &str) -> Result<Self> {
        let pool = sqlx::MySqlPool::connect(database_url).await?;
        philand_storage::migrate::run_idempotent(&pool, "./migrations")
            .await
            .map_err(philand_storage::StorageError::Migrate)?;
        Ok(Self { pool })
    }

    // -----------------------------------------------------------------------
    // Import keys (quick add retries)
    // -----------------------------------------------------------------------

    /// Claims `key` for this budget. False when someone already holds it.
    pub async fn reserve_import_key(
        &self,
        budget_id: &str,
        key: &str,
    ) -> Result<bool, sqlx::Error> {
        let done = sqlx::query(
            "INSERT IGNORE INTO entry_import_keys (budget_id, client_key, entry_id, created_at) \
             VALUES (?, ?, '', UNIX_TIMESTAMP())",
        )
        .bind(budget_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The entry a key produced; `Some("")` while its first request is still writing.
    pub async fn import_key_entry(
        &self,
        budget_id: &str,
        key: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT entry_id FROM entry_import_keys WHERE budget_id = ? AND client_key = ?",
        )
        .bind(budget_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn finish_import_key(
        &self,
        budget_id: &str,
        key: &str,
        entry_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE entry_import_keys SET entry_id = ? WHERE budget_id = ? AND client_key = ?",
        )
        .bind(entry_id)
        .bind(budget_id)
        .bind(key)
        .execute(&self.pool)
        .await
        .map(|_| ())
    }

    /// Frees a key whose write failed, so the corrected row can be sent again.
    pub async fn release_import_key(&self, budget_id: &str, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM entry_import_keys WHERE budget_id = ? AND client_key = ? AND entry_id = ''")
            .bind(budget_id)
            .bind(key)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    // -----------------------------------------------------------------------
    // Entry CRUD
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_entry(
        &self,
        budget_id: &str,
        category_id: Option<&str>,
        kind: EntryKind,
        amount: i64,
        description: &str,
        entry_date: &str,
        tags: &[String],
        notes: Option<&str>,
        created_by: &str,
    ) -> Result<DbEntry> {
        self.create_entry_full(
            budget_id,
            category_id,
            kind,
            amount,
            description,
            entry_date,
            tags,
            notes,
            created_by,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_entry_full(
        &self,
        budget_id: &str,
        category_id: Option<&str>,
        kind: EntryKind,
        amount: i64,
        description: &str,
        entry_date: &str,
        tags: &[String],
        notes: Option<&str>,
        created_by: &str,
        recurrence_rule: Option<&str>,
        split_group_id: Option<&str>,
        split_total: Option<i64>,
    ) -> Result<DbEntry> {
        let id = new_id();
        let now = Utc::now().naive_utc();
        let tags_str = tags.join(",");
        let is_recurring = recurrence_rule.is_some();
        // v1: next_occurrence = the template's own date, which made the scheduler record the
        // first occurrence a second time. v2 (RECURRING_V2): the occurrence after the template.
        let next_occ = match recurrence_rule {
            Some(rule) if crate::manager::scheduler::rule::v2_enabled() => {
                crate::manager::scheduler::rule::next_period_str(entry_date, rule, entry_date)
                    .or_else(|| Some(entry_date.to_string()))
            }
            Some(_) => Some(entry_date.to_string()),
            None => None,
        };
        sqlx::query(
            "INSERT INTO entries (id, budget_id, category_id, kind, amount_minor, description, entry_date, tags, notes, is_recurring, recurrence_rule, next_occurrence, split_group_id, split_total, created_by, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&id).bind(budget_id).bind(category_id).bind(kind_to_db(kind))
        .bind(amount).bind(description).bind(entry_date)
        .bind(if tags_str.is_empty() { None } else { Some(tags_str) })
        .bind(notes).bind(is_recurring).bind(recurrence_rule)
        .bind(next_occ.as_deref()).bind(split_group_id).bind(split_total)
        .bind(created_by).bind(now).bind(now)
        .execute(&self.pool).await?;
        self.get_entry(&id).await
    }

    pub async fn get_entry(&self, entry_id: &str) -> Result<DbEntry> {
        let row = sqlx::query_as::<_, DbEntry>(
            "SELECT e.id, e.budget_id, e.category_id, e.kind, e.amount_minor, e.description,
                    DATE_FORMAT(e.entry_date, '%Y-%m-%d') AS entry_date,
                    e.tags, e.notes, e.is_recurring, e.recurrence_rule,
                    DATE_FORMAT(e.next_occurrence, '%Y-%m-%d') AS next_occurrence,
                    e.split_group_id, e.split_total, e.transfer_group_id, e.counterparty_budget_id, e.counterparty_kind,
                    e.created_by, e.created_at, e.updated_at, e.deleted_at,
                    (SELECT COUNT(*) > 0 FROM entry_attachments a WHERE a.entry_id = e.id) AS has_attachment
             FROM entries e
             WHERE e.id = ? AND e.deleted_at IS NULL"
        )
        .bind(entry_id)
        .fetch_one(&self.pool).await?;
        Ok(row)
    }

    pub async fn list_entries(
        &self,
        budget_id: Option<&str>,
        budget_ids: &[String],
        user_id: Option<&str>,
        params: &ListParams,
    ) -> Result<ListResult> {
        let page = params.page.unwrap_or(1).max(1);
        let page_size = params.page_size.unwrap_or(20).clamp(1, 100);
        let offset = ((page - 1) * page_size) as i64;

        let sort_col = match params.sort_by.as_deref() {
            Some("amount") => "e.amount_minor",
            Some("description") => "e.description",
            _ => "e.entry_date",
        };
        let sort_dir = if params.sort_dir.as_deref() == Some("asc") {
            "ASC"
        } else {
            "DESC"
        };

        let qb = EntryQueryBuilder::new(params)
            .apply_budget(budget_id, budget_ids, user_id)
            .apply_member()
            .apply_text()
            .apply_kind()
            .apply_category()
            .apply_date()
            .apply_amount()
            .apply_tags();

        // Count
        let (count_sql, count_binds) = qb.build_count();
        let mut count_q = sqlx::query(&count_sql);
        for b in &count_binds {
            count_q = count_q.bind(b);
        }
        let total: i64 = count_q
            .fetch_one(&self.pool)
            .await
            .map(|r| sqlx::Row::try_get::<i64, _>(&r, "cnt").unwrap_or(0))
            .unwrap_or(0);

        // Data
        let (data_sql, data_binds) = qb.build_data(sort_col, sort_dir, page_size as i64, offset);
        let mut data_q = sqlx::query_as::<_, DbEntry>(&data_sql);
        for b in &data_binds {
            data_q = data_q.bind(b);
        }
        let entries = data_q.fetch_all(&self.pool).await?;

        let summary = if params.include_summary.unwrap_or(false) {
            let (sql, binds) = qb.build_summary();
            let mut q = sqlx::query(&sql);
            for b in &binds {
                q = q.bind(b);
            }
            let row = q.fetch_one(&self.pool).await?;
            let get = |c: &str| sqlx::Row::try_get::<i64, _>(&row, c).unwrap_or(0);
            Some(ListSummary {
                count: get("cnt"),
                income: get("income"),
                expense: get("expense"),
                transfer_in: get("transfer_in"),
                transfer_out: get("transfer_out"),
            })
        } else {
            None
        };

        let total_pages = ((total as f64) / (page_size as f64)).ceil() as i32;
        Ok(ListResult {
            summary,
            entries,
            meta: PageMeta {
                page,
                page_size,
                total_pages: total_pages.max(1),
                total_rows: total,
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_entry(
        &self,
        entry_id: &str,
        category_id: Option<&str>,
        kind: Option<EntryKind>,
        amount: Option<i64>,
        description: Option<&str>,
        entry_date: Option<&str>,
        tags: Option<&[String]>,
        notes: Option<&str>,
    ) -> Result<DbEntry> {
        let now = Utc::now().naive_utc();
        let mut parts: Vec<String> = vec!["updated_at = ?".to_string()];
        if category_id.is_some() {
            parts.push("category_id = ?".to_string());
        }
        if kind.is_some() {
            parts.push("kind = ?".to_string());
        }
        if amount.is_some() {
            parts.push("amount_minor = ?".to_string());
        }
        if description.is_some() {
            parts.push("description = ?".to_string());
        }
        if entry_date.is_some() {
            parts.push("entry_date = ?".to_string());
        }
        if tags.is_some() {
            parts.push("tags = ?".to_string());
        }
        if notes.is_some() {
            parts.push("notes = ?".to_string());
        }
        let sql = format!(
            "UPDATE entries SET {} WHERE id = ? AND deleted_at IS NULL",
            parts.join(", ")
        );
        let mut q = sqlx::query(&sql).bind(now);
        if let Some(v) = category_id {
            q = q.bind(v);
        }
        if let Some(v) = kind {
            q = q.bind(kind_to_db(v));
        }
        if let Some(v) = amount {
            q = q.bind(v);
        }
        if let Some(v) = description {
            q = q.bind(v);
        }
        if let Some(v) = entry_date {
            q = q.bind(v);
        }
        if let Some(v) = tags {
            q = q.bind(v.join(","));
        }
        if let Some(v) = notes {
            q = q.bind(v);
        }
        q.bind(entry_id).execute(&self.pool).await?;
        self.get_entry(entry_id).await
    }

    pub async fn delete_entry(&self, entry_id: &str) -> Result<()> {
        let now = Utc::now().naive_utc();
        sqlx::query("UPDATE entries SET deleted_at = ?, updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(entry_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_entry_budget_id(&self, entry_id: &str) -> Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT budget_id FROM entries WHERE id = ? AND deleted_at IS NULL")
                .bind(entry_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(v,)| v))
    }

    /// User who created the entry.
    pub async fn get_entry_creator(&self, entry_id: &str) -> Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT created_by FROM entries WHERE id = ? AND deleted_at IS NULL")
                .bind(entry_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(v,)| v))
    }

    /// Distinct authors of the live comments on an entry.
    pub async fn list_comment_authors(&self, entry_id: &str) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT user_id FROM entry_comments WHERE entry_id = ? AND deleted_at IS NULL",
        )
        .bind(entry_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(v,)| v).collect())
    }

    // -----------------------------------------------------------------------
    // Comments
    // -----------------------------------------------------------------------

    pub async fn add_comment(
        &self,
        entry_id: &str,
        body: &str,
        created_by: &str,
    ) -> Result<DbComment> {
        let id = new_id();
        let now = Utc::now().naive_utc();
        sqlx::query("INSERT INTO entry_comments (id, entry_id, comment_text, user_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&id).bind(entry_id).bind(body).bind(created_by).bind(now).bind(now)
            .execute(&self.pool).await?;
        self.get_comment(&id).await
    }

    pub async fn get_comment(&self, comment_id: &str) -> Result<DbComment> {
        let row = sqlx::query_as::<_, DbComment>(
            "SELECT id, entry_id, comment_text, user_id, created_at, updated_at, deleted_at FROM entry_comments WHERE id = ? AND deleted_at IS NULL"
        ).bind(comment_id).fetch_one(&self.pool).await?;
        Ok(row)
    }

    pub async fn edit_comment(&self, comment_id: &str, body: &str) -> Result<DbComment> {
        let now = Utc::now().naive_utc();
        sqlx::query("UPDATE entry_comments SET comment_text = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL")
            .bind(body).bind(now).bind(comment_id)
            .execute(&self.pool).await?;
        self.get_comment(comment_id).await
    }

    pub async fn delete_comment(&self, comment_id: &str) -> Result<()> {
        let now = Utc::now().naive_utc();
        sqlx::query("UPDATE entry_comments SET deleted_at = ?, updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(comment_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_comments(&self, entry_id: &str) -> Result<Vec<DbComment>> {
        let rows = sqlx::query_as::<_, DbComment>(
            "SELECT id, entry_id, comment_text, user_id, created_at, updated_at, deleted_at FROM entry_comments WHERE entry_id = ? AND deleted_at IS NULL ORDER BY created_at ASC"
        ).bind(entry_id).fetch_all(&self.pool).await?;
        Ok(rows)
    }

    pub async fn get_comment_entry_id(&self, comment_id: &str) -> Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT entry_id FROM entry_comments WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(v,)| v))
    }

    // -----------------------------------------------------------------------
    // Attachments
    // -----------------------------------------------------------------------

    pub async fn attach_file(
        &self,
        entry_id: &str,
        file_id: &str,
        file_name: &str,
        created_by: &str,
    ) -> Result<DbAttachment> {
        let id = new_id();
        let now = Utc::now().naive_utc();
        sqlx::query("INSERT INTO entry_attachments (id, entry_id, file_id, file_name, user_id, created_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&id).bind(entry_id).bind(file_id).bind(file_name).bind(created_by).bind(now)
            .execute(&self.pool).await?;
        let row = sqlx::query_as::<_, DbAttachment>(
            "SELECT id, entry_id, file_id, file_name, user_id, created_at FROM entry_attachments WHERE id = ?"
        ).bind(&id).fetch_one(&self.pool).await?;
        Ok(row)
    }

    pub async fn remove_attachment(&self, attachment_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM entry_attachments WHERE id = ?")
            .bind(attachment_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_attachments(&self, entry_id: &str) -> Result<Vec<DbAttachment>> {
        let rows = sqlx::query_as::<_, DbAttachment>(
            "SELECT id, entry_id, file_id, file_name, user_id, created_at FROM entry_attachments WHERE entry_id = ? ORDER BY created_at ASC"
        ).bind(entry_id).fetch_all(&self.pool).await?;
        Ok(rows)
    }

    pub async fn get_attachment_entry_id(&self, attachment_id: &str) -> Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT entry_id FROM entry_attachments WHERE id = ?")
                .bind(attachment_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(v,)| v))
    }

    // -----------------------------------------------------------------------
    // Recurring entries
    // -----------------------------------------------------------------------

    pub async fn update_recurrence_rule(
        &self,
        entry_id: &str,
        rule: Option<&str>,
    ) -> Result<DbEntry> {
        if crate::manager::scheduler::rule::v2_enabled() {
            return self.update_recurrence_rule_v2(entry_id, rule).await;
        }
        let now = Utc::now().naive_utc();
        let is_recurring = rule.is_some();
        sqlx::query(
            "UPDATE entries SET recurrence_rule = ?, is_recurring = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL"
        )
        .bind(rule).bind(is_recurring).bind(now).bind(entry_id)
        .execute(&self.pool).await?;
        self.get_entry(entry_id).await
    }

    /// v2: setting a rule also schedules the first occurrence from today on (anchored on the
    /// entry's date, no backfill of past periods); cancelling clears next_occurrence.
    async fn update_recurrence_rule_v2(
        &self,
        entry_id: &str,
        rule: Option<&str>,
    ) -> Result<DbEntry> {
        use crate::manager::scheduler::rule as r;
        let now = Utc::now().naive_utc();
        let next = match rule {
            Some(rrule) => {
                let entry = self.get_entry(entry_id).await?;
                let today = crate::manager::scheduler::today_vn();
                let yesterday = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d")
                    .ok()
                    .and_then(|d| d.pred_opt())
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or(today);
                let after = std::cmp::max(entry.entry_date.clone(), yesterday);
                r::next_after_str(&entry.entry_date, rrule, &after)
            }
            None => None,
        };
        sqlx::query(
            "UPDATE entries SET recurrence_rule = ?, is_recurring = ?, next_occurrence = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL"
        )
        .bind(rule).bind(rule.is_some()).bind(next.as_deref()).bind(now).bind(entry_id)
        .execute(&self.pool).await?;
        self.get_entry(entry_id).await
    }

    /// Records one due occurrence of a recurring template and advances the template, in one
    /// transaction. The advance only applies while the template still points at `occ`, so a
    /// concurrent run, a crash between the two writes, or an edit meanwhile never duplicates it.
    pub async fn spawn_occurrence(
        &self,
        template: &DbEntry,
        occ: &str,
        next: &str,
    ) -> Result<SpawnOutcome> {
        let now = Utc::now().naive_utc();
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE entries SET next_occurrence = ?, updated_at = ?
             WHERE id = ? AND next_occurrence = ? AND is_recurring = TRUE AND deleted_at IS NULL",
        )
        .bind(next)
        .bind(now)
        .bind(&template.id)
        .bind(occ)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if advanced == 0 {
            tx.rollback().await?;
            return Ok(SpawnOutcome::AlreadyHandled);
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO entries (id, budget_id, category_id, kind, amount_minor, description, entry_date, tags, notes, is_recurring, recurrence_rule, next_occurrence, split_group_id, split_total, created_by, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, FALSE, NULL, NULL, NULL, NULL, ?, ?, ?)"
        )
        .bind(&id).bind(&template.budget_id).bind(template.category_id.as_deref())
        .bind(&template.kind).bind(template.amount_minor).bind(&template.description)
        .bind(occ).bind(template.tags.as_deref().filter(|t| !t.is_empty()))
        .bind(template.notes.as_deref()).bind(&template.created_by).bind(now).bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SpawnOutcome::Created(id))
    }

    /// Moves a template's next_occurrence from `from` to `to` only if it is still `from`.
    /// Returns whether the row changed.
    pub async fn advance_next_occurrence_if(
        &self,
        entry_id: &str,
        from: &str,
        to: &str,
    ) -> Result<bool> {
        let now = Utc::now().naive_utc();
        let n = sqlx::query(
            "UPDATE entries SET next_occurrence = ?, updated_at = ?
             WHERE id = ? AND next_occurrence = ? AND deleted_at IS NULL",
        )
        .bind(to)
        .bind(now)
        .bind(entry_id)
        .bind(from)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n == 1)
    }

    /// Active recurring templates of the given budgets, soonest next occurrence first.
    pub async fn list_recurring(&self, budget_ids: &[String]) -> Result<Vec<DbEntry>> {
        if budget_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = vec!["?"; budget_ids.len()].join(",");
        let sql = format!(
            "SELECT e.id, e.budget_id, e.category_id, e.kind, e.amount_minor, e.description,
                    DATE_FORMAT(e.entry_date, '%Y-%m-%d') AS entry_date,
                    e.tags, e.notes, e.is_recurring, e.recurrence_rule,
                    DATE_FORMAT(e.next_occurrence, '%Y-%m-%d') AS next_occurrence,
                    e.split_group_id, e.split_total, e.transfer_group_id, e.counterparty_budget_id, e.counterparty_kind,
                    e.created_by, e.created_at, e.updated_at, e.deleted_at,
                    0 AS has_attachment
             FROM entries e
             WHERE e.is_recurring = TRUE
               AND e.recurrence_rule IS NOT NULL
               AND e.deleted_at IS NULL
               AND e.budget_id IN ({placeholders})
             ORDER BY e.next_occurrence IS NULL, e.next_occurrence, e.description
             LIMIT 500"
        );
        let mut q = sqlx::query_as::<_, DbEntry>(&sql);
        for id in budget_ids {
            q = q.bind(id);
        }
        Ok(q.fetch_all(&self.pool).await?)
    }

    /// Returns all active recurring entries whose next_occurrence <= today
    pub async fn list_due_recurring(&self, today: &str) -> Result<Vec<DbEntry>> {
        let rows = sqlx::query_as::<_, DbEntry>(
            "SELECT e.id, e.budget_id, e.category_id, e.kind, e.amount_minor, e.description,
                    DATE_FORMAT(e.entry_date, '%Y-%m-%d') AS entry_date,
                    e.tags, e.notes, e.is_recurring, e.recurrence_rule,
                    DATE_FORMAT(e.next_occurrence, '%Y-%m-%d') AS next_occurrence,
                    e.split_group_id, e.split_total, e.transfer_group_id, e.counterparty_budget_id, e.counterparty_kind,
                    e.created_by, e.created_at, e.updated_at, e.deleted_at,
                    0 AS has_attachment
             FROM entries e
             WHERE e.is_recurring = TRUE
               AND e.recurrence_rule IS NOT NULL
               AND e.next_occurrence <= ?
               AND e.deleted_at IS NULL",
        )
        .bind(today)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Advance next_occurrence after spawning a new entry
    pub async fn advance_next_occurrence(&self, entry_id: &str, next_date: &str) -> Result<()> {
        let now = Utc::now().naive_utc();
        sqlx::query("UPDATE entries SET next_occurrence = ?, updated_at = ? WHERE id = ?")
            .bind(next_date)
            .bind(now)
            .bind(entry_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Summary aggregation
    // -----------------------------------------------------------------------

    pub async fn get_entry_summary_totals(&self, budget_id: &str) -> Result<EntrySummaryTotals> {
        #[derive(Debug, sqlx::FromRow)]
        struct SummaryRow {
            total_income: i64,
            total_expense: i64,
            transfer_net: i64,
        }

        let row: Option<SummaryRow> = sqlx::query_as(
            r#"
SELECT
  CAST(COALESCE(SUM(CASE WHEN kind = 'income' THEN amount_minor ELSE 0 END), 0) AS SIGNED) AS total_income,
  CAST(COALESCE(SUM(CASE WHEN kind = 'expense' THEN amount_minor ELSE 0 END), 0) AS SIGNED) AS total_expense,
  CAST(COALESCE(SUM(CASE WHEN kind = 'transfer_in' THEN CAST(amount_minor AS SIGNED)
                         WHEN kind = 'transfer_out' THEN -CAST(amount_minor AS SIGNED)
                         ELSE 0 END), 0) AS SIGNED) AS transfer_net
FROM entries
WHERE BINARY budget_id = BINARY ?
  AND deleted_at IS NULL
"#,
        )
        .bind(budget_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map_or(
            EntrySummaryTotals {
                total_income: 0,
                total_expense: 0,
                transfer_net: 0,
            },
            |r| EntrySummaryTotals {
                total_income: r.total_income,
                total_expense: r.total_expense,
                transfer_net: r.transfer_net,
            },
        ))
    }

    // -----------------------------------------------------------------------
    // Period totals (consumed by budget / category / insight over gRPC)
    // -----------------------------------------------------------------------

    /// Aggregates income / expense / transfers for `budget_ids` over
    /// `[date_from, date_to)`. `date_*` are local calendar dates.
    pub async fn get_period_totals(
        &self,
        budget_ids: &[String],
        date_from: &str,
        date_to: &str,
        group_by_category: bool,
        group_by_day: bool,
    ) -> Result<Vec<PeriodTotalsDbRow>> {
        let placeholders = budget_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let cat_expr = if group_by_category {
            "COALESCE(e.category_id, '')"
        } else {
            "''"
        };
        let day_expr = if group_by_day {
            "DATE_FORMAT(e.entry_date, '%Y-%m-%d')"
        } else {
            "''"
        };
        let sql = format!(
            "SELECT e.budget_id AS budget_id, \
                    {cat_expr} AS category_id, \
                    {day_expr} AS day, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'income' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS income, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'expense' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS expense, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'transfer_in' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS transfer_in, \
                    CAST(COALESCE(SUM(CASE WHEN e.kind = 'transfer_out' THEN e.amount_minor ELSE 0 END), 0) AS SIGNED) AS transfer_out, \
                    CAST(COUNT(*) AS SIGNED) AS cnt \
             FROM entries e \
             WHERE e.deleted_at IS NULL \
               AND e.budget_id IN ({placeholders}) \
               AND e.entry_date >= ? AND e.entry_date < ? \
             GROUP BY 1, 2, 3 \
             ORDER BY 1, 2, 3"
        );
        let mut q = sqlx::query_as::<_, PeriodTotalsDbRow>(&sql);
        for id in budget_ids {
            q = q.bind(id);
        }
        Ok(q.bind(date_from)
            .bind(date_to)
            .fetch_all(&self.pool)
            .await?)
    }

    // -----------------------------------------------------------------------
    // Split entries
    // -----------------------------------------------------------------------

    pub async fn list_split_legs(&self, split_group_id: &str) -> Result<Vec<DbEntry>> {
        let rows = sqlx::query_as::<_, DbEntry>(
            "SELECT e.id, e.budget_id, e.category_id, e.kind, e.amount_minor, e.description,
                    DATE_FORMAT(e.entry_date, '%Y-%m-%d') AS entry_date,
                    e.tags, e.notes, e.is_recurring, e.recurrence_rule,
                    DATE_FORMAT(e.next_occurrence, '%Y-%m-%d') AS next_occurrence,
                    e.split_group_id, e.split_total, e.transfer_group_id, e.counterparty_budget_id, e.counterparty_kind,
                    e.created_by, e.created_at, e.updated_at, e.deleted_at,
                    (SELECT COUNT(*) > 0 FROM entry_attachments a WHERE a.entry_id = e.id) AS has_attachment
             FROM entries e
             WHERE e.split_group_id = ? AND e.deleted_at IS NULL
             ORDER BY e.created_at ASC"
        )
        .bind(split_group_id)
        .fetch_all(&self.pool).await?;
        Ok(rows)
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn amount_queries_parse_with_separators() {
        assert_eq!(parse_amount_query("1.500.000"), Some(1_500_000));
        assert_eq!(parse_amount_query("50,000"), Some(50_000));
        assert_eq!(parse_amount_query("cafe"), None);
        assert_eq!(parse_amount_query("12a"), None);
        assert_eq!(parse_amount_query(""), None);
    }

    #[test]
    fn like_wildcards_are_escaped() {
        assert_eq!(escape_like("50%_off"), "50\\%\\_off");
    }

    #[test]
    fn text_search_covers_notes_tags_and_amount() {
        let params = ListParams {
            q: Some("2.000".into()),
            ..Default::default()
        };
        let qb = EntryQueryBuilder::new(&params).apply_text();
        let (sql, binds) = qb.build_count();
        assert!(sql.contains("e.notes LIKE ?") && sql.contains("e.tags LIKE ?"));
        assert!(sql.contains("e.amount_minor = ?"));
        assert_eq!(binds.last().map(String::as_str), Some("2000"));
        let (ssql, sbinds) = qb.build_summary();
        assert!(ssql.contains("transfer_out") && !ssql.contains("LIMIT"));
        assert_eq!(sbinds, binds);
    }
}
