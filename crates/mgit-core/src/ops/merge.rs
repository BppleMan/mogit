use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, append_history,
    checkpoint_relative_path, current_epoch_secs, has_active_resumable_run, save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{
    DirtyWorktreePolicy, LoadedConfig, MergeStrategy, MissingBranchPolicy, NoTreeChangePolicy,
    RestorePolicy, load_workspace_config, save_state_if_v5,
};
use crate::lock::WorkspaceLock;
use crate::ops::push::{TieredPushParams, execute_tiered_push, restore_switched_worktrees};
use crate::ops::{
    RunnerRef, collect_branch_choices, finish_report, generate_run_id, raw_from_git_output,
    workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus,
    PushStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, SelectedRepo, select_repos};
use git_wrapper::{
    GitError, GitRepo, GitRunner, MergeOpts, MergePreview, NoWorktreeMergeOpts, Oid, RefRelation,
};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct MergeRunOptions {
    pub filter: RepoFilter,
    pub from: Option<String>,
    pub to: Option<String>,
    pub flow: Option<String>,
    /// `Some(true)` = `--push`, `Some(false)` = `--no-push`, `None` = default / interactive confirm.
    pub push: Option<bool>,
    pub no_fetch: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub materialize_conflicts: bool,
    pub restore: Option<RestorePolicy>,
    pub missing_branch: Option<MissingBranchPolicy>,
    pub non_interactive: bool,
}

#[derive(Debug, Clone)]
enum PlanAction {
    MergeNoWorktree,
    MergeWorktree,
    ConflictPredicted { files: Vec<String> },
    Skip { reason: IssueCode, issue: Issue },
    Block { issue: Issue },
    Fail { issue: Issue },
}

struct PlannedRepo {
    before: Option<RepoSnap>,
    remote: String,
    source_ref: Option<String>,
    prev_target_oid: Option<String>,
    compare: Option<CompareInfo>,
    plan: PlanAction,
    raw_outputs: Vec<RawCommandOutput>,
}

/// Uniform dual-track merge engine for `merge` / `deploy` across all branches and `[flows]`.
pub fn run_merge<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &MergeRunOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let mut loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run && opts.no_fetch {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    if has_active_resumable_run(&loaded.workspace_root)?.is_some() {
        return Err(CoreError::WorkspaceLocked {
            lock_path: loaded.workspace_root.join(".mgit").join("lock"),
        });
    }

    let steps = resolve_route_steps(&loaded, &selected, opts, runner, interaction)?;

    let mut last_report: Option<ExecutionReport> = None;
    for (source, target) in steps {
        let report = execute_merge_step(
            &mut loaded,
            &selected,
            &source,
            &target,
            opts,
            runner,
            sink,
            interaction,
        )?;
        let should_stop = report.exit_code != 0;
        last_report = Some(report);
        if should_stop {
            break;
        }
    }

    last_report.ok_or_else(|| CoreError::InvalidArguments {
        detail: "no merge steps to execute".to_string(),
    })
}

fn resolve_route_steps<R: GitRunner + ?Sized>(
    loaded: &LoadedConfig,
    selected: &[SelectedRepo],
    opts: &MergeRunOptions,
    runner: &R,
    interaction: &dyn InteractionProvider,
) -> Result<Vec<(String, String)>, CoreError> {
    if let Some(flow_name) = &opts.flow {
        if opts.from.is_some() || opts.to.is_some() {
            return Err(CoreError::InvalidArguments {
                detail: "cannot combine `--flow` with `--from` or `--to`".to_string(),
            });
        }
        let flow =
            loaded
                .config
                .flows
                .get(flow_name)
                .ok_or_else(|| CoreError::InvalidArguments {
                    detail: format!("unknown flow `{flow_name}`"),
                })?;
        if flow.steps.is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: format!("flow `{flow_name}` has no steps"),
            });
        }
        let mut steps = Vec::with_capacity(flow.steps.len());
        for step in &flow.steps {
            let from = step.from.trim();
            let to = step.to.trim();
            if from.is_empty() || to.is_empty() {
                return Err(CoreError::InvalidArguments {
                    detail: format!("flow `{flow_name}` contains an empty `from` or `to` branch"),
                });
            }
            steps.push((from.to_string(), to.to_string()));
        }
        return Ok(steps);
    }

    let choices_lazy = || collect_branch_choices(selected, loaded, runner);
    let mut cached_choices = None;

    let source = match &opts.from {
        Some(from) => {
            let trimmed = from.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidArguments {
                    detail: "`--from` branch must not be empty".to_string(),
                });
            }
            trimmed.to_string()
        }
        None => {
            let choices = cached_choices.get_or_insert_with(choices_lazy);
            interaction.select_branch(
                "Select source branch to merge from",
                choices,
                loaded.config.state.last_source.as_deref(),
            )?
        }
    };

    let target = match &opts.to {
        Some(to) => {
            let trimmed = to.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidArguments {
                    detail: "`--to` branch must not be empty".to_string(),
                });
            }
            trimmed.to_string()
        }
        None => {
            let choices = cached_choices.get_or_insert_with(choices_lazy);
            interaction.select_branch(
                "Select target branch to merge into",
                choices,
                loaded.config.state.last_target.as_deref(),
            )?
        }
    };

    Ok(vec![(source, target)])
}

#[allow(clippy::too_many_arguments)]
fn execute_merge_step<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    selected: &[SelectedRepo],
    source: &str,
    target: &str,
    opts: &MergeRunOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let run_id = generate_run_id();
    let ws_summary = workspace_summary(loaded, &opts.filter);
    let policies = &loaded.config.policies;
    let missing_policy = opts.missing_branch.unwrap_or(policies.missing_branch);
    let restore_policy = opts.restore.unwrap_or(policies.restore);
    let concurrency = policies.concurrency;

    sink.emit(CoreEvent::RunStarted {
        command: "merge".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    // Step 1: Concurrent precondition inspection across all selected repos.
    let initial_snaps: Vec<Result<RepoSnap, Issue>> = parallel_map(selected, concurrency, |repo| {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "inspecting preconditions".to_string(),
        });
        let git_repo = GitRepo::open(&repo.abs_path, RunnerRef(runner))
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        let status = git_repo
            .status()
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        Ok(RepoSnap::from_worktree_status(&status))
    });

    let has_open_failure = initial_snaps.iter().any(Result::is_err);
    let has_active_op = initial_snaps
        .iter()
        .any(|r| matches!(r, Ok(snap) if snap.in_progress.is_some()));

    if has_open_failure || has_active_op {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, res) in selected.iter().zip(initial_snaps) {
            let mut r = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Skipped,
            );
            match res {
                Err(issue) => {
                    r.action = RepoAction::Failed;
                    r.issues.push(issue);
                }
                Ok(snap) => {
                    if let Some(op) = snap.in_progress {
                        r.action = RepoAction::Blocked;
                        r.issues.push(Issue::error(
                            IssueCode::ActiveOperationInProgress,
                            format!(
                                "repository `{}` has an active Git operation in progress: {op:?}",
                                repo.config.name
                            ),
                        ));
                    } else {
                        r.action = RepoAction::Skipped;
                        r.detail =
                            Some("not executed due to workspace precondition block".to_string());
                    }
                    r.before = Some(snap.clone());
                    r.after = Some(snap);
                }
            }
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if has_open_failure {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        return Ok(finish_report(
            "merge",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            outcome,
            sink,
        ));
    }

    let before_snaps: Vec<RepoSnap> = initial_snaps
        .into_iter()
        .map(|r| r.expect("checked no errors"))
        .collect();

    // Steps 2 & 3: Concurrent fetch, target sync, graph compare_refs, and read-only preview_merge.
    let pairs: Vec<(&SelectedRepo, &RepoSnap)> = selected.iter().zip(before_snaps.iter()).collect();
    let planned: Vec<PlannedRepo> = parallel_map(&pairs, concurrency, |(repo, before_snap)| {
        plan_single_repo(
            repo,
            before_snap,
            source,
            target,
            opts,
            missing_policy,
            policies.dirty_worktree,
            policies.merge_strategy,
            policies.no_worktree_merge,
            policies.no_tree_change,
            runner,
            sink,
        )
    });

    // Dry-run returns Planned with zero mutations.
    if opts.dry_run {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let r = report_from_plan(repo, p, true);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let exit_code = if reports.iter().any(|r| r.action == RepoAction::Failed) {
            1
        } else if reports
            .iter()
            .any(|r| r.action == RepoAction::ConflictPredicted)
        {
            2
        } else if reports.iter().any(|r| r.action == RepoAction::Blocked) {
            3
        } else {
            0
        };
        return Ok(finish_report(
            "merge",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            (OverallStatus::Planned, exit_code),
            sink,
        ));
    }

    // Step 4: Pre-Mutation Blocker & Conflict Gate.
    let has_fail = planned
        .iter()
        .any(|p| matches!(p.plan, PlanAction::Fail { .. }));
    let has_block = planned
        .iter()
        .any(|p| matches!(p.plan, PlanAction::Block { .. }));

    if has_fail || has_block {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let r = report_from_plan(repo, p, false);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if has_fail {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        return Ok(finish_report(
            "merge",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            outcome,
            sink,
        ));
    }

    let has_conflict = planned
        .iter()
        .any(|p| matches!(p.plan, PlanAction::ConflictPredicted { .. }));

    if has_conflict {
        let should_materialize = if opts.materialize_conflicts {
            true
        } else if opts.non_interactive {
            false
        } else {
            for (repo, p) in selected.iter().zip(planned.iter()) {
                if let PlanAction::ConflictPredicted { files } = &p.plan {
                    sink.emit(CoreEvent::Warning(format!(
                        "predicted conflict in `{}`: {}",
                        repo.config.name,
                        files.join(", ")
                    )));
                }
            }
            interaction.confirm(
                "Materialize predicted conflicts into conflicted repo worktrees?",
                false,
            )?
        };

        if !should_materialize {
            let mut reports = Vec::with_capacity(selected.len());
            for (repo, p) in selected.iter().zip(planned) {
                let r = report_from_plan(repo, p, false);
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
            }
            return Ok(finish_report(
                "merge",
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                (OverallStatus::PausedForIntervention, 2),
                sink,
            ));
        }

        // Verify ONLY conflicted repo(s) have clean worktrees before switching anything.
        let dirty_conflicted = planned.iter().any(|p| {
            matches!(p.plan, PlanAction::ConflictPredicted { .. })
                && p.before.as_ref().is_some_and(|b| b.dirty)
        });
        if dirty_conflicted {
            let mut reports = Vec::with_capacity(selected.len());
            for (repo, p) in selected.iter().zip(planned) {
                let is_dirty_conflict = matches!(p.plan, PlanAction::ConflictPredicted { .. })
                    && p.before.as_ref().is_some_and(|b| b.dirty);
                let mut r = report_from_plan(repo, p, false);
                if is_dirty_conflict {
                    let dirty_files = r
                        .before
                        .as_ref()
                        .map(|b| b.dirty_files.clone())
                        .unwrap_or_default();
                    r.action = RepoAction::Blocked;
                    r.issues.push(
                        Issue::error(
                            IssueCode::DirtyWorktreeCannotMaterialize,
                            format!(
                                "cannot materialize conflict in `{}` because working tree is dirty",
                                repo.config.name
                            ),
                        )
                        .with_files(dirty_files),
                    );
                }
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
            }
            return Ok(finish_report(
                "merge",
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                (OverallStatus::Blocked, 3),
                sink,
            ));
        }

        let push_intent = opts.push.unwrap_or(true);
        let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
        let mut compare_map: BTreeMap<usize, CompareInfo> = BTreeMap::new();
        let mut checkpoint_repos = Vec::with_capacity(selected.len());

        for (idx, (repo, mut p)) in selected.iter().zip(planned).enumerate() {
            let raws = std::mem::take(&mut p.raw_outputs);
            if !raws.is_empty() {
                raw_outputs_map.insert(idx, raws);
            }
            if let Some(cmp) = p.compare.take() {
                compare_map.insert(idx, cmp);
            }
            checkpoint_repos.push(build_repo_checkpoint(repo, p));
        }

        let mut cp_state = CheckpointState {
            run_id: run_id.clone(),
            command: "merge".to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            status: OverallStatus::PausedForIntervention,
            resumable: true,
            source: source.to_string(),
            target: target.to_string(),
            push_intent,
            restore_policy,
            merge_strategy: policies.merge_strategy,
            no_worktree_merge: policies.no_worktree_merge,
            rejected_push: policies.rejected_push,
            push_noop: policies.push_noop,
            tier_delay_secs: policies.tier_delay_secs,
            concurrency,
            repos: checkpoint_repos,
        };

        // Persist resumable checkpoint BEFORE switching any conflicted repo.
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        // Materialize conflict ONLY in conflicted repo(s); leave all others untouched.
        for (idx, repo_cp) in cp_state.repos.iter_mut().enumerate() {
            if repo_cp.planned_action != PlannedRepoAction::MaterializeConflict {
                continue;
            }
            let Some(source_ref) = repo_cp.source_ref.clone() else {
                continue;
            };
            let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
                Ok(r) => r,
                Err(err) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    continue;
                }
            };

            if repo_cp.initial_branch.as_deref() != Some(target) {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: format!("switching to {target} to materialize conflict"),
                });
                if let Err(err) = git_repo.switch(target) {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    continue;
                }
                repo_cp.switched_worktree = true;
            }

            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("materializing merge conflict for {source} -> {target}"),
            });

            let merge_msg = format!("Merge branch '{source}' into {target}");
            match git_repo.merge_worktree(
                &source_ref,
                MergeOpts {
                    no_ff: true,
                    no_commit: false,
                    edit: false,
                    message: Some(merge_msg),
                },
            ) {
                Err(GitError::MergeConflict { files, .. }) => {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.merge_mode = Some(MergeMode::Worktree);
                    repo_cp.conflict_files = files.clone();
                    repo_cp.issues.clear();
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::MergeConflict,
                            format!(
                                "merge conflict materialized in `{}` on `{target}`; resolve and run `mgit resume`",
                                repo_cp.name
                            ),
                        )
                        .with_files(files),
                    );
                }
                Ok(out) => {
                    raw_outputs_map
                        .entry(idx)
                        .or_default()
                        .push(raw_from_git_output("merge", &out));
                    if let Ok(new_oid) = git_repo.resolve_commit(&format!("refs/heads/{target}")) {
                        repo_cp.new_target_oid = Some(new_oid.to_string());
                        repo_cp.merge_parents_count = git_repo
                            .commit_parents(new_oid.as_str())
                            .ok()
                            .map(|p| p.len());
                    }
                    repo_cp.merge_mode = Some(MergeMode::Worktree);
                    repo_cp.state = RepoCheckpointState::Merged;
                    repo_cp.conflict_files.clear();
                    repo_cp.issues.clear();
                }
                Err(err) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }

        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            workspace: ws_summary,
            summary,
            repos: reports,
            issues: Vec::new(),
            checkpoint: Some(CheckpointMeta {
                path: checkpoint_relative_path(&run_id),
                resumable: true,
            }),
        };
        append_history(&loaded.workspace_root, &report)?;
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Step 5: Clean Execution.
    let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
    let mut compare_map: BTreeMap<usize, CompareInfo> = BTreeMap::new();
    let mut checkpoint_repos = Vec::with_capacity(selected.len());

    for (idx, (repo, mut p)) in selected.iter().zip(planned).enumerate() {
        let raws = std::mem::take(&mut p.raw_outputs);
        if !raws.is_empty() {
            raw_outputs_map.insert(idx, raws);
        }
        if let Some(cmp) = p.compare.take() {
            compare_map.insert(idx, cmp);
        }
        checkpoint_repos.push(build_repo_checkpoint(repo, p));
    }

    let any_to_merge = checkpoint_repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Pending);

    let (should_push, require_remote) = match opts.push {
        Some(false) => (false, false),
        Some(true) => (true, true),
        None => {
            if !any_to_merge {
                (false, false)
            } else if opts.yes {
                (true, false)
            } else if !opts.non_interactive {
                let confirmed =
                    interaction.confirm(&format!("Push merged `{target}` branches?"), true)?;
                (confirmed, false)
            } else {
                (true, false)
            }
        }
    };

    let mut cp_state = CheckpointState {
        run_id: run_id.clone(),
        command: "merge".to_string(),
        created_at_epoch_secs: current_epoch_secs(),
        status: OverallStatus::Planned,
        resumable: false,
        source: source.to_string(),
        target: target.to_string(),
        push_intent: should_push,
        restore_policy,
        merge_strategy: policies.merge_strategy,
        no_worktree_merge: policies.no_worktree_merge,
        rejected_push: policies.rejected_push,
        push_noop: policies.push_noop,
        tier_delay_secs: policies.tier_delay_secs,
        concurrency,
        repos: checkpoint_repos,
    };

    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Execute merges concurrently across all Pending repos.
    let pending_items: Vec<(usize, RepoCheckpoint)> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state == RepoCheckpointState::Pending)
        .map(|(idx, c)| (idx, c.clone()))
        .collect();

    let merge_results = parallel_map(&pending_items, concurrency, |(idx, repo_cp)| {
        let (updated, raws) = execute_repo_merge(
            repo_cp.clone(),
            source,
            target,
            cp_state.merge_strategy,
            runner,
            sink,
        );
        (*idx, updated, raws)
    });

    for (idx, updated, raws) in merge_results {
        cp_state.repos[idx] = updated;
        if !raws.is_empty() {
            raw_outputs_map.entry(idx).or_default().extend(raws);
        }
    }

    let hit_merge_conflict = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict);
    let hit_merge_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed);

    if hit_merge_conflict {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            workspace: ws_summary,
            summary,
            repos: reports,
            issues: Vec::new(),
            checkpoint: Some(CheckpointMeta {
                path: checkpoint_relative_path(&run_id),
                resumable: true,
            }),
        };
        append_history(&loaded.workspace_root, &report)?;
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Persist post-merge checkpoint before pushing.
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Step 6: Ordered Tier Push (strictly ONLY `Merged` repos; NEVER `Skipped` repos!).
    let mut paused_on_push_rebase = false;
    if should_push && !hit_merge_failure {
        let eligible: Vec<usize> = cp_state
            .repos
            .iter()
            .enumerate()
            .filter(|(_, c)| c.state == RepoCheckpointState::Merged)
            .map(|(i, _)| i)
            .collect();

        if !eligible.is_empty() {
            let target_branches = vec![target.to_string(); cp_state.repos.len()];
            let push_outcome = execute_tiered_push(
                &mut cp_state.repos,
                &target_branches,
                &eligible,
                TieredPushParams {
                    merge_strategy: cp_state.merge_strategy,
                    rejected_push: cp_state.rejected_push,
                    tier_delay_secs: cp_state.tier_delay_secs,
                    concurrency: cp_state.concurrency,
                    set_upstream: false,
                    dry_run: false,
                    require_remote,
                },
                runner,
                sink,
            );

            for (idx, raws) in push_outcome.raw_outputs_by_index {
                raw_outputs_map.entry(idx).or_default().extend(raws);
            }
            paused_on_push_rebase = push_outcome.paused_for_conflict;
        }
    }

    if paused_on_push_rebase {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            workspace: ws_summary,
            summary,
            repos: reports,
            issues: Vec::new(),
            checkpoint: Some(CheckpointMeta {
                path: checkpoint_relative_path(&run_id),
                resumable: true,
            }),
        };
        append_history(&loaded.workspace_root, &report)?;
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Step 7: Universal State Conservation & Invariant Verification.
    restore_switched_worktrees(&mut cp_state.repos, source, restore_policy, runner, sink);
    verify_merge_invariants(&mut cp_state, runner);

    let has_any_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed);
    let (final_status, exit_code) = if has_any_failure {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::Succeeded, 0)
    };

    cp_state.resumable = false;
    cp_state.status = final_status;
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    if exit_code == 0 {
        loaded.config.state.record_used_branch(source);
        loaded.config.state.record_used_branch(target);
        loaded.config.state.last_source = Some(source.to_string());
        loaded.config.state.last_target = Some(target.to_string());
        save_state_if_v5(loaded)?;
    }

    let reports = build_reports_from_checkpoint(
        &cp_state,
        &before_snaps,
        &compare_map,
        &raw_outputs_map,
        runner,
        sink,
    );
    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: "merge".to_string(),
        run_id: run_id.clone(),
        status: final_status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: Vec::new(),
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: false,
        }),
    };

    append_history(&loaded.workspace_root, &report)?;
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn plan_single_repo<R: GitRunner + ?Sized>(
    repo: &SelectedRepo,
    before_snap: &RepoSnap,
    source: &str,
    target: &str,
    opts: &MergeRunOptions,
    missing_policy: MissingBranchPolicy,
    dirty_policy: DirtyWorktreePolicy,
    merge_strategy: MergeStrategy,
    no_worktree_merge: bool,
    no_tree_change: NoTreeChangePolicy,
    runner: &R,
    sink: &dyn EventSink,
) -> PlannedRepo {
    let mut raw_outputs = Vec::new();
    let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
        Ok(r) => r,
        Err(err) => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: None,
                prev_target_oid: None,
                compare: None,
                plan: PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            };
        }
    };

    // Step 2: Fetch & sync local target branch with remote target.
    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo.remote))
        .unwrap_or(false);

    if !opts.no_fetch && has_remote {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("fetching {}", repo.remote),
        });
        match git_repo.fetch_remote(&repo.remote, true) {
            Ok(out) => raw_outputs.push(raw_from_git_output("fetch", &out)),
            Err(err) => {
                return PlannedRepo {
                    before: Some(before_snap.clone()),
                    remote: repo.remote.clone(),
                    source_ref: None,
                    prev_target_oid: None,
                    compare: None,
                    plan: PlanAction::Fail {
                        issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                    },
                    raw_outputs,
                };
            }
        }
    }

    let local_target_ref = format!("refs/heads/{target}");
    let remote_target_ref = format!("refs/remotes/{}/{target}", repo.remote);
    let local_target_oid = git_repo.resolve_commit(&local_target_ref).ok();
    let remote_target_oid = if has_remote {
        git_repo.resolve_commit(&remote_target_ref).ok()
    } else {
        None
    };

    let (effective_target_ref, prev_target_oid) = match (local_target_oid, remote_target_oid) {
        (None, Some(r_oid)) => {
            if opts.dry_run {
                (remote_target_ref.clone(), Some(r_oid.to_string()))
            } else {
                let msg = format!("mgit: init {target} from {}/{target}", repo.remote);
                if let Err(err) = git_repo.update_branch_ref(target, &r_oid, None, &msg) {
                    return PlannedRepo {
                        before: Some(before_snap.clone()),
                        remote: repo.remote.clone(),
                        source_ref: None,
                        prev_target_oid: None,
                        compare: None,
                        plan: PlanAction::Fail {
                            issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                        },
                        raw_outputs,
                    };
                }
                (local_target_ref.clone(), Some(r_oid.to_string()))
            }
        }
        (None, None) => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: None,
                prev_target_oid: None,
                compare: None,
                plan: PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "target branch `{target}` does not exist locally or on `{}` in `{}`",
                            repo.remote, repo.config.name
                        ),
                    ),
                },
                raw_outputs,
            };
        }
        (Some(l_oid), None) => (local_target_ref.clone(), Some(l_oid.to_string())),
        (Some(l_oid), Some(r_oid)) => {
            match git_repo.compare_refs(&remote_target_ref, &local_target_ref) {
                Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }) => {
                    (local_target_ref.clone(), Some(l_oid.to_string()))
                }
                Ok(RefRelation::FastForwardable { .. }) => {
                    if before_snap.branch.as_deref() == Some(target) && before_snap.dirty {
                        return PlannedRepo {
                        before: Some(before_snap.clone()),
                        remote: repo.remote.clone(),
                        source_ref: None,
                        prev_target_oid: Some(l_oid.to_string()),
                        compare: None,
                        plan: PlanAction::Block {
                            issue: Issue::error(
                                IssueCode::DirtyWorktree,
                                format!(
                                    "cannot fast-forward checked-out `{target}` in `{}` because working tree is dirty",
                                    repo.config.name
                                ),
                            )
                            .with_files(before_snap.dirty_files.clone()),
                        },
                        raw_outputs,
                    };
                    }
                    if opts.dry_run {
                        (remote_target_ref.clone(), Some(r_oid.to_string()))
                    } else {
                        if let Err(err) = git_repo.fast_forward_local_branch(
                            target,
                            &r_oid,
                            before_snap.branch.as_deref(),
                        ) {
                            return PlannedRepo {
                                before: Some(before_snap.clone()),
                                remote: repo.remote.clone(),
                                source_ref: None,
                                prev_target_oid: Some(l_oid.to_string()),
                                compare: None,
                                plan: PlanAction::Fail {
                                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                                },
                                raw_outputs,
                            };
                        }
                        (local_target_ref.clone(), Some(r_oid.to_string()))
                    }
                }
                Ok(RefRelation::Diverged { .. } | RefRelation::Unrelated { .. }) => {
                    return PlannedRepo {
                        before: Some(before_snap.clone()),
                        remote: repo.remote.clone(),
                        source_ref: None,
                        prev_target_oid: Some(l_oid.to_string()),
                        compare: None,
                        plan: PlanAction::Block {
                            issue: Issue::error(
                                IssueCode::TargetDivergedFromRemote,
                                format!(
                                    "local `{target}` in `{}` diverged from `{}/{target}`",
                                    repo.config.name, repo.remote
                                ),
                            ),
                        },
                        raw_outputs,
                    };
                }
                Err(err) => {
                    return PlannedRepo {
                        before: Some(before_snap.clone()),
                        remote: repo.remote.clone(),
                        source_ref: None,
                        prev_target_oid: Some(l_oid.to_string()),
                        compare: None,
                        plan: PlanAction::Fail {
                            issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                        },
                        raw_outputs,
                    };
                }
            }
        }
    };

    // Resolve source_ref: refs/heads/<source> -> refs/remotes/<remote>/<source> -> <source>.
    let resolved_source_ref = resolve_source_ref(&git_repo, source, &repo.remote, has_remote);
    let Some(source_ref) = resolved_source_ref else {
        let plan = match missing_policy {
            MissingBranchPolicy::Skip => PlanAction::Skip {
                reason: IssueCode::MissingSourceBranch,
                issue: Issue::info(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{source}` not found in `{}`",
                        repo.config.name
                    ),
                ),
            },
            MissingBranchPolicy::Fail => PlanAction::Block {
                issue: Issue::error(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{source}` not found in `{}`",
                        repo.config.name
                    ),
                ),
            },
        };
        return PlannedRepo {
            before: Some(before_snap.clone()),
            remote: repo.remote.clone(),
            source_ref: None,
            prev_target_oid,
            compare: None,
            plan,
            raw_outputs,
        };
    };

    // Step 3: Read-only graph relation and merge-tree preview.
    sink.emit(CoreEvent::RepoProgress {
        repo: repo.config.name.clone(),
        phase: format!("previewing {source} -> {target}"),
    });

    let relation = match git_repo.compare_refs(&source_ref, &effective_target_ref) {
        Ok(rel) => rel,
        Err(err) => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: Some(source_ref),
                prev_target_oid,
                compare: None,
                plan: PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            };
        }
    };

    match &relation {
        RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. } => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: Some(source_ref),
                prev_target_oid,
                compare: Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                plan: PlanAction::Skip {
                    reason: IssueCode::AlreadyMerged,
                    issue: Issue::info(
                        IssueCode::AlreadyMerged,
                        format!("`{source}` is already merged into `{target}`"),
                    ),
                },
                raw_outputs,
            };
        }
        RefRelation::Unrelated { .. } => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: Some(source_ref),
                prev_target_oid,
                compare: Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                plan: PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::UnrelatedHistories,
                        format!(
                            "`{source}` and `{target}` in `{}` have unrelated histories",
                            repo.config.name
                        ),
                    ),
                },
                raw_outputs,
            };
        }
        RefRelation::Diverged { .. } if merge_strategy == MergeStrategy::FfOnly => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: Some(source_ref),
                prev_target_oid,
                compare: Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                plan: PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::NonFastForward,
                        format!(
                            "`{source}` and `{target}` diverged in `{}` under `ff_only` merge strategy",
                            repo.config.name
                        ),
                    ),
                },
                raw_outputs,
            };
        }
        RefRelation::FastForwardable { .. } | RefRelation::Diverged { .. } => {}
    }

    let preview = match git_repo.preview_merge(&effective_target_ref, &source_ref) {
        Ok(p) => p,
        Err(err) => {
            return PlannedRepo {
                before: Some(before_snap.clone()),
                remote: repo.remote.clone(),
                source_ref: Some(source_ref),
                prev_target_oid,
                compare: Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                plan: PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            };
        }
    };

    let plan = match &preview {
        MergePreview::Conflict { files } => PlanAction::ConflictPredicted {
            files: files.clone(),
        },
        MergePreview::CleanNoTreeChange { .. } => match no_tree_change {
            NoTreeChangePolicy::WarnSkip => PlanAction::Skip {
                reason: IssueCode::NoTreeChange,
                issue: Issue::warning(
                    IssueCode::NoTreeChange,
                    format!(
                        "merging `{source}` into `{target}` produces no tree change (skipped by policy)"
                    ),
                ),
            },
            NoTreeChangePolicy::Fail => PlanAction::Block {
                issue: Issue::error(
                    IssueCode::NoTreeChange,
                    format!(
                        "merging `{source}` into `{target}` in `{}` produces no tree change (blocked by policy)",
                        repo.config.name
                    ),
                ),
            },
            NoTreeChangePolicy::Merge => select_merge_track(
                repo,
                before_snap,
                target,
                dirty_policy,
                merge_strategy,
                no_worktree_merge,
            ),
        },
        MergePreview::Clean { .. } => select_merge_track(
            repo,
            before_snap,
            target,
            dirty_policy,
            merge_strategy,
            no_worktree_merge,
        ),
    };

    PlannedRepo {
        before: Some(before_snap.clone()),
        remote: repo.remote.clone(),
        source_ref: Some(source_ref),
        prev_target_oid,
        compare: Some(CompareInfo {
            target_ref: target.to_string(),
            relation,
            preview: Some(preview),
        }),
        plan,
        raw_outputs,
    }
}

fn select_merge_track(
    repo: &SelectedRepo,
    before_snap: &RepoSnap,
    target: &str,
    dirty_policy: DirtyWorktreePolicy,
    merge_strategy: MergeStrategy,
    no_worktree_merge: bool,
) -> PlanAction {
    if no_worktree_merge
        && before_snap.branch.as_deref() != Some(target)
        && merge_strategy == MergeStrategy::NoFf
    {
        PlanAction::MergeNoWorktree
    } else if before_snap.dirty && dirty_policy == DirtyWorktreePolicy::Fail {
        PlanAction::Block {
            issue: Issue::error(
                IssueCode::DirtyWorktree,
                format!(
                    "working tree in `{}` is dirty; cannot perform worktree merge onto `{target}`",
                    repo.config.name
                ),
            )
            .with_files(before_snap.dirty_files.clone()),
        }
    } else {
        PlanAction::MergeWorktree
    }
}

fn resolve_source_ref<R: GitRunner>(
    git_repo: &GitRepo<R>,
    source: &str,
    remote: &str,
    has_remote: bool,
) -> Option<String> {
    let local = format!("refs/heads/{source}");
    if git_repo.resolve_commit(&local).is_ok() {
        return Some(local);
    }
    if has_remote {
        let remote_ref = format!("refs/remotes/{remote}/{source}");
        if git_repo.resolve_commit(&remote_ref).is_ok() {
            return Some(remote_ref);
        }
    }
    if git_repo.resolve_commit(source).is_ok() {
        return Some(source.to_string());
    }
    None
}

fn build_repo_checkpoint(repo: &SelectedRepo, p: PlannedRepo) -> RepoCheckpoint {
    let (initial_branch, initial_oid, initial_dirty) = match &p.before {
        Some(snap) => (snap.branch.clone(), snap.oid.clone(), snap.dirty),
        None => (None, None, false),
    };

    let (planned_action, state, merge_mode, push_status, skip_reason, conflict_files, issues) =
        match p.plan {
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
                    .with_files(files),
                ],
            ),
            PlanAction::Skip { reason, issue } => (
                PlannedRepoAction::Skip,
                RepoCheckpointState::Skipped,
                None,
                PushStatus::SkippedNotMerged,
                Some(reason),
                Vec::new(),
                vec![issue],
            ),
            PlanAction::Block { issue } => (
                PlannedRepoAction::Block,
                RepoCheckpointState::Blocked,
                None,
                PushStatus::NotRequested,
                None,
                Vec::new(),
                vec![issue],
            ),
            PlanAction::Fail { issue } => (
                PlannedRepoAction::Fail,
                RepoCheckpointState::Failed,
                None,
                PushStatus::NotRequested,
                None,
                Vec::new(),
                vec![issue],
            ),
        };

    RepoCheckpoint {
        name: repo.config.name.clone(),
        path: repo.abs_path.clone(),
        remote: p.remote,
        push_tier: repo.effective_push_tier,
        source_ref: p.source_ref,
        initial_branch,
        initial_oid,
        initial_dirty,
        prev_target_oid: p.prev_target_oid,
        new_target_oid: None,
        merge_mode,
        planned_action,
        state,
        switched_worktree: false,
        push_status,
        rebased_on_push_retry: false,
        merge_parents_count: None,
        diff_stat: None,
        changed_files: Vec::new(),
        conflict_files,
        skip_reason,
        issues,
    }
}

fn report_from_plan(repo: &SelectedRepo, p: PlannedRepo, dry_run: bool) -> RepoReport {
    let mut r = RepoReport::new(
        repo.config.name.clone(),
        repo.abs_path.clone(),
        repo.effective_push_tier,
        RepoAction::Skipped,
    );
    r.before = p.before.clone();
    r.after = p.before;
    r.prev_target_oid = p.prev_target_oid;
    r.compare = p.compare;
    r.raw_outputs = p.raw_outputs;

    match p.plan {
        PlanAction::MergeNoWorktree => {
            r.merge_mode = Some(MergeMode::NoWorktree);
            if dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some("would merge (no_worktree)".to_string());
            } else {
                r.action = RepoAction::Skipped;
                r.detail = Some("not executed due to workspace gate".to_string());
            }
        }
        PlanAction::MergeWorktree => {
            r.merge_mode = Some(MergeMode::Worktree);
            if dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some("would merge (worktree)".to_string());
            } else {
                r.action = RepoAction::Skipped;
                r.detail = Some("not executed due to workspace gate".to_string());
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
            r.action = RepoAction::Skipped;
            r.push_status = PushStatus::SkippedNotMerged;
            r.detail = Some(format!("skipped ({reason:?})"));
            r.issues.push(issue);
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

/// Executes a single planned merge (`MergeNoWorktree` or `MergeWorktree`) for a `RepoCheckpoint`.
/// Shared between `ops/merge.rs` (Step 5) and `ops/resume.rs` (Phase 2).
pub(crate) fn execute_repo_merge<R: GitRunner + ?Sized>(
    mut repo_cp: RepoCheckpoint,
    source: &str,
    target: &str,
    merge_strategy: MergeStrategy,
    runner: &R,
    sink: &dyn EventSink,
) -> (RepoCheckpoint, Vec<RawCommandOutput>) {
    let mut raws = Vec::new();
    let Some(source_ref) = repo_cp.source_ref.clone() else {
        repo_cp.state = RepoCheckpointState::Skipped;
        repo_cp.push_status = PushStatus::SkippedNotMerged;
        return (repo_cp, raws);
    };

    let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
        Ok(r) => r,
        Err(err) => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return (repo_cp, raws);
        }
    };

    let merge_msg = format!("Merge branch '{source}' into {target}");

    match repo_cp.planned_action {
        PlannedRepoAction::MergeNoWorktree => {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("merging (no-worktree) {source} -> {target}"),
            });
            match git_repo.merge_no_worktree(NoWorktreeMergeOpts {
                source_ref,
                target_branch: target.to_string(),
                message: merge_msg,
                sign: false,
            }) {
                Ok(outcome) => {
                    repo_cp.merge_mode = Some(MergeMode::NoWorktree);
                    repo_cp.prev_target_oid = Some(outcome.prev_target_oid.to_string());
                    repo_cp.new_target_oid = Some(outcome.new_target_oid.to_string());
                    repo_cp.merge_parents_count = Some(outcome.parents.len());
                    repo_cp.diff_stat = Some(outcome.diff_stat);
                    repo_cp.changed_files = outcome.changed_files;
                    repo_cp.state = RepoCheckpointState::Merged;
                }
                Err(GitError::MergeConflict { files, .. }) => {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.conflict_files = files.clone();
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::MergeConflict,
                            format!("merge conflict in `{}`", repo_cp.name),
                        )
                        .with_files(files),
                    );
                }
                Err(err) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }
        PlannedRepoAction::MergeWorktree => {
            let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
            if cur_branch.as_deref() != Some(target) {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: format!("switching to {target}"),
                });
                if let Err(err) = git_repo.switch(target) {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return (repo_cp, raws);
                }
                repo_cp.switched_worktree = true;
            }

            let prev_oid = match repo_cp
                .prev_target_oid
                .as_deref()
                .map(Oid::parse)
                .transpose()
                .ok()
                .flatten()
                .or_else(|| {
                    git_repo
                        .resolve_commit(&format!("refs/heads/{target}"))
                        .ok()
                }) {
                Some(oid) => oid,
                None => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("failed to resolve local `{target}` before merge"),
                    ));
                    return (repo_cp, raws);
                }
            };
            repo_cp.prev_target_oid = Some(prev_oid.to_string());

            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("merging (worktree) {source} -> {target}"),
            });

            if merge_strategy == MergeStrategy::FfOnly {
                let source_oid = match git_repo.resolve_commit(&source_ref) {
                    Ok(oid) => oid,
                    Err(err) => {
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        return (repo_cp, raws);
                    }
                };
                if let Err(err) =
                    git_repo.fast_forward_local_branch(target, &source_oid, Some(target))
                {
                    let code = match err {
                        GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                        _ => IssueCode::CommandFailed,
                    };
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(code, err.to_string()));
                    return (repo_cp, raws);
                }
            } else {
                match git_repo.merge_worktree(
                    &source_ref,
                    MergeOpts {
                        no_ff: merge_strategy == MergeStrategy::NoFf,
                        no_commit: false,
                        edit: false,
                        message: Some(merge_msg),
                    },
                ) {
                    Ok(out) => raws.push(raw_from_git_output("merge", &out)),
                    Err(GitError::MergeConflict { files, .. }) => {
                        repo_cp.merge_mode = Some(MergeMode::Worktree);
                        repo_cp.state = RepoCheckpointState::PausedConflict;
                        repo_cp.conflict_files = files.clone();
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::MergeConflict,
                                format!("merge conflict in `{}`", repo_cp.name),
                            )
                            .with_files(files),
                        );
                        return (repo_cp, raws);
                    }
                    Err(err) => {
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        return (repo_cp, raws);
                    }
                }
            }

            let new_oid = match git_repo.resolve_commit(&format!("refs/heads/{target}")) {
                Ok(oid) => oid,
                Err(err) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return (repo_cp, raws);
                }
            };

            let parents = git_repo
                .commit_parents(new_oid.as_str())
                .unwrap_or_default();
            if let Ok((stat, files)) = git_repo.diff_numstat_between(&prev_oid, &new_oid) {
                repo_cp.diff_stat = Some(stat);
                repo_cp.changed_files = files;
            }
            repo_cp.merge_mode = Some(MergeMode::Worktree);
            repo_cp.new_target_oid = Some(new_oid.to_string());
            repo_cp.merge_parents_count = Some(parents.len());
            repo_cp.state = RepoCheckpointState::Merged;
        }
        PlannedRepoAction::Skip => {
            repo_cp.state = RepoCheckpointState::Skipped;
            repo_cp.push_status = PushStatus::SkippedNotMerged;
        }
        PlannedRepoAction::MaterializeConflict
        | PlannedRepoAction::Block
        | PlannedRepoAction::Fail => {}
    }

    (repo_cp, raws)
}

/// Verifies post-run invariants across all merged/restored repos:
/// - `all_merges_two_parent` (under `MergeStrategy::NoFf`)
/// - `all_contained` (accounting for `rebased_on_push_retry`, where `rebase --rebase-merges`
///   rewrites side-branch commits onto the new remote tip)
/// - `all_restored` (under `RestorePolicy::Original`)
pub(crate) fn verify_merge_invariants<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    runner: &R,
) {
    let target_ref = format!("refs/heads/{}", cp_state.target);

    for repo_cp in &mut cp_state.repos {
        let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner)) else {
            continue;
        };

        if repo_cp.state == RepoCheckpointState::Merged {
            if let Some(new_oid) = &repo_cp.new_target_oid
                && let Ok(parents) = git_repo.commit_parents(new_oid)
            {
                repo_cp.merge_parents_count = Some(parents.len());
                if cp_state.merge_strategy == MergeStrategy::NoFf && parents.len() != 2 {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "invariant violation in `{}`: expected 2-parent merge commit, found {}",
                            repo_cp.name,
                            parents.len()
                        ),
                    ));
                }
            }

            if !repo_cp.rebased_on_push_retry
                && let Some(source_ref) = &repo_cp.source_ref
                && let Ok(rel) = git_repo.compare_refs(source_ref, &target_ref)
                && !matches!(
                    rel,
                    RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }
                )
            {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "invariant violation in `{}`: `{source_ref}` is not contained in `{}`",
                        repo_cp.name, cp_state.target
                    ),
                ));
            }
        }

        if cp_state.restore_policy == RestorePolicy::Original
            && repo_cp.state != RepoCheckpointState::PausedConflict
            && let Ok(cur_branch) = git_repo.symbolic_head_branch()
            && cur_branch != repo_cp.initial_branch
        {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "invariant violation in `{}`: expected restored branch {:?}, found {:?}",
                    repo_cp.name, repo_cp.initial_branch, cur_branch
                ),
            ));
        }
    }
}

pub(crate) fn build_reports_from_checkpoint<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
) -> Vec<RepoReport> {
    let mut reports = Vec::with_capacity(cp_state.repos.len());

    for (idx, repo_cp) in cp_state.repos.iter().enumerate() {
        let action = match repo_cp.state {
            RepoCheckpointState::Merged => RepoAction::Merged,
            RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
            RepoCheckpointState::Skipped | RepoCheckpointState::Pending => RepoAction::Skipped,
            RepoCheckpointState::Blocked => RepoAction::Blocked,
            RepoCheckpointState::Failed => RepoAction::Failed,
            RepoCheckpointState::Aborted => RepoAction::Aborted,
        };

        let after_snap = GitRepo::open(&repo_cp.path, RunnerRef(runner))
            .and_then(|r| r.status())
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st));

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
        r.prev_target_oid = repo_cp.prev_target_oid.clone();
        r.new_target_oid = repo_cp.new_target_oid.clone();
        r.merge_parents_count = repo_cp.merge_parents_count;
        r.diff_stat = repo_cp.diff_stat;
        r.changed_files = repo_cp.changed_files.clone();
        r.conflict_files = repo_cp.conflict_files.clone();
        r.compare = compare_map.get(&idx).cloned();
        r.issues = repo_cp.issues.clone();
        if let Some(raws) = raw_outputs_map.get(&idx) {
            r.raw_outputs = raws.clone();
        }
        r.detail = match repo_cp.state {
            RepoCheckpointState::Merged => Some(format!(
                "merged `{}` into `{}`",
                cp_state.source, cp_state.target
            )),
            RepoCheckpointState::Skipped => Some(match repo_cp.skip_reason {
                Some(reason) => format!("skipped ({reason:?})"),
                None => "skipped".to_string(),
            }),
            RepoCheckpointState::Pending => {
                Some("pending (waiting for conflict resolution)".to_string())
            }
            RepoCheckpointState::PausedConflict => {
                Some(format!("paused on conflict in `{}`", cp_state.target))
            }
            _ => None,
        };

        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        reports.push(r);
    }

    reports
}
