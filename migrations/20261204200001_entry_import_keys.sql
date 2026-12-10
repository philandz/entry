-- Quick add retries (QA 2026-12-04): a row sent again with the same client key must not create
-- a second entry. One row per (budget, key); entry_id is empty while the first request writes.
CREATE TABLE IF NOT EXISTS entry_import_keys (
    budget_id  VARCHAR(36) NOT NULL,
    client_key VARCHAR(64) NOT NULL,
    entry_id   VARCHAR(36) NOT NULL DEFAULT '',
    created_at BIGINT      NOT NULL,
    PRIMARY KEY (budget_id, client_key)
);
