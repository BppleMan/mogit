use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage,
    append_history, checkpoint_relative_path, load_checkpoint, load_latest_checkpoint_if_exists,
    resolve_checkpoint_repo_path, save_checkpoint_with_latest,
};
use crate::concurrency::parallel_map;
use crate::config::{MergeStrategy, load_workspace_config, save_state_if_v5};
use crate::lock::WorkspaceLock;
use crate::ops::merge::{
    MergeRunOptions, build_reports_from_checkpoint, execute_repo_merge, run_merge_steps_inner,
    snapshot_reports_from_checkpoint, verify_merge_invariants, verify_pre_push_merge_invariants,
};
use crate::ops::push::{TieredPushParams, execute_tiered_push, restore_switched_worktrees};
use crate::ops::{
    RunnerRef, compute_push_hint_repos, emit_workspace_ready_from_paths, finish_report,
    raw_from_git_error, raw_from_git_output, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionError, InteractionProvider};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RawCommandOutput,
    RepoAction, RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner, InProgressOp, Oid, is_interrupted};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ResumeOptions {
    pub filter: RepoFilter,
    pub run_id: Option<String>,
    pub dry_run: bool,
    pub yes: bool,
    pub non_interactive: bool,
}

fn union_conflict_files(dest: &mut Vec<String>, extra: &[String]) {
    for f in extra {
        if !dest.contains(f) {
            dest.push(f.clone());
        }
    }
}

fn is_conflict_marker_line(line: &str, ch: u8, size: usize) -> bool {
    let bytes = line.as_bytes();
    let run = bytes.iter().take_while(|&&b| b == ch).count();
    if run != size {
        return false;
    }
    if ch == b'=' {
        bytes.len() == size
    } else {
        bytes.len() == size || bytes.get(size) == Some(&b' ')
    }
}

/// Scans the specified files' blobs (`:0:<path>` when `commit_spec` is `None`, or
/// `<commit_spec>:<path>` when inspecting a committed tree) for unresolved Git conflict markers
/// honoring each path's `.gitattributes` `conflict-marker-size` (default 7) evaluated from the
/// SAME index or commit state, without rejecting trailing whitespace, CRLF, or EOF blank lines.
/// Returns `(file, line_number)` hits.
fn find_conflict_markers_in_git<R: GitRunner>(
    git_repo: &GitRepo<R>,
    files: &[String],
    commit_spec: Option<&str>,
) -> Vec<(String, usize)> {
    let mut hits = Vec::new();
    if files.is_empty() {
        return hits;
    }
    let marker_sizes = git_repo
        .conflict_marker_sizes_at(files, commit_spec)
        .unwrap_or_default();
    for rel in files {
        let size = marker_sizes.get(rel).copied().unwrap_or(7).max(1);
        let spec = match commit_spec {
            Some(rev) => format!("{rev}:{rel}"),
            None => format!(":0:{rel}"),
        };
        let content = match git_repo.read_object_text(&spec) {
            Ok(Some(text)) => text,
            _ if commit_spec.is_none() => {
                match std::fs::read_to_string(git_repo.toplevel().join(rel)) {
                    Ok(text) => text,
                    Err(_) => continue,
                }
            }
            _ => continue,
        };

        let mut saw_open = false;
        let mut first_hit_line: Option<usize> = None;
        for (idx, raw_line) in content.split('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let line_no = idx + 1;
            if is_conflict_marker_line(line, b'<', size) {
                saw_open = true;
                first_hit_line.get_or_insert(line_no);
            } else if is_conflict_marker_line(line, b'>', size)
                || (saw_open
                    && (is_conflict_marker_line(line, b'=', size)
                        || is_conflict_marker_line(line, b'|', size)))
            {
                first_hit_line.get_or_insert(line_no);
            }
        }
        if let Some(line_no) = first_hit_line {
            hits.push((rel.clone(), line_no));
        }
    }
    hits
}

/// Verifies that an active in-progress merge or rebase in `git_repo` actually belongs to the
/// paused checkpoint `repo_cp` (exact target branch, HEAD/orig-head, MERGE_HEAD/onto) so
/// `resume` never continues or commits a user's unrelated manual merge or rebase.
fn verify_paused_operation_ownership<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    st: &git_wrapper::WorktreeStatus,
) -> Result<(), Issue> {
    if repo_cp.execution_stage == RepoExecutionStage::NotStarted {
        return Err(Issue::error(
            IssueCode::ActiveOperationInProgress,
            format!(
                "repository `{}` was not started by this run; refusing to adopt active or manual Git state",
                repo_cp.name
            ),
        ));
    }
    match st.in_progress {
        Some(InProgressOp::Merging) => {
            if repo_cp.paused_in_rebase {
                return Err(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "active merge in `{}` does not match paused rebase in this run; refusing to continue user operation",
                        repo_cp.name
                    ),
                ));
            }
            let expected_source_oid = repo_cp
                .source_oid
                .as_deref()
                .or(repo_cp.source_ref.as_deref())
                .and_then(|s| git_repo.resolve_commit(s).ok());
            let branch_matches = st.branch.as_deref() == Some(repo_target);
            let head_matches = match (st.head_oid.as_ref(), repo_cp.prev_target_oid.as_deref()) {
                (Some(h), Some(prev)) => h.as_str() == prev,
                _ => false,
            };
            let merge_head_matches = expected_source_oid
                .as_ref()
                .is_some_and(|src| git_repo.merge_head_oid().as_ref() == Some(src));
            if !(branch_matches && head_matches && merge_head_matches) {
                return Err(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "active merge in `{}` does not match paused run on `{repo_target}`; refusing to continue user merge",
                        repo_cp.name
                    ),
                ));
            }
            Ok(())
        }
        Some(InProgressOp::Rebasing) => {
            if !repo_cp.paused_in_rebase {
                return Err(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "active rebase in `{}` does not match paused merge in this run; refusing to continue user rebase",
                        repo_cp.name
                    ),
                ));
            }
            let local_target_ref = format!("refs/heads/{repo_target}");
            let expected_orig = repo_cp
                .new_target_oid
                .as_deref()
                .or(repo_cp.prev_target_oid.as_deref());
            let expected_onto = repo_cp
                .rebase_onto_oid
                .as_deref()
                .and_then(|s| Oid::parse(s).ok())
                .or_else(|| {
                    let remote_ref = format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
                    git_repo.resolve_commit(&remote_ref).ok()
                });
            let matches =
                git_repo
                    .rebase_state_identity()
                    .is_some_and(|(head_name, orig, onto)| {
                        let branch_ok = head_name.as_deref() == Some(local_target_ref.as_str());
                        let orig_ok = match (orig.as_ref(), expected_orig) {
                            (Some(o), Some(exp)) => o.as_str() == exp,
                            _ => false,
                        };
                        let onto_ok = match (onto.as_ref(), expected_onto.as_ref()) {
                            (Some(actual), Some(exp)) => actual == exp,
                            _ => false,
                        };
                        branch_ok && orig_ok && onto_ok
                    });
            if !matches {
                return Err(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "active rebase in `{}` does not match paused rebase on `{repo_target}`; refusing to continue user rebase",
                        repo_cp.name
                    ),
                ));
            }
            Ok(())
        }
        Some(other) => Err(Issue::error(
            IssueCode::ActiveOperationInProgress,
            format!(
                "repository `{}` has unrelated in-progress operation ({other:?})",
                repo_cp.name
            ),
        )),
        None => Ok(()),
    }
}

fn validate_resolved_conflict_commit<R: GitRunner>(
    git_repo: &GitRepo<R>,
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    was_rebase: bool,
    new_oid: &Oid,
    parents: &[Oid],
) -> Result<(), Issue> {
    if was_rebase || cp_state.command == "push" {
        let remote_ref = format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
        let expected_onto = repo_cp
            .rebase_onto_oid
            .as_deref()
            .and_then(|s| Oid::parse(s).ok())
            .or_else(|| git_repo.resolve_commit(&remote_ref).ok());
        let Some(onto_oid) = expected_onto else {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "cannot verify rebase resolution in `{}`: upstream base commit (`{remote_ref}`) could not be resolved",
                    repo_cp.name
                ),
            ));
        };
        match git_repo.is_ancestor(&onto_oid, new_oid) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "conflict resolution incomplete in `{}`: `{repo_target}` ({}) does not contain `{remote_ref}` ({}); rebase appears aborted",
                        repo_cp.name,
                        new_oid.short(),
                        onto_oid.short()
                    ),
                ));
            }
            Err(err) => {
                return Err(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
        if new_oid == &onto_oid {
            let source_already_in_onto = cp_state.command != "push"
                && repo_cp
                    .source_oid
                    .as_deref()
                    .and_then(|s| Oid::parse(s).ok())
                    .is_some_and(|src| git_repo.is_ancestor(&src, &onto_oid).unwrap_or(false));
            if !source_already_in_onto {
                return Err(Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "conflict resolution incomplete in `{}`: `{repo_target}` ({}) equals upstream base ({}) with no replayed local commits (rebase appears skipped or reset)",
                        repo_cp.name,
                        new_oid.short(),
                        onto_oid.short()
                    ),
                ));
            }
        }
        if cp_state.command != "push"
            && cp_state.merge_strategy == MergeStrategy::NoFf
            && repo_cp.merge_parents_count == Some(2)
            && parents.len() != 2
        {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "expected 2-parent merge commit on `{repo_target}` in `{}` after rebase resolution, found {}",
                    repo_cp.name,
                    parents.len()
                ),
            ));
        }
        return Ok(());
    }

    // Standard merge conflict resolution validation (prefer pinned `source_oid` over mutable ref).
    if let Some(source_check) = repo_cp
        .source_oid
        .as_deref()
        .or(repo_cp.source_ref.as_deref())
    {
        let source_oid = git_repo
            .resolve_commit(source_check)
            .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
        match git_repo.is_ancestor(&source_oid, new_oid) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "conflict resolution incomplete in `{}`: `{repo_target}` ({}) does not contain source `{source_check}` ({}); merge appears aborted",
                        repo_cp.name,
                        new_oid.short(),
                        source_oid.short()
                    ),
                ));
            }
            Err(err) => {
                return Err(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    let mut parsed_prev = None;
    if let Some(prev_str) = &repo_cp.prev_target_oid
        && let Ok(prev_oid) = Oid::parse(prev_str)
    {
        if new_oid == &prev_oid {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "conflict resolution incomplete in `{}`: `{repo_target}` is still at pre-merge commit {}",
                    repo_cp.name,
                    prev_oid.short()
                ),
            ));
        }
        if !matches!(git_repo.is_ancestor(&prev_oid, new_oid), Ok(true)) {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "conflict resolution invalid in `{}`: `{repo_target}` ({}) is not a descendant of pre-merge commit {}",
                    repo_cp.name,
                    new_oid.short(),
                    prev_oid.short()
                ),
            ));
        }
        parsed_prev = Some(prev_oid);
    }

    if cp_state.merge_strategy == MergeStrategy::NoFf && parents.len() != 2 {
        // Also allow a post-resolution fixup commit on top of the 2-parent merge commit.
        let has_merge_in_range = parsed_prev.as_ref().is_some_and(|prev| {
            git_repo
                .has_two_parent_merge_between(prev, new_oid)
                .unwrap_or(false)
        });
        if !has_merge_in_range {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "expected 2-parent merge commit on `{repo_target}` in `{}` after conflict resolution, found {}",
                    repo_cp.name,
                    parents.len()
                ),
            ));
        }
    }

    Ok(())
}

/// Resumes a paused checkpoint run (`.mgit/runs/<run_id>.json` or `latest.json`):
/// 1. Validates and completes resolved `PausedConflict` repos (`merge --continue` / `rebase --continue` / already committed) BEFORE mutating other repos or pushing.
/// 2. Executes remaining `Pending` repos from the checkpoint.
/// 3. Pushes `Merged` repos in ascending `push_tier` order if `push_intent` is true.
/// 4. Restores switched worktrees and verifies merge invariants.
pub fn run_resume<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &ResumeOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let mut loaded = load_workspace_config(start_dir)?;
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
        if repo_cp.original_conflict_files.is_empty() && !repo_cp.conflict_files.is_empty() {
            repo_cp.original_conflict_files = repo_cp.conflict_files.clone();
        }
    }
    let is_latest_run = opts.run_id.is_none()
        || load_latest_checkpoint_if_exists(&loaded.workspace_root)?
            .is_none_or(|latest| latest.run_id == cp_state.run_id);

    if !cp_state.resumable {
        return Err(CoreError::InvalidArguments {
            detail: format!(
                "checkpoint `{}` is not resumable (status: {:?})",
                cp_state.run_id, cp_state.status
            ),
        });
    }

    let effective_filter = if has_explicit_filter {
        opts.filter.clone()
    } else {
        RepoFilter {
            profile: cp_state.filter_profile.clone(),
            repos: cp_state.filter_repos.clone(),
            exclude: cp_state.filter_exclude.clone(),
        }
    };
    let mut ws_summary = workspace_summary(&loaded, &effective_filter);
    let run_id = cp_state.run_id.clone();

    let prior_declined: HashSet<String> = cp_state
        .repos
        .iter()
        .filter(|r| r.push_declined)
        .map(|r| r.name.clone())
        .collect();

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
        command: "resume".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let before_snaps: Vec<RepoSnap> = cp_state
        .repos
        .iter()
        .map(|repo_cp| {
            GitRepo::open(&repo_cp.path, RunnerRef(runner))
                .and_then(|r| repo_status_clean_mgit(&r, &loaded.workspace_root))
                .map(|st| RepoSnap::from_worktree_status(&st))
                .unwrap_or_default()
        })
        .collect();

    let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
    let empty_compare = BTreeMap::new();

    // Allow retrying previously failed in-scope repos from a transient failure (e.g. `index.lock`
    // or network error) when re-invoking `mgit resume`.
    if !opts.dry_run {
        for repo_cp in &mut cp_state.repos {
            if !is_in_scope(&repo_cp.name) {
                continue;
            }
            if repo_cp.state == RepoCheckpointState::Skipped
                && repo_cp.ahead_of_remote
                && repo_cp.push_status == PushStatus::Failed
            {
                repo_cp.push_status = PushStatus::NotRequested;
                repo_cp.issues.clear();
                continue;
            }
            if repo_cp.state != RepoCheckpointState::Failed {
                continue;
            }
            if cp_state.command == "push" {
                if repo_cp.paused_in_rebase {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.issues.clear();
                } else if !matches!(
                    repo_cp.planned_action,
                    PlannedRepoAction::Skip | PlannedRepoAction::Block
                ) {
                    repo_cp.state = RepoCheckpointState::Merged;
                    repo_cp.push_status = PushStatus::NotRequested;
                    repo_cp.issues.clear();
                }
                continue;
            }
            match repo_cp.execution_stage {
                RepoExecutionStage::NotStarted => {
                    if repo_cp.push_status == PushStatus::Failed
                        && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                        && repo_cp.ahead_of_remote
                    {
                        repo_cp.state = RepoCheckpointState::Skipped;
                        repo_cp.push_status = PushStatus::NotRequested;
                        repo_cp.issues.clear();
                    } else if matches!(
                        repo_cp.planned_action,
                        PlannedRepoAction::MergeNoWorktree
                            | PlannedRepoAction::MergeWorktree
                            | PlannedRepoAction::MaterializeConflict
                    ) {
                        repo_cp.state = RepoCheckpointState::Pending;
                        repo_cp.issues.clear();
                    }
                }
                RepoExecutionStage::InProgress => {
                    if repo_cp.paused_in_rebase
                        || repo_cp.planned_action == PlannedRepoAction::MaterializeConflict
                        || !repo_cp.original_conflict_files.is_empty()
                    {
                        repo_cp.state = RepoCheckpointState::PausedConflict;
                        repo_cp.issues.clear();
                    } else if repo_cp.new_target_oid.is_some() {
                        repo_cp.execution_stage = RepoExecutionStage::Completed;
                        repo_cp.state = RepoCheckpointState::Merged;
                        if repo_cp.push_status == PushStatus::Failed {
                            repo_cp.push_status = PushStatus::NotRequested;
                        }
                        repo_cp.issues.clear();
                    } else if matches!(
                        repo_cp.planned_action,
                        PlannedRepoAction::MergeNoWorktree | PlannedRepoAction::MergeWorktree
                    ) {
                        repo_cp.state = RepoCheckpointState::Pending;
                        repo_cp.issues.clear();
                    }
                }
                RepoExecutionStage::Completed => {
                    if repo_cp.paused_in_rebase {
                        repo_cp.state = RepoCheckpointState::PausedConflict;
                        repo_cp.issues.clear();
                    } else if repo_cp.new_target_oid.is_some() {
                        repo_cp.state = RepoCheckpointState::Merged;
                        if repo_cp.push_status == PushStatus::Failed {
                            repo_cp.push_status = PushStatus::NotRequested;
                        }
                        repo_cp.issues.clear();
                    }
                }
            }
        }
    }

    // Phase 1a: Pre-check that ALL in-scope `PausedConflict` repos match our paused operation,
    // have zero remaining unmerged files, AND have zero conflict markers in staged index blobs.
    let cp_fallback_target_1a = cp_state.target.clone();
    let mut still_unmerged = false;
    for repo_cp in &mut cp_state.repos {
        if repo_cp.state != RepoCheckpointState::PausedConflict || !is_in_scope(&repo_cp.name) {
            continue;
        }
        let repo_target = repo_cp.effective_target(&cp_fallback_target_1a).to_string();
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
        match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
            Ok(st) => {
                if let Err(issue) =
                    verify_paused_operation_ownership(&git_repo, repo_cp, &repo_target, &st)
                {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.clear();
                    repo_cp.issues.push(issue);
                    continue;
                }
                if !st.unmerged_files.is_empty() {
                    still_unmerged = true;
                    union_conflict_files(&mut repo_cp.original_conflict_files, &st.unmerged_files);
                    repo_cp.conflict_files = st.unmerged_files.clone();
                    repo_cp.issues.clear();
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::MergeConflict,
                            format!(
                                "repository `{}` still has {} unresolved conflict file(s)",
                                repo_cp.name,
                                st.unmerged_files.len()
                            ),
                        )
                        .with_files(st.unmerged_files),
                    );
                    continue;
                }
                let mut files_to_scan = Vec::new();
                union_conflict_files(&mut files_to_scan, &repo_cp.original_conflict_files);
                union_conflict_files(&mut files_to_scan, &repo_cp.conflict_files);
                let in_progress = matches!(
                    st.in_progress,
                    Some(InProgressOp::Merging | InProgressOp::Rebasing)
                );
                let marker_hits = if in_progress {
                    union_conflict_files(&mut files_to_scan, &st.staged_files);
                    find_conflict_markers_in_git(&git_repo, &files_to_scan, None)
                } else {
                    let target_ref = format!("refs/heads/{repo_target}");
                    match git_repo.resolve_commit(&target_ref) {
                        Ok(target_oid) => {
                            if let Some(prev_str) = &repo_cp.prev_target_oid
                                && let Ok(prev_oid) = Oid::parse(prev_str)
                                && let Ok((_, changed)) =
                                    git_repo.diff_numstat_between(&prev_oid, &target_oid)
                            {
                                union_conflict_files(&mut files_to_scan, &changed);
                            }
                            find_conflict_markers_in_git(
                                &git_repo,
                                &files_to_scan,
                                Some(target_oid.as_str()),
                            )
                        }
                        Err(_) => Vec::new(),
                    }
                };
                if !marker_hits.is_empty() {
                    still_unmerged = true;
                    let hit_files: Vec<String> =
                        marker_hits.iter().map(|(f, _)| f.clone()).collect();
                    let hit_locs: Vec<String> = marker_hits
                        .iter()
                        .map(|(f, line)| format!("{f}:{line}"))
                        .collect();
                    union_conflict_files(&mut repo_cp.original_conflict_files, &hit_files);
                    repo_cp.conflict_files = hit_files.clone();
                    repo_cp.issues.clear();
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::DiffCheckFailed,
                            format!(
                                "conflict markers remain in `{}`: {}",
                                repo_cp.name,
                                hit_locs.join(", ")
                            ),
                        )
                        .with_files(hit_files),
                    );
                } else {
                    // This repo's conflicts are resolved (even if another repo still has conflicts).
                    repo_cp.conflict_files.clear();
                    repo_cp.issues.clear();
                }
            }
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    if still_unmerged {
        if !opts.dry_run {
            cp_state.resumable = true;
            cp_state.status = OverallStatus::PausedForIntervention;
            save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;
        }

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "resume".to_string(),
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
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Read-only `--dry-run` planning path: zero Git writes, zero checkpoint/history writes.
    if opts.dry_run {
        let mut reports = Vec::with_capacity(cp_state.repos.len());
        let mut had_failure = false;

        for (idx, repo_cp) in cp_state.repos.iter().enumerate() {
            let repo_target = repo_cp.effective_target(&cp_state.target).to_string();
            let mut r = RepoReport::new(
                repo_cp.name.clone(),
                repo_cp.path.clone(),
                repo_cp.push_tier,
                RepoAction::Skipped,
            );
            r.before = before_snaps.get(idx).cloned();
            r.after = r.before.clone();
            r.merge_mode = repo_cp.merge_mode;
            r.push_status = repo_cp.push_status;
            r.prev_target_oid = repo_cp.prev_target_oid.clone();
            r.new_target_oid = repo_cp.new_target_oid.clone();
            r.issues = repo_cp.issues.clone();

            if !is_in_scope(&repo_cp.name) {
                r.action = RepoAction::Skipped;
                r.detail = Some("excluded by filter".to_string());
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
                continue;
            }

            match repo_cp.state {
                RepoCheckpointState::PausedConflict => {
                    let mut validated_ok = true;
                    if let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner))
                        && let Ok(st) = repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
                        && st.in_progress.is_none()
                    {
                        let target_ref = format!("refs/heads/{repo_target}");
                        match git_repo.resolve_commit(&target_ref) {
                            Ok(new_oid) => {
                                let parents = git_repo
                                    .commit_parents(new_oid.as_str())
                                    .unwrap_or_default();
                                if let Err(issue) = validate_resolved_conflict_commit(
                                    &git_repo,
                                    &cp_state,
                                    repo_cp,
                                    &repo_target,
                                    repo_cp.paused_in_rebase,
                                    &new_oid,
                                    &parents,
                                ) {
                                    validated_ok = false;
                                    had_failure = true;
                                    r.action = RepoAction::Failed;
                                    r.issues.push(issue);
                                }
                            }
                            Err(err) => {
                                validated_ok = false;
                                had_failure = true;
                                r.action = RepoAction::Failed;
                                r.issues
                                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                            }
                        }
                    }
                    if validated_ok {
                        r.action = RepoAction::Planned;
                        r.detail = Some(if cp_state.push_intent {
                            format!("would continue resolution on `{repo_target}` and push")
                        } else {
                            format!("would continue resolution on `{repo_target}`")
                        });
                    }
                }
                RepoCheckpointState::Pending => {
                    r.action = RepoAction::Planned;
                    r.detail = Some(if cp_state.push_intent {
                        format!("would merge into `{repo_target}` and push")
                    } else {
                        format!("would merge into `{repo_target}`")
                    });
                }
                RepoCheckpointState::Merged => {
                    let needs_push = cp_state.push_intent
                        && !repo_cp.push_declined
                        && !matches!(
                            repo_cp.push_status,
                            PushStatus::Pushed
                                | PushStatus::RebasedAndPushed
                                | PushStatus::SkippedNoRemote
                                | PushStatus::SkippedUpToDate
                        );
                    if needs_push {
                        let mut push_blocked = false;
                        match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
                            Ok(git_repo) => {
                                let target_ref = format!("refs/heads/{repo_target}");
                                match git_repo.resolve_commit(&target_ref) {
                                    Ok(cur_oid) => {
                                        if repo_cp.new_target_oid.as_deref()
                                            != Some(cur_oid.as_str())
                                            || repo_cp.validated_push_oid.as_deref()
                                                != Some(cur_oid.as_str())
                                        {
                                            let mut scan_files = Vec::new();
                                            union_conflict_files(
                                                &mut scan_files,
                                                &repo_cp.original_conflict_files,
                                            );
                                            union_conflict_files(
                                                &mut scan_files,
                                                &repo_cp.changed_files,
                                            );
                                            if let Some(base_str) = repo_cp
                                                .remote_target_oid
                                                .as_deref()
                                                .or(repo_cp.prev_target_oid.as_deref())
                                                && let Ok(base_oid) = Oid::parse(base_str)
                                                && let Ok((_, files)) = git_repo
                                                    .diff_numstat_between(&base_oid, &cur_oid)
                                            {
                                                union_conflict_files(&mut scan_files, &files);
                                            }
                                            let marker_hits = find_conflict_markers_in_git(
                                                &git_repo,
                                                &scan_files,
                                                Some(cur_oid.as_str()),
                                            );
                                            if !marker_hits.is_empty() {
                                                push_blocked = true;
                                                had_failure = true;
                                                r.action = RepoAction::Failed;
                                                let hit_files: Vec<String> = marker_hits
                                                    .iter()
                                                    .map(|(f, _)| f.clone())
                                                    .collect();
                                                let hit_locs: Vec<String> = marker_hits
                                                    .iter()
                                                    .map(|(f, line)| format!("{f}:{line}"))
                                                    .collect();
                                                r.issues.push(
                                                    Issue::error(
                                                        IssueCode::DiffCheckFailed,
                                                        format!(
                                                            "conflict markers remain in `{}`: {}",
                                                            repo_cp.name,
                                                            hit_locs.join(", ")
                                                        ),
                                                    )
                                                    .with_files(hit_files),
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        push_blocked = true;
                                        had_failure = true;
                                        r.action = RepoAction::Failed;
                                        r.issues.push(Issue::error(
                                            IssueCode::CommandFailed,
                                            format!(
                                                "refusing to push `{repo_target}` in `{}`: local target branch is missing ({err})",
                                                repo_cp.name
                                            ),
                                        ));
                                    }
                                }
                            }
                            Err(err) => {
                                push_blocked = true;
                                had_failure = true;
                                r.action = RepoAction::Failed;
                                r.issues
                                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                            }
                        }
                        if !push_blocked {
                            r.action = RepoAction::Planned;
                            r.detail =
                                Some(format!("would push `{repo_target}` to {}", repo_cp.remote));
                        }
                    } else {
                        r.action = RepoAction::Skipped;
                        r.detail = Some("already completed".to_string());
                    }
                }
                RepoCheckpointState::Failed => {
                    had_failure = true;
                    r.action = RepoAction::Failed;
                }
                RepoCheckpointState::Blocked => {
                    r.action = RepoAction::Blocked;
                }
                RepoCheckpointState::Skipped => {
                    let needs_ahead_push = cp_state.push_intent
                        && !repo_cp.push_declined
                        && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                        && repo_cp.ahead_of_remote
                        && !matches!(
                            repo_cp.push_status,
                            PushStatus::Pushed
                                | PushStatus::RebasedAndPushed
                                | PushStatus::SkippedNoRemote
                                | PushStatus::SkippedUpToDate
                        );
                    if needs_ahead_push {
                        let target_ref = format!("refs/heads/{repo_target}");
                        match GitRepo::open(&repo_cp.path, RunnerRef(runner))
                            .and_then(|gr| gr.resolve_commit(&target_ref))
                        {
                            Ok(_) => {
                                r.action = RepoAction::Planned;
                                r.detail = Some(format!(
                                    "would push `{repo_target}` to {}",
                                    repo_cp.remote
                                ));
                            }
                            Err(err) => {
                                had_failure = true;
                                r.action = RepoAction::Failed;
                                r.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "refusing to push `{repo_target}` in `{}`: local target branch is missing ({err})",
                                        repo_cp.name
                                    ),
                                ));
                            }
                        }
                    } else {
                        r.action = RepoAction::Skipped;
                        r.detail = Some("skipped".to_string());
                    }
                }
                RepoCheckpointState::Aborted => {
                    r.action = RepoAction::Skipped;
                    r.detail = Some("skipped".to_string());
                }
            }

            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }

        let outcome = if had_failure {
            (OverallStatus::Failed, 1)
        } else {
            (OverallStatus::Planned, 0)
        };
        let mut dry_issues = Vec::new();
        if !cp_state.remaining_steps.is_empty() {
            let step_desc: Vec<String> = cp_state
                .remaining_steps
                .iter()
                .map(|s| format!("{} -> {}", s.from, s.to))
                .collect();
            dry_issues.push(Issue::info(
                IssueCode::CommandFailed,
                format!(
                    "remaining flow step(s) after this step: {}",
                    step_desc.join(", ")
                ),
            ));
        }
        let mut report = finish_report(
            "resume",
            run_id.clone(),
            ws_summary,
            reports,
            dry_issues,
            outcome,
            sink,
        );
        report.checkpoint = Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: true,
        });
        return Ok(report);
    }

    // Phase 1b: Finalize & validate each in-scope resolved `PausedConflict` repo BEFORE Phase 2 / Phase 3.
    let mut paused_again = false;
    let cp_snapshot_for_validation = cp_state.clone();
    for (idx, repo_cp) in cp_state.repos.iter_mut().enumerate() {
        if repo_cp.state != RepoCheckpointState::PausedConflict || !is_in_scope(&repo_cp.name) {
            continue;
        }
        if is_interrupted() {
            break;
        }
        let repo_target = repo_cp
            .effective_target(&cp_snapshot_for_validation.target)
            .to_string();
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
        let st = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
            Ok(st) => st,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };

        if let Err(issue) = verify_paused_operation_ownership(&git_repo, repo_cp, &repo_target, &st)
        {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.clear();
            repo_cp.issues.push(issue);
            continue;
        }

        let was_rebase =
            repo_cp.paused_in_rebase || matches!(st.in_progress, Some(InProgressOp::Rebasing));
        let continued_by_mgit = matches!(
            st.in_progress,
            Some(InProgressOp::Merging | InProgressOp::Rebasing)
        );

        match st.in_progress {
            Some(InProgressOp::Merging) => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "continuing merge".to_string(),
                });
                match git_repo.merge_continue(false) {
                    Ok(out) => {
                        raw_outputs_map
                            .entry(idx)
                            .or_default()
                            .push(raw_from_git_output("merge-continue", &out));
                    }
                    Err(GitError::MergeConflict { files, .. }) => {
                        paused_again = true;
                        union_conflict_files(&mut repo_cp.original_conflict_files, &files);
                        repo_cp.conflict_files = files.clone();
                        repo_cp.issues.clear();
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::MergeConflict,
                                format!(
                                    "merge --continue still has conflicts in `{}`",
                                    repo_cp.name
                                ),
                            )
                            .with_files(files),
                        );
                        continue;
                    }
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("merge-continue", &err) {
                            raw_outputs_map.entry(idx).or_default().push(raw);
                        }
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        continue;
                    }
                }
            }
            Some(InProgressOp::Rebasing) => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "continuing rebase".to_string(),
                });
                match git_repo.rebase_continue() {
                    Ok(out) => {
                        raw_outputs_map
                            .entry(idx)
                            .or_default()
                            .push(raw_from_git_output("rebase-continue", &out));
                        repo_cp.rebased_on_push_retry = true;
                    }
                    Err(GitError::RebaseConflict { files, .. }) => {
                        paused_again = true;
                        repo_cp.paused_in_rebase = true;
                        union_conflict_files(&mut repo_cp.original_conflict_files, &files);
                        repo_cp.conflict_files = files.clone();
                        repo_cp.issues.clear();
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::RebaseConflict,
                                format!(
                                    "rebase --continue hit another conflict in `{}`",
                                    repo_cp.name
                                ),
                            )
                            .with_files(files),
                        );
                        continue;
                    }
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("rebase-continue", &err) {
                            raw_outputs_map.entry(idx).or_default().push(raw);
                        }
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        continue;
                    }
                }
            }
            _ => {
                // User or IDE ended the in-progress state manually; validate target commit strictly
                // below before accepting it!
            }
        }

        let target_ref = format!("refs/heads/{repo_target}");
        match git_repo.resolve_commit(&target_ref) {
            Ok(new_oid) => {
                let parents = git_repo
                    .commit_parents(new_oid.as_str())
                    .unwrap_or_default();

                if let Err(issue) = validate_resolved_conflict_commit(
                    &git_repo,
                    &cp_snapshot_for_validation,
                    repo_cp,
                    &repo_target,
                    was_rebase,
                    &new_oid,
                    &parents,
                ) {
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.clear();
                    repo_cp.issues.push(issue);
                    continue;
                }

                if let Some(prev_str) = &repo_cp.prev_target_oid
                    && let Ok(prev_oid) = Oid::parse(prev_str)
                    && let Ok((stat, files)) = git_repo.diff_numstat_between(&prev_oid, &new_oid)
                {
                    repo_cp.diff_stat = Some(stat);
                    repo_cp.changed_files = files;
                }
                let pre_rebase_tip = repo_cp.new_target_oid.clone();
                repo_cp.execution_stage = RepoExecutionStage::Completed;
                repo_cp.new_target_oid = Some(new_oid.to_string());
                repo_cp.validated_push_oid = Some(new_oid.to_string());
                // Strictly bound `rollback_target_oid` to commits provably produced by this run:
                // - When mgit itself ran `merge --continue`, the new commit is owned by this run.
                // - When mgit ran `rebase --continue`, keep rollback ownership only if the
                //   pre-rebase tip was owned by this run.
                // - When the user manually finished the conflict in their IDE/shell before `resume`,
                //   never claim user-appended extra commits as rollbackable; only record the exact
                //   direct 2-parent merge `[prev_oid, source_oid]` (if present) or a reflog-proven
                //   rebase finish with no subsequent commits.
                if was_rebase {
                    let pre_rebase_owned = if cp_snapshot_for_validation.command == "push" {
                        pre_rebase_tip.is_some()
                            && (repo_cp.prev_target_oid == pre_rebase_tip
                                || repo_cp.rollback_target_oid == pre_rebase_tip)
                    } else {
                        repo_cp.rollback_target_oid.is_some()
                            && repo_cp.rollback_target_oid == pre_rebase_tip
                    };
                    if !pre_rebase_owned {
                        repo_cp.rollback_target_oid = None;
                    } else if continued_by_mgit {
                        repo_cp.rollback_target_oid = Some(new_oid.to_string());
                    } else {
                        let expected_onto = repo_cp
                            .rebase_onto_oid
                            .as_deref()
                            .and_then(|s| Oid::parse(s).ok())
                            .or_else(|| {
                                let remote_ref =
                                    format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
                                git_repo.resolve_commit(&remote_ref).ok()
                            });
                        let reflog_ok = matches!(
                            git_repo.latest_branch_reflog(&repo_target),
                            Ok(Some((tip, ref subj)))
                                if tip == new_oid
                                    && subj.starts_with("rebase")
                                    && subj.contains("finish")
                        );
                        let rebase_owned = reflog_ok
                            && expected_onto.as_ref().is_some_and(|r_oid| {
                                let contains_onto =
                                    git_repo.is_ancestor(r_oid, &new_oid).unwrap_or(false);
                                if !contains_onto {
                                    return false;
                                }
                                let base_tip = if cp_snapshot_for_validation.command == "push" {
                                    repo_cp.prev_target_oid.as_deref()
                                } else {
                                    pre_rebase_tip.as_deref()
                                };
                                let Some(base_tip_str) = base_tip else {
                                    return false;
                                };
                                let expected_count = git_repo
                                    .rev_list_count_between(r_oid.as_str(), base_tip_str)
                                    .unwrap_or(0);
                                let actual_count = git_repo
                                    .rev_list_count_between(r_oid.as_str(), new_oid.as_str())
                                    .unwrap_or(usize::MAX);
                                if actual_count > expected_count {
                                    return false;
                                }
                                let Ok(orig_keys) = git_repo.commit_author_keys_in_range(&format!(
                                    "{r_oid}..{base_tip_str}"
                                )) else {
                                    return false;
                                };
                                let Ok(cur_keys) = git_repo
                                    .commit_author_keys_in_range(&format!("{r_oid}..{new_oid}"))
                                else {
                                    return false;
                                };
                                let orig_set: HashSet<(String, String)> =
                                    orig_keys.into_iter().collect();
                                cur_keys.iter().all(|k| orig_set.contains(k))
                            });
                        repo_cp.rollback_target_oid = if rebase_owned {
                            Some(new_oid.to_string())
                        } else {
                            None
                        };
                    }
                } else if continued_by_mgit {
                    repo_cp.rollback_target_oid = Some(new_oid.to_string());
                } else {
                    let prev_oid = repo_cp
                        .prev_target_oid
                        .as_deref()
                        .and_then(|s| Oid::parse(s).ok());
                    let source_oid = repo_cp
                        .source_oid
                        .as_deref()
                        .or(repo_cp.source_ref.as_deref())
                        .and_then(|s| git_repo.resolve_commit(s).ok());
                    repo_cp.rollback_target_oid = match (prev_oid, source_oid) {
                        (Some(prev), Some(src)) => {
                            if parents.len() == 2 && parents[0] == prev && parents[1] == src {
                                Some(new_oid.to_string())
                            } else {
                                git_repo
                                    .find_direct_two_parent_merge(&prev, &new_oid, &src)
                                    .ok()
                                    .flatten()
                                    .map(|oid| oid.to_string())
                            }
                        }
                        _ => None,
                    };
                }
                repo_cp.merge_parents_count = Some(parents.len());
                repo_cp.rebased_on_push_retry = was_rebase || repo_cp.rebased_on_push_retry;
                repo_cp.paused_in_rebase = false;
                repo_cp.conflict_files.clear();
                repo_cp.issues.clear();
                repo_cp.state = RepoCheckpointState::Merged;
                if repo_cp.push_status == PushStatus::Failed {
                    repo_cp.push_status = PushStatus::NotRequested;
                }
            }
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    if paused_again {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "resume".to_string(),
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
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Halt immediately BEFORE Phase 2 merges and BEFORE Phase 3 pushes if any in-scope resolved
    // conflict failed validation (e.g. user ran `git merge --abort` instead of resolving).
    // Keep `resumable = true` so the user can fix the issue or run `mgit abort` without bricking
    // the checkpoint.
    let phase1_failed = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::Failed);
    if phase1_failed || is_interrupted() {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::Failed;
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let code = if is_interrupted() { 130 } else { 1 };
        // Checkpoint remains `resumable = true`, so suppress `mgit push` hints (which would fail
        // with `RunPaused` until the checkpoint is resumed or aborted).
        ws_summary.push_hint_repos = Some(Vec::new());
        let report = ExecutionReport {
            command: "resume".to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::Failed,
            exit_code: code,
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

    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    // Phase 2: Execute any remaining in-scope `Pending` repos from the checkpoint.
    let pending_items: Vec<(usize, RepoCheckpoint, String)> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state == RepoCheckpointState::Pending && is_in_scope(&c.name))
        .map(|(idx, c)| {
            let repo_target = c.effective_target(&cp_state.target).to_string();
            (idx, c.clone(), repo_target)
        })
        .collect();

    if !pending_items.is_empty() {
        let source = cp_state.source.clone();
        let strategy = cp_state.merge_strategy;
        let ws_root = loaded.workspace_root.clone();
        let results = parallel_map(
            &pending_items,
            cp_state.concurrency,
            |(idx, repo_cp, repo_target)| {
                let (updated, raws) = execute_repo_merge(
                    repo_cp.clone(),
                    &source,
                    repo_target,
                    strategy,
                    &ws_root,
                    runner,
                    sink,
                );
                (*idx, updated, raws)
            },
        );
        for (idx, updated, raws) in results {
            cp_state.repos[idx] = updated;
            if !raws.is_empty() {
                raw_outputs_map.entry(idx).or_default().extend(raws);
            }
        }
    }

    let hit_conflict = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::PausedConflict);
    if hit_conflict {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "resume".to_string(),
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

    // Refresh current target OIDs for in-scope push-eligible repos so user amendments or fixup
    // commits made after a push rejection (e.g., hook rejected commit message) are pushed cleanly,
    // and mark remote-less repos as `SkippedNoRemote` so they never lock the workspace.
    if cp_state.push_intent {
        for repo_cp in &mut cp_state.repos {
            if !is_in_scope(&repo_cp.name) || repo_cp.push_declined {
                continue;
            }
            let is_push_candidate = (repo_cp.state == RepoCheckpointState::Merged
                || (repo_cp.state == RepoCheckpointState::Skipped
                    && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                    && repo_cp.ahead_of_remote))
                && !matches!(
                    repo_cp.push_status,
                    PushStatus::Pushed
                        | PushStatus::RebasedAndPushed
                        | PushStatus::SkippedNoRemote
                        | PushStatus::SkippedUpToDate
                );
            if !is_push_candidate {
                continue;
            }
            let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
                Ok(r) => r,
                Err(err) => {
                    repo_cp.validated_push_oid = None;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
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
            let repo_target = repo_cp.effective_target(&cp_state.target).to_string();
            let target_ref = format!("refs/heads/{repo_target}");
            let cur_oid = match git_repo.resolve_commit(&target_ref) {
                Ok(oid) => oid,
                Err(err) => {
                    repo_cp.validated_push_oid = None;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "refusing to push `{repo_target}` in `{}`: local target branch does not exist ({err})",
                            repo_cp.name
                        ),
                    ));
                    continue;
                }
            };
            if repo_cp.new_target_oid.as_deref() != Some(cur_oid.as_str())
                || repo_cp.validated_push_oid.as_deref() != Some(cur_oid.as_str())
            {
                let valid_update = if cp_state.command == "push" {
                    true
                } else {
                    let prev_ok = repo_cp
                        .prev_target_oid
                        .as_deref()
                        .and_then(|s| Oid::parse(s).ok())
                        .is_none_or(|prev| git_repo.is_ancestor(&prev, &cur_oid).unwrap_or(false));
                    let src_ok = repo_cp
                        .source_oid
                        .as_deref()
                        .or(repo_cp.source_ref.as_deref())
                        .and_then(|s| git_repo.resolve_commit(s).ok())
                        .is_none_or(|src| git_repo.is_ancestor(&src, &cur_oid).unwrap_or(false));
                    prev_ok && src_ok
                };
                if valid_update {
                    // Compute candidate diff/files first WITHOUT accepting `cur_oid` into
                    // `new_target_oid` / `validated_push_oid` until conflict-marker validation passes.
                    let mut candidate_ahead = repo_cp.ahead_commits;
                    let mut candidate_stat = repo_cp.diff_stat;
                    let mut candidate_files = repo_cp.changed_files.clone();
                    if repo_cp.state == RepoCheckpointState::Skipped
                        && repo_cp.ahead_of_remote
                        && repo_cp.remote_target_oid.is_none()
                    {
                        match git_repo.unpushed_remote_ahead_stats(&repo_cp.remote, &cur_oid) {
                            Ok((commits, stat, files)) => {
                                candidate_ahead = commits.max(1);
                                candidate_stat = Some(stat);
                                candidate_files = files;
                            }
                            Err(_) => {
                                candidate_ahead = 1;
                            }
                        }
                    } else {
                        let base = repo_cp
                            .remote_target_oid
                            .as_deref()
                            .or(repo_cp.prev_target_oid.as_deref());
                        if let Some(base_str) = base
                            && let Ok(base_oid) = Oid::parse(base_str)
                        {
                            candidate_ahead = git_repo
                                .rev_list_count_between(base_oid.as_str(), cur_oid.as_str())
                                .unwrap_or(1)
                                .max(1);
                            if let Ok((stat, files)) =
                                git_repo.diff_numstat_between(&base_oid, &cur_oid)
                            {
                                candidate_stat = Some(stat);
                                candidate_files = files;
                            }
                        }
                    }
                    let mut scan_files = Vec::new();
                    union_conflict_files(&mut scan_files, &repo_cp.original_conflict_files);
                    union_conflict_files(&mut scan_files, &repo_cp.changed_files);
                    union_conflict_files(&mut scan_files, &candidate_files);
                    let marker_hits = find_conflict_markers_in_git(
                        &git_repo,
                        &scan_files,
                        Some(cur_oid.as_str()),
                    );
                    if !marker_hits.is_empty() {
                        let hit_files: Vec<String> =
                            marker_hits.iter().map(|(f, _)| f.clone()).collect();
                        let hit_locs: Vec<String> = marker_hits
                            .iter()
                            .map(|(f, line)| format!("{f}:{line}"))
                            .collect();
                        if repo_cp.validated_push_oid.as_deref() == Some(cur_oid.as_str()) {
                            repo_cp.validated_push_oid = None;
                        }
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp.push_status = PushStatus::Failed;
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::DiffCheckFailed,
                                format!(
                                    "conflict markers remain in `{}`: {}",
                                    repo_cp.name,
                                    hit_locs.join(", ")
                                ),
                            )
                            .with_files(hit_files),
                        );
                    } else {
                        // Refresh only the push candidate OID after validation passes; never
                        // overwrite `rollback_target_oid`.
                        repo_cp.new_target_oid = Some(cur_oid.to_string());
                        repo_cp.validated_push_oid = Some(cur_oid.to_string());
                        repo_cp.ahead_commits = candidate_ahead;
                        repo_cp.diff_stat = candidate_stat;
                        repo_cp.changed_files = candidate_files;
                    }
                } else {
                    repo_cp.validated_push_oid = None;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "refusing to push `{repo_target}` in `{}`: branch tip {} does not contain required source/base commit",
                            repo_cp.name,
                            cur_oid.short()
                        ),
                    ));
                }
            }
        }
    }

    // Verify merge commit invariants BEFORE pushing any repo to remote.
    let scope_opt = has_explicit_filter.then_some(&filtered_names);
    if cp_state.command != "push" {
        verify_pre_push_merge_invariants(&mut cp_state, scope_opt, runner);
    }

    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    // Phase 3: Push in-scope merged/ahead repos not yet pushed if `push_intent` is true.
    let has_failed_before_push = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::Failed);

    let mut paused_on_push = false;
    let mut interrupted_on_push = false;
    let mut declined_push = false;
    let mut interrupted_at_confirm = false;
    if cp_state.push_intent && !has_failed_before_push && !is_interrupted() {
        let eligible: Vec<usize> = cp_state
            .repos
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                is_in_scope(&c.name)
                    && !c.push_declined
                    && (c.state == RepoCheckpointState::Merged
                        || (c.state == RepoCheckpointState::Skipped
                            && c.skip_reason == Some(IssueCode::AlreadyMerged)
                            && c.ahead_of_remote))
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    )
            })
            .map(|(i, _)| i)
            .collect();

        if !eligible.is_empty() {
            let unconfirmed: Vec<usize> = eligible
                .iter()
                .copied()
                .filter(|&i| {
                    let r = &cp_state.repos[i];
                    r.new_target_oid.is_none()
                        || r.confirmed_push_oid.as_deref() != r.new_target_oid.as_deref()
                })
                .collect();

            let should_push_now = if opts.yes || opts.non_interactive || unconfirmed.is_empty() {
                if opts.yes || opts.non_interactive {
                    for &i in &eligible {
                        cp_state.repos[i].confirmed_push_oid =
                            cp_state.repos[i].new_target_oid.clone();
                        cp_state.repos[i].push_declined = false;
                    }
                }
                true
            } else {
                let preview_reports = snapshot_reports_from_checkpoint(
                    &cp_state,
                    &loaded.workspace_root,
                    &before_snaps,
                    &empty_compare,
                    &raw_outputs_map,
                    runner,
                    sink,
                    false,
                );
                sink.emit(CoreEvent::PrePushPreview(preview_reports));
                let push_names: Vec<&str> = unconfirmed
                    .iter()
                    .map(|&i| cp_state.repos[i].name.as_str())
                    .collect();
                let target_label = &cp_state.target;
                let prompt = if unconfirmed.len() <= 4 {
                    format!("Push `{target_label}` in {}?", push_names.join(", "))
                } else {
                    format!("Push `{target_label}` in {} repos?", unconfirmed.len())
                };
                match interaction.confirm(&prompt, true) {
                    Ok(true) => {
                        for &i in &unconfirmed {
                            cp_state.repos[i].confirmed_push_oid =
                                cp_state.repos[i].new_target_oid.clone();
                            cp_state.repos[i].push_declined = false;
                        }
                        true
                    }
                    Ok(false) => {
                        declined_push = true;
                        for &i in &eligible {
                            cp_state.repos[i].push_declined = true;
                        }
                        false
                    }
                    Err(InteractionError::Cancelled) => {
                        declined_push = true;
                        for &i in &eligible {
                            cp_state.repos[i].push_declined = true;
                        }
                        sink.emit(CoreEvent::Warning(
                            "push confirmation cancelled; keeping local merges and restoring worktrees"
                                .to_string(),
                        ));
                        false
                    }
                    Err(InteractionError::Interrupted) => {
                        declined_push = true;
                        interrupted_at_confirm = true;
                        false
                    }
                    Err(err) => return Err(CoreError::Interaction(err)),
                }
            };

            if should_push_now {
                let target_branches: Vec<String> = cp_state
                    .repos
                    .iter()
                    .map(|c| c.effective_target(&cp_state.target).to_string())
                    .collect();
                let push_outcome = execute_tiered_push(
                    &mut cp_state.repos,
                    &target_branches,
                    &eligible,
                    &loaded.workspace_root,
                    TieredPushParams {
                        merge_strategy: cp_state.merge_strategy,
                        rejected_push: cp_state.rejected_push,
                        tier_delay_secs: cp_state.tier_delay_secs,
                        concurrency: cp_state.concurrency,
                        set_upstream: cp_state.set_upstream,
                        dry_run: false,
                        require_remote: false,
                    },
                    runner,
                    sink,
                );

                for (idx, raws) in push_outcome.raw_outputs_by_index {
                    raw_outputs_map.entry(idx).or_default().extend(raws);
                }
                paused_on_push = push_outcome.paused_for_conflict;
                interrupted_on_push = push_outcome.interrupted;
            }
        }
    }

    if paused_on_push {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "resume".to_string(),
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

    // Phase 4: Universal State Conservation & Invariant Verification.
    let source = cp_state.source.clone();
    let restore_policy = cp_state.restore_policy;
    restore_switched_worktrees(
        &mut cp_state.repos,
        &source,
        restore_policy,
        scope_opt,
        runner,
        sink,
    );

    let was_interrupted = interrupted_at_confirm || interrupted_on_push || is_interrupted();
    if cp_state.command != "push" && !was_interrupted {
        verify_merge_invariants(&mut cp_state, scope_opt, runner);
    }

    let has_any_failure = cp_state.repos.iter().any(|c| {
        is_in_scope(&c.name)
            && (c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed)
    });
    let has_remaining_paused_conflict = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict);

    // Keep checkpoint resumable whenever ANY repo failed, was interrupted, or remains unfinished
    // (including repos outside a subset `--repos`/`--exclude` filter, even if the user declined
    // pushing the currently selected subset!).
    let still_incomplete = was_interrupted
        || has_any_failure
        || cp_state.repos.iter().any(|c| {
            matches!(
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
                    ))
        });

    let (final_status, exit_code) = if was_interrupted {
        (OverallStatus::Failed, 130)
    } else if has_any_failure {
        (OverallStatus::Failed, 1)
    } else if has_remaining_paused_conflict {
        (OverallStatus::PausedForIntervention, 2)
    } else {
        (OverallStatus::Succeeded, 0)
    };

    cp_state.resumable = still_incomplete;
    cp_state.status = final_status;
    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    if exit_code == 0 && !cp_state.target.is_empty() {
        if !cp_state.source.is_empty() {
            loaded.config.state.record_used_branch(&cp_state.source);
            loaded.config.state.last_source = Some(cp_state.source.clone());
        }
        loaded.config.state.record_used_branch(&cp_state.target);
        loaded.config.state.last_target = Some(cp_state.target.clone());
        save_state_if_v5(&loaded)?;
    }

    // If this run was an earlier step of a multi-step `--flow`, succeeded cleanly with all repos
    // complete (including after partial-filter completion), and user did not decline push,
    // continue executing the persisted `remaining_steps` in order — excluding any aborted repos
    // and honoring interactive push confirmation!
    if exit_code == 0 && !still_incomplete && !declined_push && !cp_state.remaining_steps.is_empty()
    {
        let next_steps: Vec<(String, String)> = cp_state
            .remaining_steps
            .iter()
            .map(|s| (s.from.clone(), s.to.clone()))
            .collect();
        let active_repo_names: Vec<String> = cp_state
            .repos
            .iter()
            .filter(|r| {
                r.state != RepoCheckpointState::Aborted && !r.push_declined && is_in_scope(&r.name)
            })
            .map(|r| r.name.clone())
            .collect();
        if !active_repo_names.is_empty() {
            let step1_pushed = cp_state
                .repos
                .iter()
                .filter(|r| {
                    matches!(
                        r.push_status,
                        PushStatus::Pushed | PushStatus::RebasedAndPushed
                    )
                })
                .count();
            let step1_merged = cp_state
                .repos
                .iter()
                .filter(|r| r.state == RepoCheckpointState::Merged)
                .count();
            let step1_summary = if step1_pushed > 0 {
                format!("{step1_pushed} pushed")
            } else {
                format!("{step1_merged} merged")
            };
            sink.emit(CoreEvent::Log(format!(
                "> Resumed step: {} -> {} ({step1_summary})",
                cp_state.source, cp_state.target
            )));
            let flow_filter = RepoFilter {
                profile: None,
                repos: active_repo_names,
                exclude: Vec::new(),
            };
            let flow_selected = select_repos(&loaded, &flow_filter)?;
            let next_push = if !cp_state.push_intent {
                Some(false)
            } else if opts.yes || opts.non_interactive {
                Some(true)
            } else {
                None
            };
            let flow_opts = MergeRunOptions {
                filter: flow_filter,
                from: None,
                to: None,
                flow: None,
                push: next_push,
                command_name: Some(cp_state.command.clone()),
                no_fetch: cp_state.no_fetch,
                dry_run: false,
                yes: opts.yes,
                materialize_conflicts: false,
                restore: Some(cp_state.restore_policy),
                missing_branch: cp_state.missing_branch,
                non_interactive: opts.non_interactive,
            };
            return run_merge_steps_inner(
                &mut loaded,
                &flow_selected,
                &next_steps,
                &flow_opts,
                runner,
                sink,
                interaction,
            );
        }
    }

    if still_incomplete {
        ws_summary.push_hint_repos = Some(Vec::new());
    } else {
        let unpushed_hint_repos: Vec<String> = cp_state
            .repos
            .iter()
            .filter(|c| {
                is_in_scope(&c.name)
                    && c.state == RepoCheckpointState::Merged
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    )
                    && !prior_declined.contains(&c.name)
            })
            .map(|c| c.name.clone())
            .collect();
        ws_summary.push_hint_repos =
            compute_push_hint_repos(&loaded, &ws_summary, &unpushed_hint_repos);
    }

    let reports = build_reports_from_checkpoint(
        &cp_state,
        &loaded.workspace_root,
        &before_snaps,
        &empty_compare,
        &raw_outputs_map,
        runner,
        sink,
    );
    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: "resume".to_string(),
        run_id: run_id.clone(),
        status: final_status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: Vec::new(),
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: still_incomplete,
        }),
    };

    append_history(&loaded.workspace_root, &report)?;
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}
