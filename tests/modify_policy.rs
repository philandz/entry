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

#[test]
fn contributors_edit_only_their_own() {
    use entry::manager::validate::update_allowed;
    for role in [BudgetRole::Owner, BudgetRole::Manager] {
        assert!(update_allowed(role, false).is_ok());
    }
    assert!(update_allowed(BudgetRole::Contributor, true).is_ok());
    let err = update_allowed(BudgetRole::Contributor, false).unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert!(err.message().contains("edit"));
    for role in [BudgetRole::Viewer, BudgetRole::Unspecified] {
        assert_eq!(
            update_allowed(role, true).unwrap_err().code(),
            Code::PermissionDenied
        );
    }
}
