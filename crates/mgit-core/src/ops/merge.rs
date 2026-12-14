use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage,
    append_history, checkpoint_relative_path, current_epoch_secs, has_active_resumable_run,
    save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{
    DirtyWorktreePolicy, FlowStep, LoadedConfig, MergeStrategy, MissingBranchPolicy,
    NoTreeChangePolicy, RestorePolicy, load_workspace_config, save_state_if_v5,
};
use crate::lock::WorkspaceLock;
use crate::ops::push::{TieredPushParams, execute_tiered_push, restore_switched_worktrees};
use crate::ops::{
    RunnerRef, collect_branch_choices, compute_push_hint_repos, emit_workspace_ready,
    finish_report, generate_run_id, raw_from_git_error, raw_from_git_output,
    repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionError, InteractionProvider};
use crate::report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus,
    PushStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, SelectedRepo, select_repos};
use git_wrapper::{
    DryRunOdb, GitError, GitRepo, GitRunner, MergeOpts, MergePreview, NoWorktreeMergeOpts, Oid,
    RefRelation, is_interrupted,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct MergeRunOptions {
    pub filter: RepoFilter,
    pub from: Option<String>,
    pub to: Option<String>,
    pub flow: Option<String>,
    /// `Some(true)` = auto-push (`deploy --yes` / non-interactive `deploy`),
    /// `Some(false)` = never push (`mgit merge`), `None` = interactive confirm (`mgit deploy`).
    pub push: Option<bool>,
    /// Optional command name for reports/checkpoints (`"merge"` by default, `"deploy"` for deploy).
    pub command_name: Option<String>,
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
    has_remote: bool,
    source_ref: Option<String>,
    source_oid: Option<String>,
    ahead_of_remote: bool,
    remote_target_oid: Option<String>,
    ahead_commits: usize,
    ahead_diff_stat: Option<git_wrapper::DiffStat>,
    ahead_changed_files: Vec<String>,
    prev_target_oid: Option<String>,
    compare: Option<CompareInfo>,
    plan: PlanAction,
    raw_outputs: Vec<RawCommandOutput>,
}

impl PlannedRepo {
    fn minimal(
        before: Option<RepoSnap>,
        remote: String,
        plan: PlanAction,
        raw_outputs: Vec<RawCommandOutput>,
    ) -> Self {
        Self {
            before,
            remote,
            has_remote: false,
            source_ref: None,
            source_oid: None,
            ahead_of_remote: false,
            remote_target_oid: None,
            ahead_commits: 0,
            ahead_diff_stat: None,
            ahead_changed_files: Vec::new(),
            prev_target_oid: None,
            compare: None,
            plan,
            raw_outputs,
        }
    }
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

    let _lock = if opts.dry_run {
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
    run_merge_steps_inner(
        &mut loaded,
        &selected,
        &steps,
        opts,
        runner,
        sink,
        interaction,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_merge_steps_inner<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    selected: &[SelectedRepo],
    steps: &[(String, String)],
    opts: &MergeRunOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let mut dry_run_odbs: HashMap<String, DryRunOdb> = HashMap::new();
    let mut dry_run_odb_errors: HashMap<String, String> = HashMap::new();
    let mut virtual_branches: HashMap<String, HashMap<String, Oid>> = HashMap::new();
    let mut virtual_head_branches: HashMap<String, Option<String>> = HashMap::new();
    if opts.dry_run {
        for repo in selected {
            match GitRepo::open(&repo.abs_path, RunnerRef(runner))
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
        let step_label = if total_steps > 1 {
            Some((step_idx + 1, total_steps))
        } else {
            None
        };
        let (report, stop_flow) = execute_merge_step(
            loaded,
            selected,
            source,
            target,
            step_label,
            &remaining_steps,
            opts,
            if opts.dry_run {
                Some(&dry_run_odbs)
            } else {
                None
            },
            if opts.dry_run {
                Some(&dry_run_odb_errors)
            } else {
                None
            },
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
    step_label: Option<(usize, usize)>,
    remaining_steps: &[FlowStep],
    opts: &MergeRunOptions,
    dry_run_odbs: Option<&HashMap<String, DryRunOdb>>,
    dry_run_odb_errors: Option<&HashMap<String, String>>,
    virtual_branches: &mut HashMap<String, HashMap<String, Oid>>,
    virtual_head_branches: &mut HashMap<String, Option<String>>,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<(ExecutionReport, bool), CoreError> {
    let run_id = generate_run_id();
    let cmd_name = opts.command_name.as_deref().unwrap_or("merge");
    let mut ws_summary = workspace_summary(loaded, &opts.filter);
    let policies = &loaded.config.policies;
    let missing_policy = opts.missing_branch.unwrap_or(policies.missing_branch);
    let restore_policy = opts.restore.unwrap_or(policies.restore);
    let concurrency = policies.concurrency;

    sink.emit(CoreEvent::RunStarted {
        command: cmd_name.to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });
    if let Some((idx, total)) = step_label {
        sink.emit(CoreEvent::Log(format!(
            "> Step {idx}/{total}: {source} -> {target}"
        )));
    } else {
        sink.emit(CoreEvent::Log(format!("> Plan: {source} -> {target}")));
    }

    // Step 1: Concurrent precondition inspection across all selected repos.
    let ws_root = loaded.workspace_root.clone();
    let initial_snaps: Vec<Result<RepoSnap, Issue>> = parallel_map(selected, concurrency, |repo| {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "inspecting preconditions".to_string(),
        });
        let git_repo = GitRepo::open(&repo.abs_path, RunnerRef(runner))
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        let status = repo_status_clean_mgit(&git_repo, &ws_root)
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
                        r.detail = Some("not started".to_string());
                    }
                    r.before = Some(snap.clone());
                    r.after = Some(snap);
                }
            }
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if is_interrupted() {
            (OverallStatus::Failed, 130)
        } else if has_open_failure {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        if !opts.dry_run {
            let zero_cp = CheckpointState {
                run_id: run_id.clone(),
                command: cmd_name.to_string(),
                created_at_epoch_secs: current_epoch_secs(),
                workspace_root: Some(loaded.workspace_root.clone()),
                status: outcome.0,
                resumable: false,
                zero_mutation: true,
                source: source.to_string(),
                target: target.to_string(),
                push_intent: false,
                push_confirmed: false,
                set_upstream: false,
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                merge_strategy: policies.merge_strategy,
                no_worktree_merge: policies.no_worktree_merge,
                rejected_push: policies.rejected_push,
                push_noop: policies.push_noop,
                tier_delay_secs: policies.tier_delay_secs,
                concurrency,
                filter_profile: opts.filter.profile.clone(),
                filter_repos: opts.filter.repos.clone(),
                filter_exclude: opts.filter.exclude.clone(),
                remaining_steps: Vec::new(),
                repos: Vec::new(),
            };
            let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
        }
        return Ok((
            finish_report(
                cmd_name,
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                outcome,
                sink,
            ),
            true,
        ));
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

    // Steps 2 & 3: Concurrent fetch, target sync, graph compare_refs, and read-only preview_merge.
    let pairs: Vec<(&SelectedRepo, &RepoSnap, Option<&str>)> = selected
        .iter()
        .zip(before_snaps.iter())
        .zip(effective_head_branches.iter())
        .map(|((repo, snap), head_br)| (repo, snap, head_br.as_deref()))
        .collect();
    let planned: Vec<PlannedRepo> =
        parallel_map(&pairs, concurrency, |(repo, before_snap, head_branch)| {
            let odb = dry_run_odbs.and_then(|m| m.get(&repo.config.name));
            let repo_virtual = virtual_branches.get(&repo.config.name);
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
                odb,
                repo_virtual,
                *head_branch,
                runner,
                sink,
            )
        });

    if is_interrupted() {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let r = report_from_plan(repo, p, false, opts.push != Some(false), target);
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

    // Guard against typos in `--from`: if EVERY selected repository is missing `source`,
    // block with exit 3 instead of silently reporting success.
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
    let will_push_in_deploy = opts.push != Some(false);
    if all_missing_source {
        let top_issue = Issue::error(
            IssueCode::MissingSourceBranch,
            format!("source branch `{source}` was not found in any selected repository"),
        );
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let mut r = report_from_plan(repo, p, opts.dry_run, will_push_in_deploy, target);
            r.action = RepoAction::Blocked;
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        if !opts.dry_run {
            let zero_cp = CheckpointState {
                run_id: run_id.clone(),
                command: cmd_name.to_string(),
                created_at_epoch_secs: current_epoch_secs(),
                workspace_root: Some(loaded.workspace_root.clone()),
                status: OverallStatus::Blocked,
                resumable: false,
                zero_mutation: true,
                source: source.to_string(),
                target: target.to_string(),
                push_intent: false,
                push_confirmed: false,
                set_upstream: false,
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                merge_strategy: policies.merge_strategy,
                no_worktree_merge: policies.no_worktree_merge,
                rejected_push: policies.rejected_push,
                push_noop: policies.push_noop,
                tier_delay_secs: policies.tier_delay_secs,
                concurrency,
                filter_profile: opts.filter.profile.clone(),
                filter_repos: opts.filter.repos.clone(),
                filter_exclude: opts.filter.exclude.clone(),
                remaining_steps: Vec::new(),
                repos: Vec::new(),
            };
            let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
        }
        return Ok((
            finish_report(
                cmd_name,
                run_id,
                ws_summary,
                reports,
                vec![top_issue],
                (OverallStatus::Blocked, 3),
                sink,
            ),
            true,
        ));
    }

    // Dry-run returns Planned with zero mutations. For multi-step `--flow --dry-run`, synthesize
    // virtual post-step target commits in each repo's ephemeral `DryRunOdb` so subsequent steps
    // preview against the simulated merged state rather than stale local refs.
    if opts.dry_run {
        let mut simulated_targets: Vec<(String, Oid)> = Vec::new();
        let mut simulated_heads: Vec<(String, Option<String>)> = Vec::new();
        let mut sim_failures: HashMap<String, String> = HashMap::new();
        if !remaining_steps.is_empty() {
            for ((repo, p), cur_head_branch) in selected
                .iter()
                .zip(planned.iter())
                .zip(effective_head_branches.iter())
            {
                let mut next_head_branch = cur_head_branch.clone();
                match &p.plan {
                    PlanAction::MergeNoWorktree | PlanAction::MergeWorktree => {
                        let Some(source_oid) =
                            p.source_oid.as_deref().and_then(|s| Oid::parse(s).ok())
                        else {
                            sim_failures.insert(
                                repo.config.name.clone(),
                                format!(
                                    "failed to resolve source OID for dry-run simulation of `{source} -> {target}`"
                                ),
                            );
                            continue;
                        };
                        let Some(target_oid) = p
                            .prev_target_oid
                            .as_deref()
                            .and_then(|s| Oid::parse(s).ok())
                        else {
                            sim_failures.insert(
                                repo.config.name.clone(),
                                format!(
                                    "failed to resolve target OID for dry-run simulation of `{source} -> {target}`"
                                ),
                            );
                            continue;
                        };
                        let Some(cmp) = &p.compare else {
                            sim_failures.insert(
                                repo.config.name.clone(),
                                format!(
                                    "missing merge preview for dry-run simulation of `{source} -> {target}`"
                                ),
                            );
                            continue;
                        };
                        let sim_res: Result<Oid, String> =
                            if matches!(
                                policies.merge_strategy,
                                MergeStrategy::Ff | MergeStrategy::FfOnly
                            ) && matches!(cmp.relation, RefRelation::FastForwardable { .. })
                            {
                                Ok(source_oid)
                            } else if let Some(
                                MergePreview::Clean { tree_oid }
                                | MergePreview::CleanNoTreeChange { tree_oid },
                            ) = &cmp.preview
                            {
                                let odb_res = dry_run_odbs
                                    .and_then(|m| m.get(&repo.config.name))
                                    .ok_or_else(|| {
                                        dry_run_odb_errors
                                            .and_then(|m| m.get(&repo.config.name))
                                            .cloned()
                                            .unwrap_or_else(|| {
                                                "missing dry-run ephemeral ODB".to_string()
                                            })
                                    });
                                match odb_res {
                                    Ok(odb) => GitRepo::open(&repo.abs_path, RunnerRef(runner))
                                        .map_err(|e| e.to_string())
                                        .and_then(|git_repo| {
                                            git_repo
                                                .commit_tree_in_dry_run_odb(
                                                    tree_oid,
                                                    &[&target_oid, &source_oid],
                                                    "mgit dry-run",
                                                    odb,
                                                )
                                                .map_err(|e| e.to_string())
                                        }),
                                    Err(err) => Err(err),
                                }
                            } else {
                                Err("missing clean merge preview tree for dry-run simulation"
                                    .to_string())
                            };
                        match sim_res {
                            Ok(oid) => {
                                simulated_targets.push((repo.config.name.clone(), oid));
                                if matches!(p.plan, PlanAction::MergeWorktree)
                                    && cur_head_branch.as_deref() != Some(target)
                                {
                                    next_head_branch = match restore_policy {
                                        RestorePolicy::Original => cur_head_branch.clone(),
                                        RestorePolicy::None => Some(target.to_string()),
                                        RestorePolicy::Source => {
                                            if source == "HEAD" {
                                                cur_head_branch.clone()
                                            } else {
                                                Some(source.to_string())
                                            }
                                        }
                                    };
                                }
                            }
                            Err(err) => {
                                sim_failures.insert(
                                    repo.config.name.clone(),
                                    format!(
                                        "failed to synthesize dry-run virtual commit for `{target}`: {err}"
                                    ),
                                );
                            }
                        }
                    }
                    PlanAction::Skip {
                        reason: IssueCode::AlreadyMerged | IssueCode::NoTreeChange,
                        ..
                    } => {
                        if let Some(prev_oid) = p
                            .prev_target_oid
                            .as_deref()
                            .and_then(|s| Oid::parse(s).ok())
                        {
                            simulated_targets.push((repo.config.name.clone(), prev_oid));
                        }
                    }
                    _ => {}
                }
                simulated_heads.push((repo.config.name.clone(), next_head_branch));
            }
        }

        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let mut r = report_from_plan(repo, p, true, will_push_in_deploy, target);
            if let Some(err_msg) = sim_failures.remove(&repo.config.name) {
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err_msg));
            }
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
        if exit_code == 0 {
            for (repo_name, oid) in simulated_targets {
                virtual_branches
                    .entry(repo_name)
                    .or_default()
                    .insert(target.to_string(), oid);
            }
            for (repo_name, head_branch) in simulated_heads {
                virtual_head_branches.insert(repo_name, head_branch);
            }
        }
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
            cp.switched_worktree = false;
            cp.new_target_oid = None;
            zero_mut_repos.push(cp);
            let r = report_from_plan(repo, p, false, will_push_in_deploy, target);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if has_fail {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Blocked, 3)
        };
        let zero_cp = CheckpointState {
            run_id: run_id.clone(),
            command: cmd_name.to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            workspace_root: Some(loaded.workspace_root.clone()),
            status: outcome.0,
            resumable: false,
            zero_mutation: true,
            source: source.to_string(),
            target: target.to_string(),
            push_intent: false,
            push_confirmed: false,
            set_upstream: false,
            no_fetch: opts.no_fetch,
            missing_branch: opts.missing_branch,
            restore_policy,
            merge_strategy: policies.merge_strategy,
            no_worktree_merge: policies.no_worktree_merge,
            rejected_push: policies.rejected_push,
            push_noop: policies.push_noop,
            tier_delay_secs: policies.tier_delay_secs,
            concurrency,
            filter_profile: opts.filter.profile.clone(),
            filter_repos: opts.filter.repos.clone(),
            filter_exclude: opts.filter.exclude.clone(),
            remaining_steps: Vec::new(),
            repos: zero_mut_repos,
        };
        let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
        return Ok((
            finish_report(
                cmd_name,
                run_id,
                ws_summary,
                reports,
                Vec::new(),
                outcome,
                sink,
            ),
            true,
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
            let preview_reports: Vec<RepoReport> = selected
                .iter()
                .zip(planned.iter())
                .map(|(repo, p)| preview_report_from_plan(repo, p))
                .collect();
            sink.emit(CoreEvent::PreConflictPreview(preview_reports));
            let conflicted_names: Vec<&str> = selected
                .iter()
                .zip(planned.iter())
                .filter_map(|(repo, p)| {
                    matches!(p.plan, PlanAction::ConflictPredicted { .. })
                        .then_some(repo.config.name.as_str())
                })
                .collect();
            let conflict_prompt = if conflicted_names.is_empty() {
                "Open conflict in conflicted repo worktrees to resolve now?".to_string()
            } else {
                format!(
                    "Open conflict in {} to resolve now?",
                    conflicted_names.join(", ")
                )
            };
            match interaction.confirm(&conflict_prompt, false) {
                Ok(ans) => ans,
                Err(InteractionError::Cancelled) => false,
                Err(InteractionError::Interrupted) => {
                    let mut reports = Vec::with_capacity(selected.len());
                    for (repo, p) in selected.iter().zip(planned) {
                        let r = report_from_plan(repo, p, false, will_push_in_deploy, target);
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
                Err(err) => return Err(CoreError::Interaction(err)),
            }
        };

        if !should_materialize {
            // Save a non-resumable zero-mutation checkpoint to `latest.json` so running
            // `mgit abort` after a predicted-conflict pause will NOT roll back an earlier run.
            let mut zero_mut_repos = Vec::with_capacity(selected.len());
            let mut reports = Vec::with_capacity(selected.len());
            for (repo, p) in selected.iter().zip(planned) {
                let mut cp = build_repo_checkpoint(repo, &p, target, will_push_in_deploy);
                cp.state = match cp.planned_action {
                    PlannedRepoAction::Skip => RepoCheckpointState::Skipped,
                    _ => RepoCheckpointState::Blocked,
                };
                cp.switched_worktree = false;
                cp.new_target_oid = None;
                zero_mut_repos.push(cp);
                let r = report_from_plan(repo, p, false, will_push_in_deploy, target);
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
            }
            let zero_cp = CheckpointState {
                run_id: run_id.clone(),
                command: cmd_name.to_string(),
                created_at_epoch_secs: current_epoch_secs(),
                workspace_root: Some(loaded.workspace_root.clone()),
                status: OverallStatus::PausedForIntervention,
                resumable: false,
                zero_mutation: true,
                source: source.to_string(),
                target: target.to_string(),
                push_intent: false,
                push_confirmed: false,
                set_upstream: false,
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                merge_strategy: policies.merge_strategy,
                no_worktree_merge: policies.no_worktree_merge,
                rejected_push: policies.rejected_push,
                push_noop: policies.push_noop,
                tier_delay_secs: policies.tier_delay_secs,
                concurrency,
                filter_profile: opts.filter.profile.clone(),
                filter_repos: opts.filter.repos.clone(),
                filter_exclude: opts.filter.exclude.clone(),
                remaining_steps: Vec::new(),
                repos: zero_mut_repos,
            };
            let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
            return Ok((
                finish_report(
                    cmd_name,
                    run_id,
                    ws_summary,
                    reports,
                    Vec::new(),
                    (OverallStatus::PausedForIntervention, 2),
                    sink,
                ),
                true,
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
                let mut r = report_from_plan(repo, p, false, will_push_in_deploy, target);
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
            let zero_cp = CheckpointState {
                run_id: run_id.clone(),
                command: cmd_name.to_string(),
                created_at_epoch_secs: current_epoch_secs(),
                workspace_root: Some(loaded.workspace_root.clone()),
                status: OverallStatus::Blocked,
                resumable: false,
                zero_mutation: true,
                source: source.to_string(),
                target: target.to_string(),
                push_intent: false,
                push_confirmed: false,
                set_upstream: false,
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                merge_strategy: policies.merge_strategy,
                no_worktree_merge: policies.no_worktree_merge,
                rejected_push: policies.rejected_push,
                push_noop: policies.push_noop,
                tier_delay_secs: policies.tier_delay_secs,
                concurrency,
                filter_profile: opts.filter.profile.clone(),
                filter_repos: opts.filter.repos.clone(),
                filter_exclude: opts.filter.exclude.clone(),
                remaining_steps: Vec::new(),
                repos: Vec::new(),
            };
            let _ = save_checkpoint(&loaded.workspace_root, &zero_cp);
            return Ok((
                finish_report(
                    cmd_name,
                    run_id,
                    ws_summary,
                    reports,
                    Vec::new(),
                    (OverallStatus::Blocked, 3),
                    sink,
                ),
                true,
            ));
        }

        let push_intent = opts.push.unwrap_or(cmd_name == "deploy");
        let push_confirmed = matches!(opts.push, Some(true));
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
            checkpoint_repos.push(build_repo_checkpoint(repo, &p, target, will_push_in_deploy));
        }

        let mut cp_state = CheckpointState {
            run_id: run_id.clone(),
            command: cmd_name.to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            workspace_root: Some(loaded.workspace_root.clone()),
            status: OverallStatus::PausedForIntervention,
            resumable: true,
            zero_mutation: false,
            source: source.to_string(),
            target: target.to_string(),
            push_intent,
            push_confirmed,
            set_upstream: false,
            no_fetch: opts.no_fetch,
            missing_branch: opts.missing_branch,
            restore_policy,
            merge_strategy: policies.merge_strategy,
            no_worktree_merge: policies.no_worktree_merge,
            rejected_push: policies.rejected_push,
            push_noop: policies.push_noop,
            tier_delay_secs: policies.tier_delay_secs,
            concurrency,
            filter_profile: opts.filter.profile.clone(),
            filter_repos: opts.filter.repos.clone(),
            filter_exclude: opts.filter.exclude.clone(),
            remaining_steps: remaining_steps.to_vec(),
            repos: checkpoint_repos,
        };

        // Persist resumable checkpoint BEFORE switching any conflicted repo.
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        // Materialize conflict ONLY in conflicted repo(s); leave all others untouched.
        for idx in 0..cp_state.repos.len() {
            if cp_state.repos[idx].planned_action != PlannedRepoAction::MaterializeConflict {
                continue;
            }
            if is_interrupted() {
                break;
            }
            let Some(source_ref) = cp_state.repos[idx]
                .source_oid
                .clone()
                .or_else(|| cp_state.repos[idx].source_ref.clone())
            else {
                continue;
            };
            let git_repo = match GitRepo::open(&cp_state.repos[idx].path, RunnerRef(runner)) {
                Ok(r) => r,
                Err(err) => {
                    cp_state.repos[idx].state = RepoCheckpointState::Failed;
                    cp_state.repos[idx]
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    continue;
                }
            };

            // Re-verify live repository status BEFORE claiming `InProgress` so we never adopt a
            // user's concurrent merge/rebase or dirty worktree as ours.
            let live_status = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
                Ok(st) => st,
                Err(err) => {
                    cp_state.repos[idx].state = RepoCheckpointState::Failed;
                    cp_state.repos[idx]
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    continue;
                }
            };
            let repo_name_for_msg = cp_state.repos[idx].name.clone();
            if let Some(op) = live_status.in_progress {
                cp_state.repos[idx].state = RepoCheckpointState::Failed;
                cp_state.repos[idx].issues.push(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "repository `{repo_name_for_msg}` already has an active Git operation in progress ({op:?}); refusing to materialize conflict over user operation"
                    ),
                ));
                continue;
            }
            if live_status.is_dirty() {
                cp_state.repos[idx].state = RepoCheckpointState::Failed;
                cp_state.repos[idx].issues.push(
                    Issue::error(
                        IssueCode::DirtyWorktreeCannotMaterialize,
                        format!(
                            "cannot materialize conflict in `{repo_name_for_msg}` because working tree is dirty"
                        ),
                    )
                    .with_files(live_status.dirty_files),
                );
                continue;
            }

            if let Some(expected_prev) = cp_state.repos[idx].prev_target_oid.clone()
                && let Ok(local_oid) = git_repo.resolve_commit(&format!("refs/heads/{target}"))
                && local_oid.as_str() != expected_prev.as_str()
            {
                let remote_ref = format!("refs/remotes/{}/{target}", cp_state.repos[idx].remote);
                let is_deferred_ff =
                    git_repo
                        .resolve_commit(&remote_ref)
                        .ok()
                        .is_some_and(|r_oid| {
                            r_oid.as_str() == expected_prev.as_str()
                                && git_repo.is_ancestor(&local_oid, &r_oid).unwrap_or(false)
                        });
                if !is_deferred_ff {
                    cp_state.repos[idx].rollback_target_oid = None;
                    cp_state.repos[idx].state = RepoCheckpointState::Failed;
                    cp_state.repos[idx].issues.push(Issue::error(
                        IssueCode::TargetDivergedFromRemote,
                        format!(
                            "refusing to materialize conflict on `{target}` in `{repo_name_for_msg}`: branch moved to {} since plan ({}); re-run merge to re-plan",
                            local_oid.short(),
                            &expected_prev[..expected_prev.len().min(7)]
                        ),
                    ));
                    continue;
                }
            }

            let mut mutated_before_merge = false;
            let local_before_sync = git_repo
                .resolve_commit(&format!("refs/heads/{target}"))
                .ok();
            match sync_local_target_to_remote_if_needed(
                &git_repo,
                &cp_state.repos[idx].remote,
                target,
                &loaded.workspace_root,
            ) {
                Ok(Some(synced_oid)) => {
                    let synced_str = synced_oid.to_string();
                    if local_before_sync.as_ref() != Some(&synced_oid) {
                        mutated_before_merge = true;
                    }
                    cp_state.repos[idx].prev_target_oid = Some(synced_str);
                }
                Ok(None) => {}
                Err(issue) => {
                    cp_state.repos[idx].state = RepoCheckpointState::Failed;
                    cp_state.repos[idx].issues.push(issue);
                    continue;
                }
            }

            if live_status.branch.as_deref() != Some(target) {
                sink.emit(CoreEvent::RepoProgress {
                    repo: cp_state.repos[idx].name.clone(),
                    phase: format!("switching to {target} to materialize conflict"),
                });
                if let Err(err) = git_repo.switch(target) {
                    cp_state.repos[idx].state = RepoCheckpointState::Failed;
                    if let Some(raw) = raw_from_git_error("switch", &err) {
                        raw_outputs_map.entry(idx).or_default().push(raw);
                    }
                    cp_state.repos[idx]
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    continue;
                }
                cp_state.repos[idx].switched_worktree = true;
                mutated_before_merge = true;
            }

            // Mark `InProgress` and persist ONLY once live preconditions passed and before
            // invoking `git merge` so interruption leaves untouched subsequent repos `NotStarted`.
            cp_state.repos[idx].execution_stage = RepoExecutionStage::InProgress;
            save_checkpoint(&loaded.workspace_root, &cp_state)?;

            sink.emit(CoreEvent::RepoProgress {
                repo: cp_state.repos[idx].name.clone(),
                phase: format!("materializing merge conflict for {source} -> {target}"),
            });

            let merge_msg = format!("Merge branch '{source}' into {target}");
            let repo_cp = &mut cp_state.repos[idx];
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
                    repo_cp.execution_stage = RepoExecutionStage::InProgress;
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.merge_mode = Some(MergeMode::Worktree);
                    repo_cp.conflict_files = files.clone();
                    for f in &files {
                        if !repo_cp.original_conflict_files.contains(f) {
                            repo_cp.original_conflict_files.push(f.clone());
                        }
                    }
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
                        repo_cp.validated_push_oid = Some(new_oid.to_string());
                        repo_cp.rollback_target_oid = Some(new_oid.to_string());
                        repo_cp.merge_parents_count = git_repo
                            .commit_parents(new_oid.as_str())
                            .ok()
                            .map(|p| p.len());
                    }
                    repo_cp.execution_stage = RepoExecutionStage::Completed;
                    repo_cp.merge_mode = Some(MergeMode::Worktree);
                    repo_cp.state = RepoCheckpointState::Merged;
                    repo_cp.conflict_files.clear();
                    repo_cp.issues.clear();
                }
                Err(err) => {
                    let target_unchanged = git_repo
                        .resolve_commit(&format!("refs/heads/{target}"))
                        .ok()
                        .map(|o| o.to_string())
                        == repo_cp.prev_target_oid;
                    if git_repo.detect_in_progress().is_none()
                        && (target_unchanged
                            || (!repo_cp.switched_worktree && !mutated_before_merge))
                    {
                        repo_cp.execution_stage = RepoExecutionStage::NotStarted;
                    }
                    repo_cp.state = RepoCheckpointState::Failed;
                    if let Some(raw) = raw_from_git_error("merge", &err) {
                        raw_outputs_map.entry(idx).or_default().push(raw);
                    }
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }

        restore_switched_worktrees(
            &mut cp_state.repos,
            source,
            loaded.config.policies.restore,
            None,
            runner,
            sink,
        );
        let any_paused_conflict = cp_state
            .repos
            .iter()
            .any(|r| r.state == RepoCheckpointState::PausedConflict);
        let any_failed = cp_state
            .repos
            .iter()
            .any(|r| r.state == RepoCheckpointState::Failed);
        let (final_status, exit_code) = if is_interrupted() {
            (OverallStatus::Failed, 130)
        } else if !any_paused_conflict && any_failed {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::PausedForIntervention, 2)
        };
        cp_state.status = final_status;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: cmd_name.to_string(),
            run_id: run_id.clone(),
            status: final_status,
            exit_code,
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
        return Ok((report, true));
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
        checkpoint_repos.push(build_repo_checkpoint(repo, &p, target, will_push_in_deploy));
    }

    // Fast-forward local target branches on Skipped repos (when behind remote) now that Step 4
    // passed, and immediately settle Skipped rows on the TTY Top Board.
    for (idx, repo_cp) in checkpoint_repos.iter_mut().enumerate() {
        if repo_cp.state != RepoCheckpointState::Skipped {
            continue;
        }
        if repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner))
            && let Ok(Some(synced_oid)) = sync_local_target_to_remote_if_needed(
                &git_repo,
                &repo_cp.remote,
                target,
                &loaded.workspace_root,
            )
        {
            repo_cp.prev_target_oid = Some(synced_oid.to_string());
        }
        let mut board_rep = RepoReport::new(
            repo_cp.name.clone(),
            repo_cp.path.clone(),
            repo_cp.push_tier,
            RepoAction::Skipped,
        );
        board_rep.before = before_snaps.get(idx).cloned();
        board_rep.after = board_rep.before.clone();
        board_rep.push_status = repo_cp.push_status;
        board_rep.issues = repo_cp.issues.clone();
        board_rep.detail = if repo_cp.push_status == PushStatus::SkippedNoRemote {
            Some(format!("skipped (no remote `{}`)", repo_cp.remote))
        } else {
            repo_cp.skip_reason.map(|r| format!("skipped ({r:?})"))
        };
        sink.emit(CoreEvent::RepoBoardUpdated(Box::new(board_rep)));
    }

    let initial_push_intent = opts.push.unwrap_or(cmd_name == "deploy");
    let initial_push_confirmed = matches!(opts.push, Some(true));

    let mut cp_state = CheckpointState {
        run_id: run_id.clone(),
        command: cmd_name.to_string(),
        created_at_epoch_secs: current_epoch_secs(),
        workspace_root: Some(loaded.workspace_root.clone()),
        status: OverallStatus::Planned,
        resumable: false,
        zero_mutation: false,
        source: source.to_string(),
        target: target.to_string(),
        push_intent: initial_push_intent,
        push_confirmed: initial_push_confirmed,
        set_upstream: false,
        no_fetch: opts.no_fetch,
        missing_branch: opts.missing_branch,
        restore_policy,
        merge_strategy: policies.merge_strategy,
        no_worktree_merge: policies.no_worktree_merge,
        rejected_push: policies.rejected_push,
        push_noop: policies.push_noop,
        tier_delay_secs: policies.tier_delay_secs,
        concurrency,
        filter_profile: opts.filter.profile.clone(),
        filter_repos: opts.filter.repos.clone(),
        filter_exclude: opts.filter.exclude.clone(),
        remaining_steps: remaining_steps.to_vec(),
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

    let hit_merge_conflict = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict);
    let mut hit_merge_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed);

    if is_interrupted() {
        restore_switched_worktrees(
            &mut cp_state.repos,
            source,
            restore_policy,
            None,
            runner,
            sink,
        );
        cp_state.resumable = true;
        cp_state.status = OverallStatus::Failed;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;
        // Checkpoint is resumable (`mgit push` would fail with `RunPaused`), so suppress push hint.
        ws_summary.push_hint_repos = Some(Vec::new());
        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: cmd_name.to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::Failed,
            exit_code: 130,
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
        return Ok((report, true));
    }

    if hit_merge_conflict {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: cmd_name.to_string(),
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
        return Ok((report, true));
    }

    // Verify merge commit invariants BEFORE previewing or pushing to remotes.
    if !hit_merge_failure {
        verify_pre_push_merge_invariants(&mut cp_state, None, runner);
        hit_merge_failure = cp_state
            .repos
            .iter()
            .any(|c| c.state == RepoCheckpointState::Failed);
    }

    // Persist post-merge checkpoint before deciding push.
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Push-eligible repos: newly merged in this run OR previously merged locally (`AlreadyMerged`)
    // whose local `target` is still strictly ahead of `<remote>/<target>`.
    let eligible_for_push: Vec<usize> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.state == RepoCheckpointState::Merged
                || (c.state == RepoCheckpointState::Skipped
                    && c.skip_reason == Some(IssueCode::AlreadyMerged)
                    && c.ahead_of_remote)
        })
        .map(|(i, _)| i)
        .collect();

    let mut stop_flow = false;
    let mut interrupted_at_confirm = false;
    let (should_push, require_remote) = match opts.push {
        Some(false) => (false, false),
        Some(true) => (true, true),
        None => {
            if eligible_for_push.is_empty() || hit_merge_failure {
                (false, false)
            } else if opts.yes || opts.non_interactive {
                (true, false)
            } else {
                let preview_reports = snapshot_reports_from_checkpoint(
                    &cp_state,
                    &loaded.workspace_root,
                    &before_snaps,
                    &compare_map,
                    &raw_outputs_map,
                    runner,
                    sink,
                    false,
                );
                sink.emit(CoreEvent::PrePushPreview(preview_reports));
                let push_total = eligible_for_push.len();
                let push_names: Vec<&str> = eligible_for_push
                    .iter()
                    .map(|&i| cp_state.repos[i].name.as_str())
                    .collect();
                let prompt = if push_total <= 4 {
                    format!("Push `{target}` in {}?", push_names.join(", "))
                } else {
                    format!("Push `{target}` in {push_total} repos?")
                };
                let confirmed = match interaction.confirm(&prompt, true) {
                    Ok(true) => true,
                    Ok(false) => {
                        stop_flow = true;
                        false
                    }
                    Err(InteractionError::Cancelled) => {
                        stop_flow = true;
                        sink.emit(CoreEvent::Warning(
                            "push confirmation cancelled; keeping local merges and restoring worktrees"
                                .to_string(),
                        ));
                        false
                    }
                    Err(InteractionError::Interrupted) => {
                        stop_flow = true;
                        interrupted_at_confirm = true;
                        false
                    }
                    Err(err) => return Err(CoreError::Interaction(err)),
                };
                cp_state.push_intent = confirmed;
                cp_state.push_confirmed = confirmed;
                if confirmed {
                    for &i in &eligible_for_push {
                        cp_state.repos[i].confirmed_push_oid =
                            cp_state.repos[i].new_target_oid.clone();
                        cp_state.repos[i].push_declined = false;
                    }
                } else {
                    for &i in &eligible_for_push {
                        cp_state.repos[i].push_declined = true;
                    }
                }
                save_checkpoint(&loaded.workspace_root, &cp_state)?;
                (confirmed, false)
            }
        }
    };

    if should_push {
        for &i in &eligible_for_push {
            if cp_state.repos[i].confirmed_push_oid.is_none() {
                cp_state.repos[i].confirmed_push_oid = cp_state.repos[i].new_target_oid.clone();
            }
        }
    }

    // Step 6: Ordered Tier Push (newly merged + previously merged locally ahead of remote).
    let mut paused_on_push_rebase = false;
    let mut interrupted_on_push = false;
    if should_push && !hit_merge_failure && !eligible_for_push.is_empty() {
        let target_branches = vec![target.to_string(); cp_state.repos.len()];
        let push_outcome = execute_tiered_push(
            &mut cp_state.repos,
            &target_branches,
            &eligible_for_push,
            &loaded.workspace_root,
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
        interrupted_on_push = push_outcome.interrupted;
    }

    if paused_on_push_rebase {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &compare_map,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: cmd_name.to_string(),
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
    if !interrupted_at_confirm && !interrupted_on_push && !is_interrupted() {
        verify_merge_invariants(&mut cp_state, None, runner);
    }

    let was_interrupted = interrupted_at_confirm || interrupted_on_push || is_interrupted();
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

    let unpushed_hint_repos: Vec<String> = cp_state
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
    ws_summary.push_hint_repos = compute_push_hint_repos(loaded, &ws_summary, &unpushed_hint_repos);

    let reports = build_reports_from_checkpoint(
        &cp_state,
        &loaded.workspace_root,
        &before_snaps,
        &compare_map,
        &raw_outputs_map,
        runner,
        sink,
    );
    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: cmd_name.to_string(),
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
    Ok((report, stop_flow || was_interrupted))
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
    dry_run_odb: Option<&DryRunOdb>,
    virtual_branches: Option<&HashMap<String, Oid>>,
    virtual_head_branch: Option<&str>,
    runner: &R,
    sink: &dyn EventSink,
) -> PlannedRepo {
    let mut raw_outputs = Vec::new();
    let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
        Ok(r) => r,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("open", &err) {
                raw_outputs.push(raw);
            }
            return PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            );
        }
    };

    // Step 2: Fetch & read-only source/target planning (never mutate local refs before Step 4 gate!).
    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo.remote))
        .unwrap_or(false);

    let mut live_remote_heads: Option<BTreeMap<String, Oid>> = None;
    if !opts.no_fetch && has_remote {
        if opts.dry_run {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: format!("querying {}", repo.remote),
            });
            match git_repo.ls_remote_heads(&repo.remote) {
                Ok(heads) => live_remote_heads = Some(heads),
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("ls-remote", &err) {
                        raw_outputs.push(raw);
                    }
                    return PlannedRepo::minimal(
                        Some(before_snap.clone()),
                        repo.remote.clone(),
                        PlanAction::Fail {
                            issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                        },
                        raw_outputs,
                    );
                }
            }
        } else {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: format!("fetching {}", repo.remote),
            });
            match git_repo.fetch_remote(&repo.remote, true) {
                Ok(out) => raw_outputs.push(raw_from_git_output("fetch", &out)),
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("fetch", &err) {
                        raw_outputs.push(raw);
                    }
                    return PlannedRepo::minimal(
                        Some(before_snap.clone()),
                        repo.remote.clone(),
                        PlanAction::Fail {
                            issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                        },
                        raw_outputs,
                    );
                }
            }
        }
    }

    // Resolve `source_ref` BEFORE blocking on missing target when `missing_policy == Skip`:
    // if a repo does not have the source branch at all and policy is `skip`, skip cleanly.
    // If local `source` diverged from `<remote>/<source>`, block immediately so colleagues'
    // remote commits on `source` are never silently dropped!
    let resolved_source = match resolve_source_ref(
        &git_repo,
        &repo.config.name,
        source,
        &repo.remote,
        has_remote,
        live_remote_heads.as_ref(),
        dry_run_odb,
        virtual_branches,
        virtual_head_branch,
        &mut raw_outputs,
    ) {
        Ok(res) => res,
        Err(plan) => {
            return PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                plan,
                raw_outputs,
            );
        }
    };
    if resolved_source.is_none() && missing_policy == MissingBranchPolicy::Skip {
        let mut p = PlannedRepo::minimal(
            Some(before_snap.clone()),
            repo.remote.clone(),
            PlanAction::Skip {
                reason: IssueCode::MissingSourceBranch,
                issue: Issue::info(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{source}` not found in `{}`",
                        repo.config.name
                    ),
                ),
            },
            raw_outputs,
        );
        p.has_remote = has_remote;
        return p;
    }

    // Block before any mutation if `target` is currently checked out in another linked worktree.
    match git_repo.other_worktree_for_branch(target) {
        Ok(Some(other_wt)) => {
            let mut p = PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::ActiveOperationInProgress,
                        format!(
                            "target branch `{target}` in `{}` is currently checked out in linked worktree `{}`",
                            repo.config.name,
                            other_wt.display()
                        ),
                    ),
                },
                raw_outputs,
            );
            p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
            p.source_oid = resolved_source.as_ref().map(|(_, o)| o.to_string());
            return p;
        }
        Ok(None) => {}
        Err(err) => {
            if let Some(raw) = raw_from_git_error("worktree", &err) {
                raw_outputs.push(raw);
            }
            return PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            );
        }
    }

    let local_target_ref = format!("refs/heads/{target}");
    let remote_target_ref = format!("refs/remotes/{}/{target}", repo.remote);
    let local_target_oid = git_repo.resolve_commit(&local_target_ref).ok();
    let (remote_target_oid_val, remote_target_ref_for_git) =
        if let Some(heads) = live_remote_heads.as_ref() {
            let r_oid = heads.get(target).cloned();
            if let Some(ref oid) = r_oid
                && !git_repo.commit_exists_with_odb(oid, dry_run_odb)
                && let Some(odb) = dry_run_odb
            {
                match git_repo.fetch_branch_into_dry_run_odb(&repo.remote, target, odb) {
                    Ok(out) => raw_outputs.push(raw_from_git_output("fetch-dry-run", &out)),
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("fetch-dry-run", &err) {
                            raw_outputs.push(raw);
                        }
                        return PlannedRepo::minimal(
                            Some(before_snap.clone()),
                            repo.remote.clone(),
                            PlanAction::Fail {
                                issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                            },
                            raw_outputs,
                        );
                    }
                }
            }
            let ref_spec = r_oid.as_ref().map(ToString::to_string).unwrap_or_default();
            (r_oid, ref_spec)
        } else if has_remote {
            (
                git_repo.resolve_commit(&remote_target_ref).ok(),
                remote_target_ref.clone(),
            )
        } else {
            (None, remote_target_ref.clone())
        };

    let mut ahead_commits = 0usize;
    let mut ahead_diff_stat = None;
    let mut ahead_changed_files = Vec::new();
    let mut remote_target_oid_str: Option<String> = None;

    let (effective_target_ref, prev_target_oid, ahead_of_remote) = if let Some(virt_oid) =
        virtual_branches.and_then(|vb| vb.get(target))
    {
        if let Some(r_oid) = &remote_target_oid_val {
            remote_target_oid_str = Some(r_oid.to_string());
        }
        (virt_oid.to_string(), Some(virt_oid.to_string()), has_remote)
    } else {
        match (local_target_oid, remote_target_oid_val) {
            (None, Some(r_oid)) => {
                // Defer creating local `refs/heads/<target>` until after Step 4 workspace pre-flight passes.
                (
                    remote_target_ref_for_git.clone(),
                    Some(r_oid.to_string()),
                    false,
                )
            }
            (None, None) => {
                let mut p = PlannedRepo::minimal(
                    Some(before_snap.clone()),
                    repo.remote.clone(),
                    PlanAction::Block {
                        issue: Issue::error(
                            IssueCode::CommandFailed,
                            format!(
                                "target branch `{target}` does not exist locally or on `{}` in `{}`",
                                repo.remote, repo.config.name
                            ),
                        ),
                    },
                    raw_outputs,
                );
                p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
                p.source_oid = resolved_source.as_ref().map(|(_, o)| o.to_string());
                return p;
            }
            (Some(l_oid), None) => {
                if has_remote {
                    let stats = if let Some(heads) = live_remote_heads.as_ref() {
                        let known_remote_oids: Vec<Oid> = heads
                            .values()
                            .filter(|oid| git_repo.commit_exists_with_odb(oid, dry_run_odb))
                            .cloned()
                            .collect();
                        git_repo.unpushed_ahead_stats_against_oids(
                            &l_oid,
                            &known_remote_oids,
                            dry_run_odb,
                        )
                    } else {
                        git_repo.unpushed_remote_ahead_stats(&repo.remote, &l_oid)
                    };
                    match stats {
                        Ok((commits, stat, files)) => {
                            ahead_commits = commits.max(1);
                            ahead_diff_stat = Some(stat);
                            ahead_changed_files = files;
                        }
                        Err(_) => {
                            ahead_commits = 1;
                        }
                    }
                }
                (
                    local_target_ref.clone(),
                    Some(l_oid.to_string()),
                    has_remote,
                )
            }
            (Some(l_oid), Some(r_oid)) => {
                match git_repo.compare_refs_with_odb(
                    &remote_target_ref_for_git,
                    &local_target_ref,
                    dry_run_odb,
                ) {
                    Ok(RefRelation::Same { .. }) => {
                        (local_target_ref.clone(), Some(l_oid.to_string()), false)
                    }
                    Ok(RefRelation::AlreadyMerged { .. }) => {
                        // Local target is strictly ahead of remote target (e.g. merged locally
                        // earlier but not yet pushed).
                        remote_target_oid_str = Some(r_oid.to_string());
                        ahead_commits = git_repo
                            .rev_list_count_between(r_oid.as_str(), l_oid.as_str())
                            .unwrap_or(1)
                            .max(1);
                        if let Ok((st, files)) = git_repo.diff_numstat_between(&r_oid, &l_oid) {
                            ahead_diff_stat = Some(st);
                            ahead_changed_files = files;
                        }
                        (local_target_ref.clone(), Some(l_oid.to_string()), true)
                    }
                    Ok(RefRelation::FastForwardable { .. }) => {
                        if before_snap
                            .branch
                            .as_deref()
                            .is_some_and(|b| b == target || b.eq_ignore_ascii_case(target))
                            && before_snap.dirty
                        {
                            let mut p = PlannedRepo::minimal(
                                    Some(before_snap.clone()),
                                    repo.remote.clone(),
                                    PlanAction::Block {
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
                                );
                            p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
                            p.source_oid = resolved_source.as_ref().map(|(_, o)| o.to_string());
                            p.prev_target_oid = Some(l_oid.to_string());
                            return p;
                        }
                        // Plan against remote target OID without mutating local refs before Step 4 gate.
                        (
                            remote_target_ref_for_git.clone(),
                            Some(r_oid.to_string()),
                            false,
                        )
                    }
                    Ok(RefRelation::Diverged { .. } | RefRelation::Unrelated { .. }) => {
                        let mut p = PlannedRepo::minimal(
                            Some(before_snap.clone()),
                            repo.remote.clone(),
                            PlanAction::Block {
                                issue: Issue::error(
                                    IssueCode::TargetDivergedFromRemote,
                                    format!(
                                        "local `{target}` in `{}` diverged from `{}/{target}`",
                                        repo.config.name, repo.remote
                                    ),
                                ),
                            },
                            raw_outputs,
                        );
                        p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
                        p.source_oid = resolved_source.as_ref().map(|(_, o)| o.to_string());
                        p.prev_target_oid = Some(l_oid.to_string());
                        return p;
                    }
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("compare-refs", &err) {
                            raw_outputs.push(raw);
                        }
                        let mut p = PlannedRepo::minimal(
                            Some(before_snap.clone()),
                            repo.remote.clone(),
                            PlanAction::Fail {
                                issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                            },
                            raw_outputs,
                        );
                        p.prev_target_oid = Some(l_oid.to_string());
                        return p;
                    }
                }
            }
        }
    };

    let Some((source_ref, source_oid_val)) = resolved_source else {
        return PlannedRepo {
            before: Some(before_snap.clone()),
            remote: repo.remote.clone(),
            has_remote,
            source_ref: None,
            source_oid: None,
            ahead_of_remote,
            remote_target_oid: remote_target_oid_str,
            ahead_commits,
            ahead_diff_stat,
            ahead_changed_files,
            prev_target_oid,
            compare: None,
            plan: PlanAction::Block {
                issue: Issue::error(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{source}` not found in `{}`",
                        repo.config.name
                    ),
                ),
            },
            raw_outputs,
        };
    };
    let source_oid = Some(source_oid_val.to_string());

    // Step 3: Read-only graph relation and merge-tree preview.
    sink.emit(CoreEvent::RepoProgress {
        repo: repo.config.name.clone(),
        phase: format!("previewing {source} -> {target}"),
    });

    let relation =
        match git_repo.compare_refs_with_odb(&source_ref, &effective_target_ref, dry_run_odb) {
            Ok(rel) => rel,
            Err(err) => {
                if let Some(raw) = raw_from_git_error("compare-refs", &err) {
                    raw_outputs.push(raw);
                }
                return PlannedRepo {
                    before: Some(before_snap.clone()),
                    remote: repo.remote.clone(),
                    has_remote,
                    source_ref: Some(source_ref),
                    source_oid,
                    ahead_of_remote,
                    remote_target_oid: remote_target_oid_str,
                    ahead_commits,
                    ahead_diff_stat,
                    ahead_changed_files,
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
                has_remote,
                source_ref: Some(source_ref),
                source_oid,
                ahead_of_remote,
                remote_target_oid: remote_target_oid_str,
                ahead_commits,
                ahead_diff_stat,
                ahead_changed_files,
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
                has_remote,
                source_ref: Some(source_ref),
                source_oid,
                ahead_of_remote,
                remote_target_oid: remote_target_oid_str,
                ahead_commits,
                ahead_diff_stat,
                ahead_changed_files,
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
                has_remote,
                source_ref: Some(source_ref),
                source_oid,
                ahead_of_remote,
                remote_target_oid: remote_target_oid_str,
                ahead_commits,
                ahead_diff_stat,
                ahead_changed_files,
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

    let preview =
        match git_repo.preview_merge_with_odb(&effective_target_ref, &source_ref, dry_run_odb) {
            Ok(p) => p,
            Err(err) => {
                if let Some(raw) = raw_from_git_error("preview-merge", &err) {
                    raw_outputs.push(raw);
                }
                return PlannedRepo {
                    before: Some(before_snap.clone()),
                    remote: repo.remote.clone(),
                    has_remote,
                    source_ref: Some(source_ref),
                    source_oid,
                    ahead_of_remote,
                    remote_target_oid: remote_target_oid_str,
                    ahead_commits,
                    ahead_diff_stat,
                    ahead_changed_files,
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
                virtual_head_branch,
                target,
                dirty_policy,
                merge_strategy,
                no_worktree_merge,
            ),
        },
        MergePreview::Clean { .. } => select_merge_track(
            repo,
            before_snap,
            virtual_head_branch,
            target,
            dirty_policy,
            merge_strategy,
            no_worktree_merge,
        ),
    };

    PlannedRepo {
        before: Some(before_snap.clone()),
        remote: repo.remote.clone(),
        has_remote,
        source_ref: Some(source_ref),
        source_oid,
        ahead_of_remote,
        remote_target_oid: remote_target_oid_str,
        ahead_commits,
        ahead_diff_stat,
        ahead_changed_files,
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
    effective_head_branch: Option<&str>,
    target: &str,
    dirty_policy: DirtyWorktreePolicy,
    merge_strategy: MergeStrategy,
    no_worktree_merge: bool,
) -> PlanAction {
    let head_branch = effective_head_branch.or(before_snap.branch.as_deref());
    let target_is_checked_out =
        head_branch.is_some_and(|b| b == target || b.eq_ignore_ascii_case(target));
    if no_worktree_merge && !target_is_checked_out && merge_strategy == MergeStrategy::NoFf {
        PlanAction::MergeNoWorktree
    } else if before_snap.dirty {
        let msg = if dirty_policy == DirtyWorktreePolicy::Stash {
            format!(
                "working tree in `{}` is dirty (`dirty_worktree = \"stash\"` is not supported; commit or stash changes manually before worktree merge onto `{target}`)",
                repo.config.name
            )
        } else {
            format!(
                "working tree in `{}` is dirty; cannot perform worktree merge onto `{target}`",
                repo.config.name
            )
        };
        PlanAction::Block {
            issue: Issue::error(IssueCode::DirtyWorktree, msg)
                .with_files(before_snap.dirty_files.clone()),
        }
    } else {
        PlanAction::MergeWorktree
    }
}

/// Resolves `source` to `(ref_name, commit_oid)`:
/// - `"HEAD"` follows the repo's symbolic checked-out branch in `virtual_branches` during
///   multi-step `--dry-run`, falling back to local `HEAD` (never `refs/remotes/<remote>/HEAD`).
/// - When both local `refs/heads/<source>` and `refs/remotes/<remote>/<source>` exist, if remote
///   is strictly ahead of local (`FastForwardable`), prefers `refs/remotes/<remote>/<source>` so
///   deploying `master -> prod` from a feature branch never merges a stale local `master`.
#[allow(clippy::too_many_arguments)]
fn resolve_source_ref<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_name: &str,
    source: &str,
    remote: &str,
    has_remote: bool,
    live_remote_heads: Option<&BTreeMap<String, Oid>>,
    dry_run_odb: Option<&DryRunOdb>,
    virtual_branches: Option<&HashMap<String, Oid>>,
    virtual_head_branch: Option<&str>,
    raw_outputs: &mut Vec<RawCommandOutput>,
) -> Result<Option<(String, Oid)>, PlanAction> {
    if let Some(virt_oid) = virtual_branches.and_then(|vb| vb.get(source)) {
        return Ok(Some((virt_oid.to_string(), virt_oid.clone())));
    }
    if source == "HEAD" {
        if let Some(head_branch) = virtual_head_branch {
            if let Some(virt_oid) = virtual_branches.and_then(|vb| vb.get(head_branch)) {
                return Ok(Some((virt_oid.to_string(), virt_oid.clone())));
            }
            let head_ref = format!("refs/heads/{head_branch}");
            if let Ok(oid) = git_repo.resolve_commit(&head_ref) {
                return Ok(Some((head_ref, oid)));
            }
        }
        return Ok(git_repo
            .resolve_commit("HEAD")
            .ok()
            .map(|oid| ("HEAD".to_string(), oid)));
    }

    let local = format!("refs/heads/{source}");
    let local_oid = git_repo.resolve_commit(&local).ok();
    let remote_ref = format!("refs/remotes/{remote}/{source}");
    let (remote_oid, remote_ref_for_git) = if let Some(heads) = live_remote_heads {
        let r_oid = heads.get(source).cloned();
        if let Some(ref oid) = r_oid
            && !git_repo.commit_exists_with_odb(oid, dry_run_odb)
            && let Some(odb) = dry_run_odb
        {
            match git_repo.fetch_branch_into_dry_run_odb(remote, source, odb) {
                Ok(out) => raw_outputs.push(raw_from_git_output("fetch-dry-run", &out)),
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("fetch-dry-run", &err) {
                        raw_outputs.push(raw);
                    }
                    return Err(PlanAction::Fail {
                        issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                    });
                }
            }
        }
        let ref_spec = r_oid.as_ref().map(ToString::to_string).unwrap_or_default();
        (r_oid, ref_spec)
    } else if has_remote {
        (git_repo.resolve_commit(&remote_ref).ok(), remote_ref)
    } else {
        (None, remote_ref)
    };

    match (local_oid, remote_oid) {
        (Some(l_oid), Some(r_oid)) => {
            if l_oid == r_oid {
                return Ok(Some((local, l_oid)));
            }
            match git_repo.compare_refs_with_odb(&remote_ref_for_git, &local, dry_run_odb) {
                Ok(RefRelation::FastForwardable { .. }) => Ok(Some((remote_ref_for_git, r_oid))),
                Ok(RefRelation::AlreadyMerged { .. } | RefRelation::Same { .. }) => {
                    Ok(Some((local, l_oid)))
                }
                Ok(RefRelation::Diverged { ahead, behind, .. }) => Err(PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::TargetDivergedFromRemote,
                        format!(
                            "source branch `{source}` in `{repo_name}` diverged from `{remote}/{source}` ({behind} local, {ahead} remote); sync `{source}` before merging"
                        ),
                    ),
                }),
                Ok(RefRelation::Unrelated { .. }) => Err(PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::UnrelatedHistories,
                        format!(
                            "source branch `{source}` in `{repo_name}` has unrelated history with `{remote}/{source}`"
                        ),
                    ),
                }),
                Err(err) => Err(PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "failed to compare local `{source}` with `{remote}/{source}` in `{repo_name}`: {err}"
                        ),
                    ),
                }),
            }
        }
        (Some(l_oid), None) => Ok(Some((local, l_oid))),
        (None, Some(r_oid)) => Ok(Some((remote_ref_for_git, r_oid))),
        (None, None) => Ok(git_repo
            .resolve_commit(source)
            .ok()
            .map(|oid| (source.to_string(), oid))),
    }
}

fn build_repo_checkpoint(
    repo: &SelectedRepo,
    p: &PlannedRepo,
    target: &str,
    will_push_in_deploy: bool,
) -> RepoCheckpoint {
    let (initial_branch, initial_oid, initial_dirty) = match &p.before {
        Some(snap) => (snap.branch.clone(), snap.oid.clone(), snap.dirty),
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
        remote_target_oid: p.remote_target_oid.clone(),
        ahead_commits: p.ahead_commits,
        initial_branch,
        initial_oid,
        initial_dirty,
        prev_target_oid: p.prev_target_oid.clone(),
        new_target_oid: if is_ahead_skip {
            p.prev_target_oid.clone()
        } else {
            None
        },
        validated_push_oid: None,
        rollback_target_oid: None,
        confirmed_push_oid: None,
        push_declined: false,
        merge_mode,
        planned_action,
        state,
        execution_stage: RepoExecutionStage::NotStarted,
        switched_worktree: false,
        push_status,
        rebased_on_push_retry: false,
        paused_in_rebase: false,
        rebase_onto_oid: None,
        merge_parents_count: None,
        diff_stat: if is_ahead_skip {
            p.ahead_diff_stat
        } else {
            None
        },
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

fn preview_report_from_plan(repo: &SelectedRepo, p: &PlannedRepo) -> RepoReport {
    let mut r = RepoReport::new(
        repo.config.name.clone(),
        repo.abs_path.clone(),
        repo.effective_push_tier,
        RepoAction::Skipped,
    );
    r.before = p.before.clone();
    r.after = p.before.clone();
    r.prev_target_oid = p.prev_target_oid.clone();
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

fn report_from_plan(
    repo: &SelectedRepo,
    p: PlannedRepo,
    dry_run: bool,
    will_push_in_deploy: bool,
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
    r.prev_target_oid = p.prev_target_oid.clone();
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
                r.detail = Some("not started".to_string());
            }
        }
        PlanAction::MergeWorktree => {
            r.merge_mode = Some(MergeMode::Worktree);
            if dry_run {
                r.action = RepoAction::Planned;
                r.detail = Some("would merge (worktree)".to_string());
            } else {
                r.action = RepoAction::Skipped;
                r.detail = Some("not started".to_string());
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
            if dry_run
                && will_push_in_deploy
                && reason == IssueCode::AlreadyMerged
                && p.ahead_of_remote
            {
                let n = p.ahead_commits.max(1);
                let noun = if n == 1 { "commit" } else { "commits" };
                r.action = RepoAction::Planned;
                r.push_status = PushStatus::NotRequested;
                r.prev_target_oid = p.remote_target_oid;
                r.new_target_oid = p.prev_target_oid;
                r.diff_stat = p.ahead_diff_stat;
                r.changed_files = p.ahead_changed_files;
                r.detail = Some(format!("would push {n} {noun} to `{target}`"));
            } else {
                r.action = RepoAction::Skipped;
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

/// Initializes or fast-forwards local `refs/heads/<target>` to `refs/remotes/<remote>/<target>`
/// ONLY once the workspace pre-flight gate has passed and mutation is authorized.
fn sync_local_target_to_remote_if_needed<R: GitRunner>(
    git_repo: &GitRepo<R>,
    remote: &str,
    target: &str,
    workspace_root: &Path,
) -> Result<Option<Oid>, Issue> {
    let local_ref = format!("refs/heads/{target}");
    let remote_ref = format!("refs/remotes/{remote}/{target}");
    let local_oid = git_repo.resolve_commit(&local_ref).ok();
    let remote_oid = git_repo.resolve_commit(&remote_ref).ok();

    match (local_oid, remote_oid) {
        (None, Some(r_oid)) => {
            let msg = format!("mgit: init {target} from {remote}/{target}");
            git_repo
                .update_branch_ref(target, &r_oid, None, &msg)
                .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
            Ok(Some(r_oid))
        }
        (Some(l_oid), Some(r_oid)) if l_oid != r_oid => {
            match git_repo.is_ancestor(&l_oid, &r_oid) {
                Ok(true) => {
                    let cur_branch = git_repo
                        .symbolic_head_branch()
                        .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
                    if cur_branch.as_deref() == Some(target) {
                        let st =
                            repo_status_clean_mgit(git_repo, workspace_root).map_err(|err| {
                                Issue::error(IssueCode::CommandFailed, err.to_string())
                            })?;
                        if st.is_dirty() {
                            return Err(Issue::error(
                                IssueCode::DirtyWorktree,
                                format!(
                                    "cannot fast-forward checked-out `{target}` because working tree is dirty"
                                ),
                            )
                            .with_files(st.dirty_files));
                        }
                    }
                    git_repo
                        .fast_forward_local_branch(target, &r_oid, cur_branch.as_deref())
                        .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
                    Ok(Some(r_oid))
                }
                Ok(false) => Ok(Some(l_oid)),
                Err(err) => Err(Issue::error(IssueCode::CommandFailed, err.to_string())),
            }
        }
        (Some(l_oid), _) => Ok(Some(l_oid)),
        (None, None) => Err(Issue::error(
            IssueCode::CommandFailed,
            format!("target branch `{target}` does not exist locally or on `{remote}`"),
        )),
    }
}

/// Executes a single planned merge (`MergeNoWorktree` or `MergeWorktree`) for a `RepoCheckpoint`.
/// Shared between `ops/merge.rs` (Step 5) and `ops/resume.rs` (Phase 2).
pub(crate) fn execute_repo_merge<R: GitRunner + ?Sized>(
    mut repo_cp: RepoCheckpoint,
    source: &str,
    target: &str,
    merge_strategy: MergeStrategy,
    workspace_root: &Path,
    runner: &R,
    sink: &dyn EventSink,
) -> (RepoCheckpoint, Vec<RawCommandOutput>) {
    let mut raws = Vec::new();
    let Some(source_ref) = repo_cp
        .source_oid
        .clone()
        .or_else(|| repo_cp.source_ref.clone())
    else {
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

    // Inspect live repository state BEFORE touching `execution_stage` or syncing refs so an
    // untouched `Pending` repository with a user-initiated merge/rebase or manual target-branch
    // commit is never claimed as `InProgress` by this run.
    let live_status = match repo_status_clean_mgit(&git_repo, workspace_root) {
        Ok(st) => st,
        Err(err) => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return (repo_cp, raws);
        }
    };
    if let Some(op) = live_status.in_progress {
        repo_cp.state = RepoCheckpointState::Failed;
        repo_cp.issues.push(Issue::error(
            IssueCode::ActiveOperationInProgress,
            format!(
                "repository `{}` already has an active Git operation in progress ({op:?}); refusing to start merge over user operation",
                repo_cp.name
            ),
        ));
        return (repo_cp, raws);
    }

    if repo_cp.planned_action == PlannedRepoAction::MaterializeConflict && live_status.is_dirty() {
        repo_cp.state = RepoCheckpointState::Failed;
        repo_cp.issues.push(
            Issue::error(
                IssueCode::DirtyWorktreeCannotMaterialize,
                format!(
                    "cannot materialize conflict in `{}` because working tree is dirty",
                    repo_cp.name
                ),
            )
            .with_files(live_status.dirty_files),
        );
        return (repo_cp, raws);
    }

    if matches!(
        repo_cp.planned_action,
        PlannedRepoAction::MergeNoWorktree
            | PlannedRepoAction::MergeWorktree
            | PlannedRepoAction::MaterializeConflict
    ) {
        if repo_cp.execution_stage == RepoExecutionStage::NotStarted
            && let Some(expected_prev) = repo_cp.prev_target_oid.as_deref()
            && let Ok(local_oid) = git_repo.resolve_commit(&format!("refs/heads/{target}"))
            && local_oid.as_str() != expected_prev
        {
            let remote_ref = format!("refs/remotes/{}/{target}", repo_cp.remote);
            let is_deferred_ff = git_repo
                .resolve_commit(&remote_ref)
                .ok()
                .is_some_and(|r_oid| {
                    r_oid.as_str() == expected_prev
                        && git_repo.is_ancestor(&local_oid, &r_oid).unwrap_or(false)
                });
            if !is_deferred_ff {
                repo_cp.rollback_target_oid = None;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::TargetDivergedFromRemote,
                    format!(
                        "refusing to merge into `{target}` in `{}`: branch moved to {} since plan ({}); re-run merge to re-plan",
                        repo_cp.name,
                        local_oid.short(),
                        &expected_prev[..expected_prev.len().min(7)]
                    ),
                ));
                return (repo_cp, raws);
            }
        }

        match sync_local_target_to_remote_if_needed(
            &git_repo,
            &repo_cp.remote,
            target,
            workspace_root,
        ) {
            Ok(Some(synced_oid)) => {
                repo_cp.prev_target_oid = Some(synced_oid.to_string());
            }
            Ok(None) => {}
            Err(issue) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(issue);
                return (repo_cp, raws);
            }
        }
    }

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
                    repo_cp.execution_stage = RepoExecutionStage::Completed;
                    repo_cp.merge_mode = Some(MergeMode::NoWorktree);
                    repo_cp.prev_target_oid = Some(outcome.prev_target_oid.to_string());
                    repo_cp.new_target_oid = Some(outcome.new_target_oid.to_string());
                    repo_cp.validated_push_oid = Some(outcome.new_target_oid.to_string());
                    repo_cp.rollback_target_oid = Some(outcome.new_target_oid.to_string());
                    repo_cp.merge_parents_count = Some(outcome.parents.len());
                    repo_cp.diff_stat = Some(outcome.diff_stat);
                    repo_cp.changed_files = outcome.changed_files;
                    repo_cp.state = RepoCheckpointState::Merged;
                }
                Err(GitError::MergeConflict { files, .. }) => {
                    repo_cp.execution_stage = RepoExecutionStage::InProgress;
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.conflict_files = files.clone();
                    for f in &files {
                        if !repo_cp.original_conflict_files.contains(f) {
                            repo_cp.original_conflict_files.push(f.clone());
                        }
                    }
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::MergeConflict,
                            format!("merge conflict in `{}`", repo_cp.name),
                        )
                        .with_files(files),
                    );
                }
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("merge", &err) {
                        raws.push(raw);
                    }
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }
        PlannedRepoAction::MergeWorktree | PlannedRepoAction::MaterializeConflict => {
            let prior_stage = repo_cp.execution_stage;
            let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
            if cur_branch.as_deref() != Some(target) {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: format!("switching to {target}"),
                });
                if let Err(err) = git_repo.switch(target) {
                    repo_cp.execution_stage = prior_stage;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return (repo_cp, raws);
                }
                repo_cp.switched_worktree = true;
                repo_cp.execution_stage = RepoExecutionStage::InProgress;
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

            repo_cp.execution_stage = RepoExecutionStage::InProgress;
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
                    let target_unchanged = git_repo
                        .resolve_commit(&format!("refs/heads/{target}"))
                        .ok()
                        .map(|o| o.to_string())
                        == repo_cp.prev_target_oid;
                    if git_repo.detect_in_progress().is_none()
                        && (target_unchanged || !repo_cp.switched_worktree)
                    {
                        repo_cp.execution_stage = prior_stage;
                    }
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
                        repo_cp.execution_stage = RepoExecutionStage::InProgress;
                        repo_cp.merge_mode = Some(MergeMode::Worktree);
                        repo_cp.state = RepoCheckpointState::PausedConflict;
                        repo_cp.conflict_files = files.clone();
                        for f in &files {
                            if !repo_cp.original_conflict_files.contains(f) {
                                repo_cp.original_conflict_files.push(f.clone());
                            }
                        }
                        repo_cp.issues.clear();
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
                        let target_unchanged = git_repo
                            .resolve_commit(&format!("refs/heads/{target}"))
                            .ok()
                            .map(|o| o.to_string())
                            == repo_cp.prev_target_oid;
                        if git_repo.detect_in_progress().is_none()
                            && (target_unchanged || !repo_cp.switched_worktree)
                        {
                            repo_cp.execution_stage = prior_stage;
                        }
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
            repo_cp.execution_stage = RepoExecutionStage::Completed;
            repo_cp.merge_mode = Some(MergeMode::Worktree);
            repo_cp.new_target_oid = Some(new_oid.to_string());
            repo_cp.validated_push_oid = Some(new_oid.to_string());
            repo_cp.rollback_target_oid = Some(new_oid.to_string());
            repo_cp.merge_parents_count = Some(parents.len());
            repo_cp.state = RepoCheckpointState::Merged;
        }
        PlannedRepoAction::Skip => {
            repo_cp.state = RepoCheckpointState::Skipped;
            repo_cp.push_status = PushStatus::SkippedNotMerged;
        }
        PlannedRepoAction::Block | PlannedRepoAction::Fail => {}
    }

    // Immediately settle this repo's Top Board row in TTY mode so it never stays spinning
    // on `merging...` while other repos finish or push.
    let board_action = match repo_cp.state {
        RepoCheckpointState::Merged => RepoAction::Merged,
        RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
        RepoCheckpointState::Failed => RepoAction::Failed,
        RepoCheckpointState::Blocked => RepoAction::Blocked,
        _ => RepoAction::Skipped,
    };
    let mut board_rep = RepoReport::new(
        repo_cp.name.clone(),
        repo_cp.path.clone(),
        repo_cp.push_tier,
        board_action,
    );
    board_rep.merge_mode = repo_cp.merge_mode;
    board_rep.push_status = repo_cp.push_status;
    board_rep.prev_target_oid = repo_cp.prev_target_oid.clone();
    board_rep.new_target_oid = repo_cp.new_target_oid.clone();
    board_rep.diff_stat = repo_cp.diff_stat;
    board_rep.changed_files = repo_cp.changed_files.clone();
    board_rep.conflict_files = repo_cp.conflict_files.clone();
    board_rep.issues = repo_cp.issues.clone();
    board_rep.detail = Some(format!("merged `{source}` into `{target}`"));
    sink.emit(CoreEvent::RepoBoardUpdated(Box::new(board_rep)));

    (repo_cp, raws)
}

/// Verifies merge commit parents and source-commit containment BEFORE pushing to remotes.
pub(crate) fn verify_pre_push_merge_invariants<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    scope: Option<&HashSet<String>>,
    runner: &R,
) {
    for repo_cp in &mut cp_state.repos {
        if scope.is_some_and(|allowed| !allowed.contains(&repo_cp.name))
            || repo_cp.state == RepoCheckpointState::Aborted
        {
            continue;
        }
        let is_ahead_skip = repo_cp.state == RepoCheckpointState::Skipped
            && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && repo_cp.ahead_of_remote;
        if repo_cp.state != RepoCheckpointState::Merged && !is_ahead_skip {
            continue;
        }
        let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                if cp_state.push_intent {
                    repo_cp.push_status = PushStatus::Failed;
                }
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let repo_target = repo_cp.effective_target(&cp_state.target).to_string();
        let target_ref = format!("refs/heads/{repo_target}");

        if let Err(err) = git_repo.resolve_commit(&target_ref) {
            repo_cp.state = RepoCheckpointState::Failed;
            if cp_state.push_intent {
                repo_cp.push_status = PushStatus::Failed;
            }
            repo_cp.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "invariant violation in `{}`: local target branch `{repo_target}` is missing ({err})",
                    repo_cp.name
                ),
            ));
            continue;
        }

        if is_ahead_skip {
            if let Some(source_check) = repo_cp
                .source_oid
                .as_deref()
                .or(repo_cp.source_ref.as_deref())
            {
                match git_repo.compare_refs(source_check, &target_ref) {
                    Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }) => {}
                    Ok(_) => {
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp.push_status = PushStatus::Failed;
                        repo_cp.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!(
                                "invariant violation in `{}`: `{source_check}` is not contained in `{repo_target}`",
                                repo_cp.name
                            ),
                        ));
                    }
                    Err(err) => {
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp.push_status = PushStatus::Failed;
                        repo_cp.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!(
                                "invariant violation in `{}`: failed to verify `{source_check}` in `{repo_target}` ({err})",
                                repo_cp.name
                            ),
                        ));
                    }
                }
            }
            continue;
        }

        if let Some(new_oid_str) = &repo_cp.new_target_oid
            && let Ok(parents) = git_repo.commit_parents(new_oid_str)
        {
            repo_cp.merge_parents_count = Some(parents.len());
            if cp_state.merge_strategy == MergeStrategy::NoFf && parents.len() != 2 {
                // Also accept a post-resolution fixup commit on top of a 2-parent merge commit.
                let has_merge_in_range = repo_cp
                    .prev_target_oid
                    .as_deref()
                    .and_then(|s| Oid::parse(s).ok())
                    .zip(Oid::parse(new_oid_str).ok())
                    .is_some_and(|(prev, tip)| {
                        git_repo
                            .has_two_parent_merge_between(&prev, &tip)
                            .unwrap_or(false)
                    });
                if !has_merge_in_range {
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
        }

        if !repo_cp.rebased_on_push_retry
            && let Some(source_check) = repo_cp
                .source_oid
                .as_deref()
                .or(repo_cp.source_ref.as_deref())
        {
            match git_repo.compare_refs(source_check, &target_ref) {
                Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }) => {}
                Ok(_) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    if cp_state.push_intent {
                        repo_cp.push_status = PushStatus::Failed;
                    }
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "invariant violation in `{}`: `{source_check}` is not contained in `{repo_target}`",
                            repo_cp.name
                        ),
                    ));
                }
                Err(err) => {
                    repo_cp.state = RepoCheckpointState::Failed;
                    if cp_state.push_intent {
                        repo_cp.push_status = PushStatus::Failed;
                    }
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "invariant violation in `{}`: failed to verify `{source_check}` in `{repo_target}` ({err})",
                            repo_cp.name
                        ),
                    ));
                }
            }
        }
    }
}

/// Verifies post-run invariants across all merged/restored repos:
/// - `all_merges_two_parent` (under `MergeStrategy::NoFf`)
/// - `all_contained` (accounting for `rebased_on_push_retry`, where `rebase --rebase-merges`
///   rewrites side-branch commits onto the new remote tip)
/// - `all_restored` (under `RestorePolicy::Original`, only for repos switched by mgit)
pub(crate) fn verify_merge_invariants<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    scope: Option<&HashSet<String>>,
    runner: &R,
) {
    verify_pre_push_merge_invariants(cp_state, scope, runner);

    for repo_cp in &mut cp_state.repos {
        if scope.is_some_and(|allowed| !allowed.contains(&repo_cp.name))
            || repo_cp.state == RepoCheckpointState::Aborted
        {
            continue;
        }
        if !repo_cp.switched_worktree || repo_cp.initial_branch.is_none() {
            continue;
        }
        let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner)) else {
            continue;
        };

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

        let after_snap = if git_wrapper::is_force_interrupted() {
            None
        } else {
            git_wrapper::with_interrupt_cleanup(|| {
                GitRepo::open(&repo_cp.path, RunnerRef(runner))
                    .and_then(|r| repo_status_clean_mgit(&r, workspace_root))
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
        if is_ahead_skip {
            r.prev_target_oid = repo_cp.remote_target_oid.clone();
            r.new_target_oid = repo_cp
                .new_target_oid
                .clone()
                .or_else(|| repo_cp.prev_target_oid.clone());
        } else {
            r.prev_target_oid = repo_cp.prev_target_oid.clone();
            r.new_target_oid = repo_cp.new_target_oid.clone();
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
        r.detail = match repo_cp.state {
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
                _ if !emit_finished
                    && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                    && repo_cp.ahead_of_remote =>
                {
                    let n = repo_cp.ahead_commits.max(1);
                    let noun = if n == 1 { "commit" } else { "commits" };
                    Some(format!("ready to push ({n} {noun})"))
                }
                _ => Some(match repo_cp.skip_reason {
                    Some(IssueCode::AlreadyMerged)
                        if cp_state.command == "deploy" && !repo_cp.ahead_of_remote =>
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
        };

        if emit_finished {
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        }
        reports.push(r);
    }

    reports
}
