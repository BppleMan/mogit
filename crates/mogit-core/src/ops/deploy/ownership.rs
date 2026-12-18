use crate::checkpoint::{CheckpointState, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage};
use crate::config::{MergeStrategy, RestorePolicy};
use crate::report::{Issue, IssueCode, PushStatus};
use mogit_git::{GitRepo, GitRunner, InProgressOp, Oid, RefRelation, WorktreeStatus};
use std::collections::HashSet;

pub(crate) fn union_conflict_files(dest: &mut Vec<String>, extra: &[String]) {
    for f in extra {
        if !dest.contains(f) {
            dest.push(f.clone());
        }
    }
}

pub(crate) fn is_conflict_marker_line(line: &str, ch: u8, size: usize) -> bool {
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
pub(crate) fn find_conflict_markers_in_git<R: GitRunner>(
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

        if let Some(line_no) = first_conflict_marker_line(&content, size) {
            hits.push((rel.clone(), line_no));
        }
    }
    hits
}

pub(crate) fn first_conflict_marker_line(content: &str, size: usize) -> Option<usize> {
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
    first_hit_line
}

pub(crate) fn format_conflict_marker_issue(repo_name: &str, hits: &[(String, usize)]) -> Issue {
    let hit_files: Vec<String> = hits.iter().map(|(f, _)| f.clone()).collect();
    let hit_locs: Vec<String> = hits.iter().map(|(f, line)| format!("{f}:{line}")).collect();
    Issue::error(
        IssueCode::DiffCheckFailed,
        format!(
            "conflict markers remain in `{repo_name}`: {}",
            hit_locs.join(", ")
        ),
    )
    .with_files(hit_files)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveOpOwnership {
    None,
    OwnedMerge,
    OwnedRebase,
    Foreign(InProgressOp),
}

/// Resolves the expected rebase `onto` commit OID for a paused rebase in `repo_cp`.
pub(crate) fn resolve_expected_rebase_onto<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
) -> Option<Oid> {
    repo_cp.rebase_onto_oid.clone().or_else(|| {
        let remote_ref = format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
        git_repo.resolve_commit(&remote_ref).ok()
    })
}

/// Classifies whether an active Git operation (`MERGE_HEAD` / `rebase-merge`) in `git_repo`
/// provably belongs to `repo_cp` on `repo_target`.
pub(crate) fn classify_active_operation_ownership<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    st: &WorktreeStatus,
    repo_was_started: bool,
    require_abortable_merge_state: bool,
) -> ActiveOpOwnership {
    let Some(op) = st.in_progress else {
        return ActiveOpOwnership::None;
    };
    if !repo_was_started {
        return ActiveOpOwnership::Foreign(op);
    }

    match op {
        InProgressOp::Merging => {
            if repo_cp.paused_in_rebase {
                return ActiveOpOwnership::Foreign(op);
            }
            if require_abortable_merge_state
                && !matches!(
                    repo_cp.state,
                    RepoCheckpointState::PausedConflict
                        | RepoCheckpointState::Failed
                        | RepoCheckpointState::Pending
                )
            {
                return ActiveOpOwnership::Foreign(op);
            }
            let expected_source_oid = repo_cp
                .source_spec()
                .and_then(|s| git_repo.resolve_commit(s).ok());
            let branch_matches = st.branch.as_deref() == Some(repo_target);
            let head_matches = st.head_oid.is_some() && st.head_oid == repo_cp.prev_target_oid;
            let merge_head_matches =
                expected_source_oid.is_some() && git_repo.merge_head_oid() == expected_source_oid;
            if branch_matches && head_matches && merge_head_matches {
                ActiveOpOwnership::OwnedMerge
            } else {
                ActiveOpOwnership::Foreign(op)
            }
        }
        InProgressOp::Rebasing => {
            if !repo_cp.paused_in_rebase {
                return ActiveOpOwnership::Foreign(op);
            }
            let local_target_ref = format!("refs/heads/{repo_target}");
            let expected_orig = repo_cp
                .new_target_oid
                .as_ref()
                .or(repo_cp.prev_target_oid.as_ref());
            let expected_onto = resolve_expected_rebase_onto(git_repo, repo_cp, repo_target);
            let matches =
                git_repo
                    .rebase_state_identity()
                    .is_some_and(|(head_name, orig, onto)| {
                        head_name.as_deref() == Some(local_target_ref.as_str())
                            && orig.is_some()
                            && orig.as_ref() == expected_orig
                            && onto.is_some()
                            && onto == expected_onto
                    });
            if matches {
                ActiveOpOwnership::OwnedRebase
            } else {
                ActiveOpOwnership::Foreign(op)
            }
        }
        other => ActiveOpOwnership::Foreign(other),
    }
}

/// Verifies that an active in-progress merge or rebase in `git_repo` belongs to `repo_cp`
/// during `deploy --resume`.
pub(crate) fn verify_paused_operation_ownership<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    st: &WorktreeStatus,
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

    match classify_active_operation_ownership(git_repo, repo_cp, repo_target, st, true, false) {
        ActiveOpOwnership::None
        | ActiveOpOwnership::OwnedMerge
        | ActiveOpOwnership::OwnedRebase => Ok(()),
        ActiveOpOwnership::Foreign(InProgressOp::Merging) => {
            let detail = if repo_cp.paused_in_rebase {
                format!(
                    "active merge in `{}` does not match paused rebase in this run; refusing to continue user operation",
                    repo_cp.name
                )
            } else {
                format!(
                    "active merge in `{}` does not match paused run on `{repo_target}`; refusing to continue user merge",
                    repo_cp.name
                )
            };
            Err(Issue::error(IssueCode::ActiveOperationInProgress, detail))
        }
        ActiveOpOwnership::Foreign(InProgressOp::Rebasing) => {
            let detail = if !repo_cp.paused_in_rebase {
                format!(
                    "active rebase in `{}` does not match paused merge in this run; refusing to continue user rebase",
                    repo_cp.name
                )
            } else {
                format!(
                    "active rebase in `{}` does not match paused rebase on `{repo_target}`; refusing to continue user rebase",
                    repo_cp.name
                )
            };
            Err(Issue::error(IssueCode::ActiveOperationInProgress, detail))
        }
        ActiveOpOwnership::Foreign(other) => Err(Issue::error(
            IssueCode::ActiveOperationInProgress,
            format!(
                "repository `{}` has unrelated in-progress operation ({other:?})",
                repo_cp.name
            ),
        )),
    }
}

/// Returns `true` if `pre_rebase_tip` was provably created/owned by this checkpoint run.
pub(crate) fn is_pre_rebase_tip_owned(
    allow_prev_target_match: bool,
    prev_target_oid: Option<&Oid>,
    rollback_target_oid: Option<&Oid>,
    pre_rebase_tip: Option<&Oid>,
) -> bool {
    let Some(tip) = pre_rebase_tip else {
        return false;
    };
    if allow_prev_target_match {
        prev_target_oid == Some(tip) || rollback_target_oid == Some(tip)
    } else {
        rollback_target_oid == Some(tip)
    }
}

/// Verifies via reflog (`rebase...finish`), commit count, and non-merge author keys that
/// `new_oid` was produced solely by finishing the paused rebase onto `onto_oid` from `base_tip_oid`
/// without any user-appended commits.
pub(crate) fn verify_reflog_rebase_finish_ownership<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_target: &str,
    onto_oid: &Oid,
    base_tip_oid: &Oid,
    new_oid: &Oid,
) -> bool {
    if !git_repo.is_ancestor(onto_oid, new_oid).unwrap_or(false) {
        return false;
    }
    let reflog_ok = matches!(
        git_repo.latest_branch_reflog(repo_target),
        Ok(Some((tip, ref subj)))
            if &tip == new_oid && subj.starts_with("rebase") && subj.contains("finish")
    );
    if !reflog_ok {
        return false;
    }
    let expected_count = git_repo
        .rev_list_count_between(onto_oid.as_str(), base_tip_oid.as_str())
        .unwrap_or(0);
    let actual_count = git_repo
        .rev_list_count_between(onto_oid.as_str(), new_oid.as_str())
        .unwrap_or(usize::MAX);
    if actual_count > expected_count {
        return false;
    }
    let Ok(orig_keys) =
        git_repo.commit_author_keys_in_range(&format!("{onto_oid}..{base_tip_oid}"))
    else {
        return false;
    };
    let Ok(cur_keys) = git_repo.commit_author_keys_in_range(&format!("{onto_oid}..{new_oid}"))
    else {
        return false;
    };
    let orig_set: HashSet<(String, String)> = orig_keys.into_iter().collect();
    cur_keys.iter().all(|k| orig_set.contains(k))
}

pub(crate) fn validate_resolved_conflict_commit<R: GitRunner>(
    git_repo: &GitRepo<R>,
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    was_rebase: bool,
    new_oid: &Oid,
    parents: &[Oid],
) -> Result<(), Issue> {
    if was_rebase || cp_state.is_legacy_push_command() {
        let remote_ref = format!("refs/remotes/{}/{repo_target}", repo_cp.remote);
        let Some(onto_oid) = resolve_expected_rebase_onto(git_repo, repo_cp, repo_target) else {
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
            Err(err) => return Err(Issue::error(IssueCode::CommandFailed, err.to_string())),
        }
        if new_oid == &onto_oid {
            let source_already_in_onto = !cp_state.is_legacy_push_command()
                && repo_cp
                    .source_oid
                    .as_ref()
                    .is_some_and(|src| git_repo.is_ancestor(src, &onto_oid).unwrap_or(false));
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
        if !cp_state.is_legacy_push_command()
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

    if let Some(source_check) = repo_cp.source_spec() {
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
            Err(err) => return Err(Issue::error(IssueCode::CommandFailed, err.to_string())),
        }
    }

    if let Some(prev_oid) = repo_cp.prev_target_oid.as_ref() {
        if new_oid == prev_oid {
            return Err(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "conflict resolution incomplete in `{}`: `{repo_target}` is still at pre-merge commit {}",
                    repo_cp.name,
                    prev_oid.short()
                ),
            ));
        }
        if !matches!(git_repo.is_ancestor(prev_oid, new_oid), Ok(true)) {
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
    }

    if cp_state.merge_strategy == MergeStrategy::NoFf && parents.len() != 2 {
        let has_merge_in_range = repo_cp.prev_target_oid.as_ref().is_some_and(|prev| {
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

/// Verifies merge commit parents and source-commit containment BEFORE pushing to remotes.
pub(crate) fn verify_pre_push_merge_invariants<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    scope: Option<&HashSet<String>>,
    runner: &R,
) {
    let push_intent = cp_state.push_intent;
    let merge_strategy = cp_state.merge_strategy;
    let fallback_target = cp_state.target.clone();

    for repo_cp in &mut cp_state.repos {
        if scope.is_some_and(|allowed| !allowed.contains(&repo_cp.name))
            || repo_cp.state == RepoCheckpointState::Aborted
        {
            continue;
        }
        let is_pushable_skip = repo_cp.state == RepoCheckpointState::Skipped
            && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && (repo_cp.ahead_of_remote || repo_cp.noop_push);
        if repo_cp.state != RepoCheckpointState::Merged && !is_pushable_skip {
            continue;
        }
        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                if push_intent {
                    repo_cp.push_status = PushStatus::Failed;
                }
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let repo_target = repo_cp.effective_target(&fallback_target).to_string();
        let target_ref = format!("refs/heads/{repo_target}");

        if let Err(err) = git_repo.resolve_commit(&target_ref) {
            repo_cp.state = RepoCheckpointState::Failed;
            if push_intent {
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

        if is_pushable_skip {
            verify_source_containment(&git_repo, repo_cp, &repo_target, &target_ref, true);
            continue;
        }

        if let Some(new_oid) = repo_cp.new_target_oid.clone()
            && let Ok(parents) = git_repo.commit_parents(new_oid.as_str())
        {
            repo_cp.merge_parents_count = Some(parents.len());
            if merge_strategy == MergeStrategy::NoFf && parents.len() != 2 {
                let has_merge_in_range = repo_cp.prev_target_oid.as_ref().is_some_and(|prev| {
                    git_repo
                        .has_two_parent_merge_between(prev, &new_oid)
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

        if !repo_cp.rebased_on_push_retry {
            verify_source_containment(&git_repo, repo_cp, &repo_target, &target_ref, push_intent);
        }
    }
}

fn verify_source_containment<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    repo_target: &str,
    target_ref: &str,
    mark_push_failed: bool,
) {
    let Some(source_check) = repo_cp.source_spec().map(ToString::to_string) else {
        return;
    };
    match git_repo.compare_refs(&source_check, target_ref) {
        Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }) => {}
        Ok(_) => {
            repo_cp.state = RepoCheckpointState::Failed;
            if mark_push_failed {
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
            if mark_push_failed {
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

/// Verifies post-run merge invariants plus `RestorePolicy::Original` branch conservation.
pub(crate) fn verify_merge_invariants<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    scope: Option<&HashSet<String>>,
    runner: &R,
) {
    verify_pre_push_merge_invariants(cp_state, scope, runner);

    for repo_cp in &mut cp_state.repos {
        if scope.is_some_and(|allowed| !allowed.contains(&repo_cp.name))
            || repo_cp.state == RepoCheckpointState::Aborted
            || !repo_cp.switched_worktree
            || repo_cp.initial_branch.is_none()
        {
            continue;
        }
        let Ok(git_repo) = GitRepo::open(&repo_cp.path, runner) else {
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

#[cfg(test)]
mod tests {
    use super::{
        first_conflict_marker_line, format_conflict_marker_issue, is_conflict_marker_line,
        is_pre_rebase_tip_owned, union_conflict_files,
    };
    use crate::report::IssueCode;
    use mogit_git::Oid;

    #[test]
    fn conflict_marker_scanner_honors_custom_size_exact_equals_and_crlf() {
        assert!(is_conflict_marker_line("<<<<<<< HEAD", b'<', 7));
        assert!(is_conflict_marker_line("=======", b'=', 7));
        assert!(!is_conflict_marker_line("======= trailing", b'=', 7));
        assert!(!is_conflict_marker_line("<<<<<<<< extra", b'<', 7));
        assert!(is_conflict_marker_line("<<<<<<<<<<< custom", b'<', 11));

        let clean_md = "# Heading\n=======\nNormal markdown setext underline without open marker\n";
        assert_eq!(first_conflict_marker_line(clean_md, 7), None);

        let crlf_conflict = "ok\r\n<<<<<<< HEAD\r\nours\r\n=======\r\ntheirs\r\n>>>>>>> feat\r\n";
        assert_eq!(first_conflict_marker_line(crlf_conflict, 7), Some(2));
    }

    #[test]
    fn union_and_format_conflict_marker_issue_deduplicates_files() {
        let mut files = vec!["a.rs".to_string()];
        union_conflict_files(&mut files, &["a.rs".to_string(), "b.rs".to_string()]);
        assert_eq!(files, vec!["a.rs", "b.rs"]);

        let issue = format_conflict_marker_issue("core", &[("src/lib.rs".to_string(), 42)]);
        assert_eq!(issue.code, IssueCode::DiffCheckFailed);
        assert!(issue.message.contains("src/lib.rs:42"));
        assert_eq!(issue.files, vec!["src/lib.rs"]);
    }

    #[test]
    fn pre_rebase_tip_ownership_distinguishes_merge_and_legacy_push() {
        let prev = Oid::parse("1111111111111111111111111111111111111111").expect("oid");
        let rb = Oid::parse("2222222222222222222222222222222222222222").expect("oid");
        let foreign = Oid::parse("3333333333333333333333333333333333333333").expect("oid");

        assert!(!is_pre_rebase_tip_owned(
            false,
            Some(&prev),
            Some(&rb),
            Some(&prev)
        ));
        assert!(is_pre_rebase_tip_owned(
            true,
            Some(&prev),
            None,
            Some(&prev)
        ));
        assert!(is_pre_rebase_tip_owned(
            false,
            Some(&prev),
            Some(&rb),
            Some(&rb)
        ));
        assert!(!is_pre_rebase_tip_owned(
            true,
            Some(&prev),
            Some(&rb),
            Some(&foreign)
        ));
    }
}
