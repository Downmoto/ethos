use ethos_core::{
    state,
    token::{ActiveCredential, ApiToken, verifies},
};
use std::fs;

#[test]
fn generated_tokens_have_canonical_shape_and_distinct_hashes() {
    let first = ApiToken::generate().unwrap();
    let second = ApiToken::generate().unwrap();
    assert_eq!(first.reveal().len(), 67);
    assert!(first.reveal().starts_with("e1_"));
    assert!(
        first.reveal()[3..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_ne!(first.reveal(), second.reveal());
    assert_ne!(first.hash(), second.hash());
    assert!(verifies(first.reveal(), first.hash()));
    assert!(!verifies(second.reveal(), first.hash()));
    for invalid in ["", "e1_", "e2_", "E1_"] {
        assert!(!verifies(invalid, first.hash()));
    }
    let upper = first.reveal().to_uppercase();
    assert!(!verifies(&upper, first.hash()));
}

#[test]
fn active_credential_shares_committed_replacements() {
    let first = ApiToken::generate().unwrap();
    let second = ApiToken::generate().unwrap();
    let active = ActiveCredential::new(None);
    let reader = active.clone();
    assert!(!reader.accepts(first.reveal()));
    active.replace(*first.hash());
    assert!(reader.accepts(first.reveal()));
    assert!(!reader.accepts(second.reveal()));
    active.replace(*second.hash());
    assert!(!reader.accepts(first.reveal()));
    assert!(reader.accepts(second.reveal()));
    assert!(!reader.accepts("e1_invalid"));
}

#[test]
fn rotation_invalidates_the_previous_token() {
    let path = std::env::temp_dir().join(format!("ethos-token-{}.sqlite", uuid::Uuid::new_v4()));
    state::initialise(&path).unwrap();
    let first = ApiToken::generate().unwrap();
    state::create_api_credential(&path, first.hash()).unwrap();
    let active = state::api_credential_hash(&path).unwrap().unwrap();
    assert!(verifies(first.reveal(), &active));
    let second = ApiToken::generate().unwrap();
    state::rotate_api_credential(&path, second.hash()).unwrap();
    let active = state::api_credential_hash(&path).unwrap().unwrap();
    assert!(!verifies(first.reveal(), &active));
    assert!(verifies(second.reveal(), &active));
    let database_bytes = fs::read(&path).unwrap();
    assert!(
        !database_bytes
            .windows(first.reveal().len())
            .any(|window| window == first.reveal().as_bytes())
    );
    assert!(
        !database_bytes
            .windows(second.reveal().len())
            .any(|window| window == second.reveal().as_bytes())
    );
    fs::remove_file(path).unwrap();
}
