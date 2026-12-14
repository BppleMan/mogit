use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, derive_overall_status, emit_workspace_ready, finish_report, generate_run_id,
    raw_from_git_error, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport, RepoSnap,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner, Oid};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static INDEX_RESTORE_SEQ: AtomicU64 = AtomicU64::new(0);

fn restore_index_snapshot(git_dir: &Path, prior_index: Option<&[u8]>) {
    let index_path = git_dir.join("index");
    match prior_index {
        Some(bytes) => {
            let pid = std::process::id();
            let seq = INDEX_RESTORE_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = git_dir.join(format!("index.mgit-restore.{pid}.{seq}"));
            if std::fs::write(&tmp_path, bytes).is_ok() {
                if std::fs::rename(&tmp_path, &index_path).is_err() {
                    let _ = std::fs::remove_file(&tmp_path);
                }
            } else {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
        None => {
            let _ = std::fs::remove_file(&index_path);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    pub filter: RepoFilter,
    pub message: String,
    pub files_by_repo: BTreeMap<String, Vec<String>>,
    pub dry_run: bool,
}

fn is_forbidden_blanket_pathspec(path: &str) -> bool {
    if path.is_empty()
        || matches!(path, "-A" | "--all" | "-a" | "*" | ":/" | ":(top)")
        || path.starts_with(":(")
    {
        return true;
    }
    let p = Path::new(path);
    if !p.is_absolute() {
        let mut has_normal = false;
        for comp in p.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(_) => has_normal = true,
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return true,
            }
        }
        if !has_normal {
            return true;
        }
    }
    false
}

fn normalize_repo_rel_path(
    repo_name: &str,
    repo_toplevel: &Path,
    raw_path: &str,
) -> Result<String, String> {
    if raw_path.is_empty() || is_forbidden_blanket_pathspec(raw_path) {
        return Err(format!(
            "refusing blanket or invalid pathspec `{raw_path}` for repository `{repo_name}`"
        ));
    }

    let raw = Path::new(raw_path);
    let rel: PathBuf = if raw.is_absolute() {
        if let Ok(stripped) = raw.strip_prefix(repo_toplevel) {
            stripped.to_path_buf()
        } else {
            let canon_root = std::fs::canonicalize(repo_toplevel)
                .unwrap_or_else(|_| repo_toplevel.to_path_buf());
            // Canonicalize only the parent directory so a leaf symlink inside the repository
            // is NEVER dereferenced to an unlisted target file.
            let stripped = if let (Some(parent), Some(file_name)) = (raw.parent(), raw.file_name())
            {
                std::fs::canonicalize(parent).ok().and_then(|cp| {
                    cp.join(file_name)
                        .strip_prefix(&canon_root)
                        .ok()
                        .map(Path::to_path_buf)
                })
            } else {
                None
            };
            match stripped {
                Some(p) => p,
                None => {
                    return Err(format!(
                        "path `{raw_path}` is outside repository `{repo_name}`"
                    ));
                }
            }
        }
    } else {
        raw.to_path_buf()
    };

    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "refusing path `{raw_path}` escaping repository `{repo_name}`"
                ));
            }
        }
    }

    if parts.is_empty() {
        return Err(format!(
            "refusing blanket pathspec `{raw_path}` for repository `{repo_name}`"
        ));
    }

    // Refuse traversing intermediate directory symlinks inside the repo.
    if parts.len() > 1 {
        let mut accum = PathBuf::new();
        for dir_seg in &parts[..parts.len() - 1] {
            accum.push(dir_seg);
            if repo_toplevel
                .join(&accum)
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                return Err(format!(
                    "refusing path `{raw_path}` traversing symbolic link directory `{}` in `{repo_name}`",
                    accum.display()
                ));
            }
        }
    }

    let normalized = parts.join("/");
    if repo_toplevel
        .join(&normalized)
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        return Err(format!(
            "refusing directory pathspec `{raw_path}` for repository `{repo_name}`; specify explicit file paths"
        ));
    }
    Ok(normalized)
}

/// Multi-repo selective staging & commit accepting explicit per-repo file lists.
/// Refuses empty messages, empty file maps, and wildcard/blanket staging entries;
/// runs `git diff --check` and `git diff --cached --check` before committing.
pub fn run_commit<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &CommitOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    if opts.message.trim().is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "commit message must not be empty".to_string(),
        });
    }
    if opts.files_by_repo.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "files_by_repo must not be empty; specify explicit file paths per repository"
                .to_string(),
        });
    }

    let mut has_any_file = false;
    for (repo_name, files) in &opts.files_by_repo {
        for path in files {
            if is_forbidden_blanket_pathspec(path) {
                return Err(CoreError::InvalidArguments {
                    detail: format!(
                        "refusing blanket or wildcard pathspec `{path}` for repository `{repo_name}`; specify explicit file paths"
                    ),
                });
            }
            has_any_file = true;
        }
    }
    if !has_any_file {
        return Err(CoreError::InvalidArguments {
            detail: "files_by_repo contains no file paths to commit".to_string(),
        });
    }

    let loaded = load_workspace_config(start_dir)?;
    let configured_names: HashSet<&str> = loaded
        .config
        .repos
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    for repo_name in opts.files_by_repo.keys() {
        if !configured_names.contains(repo_name.as_str()) {
            return Err(CoreError::InvalidArguments {
                detail: format!("unknown repository `{repo_name}` in files_by_repo"),
            });
        }
    }

    let selected = select_repos(&loaded, &opts.filter)?;
    let selected_names: HashSet<&str> = selected.iter().map(|r| r.config.name.as_str()).collect();
    for repo_name in opts.files_by_repo.keys() {
        if !selected_names.contains(repo_name.as_str()) {
            return Err(CoreError::InvalidArguments {
                detail: format!(
                    "repository `{repo_name}` in files_by_repo is not included in the active profile/filter"
                ),
            });
        }
    }

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    emit_workspace_ready(
        &selected,
        &loaded.workspace_root,
        loaded.config.policies.concurrency,
        runner,
        sink,
    );

    sink.emit(CoreEvent::RunStarted {
        command: "commit".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let ws_root = loaded.workspace_root.clone();
    let repo_reports = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let mut report = RepoReport::new(
            repo.config.name.clone(),
            repo.abs_path.clone(),
            repo.effective_push_tier,
            RepoAction::Skipped,
        );

        let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                report.action = RepoAction::Failed;
                if let Some(raw) = raw_from_git_error("open", &err) {
                    report.raw_outputs.push(raw);
                }
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        };

        let before_status = match repo_status_clean_mgit(&git_repo, &ws_root) {
            Ok(st) => st,
            Err(err) => {
                report.action = RepoAction::Failed;
                if let Some(raw) = raw_from_git_error("status", &err) {
                    report.raw_outputs.push(raw);
                }
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        };
        let before_snap = RepoSnap::from_worktree_status(&before_status);
        report.before = Some(before_snap.clone());

        let Some(raw_files) = opts.files_by_repo.get(&repo.config.name) else {
            report.after = Some(before_snap);
            report.detail = Some("not listed in commit file map (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        };
        if raw_files.is_empty() {
            report.after = Some(before_snap);
            report.detail = Some("no files listed for repository (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if let Some(op) = before_status.in_progress {
            report.action = RepoAction::Blocked;
            report.after = Some(before_snap);
            report.issues.push(Issue::error(
                IssueCode::ActiveOperationInProgress,
                format!("repository has active operation in progress: {op:?}"),
            ));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        // Normalize requested file paths (`./a.txt`, absolute paths inside repo, etc.).
        let mut normalized_files: Vec<String> = Vec::with_capacity(raw_files.len());
        let mut seen_norm: HashSet<String> = HashSet::new();
        for raw_file in raw_files {
            match normalize_repo_rel_path(&repo.config.name, git_repo.toplevel(), raw_file) {
                Ok(norm) => {
                    if seen_norm.insert(norm.clone()) {
                        normalized_files.push(norm);
                    }
                }
                Err(msg) => {
                    report.action = RepoAction::Blocked;
                    report.after = Some(before_snap);
                    report
                        .issues
                        .push(Issue::error(IssueCode::InvalidArguments, msg));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
            }
        }

        let mut rename_partner: HashMap<&str, &str> = HashMap::new();
        let mut rename_orig_set: HashSet<&str> = HashSet::new();
        for (new_path, orig_path) in &before_status.renamed_files {
            rename_partner.insert(new_path.as_str(), orig_path.as_str());
            rename_partner.insert(orig_path.as_str(), new_path.as_str());
            rename_orig_set.insert(orig_path.as_str());
        }

        let dirty_set: HashSet<&str> = before_status
            .dirty_files
            .iter()
            .map(String::as_str)
            .collect();
        let dirty_dirs: Vec<&str> = before_status
            .dirty_files
            .iter()
            .map(String::as_str)
            .filter(|p| p.ends_with('/'))
            .collect();

        // Verify listed files exist on disk or are tracked as dirty (including deleted/renamed files).
        let mut missing_files = Vec::new();
        let mut any_dirty_match = false;
        let mut effective_files: Vec<String> = Vec::with_capacity(normalized_files.len());
        let mut effective_seen: HashSet<String> = HashSet::new();

        for file in &normalized_files {
            let in_status = dirty_set.contains(file.as_str())
                || rename_orig_set.contains(file.as_str())
                || dirty_dirs.iter().any(|dir| file.starts_with(dir));
            if in_status {
                any_dirty_match = true;
            }
            let path_absent_on_disk = |p: &Path| {
                matches!(
                    p.symlink_metadata(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            };
            if !in_status && path_absent_on_disk(&git_repo.toplevel().join(file)) {
                missing_files.push(file.clone());
                continue;
            }
            if effective_seen.insert(file.clone()) {
                effective_files.push(file.clone());
            }
            if let Some(partner) = rename_partner.get(file.as_str()) {
                // Only auto-include the rename's original deleted path when no entry (including
                // an ignored dangling symlink) occupies that path on disk.
                let partner_is_clean_deleted_orig = rename_orig_set.contains(partner)
                    && path_absent_on_disk(&git_repo.toplevel().join(partner))
                    && !before_status
                        .untracked_files
                        .iter()
                        .any(|u| u.as_str() == *partner);
                if partner_is_clean_deleted_orig && effective_seen.insert((*partner).to_string()) {
                    effective_files.push((*partner).to_string());
                }
            }
        }

        if !missing_files.is_empty() {
            report.action = RepoAction::Blocked;
            report.after = Some(before_snap);
            report.issues.push(
                Issue::error(
                    IssueCode::InvalidArguments,
                    format!(
                        "specified file(s) not found in `{}`: {}",
                        repo.config.name,
                        missing_files.join(", ")
                    ),
                )
                .with_files(missing_files),
            );
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if !before_status.is_dirty() || !any_dirty_match {
            report.action = RepoAction::Skipped;
            report.after = Some(before_snap);
            report.detail =
                Some("specified files have no uncommitted changes (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if opts.dry_run {
            report.action = RepoAction::Planned;
            report.after = Some(before_snap);
            report.changed_files = effective_files;
            report.detail = Some(format!(
                "would stage {} file(s) and commit",
                report.changed_files.len()
            ));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        // Detect `git rm --cached` paths that remain on disk so we preserve the staged deletion
        // instead of re-staging or committing the untracked working-tree file.
        let cached_deletions_on_disk: HashSet<&str> = before_status
            .staged_deleted_files
            .iter()
            .map(String::as_str)
            .filter(|p| git_repo.toplevel().join(p).symlink_metadata().is_ok())
            .collect();
        let effective_cached_deletions: Vec<&str> = effective_files
            .iter()
            .map(String::as_str)
            .filter(|p| cached_deletions_on_disk.contains(p))
            .collect();
        let worktree_diff_check_files: Vec<&str> = effective_files
            .iter()
            .map(String::as_str)
            .filter(|p| !cached_deletions_on_disk.contains(p))
            .collect();

        // Check unstaged working tree conflict markers BEFORE modifying the index.
        if let Err(err) =
            git_repo.diff_check_paths(false, worktree_diff_check_files.iter().copied())
        {
            report.action = RepoAction::Blocked;
            report.after = Some(before_snap);
            let detail = format_diff_check_error(&mut report.raw_outputs, "diff_check", &err);
            report
                .issues
                .push(Issue::error(IssueCode::DiffCheckFailed, detail));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        let unstaged_or_untracked: HashSet<&str> = before_status
            .unstaged_files
            .iter()
            .chain(before_status.untracked_files.iter())
            .map(String::as_str)
            .collect();
        let files_to_stage: Vec<&str> = effective_files
            .iter()
            .map(String::as_str)
            .filter(|p| {
                !cached_deletions_on_disk.contains(p)
                    && (git_repo.toplevel().join(p).symlink_metadata().is_ok()
                        || unstaged_or_untracked.contains(p)
                        || dirty_dirs.iter().any(|dir| p.starts_with(dir)))
            })
            .collect();

        let index_path = git_repo.git_dir().join("index");
        let before_head_oid: Option<Oid> = git_repo
            .read_head_oid_direct()
            .or_else(|| before_snap.oid.as_deref().and_then(|s| Oid::parse(s).ok()));
        let prior_index: Option<Option<Vec<u8>>> = match std::fs::read(&index_path) {
            Ok(bytes) => Some(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
            Err(_) => None,
        };
        let mut staged_modified = false;
        let mut post_stage_index: Option<Option<Vec<u8>>> = None;

        // Restores `prior_index` ONLY when:
        // 1. We actually modified `.git/index` via `stage_paths`,
        // 2. `HEAD` is confirmed unchanged (`after_head == before_head_oid`),
        // 3. No active `.git/index.lock` exists, and
        // 4. If `post_stage_index` was captured, `.git/index` bytes were not concurrently
        //    mutated by another process in the meantime.
        let try_rollback_index = |staged_modified: bool,
                                  post_stage_index: &Option<Option<Vec<u8>>>|
         -> Result<(), &'static str> {
            if !staged_modified {
                return Ok(());
            }
            let Some(snap) = &prior_index else {
                return Err("prior index snapshot unavailable; left current index intact");
            };
            let after_head = git_repo.read_head_oid_direct();
            if after_head != before_head_oid {
                return Err("HEAD changed or could not be confirmed; left current index intact");
            }
            if git_repo.git_dir().join("index.lock").exists() {
                return Err("index.lock present; refused to overwrite index");
            }
            if let Some(expected_post) = post_stage_index {
                let current_now = match std::fs::read(&index_path) {
                    Ok(bytes) => Some(bytes),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => {
                        return Err(
                            "unable to verify current index before rollback; left index intact",
                        );
                    }
                };
                if &current_now != expected_post {
                    return Err(
                        "index was modified externally after staging; left current index intact",
                    );
                }
            }
            restore_index_snapshot(git_repo.git_dir(), snap.as_deref());
            Ok(())
        };

        let commit_result = if !effective_cached_deletions.is_empty() {
            let effective_refs: Vec<&str> = effective_files.iter().map(String::as_str).collect();
            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: "committing".to_string(),
            });
            git_repo.commit_selective_with_cached_deletions(
                &opts.message,
                &files_to_stage,
                &effective_cached_deletions,
                &effective_refs,
            )
        } else {
            if !files_to_stage.is_empty() {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo.config.name.clone(),
                    phase: format!("staging {} file(s)", files_to_stage.len()),
                });

                staged_modified = true;
                if let Err(err) = git_repo.stage_paths(files_to_stage.iter().copied()) {
                    if let Err(warn) = try_rollback_index(staged_modified, &post_stage_index) {
                        report
                            .issues
                            .push(Issue::warning(IssueCode::CommandFailed, warn));
                    }
                    report.action = RepoAction::Failed;
                    if let Some(raw) = raw_from_git_error("stage", &err) {
                        report.raw_outputs.push(raw);
                    }
                    report.after = git_wrapper::with_interrupt_cleanup(|| {
                        repo_status_clean_mgit(&git_repo, &ws_root)
                            .ok()
                            .map(|st| RepoSnap::from_worktree_status(&st))
                    })
                    .or(Some(before_snap));
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
                post_stage_index = match std::fs::read(&index_path) {
                    Ok(bytes) => Some(Some(bytes)),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
                    Err(_) => None,
                };
            }

            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: "running diff --check".to_string(),
            });

            if let Err(err) =
                git_repo.diff_check_paths(true, effective_files.iter().map(String::as_str))
            {
                if let Err(warn) = try_rollback_index(staged_modified, &post_stage_index) {
                    report
                        .issues
                        .push(Issue::warning(IssueCode::CommandFailed, warn));
                }

                report.action = RepoAction::Blocked;
                report.after = git_wrapper::with_interrupt_cleanup(|| {
                    repo_status_clean_mgit(&git_repo, &ws_root)
                        .ok()
                        .map(|st| RepoSnap::from_worktree_status(&st))
                })
                .or(Some(before_snap));
                let detail =
                    format_diff_check_error(&mut report.raw_outputs, "diff_cached_check", &err);
                report
                    .issues
                    .push(Issue::error(IssueCode::DiffCheckFailed, detail));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            // Verify staged changes actually exist for the requested files before committing.
            match git_repo.has_staged_changes_for_paths(effective_files.iter().map(String::as_str))
            {
                Ok(false) => {
                    if let Err(warn) = try_rollback_index(staged_modified, &post_stage_index) {
                        report
                            .issues
                            .push(Issue::warning(IssueCode::CommandFailed, warn));
                    }
                    report.action = RepoAction::Skipped;
                    report.after = git_wrapper::with_interrupt_cleanup(|| {
                        repo_status_clean_mgit(&git_repo, &ws_root)
                            .ok()
                            .map(|st| RepoSnap::from_worktree_status(&st))
                    })
                    .or(Some(before_snap));
                    report.detail = Some("no staged changes after staging (skipped)".to_string());
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
                Err(err) => {
                    if let Err(warn) = try_rollback_index(staged_modified, &post_stage_index) {
                        report
                            .issues
                            .push(Issue::warning(IssueCode::CommandFailed, warn));
                    }
                    report.action = RepoAction::Failed;
                    if let Some(raw) = raw_from_git_error("diff-cached", &err) {
                        report.raw_outputs.push(raw);
                    }
                    report.after = git_wrapper::with_interrupt_cleanup(|| {
                        repo_status_clean_mgit(&git_repo, &ws_root)
                            .ok()
                            .map(|st| RepoSnap::from_worktree_status(&st))
                    })
                    .or(Some(before_snap));
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
                Ok(true) => {}
            }

            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: "committing".to_string(),
            });

            git_repo.commit_only_paths(&opts.message, effective_files.iter().map(String::as_str))
        };

        match commit_result {
            Ok(new_oid) => {
                report.action = RepoAction::Committed;
                report.prev_target_oid = before_snap.oid.clone();
                report.new_target_oid = Some(new_oid.to_string());
                let prev_oid = before_snap.oid.as_deref().and_then(|s| Oid::parse(s).ok());
                if let Ok((stat, committed_files)) = git_wrapper::with_interrupt_cleanup(|| {
                    git_repo.commit_diff_numstat(&new_oid, prev_oid.as_ref())
                }) {
                    report.diff_stat = Some(stat);
                    report.changed_files = committed_files;
                } else {
                    report.changed_files = effective_files;
                }
                report.after = git_wrapper::with_interrupt_cleanup(|| {
                    repo_status_clean_mgit(&git_repo, &ws_root)
                        .ok()
                        .map(|st| RepoSnap::from_worktree_status(&st))
                });
                let n = report.changed_files.len();
                let word = if n == 1 { "file" } else { "files" };
                report.detail = Some(format!("{n} {word}"));
            }
            Err(err) => {
                // Verify actual `HEAD` before deciding whether the commit landed (e.g. `Ctrl-C`
                // during `post-commit` hook vs `pre-commit` rejection). NEVER overwrite `.git/index`
                // if the commit already advanced `HEAD`!
                let after_head_oid = git_repo.read_head_oid_direct();
                if let Some(new_oid) = after_head_oid
                    && Some(&new_oid) != before_head_oid.as_ref()
                {
                    report.action = RepoAction::Committed;
                    report.prev_target_oid = before_snap.oid.clone();
                    report.new_target_oid = Some(new_oid.to_string());
                    let prev_oid = before_snap.oid.as_deref().and_then(|s| Oid::parse(s).ok());
                    if let Ok((stat, committed_files)) = git_wrapper::with_interrupt_cleanup(|| {
                        git_repo.commit_diff_numstat(&new_oid, prev_oid.as_ref())
                    }) {
                        report.diff_stat = Some(stat);
                        report.changed_files = committed_files;
                    } else {
                        report.changed_files = effective_files;
                    }
                    report.after = git_wrapper::with_interrupt_cleanup(|| {
                        repo_status_clean_mgit(&git_repo, &ws_root)
                            .ok()
                            .map(|st| RepoSnap::from_worktree_status(&st))
                    });
                    let n = report.changed_files.len();
                    let word = if n == 1 { "file" } else { "files" };
                    report.detail = Some(format!("{n} {word}"));
                    if let Some(raw) = raw_from_git_error("commit", &err) {
                        report.raw_outputs.push(raw);
                    }
                    report.issues.push(Issue::warning(
                        IssueCode::CommandFailed,
                        format!(
                            "commit {} was created before git exited with error ({err}); preserved actual index",
                            new_oid.short()
                        ),
                    ));
                } else {
                    if let Err(warn) = try_rollback_index(staged_modified, &post_stage_index) {
                        report
                            .issues
                            .push(Issue::warning(IssueCode::CommandFailed, warn));
                    }
                    report.action = RepoAction::Failed;
                    if let Some(raw) = raw_from_git_error("commit", &err) {
                        report.raw_outputs.push(raw);
                    }
                    report.after = git_wrapper::with_interrupt_cleanup(|| {
                        repo_status_clean_mgit(&git_repo, &ws_root)
                            .ok()
                            .map(|st| RepoSnap::from_worktree_status(&st))
                    })
                    .or(Some(before_snap));
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                }
            }
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        report
    });

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
    Ok(finish_report(
        "commit",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}

fn format_diff_check_error(
    raw_outputs: &mut Vec<RawCommandOutput>,
    label: &str,
    err: &GitError,
) -> String {
    match err {
        GitError::CommandFailed {
            cmd,
            exit_code,
            stdout,
            stderr,
        } => {
            raw_outputs.push(RawCommandOutput {
                label: label.to_string(),
                command: cmd.clone(),
                exit_code: *exit_code,
                stdout: stdout.clone(),
                stderr: stderr.clone(),
            });
            let snippet = if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                err.to_string()
            };
            format!("{label} failed: {snippet}")
        }
        other => format!("{label} failed: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_forbidden_blanket_pathspec, normalize_repo_rel_path, restore_index_snapshot};
    use std::path::Path;

    #[test]
    fn pathspec_validation_preserves_leading_and_trailing_spaces() {
        assert!(!is_forbidden_blanket_pathspec(" f"));
        assert!(!is_forbidden_blanket_pathspec("f "));
        assert!(!is_forbidden_blanket_pathspec("dir/ f "));
        assert!(is_forbidden_blanket_pathspec(""));
        assert!(is_forbidden_blanket_pathspec("."));
        assert!(is_forbidden_blanket_pathspec("./"));
        assert!(is_forbidden_blanket_pathspec("../f"));
        assert!(is_forbidden_blanket_pathspec("-A"));
        assert!(is_forbidden_blanket_pathspec("--all"));
        assert!(is_forbidden_blanket_pathspec("-a"));
        assert!(is_forbidden_blanket_pathspec("*"));
        assert!(is_forbidden_blanket_pathspec(":/"));
        assert!(is_forbidden_blanket_pathspec(":(top)"));
        assert!(is_forbidden_blanket_pathspec(":(glob)*.rs"));

        let root = Path::new("/nonexistent/repo");
        assert_eq!(
            normalize_repo_rel_path("a", root, " f").expect("leading space"),
            " f"
        );
        assert_eq!(
            normalize_repo_rel_path("a", root, "f ").expect("trailing space"),
            "f "
        );
        assert_eq!(
            normalize_repo_rel_path("a", root, "./ f").expect("dot-slash leading space"),
            " f"
        );
        assert!(normalize_repo_rel_path("a", root, "").is_err());
        assert!(normalize_repo_rel_path("a", root, "../ f").is_err());
    }

    #[test]
    fn restore_index_snapshot_restores_bytes_or_removes_index() {
        let dir = std::env::temp_dir().join(format!(
            "mgit-commit-index-snap-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let idx = dir.join("index");

        std::fs::write(&idx, b"modified").expect("write modified");
        restore_index_snapshot(&dir, Some(b"original-bytes"));
        assert_eq!(
            std::fs::read(&idx).expect("read restored"),
            b"original-bytes"
        );

        restore_index_snapshot(&dir, None);
        assert!(!idx.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
