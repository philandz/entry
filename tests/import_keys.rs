//! Quick add retries (QA 2026-12-04): a row sent again with the same client key must not
//! create a second entry. Needs MySQL: `DATABASE_URL=... cargo test --test import_keys -- --ignored`.

use entry::manager::repository::EntryRepository;

#[tokio::test]
#[ignore = "requires DATABASE_URL (MySQL); run with --ignored"]
async fn import_keys_hand_back_the_first_entry_and_free_failed_writes() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let repo = EntryRepository::new(&url).await.expect("repo + migrations");
    let budget = uuid::Uuid::new_v4().to_string();
    let key = format!("qa-{}", uuid::Uuid::new_v4().simple());

    // First attempt claims the key; a retry (or a parallel request) cannot.
    assert!(repo.reserve_import_key(&budget, &key).await.unwrap());
    assert!(!repo.reserve_import_key(&budget, &key).await.unwrap());
    assert_eq!(
        repo.import_key_entry(&budget, &key)
            .await
            .unwrap()
            .as_deref(),
        Some("")
    );

    // Once the entry is stored the retry sees it, and releasing no longer drops the key.
    repo.finish_import_key(&budget, &key, "entry-1")
        .await
        .unwrap();
    repo.release_import_key(&budget, &key).await.unwrap();
    assert_eq!(
        repo.import_key_entry(&budget, &key)
            .await
            .unwrap()
            .as_deref(),
        Some("entry-1")
    );
    assert!(!repo.reserve_import_key(&budget, &key).await.unwrap());

    // A failed write frees its key so the corrected row can be sent again.
    let other = format!("qa-{}", uuid::Uuid::new_v4().simple());
    assert!(repo.reserve_import_key(&budget, &other).await.unwrap());
    repo.release_import_key(&budget, &other).await.unwrap();
    assert!(repo
        .import_key_entry(&budget, &other)
        .await
        .unwrap()
        .is_none());
    assert!(repo.reserve_import_key(&budget, &other).await.unwrap());

    // Keys belong to one budget.
    let elsewhere = uuid::Uuid::new_v4().to_string();
    assert!(repo.reserve_import_key(&elsewhere, &key).await.unwrap());
}
