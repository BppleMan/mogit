use crate::checkpoint::{RepoCheckpoint, RepoCheckpointState};
use crate::config::RestorePolicy;
use crate::ports::{CoreEvent, EventSink};
use crate::report::{Issue, IssueCode};
use mogit_git::{GitRepo, GitRunner, WorktreeStatus};
use std::collections::HashSet;

/// Resolves the target branch name to restore a switched worktree back to under `restore_policy`.
pub(crate) fn compute_restore_target<'a>(
    restore_policy: RestorePolicy,
    initial_branch: Option<&'a str>,
    source: &'a str,
) -> Option<&'a str> {
    match restore_policy {
        RestorePolicy::Original => initial_branch,
        RestorePolicy::Source => (!source.is_empty()).then_some(source),
        RestorePolicy::None => None,
    }
}

/// Computes the simulated symbolic HEAD branch after a clean worktree merge onto `target`
/// during multi-step `--flow --dry-run`.
pub(crate) fn simulate_head_after_worktree_merge(
    cur_head_branch: &Option<String>,
    source: &str,
    target: &str,
    restore_policy: RestorePolicy,
) -> Option<String> {
    if cur_head_branch.as_deref() == Some(target) {
        return cur_head_branch.clone();
    }
    match restore_policy {
        RestorePolicy::Original => cur_head_branch.clone(),
        RestorePolicy::None => Some(target.to_string()),
        RestorePolicy::Source => {
            if source == "HEAD" {
                cur_head_branch.clone()
            } else {
                Some(source.to_string())
            }
        }
    }
}

/// Restores any repositories whose worktree was switched during deploy/resume according to
/// `restore_policy`. Never touches repositories with `switched_worktree == false`,
/// `PausedConflict`, `Aborted`, or outside `scope`. Stops immediately on forced interrupt.
pub(crate) fn restore_switched_worktrees<R: GitRunner + ?Sized>(
    repos: &mut [RepoCheckpoint],
    source: &str,
    restore_policy: RestorePolicy,
    scope: Option<&HashSet<String>>,
    runner: &R,
    sink: &dyn EventSink,
) {
    if restore_policy == RestorePolicy::None {
        return;
    }

    for repo_cp in repos.iter_mut() {
        if mogit_git::is_force_interrupted() {
            break;
        }
        if let Some(allowed) = scope
            && !allowed.contains(&repo_cp.name)
        {
            continue;
        }
        if !repo_cp.switched_worktree
            || matches!(
                repo_cp.state,
                RepoCheckpointState::PausedConflict | RepoCheckpointState::Aborted
            )
        {
            continue;
        }
        let Some(branch) =
            compute_restore_target(restore_policy, repo_cp.initial_branch.as_deref(), source)
        else {
            continue;
        };

        mogit_git::with_interrupt_cleanup(|| {
            let Ok(git_repo) = GitRepo::open(&repo_cp.path, runner) else {
                return;
            };
            if git_repo.detect_in_progress().is_some() {
                return;
            }
            if git_repo.symbolic_head_branch().ok().flatten().as_deref() == Some(branch) {
                repo_cp.switched_worktree = false;
                return;
            }
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("restoring {branch}"),
            });
            match git_repo.switch(branch) {
                Ok(()) => {
                    repo_cp.switched_worktree = false;
                }
                Err(err) => {
                    repo_cp.issues.push(Issue::warning(
                        IssueCode::CommandFailed,
                        format!("failed to restore worktree to `{branch}`: {err}"),
                    ));
                }
            }
        });
    }
}

pub(crate) enum AbortWorktreeRestore {
    Noop,
    Planned(String),
    Restored,
    Blocked(Issue),
    Failed(Issue),
}

/// Restores a single repository's worktree back to `initial_branch` during `deploy --abort`,
/// blocking on tracked uncommitted changes and honoring `--dry-run`.
pub(crate) fn restore_aborted_worktree<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    post_abort_status: &WorktreeStatus,
    had_in_progress: bool,
    dry_run: bool,
    sink: &dyn EventSink,
) -> AbortWorktreeRestore {
    if !repo_cp.switched_worktree {
        return AbortWorktreeRestore::Noop;
    }
    let Some(orig_branch) = repo_cp.initial_branch.as_deref() else {
        return AbortWorktreeRestore::Noop;
    };
    let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
    if cur_branch.as_deref() == Some(orig_branch) {
        return AbortWorktreeRestore::Noop;
    }
    if !had_in_progress && post_abort_status.has_tracked_changes() {
        return AbortWorktreeRestore::Blocked(
            Issue::error(
                IssueCode::DirtyWorktree,
                format!(
                    "refusing to restore `{}` to `{orig_branch}` because working tree has uncommitted changes",
                    repo_cp.name
                ),
            )
            .with_files(post_abort_status.dirty_files.clone()),
        );
    }
    if dry_run {
        return AbortWorktreeRestore::Planned(format!("restore `{orig_branch}`"));
    }

    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("restoring `{orig_branch}`"),
    });
    match git_repo.switch(orig_branch) {
        Ok(()) => AbortWorktreeRestore::Restored,
        Err(err) => AbortWorktreeRestore::Failed(Issue::error(
            IssueCode::CommandFailed,
            format!("failed to restore worktree to `{orig_branch}`: {err}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_restore_target, simulate_head_after_worktree_merge};
    use crate::config::RestorePolicy;

    #[test]
    fn compute_restore_target_honors_all_policies() {
        assert_eq!(
            compute_restore_target(RestorePolicy::Original, Some("feat/a"), "master"),
            Some("feat/a")
        );
        assert_eq!(
            compute_restore_target(RestorePolicy::Original, None, "master"),
            None
        );
        assert_eq!(
            compute_restore_target(RestorePolicy::Source, Some("feat/a"), "master"),
            Some("master")
        );
        assert_eq!(
            compute_restore_target(RestorePolicy::Source, Some("feat/a"), ""),
            None
        );
        assert_eq!(
            compute_restore_target(RestorePolicy::None, Some("feat/a"), "master"),
            None
        );
    }

    #[test]
    fn simulate_head_after_worktree_merge_tracks_restore_policy_and_head_source() {
        let cur = Some("feat/a".to_string());
        assert_eq!(
            simulate_head_after_worktree_merge(&cur, "master", "prod", RestorePolicy::Original),
            Some("feat/a".to_string())
        );
        assert_eq!(
            simulate_head_after_worktree_merge(&cur, "master", "prod", RestorePolicy::None),
            Some("prod".to_string())
        );
        assert_eq!(
            simulate_head_after_worktree_merge(&cur, "master", "prod", RestorePolicy::Source),
            Some("master".to_string())
        );
        assert_eq!(
            simulate_head_after_worktree_merge(&cur, "HEAD", "prod", RestorePolicy::Source),
            Some("feat/a".to_string())
        );
    }
}
