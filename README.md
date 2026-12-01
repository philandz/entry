# entry

## Notifications (producer)

Publishes personal notifications to the `notification` service through a transactional outbox
(`entry_notify_outbox`, drained by `libs/event`). **Off by default**; set `NOTIFY_PUBLISH_ENABLED=true` together
with `NOTIFICATION_GRPC_URL` (e.g. `http://notification.philandz.svc.cluster.local:50109`) and
`INTERNAL_SERVICE_TOKEN`. Drainer tuning: `NOTIFY_OUTBOX_INTERVAL_SECS`, `_BATCH_SIZE`, `_MAX_ATTEMPTS`, `_RETENTION_SECS`.

Events: `entry.comment_added` to the entry creator and earlier commenters (minus the author); unread ones on the same entry collapse into one notification.

Test: `DATABASE_URL=… cargo test --test comment_notification_test -- --include-ignored`.

Enqueue happens after the main change has committed and is best-effort (failures are logged).
Check the outbox: `SELECT event_type, attempts, last_error FROM entry_notify_outbox WHERE delivered_at IS NULL;`

## Recurring entries (scheduler)

An hourly task (`src/manager/scheduler`) records the due occurrences of recurring entries.
Two modes, picked at startup by `RECURRING_V2`:

| `RECURRING_V2` | Behaviour |
|---|---|
| unset / `0` (default) | v1, unchanged: one entry dated *today* per due template, next date computed from today. |
| `1` / `true` | v2 (plan `infra/.ai/tasks/plans/2026-12-01-life-os-m0-plan.md` M0.2, ADR-0003). |

What v2 changes:

- **Anchored dates.** Every occurrence is computed from the template's own date, then clamped to
  the end of short months: a series on the 31st gives 31/01, 28/02, 31/03, 30/04.
- **No duplicate first occurrence.** A new template's `next_occurrence` is the occurrence *after*
  the template (v1 set it to the template's own date, so the first month was recorded twice).
  Templates created by v1 are moved past their own date without writing anything.
- **Correct catch-up.** After downtime each missed occurrence is recorded with its own date, up
  to 24 per template per tick; the rest follows on the next tick.
- **One transaction per occurrence.** The template is advanced only while it still points at the
  occurrence being recorded, so a crash or a second replica cannot duplicate it.
- **Permission re-check.** Before recording, the template's creator must still be allowed to
  record entries by hand in the budget (Contributor or above, budget type accepts manual
  entries); otherwise the template is skipped and logged.
- **Setting a rule on an existing entry** schedules the first occurrence from today on (no
  backfill); cancelling clears `next_occurrence`.

Tests:

```bash
cargo test --lib scheduler                                   # date rules, no database
DATABASE_URL=mysql://user:pass@127.0.0.1:3306/philandz \
  cargo test --test recurring_v2 -- --ignored                # scheduler v2 against MySQL
```

Before turning v2 on, audit what v1 has written (read-only, prints Markdown):

```bash
DATABASE_URL=mysql://user:pass@host:3306/philandz \
  cargo run --bin check_recurring -- [--today YYYY-MM-DD] [--budget <id>] > recurring-report.md
```

It lists, per template, the first occurrence recorded twice, two entries in one period, entries
on a drifted date and missing periods. Entries are matched to a template by budget, kind, amount,
description and creator, so hand-typed entries with the same fields are counted too: review the
report and fix data in the app; the tool never writes.

Rollout: run with `RECURRING_V2=1` on the local stack first, then on the homelab. Unset it to go
back to v1; no migration is involved.
