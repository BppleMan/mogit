use crate::concurrency::parallel_map;
use crate::config::{
    DirtyWorktreePolicy, FlowStep, LoadedConfig, MergeStrategy, MissingBranchPolicy,
    NoTreeChangePolicy, PoliciesConfig, PushNoopPolicy, RestorePolicy,
};
use crate::ops::deploy::DeployOptions;
use crate::ops::deploy::finalize::{
    ZeroMutationFinalize, finalize_zero_mutation_step, report_from_plan,
};
use crate::ops::deploy::worktree::simulate_head_after_worktree_merge;
use crate::ops::{raw_from_git_error, raw_from_git_output, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CompareInfo, ExecutionReport, Issue, IssueCode, OverallStatus, RawCommandOutput, RepoAction,
    RepoBoardHint, RepoReport, RepoSnap, WorkspaceSummary,
};
use crate::topology::SelectedRepo;
use mogit_git::{
    DiffStat, DryRunOdb, GitRepo, GitRunner, MergePreview, Oid, RefRelation, is_interrupted,
};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone)]
pub(crate) enum PlanAction {
    MergeNoWorktree,
    MergeWorktree,
    ConflictPredicted { files: Vec<String> },
    Skip { reason: IssueCode, issue: Issue },
    Block { issue: Issue },
    Fail { issue: Issue },
}

pub(crate) struct PlannedRepo {
    pub before: Option<RepoSnap>,
    pub remote: String,
    pub has_remote: bool,
    pub noop_push: bool,
    pub source_ref: Option<String>,
    pub source_oid: Option<Oid>,
    pub ahead_of_remote: bool,
    pub remote_target_oid: Option<Oid>,
    pub ahead_commits: usize,
    pub ahead_diff_stat: Option<DiffStat>,
    pub ahead_changed_files: Vec<String>,
    pub prev_target_oid: Option<Oid>,
    pub compare: Option<CompareInfo>,
    pub plan: PlanAction,
    pub raw_outputs: Vec<RawCommandOutput>,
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
            noop_push: false,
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

pub(crate) struct PlanRepoParams<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub no_fetch: bool,
    pub dry_run: bool,
    pub missing_policy: MissingBranchPolicy,
    pub dirty_policy: DirtyWorktreePolicy,
    pub merge_strategy: MergeStrategy,
    pub no_worktree_merge: bool,
    pub no_tree_change: NoTreeChangePolicy,
    pub push_noop: PushNoopPolicy,
}

impl<'a> PlanRepoParams<'a> {
    pub fn from_policies(
        source: &'a str,
        target: &'a str,
        no_fetch: bool,
        dry_run: bool,
        missing_policy: MissingBranchPolicy,
        policies: &PoliciesConfig,
    ) -> Self {
        Self {
            source,
            target,
            no_fetch,
            dry_run,
            missing_policy,
            dirty_policy: policies.dirty_worktree,
            merge_strategy: policies.merge_strategy,
            no_worktree_merge: policies.no_worktree_merge,
            no_tree_change: policies.no_tree_change,
            push_noop: policies.push_noop,
        }
    }
}

/// Inspects initial repository preconditions concurrently across all selected repositories.
pub(crate) fn inspect_initial_preconditions<R: GitRunner + ?Sized>(
    selected: &[SelectedRepo],
    workspace_root: &Path,
    concurrency: usize,
    runner: &R,
    sink: &dyn EventSink,
) -> Vec<Result<RepoSnap, Issue>> {
    parallel_map(selected, concurrency, |repo| {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "inspecting preconditions".to_string(),
        });
        let git_repo = GitRepo::open(&repo.abs_path, runner)
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        let status = repo_status_clean_mogit(&git_repo, workspace_root)
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        Ok(RepoSnap::from_worktree_status(&status))
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_single_repo<R: GitRunner + ?Sized>(
    repo: &SelectedRepo,
    before_snap: &RepoSnap,
    params: &PlanRepoParams<'_>,
    dry_run_odb: Option<&DryRunOdb>,
    virtual_branches: Option<&HashMap<String, Oid>>,
    virtual_head_branch: Option<&str>,
    runner: &R,
    sink: &dyn EventSink,
) -> PlannedRepo {
    let mut raw_outputs = Vec::new();
    let git_repo = match GitRepo::open(&repo.abs_path, runner) {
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

    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo.remote))
        .unwrap_or(false);

    let live_remote_heads = match fetch_or_query_remote(
        &git_repo,
        repo,
        has_remote,
        params.no_fetch,
        params.dry_run,
        &mut raw_outputs,
        sink,
    ) {
        Ok(heads) => heads,
        Err(plan) => {
            return PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                plan,
                raw_outputs,
            );
        }
    };

    let resolved_source = match resolve_source_ref(
        &git_repo,
        &repo.config.name,
        params.source,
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
    if resolved_source.is_none() && params.missing_policy == MissingBranchPolicy::Skip {
        let mut p = PlannedRepo::minimal(
            Some(before_snap.clone()),
            repo.remote.clone(),
            PlanAction::Skip {
                reason: IssueCode::MissingSourceBranch,
                issue: Issue::info(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{}` not found in `{}`",
                        params.source, repo.config.name
                    ),
                ),
            },
            raw_outputs,
        );
        p.has_remote = has_remote;
        return p;
    }

    match git_repo.other_worktree_for_branch(params.target) {
        Ok(Some(other_wt)) => {
            let mut p = PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::ActiveOperationInProgress,
                        format!(
                            "target branch `{}` in `{}` is currently checked out in linked worktree `{}`",
                            params.target,
                            repo.config.name,
                            other_wt.display()
                        ),
                    ),
                },
                raw_outputs,
            );
            p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
            p.source_oid = resolved_source.map(|(_, o)| o);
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

    let target_res = match resolve_target_state(
        &git_repo,
        repo,
        before_snap,
        params.target,
        has_remote,
        live_remote_heads.as_ref(),
        dry_run_odb,
        virtual_branches,
        &mut raw_outputs,
    ) {
        Ok(t) => t,
        Err((plan, prev_oid)) => {
            let mut p = PlannedRepo::minimal(
                Some(before_snap.clone()),
                repo.remote.clone(),
                plan,
                raw_outputs,
            );
            p.source_ref = resolved_source.as_ref().map(|(r, _)| r.clone());
            p.source_oid = resolved_source.map(|(_, o)| o);
            p.prev_target_oid = prev_oid;
            return p;
        }
    };

    let Some((source_ref, source_oid)) = resolved_source else {
        return PlannedRepo {
            before: Some(before_snap.clone()),
            remote: repo.remote.clone(),
            has_remote,
            noop_push: false,
            source_ref: None,
            source_oid: None,
            ahead_of_remote: target_res.ahead_of_remote,
            remote_target_oid: target_res.remote_target_oid,
            ahead_commits: target_res.ahead_commits,
            ahead_diff_stat: target_res.ahead_diff_stat,
            ahead_changed_files: target_res.ahead_changed_files,
            prev_target_oid: target_res.prev_target_oid,
            compare: None,
            plan: PlanAction::Block {
                issue: Issue::error(
                    IssueCode::MissingSourceBranch,
                    format!(
                        "source branch `{}` not found in `{}`",
                        params.source, repo.config.name
                    ),
                ),
            },
            raw_outputs,
        };
    };

    preview_graph_and_merge_tree(
        &git_repo,
        repo,
        before_snap,
        params,
        has_remote,
        source_ref,
        source_oid,
        target_res,
        dry_run_odb,
        virtual_head_branch,
        raw_outputs,
        sink,
    )
}

fn fetch_or_query_remote<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo: &SelectedRepo,
    has_remote: bool,
    no_fetch: bool,
    dry_run: bool,
    raw_outputs: &mut Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) -> Result<Option<BTreeMap<String, Oid>>, PlanAction> {
    if no_fetch || !has_remote {
        return Ok(None);
    }
    if dry_run {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("querying {}", repo.remote),
        });
        git_repo
            .ls_remote_heads(&repo.remote)
            .map(Some)
            .map_err(|err| {
                if let Some(raw) = raw_from_git_error("ls-remote", &err) {
                    raw_outputs.push(raw);
                }
                PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                }
            })
    } else {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("fetching {}", repo.remote),
        });
        match git_repo.fetch_remote(&repo.remote, true) {
            Ok(out) => {
                raw_outputs.push(raw_from_git_output("fetch", &out));
                Ok(None)
            }
            Err(err) => {
                if let Some(raw) = raw_from_git_error("fetch", &err) {
                    raw_outputs.push(raw);
                }
                Err(PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                })
            }
        }
    }
}

struct ResolvedTargetState {
    effective_target_ref: String,
    prev_target_oid: Option<Oid>,
    remote_target_oid: Option<Oid>,
    ahead_of_remote: bool,
    ahead_commits: usize,
    ahead_diff_stat: Option<DiffStat>,
    ahead_changed_files: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn resolve_target_state<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo: &SelectedRepo,
    before_snap: &RepoSnap,
    target: &str,
    has_remote: bool,
    live_remote_heads: Option<&BTreeMap<String, Oid>>,
    dry_run_odb: Option<&DryRunOdb>,
    virtual_branches: Option<&HashMap<String, Oid>>,
    raw_outputs: &mut Vec<RawCommandOutput>,
) -> Result<ResolvedTargetState, (PlanAction, Option<Oid>)> {
    let local_target_ref = format!("refs/heads/{target}");
    let remote_target_ref = format!("refs/remotes/{}/{target}", repo.remote);
    let local_target_oid = git_repo.resolve_commit(&local_target_ref).ok();
    let (remote_target_oid_val, remote_target_ref_for_git) = if let Some(heads) = live_remote_heads
    {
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
                    return Err((
                        PlanAction::Fail {
                            issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                        },
                        None,
                    ));
                }
            }
        }
        let ref_spec = r_oid.as_ref().map(ToString::to_string).unwrap_or_default();
        (r_oid, ref_spec)
    } else if has_remote {
        (
            git_repo.resolve_commit(&remote_target_ref).ok(),
            remote_target_ref,
        )
    } else {
        (None, remote_target_ref)
    };

    if let Some(virt_oid) = virtual_branches.and_then(|vb| vb.get(target)) {
        return Ok(ResolvedTargetState {
            effective_target_ref: virt_oid.to_string(),
            prev_target_oid: Some(virt_oid.clone()),
            remote_target_oid: remote_target_oid_val,
            ahead_of_remote: has_remote,
            ahead_commits: 0,
            ahead_diff_stat: None,
            ahead_changed_files: Vec::new(),
        });
    }

    match (local_target_oid, remote_target_oid_val) {
        (None, Some(r_oid)) => Ok(ResolvedTargetState {
            effective_target_ref: remote_target_ref_for_git,
            prev_target_oid: Some(r_oid),
            remote_target_oid: None,
            ahead_of_remote: false,
            ahead_commits: 0,
            ahead_diff_stat: None,
            ahead_changed_files: Vec::new(),
        }),
        (None, None) => Err((
            PlanAction::Block {
                issue: Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "target branch `{target}` does not exist locally or on `{}` in `{}`",
                        repo.remote, repo.config.name
                    ),
                ),
            },
            None,
        )),
        (Some(l_oid), None) => {
            let mut ahead_commits = 0usize;
            let mut ahead_diff_stat = None;
            let mut ahead_changed_files = Vec::new();
            if has_remote {
                let stats = if let Some(heads) = live_remote_heads {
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
                    Err(_) => ahead_commits = 1,
                }
            }
            Ok(ResolvedTargetState {
                effective_target_ref: local_target_ref,
                prev_target_oid: Some(l_oid),
                remote_target_oid: None,
                ahead_of_remote: has_remote,
                ahead_commits,
                ahead_diff_stat,
                ahead_changed_files,
            })
        }
        (Some(l_oid), Some(r_oid)) => match git_repo.compare_refs_with_odb(
            &remote_target_ref_for_git,
            &local_target_ref,
            dry_run_odb,
        ) {
            Ok(RefRelation::Same { .. }) => Ok(ResolvedTargetState {
                effective_target_ref: local_target_ref,
                prev_target_oid: Some(l_oid),
                remote_target_oid: None,
                ahead_of_remote: false,
                ahead_commits: 0,
                ahead_diff_stat: None,
                ahead_changed_files: Vec::new(),
            }),
            Ok(RefRelation::AlreadyMerged { .. }) => {
                let ahead_commits = git_repo
                    .rev_list_count_between(r_oid.as_str(), l_oid.as_str())
                    .unwrap_or(1)
                    .max(1);
                let (ahead_diff_stat, ahead_changed_files) = git_repo
                    .diff_numstat_between(&r_oid, &l_oid)
                    .map(|(st, files)| (Some(st), files))
                    .unwrap_or((None, Vec::new()));
                Ok(ResolvedTargetState {
                    effective_target_ref: local_target_ref,
                    prev_target_oid: Some(l_oid),
                    remote_target_oid: Some(r_oid),
                    ahead_of_remote: true,
                    ahead_commits,
                    ahead_diff_stat,
                    ahead_changed_files,
                })
            }
            Ok(RefRelation::FastForwardable { .. }) => {
                if before_snap
                    .branch
                    .as_deref()
                    .is_some_and(|b| b == target || b.eq_ignore_ascii_case(target))
                    && before_snap.dirty
                {
                    return Err((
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
                        Some(l_oid),
                    ));
                }
                Ok(ResolvedTargetState {
                    effective_target_ref: remote_target_ref_for_git,
                    prev_target_oid: Some(r_oid),
                    remote_target_oid: None,
                    ahead_of_remote: false,
                    ahead_commits: 0,
                    ahead_diff_stat: None,
                    ahead_changed_files: Vec::new(),
                })
            }
            Ok(RefRelation::Diverged { .. } | RefRelation::Unrelated { .. }) => Err((
                PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::TargetDivergedFromRemote,
                        format!(
                            "local `{target}` in `{}` diverged from `{}/{target}`",
                            repo.config.name, repo.remote
                        ),
                    ),
                },
                Some(l_oid),
            )),
            Err(err) => {
                if let Some(raw) = raw_from_git_error("compare-refs", &err) {
                    raw_outputs.push(raw);
                }
                Err((
                    PlanAction::Fail {
                        issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                    },
                    Some(l_oid),
                ))
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn preview_graph_and_merge_tree<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo: &SelectedRepo,
    before_snap: &RepoSnap,
    params: &PlanRepoParams<'_>,
    has_remote: bool,
    source_ref: String,
    source_oid: Oid,
    target_res: ResolvedTargetState,
    dry_run_odb: Option<&DryRunOdb>,
    virtual_head_branch: Option<&str>,
    mut raw_outputs: Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) -> PlannedRepo {
    let source = params.source;
    let target = params.target;
    sink.emit(CoreEvent::RepoProgress {
        repo: repo.config.name.clone(),
        phase: format!("previewing {source} -> {target}"),
    });

    let build_out = |compare, plan, raws| PlannedRepo {
        before: Some(before_snap.clone()),
        remote: repo.remote.clone(),
        has_remote,
        noop_push: params.push_noop == PushNoopPolicy::Always
            && has_remote
            && !target_res.ahead_of_remote
            && matches!(
                plan,
                PlanAction::Skip {
                    reason: IssueCode::AlreadyMerged,
                    ..
                }
            ),
        source_ref: Some(source_ref.clone()),
        source_oid: Some(source_oid.clone()),
        ahead_of_remote: target_res.ahead_of_remote,
        remote_target_oid: target_res.remote_target_oid.clone(),
        ahead_commits: target_res.ahead_commits,
        ahead_diff_stat: target_res.ahead_diff_stat,
        ahead_changed_files: target_res.ahead_changed_files.clone(),
        prev_target_oid: target_res.prev_target_oid.clone(),
        compare,
        plan,
        raw_outputs: raws,
    };

    let relation = match git_repo.compare_refs_with_odb(
        &source_ref,
        &target_res.effective_target_ref,
        dry_run_odb,
    ) {
        Ok(rel) => rel,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("compare-refs", &err) {
                raw_outputs.push(raw);
            }
            return build_out(
                None,
                PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            );
        }
    };

    match &relation {
        RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. } => {
            return build_out(
                Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                PlanAction::Skip {
                    reason: IssueCode::AlreadyMerged,
                    issue: Issue::info(
                        IssueCode::AlreadyMerged,
                        format!("`{source}` is already merged into `{target}`"),
                    ),
                },
                raw_outputs,
            );
        }
        RefRelation::Unrelated { .. } => {
            return build_out(
                Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::UnrelatedHistories,
                        format!(
                            "`{source}` and `{target}` in `{}` have unrelated histories",
                            repo.config.name
                        ),
                    ),
                },
                raw_outputs,
            );
        }
        RefRelation::Diverged { .. } if params.merge_strategy == MergeStrategy::FfOnly => {
            return build_out(
                Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                PlanAction::Block {
                    issue: Issue::error(
                        IssueCode::NonFastForward,
                        format!(
                            "`{source}` and `{target}` diverged in `{}` under `ff_only` merge strategy",
                            repo.config.name
                        ),
                    ),
                },
                raw_outputs,
            );
        }
        RefRelation::FastForwardable { .. } | RefRelation::Diverged { .. } => {}
    }

    let preview = match git_repo.preview_merge_with_odb(
        &target_res.effective_target_ref,
        &source_ref,
        dry_run_odb,
    ) {
        Ok(p) => p,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("preview-merge", &err) {
                raw_outputs.push(raw);
            }
            return build_out(
                Some(CompareInfo {
                    target_ref: target.to_string(),
                    relation,
                    preview: None,
                }),
                PlanAction::Fail {
                    issue: Issue::error(IssueCode::CommandFailed, err.to_string()),
                },
                raw_outputs,
            );
        }
    };

    let plan = match &preview {
        MergePreview::Conflict { files } => PlanAction::ConflictPredicted {
            files: files.clone(),
        },
        MergePreview::CleanNoTreeChange { .. } => match params.no_tree_change {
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
                &repo.config.name,
                before_snap,
                virtual_head_branch,
                target,
                params.dirty_policy,
                params.merge_strategy,
                params.no_worktree_merge,
            ),
        },
        MergePreview::Clean { .. } => select_merge_track(
            &repo.config.name,
            before_snap,
            virtual_head_branch,
            target,
            params.dirty_policy,
            params.merge_strategy,
            params.no_worktree_merge,
        ),
    };

    build_out(
        Some(CompareInfo {
            target_ref: target.to_string(),
            relation,
            preview: Some(preview),
        }),
        plan,
        raw_outputs,
    )
}

pub(crate) fn select_merge_track(
    repo_name: &str,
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
                "working tree in `{repo_name}` is dirty (`dirty_worktree = \"stash\"` is not supported; commit or stash changes manually before worktree merge onto `{target}`)"
            )
        } else {
            format!(
                "working tree in `{repo_name}` is dirty; cannot perform worktree merge onto `{target}`"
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

/// Resolves `source` to `(ref_name, commit_oid)`.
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

/// Synthesizes virtual post-step target commits in each repository's ephemeral `DryRunOdb` for
/// multi-step `--flow --dry-run` so subsequent steps preview against simulated merged state.
#[allow(clippy::too_many_arguments)]
pub(crate) fn simulate_dry_run_step<R: GitRunner + ?Sized>(
    selected: &[SelectedRepo],
    planned: Vec<PlannedRepo>,
    effective_head_branches: &[Option<String>],
    source: &str,
    target: &str,
    remaining_steps: &[FlowStep],
    merge_strategy: MergeStrategy,
    restore_policy: RestorePolicy,
    will_push_in_deploy: bool,
    dry_run_odbs: Option<&HashMap<String, DryRunOdb>>,
    dry_run_odb_errors: Option<&HashMap<String, String>>,
    virtual_branches: &mut HashMap<String, HashMap<String, Oid>>,
    virtual_head_branches: &mut HashMap<String, Option<String>>,
    runner: &R,
    sink: &dyn EventSink,
) -> (Vec<RepoReport>, u8) {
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
                    match synthesize_virtual_merge_oid(
                        repo,
                        p,
                        source,
                        target,
                        merge_strategy,
                        dry_run_odbs,
                        dry_run_odb_errors,
                        runner,
                    ) {
                        Ok(oid) => {
                            simulated_targets.push((repo.config.name.clone(), oid));
                            if matches!(p.plan, PlanAction::MergeWorktree) {
                                next_head_branch = simulate_head_after_worktree_merge(
                                    cur_head_branch,
                                    source,
                                    target,
                                    restore_policy,
                                );
                            }
                        }
                        Err(err) => {
                            sim_failures.insert(repo.config.name.clone(), err);
                        }
                    }
                }
                PlanAction::Skip {
                    reason: IssueCode::AlreadyMerged | IssueCode::NoTreeChange,
                    ..
                } => {
                    if let Some(prev_oid) = p.prev_target_oid.clone() {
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
        let mut r = report_from_plan(repo, p, true, will_push_in_deploy, source, target);
        if let Some(err_msg) = sim_failures.remove(&repo.config.name) {
            r.action = RepoAction::Failed;
            r.display_meta.board_hint = None;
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

    (reports, exit_code)
}

#[allow(clippy::too_many_arguments)]
fn synthesize_virtual_merge_oid<R: GitRunner + ?Sized>(
    repo: &SelectedRepo,
    p: &PlannedRepo,
    source: &str,
    target: &str,
    merge_strategy: MergeStrategy,
    dry_run_odbs: Option<&HashMap<String, DryRunOdb>>,
    dry_run_odb_errors: Option<&HashMap<String, String>>,
    runner: &R,
) -> Result<Oid, String> {
    let source_oid = p.source_oid.clone().ok_or_else(|| {
        format!("failed to resolve source OID for dry-run simulation of `{source} -> {target}`")
    })?;
    let target_oid = p.prev_target_oid.clone().ok_or_else(|| {
        format!("failed to resolve target OID for dry-run simulation of `{source} -> {target}`")
    })?;
    let cmp = p.compare.as_ref().ok_or_else(|| {
        format!("missing merge preview for dry-run simulation of `{source} -> {target}`")
    })?;

    if matches!(merge_strategy, MergeStrategy::Ff | MergeStrategy::FfOnly)
        && matches!(cmp.relation, RefRelation::FastForwardable { .. })
    {
        return Ok(source_oid);
    }

    let Some(MergePreview::Clean { tree_oid } | MergePreview::CleanNoTreeChange { tree_oid }) =
        &cmp.preview
    else {
        return Err(format!(
            "failed to synthesize dry-run virtual commit for `{target}`: missing clean merge preview tree for dry-run simulation"
        ));
    };

    let odb = dry_run_odbs
        .and_then(|m| m.get(&repo.config.name))
        .ok_or_else(|| {
            let reason = dry_run_odb_errors
                .and_then(|m| m.get(&repo.config.name))
                .cloned()
                .unwrap_or_else(|| "missing dry-run ephemeral ODB".to_string());
            format!("failed to synthesize dry-run virtual commit for `{target}`: {reason}")
        })?;

    GitRepo::open(&repo.abs_path, runner)
        .and_then(|git_repo| {
            git_repo.commit_tree_in_dry_run_odb(
                tree_oid,
                &[&target_oid, &source_oid],
                "mogit dry-run",
                odb,
            )
        })
        .map_err(|err| format!("failed to synthesize dry-run virtual commit for `{target}`: {err}"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_initial_precondition_failures(
    loaded: &LoadedConfig,
    selected: &[SelectedRepo],
    initial_snaps: &[Result<RepoSnap, Issue>],
    cmd_name: &str,
    run_id: &str,
    source: &str,
    target: &str,
    opts: &DeployOptions,
    restore_policy: RestorePolicy,
    ws_summary: &WorkspaceSummary,
    sink: &dyn EventSink,
) -> Option<ExecutionReport> {
    let has_open_failure = initial_snaps.iter().any(Result::is_err);
    let has_active_op = initial_snaps
        .iter()
        .any(|r| matches!(r, Ok(snap) if snap.in_progress.is_some()));
    if !has_open_failure && !has_active_op {
        return None;
    }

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
                r.issues.push(issue.clone());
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
                    r.detail = Some("not started".to_string());
                    r.display_meta.board_hint = Some(RepoBoardHint::NotStarted);
                }
                r.before = Some(snap.clone());
                r.after = Some(snap.clone());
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

    Some(finalize_zero_mutation_step(
        loaded,
        ZeroMutationFinalize {
            command: cmd_name,
            run_id: run_id.to_string(),
            source,
            target,
            dry_run: opts.mode.is_dry_run(),
            local_only: opts.mode.is_local_only(),
            prepare_mode: opts.mode.is_prepare(),
            no_fetch: opts.no_fetch,
            missing_branch: opts.missing_branch,
            restore_policy,
            filter: &opts.filter,
            workspace: ws_summary.clone(),
            repos: Vec::new(),
            reports,
            issues: Vec::new(),
            outcome,
        },
        sink,
    ))
}

#[cfg(test)]
mod tests {
    use super::{PlanAction, select_merge_track};
    use crate::config::{DirtyWorktreePolicy, MergeStrategy};
    use crate::report::{IssueCode, RepoSnap};

    #[test]
    fn select_merge_track_uses_no_worktree_when_target_not_checked_out_even_if_dirty() {
        let dirty_feature = RepoSnap {
            branch: Some("feature/x".to_string()),
            dirty: true,
            dirty_files: vec!["wip.rs".to_string()],
            ..Default::default()
        };
        let track = select_merge_track(
            "core",
            &dirty_feature,
            None,
            "prod",
            DirtyWorktreePolicy::Fail,
            MergeStrategy::NoFf,
            true,
        );
        assert!(matches!(track, PlanAction::MergeNoWorktree));
    }

    #[test]
    fn select_merge_track_blocks_dirty_worktree_when_target_checked_out() {
        let dirty_target = RepoSnap {
            branch: Some("prod".to_string()),
            dirty: true,
            dirty_files: vec!["wip.rs".to_string()],
            ..Default::default()
        };
        let track = select_merge_track(
            "core",
            &dirty_target,
            None,
            "prod",
            DirtyWorktreePolicy::Fail,
            MergeStrategy::NoFf,
            true,
        );
        match track {
            PlanAction::Block { issue } => assert_eq!(issue.code, IssueCode::DirtyWorktree),
            other => panic!("expected Block, got {other:?}"),
        }
    }
}
