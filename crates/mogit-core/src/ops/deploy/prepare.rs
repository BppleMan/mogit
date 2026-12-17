use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PreparedRemoteState, RepoCheckpoint, RepoCheckpointState,
    format_deploy_recovery_cmd, redact_url_credentials,
};
use crate::config::LoadedConfig;
use crate::ops::deploy::finalize::{
    CheckpointFinalize, PushHintMode, ReportOverride, finalize_checkpoint_step,
    record_completed_step_branches,
};
use crate::ops::deploy::ownership::{
    find_conflict_markers_in_git, format_conflict_marker_issue, union_conflict_files,
    verify_merge_invariants,
};
use crate::ops::deploy::worktree::restore_switched_worktrees;
use crate::ports::{CoreEvent, EventSink};
use crate::remote_url::resolve_single_push_target;
use crate::report::{
    CompareInfo, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RawCommandOutput,
    RepoAction, RepoSnap, WorkspaceSummary,
};
use crate::topology::RepoFilter;
use mogit_git::{GitRepo, GitRunner, is_interrupted};
use std::collections::BTreeMap;

pub(crate) struct FreezePrepareOutcome {
    pub candidate_count: usize,
    pub overrides: Vec<ReportOverride>,
    pub had_failure: bool,
}

/// Freezes push candidate metadata (`push_candidate`, `validated_push_oid`, `push_target_id`,
/// `prepared_remote`) across all candidate repositories in `cp_state` before entering
/// `awaiting_external_check = true`.
pub(crate) fn freeze_prepare_candidates<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    runner: &R,
) -> FreezePrepareOutcome {
    let fallback_target = cp_state.target.clone();
    let no_fetch = cp_state.no_fetch;
    let mut outcome = FreezePrepareOutcome {
        candidate_count: 0,
        overrides: Vec::new(),
        had_failure: false,
    };

    for (idx, repo_cp) in cp_state.repos.iter_mut().enumerate() {
        repo_cp.push_candidate = false;
        repo_cp.push_target_id = None;
        repo_cp.prepared_remote = PreparedRemoteState::Unknown;

        if !repo_cp.needs_release_push(true) {
            continue;
        }

        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                outcome.had_failure = true;
                outcome.overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Failed,
                    push_status: Some(PushStatus::Failed),
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                });
                continue;
            }
        };

        let has_remote = git_repo
            .list_remotes()
            .map(|rs| rs.iter().any(|r| r == &repo_cp.remote))
            .unwrap_or(false);
        if !has_remote {
            repo_cp.push_status = PushStatus::SkippedNoRemote;
            continue;
        }

        let repo_target = repo_cp.effective_target(&fallback_target).to_string();
        let target_ref = format!("refs/heads/{repo_target}");
        let cur_oid = match git_repo.resolve_commit(&target_ref) {
            Ok(oid) => oid,
            Err(err) => {
                outcome.had_failure = true;
                outcome.overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Failed,
                    push_status: Some(PushStatus::Failed),
                    issue: Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "cannot prepare `{repo_target}` in `{}`: local target branch is missing ({err})",
                            repo_cp.name
                        ),
                    ),
                });
                continue;
            }
        };

        if let Some(expected) = repo_cp.new_target_oid.as_ref()
            && expected != &cur_oid
        {
            outcome.overrides.push(ReportOverride {
                index: idx,
                action: RepoAction::Blocked,
                push_status: None,
                issue: Issue::error(
                    IssueCode::TargetDivergedFromRemote,
                    format!(
                        "cannot prepare `{repo_target}` in `{}`: branch tip moved from {} to {} before candidate freeze",
                        repo_cp.name,
                        expected.short(),
                        cur_oid.short()
                    ),
                ),
            });
            continue;
        }

        match resolve_single_push_target(&git_repo, &repo_cp.path, &repo_cp.remote, "release push")
        {
            Err((RepoAction::Blocked, issue)) => {
                outcome.overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Blocked,
                    push_status: None,
                    issue,
                });
            }
            Err((_, issue)) => {
                outcome.had_failure = true;
                outcome.overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Failed,
                    push_status: Some(PushStatus::Failed),
                    issue,
                });
            }
            Ok(target_info) => {
                let prepared_remote = if !no_fetch && !target_info.same_as_fetch {
                    match git_repo.ls_remote_head(&target_info.push_url, &repo_target) {
                        Ok(remote_oid) => PreparedRemoteState::from_snapshot(true, remote_oid),
                        Err(err) => {
                            outcome.had_failure = true;
                            outcome.overrides.push(ReportOverride {
                                index: idx,
                                action: RepoAction::Failed,
                                push_status: Some(PushStatus::Failed),
                                issue: Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "failed to query push destination for `{repo_target}` in `{}`: {}",
                                        repo_cp.name,
                                        redact_url_credentials(&err.to_string())
                                    ),
                                ),
                            });
                            continue;
                        }
                    }
                } else {
                    let remote_ref = format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
                    let remote_oid = git_repo.resolve_commit(&remote_ref).ok();
                    PreparedRemoteState::from_snapshot(!no_fetch, remote_oid)
                };

                repo_cp.prepared_remote = prepared_remote;
                repo_cp.new_target_oid = Some(cur_oid.clone());
                repo_cp.validated_push_oid = Some(cur_oid);
                repo_cp.push_target_id = Some(target_info.push_target_id);
                repo_cp.push_candidate = true;
                outcome.candidate_count += 1;
            }
        }
    }

    outcome
}

/// Re-verifies a frozen `--prepare` candidate repository immediately before pushing.
pub(crate) fn verify_prepared_candidate_before_push<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    abort_hint: &str,
) -> Result<(), (RepoAction, Issue)> {
    if !repo_cp.push_candidate {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing to push `{repo_target}` in `{}`: repository was not part of the prepared candidate set",
                    repo_cp.name
                ),
            ),
        ));
    }

    let has_remote = git_repo
        .list_remotes()
        .map(|rs| rs.iter().any(|r| r == &repo_cp.remote))
        .unwrap_or(false);
    if !has_remote {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: remote `{}` is no longer configured; run `{abort_hint}` or re-plan with `mogit deploy --prepare`",
                    repo_cp.name, repo_cp.remote
                ),
            ),
        ));
    }

    let target_info =
        resolve_single_push_target(git_repo, &repo_cp.path, &repo_cp.remote, "release push")?;
    if repo_cp.push_target_id.as_deref() != Some(target_info.push_target_id.as_str()) {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: push destination for remote `{}` changed since `--prepare`; run `{abort_hint}` or re-plan with `mogit deploy --prepare`",
                    repo_cp.name, repo_cp.remote
                ),
            ),
        ));
    }

    let Some(approved_oid) = repo_cp.validated_push_oid.as_ref() else {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: missing frozen `validated_push_oid`; run `{abort_hint}` or re-plan with `mogit deploy --prepare`",
                    repo_cp.name
                ),
            ),
        ));
    };

    let target_ref = format!("refs/heads/{repo_target}");
    let cur_local_oid = git_repo.resolve_commit(&target_ref).map_err(|err| {
        (
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: local target branch `{repo_target}` is missing ({err}); run `{abort_hint}` or re-plan with `mogit deploy --prepare`",
                    repo_cp.name
                ),
            ),
        )
    })?;
    if &cur_local_oid != approved_oid {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: local branch tip moved from approved commit {} to {}; refusing to push unapproved commit (run `{abort_hint}` or re-plan with `mogit deploy --prepare`)",
                    repo_cp.name,
                    approved_oid.short(),
                    cur_local_oid.short()
                ),
            ),
        ));
    }

    let mut scan_files = Vec::new();
    union_conflict_files(&mut scan_files, &repo_cp.original_conflict_files);
    union_conflict_files(&mut scan_files, &repo_cp.changed_files);
    let marker_hits =
        find_conflict_markers_in_git(git_repo, &scan_files, Some(approved_oid.as_str()));
    if !marker_hits.is_empty() {
        return Err((
            RepoAction::Failed,
            format_conflict_marker_issue(&repo_cp.name, &marker_hits),
        ));
    }

    let query_remote = if target_info.same_as_fetch {
        repo_cp.remote.as_str()
    } else {
        target_info.push_url.as_str()
    };
    let live_remote_oid = git_repo
        .ls_remote_head(query_remote, repo_target)
        .map_err(|err| {
            (
                RepoAction::Failed,
                Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "failed to query remote `{}` for `{repo_target}` in `{}`: {}",
                        repo_cp.remote,
                        repo_cp.name,
                        redact_url_credentials(&err.to_string())
                    ),
                ),
            )
        })?;

    if let Err((expected_disp, actual_disp)) = repo_cp
        .prepared_remote
        .verify_matches_live(live_remote_oid.as_ref())
    {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: remote `{}/{repo_target}` moved from {expected_disp} to {actual_disp} since `--prepare`; refusing to rebase or push unapproved OID (run `{abort_hint}` and re-plan with `mogit deploy --prepare`)",
                    repo_cp.name, repo_cp.remote
                ),
            ),
        ));
    }

    if let Some(ref r_oid) = live_remote_oid
        && (!git_repo.commit_exists(r_oid)
            || !git_repo.is_ancestor(r_oid, approved_oid).unwrap_or(false))
    {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::NonFastForward,
                format!(
                    "approval invalidated for `{repo_target}` in `{}`: remote `{}/{repo_target}` ({}) is not an ancestor of approved commit {}; refusing automatic rebase (run `{abort_hint}` and re-plan with `mogit deploy --prepare`)",
                    repo_cp.name,
                    repo_cp.remote,
                    r_oid.short(),
                    approved_oid.short()
                ),
            ),
        ));
    }

    Ok(())
}

pub(crate) enum PrepareBarrierResult {
    /// Frozen candidates (or failed/blocked/empty in `deploy`) completed this invocation.
    Finalized {
        report: Box<ExecutionReport>,
        has_candidates: bool,
    },
    /// In `resume`, candidate set was empty (e.g. remote-less repos marked `SkippedNoRemote`),
    /// so `resume` should clear `awaiting_external_check` / `push_intent` and finish Phase 4
    /// (allowing multi-step `--flow --prepare` to advance to `remaining_steps`).
    EmptyCandidatesContinueResume,
}

/// Shared `--prepare` post-merge candidate-freezing barrier used by both `deploy --prepare`
/// and `deploy --resume` (after resolving materialized conflicts on an unapproved `--prepare` run).
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_prepare_barrier<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    cp_state: &mut CheckpointState,
    report_command: &str,
    effective_filter: &RepoFilter,
    ws_summary: WorkspaceSummary,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    update_latest: bool,
    keep_resumable_on_error: bool,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<PrepareBarrierResult, CoreError> {
    let source = cp_state.source.clone();
    let target = cp_state.target.clone();
    let restore_policy = cp_state.restore_policy;

    restore_switched_worktrees(
        &mut cp_state.repos,
        &source,
        restore_policy,
        None,
        runner,
        sink,
    );
    if !is_interrupted() {
        verify_merge_invariants(cp_state, None, runner);
    }

    let was_interrupted = is_interrupted();
    let has_merge_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed);

    if was_interrupted || has_merge_failure {
        let exit_code = if was_interrupted { 130 } else { 1 };
        let resumable = was_interrupted || keep_resumable_on_error;
        cp_state.awaiting_external_check = false;
        let report = finalize_checkpoint_step(
            cp_state,
            &loaded.workspace_root,
            before_snaps,
            compare_map,
            raw_outputs_map,
            CheckpointFinalize {
                report_command,
                status: OverallStatus::Failed,
                exit_code,
                resumable,
                update_latest,
                write_history: true,
                push_hints: PushHintMode::Suppress,
                workspace: ws_summary,
                overrides: Vec::new(),
            },
            runner,
            sink,
        )?;
        return Ok(PrepareBarrierResult::Finalized {
            report: Box::new(report),
            has_candidates: true,
        });
    }

    let freeze = freeze_prepare_candidates(cp_state, runner);
    if !freeze.overrides.is_empty() {
        let (final_status, exit_code) = if freeze.had_failure {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        cp_state.awaiting_external_check = false;
        let report = finalize_checkpoint_step(
            cp_state,
            &loaded.workspace_root,
            before_snaps,
            compare_map,
            raw_outputs_map,
            CheckpointFinalize {
                report_command,
                status: final_status,
                exit_code,
                resumable: keep_resumable_on_error,
                update_latest,
                write_history: true,
                push_hints: PushHintMode::Suppress,
                workspace: ws_summary,
                overrides: freeze.overrides,
            },
            runner,
            sink,
        )?;
        return Ok(PrepareBarrierResult::Finalized {
            report: Box::new(report),
            has_candidates: true,
        });
    }

    record_completed_step_branches(loaded, &source, &target)?;

    if keep_resumable_on_error && freeze.candidate_count == 0 {
        cp_state.awaiting_external_check = false;
        cp_state.push_intent = false;
        return Ok(PrepareBarrierResult::EmptyCandidatesContinueResume);
    }

    let has_candidates = freeze.candidate_count > 0;
    cp_state.awaiting_external_check = has_candidates;
    if has_candidates {
        let run_id = cp_state.run_id.clone();
        let resume_hint = format_deploy_recovery_cmd(effective_filter, "--resume", Some(&run_id));
        let abort_hint = format_deploy_recovery_cmd(effective_filter, "--abort", Some(&run_id));
        sink.emit(CoreEvent::Log(format!(
            "> Prepared {} repo(s) awaiting external check; run `{resume_hint}` to push (or `{abort_hint}` to roll back)",
            freeze.candidate_count
        )));
    }

    let report = finalize_checkpoint_step(
        cp_state,
        &loaded.workspace_root,
        before_snaps,
        compare_map,
        raw_outputs_map,
        CheckpointFinalize {
            report_command,
            status: OverallStatus::Succeeded,
            exit_code: 0,
            resumable: has_candidates,
            update_latest,
            write_history: true,
            push_hints: PushHintMode::Suppress,
            workspace: ws_summary,
            overrides: Vec::new(),
        },
        runner,
        sink,
    )?;
    Ok(PrepareBarrierResult::Finalized {
        report: Box::new(report),
        has_candidates,
    })
}

pub(crate) fn verify_in_scope_prepared_candidates<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
    abort_hint: &str,
    runner: &R,
) -> (Vec<ReportOverride>, bool) {
    let mut overrides = Vec::new();
    let mut had_failure = false;

    for (idx, repo_cp) in cp_state.repos.iter().enumerate() {
        if !is_in_scope(&repo_cp.name) || !repo_cp.needs_release_push(cp_state.push_intent) {
            continue;
        }
        let repo_target = repo_cp.effective_target(&cp_state.target).to_string();
        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                had_failure = true;
                overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Failed,
                    push_status: Some(PushStatus::Failed),
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                });
                continue;
            }
        };
        match verify_prepared_candidate_before_push(&git_repo, repo_cp, &repo_target, abort_hint) {
            Ok(()) => {}
            Err((RepoAction::Blocked, issue)) => {
                overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Blocked,
                    push_status: None,
                    issue,
                });
            }
            Err((_, issue)) => {
                had_failure = true;
                overrides.push(ReportOverride {
                    index: idx,
                    action: RepoAction::Failed,
                    push_status: Some(PushStatus::Failed),
                    issue,
                });
            }
        }
    }

    (overrides, had_failure)
}

#[cfg(test)]
mod tests {
    use crate::checkpoint::PreparedRemoteState;
    use mogit_git::Oid;

    #[test]
    fn prepared_remote_state_detects_remote_drift_and_appearance_or_deletion() {
        let o1 = Oid::parse("1111111111111111111111111111111111111111").expect("oid");
        let o2 = Oid::parse("2222222222222222222222222222222222222222").expect("oid");

        assert!(
            PreparedRemoteState::Unknown
                .verify_matches_live(None)
                .is_ok()
        );
        assert!(
            PreparedRemoteState::Unknown
                .verify_matches_live(Some(&o1))
                .is_ok()
        );

        assert!(
            PreparedRemoteState::Absent
                .verify_matches_live(None)
                .is_ok()
        );
        assert_eq!(
            PreparedRemoteState::Absent.verify_matches_live(Some(&o1)),
            Err(("(absent)".to_string(), "11111111".to_string()))
        );

        let frozen = PreparedRemoteState::At(o1.clone());
        assert!(frozen.verify_matches_live(Some(&o1)).is_ok());
        assert_eq!(
            frozen.verify_matches_live(Some(&o2)),
            Err(("11111111".to_string(), "22222222".to_string()))
        );
        assert_eq!(
            frozen.verify_matches_live(None),
            Err(("11111111".to_string(), "(absent)".to_string()))
        );
    }
}
