#![allow(clippy::result_large_err)]
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::Status;

use crate::converters::{map_attachment, map_comment, map_entry};
use crate::manager::client::BudgetClient;
use crate::manager::repository::EntryRepository;
use crate::pb::service::budget::BudgetRole;
use crate::pb::service::entry::{
    Attachment, BulkImportEntriesResponse, BulkImportRow, BulkImportRowResult, Comment,
    CreateSplitEntryResponse, Entry, EntryKind, EntrySummary, ListParams, ListSummary, PageMeta,
};

mod transfer;

pub struct EntryBiz {
    pub repo: Arc<EntryRepository>,
    pub budget_client: Arc<Mutex<BudgetClient>>,
    /// Set only when `NOTIFY_PUBLISH_ENABLED`; `None` = behaviour as before.
    notifier: Option<Arc<crate::manager::notifier::Notifier>>,
}

impl EntryBiz {
    pub fn new(repo: EntryRepository, budget_client: BudgetClient) -> Self {
        Self {
            repo: Arc::new(repo),
            budget_client: Arc::new(Mutex::new(budget_client)),
            notifier: None,
        }
    }

    /// Publishes comment notifications through the notify outbox.
    pub fn with_notifier(mut self, notifier: crate::manager::notifier::Notifier) -> Self {
        self.notifier = Some(Arc::new(notifier));
        self
    }

    pub fn new_with_arc(repo: Arc<EntryRepository>, budget_client: BudgetClient) -> Self {
        Self {
            repo,
            budget_client: Arc::new(Mutex::new(budget_client)),
            notifier: None,
        }
    }

    fn internal(e: impl ToString) -> Status {
        Status::internal(e.to_string())
    }

    async fn check_role(
        &self,
        user_id: &str,
        budget_id: &str,
        user_type: Option<&str>,
    ) -> Result<BudgetRole, Status> {
        self.budget_client
            .lock()
            .await
            .check_role(user_id, budget_id, user_type)
            .await
    }

    async fn assert_member(
        &self,
        budget_id: &str,
        user_id: &str,
        user_type: Option<&str>,
    ) -> Result<(), Status> {
        if self.check_role(user_id, budget_id, user_type).await? == BudgetRole::Unspecified {
            return Err(Status::permission_denied("Not a member of this budget"));
        }
        Ok(())
    }

    /// Transfer legs are managed as a pair by the transfer RPCs; editing or
    /// deleting one leg through the generic entry RPCs would unbalance them.
    async fn assert_not_transfer_leg(&self, entry_id: &str) -> Result<(), Status> {
        let db = self
            .repo
            .get_entry(entry_id)
            .await
            .map_err(|_| Status::not_found("Entry not found"))?;
        if db.transfer_group_id.is_some()
            || crate::converters::is_transfer(crate::converters::kind_from_db(&db.kind))
        {
            return Err(Status::failed_precondition(
                "this entry is part of a transfer; manage it via the transfer endpoints",
            ));
        }
        Ok(())
    }

    /// Contributor check for manual income/expense creation. Once the saving fund model is on,
    /// Saving budgets only change through transfers and portfolio actions.
    async fn assert_manual_entry_allowed(
        &self,
        budget_id: &str,
        user_id: &str,
        user_type: Option<&str>,
    ) -> Result<(), Status> {
        let ctx = self
            .budget_client
            .lock()
            .await
            .check_role_ctx(user_id, budget_id, user_type)
            .await?;
        if !matches!(
            ctx.role,
            BudgetRole::Owner | BudgetRole::Manager | BudgetRole::Contributor
        ) {
            return Err(Status::permission_denied(
                "Requires Contributor role or higher",
            ));
        }
        crate::manager::validate::manual_entry_allowed(
            crate::manager::validate::saving_fund_enabled(),
            ctx.budget_type,
        )?;
        crate::manager::validate::sharing_entry_allowed(
            crate::manager::validate::sharing_v2_enabled(),
            ctx.budget_type,
        )?;
        crate::manager::validate::debt_entry_allowed(
            crate::manager::validate::debt_v2_enabled(),
            ctx.budget_type,
        )
    }

    // -----------------------------------------------------------------------
    // Entry CRUD
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_entry(
        &self,
        user_id: &str,
        budget_id: &str,
        category_id: Option<&str>,
        kind: EntryKind,
        amount: i64,
        description: &str,
        entry_date: &str,
        tags: &[String],
        notes: Option<&str>,
        user_type: Option<&str>,
    ) -> Result<Entry, Status> {
        crate::manager::validate::reject_transfer_kind(kind)?;
        self.assert_manual_entry_allowed(budget_id, user_id, user_type)
            .await?;
        let db = self
            .repo
            .create_entry(
                budget_id,
                category_id,
                kind,
                amount,
                description,
                entry_date,
                tags,
                notes,
                user_id,
            )
            .await
            .map_err(Self::internal)?;
        Ok(map_entry(db))
    }

    // -----------------------------------------------------------------------
    // Recurring entries
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_recurring_entry(
        &self,
        user_id: &str,
        budget_id: &str,
        category_id: Option<&str>,
        kind: EntryKind,
        amount: i64,
        description: &str,
        entry_date: &str,
        tags: &[String],
        notes: Option<&str>,
        recurrence_rule: &str,
    ) -> Result<Entry, Status> {
        crate::manager::validate::reject_transfer_kind(kind)?;
        if recurrence_rule.is_empty() {
            return Err(Status::invalid_argument("recurrence_rule is required"));
        }
        self.assert_manual_entry_allowed(budget_id, user_id, None)
            .await?;
        let db = self
            .repo
            .create_entry_full(
                budget_id,
                category_id,
                kind,
                amount,
                description,
                entry_date,
                tags,
                notes,
                user_id,
                Some(recurrence_rule),
                None,
                None,
            )
            .await
            .map_err(Self::internal)?;
        Ok(map_entry(db))
    }

    pub async fn update_recurrence_rule(
        &self,
        user_id: &str,
        entry_id: &str,
        rule: Option<&str>,
    ) -> Result<Entry, Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_can_edit_entry(user_id, &budget_id, entry_id)
            .await?;
        let db = self
            .repo
            .update_recurrence_rule(entry_id, rule)
            .await
            .map_err(Self::internal)?;
        Ok(map_entry(db))
    }

    /// Recurring templates of the given budgets; the caller must be a member of each.
    pub async fn list_recurring(
        &self,
        user_id: &str,
        budget_ids: &[String],
        user_type: Option<&str>,
    ) -> Result<Vec<Entry>, Status> {
        for bid in budget_ids {
            self.assert_member(bid, user_id, user_type).await?;
        }
        let rows = self
            .repo
            .list_recurring(budget_ids)
            .await
            .map_err(Self::internal)?;
        Ok(rows.into_iter().map(map_entry).collect())
    }

    pub async fn cancel_recurrence(&self, user_id: &str, entry_id: &str) -> Result<Entry, Status> {
        self.update_recurrence_rule(user_id, entry_id, None).await
    }

    // -----------------------------------------------------------------------
    // Split entries
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_split_entry(
        &self,
        user_id: &str,
        budget_id: &str,
        kind: EntryKind,
        total_amount: i64,
        description: &str,
        entry_date: &str,
        tags: &[String],
        notes: Option<&str>,
        legs: Vec<crate::pb::service::entry::SplitLeg>,
    ) -> Result<CreateSplitEntryResponse, Status> {
        crate::manager::validate::reject_transfer_kind(kind)?;
        if legs.len() < 2 {
            return Err(Status::invalid_argument("Split requires at least 2 legs"));
        }
        let legs_sum: i64 = legs.iter().map(|l| l.amount).sum();
        if legs_sum != total_amount {
            return Err(Status::invalid_argument(format!(
                "Legs sum ({legs_sum}) must equal total_amount ({total_amount})"
            )));
        }
        self.assert_manual_entry_allowed(budget_id, user_id, None)
            .await?;

        let split_group_id = uuid::Uuid::new_v4().to_string();
        let mut created_legs = Vec::with_capacity(legs.len());

        for leg in legs {
            let leg_budget = if leg.budget_id.is_empty() {
                budget_id.to_string()
            } else {
                leg.budget_id.clone()
            };
            let cat_id = if leg.category_id.is_empty() {
                None
            } else {
                Some(leg.category_id.clone())
            };
            let leg_desc = if leg.description.is_empty() {
                description.to_string()
            } else {
                leg.description.clone()
            };
            let db = self
                .repo
                .create_entry_full(
                    &leg_budget,
                    cat_id.as_deref(),
                    kind,
                    leg.amount,
                    &leg_desc,
                    entry_date,
                    tags,
                    notes,
                    user_id,
                    None,
                    Some(&split_group_id),
                    Some(total_amount),
                )
                .await
                .map_err(Self::internal)?;
            created_legs.push(map_entry(db));
        }

        Ok(CreateSplitEntryResponse {
            split_group_id,
            legs: created_legs,
        })
    }

    pub async fn list_split_legs(
        &self,
        user_id: &str,
        entry_id: &str,
    ) -> Result<(Vec<Entry>, String), Status> {
        let db_entry = self
            .repo
            .get_entry(entry_id)
            .await
            .map_err(|_| Status::not_found("Entry not found"))?;
        let split_group_id = db_entry
            .split_group_id
            .clone()
            .ok_or_else(|| Status::invalid_argument("Entry is not part of a split"))?;
        self.assert_member(&db_entry.budget_id, user_id, None)
            .await?;
        let legs = self
            .repo
            .list_split_legs(&split_group_id)
            .await
            .map_err(Self::internal)?;
        Ok((legs.into_iter().map(map_entry).collect(), split_group_id))
    }

    pub async fn get_entry(&self, user_id: &str, entry_id: &str) -> Result<Entry, Status> {
        let db = self
            .repo
            .get_entry(entry_id)
            .await
            .map_err(|_| Status::not_found("Entry not found"))?;
        self.assert_member(&db.budget_id, user_id, None).await?;
        Ok(map_entry(db))
    }

    pub async fn list_entries(
        &self,
        user_id: &str,
        budget_id: Option<&str>,
        budget_ids: &[String],
        params: &ListParams,
        user_type: Option<&str>,
    ) -> Result<(Vec<Entry>, PageMeta, Option<ListSummary>), Status> {
        if let Some(bid) = budget_id {
            self.assert_member(bid, user_id, user_type).await?;
            let result = self
                .repo
                .list_entries(Some(bid), &[], None, params)
                .await
                .map_err(Self::internal)?;
            Ok((
                result.entries.into_iter().map(map_entry).collect(),
                result.meta,
                result.summary,
            ))
        } else {
            // Cross-budget path: validate that the user is a member of each requested
            // budget to prevent cross-budget data leakage.
            for requested_budget_id in budget_ids {
                self.assert_member(requested_budget_id, user_id, user_type)
                    .await?;
            }
            let result = self
                .repo
                .list_entries(None, budget_ids, Some(user_id), params)
                .await
                .map_err(Self::internal)?;
            Ok((
                result.entries.into_iter().map(map_entry).collect(),
                result.meta,
                result.summary,
            ))
        }
    }

    /// Role check for editing an existing transaction: owners/managers any, contributors only
    /// the ones they recorded.
    async fn assert_can_edit_entry(
        &self,
        user_id: &str,
        budget_id: &str,
        entry_id: &str,
    ) -> Result<(), Status> {
        let role = self.check_role(user_id, budget_id, None).await?;
        let created_by = self
            .repo
            .get_entry(entry_id)
            .await
            .map_err(|_| Status::not_found("Entry not found"))?
            .created_by;
        crate::manager::validate::update_allowed(role, created_by == user_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_entry(
        &self,
        user_id: &str,
        entry_id: &str,
        category_id: Option<&str>,
        kind: Option<EntryKind>,
        amount: Option<i64>,
        description: Option<&str>,
        entry_date: Option<&str>,
        tags: Option<&[String]>,
        notes: Option<&str>,
    ) -> Result<Entry, Status> {
        if let Some(k) = kind {
            crate::manager::validate::reject_transfer_kind(k)?;
        }
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_can_edit_entry(user_id, &budget_id, entry_id)
            .await?;
        self.assert_not_transfer_leg(entry_id).await?;
        let db = self
            .repo
            .update_entry(
                entry_id,
                category_id,
                kind,
                amount,
                description,
                entry_date,
                tags,
                notes,
            )
            .await
            .map_err(Self::internal)?;
        Ok(map_entry(db))
    }

    pub async fn delete_entry(&self, user_id: &str, entry_id: &str) -> Result<(), Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        let role = self.check_role(user_id, &budget_id, None).await?;
        let created_by = self
            .repo
            .get_entry(entry_id)
            .await
            .map_err(|_| Status::not_found("Entry not found"))?
            .created_by;
        crate::manager::validate::delete_allowed(role, created_by == user_id)?;
        self.assert_not_transfer_leg(entry_id).await?;
        self.repo
            .delete_entry(entry_id)
            .await
            .map_err(Self::internal)
    }

    // -----------------------------------------------------------------------
    // Summary
    // -----------------------------------------------------------------------

    pub async fn get_entry_summary(
        &self,
        user_id: &str,
        budget_id: &str,
        user_type: Option<&str>,
    ) -> Result<EntrySummary, Status> {
        self.assert_member(budget_id, user_id, user_type).await?;
        let totals = self
            .repo
            .get_entry_summary_totals(budget_id)
            .await
            .map_err(Self::internal)?;
        Ok(EntrySummary {
            budget_id: budget_id.to_string(),
            total_income: totals.total_income,
            total_expense: totals.total_expense,
            current_balance: totals.total_income - totals.total_expense + totals.transfer_net,
        })
    }

    // -----------------------------------------------------------------------
    // Period totals (internal)
    // -----------------------------------------------------------------------

    /// Internal aggregation for other services. The caller is responsible for
    /// having authorised the user against every budget in `budget_ids`.
    pub async fn get_period_totals(
        &self,
        req: &crate::pb::service::entry::PeriodTotalsRequest,
    ) -> Result<crate::pb::service::entry::PeriodTotalsResponse, Status> {
        crate::manager::validate::period_totals_window(
            &req.budget_ids,
            &req.date_from,
            &req.date_to,
        )?;
        let rows = self
            .repo
            .get_period_totals(
                &req.budget_ids,
                &req.date_from,
                &req.date_to,
                req.group_by_category,
                req.group_by_day,
            )
            .await
            .map_err(Self::internal)?;
        Ok(crate::pb::service::entry::PeriodTotalsResponse {
            rows: rows
                .into_iter()
                .map(|r| crate::pb::service::entry::PeriodTotalsRow {
                    budget_id: r.budget_id,
                    category_id: r.category_id,
                    day: r.day,
                    income: r.income,
                    expense: r.expense,
                    transfer_in: r.transfer_in,
                    transfer_out: r.transfer_out,
                    count: r.cnt,
                })
                .collect(),
        })
    }

    // -----------------------------------------------------------------------
    // Bulk import
    // -----------------------------------------------------------------------

    pub async fn bulk_import(
        &self,
        user_id: &str,
        budget_id: &str,
        rows: Vec<BulkImportRow>,
    ) -> Result<BulkImportEntriesResponse, Status> {
        self.assert_manual_entry_allowed(budget_id, user_id, None)
            .await?;
        let mut results = Vec::with_capacity(rows.len());
        let mut imported = 0i32;
        let mut errors = 0i32;

        for (i, row) in rows.into_iter().enumerate() {
            let kind = EntryKind::try_from(row.kind).unwrap_or(EntryKind::Expense);
            if crate::converters::is_transfer(kind) {
                results.push(BulkImportRowResult {
                    row_index: i as i32,
                    success: false,
                    error: "transfer entries cannot be bulk imported".to_string(),
                    entry_id: String::new(),
                });
                errors += 1;
                continue;
            }
            // The column is TEXT: past 65,535 bytes the database refuses the row with an SQL
            // error; say what is wrong instead.
            if row.description.len() > 65_535 || row.notes.len() > 65_535 {
                results.push(BulkImportRowResult {
                    row_index: i as i32,
                    success: false,
                    error: "description or notes too long".to_string(),
                    entry_id: String::new(),
                });
                errors += 1;
                continue;
            }
            if row.amount <= 0 || row.entry_date.is_empty() {
                results.push(BulkImportRowResult {
                    row_index: i as i32,
                    success: false,
                    error: "amount must be positive and entry_date required".to_string(),
                    entry_id: String::new(),
                });
                errors += 1;
                continue;
            }
            let cat_id = if row.category_id.is_empty() {
                None
            } else {
                Some(row.category_id.as_str())
            };
            let notes = if row.notes.is_empty() {
                None
            } else {
                Some(row.notes.as_str())
            };
            // Retried row: hand back what the first attempt stored instead of a second entry.
            let key = row.client_key.trim();
            if !key.is_empty() {
                let fail = |error: &str| BulkImportRowResult {
                    row_index: i as i32,
                    success: false,
                    error: error.to_string(),
                    entry_id: String::new(),
                };
                if key.len() > 64
                    || !key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    results.push(fail(
                        "client_key must be up to 64 characters of [A-Za-z0-9_-]",
                    ));
                    errors += 1;
                    continue;
                }
                let reserved = self
                    .repo
                    .reserve_import_key(budget_id, key)
                    .await
                    .map_err(Self::internal)?;
                if !reserved {
                    match self
                        .repo
                        .import_key_entry(budget_id, key)
                        .await
                        .map_err(Self::internal)?
                    {
                        Some(entry_id) if !entry_id.is_empty() => {
                            results.push(BulkImportRowResult {
                                row_index: i as i32,
                                success: true,
                                error: String::new(),
                                entry_id,
                            });
                            imported += 1;
                        }
                        _ => {
                            results
                                .push(fail("this row is still being saved; try again in a moment"));
                            errors += 1;
                        }
                    }
                    continue;
                }
            }
            match self
                .repo
                .create_entry(
                    budget_id,
                    cat_id,
                    kind,
                    row.amount,
                    &row.description,
                    &row.entry_date,
                    &row.tags,
                    notes,
                    user_id,
                )
                .await
            {
                Ok(db) => {
                    if !key.is_empty() {
                        self.repo
                            .finish_import_key(budget_id, key, &db.id)
                            .await
                            .map_err(Self::internal)?;
                    }
                    results.push(BulkImportRowResult {
                        row_index: i as i32,
                        success: true,
                        error: String::new(),
                        entry_id: db.id,
                    });
                    imported += 1;
                }
                Err(e) => {
                    if !key.is_empty() {
                        let _ = self.repo.release_import_key(budget_id, key).await;
                    }
                    results.push(BulkImportRowResult {
                        row_index: i as i32,
                        success: false,
                        error: e.to_string(),
                        entry_id: String::new(),
                    });
                    errors += 1;
                }
            }
        }
        Ok(BulkImportEntriesResponse {
            imported_count: imported,
            error_count: errors,
            results,
        })
    }

    // -----------------------------------------------------------------------
    // Comments
    // -----------------------------------------------------------------------

    pub async fn add_comment(
        &self,
        user_id: &str,
        entry_id: &str,
        body: &str,
    ) -> Result<Comment, Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_member(&budget_id, user_id, None).await?;
        let db = self
            .repo
            .add_comment(entry_id, body, user_id)
            .await
            .map_err(Self::internal)?;
        self.notify_comment(&budget_id, entry_id, user_id, body)
            .await;
        Ok(map_comment(db))
    }

    /// Tells the rest of the thread (entry creator + earlier commenters) about a new comment.
    /// Never fails the request.
    async fn notify_comment(&self, budget_id: &str, entry_id: &str, author: &str, body: &str) {
        let Some(n) = &self.notifier else { return };
        let mut thread = self
            .repo
            .list_comment_authors(entry_id)
            .await
            .unwrap_or_default();
        let mut description = String::new();
        if let Ok(entry) = self.repo.get_entry(entry_id).await {
            thread.push(entry.created_by);
            description = entry.description;
        }
        n.send(crate::manager::notifier::comment_added_event(
            budget_id,
            entry_id,
            &description,
            author,
            thread,
            body,
        ))
        .await;
    }

    pub async fn edit_comment(
        &self,
        user_id: &str,
        comment_id: &str,
        body: &str,
    ) -> Result<Comment, Status> {
        let db = self
            .repo
            .get_comment(comment_id)
            .await
            .map_err(|_| Status::not_found("Comment not found"))?;
        if db.user_id != user_id {
            return Err(Status::permission_denied("Can only edit your own comments"));
        }
        let updated = self
            .repo
            .edit_comment(comment_id, body)
            .await
            .map_err(Self::internal)?;
        Ok(map_comment(updated))
    }

    pub async fn delete_comment(&self, user_id: &str, comment_id: &str) -> Result<(), Status> {
        let db = self
            .repo
            .get_comment(comment_id)
            .await
            .map_err(|_| Status::not_found("Comment not found"))?;
        if db.user_id != user_id {
            return Err(Status::permission_denied(
                "Can only delete your own comments",
            ));
        }
        self.repo
            .delete_comment(comment_id)
            .await
            .map_err(Self::internal)
    }

    pub async fn list_comments(
        &self,
        user_id: &str,
        entry_id: &str,
    ) -> Result<Vec<Comment>, Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_member(&budget_id, user_id, None).await?;
        let rows = self
            .repo
            .list_comments(entry_id)
            .await
            .map_err(Self::internal)?;
        Ok(rows.into_iter().map(map_comment).collect())
    }

    // -----------------------------------------------------------------------
    // Attachments
    // -----------------------------------------------------------------------

    pub async fn attach_file(
        &self,
        user_id: &str,
        entry_id: &str,
        file_id: &str,
        file_name: &str,
    ) -> Result<Attachment, Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_can_edit_entry(user_id, &budget_id, entry_id)
            .await?;
        let db = self
            .repo
            .attach_file(entry_id, file_id, file_name, user_id)
            .await
            .map_err(Self::internal)?;
        Ok(map_attachment(db))
    }

    pub async fn remove_attachment(
        &self,
        user_id: &str,
        attachment_id: &str,
    ) -> Result<(), Status> {
        let entry_id = self
            .repo
            .get_attachment_entry_id(attachment_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Attachment not found"))?;
        let budget_id = self
            .repo
            .get_entry_budget_id(&entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_can_edit_entry(user_id, &budget_id, &entry_id)
            .await?;
        self.repo
            .remove_attachment(attachment_id)
            .await
            .map_err(Self::internal)
    }

    pub async fn list_attachments(
        &self,
        user_id: &str,
        entry_id: &str,
    ) -> Result<Vec<Attachment>, Status> {
        let budget_id = self
            .repo
            .get_entry_budget_id(entry_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Entry not found"))?;
        self.assert_member(&budget_id, user_id, None).await?;
        let rows = self
            .repo
            .list_attachments(entry_id)
            .await
            .map_err(Self::internal)?;
        Ok(rows.into_iter().map(map_attachment).collect())
    }
}

impl crate::manager::scheduler::RecurringGuard for EntryBiz {
    /// Same rule as recording an entry by hand (plan 2026-12-01 M0.2, R5): the template's
    /// creator must still be Contributor or above, and the budget type must accept manual
    /// entries. Any error (budget gone, network) skips this tick for the template.
    fn allows<'a>(
        &'a self,
        budget_id: &'a str,
        user_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.assert_manual_entry_allowed(budget_id, user_id, None)
                .await
                .is_ok()
        })
    }
}
