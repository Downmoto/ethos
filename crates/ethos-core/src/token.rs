//! Instance API credential generation and verification.

use crate::{Error, ErrorCode};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::sync::{Arc, RwLock};

const PREFIX: &str = "e1_";
const RANDOM_BYTES: usize = 32;
const TOKEN_LENGTH: usize = PREFIX.len() + RANDOM_BYTES * 2;

/// A newly issued credential. Deliberately omits `Debug` to avoid accidental logging.
pub struct ApiToken {
    value: String,
    hash: [u8; 32],
}

/// The hash used by new authentication attempts in one running instance.
#[derive(Clone)]
pub struct ActiveCredential(Arc<RwLock<Option<[u8; 32]>>>);

impl ActiveCredential {
    /// Starts with the hash loaded from instance state before serving requests.
    pub fn new(hash: Option<[u8; 32]>) -> Self {
        Self(Arc::new(RwLock::new(hash)))
    }

    /// Publishes a hash only after its database transaction commits.
    pub fn replace(&self, hash: [u8; 32]) {
        *self.0.write().unwrap() = Some(hash);
    }

    /// Checks one request against a snapshot, releasing the lock immediately.
    pub fn accepts(&self, candidate: &str) -> bool {
        let hash = *self.0.read().unwrap();
        hash.is_some_and(|hash| verifies(candidate, &hash))
    }
}

impl ApiToken {
    /// Reads 32 random bytes from the operating system and creates one token.
    pub fn generate() -> Result<Self, Error> {
        let mut random = [0_u8; RANDOM_BYTES];
        getrandom::fill(&mut random).map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                "could not generate API credential",
            )
        })?;
        let mut value = String::with_capacity(TOKEN_LENGTH);
        value.push_str(PREFIX);
        for byte in random {
            write!(&mut value, "{byte:02x}").unwrap();
        }
        let hash = Sha256::digest(value.as_bytes()).into();
        Ok(Self { value, hash })
    }

    /// Returns the token to print once after its hash has been committed.
    pub fn reveal(&self) -> &str {
        &self.value
    }

    /// Returns only the digest to persist in instance state.
    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }
}

/// Accepts only canonical token spelling and compares its digest without early exit.
pub fn verifies(candidate: &str, stored_hash: &[u8; 32]) -> bool {
    if candidate.len() != TOKEN_LENGTH
        || !candidate.starts_with(PREFIX)
        || !candidate.as_bytes()[PREFIX.len()..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return false;
    }
    let candidate_hash = Sha256::digest(candidate.as_bytes());
    let mut difference = 0_u8;
    for (candidate_byte, stored_byte) in candidate_hash.iter().zip(stored_hash) {
        difference |= candidate_byte ^ stored_byte;
    }
    difference == 0
}
