use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, PreparedRemoteState, RepoCheckpoint, RepoCheckpointState,
    RepoExecutionStage, append_history, checkpoint_relative_path, current_epoch_secs,
    save_checkpoint, save_checkpoint_with_latest,
};
use crate::config::{LoadedConfig, MissingBranchPolicy, RestorePolicy, save_state_if_v5};
use crate::ops::deploy::plan::{PlanAction, PlannedRepo};
use crate::ops::{compute_push_hint_repos, finish_report, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus,
    PushStatus, RawCommandOutput, RepoAction, RepoBoardHint, RepoReport, RepoSnap, SummaryCounts,
    WorkspaceSummary,
};
use crate::topology::{RepoFilter, SelectedRepo};
use mogit_git::{GitRepo, GitRunner, Oid};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) struct ZeroMutationFinalize<'a> {
    pub command: &'a str,
    pub run_id: String,
    pub source: &'a str,
    pub target: &'a str,
    pub dry_run: bool,
    pub local_only: bool,
    pub prepare_mode: bool,
    pub no_fetch: bool,
    pub missing_branch: Option<MissingBranchPolicy>,
    pub restore_policy: RestorePolicy,
    pub filter: &'a RepoFilter,
    pub workspace: WorkspaceSummary,
    pub repos: Vec<RepoCheckpoint>,
    pub reports: Vec<RepoReport>,
    pub issues: Vec<Issue>,
    pub outcome: (OverallStatus, u8),
}

/// Persists a non-resumable `zero_mutation: true` checkpoint (except in `--dry-run`) so running
/// `mogit deploy --abort` after a preflight block or unmaterialized predicted conflict never rolls
/// back an earlier completed run, and emits the final `ExecutionReport`.
pub(crate) fn finalize_zero_mutation_step(
    loaded: &LoadedConfig,
    spec: ZeroMutationFinalize<'_>,
    sink: &dyn EventSink,
) -> ExecutionReport {
    if !spec.dry_run {
        let policies = &loaded.config.policies;
        let zero_cp = CheckpointState {
            run_id: spec.run_id.clone(),
            command: spec.command.to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            workspace_root: Some(loaded.workspace_root.clone()),
            status: spec.outcome.0,
            resumable: false,
            zero_mutation: true,
            source: spec.source.to_string(),
            target: spec.target.to_string(),
            local_only: spec.local_only,
            prepare_mode: spec.prepare_mode,
            awaiting_external_check: false,
            push_intent: false,
            push_confirmed: false,
            set_upstream: false,
            no_fetch: spec.no_fetch,
            missing_branch: spec.missing_branch,
            restore_policy: spec.restore_policy,
            merge_strategy: policies.merge_strategy,
            no_worktree_merge: policies.no_worktree_merge,
            rejected_push: policies.rejected_push,
            push_noop: policies.push_noop,
            tier_delay_secs: policies.tier_delay_secs,
            concurrency: policies.concurrency,
            filter_profile: spec.filter.profile.clone(),
            filter_repos: spec.filter.repos.clone(),
            filter_exclude: spec.filter.exclude.clone(),
            remaining_steps: Vec::new(),
            repos: spec.repos,
        };
        let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
    }

    finish_report(
        spec.command,
        spec.run_id,
        spec.workspace,
        spec.reports,
        spec.issues,
        spec.outcome,
        sink,
    )
}

pub(crate) enum PushHintMode<'a> {
    KeepExisting,
    Suppress,
    ComputeFromRepos(&'a LoadedConfig, Vec<String>),
}

pub(crate) struct ReportOverride {
    pub index: usize,
    pub action: RepoAction,
    pub push_status: Option<PushStatus>,
    pub issue: Issue,
}

pub(crate) struct CheckpointFinalize<'a> {
    pub report_command: &'a str,
    pub status: OverallStatus,
    pub exit_code: u8,
    pub resumable: bool,
    pub update_latest: bool,
    pub write_history: bool,
    pub push_hints: PushHintMode<'a>,
    pub workspace: WorkspaceSummary,
    pub overrides: Vec<ReportOverride>,
}

impl<'a> CheckpointFinalize<'a> {
    pub fn paused(
        report_command: &'a str,
        update_latest: bool,
        write_history: bool,
        workspace: WorkspaceSummary,
    ) -> Self {
        Self {
            report_command,
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            resumable: true,
            update_latest,
            write_history,
            push_hints: PushHintMode::KeepExisting,
            workspace,
            overrides: Vec::new(),
        }
    }

    pub fn suppressed(
        report_command: &'a str,
        status: OverallStatus,
        exit_code: u8,
        resumable: bool,
        update_latest: bool,
        workspace: WorkspaceSummary,
    ) -> Self {
        Self {
            report_command,
            status,
            exit_code,
            resumable,
            update_latest,
            write_history: true,
            push_hints: PushHintMode::Suppress,
            workspace,
            overrides: Vec::new(),
        }
    }
}

/// Unified checkpoint + `history.jsonl` + `RepoFinished` / `RunFinished` finalizer for all
/// post-preflight `deploy` and `resume` exit paths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_checkpoint_step<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    mut spec: CheckpointFinalize<'_>,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    cp_state.resumable = spec.resumable;
    cp_state.status = spec.status;
    save_checkpoint_with_latest(workspace_root, cp_state, spec.update_latest)?;

    match spec.push_hints {
        PushHintMode::KeepExisting => {}
        PushHintMode::Suppress => {
            spec.workspace.push_hint_repos = Some(Vec::new());
        }
        PushHintMode::ComputeFromRepos(loaded, unpushed) => {
            spec.workspace.push_hint_repos =
                compute_push_hint_repos(loaded, &spec.workspace, &unpushed);
        }
    }

    let reports = if spec.overrides.is_empty() {
        build_reports_from_checkpoint(
            cp_state,
            workspace_root,
            before_snaps,
            compare_map,
            raw_outputs_map,
            runner,
            sink,
        )
    } else {
        let mut snaps = snapshot_reports_from_checkpoint(
            cp_state,
            workspace_root,
            before_snaps,
            compare_map,
            raw_outputs_map,
            runner,
            sink,
            false,
        );
        for ov in spec.overrides {
            snaps[ov.index].action = ov.action;
            if let Some(ps) = ov.push_status {
                snaps[ov.index].push_status = ps;
            }
            snaps[ov.index].issues.push(ov.issue);
        }
        for r in &snaps {
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        }
        snaps
    };

    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: spec.report_command.to_string(),
        run_id: cp_state.run_id.clone(),
        status: spec.status,
        exit_code: spec.exit_code,
        workspace: spec.workspace,
        summary,
        repos: reports,
        issues: Vec::new(),
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&cp_state.run_id),
            resumable: spec.resumable,
        }),
    };
    if spec.write_history {
        append_history(workspace_root, &report)?;
    }
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}

pub(crate) fn record_completed_step_branches(
    loaded: &mut LoadedConfig,
    source: &str,
    target: &str,
) -> Result<(), CoreError> {
    if target.is_empty() {
        return Ok(());
    }
    if !source.is_empty() {
        loaded.config.state.record_used_branch(source);
        loaded.config.state.last_source = Some(source.to_string());
    }
    loaded.config.state.record_used_branch(target);
    loaded.config.state.last_target = Some(target.to_string());
    save_state_if_v5(loaded).map(|_| ())
}

pub(crate) fn build_repo_checkpoint(
    repo: &SelectedRepo,
    p: &PlannedRepo,
    target: &str,
    will_push_in_deploy: bool,
) -> RepoCheckpoint {
    let (initial_branch, initial_oid, initial_dirty) = match &p.before {
        Some(snap) => (
            snap.branch.clone(),
            snap.oid.as_deref().and_then(|s| Oid::parse(s).ok()),
            snap.dirty,
        ),
        None => (None, None, false),
    };

    let (planned_action, state, merge_mode, push_status, skip_reason, conflict_files, issues) =
        match &p.plan {
            PlanAction::MergeNoWorktree => (
                PlannedRepoAction::MergeNoWorktree,
                RepoCheckpointState::Pending,
                Some(MergeMode::NoWorktree),
                PushStatus::NotRequested,
                None,
                Vec::new(),
                Vec::new(),
            ),
            PlanAction::MergeWorktree => (
                PlannedRepoAction::MergeWorktree,
                RepoCheckpointState::Pending,
                Some(MergeMode::Worktree),
                PushStatus::NotRequested,
                None,
                Vec::new(),
                Vec::new(),
            ),
            PlanAction::ConflictPredicted { files } => (
                PlannedRepoAction::MaterializeConflict,
                RepoCheckpointState::Pending,
                Some(MergeMode::Worktree),
                PushStatus::NotRequested,
                None,
                files.clone(),
                vec![
                    Issue::error(
                        IssueCode::ConflictPredicted,
                        format!("merge conflict predicted in `{}`", repo.config.name),
                    )
                    .with_files(files.clone()),
                ],
            ),
            PlanAction::Skip { reason, issue } => (
                PlannedRepoAction::Skip,
                RepoCheckpointState::Skipped,
                None,
                if *reason == IssueCode::AlreadyMerged && !p.has_remote && will_push_in_deploy {
                    PushStatus::SkippedNoRemote
                } else {
                    PushStatus::SkippedNotMerged
                },
                Some(*reason),
                Vec::new(),
                vec![issue.clone()],
            ),
            PlanAction::Block { issue } => (
                PlannedRepoAction::Block,
                RepoCheckpointState::Blocked,
                None,
                PushStatus::NotRequested,
                None,
                Vec::new(),
                vec![issue.clone()],
            ),
            PlanAction::Fail { issue } => (
                PlannedRepoAction::Fail,
                RepoCheckpointState::Failed,
                None,
                PushStatus::NotRequested,
                None,
                Vec::new(),
                vec![issue.clone()],
            ),
        };

    let is_ahead_skip = matches!(
        p.plan,
        PlanAction::Skip {
            reason: IssueCode::AlreadyMerged,
            ..
        }
    ) && p.ahead_of_remote;

    let noop_push = p.noop_push && will_push_in_deploy;
    let pin_target = is_ahead_skip || noop_push;
    let original_conflict_files = conflict_files.clone();
    RepoCheckpoint {
        name: repo.config.name.clone(),
        path: repo.abs_path.clone(),
        rel_path: Some(repo.config.path.clone()),
        remote: p.remote.clone(),
        push_tier: repo.effective_push_tier,
        target_branch: Some(target.to_string()),
        source_ref: p.source_ref.clone(),
        source_oid: p.source_oid.clone(),
        ahead_of_remote: p.ahead_of_remote,
        noop_push,
        remote_target_oid: p.remote_target_oid.clone(),
        ahead_commits: p.ahead_commits,
        initial_branch,
        initial_oid,
        initial_dirty,
        prev_target_oid: p.prev_target_oid.clone(),
        new_target_oid: pin_target.then(|| p.prev_target_oid.clone()).flatten(),
        validated_push_oid: pin_target.then(|| p.prev_target_oid.clone()).flatten(),
        push_target_id: None,
        push_candidate: false,
        prepared_remote: PreparedRemoteState::Unknown,
        rollback_target_oid: None,
        confirmed_push_oid: None,
        push_declined: false,
        merge_mode,
        planned_action,
        state,
        execution_stage: RepoExecutionStage::NotStarted,
        switched_worktree: false,
        push_status: if noop_push {
            PushStatus::NotRequested
        } else {
            push_status
        },
        rebased_on_push_retry: false,
        paused_in_rebase: false,
        rebase_onto_oid: None,
        merge_parents_count: None,
        diff_stat: is_ahead_skip.then_some(p.ahead_diff_stat).flatten(),
        changed_files: if is_ahead_skip {
            p.ahead_changed_files.clone()
        } else {
            Vec::new()
        },
        conflict_files,
        original_conflict_files,
        skip_reason,
        issues,
    }
}

pub(crate) fn preview_report_from_plan(
    repo: &SelectedRepo,
    p: &PlannedRepo,
    source: &str,
) -> RepoReport {
    let mut r = RepoReport::new(
        repo.config.name.clone(),
        repo.abs_path.clone(),
        repo.effective_push_tier,
        RepoAction::Skipped,
    );
    r.before = p.before.clone();
    r.after = p.before.clone();
    r.prev_target_oid = p.prev_target_oid.as_ref().map(ToString::to_string);
    r.compare = p.compare.clone();

    match &p.plan {
        PlanAction::MergeNoWorktree => {
            r.action = RepoAction::Planned;
            r.merge_mode = Some(MergeMode::NoWorktree);
            r.detail = Some("ready to merge (no-worktree)".to_string());
        }
        PlanAction::MergeWorktree => {
            r.action = RepoAction::Planned;
            r.merge_mode = Some(MergeMode::Worktree);
            r.detail = Some("ready to merge (worktree)".to_string());
        }
        PlanAction::ConflictPredicted { files } => {
            r.action = RepoAction::ConflictPredicted;
            r.conflict_files = files.clone();
            r.issues.push(
                Issue::error(
                    IssueCode::ConflictPredicted,
                    format!(
                        "predicted merge conflict in `{}` ({} file(s))",
                        repo.config.name,
                        files.len()
                    ),
                )
                .with_files(files.clone()),
            );
        }
        PlanAction::Skip { reason, issue } => {
            r.action = RepoAction::Skipped;
            r.push_status = PushStatus::SkippedNotMerged;
            r.detail = Some(format!("skipped ({reason:?})"));
            if *reason == IssueCode::MissingSourceBranch {
                r.display_meta.missing_source_branch = Some(source.to_string());
            }
            r.issues.push(issue.clone());
        }
        PlanAction::Block { issue } => {
            r.action = RepoAction::Blocked;
            r.issues.push(issue.clone());
        }
        PlanAction::Fail { issue } => {
            r.action = RepoAction::Failed;
            r.issues.push(issue.clone());
        }
    }

    r
}

pub(crate) fn report_from_plan(
    repo: &SelectedRepo,
    p: PlannedRepo,
    dry_run: bool,
    will_push_in_deploy: bool,
    source: &str,
    target: &str,
) -> RepoReport {
    let mut r = RepoReport::new(
        repo.config.name.clone(),
        repo.abs_path.clone(),
        repo.effective_push_tier,
        RepoAction::Skipped,
    );
    r.before = p.before.clone();
    r.after = p.before;
    r.prev_target_oid = p.prev_target_oid.as_ref().map(ToString::to_string);
    r.compare = p.compare;
    r.raw_outputs = p.raw_outputs;

    match p.plan {
        PlanAction::MergeNoWorktree => {
            r.merge_mode = Some(MergeMode::NoWorktree);
            if dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some("would merge (no_worktree)".to_string());
                r.display_meta.board_hint = Some(RepoBoardHint::PlannedMerge);
            } else {
                r.action = RepoAction::Skipped;
                r.detail = Some("not started".to_string());
                r.display_meta.board_hint = Some(RepoBoardHint::NotStarted);
            }
        }
        PlanAction::MergeWorktree => {
            r.merge_mode = Some(MergeMode::Worktree);
            if dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some("would merge (worktree)".to_string());
                r.display_meta.board_hint = Some(RepoBoardHint::PlannedMerge);
            } else {
                r.action = RepoAction::Skipped;
                r.detail = Some("not started".to_string());
                r.display_meta.board_hint = Some(RepoBoardHint::NotStarted);
            }
        }
        PlanAction::ConflictPredicted { files } => {
            r.action = RepoAction::ConflictPredicted;
            r.conflict_files = files.clone();
            r.issues.push(
                Issue::error(
                    IssueCode::ConflictPredicted,
                    format!(
                        "predicted merge conflict in `{}` ({} file(s))",
                        repo.config.name,
                        files.len()
                    ),
                )
                .with_files(files),
            );
        }
        PlanAction::Skip { reason, issue } => {
            if dry_run && will_push_in_deploy && p.noop_push {
                r.action = RepoAction::Planned;
                r.push_status = PushStatus::NotRequested;
                r.new_target_oid = p.prev_target_oid.map(|o| o.to_string());
                r.detail = Some(format!("would push unchanged `{target}`"));
                r.display_meta.board_hint = Some(RepoBoardHint::PlannedPush);
            } else if dry_run
                && will_push_in_deploy
                && reason == IssueCode::AlreadyMerged
                && p.ahead_of_remote
            {
                let n = p.ahead_commits.max(1);
                let noun = if n == 1 { "commit" } else { "commits" };
                r.action = RepoAction::Planned;
                r.push_status = PushStatus::NotRequested;
                r.prev_target_oid = p.remote_target_oid.map(|o| o.to_string());
                r.new_target_oid = p.prev_target_oid.map(|o| o.to_string());
                r.diff_stat = p.ahead_diff_stat;
                r.changed_files = p.ahead_changed_files;
                r.detail = Some(format!("would push {n} {noun} to `{target}`"));
                r.display_meta.board_hint = Some(RepoBoardHint::PlannedPush);
            } else {
                r.action = RepoAction::Skipped;
                if reason == IssueCode::MissingSourceBranch {
                    r.display_meta.missing_source_branch = Some(source.to_string());
                }
                r.push_status =
                    if reason == IssueCode::AlreadyMerged && !p.has_remote && will_push_in_deploy {
                        PushStatus::SkippedNoRemote
                    } else {
                        PushStatus::SkippedNotMerged
                    };
                r.detail = if r.push_status == PushStatus::SkippedNoRemote {
                    Some(format!("skipped (no remote `{}`)", p.remote))
                } else {
                    Some(format!("skipped ({reason:?})"))
                };
                r.issues.push(issue);
            }
        }
        PlanAction::Block { issue } => {
            r.action = RepoAction::Blocked;
            r.issues.push(issue);
        }
        PlanAction::Fail { issue } => {
            r.action = RepoAction::Failed;
            r.issues.push(issue);
        }
    }

    r
}

pub(crate) fn build_reports_from_checkpoint<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
) -> Vec<RepoReport> {
    snapshot_reports_from_checkpoint(
        cp_state,
        workspace_root,
        before_snaps,
        compare_map,
        raw_outputs_map,
        runner,
        sink,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn snapshot_reports_from_checkpoint<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
    emit_finished: bool,
) -> Vec<RepoReport> {
    let mut reports = Vec::with_capacity(cp_state.repos.len());

    for (idx, repo_cp) in cp_state.repos.iter().enumerate() {
        let action = match repo_cp.state {
            RepoCheckpointState::Merged => RepoAction::Merged,
            RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
            RepoCheckpointState::Skipped => match repo_cp.push_status {
                PushStatus::Pushed | PushStatus::RebasedAndPushed => RepoAction::Pushed,
                PushStatus::Failed => RepoAction::Failed,
                _ => RepoAction::Skipped,
            },
            RepoCheckpointState::Pending => RepoAction::Skipped,
            RepoCheckpointState::Blocked => RepoAction::Blocked,
            RepoCheckpointState::Failed => RepoAction::Failed,
            RepoCheckpointState::Aborted => RepoAction::Aborted,
        };

        let after_snap = if mogit_git::is_force_interrupted() {
            None
        } else {
            mogit_git::with_interrupt_cleanup(|| {
                GitRepo::open(&repo_cp.path, runner)
                    .and_then(|r| repo_status_clean_mogit(&r, workspace_root))
                    .ok()
                    .map(|st| RepoSnap::from_worktree_status(&st))
            })
        };

        let is_ahead_skip = repo_cp.state == RepoCheckpointState::Skipped
            && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && (repo_cp.ahead_of_remote
                || matches!(
                    repo_cp.push_status,
                    PushStatus::Pushed | PushStatus::RebasedAndPushed
                ));

        let mut r = RepoReport::new(
            repo_cp.name.clone(),
            repo_cp.path.clone(),
            repo_cp.push_tier,
            action,
        );
        r.before = before_snaps.get(idx).cloned();
        r.after = after_snap.or_else(|| r.before.clone());
        r.merge_mode = repo_cp.merge_mode;
        r.push_status = repo_cp.push_status;
        if is_ahead_skip && !repo_cp.noop_push {
            r.prev_target_oid = repo_cp.remote_target_oid.as_ref().map(ToString::to_string);
            r.new_target_oid = repo_cp
                .new_target_oid
                .as_ref()
                .or(repo_cp.prev_target_oid.as_ref())
                .map(ToString::to_string);
        } else {
            r.prev_target_oid = repo_cp.prev_target_oid.as_ref().map(ToString::to_string);
            r.new_target_oid = repo_cp.new_target_oid.as_ref().map(ToString::to_string);
        }
        r.merge_parents_count = repo_cp.merge_parents_count;
        r.diff_stat = repo_cp.diff_stat;
        r.changed_files = repo_cp.changed_files.clone();
        r.conflict_files = repo_cp.conflict_files.clone();
        r.compare = compare_map.get(&idx).cloned();
        r.issues = repo_cp.issues.clone();
        if let Some(raws) = raw_outputs_map.get(&idx) {
            r.raw_outputs = raws.clone();
        }
        r.display_meta.target_branch = Some(repo_cp.effective_target(&cp_state.target).to_string());
        if repo_cp.skip_reason == Some(IssueCode::MissingSourceBranch) {
            r.display_meta.missing_source_branch = Some(cp_state.source.clone());
        }
        r.display_meta.board_hint = derive_checkpoint_board_hint(cp_state, repo_cp, emit_finished);
        r.detail = format_repo_checkpoint_detail(cp_state, repo_cp, emit_finished);

        if emit_finished {
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        }
        reports.push(r);
    }

    reports
}

fn derive_checkpoint_board_hint(
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    emit_finished: bool,
) -> Option<RepoBoardHint> {
    match repo_cp.state {
        RepoCheckpointState::Pending => Some(RepoBoardHint::NotStarted),
        RepoCheckpointState::Skipped => match repo_cp.push_status {
            PushStatus::Pushed | PushStatus::RebasedAndPushed | PushStatus::SkippedNoRemote => None,
            _ if repo_cp.noop_push && !repo_cp.push_declined => Some(RepoBoardHint::PlannedPush),
            _ if (!emit_finished || cp_state.is_awaiting_prepare_approval())
                && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                && repo_cp.ahead_of_remote =>
            {
                Some(RepoBoardHint::ReadyToPush {
                    ahead_commits: repo_cp.ahead_commits.max(1),
                })
            }
            _ if repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                && cp_state.command == "deploy"
                && !cp_state.local_only
                && !repo_cp.ahead_of_remote =>
            {
                Some(RepoBoardHint::AlreadyPushed)
            }
            _ => None,
        },
        _ => None,
    }
}

fn format_repo_checkpoint_detail(
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    emit_finished: bool,
) -> Option<String> {
    match repo_cp.state {
        RepoCheckpointState::Merged => Some(format!(
            "merged `{}` into `{}`",
            cp_state.source, cp_state.target
        )),
        RepoCheckpointState::Skipped => match repo_cp.push_status {
            PushStatus::Pushed | PushStatus::RebasedAndPushed => {
                Some(format!("{} -> {}", cp_state.target, repo_cp.remote))
            }
            PushStatus::SkippedNoRemote => {
                Some(format!("skipped (no remote `{}`)", repo_cp.remote))
            }
            _ if repo_cp.noop_push && !repo_cp.push_declined => {
                Some("ready to push (unchanged)".to_string())
            }
            _ if (!emit_finished || cp_state.is_awaiting_prepare_approval())
                && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                && repo_cp.ahead_of_remote =>
            {
                let n = repo_cp.ahead_commits.max(1);
                let noun = if n == 1 { "commit" } else { "commits" };
                Some(format!("ready to push ({n} {noun})"))
            }
            _ => Some(match repo_cp.skip_reason {
                Some(IssueCode::AlreadyMerged)
                    if cp_state.command == "deploy"
                        && !cp_state.local_only
                        && !repo_cp.ahead_of_remote =>
                {
                    "already pushed".to_string()
                }
                Some(reason) => format!("skipped ({reason:?})"),
                None => "skipped".to_string(),
            }),
        },
        RepoCheckpointState::Pending => Some("not started".to_string()),
        RepoCheckpointState::PausedConflict => {
            Some(format!("paused on conflict in `{}`", cp_state.target))
        }
        _ => None,
    }
}
