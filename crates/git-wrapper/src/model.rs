use crate::error::GitError;
use std::fmt;
use std::str::FromStr;

/// Validated lowercase hexadecimal Git object ID (40-char SHA-1 or 64-char SHA-256).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct Oid(String);

impl Oid {
    pub fn parse(raw: &str) -> Result<Self, GitError> {
        let valid_len = raw.len() == 40 || raw.len() == 64;
        let valid_hex = raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if valid_len && valid_hex {
            Ok(Self(raw.to_string()))
        } else {
            Err(GitError::ParseError {
                what: "oid",
                detail: format!("invalid git object id: {raw:?}"),
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the standard 8-character abbreviated OID prefix.
    pub fn short(&self) -> &str {
        &self.0[..8]
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Oid {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for Oid {
    type Err = GitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum InProgressOp {
    Merging,
    Rebasing,
    CherryPicking,
    Reverting,
    Bisecting,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WorktreeStatus {
    pub head_oid: Option<Oid>,
    pub branch: Option<String>,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub staged_files: Vec<String>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub staged_deleted_files: Vec<String>,
    pub unstaged_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub unmerged_files: Vec<String>,
    pub dirty_files: Vec<String>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub renamed_files: Vec<(String, String)>,
    pub in_progress: Option<InProgressOp>,
}

impl WorktreeStatus {
    pub fn is_dirty(&self) -> bool {
        !self.dirty_files.is_empty()
            || !self.staged_files.is_empty()
            || !self.unstaged_files.is_empty()
            || !self.untracked_files.is_empty()
            || !self.unmerged_files.is_empty()
    }

    pub fn has_tracked_changes(&self) -> bool {
        !self.staged_files.is_empty()
            || !self.unstaged_files.is_empty()
            || !self.unmerged_files.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum RefRelation {
    Same {
        oid: Oid,
    },
    AlreadyMerged {
        behind: usize,
        merge_bases: Vec<Oid>,
    },
    FastForwardable {
        ahead: usize,
    },
    Diverged {
        ahead: usize,
        behind: usize,
        merge_bases: Vec<Oid>,
    },
    Unrelated {
        source_oid: Oid,
        target_oid: Oid,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum MergePreview {
    Clean { tree_oid: Oid },
    CleanNoTreeChange { tree_oid: Oid },
    Conflict { files: Vec<String> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DiffStat {
    pub files: usize,
    pub insertions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NoWorktreeMergeOpts {
    pub source_ref: String,
    pub target_branch: String,
    pub message: String,
    pub sign: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MergeCommitOutcome {
    pub prev_target_oid: Oid,
    pub new_target_oid: Oid,
    pub tree_oid: Oid,
    pub parents: Vec<Oid>,
    pub diff_stat: DiffStat,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MergeOpts {
    pub no_ff: bool,
    pub no_commit: bool,
    pub edit: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PushOpts {
    pub remote: String,
    pub refspec: String,
    pub set_upstream: bool,
    pub dry_run: bool,
    pub force_with_lease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NameStatusEntry {
    pub status: String,
    pub path: String,
    pub orig_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::Oid;

    #[test]
    fn oid_validates_sha1_and_sha256_and_rejects_invalid() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let oid = Oid::parse(sha1).expect("valid sha1");
        assert_eq!(oid.as_str(), sha1);
        assert_eq!(oid.short(), "01234567");
        assert_eq!(oid.to_string(), sha1);

        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let oid256 = Oid::parse(sha256).expect("valid sha256");
        assert_eq!(oid256.short(), "01234567");

        assert!(Oid::parse("0123456789ABCDEF0123456789abcdef01234567").is_err());
        assert!(Oid::parse("01234567").is_err());
        assert!(Oid::parse("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }
}
