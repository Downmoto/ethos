use ethos_core::{ErrorCode, state};
use std::fs;

#[test]
fn credential_hash_creation_and_rotation_are_atomic() {
    let path =
        std::env::temp_dir().join(format!("ethos-credential-{}.sqlite", uuid::Uuid::new_v4()));
    state::initialise(&path).unwrap();
    let first = [1_u8; 32];
    let second = [2_u8; 32];
    assert_eq!(state::api_credential_hash(&path).unwrap(), None);
    assert_eq!(
        state::rotate_api_credential(&path, &second)
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    state::create_api_credential(&path, &first).unwrap();
    assert_eq!(state::api_credential_hash(&path).unwrap(), Some(first));
    assert_eq!(
        state::create_api_credential(&path, &second)
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    assert_eq!(state::api_credential_hash(&path).unwrap(), Some(first));
    state::rotate_api_credential(&path, &second).unwrap();
    assert_eq!(state::api_credential_hash(&path).unwrap(), Some(second));
    let db = rusqlite::Connection::open(&path).unwrap();
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM api_credential", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    drop(db);
    fs::remove_file(path).unwrap();
}

#[test]
fn credentials_remain_separate_between_instance_databases() {
    let first =
        std::env::temp_dir().join(format!("ethos-credential-{}.sqlite", uuid::Uuid::new_v4()));
    let second =
        std::env::temp_dir().join(format!("ethos-credential-{}.sqlite", uuid::Uuid::new_v4()));
    for path in [&first, &second] {
        state::initialise(path).unwrap();
    }
    state::create_api_credential(&first, &[3_u8; 32]).unwrap();
    state::create_api_credential(&second, &[4_u8; 32]).unwrap();
    assert_ne!(
        state::api_credential_hash(&first).unwrap(),
        state::api_credential_hash(&second).unwrap()
    );
    fs::remove_file(first).unwrap();
    fs::remove_file(second).unwrap();
}
