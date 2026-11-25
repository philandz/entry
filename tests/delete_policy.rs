use entry::manager::validate::delete_allowed;
use entry::pb::service::budget::BudgetRole;
use tonic::Code;

#[test]
fn owners_and_managers_delete_any_transaction() {
    for role in [BudgetRole::Owner, BudgetRole::Manager] {
        assert!(delete_allowed(role, false).is_ok());
        assert!(delete_allowed(role, true).is_ok());
    }
}

#[test]
fn contributors_delete_only_their_own() {
    assert!(delete_allowed(BudgetRole::Contributor, true).is_ok());
    assert_eq!(
        delete_allowed(BudgetRole::Contributor, false)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
}

#[test]
fn viewers_and_strangers_delete_nothing() {
    for role in [BudgetRole::Viewer, BudgetRole::Unspecified] {
        assert_eq!(
            delete_allowed(role, true).unwrap_err().code(),
            Code::PermissionDenied
        );
    }
}
