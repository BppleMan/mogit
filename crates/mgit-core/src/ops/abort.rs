use crate::CoreError;
use crate::checkpoint::{
    RepoCheckpoint, RepoCheckpointState, RepoExecutionStage, append_history,
    checkpoint_relative_path, load_checkpoint, load_latest_checkpoint_if_exists,
    resolve_checkpoint_repo_path, save_checkpoint_with_latest,
};
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, emit_workspace_ready_from_paths, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RepoAction,
    RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitRepo, GitRunner, InProgressOp, Oid, RefRelation};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct AbortOptions {
    pub filter: RepoFilter,
    pub run_id: Option<String>,
    pub dry_run: bool,
}

enum PublicationCheck {
    Unpublished,
    Published { reason: String },
}

fn has_non_dir_ancestor(toplevel: &Path, rel_path: &str) -> bool {
    let mut cur = Path::new(rel_path).parent();
    while let Some(anc) = cur {
        if anc.as_os_str().is_empty() {
            break;
        }
        if let Ok(meta) = toplevel.join(anc).symlink_metadata()
            && !meta.file_type().is_dir()
        {
            return true;
        }
        cur = anc.parent();
    }
    false
}

/// Verifies whether `current_target_oid` is already published on `repo_cp.remote` (or cannot be
/// confirmed unpublished). Never silently resets a published or unverifiable remote branch.
fn verify_remote_publication<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    target_branch: &str,
    current_target_oid: &Oid,
    dry_run: bool,
) -> PublicationCheck {
    if matches!(
        repo_cp.push_status,
        PushStatus::Pushed | PushStatus::RebasedAndPushed
    ) {
        return PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}` because commit {} was already pushed to `{}`; use `git revert` if rollback is required",
                repo_cp.name,
                current_target_oid.short(),
                repo_cp.remote
            ),
        };
    }

    let remote_ref = format!("refs/remotes/{}/{target_branch}", repo_cp.remote);
    if git_repo.resolve_commit(&remote_ref).is_ok()
        && let Ok(rel) = git_repo.compare_refs(current_target_oid.as_str(), &remote_ref)
        && matches!(
            rel,
            RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }
        )
    {
        return PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}` because commit {} is already contained in `{remote_ref}`; use `git revert` if rollback is required",
                repo_cp.name,
                current_target_oid.short()
            ),
        };
    }

    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo_cp.remote))
        .unwrap_or(false);
    if !has_remote {
        return PublicationCheck::Unpublished;
    }

    match git_repo.ls_remote_head(&repo_cp.remote, target_branch) {
        Ok(None) => PublicationCheck::Unpublished,
        Ok(Some(remote_oid)) => {
            if &remote_oid == current_target_oid {
                return PublicationCheck::Published {
                    reason: format!(
                        "refusing to roll back `{target_branch}` in `{}` because commit {} is already published on `{}/{target_branch}`; use `git revert` if rollback is required",
                        repo_cp.name,
                        current_target_oid.short(),
                        repo_cp.remote
                    ),
                };
            }

            if git_repo.commit_exists(&remote_oid) {
                return match git_repo.is_ancestor(current_target_oid, &remote_oid) {
                    Ok(true) => PublicationCheck::Published {
                        reason: format!(
                            "refusing to roll back `{target_branch}` in `{}` because commit {} is already an ancestor of `{}/{target_branch}` ({}); use `git revert` if rollback is required",
                            repo_cp.name,
                            current_target_oid.short(),
                            repo_cp.remote,
                            remote_oid.short()
                        ),
                    },
                    Ok(false) => PublicationCheck::Unpublished,
                    Err(err) => PublicationCheck::Published {
                        reason: format!(
                            "refusing to roll back `{target_branch}` in `{}`: could not verify remote ancestry against `{}/{target_branch}` ({err}); preserving local ref",
                            repo_cp.name, repo_cp.remote
                        ),
                    },
                };
            }

            if dry_run {
                return PublicationCheck::Published {
                    reason: format!(
                        "cannot confirm `{target_branch}` ({}) is unpublished in `--dry-run` because `{}/{target_branch}` advanced to unfetched commit {}; preserving local ref",
                        current_target_oid.short(),
                        repo_cp.remote,
                        remote_oid.short()
                    ),
                };
            }

            match git_repo.fetch_remote(&repo_cp.remote, false) {
                Ok(_) => match git_repo.is_ancestor(current_target_oid, &remote_oid) {
                    Ok(true) => PublicationCheck::Published {
                        reason: format!(
                            "refusing to roll back `{target_branch}` in `{}` because commit {} is already an ancestor of `{}/{target_branch}` ({}); use `git revert` if rollback is required",
                            repo_cp.name,
                            current_target_oid.short(),
                            repo_cp.remote,
                            remote_oid.short()
                        ),
                    },
                    Ok(false) => PublicationCheck::Unpublished,
                    Err(err) => PublicationCheck::Published {
                        reason: format!(
                            "refusing to roll back `{target_branch}` in `{}`: could not verify remote ancestry after fetch ({err}); preserving local ref",
                            repo_cp.name
                        ),
                    },
                },
                Err(err) => PublicationCheck::Published {
                    reason: format!(
                        "refusing to roll back `{target_branch}` in `{}`: failed to fetch `{}` to confirm commit {} is unpublished ({err}); preserving local ref",
                        repo_cp.name,
                        repo_cp.remote,
                        current_target_oid.short()
                    ),
                },
            }
        }
        Err(err) => PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}`: unable to query `{}` to confirm commit {} is unpublished ({err}); preserving local ref",
                repo_cp.name,
                repo_cp.remote,
                current_target_oid.short()
            ),
        },
    }
}

/// Safely aborts a persisted checkpoint run:
/// - Aborts active merge/rebase operations.
/// - Verifies target tip belongs to this run (`current == new_target_oid`), checks remote
///   publication via `ls-remote`, and confirms worktree/index cleanliness before rolling back
///   unpushed local target refs back to `prev_target_oid`.
/// - Refuses to reset or force-push ALREADY-PUSHED or unverifiable remote refs, emitting
///   `IssueCode::AlreadyPushedCannotAutoRollback`.
/// - Restores switched worktrees back to `initial_branch`.
/// - Strictly honors `--dry-run` with zero Git or checkpoint writes.
pub fn run_abort<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &AbortOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let has_explicit_filter = opts.filter.profile.is_some()
        || !opts.filter.repos.is_empty()
        || !opts.filter.exclude.is_empty();
    let filtered_names: HashSet<String> = if has_explicit_filter {
        select_repos(&loaded, &opts.filter)?
            .into_iter()
            .map(|r| r.config.name)
            .collect()
    } else {
        HashSet::new()
    };

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    let mut cp_state = load_checkpoint(&loaded.workspace_root, opts.run_id.as_deref())?;
    let cp_ws_root = cp_state.workspace_root.clone();
    for repo_cp in &mut cp_state.repos {
        repo_cp.path = resolve_checkpoint_repo_path(&loaded, cp_ws_root.as_deref(), repo_cp);
    }
    let is_latest_run = opts.run_id.is_none()
        || load_latest_checkpoint_if_exists(&loaded.workspace_root)?
            .is_none_or(|latest| latest.run_id == cp_state.run_id);
    let ws_summary = workspace_summary(&loaded, &opts.filter);
    let run_id = cp_state.run_id.clone();

    let is_in_scope = |name: &str| !has_explicit_filter || filtered_names.contains(name);

    let ready_entries: Vec<(String, std::path::PathBuf)> = cp_state
        .repos
        .iter()
        .map(|r| (r.name.clone(), r.path.clone()))
        .collect();
    emit_workspace_ready_from_paths(
        &ready_entries,
        &loaded.workspace_root,
        cp_state.concurrency,
        runner,
        sink,
    );

    sink.emit(CoreEvent::RunStarted {
        command: "abort".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let cp_fallback_target = cp_state.target.clone();
    let mut reports = Vec::with_capacity(cp_state.repos.len());
    let mut top_issues = Vec::new();
    let mut had_failure = false;
    let mut had_blocked = false;

    for repo_cp in &mut cp_state.repos {
        let target_branch = repo_cp.effective_target(&cp_fallback_target).to_string();
        let local_target_ref = format!("refs/heads/{target_branch}");

        let mut r = RepoReport::new(
            repo_cp.name.clone(),
            repo_cp.path.clone(),
            repo_cp.push_tier,
            RepoAction::Skipped,
        );
        r.push_status = repo_cp.push_status;
        r.prev_target_oid = repo_cp.prev_target_oid.clone();
        r.new_target_oid = repo_cp.new_target_oid.clone();

        if !is_in_scope(&repo_cp.name) {
            r.action = RepoAction::Skipped;
            r.detail = Some("excluded by filter".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
            continue;
        }

        if cp_state.zero_mutation || repo_cp.state == RepoCheckpointState::Aborted {
            r.action = RepoAction::Skipped;
            r.detail = Some("no rollback needed".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
            continue;
        }

        // Skip repos that were strictly skipped/blocked by preflight and never switched or moved.
        if matches!(
            repo_cp.state,
            RepoCheckpointState::Skipped | RepoCheckpointState::Blocked
        ) && !repo_cp.switched_worktree
        {
            r.action = RepoAction::Skipped;
            r.detail = Some("no rollback needed".to_string());
            if !opts.dry_run {
                repo_cp.state = RepoCheckpointState::Aborted;
                repo_cp.switched_worktree = false;
            }
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
            continue;
        }

        let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
            Ok(repo) => repo,
            Err(err) => {
                had_failure = true;
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
                continue;
            }
        };

        let before_status = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
            Ok(st) => st,
            Err(err) => {
                had_failure = true;
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
                continue;
            }
        };
        let before_snap = RepoSnap::from_worktree_status(&before_status);
        r.before = Some(before_snap.clone());

        let mut did_rollback = false;
        let mut protected_already_pushed = false;
        let mut repo_blocked = false;
        let mut repo_failed = false;
        let mut planned_steps: Vec<String> = Vec::new();
        let mut post_abort_status = before_status.clone();

        // 1. Abort active in-progress merge or rebase ONLY when this repo was actually started
        //    by this run AND its Git state markers prove it was initiated by THIS checkpoint run
        //    (never abort a user's manual merge/rebase!).
        let legacy_merged = repo_cp.execution_stage == RepoExecutionStage::NotStarted
            && cp_state.command != "push"
            && repo_cp.state == RepoCheckpointState::Merged;
        let repo_was_started =
            repo_cp.execution_stage != RepoExecutionStage::NotStarted || legacy_merged;
        let expected_source_oid = repo_cp
            .source_oid
            .as_deref()
            .or(repo_cp.source_ref.as_deref())
            .and_then(|s| git_repo.resolve_commit(s).ok());
        let active_merge_is_ours = repo_was_started
            && before_status.in_progress == Some(InProgressOp::Merging)
            && !repo_cp.paused_in_rebase
            && matches!(
                repo_cp.state,
                RepoCheckpointState::PausedConflict
                    | RepoCheckpointState::Failed
                    | RepoCheckpointState::Pending
            )
            && before_status.branch.as_deref() == Some(target_branch.as_str())
            && match (
                before_status.head_oid.as_ref(),
                repo_cp.prev_target_oid.as_deref(),
            ) {
                (Some(h), Some(prev)) => h.as_str() == prev,
                _ => false,
            }
            && expected_source_oid.as_ref().is_some_and(|src| {
                git_repo
                    .merge_head_oid()
                    .as_ref()
                    .is_some_and(|mh| mh == src)
            });
        let expected_rebase_onto = repo_cp
            .rebase_onto_oid
            .as_deref()
            .and_then(|s| Oid::parse(s).ok())
            .or_else(|| {
                let remote_ref = format!("refs/remotes/{}/{target_branch}", repo_cp.remote);
                git_repo.resolve_commit(&remote_ref).ok()
            });
        let active_rebase_is_ours = repo_was_started
            && before_status.in_progress == Some(InProgressOp::Rebasing)
            && repo_cp.paused_in_rebase
            && git_repo
                .rebase_state_identity()
                .is_some_and(|(head_name, orig, onto)| {
                    let branch_matches = head_name.as_deref() == Some(local_target_ref.as_str());
                    let expected_orig = repo_cp
                        .new_target_oid
                        .as_deref()
                        .or(repo_cp.prev_target_oid.as_deref());
                    let orig_matches = match (orig.as_ref(), expected_orig) {
                        (Some(o), Some(exp)) => o.as_str() == exp,
                        _ => false,
                    };
                    let onto_matches = match (onto.as_ref(), expected_rebase_onto.as_ref()) {
                        (Some(actual), Some(exp)) => actual == exp,
                        _ => false,
                    };
                    branch_matches && orig_matches && onto_matches
                });
        let had_in_progress = active_merge_is_ours || active_rebase_is_ours;
        if let Some(other_op) = before_status.in_progress
            && !had_in_progress
        {
            if repo_was_started {
                repo_blocked = true;
                r.issues.push(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "refusing to abort active {other_op:?} in `{}`: it was not started by this run",
                        repo_cp.name
                    ),
                ));
            }
        } else if active_merge_is_ours {
            if opts.dry_run {
                did_rollback = true;
                planned_steps.push("abort active merge".to_string());
            } else {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "aborting merge".to_string(),
                });
                if let Err(err) = git_repo.merge_abort() {
                    repo_failed = true;
                    r.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("git merge --abort failed: {err}"),
                    ));
                } else {
                    did_rollback = true;
                }
            }
        } else if active_rebase_is_ours {
            if opts.dry_run {
                did_rollback = true;
                planned_steps.push("abort active rebase".to_string());
            } else {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "aborting rebase".to_string(),
                });
                if let Err(err) = git_repo.rebase_abort() {
                    repo_failed = true;
                    r.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("git rebase --abort failed: {err}"),
                    ));
                } else {
                    did_rollback = true;
                }
            }
        }

        // Refresh worktree status after merge/rebase abort before inspecting step 2.
        if !opts.dry_run && had_in_progress && !repo_failed {
            match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
                Ok(st) => post_abort_status = st,
                Err(err) => {
                    repo_failed = true;
                    r.issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }

        // 2. Roll back unpushed local target ref if this repo was started by the run and moved
        //    past `prev_target_oid`.
        if repo_was_started
            && !repo_failed
            && !repo_blocked
            && !target_branch.is_empty()
            && let Some(prev_oid_str) = &repo_cp.prev_target_oid
            && let Ok(current_target_oid) = git_repo.resolve_commit(&local_target_ref)
            && current_target_oid.as_str() != prev_oid_str.as_str()
        {
            match verify_remote_publication(
                &git_repo,
                repo_cp,
                &target_branch,
                &current_target_oid,
                opts.dry_run,
            ) {
                PublicationCheck::Published { reason } => {
                    protected_already_pushed = true;
                    let issue = Issue::warning(IssueCode::AlreadyPushedCannotAutoRollback, reason);
                    r.issues.push(issue.clone());
                    top_issues.push(issue);
                }
                PublicationCheck::Unpublished => {
                    // Guard 1: Verify target branch tip belongs to this run:
                    // either matches recorded `rollback_target_oid`, OR (for an `InProgress`
                    // paused repo whose resolution the user committed in their IDE) is the
                    // direct merge/rebase resolution commit of this paused operation.
                    let expected_rollback_oid =
                        repo_cp.rollback_target_oid.as_deref().or_else(|| {
                            legacy_merged
                                .then_some(repo_cp.new_target_oid.as_deref())
                                .flatten()
                        });
                    let matches_recorded = expected_rollback_oid
                        .is_some_and(|expected| expected == current_target_oid.as_str());
                    let matches_resolved_conflict = !matches_recorded
                        && (repo_cp.rollback_target_oid.is_none() || repo_cp.paused_in_rebase)
                        && repo_cp.execution_stage == RepoExecutionStage::InProgress
                        && matches!(
                            repo_cp.state,
                            RepoCheckpointState::PausedConflict
                                | RepoCheckpointState::Failed
                                | RepoCheckpointState::Pending
                        )
                        && {
                            if repo_cp.paused_in_rebase {
                                let pre_rebase_owned = if cp_state.command == "push" {
                                    repo_cp.new_target_oid == repo_cp.prev_target_oid
                                        || (repo_cp.rollback_target_oid.is_some()
                                            && repo_cp.rollback_target_oid
                                                == repo_cp.new_target_oid)
                                } else {
                                    repo_cp.rollback_target_oid.is_some()
                                        && repo_cp.rollback_target_oid == repo_cp.new_target_oid
                                };
                                pre_rebase_owned
                                    && expected_rebase_onto.as_ref().is_some_and(|r_oid| {
                                        let contains_remote = git_repo
                                            .is_ancestor(r_oid, &current_target_oid)
                                            .unwrap_or(false);
                                        if !contains_remote {
                                            return false;
                                        }
                                        // Require the branch's latest reflog entry to prove
                                        // `current_target_oid` was written by `git rebase --continue`
                                        // finishing (and no subsequent `git commit` occurred), AND
                                        // verify every non-merge commit's author key belonged to the
                                        // original pre-rebase range with `actual_count <= expected_count`.
                                        let reflog_ok = matches!(
                                            git_repo.latest_branch_reflog(&target_branch),
                                            Ok(Some((tip, ref subj)))
                                                if tip == current_target_oid
                                                    && subj.starts_with("rebase")
                                                    && subj.contains("finish")
                                        );
                                        if !reflog_ok {
                                            return false;
                                        }
                                        let base_tip_str = if cp_state.command == "push" {
                                            prev_oid_str.as_str()
                                        } else {
                                            repo_cp
                                                .new_target_oid
                                                .as_deref()
                                                .or(repo_cp.rollback_target_oid.as_deref())
                                                .unwrap_or(prev_oid_str.as_str())
                                        };
                                        let expected_count = git_repo
                                            .rev_list_count_between(r_oid.as_str(), base_tip_str)
                                            .unwrap_or(0);
                                        let actual_count = git_repo
                                            .rev_list_count_between(
                                                r_oid.as_str(),
                                                current_target_oid.as_str(),
                                            )
                                            .unwrap_or(usize::MAX);
                                        if actual_count > expected_count {
                                            return false;
                                        }
                                        let Ok(orig_keys) = git_repo.commit_author_keys_in_range(
                                            &format!("{r_oid}..{base_tip_str}"),
                                        ) else {
                                            return false;
                                        };
                                        let Ok(cur_keys) = git_repo.commit_author_keys_in_range(
                                            &format!("{r_oid}..{current_target_oid}"),
                                        ) else {
                                            return false;
                                        };
                                        let orig_set: HashSet<(String, String)> =
                                            orig_keys.into_iter().collect();
                                        cur_keys.iter().all(|k| orig_set.contains(k))
                                    })
                            } else {
                                let parents = git_repo
                                    .commit_parents(current_target_oid.as_str())
                                    .unwrap_or_default();
                                parents.len() == 2
                                    && parents[0].as_str() == prev_oid_str.as_str()
                                    && expected_source_oid
                                        .as_ref()
                                        .is_some_and(|s_oid| &parents[1] == s_oid)
                            }
                        };
                    let matches_run_commit = matches_recorded || matches_resolved_conflict;
                    if !matches_run_commit {
                        repo_blocked = true;
                        r.issues.push(Issue::error(
                            IssueCode::TargetDivergedFromRemote,
                            format!(
                                "refusing to roll back `{target_branch}` in `{}`: current tip {} does not match run commit {}; branch has commits outside this run (reset manually to {} and re-run `mgit abort` if you want to discard them)",
                                repo_cp.name,
                                current_target_oid.short(),
                                expected_rollback_oid
                                    .map(|s| &s[..s.len().min(8)])
                                    .unwrap_or("(none)"),
                                &prev_oid_str[..prev_oid_str.len().min(8)],
                            ),
                        ));
                    } else {
                        let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
                        if cur_branch.as_deref() == Some(target_branch.as_str()) {
                            // Guard 2: Verify working tree & index are clean (and no untracked or
                            // ignored file/directory collides hierarchically with paths touched by
                            // the run) before `reset --hard`.
                            let mut blocking_dirty = post_abort_status.has_tracked_changes();
                            if !blocking_dirty
                                && let Ok(prev_oid) = Oid::parse(prev_oid_str)
                                && let Ok(entries) = git_repo
                                    .diff_name_status(&format!("{prev_oid}..{current_target_oid}"))
                            {
                                let paths_collide = |a: &str, b: &str| -> bool {
                                    a == b
                                        || a.strip_prefix(b)
                                            .is_some_and(|rest| rest.starts_with('/'))
                                        || b.strip_prefix(a)
                                            .is_some_and(|rest| rest.starts_with('/'))
                                };
                                let mut diff_paths: Vec<&str> = Vec::new();
                                for entry in &entries {
                                    diff_paths.push(entry.path.as_str());
                                    if let Some(orig) = entry.orig_path.as_deref() {
                                        diff_paths.push(orig);
                                    }
                                    // If the run deleted or moved away a path, any entry currently
                                    // occupying that path on disk (untracked/ignored file, dir, or
                                    // symlink) would be clobbered by `reset --hard`.
                                    if entry.status == "D"
                                        && git_repo
                                            .toplevel()
                                            .join(&entry.path)
                                            .symlink_metadata()
                                            .is_ok()
                                    {
                                        blocking_dirty = true;
                                    }
                                    if let Some(orig) = entry.orig_path.as_deref()
                                        && orig != entry.path
                                        && git_repo.toplevel().join(orig).symlink_metadata().is_ok()
                                    {
                                        blocking_dirty = true;
                                    }
                                    if has_non_dir_ancestor(git_repo.toplevel(), &entry.path)
                                        || entry.orig_path.as_deref().is_some_and(|orig| {
                                            has_non_dir_ancestor(git_repo.toplevel(), orig)
                                        })
                                    {
                                        blocking_dirty = true;
                                    }
                                }
                                if !blocking_dirty
                                    && post_abort_status.untracked_files.iter().any(|u| {
                                        diff_paths.iter().any(|d| paths_collide(u.as_str(), d))
                                    })
                                {
                                    blocking_dirty = true;
                                }
                            }

                            if blocking_dirty && !(opts.dry_run && had_in_progress) {
                                repo_blocked = true;
                                r.issues.push(
                                    Issue::error(
                                        IssueCode::DirtyWorktree,
                                        format!(
                                            "refusing to hard-reset `{target_branch}` in `{}` because working tree or index has uncommitted changes",
                                            repo_cp.name
                                        ),
                                    )
                                    .with_files(post_abort_status.dirty_files.clone()),
                                );
                            } else if opts.dry_run {
                                did_rollback = true;
                                planned_steps.push(format!(
                                    "reset `{target_branch}` to {}",
                                    &prev_oid_str[..prev_oid_str.len().min(8)]
                                ));
                            } else {
                                sink.emit(CoreEvent::RepoProgress {
                                    repo: repo_cp.name.clone(),
                                    phase: format!("rolling back local `{target_branch}`"),
                                });
                                if let Err(err) = git_repo.reset_hard(prev_oid_str) {
                                    repo_failed = true;
                                    r.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        format!(
                                            "failed to reset `{target_branch}` to {prev_oid_str}: {err}"
                                        ),
                                    ));
                                } else {
                                    did_rollback = true;
                                }
                            }
                        } else {
                            // Guard 3: Never mutate a branch checked out in another linked worktree.
                            match git_repo.other_worktree_for_branch(&target_branch) {
                                Ok(Some(other_wt)) => {
                                    repo_blocked = true;
                                    r.issues.push(Issue::error(
                                        IssueCode::ActiveOperationInProgress,
                                        format!(
                                            "refusing to roll back `{target_branch}` in `{}` because it is checked out in linked worktree `{}`",
                                            repo_cp.name,
                                            other_wt.display()
                                        ),
                                    ));
                                }
                                Err(err) => {
                                    repo_failed = true;
                                    r.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        err.to_string(),
                                    ));
                                }
                                Ok(None) => {
                                    if opts.dry_run {
                                        did_rollback = true;
                                        planned_steps.push(format!(
                                            "reset ref `{target_branch}` to {}",
                                            &prev_oid_str[..prev_oid_str.len().min(8)]
                                        ));
                                    } else {
                                        sink.emit(CoreEvent::RepoProgress {
                                            repo: repo_cp.name.clone(),
                                            phase: format!("rolling back local `{target_branch}`"),
                                        });
                                        match Oid::parse(prev_oid_str) {
                                            Ok(prev_oid) => {
                                                if let Err(err) = git_repo.update_branch_ref(
                                                    &target_branch,
                                                    &prev_oid,
                                                    Some(&current_target_oid),
                                                    "mgit: abort rollback",
                                                ) {
                                                    repo_failed = true;
                                                    r.issues.push(Issue::error(
                                                        IssueCode::CommandFailed,
                                                        format!(
                                                            "failed to CAS-reset `{target_branch}` to {prev_oid_str}: {err}"
                                                        ),
                                                    ));
                                                } else {
                                                    did_rollback = true;
                                                }
                                            }
                                            Err(err) => {
                                                repo_failed = true;
                                                r.issues.push(Issue::error(
                                                    IssueCode::CommandFailed,
                                                    err.to_string(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 3. Restore worktree if switched during the run.
        if !repo_failed
            && !repo_blocked
            && repo_cp.switched_worktree
            && let Some(orig_branch) = &repo_cp.initial_branch
        {
            let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
            if cur_branch.as_deref() != Some(orig_branch.as_str()) {
                if !had_in_progress && post_abort_status.has_tracked_changes() {
                    repo_blocked = true;
                    r.issues.push(
                        Issue::error(
                            IssueCode::DirtyWorktree,
                            format!(
                                "refusing to restore `{}` to `{orig_branch}` because working tree has uncommitted changes",
                                repo_cp.name
                            ),
                        )
                        .with_files(post_abort_status.dirty_files.clone()),
                    );
                } else if opts.dry_run {
                    did_rollback = true;
                    planned_steps.push(format!("restore `{orig_branch}`"));
                } else {
                    sink.emit(CoreEvent::RepoProgress {
                        repo: repo_cp.name.clone(),
                        phase: format!("restoring `{orig_branch}`"),
                    });
                    if let Err(err) = git_repo.switch(orig_branch) {
                        repo_failed = true;
                        r.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!("failed to restore worktree to `{orig_branch}`: {err}"),
                        ));
                    } else {
                        did_rollback = true;
                    }
                }
            }
        }

        r.after = if opts.dry_run {
            Some(before_snap)
        } else {
            repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st))
                .or(Some(before_snap))
        };

        if repo_failed {
            had_failure = true;
            r.action = RepoAction::Failed;
            // Preserve the repo's prior checkpoint state so retrying `mgit abort` after a
            // transient failure (e.g. `.git/index.lock`) still rolls this repo back!
        } else if repo_blocked {
            had_blocked = true;
            r.action = RepoAction::Blocked;
        } else if protected_already_pushed {
            r.action = RepoAction::AbortedSkippedAlreadyPushed;
            r.detail = Some(format!(
                "kept `{target_branch}` intact (already pushed to `{}`)",
                repo_cp.remote
            ));
            if !opts.dry_run {
                repo_cp.state = RepoCheckpointState::Aborted;
                repo_cp.switched_worktree = false;
            }
        } else if did_rollback {
            if opts.dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some(format!("would {}", planned_steps.join(" and ")));
            } else {
                r.action = RepoAction::Aborted;
                r.detail = Some("aborted and rolled back local state".to_string());
                repo_cp.state = RepoCheckpointState::Aborted;
                repo_cp.switched_worktree = false;
            }
        } else {
            r.action = RepoAction::Skipped;
            r.detail = Some("no rollback needed".to_string());
            if !opts.dry_run {
                repo_cp.state = RepoCheckpointState::Aborted;
                repo_cp.switched_worktree = false;
            }
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        reports.push(r);
    }

    let (final_status, exit_code) = if git_wrapper::is_interrupted() {
        (OverallStatus::Failed, 130)
    } else if had_failure {
        (OverallStatus::Failed, 1)
    } else if had_blocked {
        (OverallStatus::Blocked, 3)
    } else if opts.dry_run {
        (OverallStatus::Planned, 0)
    } else {
        (OverallStatus::Aborted, 0)
    };

    let unselected_still_active = has_explicit_filter
        && cp_state.repos.iter().any(|c| {
            !is_in_scope(&c.name)
                && (matches!(
                    c.state,
                    RepoCheckpointState::PausedConflict
                        | RepoCheckpointState::Pending
                        | RepoCheckpointState::Failed
                ) || (cp_state.push_intent
                    && !c.push_declined
                    && c.state == RepoCheckpointState::Merged
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    ))
                    || (cp_state.push_intent
                        && !c.push_declined
                        && c.state == RepoCheckpointState::Skipped
                        && c.ahead_of_remote
                        && !matches!(
                            c.push_status,
                            PushStatus::Pushed
                                | PushStatus::RebasedAndPushed
                                | PushStatus::SkippedNoRemote
                                | PushStatus::SkippedUpToDate
                        )))
        });
    let final_resumable = if opts.dry_run || had_blocked || had_failure || unselected_still_active {
        cp_state.resumable
    } else {
        false
    };

    let any_aborted_this_run = reports.iter().any(|r| r.action == RepoAction::Aborted);
    if !opts.dry_run && (!had_blocked || any_aborted_this_run) {
        cp_state.resumable = final_resumable;
        if !unselected_still_active && !had_failure && !had_blocked {
            cp_state.status = final_status;
        }
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;
    }

    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: "abort".to_string(),
        run_id: run_id.clone(),
        status: final_status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: top_issues,
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: final_resumable,
        }),
    };

    if !opts.dry_run {
        append_history(&loaded.workspace_root, &report)?;
    }
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}
