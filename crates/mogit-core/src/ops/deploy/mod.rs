mod abort;
mod execute;
mod finalize;
mod ownership;
mod plan;
mod prepare;
mod push_tier;
mod resume;
mod worktree;

pub use abort::{AbortOptions, run_abort};
pub use resume::{ResumeOptions, run_resume};

use crate::CoreError;
use crate::checkpoint::{
    PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, has_active_resumable_run,
    save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{
    FlowStep, LoadedConfig, MissingBranchPolicy, RestorePolicy, load_workspace_config_with_mode,
};
use crate::lock::WorkspaceLock;
use crate::ops::deploy::execute::{
    StepCheckpointInit, execute_repo_merge, handle_predicted_conflicts, initialize_step_checkpoint,
};
use crate::ops::deploy::finalize::{
    CheckpointFinalize, PushHintMode, ZeroMutationFinalize, build_repo_checkpoint,
    finalize_checkpoint_step, finalize_zero_mutation_step, record_completed_step_branches,
    report_from_plan,
};
use crate::ops::deploy::ownership::{verify_merge_invariants, verify_pre_push_merge_invariants};
use crate::ops::deploy::plan::{
    PlanAction, PlanRepoParams, PlannedRepo, check_initial_precondition_failures,
    inspect_initial_preconditions, plan_single_repo, simulate_dry_run_step,
};
use crate::ops::deploy::prepare::{PrepareBarrierResult, complete_prepare_barrier};
use crate::ops::deploy::push_tier::confirm_and_execute_direct_push;
use crate::ops::deploy::worktree::restore_switched_worktrees;
use crate::ops::{
    collect_branch_choices, emit_workspace_ready, finish_report, generate_run_id, workspace_summary,
};
use crate::ports::{BranchPromptRole, CoreEvent, EventSink, InteractionProvider};
use crate::report::{
    ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RepoAction, RepoSnap,
};
use crate::topology::{RepoFilter, SelectedRepo, select_repos};
use mogit_git::{DryRunOdb, GitRepo, GitRunner, Oid, is_interrupted};
use std::collections::HashMap;
use std::path::Path;

/// Algebraic execution mode for `mogit deploy`, eliminating conflicting boolean flag combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeployExecutionMode {
    /// Preview-only mode (`--dry-run`): zero ref mutations, never writes or overwrites checkpoints.
    DryRun,
    /// Local completion mode (`--local-only`): executes full dual-track merge, invariants, and
    /// worktree restoration without pushing.
    LocalOnly,
    /// Two-step external-verification mode (`--prepare`): executes full local merge, freezes
    /// push candidate OIDs and credential-free `push_target_id`s, restores worktrees, and pauses
    /// at `awaiting_external_check = true` before pushing.
    Prepare,
    /// Direct release mode (`deploy`): executes full dual-track merge, optional interactive
    /// pre-push confirmation (`auto_confirm_push == false`), ordered DAG tier push, rebase-retry,
    /// and worktree restoration.
    Direct { auto_confirm_push: bool },
}

impl Default for DeployExecutionMode {
    fn default() -> Self {
        Self::Direct {
            auto_confirm_push: false,
        }
    }
}

impl DeployExecutionMode {
    /// Resolves CLI flags (`--dry-run`, `--local-only`, `--prepare`, `-y` / machine mode) into an
    /// unambiguous [`DeployExecutionMode`], rejecting `--local-only --prepare`.
    pub fn from_flags(
        dry_run: bool,
        local_only: bool,
        prepare: bool,
        auto_confirm_push: bool,
    ) -> Result<Self, CoreError> {
        if local_only && prepare {
            return Err(CoreError::InvalidArguments {
                detail: "cannot combine `--local-only` with `--prepare`".to_string(),
            });
        }
        if dry_run {
            Ok(Self::DryRun)
        } else if local_only {
            Ok(Self::LocalOnly)
        } else if prepare {
            Ok(Self::Prepare)
        } else {
            Ok(Self::Direct { auto_confirm_push })
        }
    }

    pub fn is_dry_run(self) -> bool {
        matches!(self, Self::DryRun)
    }

    pub fn is_local_only(self) -> bool {
        matches!(self, Self::LocalOnly)
    }

    pub fn is_prepare(self) -> bool {
        matches!(self, Self::Prepare)
    }

    /// Returns `(push_intent, push_confirmed)` initial checkpoint flags for this mode.
    pub fn initial_push_flags(self) -> (bool, bool) {
        match self {
            Self::DryRun | Self::LocalOnly => (false, false),
            Self::Prepare => (true, false),
            Self::Direct { auto_confirm_push } => (true, auto_confirm_push),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DeployOptions {
    pub filter: RepoFilter,
    pub from: Option<String>,
    pub to: Option<String>,
    pub flow: Option<String>,
    pub mode: DeployExecutionMode,
    pub no_fetch: bool,
    pub materialize_conflicts: bool,
    pub restore: Option<RestorePolicy>,
    pub missing_branch: Option<MissingBranchPolicy>,
}

/// Uniform dual-track merge and tiered release engine (`mogit deploy`) across branches and `[flows]`.
pub fn run_deploy<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &DeployOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let dry_run = opts.mode.is_dry_run();
    let mut loaded = load_workspace_config_with_mode(start_dir, dry_run)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    if let Some(paused_run_id) = has_active_resumable_run(&loaded.workspace_root)? {
        return Err(CoreError::RunPaused {
            run_id: paused_run_id,
        });
    }

    emit_workspace_ready(
        &selected,
        &loaded.workspace_root,
        loaded.config.policies.concurrency,
        runner,
        sink,
    );

    let steps = resolve_route_steps(&loaded, &selected, opts, runner, interaction)?;
    run_deploy_steps(
        &mut loaded,
        &selected,
        &steps,
        opts,
        "deploy",
        runner,
        sink,
        interaction,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_deploy_steps<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    selected: &[SelectedRepo],
    steps: &[(String, String)],
    opts: &DeployOptions,
    command_name: &str,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let dry_run = opts.mode.is_dry_run();
    let mut dry_run_odbs: HashMap<String, DryRunOdb> = HashMap::new();
    let mut dry_run_odb_errors: HashMap<String, String> = HashMap::new();
    let mut virtual_branches: HashMap<String, HashMap<String, Oid>> = HashMap::new();
    let mut virtual_head_branches: HashMap<String, Option<String>> = HashMap::new();
    if dry_run {
        for repo in selected {
            match GitRepo::open(&repo.abs_path, runner)
                .and_then(|git_repo| git_repo.open_dry_run_odb())
            {
                Ok(odb) => {
                    dry_run_odbs.insert(repo.config.name.clone(), odb);
                }
                Err(err) => {
                    dry_run_odb_errors.insert(repo.config.name.clone(), err.to_string());
                }
            }
        }
    }

    let mut last_report: Option<ExecutionReport> = None;
    let total_steps = steps.len();
    for (step_idx, (source, target)) in steps.iter().enumerate() {
        if is_interrupted() {
            break;
        }
        let remaining_steps: Vec<FlowStep> = steps[step_idx + 1..]
            .iter()
            .map(|(f, t)| FlowStep {
                from: f.clone(),
                to: t.clone(),
            })
            .collect();
        let step_label = (total_steps > 1).then_some((step_idx + 1, total_steps));
        let (report, stop_flow) = execute_deploy_step(
            loaded,
            selected,
            source,
            target,
            step_label,
            &remaining_steps,
            opts,
            command_name,
            dry_run.then_some(&dry_run_odbs),
            dry_run.then_some(&dry_run_odb_errors),
            &mut virtual_branches,
            &mut virtual_head_branches,
            runner,
            sink,
            interaction,
        )?;
        let should_stop = report.exit_code != 0 || stop_flow || is_interrupted();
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
    opts: &DeployOptions,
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
            interaction.select_branch_with_role(
                BranchPromptRole::Source,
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
            interaction.select_branch_with_role(
                BranchPromptRole::Target,
                "Select target branch to merge into",
                choices,
                loaded.config.state.last_target.as_deref(),
            )?
        }
    };

    Ok(vec![(source, target)])
}

#[allow(clippy::too_many_arguments)]
fn execute_deploy_step<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    selected: &[SelectedRepo],
    source: &str,
    target: &str,
    step_label: Option<(usize, usize)>,
    remaining_steps: &[FlowStep],
    opts: &DeployOptions,
    cmd_name: &str,
    dry_run_odbs: Option<&HashMap<String, DryRunOdb>>,
    dry_run_odb_errors: Option<&HashMap<String, String>>,
    virtual_branches: &mut HashMap<String, HashMap<String, Oid>>,
    virtual_head_branches: &mut HashMap<String, Option<String>>,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<(ExecutionReport, bool), CoreError> {
    let mode = opts.mode;
    let dry_run = mode.is_dry_run();
    let run_id = generate_run_id();
    let ws_summary = workspace_summary(loaded, &opts.filter);
    let policies = &loaded.config.policies;
    let missing_policy = opts.missing_branch.unwrap_or(policies.missing_branch);
    let restore_policy = opts.restore.unwrap_or(policies.restore);
    let concurrency = policies.concurrency;

    sink.emit(CoreEvent::RunStarted {
        command: cmd_name.to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });
    sink.emit(CoreEvent::PlanAnnounced {
        source: source.to_string(),
        target: target.to_string(),
        step: step_label,
    });

    // Step 1: Concurrent precondition inspection.
    let initial_snaps =
        inspect_initial_preconditions(selected, &loaded.workspace_root, concurrency, runner, sink);
    if let Some(report) = check_initial_precondition_failures(
        loaded,
        selected,
        initial_snaps.as_slice(),
        cmd_name,
        &run_id,
        source,
        target,
        opts,
        restore_policy,
        &ws_summary,
        sink,
    ) {
        return Ok((report, true));
    }

    let before_snaps: Vec<RepoSnap> = initial_snaps
        .into_iter()
        .map(|r| r.expect("checked no errors"))
        .collect();
    let effective_head_branches: Vec<Option<String>> = selected
        .iter()
        .zip(before_snaps.iter())
        .map(|(repo, snap)| {
            virtual_head_branches
                .get(&repo.config.name)
                .cloned()
                .unwrap_or_else(|| (!snap.detached).then(|| snap.branch.clone()).flatten())
        })
        .collect();

    // Steps 2 & 3: Concurrent fetch, target sync check, graph compare_refs, and merge-tree preview.
    let plan_params = PlanRepoParams::from_policies(
        source,
        target,
        opts.no_fetch,
        dry_run,
        missing_policy,
        policies,
    );
    let pairs: Vec<(&SelectedRepo, &RepoSnap, Option<&str>)> = selected
        .iter()
        .zip(before_snaps.iter())
        .zip(effective_head_branches.iter())
        .map(|((repo, snap), head_br)| (repo, snap, head_br.as_deref()))
        .collect();
    let planned: Vec<PlannedRepo> =
        parallel_map(&pairs, concurrency, |(repo, before_snap, head_branch)| {
            plan_single_repo(
                repo,
                before_snap,
                &plan_params,
                dry_run_odbs.and_then(|m| m.get(&repo.config.name)),
                virtual_branches.get(&repo.config.name),
                *head_branch,
                runner,
                sink,
            )
        });

    let will_push_in_deploy = !mode.is_local_only();
    if is_interrupted() {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let r = report_from_plan(repo, p, false, will_push_in_deploy, source, target);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        return Ok((
            finish_report(
                cmd_name,
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                (OverallStatus::Failed, 130),
                sink,
            ),
            true,
        ));
    }

    // Guard against typos in `--from`: block with exit 3 if EVERY selected repo is missing `source`.
    let all_missing_source = !planned.is_empty()
        && planned.iter().all(|p| {
            matches!(
                p.plan,
                PlanAction::Skip {
                    reason: IssueCode::MissingSourceBranch,
                    ..
                }
            )
        });
    if all_missing_source {
        let top_issue = Issue::error(
            IssueCode::MissingSourceBranch,
            format!("source branch `{source}` was not found in any selected repository"),
        );
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let mut r = report_from_plan(repo, p, dry_run, will_push_in_deploy, source, target);
            r.action = RepoAction::Blocked;
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let report = finalize_zero_mutation_step(
            loaded,
            ZeroMutationFinalize {
                command: cmd_name,
                run_id,
                source,
                target,
                dry_run,
                local_only: mode.is_local_only(),
                prepare_mode: mode.is_prepare(),
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                filter: &opts.filter,
                workspace: ws_summary,
                repos: Vec::new(),
                reports,
                issues: vec![top_issue],
                outcome: (OverallStatus::Blocked, 3),
            },
            sink,
        );
        return Ok((report, true));
    }

    // Dry-run path: zero mutations, zero checkpoint writes, virtual ODB simulation for multi-step flows.
    if dry_run {
        let (reports, exit_code) = simulate_dry_run_step(
            selected,
            planned,
            &effective_head_branches,
            source,
            target,
            remaining_steps,
            policies.merge_strategy,
            restore_policy,
            will_push_in_deploy,
            dry_run_odbs,
            dry_run_odb_errors,
            virtual_branches,
            virtual_head_branches,
            runner,
            sink,
        );
        let overall = if exit_code == 1 {
            OverallStatus::Failed
        } else {
            OverallStatus::Planned
        };
        return Ok((
            finish_report(
                cmd_name,
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                (overall, exit_code),
                sink,
            ),
            false,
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
        let mut zero_mut_repos = Vec::with_capacity(selected.len());
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let mut cp = build_repo_checkpoint(repo, &p, target, will_push_in_deploy);
            cp.state = match cp.planned_action {
                PlannedRepoAction::Skip => RepoCheckpointState::Skipped,
                PlannedRepoAction::Block => RepoCheckpointState::Blocked,
                PlannedRepoAction::Fail => RepoCheckpointState::Failed,
                _ => RepoCheckpointState::Pending,
            };
            zero_mut_repos.push(cp);
            let r = report_from_plan(repo, p, false, will_push_in_deploy, source, target);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if has_fail {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        let report = finalize_zero_mutation_step(
            loaded,
            ZeroMutationFinalize {
                command: cmd_name,
                run_id,
                source,
                target,
                dry_run: false,
                local_only: mode.is_local_only(),
                prepare_mode: mode.is_prepare(),
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                filter: &opts.filter,
                workspace: ws_summary,
                repos: zero_mut_repos,
                reports,
                issues: Vec::new(),
                outcome,
            },
            sink,
        );
        return Ok((report, true));
    }

    let has_conflict = planned
        .iter()
        .any(|p| matches!(p.plan, PlanAction::ConflictPredicted { .. }));
    if has_conflict {
        let report = handle_predicted_conflicts(
            loaded,
            selected,
            planned,
            &before_snaps,
            cmd_name,
            run_id,
            source,
            target,
            remaining_steps,
            opts,
            restore_policy,
            will_push_in_deploy,
            ws_summary,
            runner,
            sink,
            interaction,
        )?;
        return Ok((report, true));
    }

    // Step 5: Clean Execution.
    let StepCheckpointInit {
        mut cp_state,
        compare_map,
        mut raw_outputs_map,
    } = initialize_step_checkpoint(
        loaded,
        selected,
        planned,
        &before_snaps,
        cmd_name,
        &run_id,
        source,
        target,
        remaining_steps,
        opts,
        restore_policy,
        will_push_in_deploy,
        OverallStatus::Planned,
        false,
        runner,
        sink,
    )?;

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
            &loaded.workspace_root,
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

    if is_interrupted() {
        restore_switched_worktrees(
            &mut cp_state.repos,
            source,
            restore_policy,
            None,
            runner,
            sink,
        );
        let report = finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            CheckpointFinalize::suppressed(
                cmd_name,
                OverallStatus::Failed,
                130,
                true,
                true,
                ws_summary,
            ),
            runner,
            sink,
        )?;
        return Ok((report, true));
    }

    if cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict)
    {
        let report = finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            CheckpointFinalize::paused(cmd_name, true, true, ws_summary),
            runner,
            sink,
        )?;
        return Ok((report, true));
    }

    let mut hit_merge_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed);
    if !hit_merge_failure {
        verify_pre_push_merge_invariants(&mut cp_state, None, runner);
        hit_merge_failure = cp_state
            .repos
            .iter()
            .any(|c| c.state == RepoCheckpointState::Failed);
    }
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Two-step `--prepare` barrier: restore worktrees, verify invariants, freeze candidates, pause.
    if mode.is_prepare() {
        return match complete_prepare_barrier(
            loaded,
            &mut cp_state,
            cmd_name,
            &opts.filter,
            ws_summary,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            true,
            false,
            runner,
            sink,
        )? {
            PrepareBarrierResult::Finalized {
                report,
                has_candidates,
            } => Ok((*report, has_candidates)),
            PrepareBarrierResult::EmptyCandidatesContinueResume => {
                unreachable!("deploy prepare barrier always finalizes")
            }
        };
    }

    // Step 6: Pre-push confirmation (if interactive Direct) & Ordered DAG Tier Push.
    // Bug C fix: both `Direct { auto_confirm_push: true }` (`-y` / non-interactive) and interactive
    // `Direct { auto_confirm_push: false }` answered `Yes` pass `require_remote: false`, so
    // remote-less repositories record `PushStatus::SkippedNoRemote` consistently.
    let push_phase = confirm_and_execute_direct_push(
        &mut cp_state,
        mode,
        hit_merge_failure,
        target,
        &loaded.workspace_root,
        &before_snaps,
        &compare_map,
        &mut raw_outputs_map,
        runner,
        sink,
        interaction,
    )?;

    if push_phase.paused_on_push {
        let report = finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            CheckpointFinalize::paused(cmd_name, true, true, ws_summary),
            runner,
            sink,
        )?;
        return Ok((report, true));
    }

    // Step 7: Universal State Conservation & Invariant Verification.
    restore_switched_worktrees(
        &mut cp_state.repos,
        source,
        restore_policy,
        None,
        runner,
        sink,
    );
    let was_interrupted =
        push_phase.interrupted_at_confirm || push_phase.interrupted_on_push || is_interrupted();
    if !was_interrupted {
        verify_merge_invariants(&mut cp_state, None, runner);
    }

    let has_any_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed);
    let (final_status, exit_code) = if was_interrupted {
        (OverallStatus::Failed, 130)
    } else if has_any_failure {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::Succeeded, 0)
    };

    if exit_code == 0 {
        record_completed_step_branches(loaded, source, target)?;
    }

    let push_hints = if cp_state.local_only {
        PushHintMode::Suppress
    } else {
        let unpushed: Vec<String> = cp_state
            .repos
            .iter()
            .filter(|c| {
                c.state == RepoCheckpointState::Merged
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    )
            })
            .map(|c| c.name.clone())
            .collect();
        PushHintMode::ComputeFromRepos(loaded, unpushed)
    };

    let report = finalize_checkpoint_step(
        &mut cp_state,
        &loaded.workspace_root,
        &before_snaps,
        &compare_map,
        &raw_outputs_map,
        CheckpointFinalize {
            report_command: cmd_name,
            status: final_status,
            exit_code,
            resumable: false,
            update_latest: true,
            write_history: true,
            push_hints,
            workspace: ws_summary,
            overrides: Vec::new(),
        },
        runner,
        sink,
    )?;
    Ok((report, push_phase.stop_flow || was_interrupted))
}

#[cfg(test)]
mod tests {
    use super::DeployExecutionMode;
    use crate::CoreError;

    #[test]
    fn from_flags_resolves_algebraic_modes_and_rejects_conflicting_flags() {
        let err = DeployExecutionMode::from_flags(false, true, true, false)
            .expect_err("local-only + prepare must fail");
        assert!(matches!(err, CoreError::InvalidArguments { .. }));

        let err_dry = DeployExecutionMode::from_flags(true, true, true, true)
            .expect_err("local-only + prepare with dry-run must also fail");
        assert!(matches!(err_dry, CoreError::InvalidArguments { .. }));

        assert_eq!(
            DeployExecutionMode::from_flags(true, false, false, true).expect("dry"),
            DeployExecutionMode::DryRun
        );
        assert_eq!(
            DeployExecutionMode::from_flags(false, true, false, true).expect("local"),
            DeployExecutionMode::LocalOnly
        );
        assert_eq!(
            DeployExecutionMode::from_flags(false, false, true, true).expect("prepare"),
            DeployExecutionMode::Prepare
        );
        assert_eq!(
            DeployExecutionMode::from_flags(false, false, false, false).expect("direct prompt"),
            DeployExecutionMode::Direct {
                auto_confirm_push: false
            }
        );
        assert_eq!(
            DeployExecutionMode::from_flags(false, false, false, true).expect("direct auto"),
            DeployExecutionMode::Direct {
                auto_confirm_push: true
            }
        );
    }

    #[test]
    fn initial_push_flags_reflect_mode() {
        assert_eq!(
            DeployExecutionMode::DryRun.initial_push_flags(),
            (false, false)
        );
        assert_eq!(
            DeployExecutionMode::LocalOnly.initial_push_flags(),
            (false, false)
        );
        assert_eq!(
            DeployExecutionMode::Prepare.initial_push_flags(),
            (true, false)
        );
        assert_eq!(
            DeployExecutionMode::Direct {
                auto_confirm_push: false
            }
            .initial_push_flags(),
            (true, false)
        );
        assert_eq!(
            DeployExecutionMode::Direct {
                auto_confirm_push: true
            }
            .initial_push_flags(),
            (true, true)
        );
    }
}
