use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, collect_branch_choices, derive_overall_status, emit_workspace_ready, finish_report,
    generate_run_id, raw_from_git_error, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{ExecutionReport, Issue, IssueCode, RepoAction, RepoReport, RepoSnap};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitRepo, GitRunner, Oid, PushOpts};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static PENDING_RENAME_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
pub struct RenameOptions {
    pub filter: RepoFilter,
    pub branches: Vec<String>,
    pub from_prefix: Option<String>,
    pub to_prefix: Option<String>,
    pub delete_remote: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingRemoteRename {
    repo_name: String,
    remote: String,
    #[serde(default)]
    push_target_id: String,
    old_branch: String,
    new_branch: String,
    expected_local_new_oid: String,
    expected_remote_old_oid: String,
}

/// Redacts embedded `userinfo@` credentials inside URLs (e.g. `https://user:token@host/...`)
/// so secrets are never leaked in error messages or command logs.
fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let auth_end = tail
            .find(['/', '?', '#', ' ', '\t', '\n', '\r', '\'', '"'])
            .unwrap_or(tail.len());
        let authority = &tail[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &tail[auth_end..];
    }
    out.push_str(rest);
    out
}

fn push_redacted_raw(
    raw_outputs: &mut Vec<crate::report::RawCommandOutput>,
    label: &str,
    err: &git_wrapper::GitError,
) {
    if let Some(mut raw) = raw_from_git_error(label, err) {
        raw.command = redact_url_credentials(&raw.command);
        raw.stdout = redact_url_credentials(&raw.stdout);
        raw.stderr = redact_url_credentials(&raw.stderr);
        raw_outputs.push(raw);
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Produces a deterministic 128-bit credential-free fingerprint for `(remote, push_url)`.
/// Local filesystem remotes are canonicalized so equivalent paths (e.g. `/tmp` vs `/private/tmp`)
/// match, while never writing raw URLs or credentials to `.mgit/pending_renames.json`.
fn compute_push_target_id(repo_path: &Path, remote: &str, push_url: &str) -> String {
    let canonical = if let Some(file_path) = push_url.strip_prefix("file://") {
        let p = Path::new(file_path);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_path.join(p)
        };
        let norm = fs::canonicalize(&resolved).unwrap_or(resolved);
        format!("path:{}", norm.to_string_lossy())
    } else if !push_url.contains("://")
        && (push_url.starts_with('/') || push_url.starts_with('.') || !push_url.contains(':'))
    {
        let p = Path::new(push_url);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_path.join(p)
        };
        let norm = fs::canonicalize(&resolved).unwrap_or(resolved);
        format!("path:{}", norm.to_string_lossy())
    } else {
        format!("url:{push_url}")
    };

    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for byte in remote
        .as_bytes()
        .iter()
        .copied()
        .chain(std::iter::once(0u8))
        .chain(canonical.as_bytes().iter().copied())
    {
        h1 ^= u64::from(byte);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(byte);
    }
    let lo = splitmix64(h1 ^ h2.rotate_left(17));
    let hi = splitmix64(h2 ^ h1.rotate_right(23) ^ 0xa5a5_5a5a_f0f0_0f0f);
    format!("v1:{hi:016x}{lo:016x}")
}

struct ResolvedPushTarget {
    push_url: String,
    push_target_id: String,
    same_as_fetch: bool,
}

fn resolve_single_push_target<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_path: &Path,
    remote: &str,
) -> Result<ResolvedPushTarget, (RepoAction, Issue)> {
    let push_urls = git_repo.remote_push_urls(remote).map_err(|err| {
        (
            RepoAction::Failed,
            Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "failed to resolve push destination for remote `{remote}`: {}",
                    redact_url_credentials(&err.to_string())
                ),
            ),
        )
    })?;
    if push_urls.is_empty() {
        return Err((
            RepoAction::Failed,
            Issue::error(
                IssueCode::CommandFailed,
                format!("remote `{remote}` has no push destination configured"),
            ),
        ));
    }
    if push_urls.len() > 1 {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing `--delete-remote` on `{remote}`: {} push destinations configured; cannot safely verify and delete across multiple push URLs",
                    push_urls.len()
                ),
            ),
        ));
    }
    let push_url = push_urls.into_iter().next().expect("checked len == 1");
    let fetch_urls = git_repo.remote_fetch_urls(remote).unwrap_or_default();
    let push_target_id = compute_push_target_id(repo_path, remote, &push_url);
    if let Ok(ls_resolved) = git_repo.ls_remote_resolved_url(&push_url)
        && !ls_resolved.is_empty()
        && compute_push_target_id(repo_path, remote, &ls_resolved) != push_target_id
    {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing `--delete-remote` on `{remote}`: URL rewrite rules (`insteadOf`/`pushInsteadOf`) redirect `ls-remote` away from the push destination"
                ),
            ),
        ));
    }
    let same_as_fetch = fetch_urls.len() == 1
        && compute_push_target_id(repo_path, remote, &fetch_urls[0]) == push_target_id;
    Ok(ResolvedPushTarget {
        push_url,
        push_target_id,
        same_as_fetch,
    })
}

fn pending_renames_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".mgit").join("pending_renames.json")
}

/// Loads pending remote rename records without creating `.mgit/` if absent.
fn load_pending_renames(workspace_root: &Path) -> Result<Vec<PendingRemoteRename>, CoreError> {
    let path = pending_renames_path(workspace_root);
    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(CoreError::Io(err)),
    };
    serde_json::from_str(&raw).map_err(|err| CoreError::ConfigParse {
        path,
        detail: err.to_string(),
    })
}

fn save_pending_renames(
    workspace_root: &Path,
    entries: &[PendingRemoteRename],
) -> Result<(), CoreError> {
    let path = pending_renames_path(workspace_root);
    if entries.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(CoreError::Io(err)),
        }
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let serialized = serde_json::to_vec_pretty(entries).map_err(|err| CoreError::ConfigParse {
        path: path.clone(),
        detail: err.to_string(),
    })?;
    let seq = PENDING_RENAME_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(
        "pending_renames.json.tmp.{}.{seq}",
        std::process::id()
    ));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&serialized)?;
        file.sync_all()?;
    }
    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }
    Ok(())
}

fn record_pending_rename(
    workspace_root: &Path,
    ledger: &Mutex<Vec<PendingRemoteRename>>,
    entry: PendingRemoteRename,
) -> Result<(), CoreError> {
    let mut guard = ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|existing| {
        !(existing.repo_name == entry.repo_name
            && existing.remote == entry.remote
            && existing.old_branch == entry.old_branch
            && existing.new_branch == entry.new_branch)
    });
    guard.push(entry);
    save_pending_renames(workspace_root, &guard)
}

fn clear_pending_rename(
    workspace_root: &Path,
    ledger: &Mutex<Vec<PendingRemoteRename>>,
    repo_name: &str,
    remote: &str,
    old_branch: &str,
    new_branch: &str,
) -> Result<(), CoreError> {
    let mut guard = ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = guard.len();
    guard.retain(|existing| {
        !(existing.repo_name == repo_name
            && existing.remote == remote
            && existing.old_branch == old_branch
            && existing.new_branch == new_branch)
    });
    if guard.len() != before {
        save_pending_renames(workspace_root, &guard)?;
    }
    Ok(())
}

fn find_pending_rename(
    ledger: &Mutex<Vec<PendingRemoteRename>>,
    repo_name: &str,
    remote: &str,
    old_branch: &str,
    new_branch: &str,
) -> Option<PendingRemoteRename> {
    let guard = ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .iter()
        .find(|existing| {
            existing.repo_name == repo_name
                && existing.remote == remote
                && existing.old_branch == old_branch
                && existing.new_branch == new_branch
        })
        .cloned()
}

/// Computes the longest common prefix across `strings` strictly on UTF-8 `char` boundaries.
/// Never slices inside a multi-byte UTF-8 character.
pub fn common_prefix<'a>(strings: &[&'a str]) -> &'a str {
    let Some(&first) = strings.first() else {
        return "";
    };
    if strings.len() == 1 {
        return first;
    }

    let mut prefix_byte_len = first.len();
    for &other in &strings[1..] {
        let mut matched = 0usize;
        for ((idx, c1), c2) in first[..prefix_byte_len].char_indices().zip(other.chars()) {
            if c1 == c2 {
                matched = idx + c1.len_utf8();
            } else {
                break;
            }
        }
        prefix_byte_len = matched;
        if prefix_byte_len == 0 {
            break;
        }
    }

    &first[..prefix_byte_len]
}

/// Renames branches across selected repositories using UTF-8-safe prefix replacement,
/// enforcing the `workspace.protected` guardrail prior to any mutation.
fn is_valid_branch_name_syntax(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name == "@"
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.contains('\\')
    {
        return false;
    }
    for ch in name.chars() {
        if ch.is_ascii_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[') {
            return false;
        }
    }
    for seg in name.split('/') {
        if seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock") {
            return false;
        }
    }
    true
}

pub fn run_rename<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &RenameOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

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

    let pending_ledger = Mutex::new(load_pending_renames(&loaded.workspace_root)?);

    // Gather local branches for every selected repo up front.
    let repo_branches: Vec<Result<Vec<String>, String>> =
        parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
            GitRepo::open(&repo.abs_path, RunnerRef(runner))
                .and_then(|r| r.list_local_branches())
                .map_err(|e| e.to_string())
        });

    let target_branches: Vec<String> = if !opts.branches.is_empty() {
        let mut parsed = Vec::new();
        for raw in &opts.branches {
            for part in raw.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    return Err(CoreError::InvalidArguments {
                        detail: "--branches contains an empty branch name".to_string(),
                    });
                }
                parsed.push(trimmed.to_string());
            }
        }
        parsed
    } else if let Some(prefix) = &opts.from_prefix {
        let mut matched = BTreeSet::new();
        for list in repo_branches.iter().flatten() {
            for branch in list {
                if branch.starts_with(prefix) {
                    matched.insert(branch.clone());
                }
            }
        }
        if opts.delete_remote {
            let guard = pending_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (repo, local_res) in selected.iter().zip(repo_branches.iter()) {
                if local_res.is_err() {
                    continue;
                }
                for entry in guard.iter() {
                    if entry.repo_name != repo.config.name || entry.remote != repo.remote {
                        continue;
                    }
                    let Some(suffix) = entry.old_branch.strip_prefix(prefix) else {
                        continue;
                    };
                    if let Some(to_prefix) = &opts.to_prefix {
                        let mapped = format!("{to_prefix}{suffix}");
                        if mapped != entry.new_branch {
                            continue;
                        }
                    }
                    // Include matching pending remote renames even if the user later deleted the
                    // local `new_branch`, so the per-repo phase fails loudly instead of silently
                    // skipping an unfinished remote rename.
                    matched.insert(entry.old_branch.clone());
                }
            }
        }
        matched.into_iter().collect()
    } else {
        let choices = collect_branch_choices(&selected, &loaded, runner);
        interaction.multi_select_branches("Select branches to rename", &choices)?
    };

    if target_branches.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "no matching branches selected for rename".to_string(),
        });
    }

    let branch_refs: Vec<&str> = target_branches.iter().map(String::as_str).collect();
    let computed_prefix = common_prefix(&branch_refs);

    let from_prefix = match &opts.from_prefix {
        Some(p) => p.clone(),
        None => interaction.input_text("Prefix to replace", Some(computed_prefix))?,
    };
    let to_prefix = match &opts.to_prefix {
        Some(p) => p.clone(),
        None => interaction.input_text("Replacement prefix", None)?,
    };

    let mut rename_pairs: Vec<(String, String)> = Vec::with_capacity(target_branches.len());
    for old_name in &target_branches {
        let Some(suffix) = old_name.strip_prefix(&from_prefix) else {
            return Err(CoreError::InvalidArguments {
                detail: format!("branch `{old_name}` does not start with prefix `{from_prefix}`"),
            });
        };
        let new_name = format!("{to_prefix}{suffix}");
        if new_name.trim().is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` would produce an empty branch name"),
            });
        }
        if new_name == *old_name {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` produces identical branch name"),
            });
        }
        if !is_valid_branch_name_syntax(old_name) {
            return Err(CoreError::InvalidArguments {
                detail: format!("invalid source branch name `{old_name}`"),
            });
        }
        if !is_valid_branch_name_syntax(&new_name) {
            return Err(CoreError::InvalidArguments {
                detail: format!("invalid target branch name `{new_name}`"),
            });
        }
        rename_pairs.push((old_name.clone(), new_name));
    }

    sink.emit(CoreEvent::RunStarted {
        command: "rename".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    // Guardrail: refuse to rename any protected branch (as source OR target) before any mutation.
    let protected: HashSet<&str> = loaded
        .config
        .workspace
        .protected
        .iter()
        .map(String::as_str)
        .collect();
    let blocked_protected: Vec<String> = rename_pairs
        .iter()
        .filter_map(|(old_name, new_name)| {
            if protected.contains(old_name.as_str()) {
                Some(old_name.clone())
            } else if protected.contains(new_name.as_str()) {
                Some(new_name.clone())
            } else {
                None
            }
        })
        .collect();

    if !blocked_protected.is_empty() {
        let top_issue = Issue::error(
            IssueCode::ProtectedBranchBlocked,
            format!(
                "refusing to rename protected branch(es): {}",
                blocked_protected.join(", ")
            ),
        );
        let mut reports = Vec::with_capacity(selected.len());
        for repo in &selected {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Blocked,
            );
            report.issues.push(top_issue.clone());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            reports.push(report);
        }
        return Ok(finish_report(
            "rename",
            run_id,
            ws_summary,
            reports,
            vec![top_issue],
            (crate::report::OverallStatus::Blocked, 3),
            sink,
        ));
    }

    let pairs: Vec<_> = selected.iter().zip(repo_branches).collect();
    let repo_reports = parallel_map(
        &pairs,
        loaded.config.policies.concurrency,
        |(repo, local_res)| {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Skipped,
            );

            let local_branches = match local_res {
                Ok(b) => b,
                Err(err) => {
                    report.action = RepoAction::Failed;
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.clone()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
            };

            let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
                Ok(r) => r,
                Err(err) => {
                    report.action = RepoAction::Failed;
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
            };

            let before_snap = repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st));
            report.before = before_snap.clone();

            enum PairWork<'a> {
                LocalAndMaybeRemote {
                    old_name: &'a str,
                    new_name: &'a str,
                    push_target: Option<ResolvedPushTarget>,
                },
                RetryRemotePublish {
                    old_name: &'a str,
                    new_name: &'a str,
                    local_new_oid: Oid,
                    remote_old_oid: Oid,
                    push_url: String,
                    push_target_id: String,
                    same_as_fetch: bool,
                },
            }

            let local_set: HashSet<&str> = local_branches.iter().map(String::as_str).collect();
            let has_remote = opts.delete_remote
                && git_repo
                    .list_remotes()
                    .map(|remotes| remotes.iter().any(|r| r == &repo.remote))
                    .unwrap_or(false);

            let mut work: Vec<PairWork<'_>> = Vec::new();
            for (old_name, new_name) in &rename_pairs {
                if local_set.contains(old_name.as_str()) {
                    let push_target = if opts.delete_remote && has_remote {
                        match resolve_single_push_target(&git_repo, &repo.abs_path, &repo.remote) {
                            Ok(target) => Some(target),
                            Err((action, issue)) => {
                                report.action = action;
                                report.issues.push(issue);
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    work.push(PairWork::LocalAndMaybeRemote {
                        old_name: old_name.as_str(),
                        new_name: new_name.as_str(),
                        push_target,
                    });
                } else if opts.delete_remote {
                    let Some(pending) = find_pending_rename(
                        &pending_ledger,
                        &repo.config.name,
                        &repo.remote,
                        old_name,
                        new_name,
                    ) else {
                        // Never guess that an untouched local `new_name` branch is a retry of a
                        // failed rename without a recorded pending-rename ownership entry.
                        continue;
                    };

                    if !has_remote {
                        report.action = RepoAction::Blocked;
                        report.issues.push(Issue::error(
                            IssueCode::TargetDivergedFromRemote,
                            format!(
                                "refusing to resume pending remote rename `{old_name} -> {new_name}`: remote `{}` is no longer configured",
                                repo.remote
                            ),
                        ));
                        break;
                    }

                    let push_target =
                        match resolve_single_push_target(&git_repo, &repo.abs_path, &repo.remote) {
                            Ok(target) => target,
                            Err((action, issue)) => {
                                report.action = action;
                                report.issues.push(issue);
                                break;
                            }
                        };

                    if !pending.push_target_id.is_empty()
                        && pending.push_target_id != push_target.push_target_id
                    {
                        report.action = RepoAction::Blocked;
                        report.issues.push(Issue::error(
                            IssueCode::TargetDivergedFromRemote,
                            format!(
                                "refusing to resume pending remote rename `{old_name} -> {new_name}`: push destination for remote `{}` changed since the failed rename",
                                repo.remote
                            ),
                        ));
                        break;
                    }

                    if !local_set.contains(new_name.as_str()) {
                        report.action = RepoAction::Failed;
                        report.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!(
                                "cannot complete pending remote rename `{old_name} -> {new_name}`: local branch `{new_name}` no longer exists (remote `{}/{old_name}` kept intact)",
                                repo.remote
                            ),
                        ));
                        break;
                    }

                    let local_new_ref = format!("refs/heads/{new_name}");
                    let l_new_oid = match git_repo.resolve_commit(&local_new_ref) {
                        Ok(oid) => oid,
                        Err(err) => {
                            report.action = RepoAction::Failed;
                            if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                                report.raw_outputs.push(raw);
                            }
                            report
                                .issues
                                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                            break;
                        }
                    };

                    if l_new_oid.as_str() != pending.expected_local_new_oid {
                        report.action = RepoAction::Blocked;
                        report.issues.push(Issue::error(
                            IssueCode::TargetDivergedFromRemote,
                            format!(
                                "refusing to resume remote rename `{old_name} -> {new_name}`: local `{new_name}` moved from {} to {}",
                                &pending.expected_local_new_oid
                                    [..pending.expected_local_new_oid.len().min(7)],
                                l_new_oid.short()
                            ),
                        ));
                        break;
                    }

                    let r_old_opt = match git_repo.ls_remote_head(&push_target.push_url, old_name) {
                        Ok(opt) => opt,
                        Err(err) => {
                            report.action = RepoAction::Failed;
                            push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
                            report.issues.push(Issue::error(
                                IssueCode::CommandFailed,
                                format!(
                                    "failed to verify push destination `{}/{old_name}` before delete: {}",
                                    repo.remote,
                                    redact_url_credentials(&err.to_string())
                                ),
                            ));
                            break;
                        }
                    };

                    let r_new_opt = match git_repo.ls_remote_head(&push_target.push_url, new_name) {
                        Ok(opt) => opt,
                        Err(err) => {
                            report.action = RepoAction::Failed;
                            push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
                            report.issues.push(Issue::error(
                                IssueCode::CommandFailed,
                                format!(
                                    "failed to verify push destination `{}/{new_name}` before publish: {}",
                                    repo.remote,
                                    redact_url_credentials(&err.to_string())
                                ),
                            ));
                            break;
                        }
                    };

                    if let Some(ref r_new) = r_new_opt
                        && r_new != &l_new_oid
                    {
                        report.action = RepoAction::Blocked;
                        report.issues.push(Issue::error(
                            IssueCode::TargetDivergedFromRemote,
                            format!(
                                "refusing to resume remote rename `{old_name} -> {new_name}`: remote `{}/{new_name}` points to {} instead of expected {}",
                                repo.remote,
                                r_new.short(),
                                l_new_oid.short()
                            ),
                        ));
                        break;
                    }

                    match r_old_opt {
                        Some(remote_old_oid) => {
                            if remote_old_oid.as_str() != pending.expected_remote_old_oid {
                                report.action = RepoAction::Blocked;
                                report.issues.push(Issue::error(
                                    IssueCode::TargetDivergedFromRemote,
                                    format!(
                                        "refusing to delete remote `{}/{old_name}`: remote moved from {} to {} since failed rename",
                                        repo.remote,
                                        &pending.expected_remote_old_oid
                                            [..pending.expected_remote_old_oid.len().min(7)],
                                        remote_old_oid.short()
                                    ),
                                ));
                                break;
                            }
                            work.push(PairWork::RetryRemotePublish {
                                old_name: old_name.as_str(),
                                new_name: new_name.as_str(),
                                local_new_oid: l_new_oid,
                                remote_old_oid,
                                push_url: push_target.push_url,
                                push_target_id: push_target.push_target_id,
                                same_as_fetch: push_target.same_as_fetch,
                            });
                        }
                        None => {
                            if r_new_opt.as_ref() == Some(&l_new_oid) {
                                // Remote publish and delete already completed externally.
                                if !opts.dry_run {
                                    let _ = clear_pending_rename(
                                        &loaded.workspace_root,
                                        &pending_ledger,
                                        &repo.config.name,
                                        &repo.remote,
                                        old_name,
                                        new_name,
                                    );
                                }
                            } else {
                                report.action = RepoAction::Blocked;
                                report.issues.push(Issue::error(
                                    IssueCode::TargetDivergedFromRemote,
                                    format!(
                                        "refusing to resume remote rename `{old_name} -> {new_name}`: remote `{}/{old_name}` no longer exists and `{new_name}` is not published",
                                        repo.remote
                                    ),
                                ));
                                break;
                            }
                        }
                    }
                }
            }

            if matches!(report.action, RepoAction::Failed | RepoAction::Blocked) {
                report.after = before_snap;
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            if work.is_empty() {
                report.action = RepoAction::Skipped;
                report.after = before_snap;
                report.detail = Some("no matching branch".to_string());
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            if opts.dry_run {
                report.action = RepoAction::Planned;
                report.after = before_snap;
                let mut local_planned = Vec::new();
                let mut retry_planned = Vec::new();
                for item in &work {
                    match item {
                        PairWork::LocalAndMaybeRemote {
                            old_name, new_name, ..
                        } => {
                            local_planned.push(format!("{old_name} -> {new_name}"));
                        }
                        PairWork::RetryRemotePublish {
                            old_name, new_name, ..
                        } => {
                            retry_planned.push(format!("{old_name} -> {new_name}"));
                        }
                    }
                }
                let mut parts = Vec::new();
                if !local_planned.is_empty() {
                    parts.push(format!("would rename: {}", local_planned.join(", ")));
                }
                if !retry_planned.is_empty() {
                    parts.push(format!(
                        "would publish rename: {}",
                        retry_planned.join(", ")
                    ));
                }
                report.detail = Some(parts.join("; "));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            let mut renamed_desc = Vec::new();

            for item in work {
                match item {
                    PairWork::LocalAndMaybeRemote {
                        old_name,
                        new_name,
                        push_target: planned_push_target,
                    } => {
                        sink.emit(CoreEvent::RepoProgress {
                            repo: repo.config.name.clone(),
                            phase: format!("renaming {old_name} -> {new_name}"),
                        });

                        let mut remote_old_oid = None;
                        let mut local_old_oid = None;
                        let mut resolved_push_target: Option<ResolvedPushTarget> = None;
                        if let Some(push_target) = planned_push_target {
                            let local_ref = format!("refs/heads/{old_name}");
                            let l_oid = match git_repo.resolve_commit(&local_ref) {
                                Ok(oid) => oid,
                                Err(err) => {
                                    report.action = RepoAction::Failed;
                                    if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                                        report.raw_outputs.push(raw);
                                    }
                                    report.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        err.to_string(),
                                    ));
                                    break;
                                }
                            };
                            local_old_oid = Some(l_oid.clone());

                            match git_repo.ls_remote_head(&push_target.push_url, old_name) {
                                Ok(Some(r_oid)) => {
                                    if !git_repo.commit_exists(&r_oid)
                                        && push_target.same_as_fetch
                                        && let Err(err) = git_repo.fetch_remote(&repo.remote, false)
                                    {
                                        report.action = RepoAction::Failed;
                                        push_redacted_raw(&mut report.raw_outputs, "fetch", &err);
                                        report.issues.push(Issue::error(
                                            IssueCode::CommandFailed,
                                            format!(
                                                "failed to fetch `{}` before deleting `{old_name}`: {}",
                                                repo.remote,
                                                redact_url_credentials(&err.to_string())
                                            ),
                                        ));
                                        break;
                                    }
                                    if !git_repo.commit_exists(&r_oid) {
                                        report.action = RepoAction::Blocked;
                                        report.issues.push(Issue::error(
                                            IssueCode::TargetDivergedFromRemote,
                                            format!(
                                                "refusing to delete remote `{}/{old_name}` ({}): push destination commit is not present in local `{old_name}` ({})",
                                                repo.remote,
                                                r_oid.short(),
                                                l_oid.short()
                                            ),
                                        ));
                                        break;
                                    }
                                    match git_repo.is_ancestor(&r_oid, &l_oid) {
                                        Ok(true) => {
                                            remote_old_oid = Some(r_oid);
                                        }
                                        Ok(false) => {
                                            report.action = RepoAction::Blocked;
                                            report.issues.push(Issue::error(
                                                IssueCode::TargetDivergedFromRemote,
                                                format!(
                                                    "refusing to delete remote `{}/{old_name}` ({}): remote contains commits not in local `{old_name}` ({})",
                                                    repo.remote,
                                                    r_oid.short(),
                                                    l_oid.short()
                                                ),
                                            ));
                                            break;
                                        }
                                        Err(err) => {
                                            report.action = RepoAction::Failed;
                                            if let Some(raw) =
                                                raw_from_git_error("merge-base", &err)
                                            {
                                                report.raw_outputs.push(raw);
                                            }
                                            report.issues.push(Issue::error(
                                                IssueCode::CommandFailed,
                                                err.to_string(),
                                            ));
                                            break;
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    report.action = RepoAction::Failed;
                                    push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
                                    report.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        format!(
                                            "failed to verify push destination `{}/{old_name}` before delete: {}",
                                            repo.remote,
                                            redact_url_credentials(&err.to_string())
                                        ),
                                    ));
                                    break;
                                }
                            }

                            if remote_old_oid.is_some() {
                                match git_repo.ls_remote_head(&push_target.push_url, new_name) {
                                    Ok(Some(r_new_oid)) if r_new_oid != l_oid => {
                                        report.action = RepoAction::Blocked;
                                        report.issues.push(Issue::error(
                                            IssueCode::TargetDivergedFromRemote,
                                            format!(
                                                "refusing to rename `{old_name} -> {new_name}`: push destination `{}/{new_name}` already exists at {} (local `{old_name}` is {})",
                                                repo.remote,
                                                r_new_oid.short(),
                                                l_oid.short()
                                            ),
                                        ));
                                        break;
                                    }
                                    Ok(Some(_)) => {}
                                    Ok(None) => {}
                                    Err(err) => {
                                        report.action = RepoAction::Failed;
                                        push_redacted_raw(
                                            &mut report.raw_outputs,
                                            "ls-remote",
                                            &err,
                                        );
                                        report.issues.push(Issue::error(
                                            IssueCode::CommandFailed,
                                            format!(
                                                "failed to verify push destination `{}/{new_name}` before rename: {}",
                                                repo.remote,
                                                redact_url_credentials(&err.to_string())
                                            ),
                                        ));
                                        break;
                                    }
                                }
                            }
                            resolved_push_target = Some(push_target);
                        }

                        if let Err(err) = git_repo.rename_branch(old_name, new_name) {
                            report.action = RepoAction::Failed;
                            if let Some(raw) = raw_from_git_error("branch-rename", &err) {
                                report.raw_outputs.push(raw);
                            }
                            report
                                .issues
                                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                            break;
                        }

                        if let (Some(r_oid), Some(l_oid), Some(push_target)) =
                            (remote_old_oid, local_old_oid, resolved_push_target)
                        {
                            if let Err(err) = record_pending_rename(
                                &loaded.workspace_root,
                                &pending_ledger,
                                PendingRemoteRename {
                                    repo_name: repo.config.name.clone(),
                                    remote: repo.remote.clone(),
                                    push_target_id: push_target.push_target_id.clone(),
                                    old_branch: old_name.to_string(),
                                    new_branch: new_name.to_string(),
                                    expected_local_new_oid: l_oid.to_string(),
                                    expected_remote_old_oid: r_oid.to_string(),
                                },
                            ) {
                                report.action = RepoAction::Failed;
                                report.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "failed to persist pending remote rename ledger: {err}"
                                    ),
                                ));
                                break;
                            }

                            // Re-verify the effective push destination after `rename_branch`
                            // before any remote write: conditional Git config such as
                            // `includeIf.onbranch:<new_name>` can switch `remote.<name>.pushurl`
                            // when renaming the currently checked-out branch.
                            match resolve_single_push_target(
                                &git_repo,
                                &repo.abs_path,
                                &repo.remote,
                            ) {
                                Ok(post_target)
                                    if post_target.push_target_id == push_target.push_target_id => {
                                }
                                Ok(_) => {
                                    report.action = RepoAction::Blocked;
                                    report.issues.push(Issue::error(
                                        IssueCode::TargetDivergedFromRemote,
                                        format!(
                                            "refusing to publish or delete remote `{}/{old_name}`: effective push destination for `{}` changed after renaming branch to `{new_name}`",
                                            repo.remote, repo.remote
                                        ),
                                    ));
                                    break;
                                }
                                Err((action, issue)) => {
                                    report.action = action;
                                    report.issues.push(issue);
                                    break;
                                }
                            }

                            // Always execute an idempotent push of the renamed branch to the
                            // verified destination before deleting the old branch.
                            let push_res = git_repo.push(PushOpts {
                                remote: repo.remote.clone(),
                                refspec: format!("{l_oid}:refs/heads/{new_name}"),
                                set_upstream: false,
                                dry_run: false,
                                force_with_lease: false,
                            });
                            if let Err(err) = push_res {
                                report.action = RepoAction::Failed;
                                push_redacted_raw(&mut report.raw_outputs, "push-renamed", &err);
                                report.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "local branch renamed to `{new_name}`, but failed to push `{new_name}` to `{}` (kept remote `{old_name}` intact): {}",
                                        repo.remote,
                                        redact_url_credentials(&err.to_string())
                                    ),
                                ));
                                break;
                            }

                            // Confirm `new_name` is actually present at `l_oid` on the push
                            // destination before deleting `old_name`.
                            match git_repo.ls_remote_head(&push_target.push_url, new_name) {
                                Ok(Some(verified_oid)) if verified_oid == l_oid => {}
                                Ok(other) => {
                                    report.action = RepoAction::Failed;
                                    report.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        format!(
                                            "refusing to delete remote `{}/{old_name}`: push destination `{new_name}` is {} instead of expected {}",
                                            repo.remote,
                                            other
                                                .as_ref()
                                                .map(|o| o.short())
                                                .unwrap_or("(missing)"),
                                            l_oid.short()
                                        ),
                                    ));
                                    break;
                                }
                                Err(err) => {
                                    report.action = RepoAction::Failed;
                                    push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
                                    report.issues.push(Issue::error(
                                        IssueCode::CommandFailed,
                                        format!(
                                            "refusing to delete remote `{}/{old_name}`: failed to confirm `{new_name}` on push destination: {}",
                                            repo.remote,
                                            redact_url_credentials(&err.to_string())
                                        ),
                                    ));
                                    break;
                                }
                            }

                            let _ = git_repo.set_branch_upstream(
                                new_name,
                                &format!("{}/{new_name}", repo.remote),
                            );

                            match resolve_single_push_target(
                                &git_repo,
                                &repo.abs_path,
                                &repo.remote,
                            ) {
                                Ok(del_target)
                                    if del_target.push_target_id == push_target.push_target_id => {}
                                Ok(_) => {
                                    report.action = RepoAction::Blocked;
                                    report.issues.push(Issue::error(
                                        IssueCode::TargetDivergedFromRemote,
                                        format!(
                                            "refusing to delete remote `{}/{old_name}`: effective push destination for `{}` changed before delete",
                                            repo.remote, repo.remote
                                        ),
                                    ));
                                    break;
                                }
                                Err((action, issue)) => {
                                    report.action = action;
                                    report.issues.push(issue);
                                    break;
                                }
                            }

                            if let Err(err) = git_repo.delete_remote_branch_with_lease(
                                &repo.remote,
                                old_name,
                                &r_oid,
                            ) {
                                report.action = RepoAction::Failed;
                                push_redacted_raw(&mut report.raw_outputs, "delete-remote", &err);
                                report.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "pushed `{new_name}`, but failed to delete remote `{}/{old_name}`: {}",
                                        repo.remote,
                                        redact_url_credentials(&err.to_string())
                                    ),
                                ));
                                break;
                            }

                            if let Err(err) = clear_pending_rename(
                                &loaded.workspace_root,
                                &pending_ledger,
                                &repo.config.name,
                                &repo.remote,
                                old_name,
                                new_name,
                            ) {
                                report.issues.push(Issue::warning(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "remote rename succeeded, but failed to clear pending rename ledger: {err}"
                                    ),
                                ));
                            }
                        }

                        renamed_desc.push(format!("{old_name} -> {new_name}"));
                    }
                    PairWork::RetryRemotePublish {
                        old_name,
                        new_name,
                        local_new_oid,
                        remote_old_oid,
                        push_url,
                        push_target_id,
                        same_as_fetch,
                    } => {
                        sink.emit(CoreEvent::RepoProgress {
                            repo: repo.config.name.clone(),
                            phase: format!("publishing rename {old_name} -> {new_name}"),
                        });

                        if !git_repo.commit_exists(&remote_old_oid)
                            && same_as_fetch
                            && let Err(err) = git_repo.fetch_remote(&repo.remote, false)
                        {
                            report.action = RepoAction::Failed;
                            push_redacted_raw(&mut report.raw_outputs, "fetch", &err);
                            report.issues.push(Issue::error(
                                IssueCode::CommandFailed,
                                format!(
                                    "failed to fetch `{}` before deleting `{old_name}`: {}",
                                    repo.remote,
                                    redact_url_credentials(&err.to_string())
                                ),
                            ));
                            break;
                        }
                        if !git_repo.commit_exists(&remote_old_oid) {
                            report.action = RepoAction::Blocked;
                            report.issues.push(Issue::error(
                                IssueCode::TargetDivergedFromRemote,
                                format!(
                                    "refusing to delete remote `{}/{old_name}` ({}): push destination commit is not present in local `{new_name}` ({})",
                                    repo.remote,
                                    remote_old_oid.short(),
                                    local_new_oid.short()
                                ),
                            ));
                            break;
                        }

                        match git_repo.is_ancestor(&remote_old_oid, &local_new_oid) {
                            Ok(true) => {}
                            Ok(false) => {
                                report.action = RepoAction::Blocked;
                                report.issues.push(Issue::error(
                                    IssueCode::TargetDivergedFromRemote,
                                    format!(
                                        "refusing to delete remote `{}/{old_name}` ({}): remote contains commits not in local `{new_name}` ({})",
                                        repo.remote,
                                        remote_old_oid.short(),
                                        local_new_oid.short()
                                    ),
                                ));
                                break;
                            }
                            Err(err) => {
                                report.action = RepoAction::Failed;
                                if let Some(raw) = raw_from_git_error("merge-base", &err) {
                                    report.raw_outputs.push(raw);
                                }
                                report
                                    .issues
                                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                                break;
                            }
                        }

                        let push_res = git_repo.push(PushOpts {
                            remote: repo.remote.clone(),
                            refspec: format!("{local_new_oid}:refs/heads/{new_name}"),
                            set_upstream: false,
                            dry_run: false,
                            force_with_lease: false,
                        });
                        if let Err(err) = push_res {
                            report.action = RepoAction::Failed;
                            push_redacted_raw(&mut report.raw_outputs, "push-renamed", &err);
                            report.issues.push(Issue::error(
                                IssueCode::CommandFailed,
                                format!(
                                    "failed to publish `{new_name}` to `{}` (kept remote `{old_name}` intact): {}",
                                    repo.remote,
                                    redact_url_credentials(&err.to_string())
                                ),
                            ));
                            break;
                        }

                        match git_repo.ls_remote_head(&push_url, new_name) {
                            Ok(Some(verified_oid)) if verified_oid == local_new_oid => {}
                            Ok(other) => {
                                report.action = RepoAction::Failed;
                                report.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "refusing to delete remote `{}/{old_name}`: push destination `{new_name}` is {} instead of expected {}",
                                        repo.remote,
                                        other
                                            .as_ref()
                                            .map(|o| o.short())
                                            .unwrap_or("(missing)"),
                                        local_new_oid.short()
                                    ),
                                ));
                                break;
                            }
                            Err(err) => {
                                report.action = RepoAction::Failed;
                                push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
                                report.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "refusing to delete remote `{}/{old_name}`: failed to confirm `{new_name}` on push destination: {}",
                                        repo.remote,
                                        redact_url_credentials(&err.to_string())
                                    ),
                                ));
                                break;
                            }
                        }

                        let _ = git_repo
                            .set_branch_upstream(new_name, &format!("{}/{new_name}", repo.remote));

                        match resolve_single_push_target(&git_repo, &repo.abs_path, &repo.remote) {
                            Ok(del_target) if del_target.push_target_id == push_target_id => {}
                            Ok(_) => {
                                report.action = RepoAction::Blocked;
                                report.issues.push(Issue::error(
                                    IssueCode::TargetDivergedFromRemote,
                                    format!(
                                        "refusing to delete remote `{}/{old_name}`: effective push destination for `{}` changed before delete",
                                        repo.remote, repo.remote
                                    ),
                                ));
                                break;
                            }
                            Err((action, issue)) => {
                                report.action = action;
                                report.issues.push(issue);
                                break;
                            }
                        }

                        if let Err(err) = git_repo.delete_remote_branch_with_lease(
                            &repo.remote,
                            old_name,
                            &remote_old_oid,
                        ) {
                            report.action = RepoAction::Failed;
                            push_redacted_raw(&mut report.raw_outputs, "delete-remote", &err);
                            report.issues.push(Issue::error(
                                IssueCode::CommandFailed,
                                format!(
                                    "pushed `{new_name}`, but failed to delete remote `{}/{old_name}`: {}",
                                    repo.remote,
                                    redact_url_credentials(&err.to_string())
                                ),
                            ));
                            break;
                        }

                        if let Err(err) = clear_pending_rename(
                            &loaded.workspace_root,
                            &pending_ledger,
                            &repo.config.name,
                            &repo.remote,
                            old_name,
                            new_name,
                        ) {
                            report.issues.push(Issue::warning(
                                IssueCode::CommandFailed,
                                format!(
                                    "remote rename succeeded, but failed to clear pending rename ledger: {err}"
                                ),
                            ));
                        }

                        renamed_desc.push(format!("{old_name} -> {new_name}"));
                    }
                }
            }

            if !matches!(report.action, RepoAction::Failed | RepoAction::Blocked) {
                report.action = RepoAction::Renamed;
                report.detail = Some(renamed_desc.join(", "));
            }
            report.after = repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st))
                .or(before_snap);

            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            report
        },
    );

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
    Ok(finish_report(
        "rename",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}

#[cfg(test)]
mod tests {
    use super::{common_prefix, compute_push_target_id, redact_url_credentials};
    use std::path::Path;

    #[test]
    fn common_prefix_is_utf8_char_boundary_safe() {
        assert_eq!(
            common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]),
            "fs-feature/中文"
        );
        assert_eq!(common_prefix(&["🎉alpha", "🎉beta"]), "🎉");
        assert_eq!(common_prefix(&["中文", "英文"]), "");
        assert_eq!(common_prefix(&["single"]), "single");
        assert_eq!(common_prefix(&[]), "");
    }

    #[test]
    fn redact_url_credentials_strips_embedded_userinfo_and_target_id_omits_secrets() {
        assert_eq!(
            redact_url_credentials(
                "fatal: could not read from https://alice:s3cr3t@git.example.com/org/repo.git"
            ),
            "fatal: could not read from https://<redacted>@git.example.com/org/repo.git"
        );
        let id_a = compute_push_target_id(
            Path::new("/tmp"),
            "origin",
            "https://alice:s3cr3t@git.example.com/org/a.git",
        );
        let id_b = compute_push_target_id(
            Path::new("/tmp"),
            "origin",
            "https://alice:s3cr3t@git.example.com/org/b.git",
        );
        assert_ne!(id_a, id_b);
        assert!(!id_a.contains("s3cr3t") && !id_a.contains("alice") && !id_a.contains("example"));
    }
}
