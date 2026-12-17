use crate::CoreError;
use crate::fs_util::write_atomic;
use crate::remote_url::ResolvedPushTarget;
use crate::report::{Issue, IssueCode, RepoAction, RepoReport};
use crate::workspace_paths::pending_renames_path;
use mogit_git::Oid;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

pub(super) enum PairWork<'a> {
    LocalAndMaybeRemote {
        old_name: &'a str,
        new_name: &'a str,
        push_target: Option<ResolvedPushTarget>,
    },
    RetryRemotePublish {
        old_name: &'a str,
        new_name: &'a str,
        local_new_oid: Oid,
        remote_old_oid: Oid,
        push_target: ResolvedPushTarget,
    },
}

pub(super) fn format_dry_run_work(work: &[PairWork<'_>]) -> String {
    let mut local_planned = Vec::new();
    let mut retry_planned = Vec::new();
    for item in work {
        match item {
            PairWork::LocalAndMaybeRemote {
                old_name, new_name, ..
            } => local_planned.push(format!("{old_name} -> {new_name}")),
            PairWork::RetryRemotePublish {
                old_name, new_name, ..
            } => retry_planned.push(format!("{old_name} -> {new_name}")),
        }
    }
    let mut parts = Vec::new();
    if !local_planned.is_empty() {
        parts.push(format!("would rename: {}", local_planned.join(", ")));
    }
    if !retry_planned.is_empty() {
        parts.push(format!(
            "would publish rename: {}",
            retry_planned.join(", ")
        ));
    }
    parts.join("; ")
}

pub(super) fn find_blocked_protected_branches(
    rename_pairs: &[(String, String)],
    protected_branches: &[String],
) -> Vec<String> {
    let protected: HashSet<&str> = protected_branches.iter().map(String::as_str).collect();
    rename_pairs
        .iter()
        .filter_map(|(old_name, new_name)| {
            protected
                .contains(old_name.as_str())
                .then(|| old_name.clone())
                .or_else(|| {
                    protected
                        .contains(new_name.as_str())
                        .then(|| new_name.clone())
                })
        })
        .collect()
}

/// Checks non-network ledger invariants (`push_target_id` stability and local `new_name` existence)
/// before querying `ls-remote`.
pub(super) fn check_pending_ledger_preconditions(
    pending: &PendingRemoteRename,
    remote: &str,
    current_push_target_id: &str,
    local_set: &HashSet<&str>,
    old_name: &str,
    new_name: &str,
    report: &mut RepoReport,
) -> bool {
    if !pending.push_target_id.is_empty() && pending.push_target_id != current_push_target_id {
        report.action = RepoAction::Blocked;
        report.issues.push(Issue::error(
            IssueCode::TargetDivergedFromRemote,
            format!(
                "refusing to resume pending remote rename `{old_name} -> {new_name}`: push destination for remote `{remote}` changed since the failed rename"
            ),
        ));
        return false;
    }
    if !local_set.contains(new_name) {
        report.action = RepoAction::Failed;
        report.issues.push(Issue::error(
            IssueCode::CommandFailed,
            format!(
                "cannot complete pending remote rename `{old_name} -> {new_name}`: local branch `{new_name}` no longer exists (remote `{remote}/{old_name}` kept intact)"
            ),
        ));
        return false;
    }
    true
}

/// Validates recorded local/remote OID expectations in `.mogit/pending_renames.json` against
/// observed `l_new_oid`, `r_old_opt`, and `r_new_opt`, returning `Ok(Some(remote_old_oid))` when
/// retry publish is needed, `Ok(None)` when already completed externally, or `Err(())` on drift.
#[allow(clippy::too_many_arguments)]
pub(super) fn classify_pending_remote_state(
    pending: &PendingRemoteRename,
    remote: &str,
    old_name: &str,
    new_name: &str,
    l_new_oid: &Oid,
    r_old_opt: Option<Oid>,
    r_new_opt: Option<&Oid>,
    report: &mut RepoReport,
) -> Result<Option<Oid>, ()> {
    if let Some(r_new) = r_new_opt
        && r_new != l_new_oid
    {
        report.action = RepoAction::Blocked;
        report.issues.push(Issue::error(
            IssueCode::TargetDivergedFromRemote,
            format!(
                "refusing to resume remote rename `{old_name} -> {new_name}`: remote `{remote}/{new_name}` points to {} instead of expected {}",
                r_new.short(),
                l_new_oid.short()
            ),
        ));
        return Err(());
    }

    match r_old_opt {
        Some(remote_old_oid) => {
            if remote_old_oid.as_str() != pending.expected_remote_old_oid {
                report.action = RepoAction::Blocked;
                report.issues.push(Issue::error(
                    IssueCode::TargetDivergedFromRemote,
                    format!(
                        "refusing to delete remote `{remote}/{old_name}`: remote moved from {} to {} since failed rename",
                        &pending.expected_remote_old_oid
                            [..pending.expected_remote_old_oid.len().min(7)],
                        remote_old_oid.short()
                    ),
                ));
                return Err(());
            }
            Ok(Some(remote_old_oid))
        }
        None if r_new_opt == Some(l_new_oid) => Ok(None),
        None => {
            report.action = RepoAction::Blocked;
            report.issues.push(Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing to resume remote rename `{old_name} -> {new_name}`: remote `{remote}/{old_name}` no longer exists and `{new_name}` is not published"
                ),
            ));
            Err(())
        }
    }
}

pub(super) fn is_valid_branch_name_syntax(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name == "@"
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.contains('\\')
    {
        return false;
    }
    if name
        .chars()
        .any(|ch| ch.is_ascii_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '['))
    {
        return false;
    }
    name.split('/')
        .all(|seg| !seg.is_empty() && !seg.starts_with('.') && !seg.ends_with(".lock"))
}

pub(super) fn build_validated_rename_pairs(
    target_branches: &[String],
    from_prefix: &str,
    to_prefix: &str,
) -> Result<Vec<(String, String)>, CoreError> {
    let mut rename_pairs = Vec::with_capacity(target_branches.len());
    for old_name in target_branches {
        let Some(suffix) = old_name.strip_prefix(from_prefix) else {
            return Err(CoreError::InvalidArguments {
                detail: format!("branch `{old_name}` does not start with prefix `{from_prefix}`"),
            });
        };
        let new_name = format!("{to_prefix}{suffix}");
        if new_name.trim().is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` would produce an empty branch name"),
            });
        }
        if new_name == *old_name {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` produces identical branch name"),
            });
        }
        if !is_valid_branch_name_syntax(old_name) {
            return Err(CoreError::InvalidArguments {
                detail: format!("invalid source branch name `{old_name}`"),
            });
        }
        if !is_valid_branch_name_syntax(&new_name) {
            return Err(CoreError::InvalidArguments {
                detail: format!("invalid target branch name `{new_name}`"),
            });
        }
        rename_pairs.push((old_name.clone(), new_name));
    }
    Ok(rename_pairs)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingRemoteRename {
    pub repo_name: String,
    pub remote: String,
    #[serde(default)]
    pub push_target_id: String,
    pub old_branch: String,
    pub new_branch: String,
    pub expected_local_new_oid: String,
    pub expected_remote_old_oid: String,
}

pub(super) struct PendingRenameLedger {
    entries: Mutex<Vec<PendingRemoteRename>>,
}

impl PendingRenameLedger {
    /// Loads pending remote rename records without creating `.mogit/` if absent.
    pub(super) fn load(workspace_root: &Path) -> Result<Self, CoreError> {
        let path = pending_renames_path(workspace_root);
        let raw = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    entries: Mutex::new(Vec::new()),
                });
            }
            Err(err) => return Err(CoreError::Io(err)),
        };
        let parsed: Vec<PendingRemoteRename> =
            serde_json::from_str(&raw).map_err(|err| CoreError::StateParse {
                path,
                detail: err.to_string(),
            })?;
        Ok(Self {
            entries: Mutex::new(parsed),
        })
    }

    pub(super) fn record(
        &self,
        workspace_root: &Path,
        entry: PendingRemoteRename,
    ) -> Result<(), CoreError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|existing| {
            !(existing.repo_name == entry.repo_name
                && existing.remote == entry.remote
                && existing.old_branch == entry.old_branch
                && existing.new_branch == entry.new_branch)
        });
        guard.push(entry);
        save_entries(workspace_root, &guard)
    }

    pub(super) fn clear(
        &self,
        workspace_root: &Path,
        repo_name: &str,
        remote: &str,
        old_branch: &str,
        new_branch: &str,
    ) -> Result<(), CoreError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.len();
        guard.retain(|existing| {
            !(existing.repo_name == repo_name
                && existing.remote == remote
                && existing.old_branch == old_branch
                && existing.new_branch == new_branch)
        });
        if guard.len() != before {
            save_entries(workspace_root, &guard)?;
        }
        Ok(())
    }

    pub(super) fn find(
        &self,
        repo_name: &str,
        remote: &str,
        old_branch: &str,
        new_branch: &str,
    ) -> Option<PendingRemoteRename> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .find(|existing| {
                existing.repo_name == repo_name
                    && existing.remote == remote
                    && existing.old_branch == old_branch
                    && existing.new_branch == new_branch
            })
            .cloned()
    }

    pub(super) fn matching_old_branches(
        &self,
        repo_name: &str,
        remote: &str,
        from_prefix: &str,
        to_prefix: Option<&str>,
    ) -> Vec<String> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = Vec::new();
        for entry in guard.iter() {
            if entry.repo_name != repo_name || entry.remote != remote {
                continue;
            }
            let Some(suffix) = entry.old_branch.strip_prefix(from_prefix) else {
                continue;
            };
            if let Some(tp) = to_prefix
                && format!("{tp}{suffix}") != entry.new_branch
            {
                continue;
            }
            out.push(entry.old_branch.clone());
        }
        out
    }
}

fn save_entries(workspace_root: &Path, entries: &[PendingRemoteRename]) -> Result<(), CoreError> {
    let path = pending_renames_path(workspace_root);
    if entries.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CoreError::Io(err)),
        };
    }

    let serialized = serde_json::to_vec_pretty(entries).map_err(|err| CoreError::StateParse {
        path: path.clone(),
        detail: err.to_string(),
    })?;
    write_atomic(&path, &serialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_url::compute_push_target_id;
    use tempfile::TempDir;

    #[test]
    fn rename_ledger_push_target_id_survives_https_pat_credential_rotation() {
        let dir = TempDir::new().expect("tempdir");
        let repo_path = dir.path().join("core");
        fs::create_dir_all(&repo_path).expect("mkdir");

        let id_before_rotation =
            compute_push_target_id(&repo_path, "origin", "https://tok1@host/org/repo.git");
        let id_after_rotation =
            compute_push_target_id(&repo_path, "origin", "https://tok2@host/org/repo.git");
        assert_eq!(
            id_before_rotation, id_after_rotation,
            "rotating HTTPS PAT credentials must produce identical push_target_id"
        );

        let ledger = PendingRenameLedger::load(dir.path()).expect("load empty");
        assert!(!dir.path().join(".mogit").exists());

        ledger
            .record(
                dir.path(),
                PendingRemoteRename {
                    repo_name: "core".to_string(),
                    remote: "origin".to_string(),
                    push_target_id: id_before_rotation,
                    old_branch: "feat/old".to_string(),
                    new_branch: "rel/old".to_string(),
                    expected_local_new_oid: "1111111111111111111111111111111111111111".to_string(),
                    expected_remote_old_oid: "1111111111111111111111111111111111111111".to_string(),
                },
            )
            .expect("record ledger");

        let reloaded = PendingRenameLedger::load(dir.path()).expect("reload ledger");
        let entry = reloaded
            .find("core", "origin", "feat/old", "rel/old")
            .expect("find recorded entry");
        assert_eq!(entry.push_target_id, id_after_rotation);

        let raw_json =
            fs::read_to_string(pending_renames_path(dir.path())).expect("read ledger json");
        assert!(!raw_json.contains("tok1") && !raw_json.contains("tok2"));

        reloaded
            .clear(dir.path(), "core", "origin", "feat/old", "rel/old")
            .expect("clear ledger");
        assert!(!pending_renames_path(dir.path()).exists());
    }

    #[test]
    fn corrupt_ledger_json_reports_state_parse_error() {
        let dir = TempDir::new().expect("tempdir");
        let path = pending_renames_path(dir.path());
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, b"{corrupt").expect("write corrupt");

        let err = PendingRenameLedger::load(dir.path())
            .err()
            .expect("must fail");
        assert!(matches!(err, CoreError::StateParse { .. }));
    }

    #[test]
    fn branch_name_syntax_rejects_flag_injection_and_invalid_git_ref_chars() {
        assert!(super::is_valid_branch_name_syntax("feature/login-v2"));
        assert!(!super::is_valid_branch_name_syntax("--force"));
        assert!(!super::is_valid_branch_name_syntax("bad..range"));
        assert!(!super::is_valid_branch_name_syntax("bad/.hidden"));
        assert!(!super::is_valid_branch_name_syntax("bad/branch.lock"));
    }
}
