//! Workspace identity, independent of its current instance home.

use std::str::FromStr;
use uuid::Uuid;

/// Canonical, lowercase UUID used in workspace directories and references.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceId(Uuid);

impl WorkspaceId {
    /// Allocates a new portable workspace identity.
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl FromStr for WorkspaceId {
    type Err = InvalidWorkspaceId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = Uuid::parse_str(text).map_err(|_| InvalidWorkspaceId)?;
        if text != id.to_string() {
            return Err(InvalidWorkspaceId);
        }
        Ok(Self(id))
    }
}

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A workspace ID was malformed or not in canonical form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidWorkspaceId;

impl std::fmt::Display for InvalidWorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace ID must be a lowercase, hyphenated UUID")
    }
}

impl std::error::Error for InvalidWorkspaceId {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_workspace_ids() {
        let id = WorkspaceId::generate();
        let canonical = id.to_string();
        assert_eq!(canonical.parse::<WorkspaceId>().unwrap(), id);
        for invalid in [
            canonical.to_uppercase(),
            canonical.replace('-', ""),
            "../outside".to_owned(),
            "default".to_owned(),
        ] {
            assert!(invalid.parse::<WorkspaceId>().is_err(), "{invalid}");
        }
    }
}
