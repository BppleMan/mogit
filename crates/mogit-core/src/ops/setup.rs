use crate::CoreError;
use crate::config::{
    CONFIG_V5_VERSION, ConfigV5, PoliciesConfig, ProfileConfig, RepoConfig, StateConfig,
    WorkspaceConfig, derive_unique_repo_name, save_v5_atomic,
};
use crate::ops::{finish_report, generate_run_id, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, OverallStatus, RepoAction, RepoReport, RepoSnap, WorkspaceSummary,
};
use crate::workspace_paths::{CONFIG_FILE_NAME, DOT_MOGIT_DIR, config_path};
use mogit_git::{GitRepo, GitRunner};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    pub main_branch: Option<String>,
    pub protected: Vec<String>,
    pub dry_run: bool,
}

const IGNORED_SCAN_DIRS: &[&str] = &[".git", DOT_MOGIT_DIR, "target", "node_modules"];

/// Scans `start_dir` (root `.` if it is a Git repo, plus direct subdirectories that are Git repos),
/// detects default `main` branch, and writes `.mogit/config.toml` (V5 with relative paths) atomically.
/// Refuses to overwrite an existing `.mogit/config.toml`.
pub fn run_setup<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &SetupOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let root = if start_dir.exists() {
        fs::canonicalize(start_dir)?
    } else {
        return Err(CoreError::InvalidArguments {
            detail: format!("directory does not exist: {}", start_dir.display()),
        });
    };

    let target_path = config_path(&root);
    if target_path.exists() {
        return Err(CoreError::InvalidArguments {
            detail: format!(
                "config file already exists at {}; refusing to overwrite",
                target_path.display()
            ),
        });
    }

    let mut discovered: Vec<(PathBuf, PathBuf, GitRepo<&R>)> = Vec::new();

    // Check root `.` itself first if `.git` exists (directory or linked-worktree file).
    if root.join(".git").exists()
        && let Ok(repo) = GitRepo::open(&root, runner)
    {
        discovered.push((PathBuf::from("."), root.clone(), repo));
    }

    // Scan direct child directories in deterministic alphabetical order.
    let mut child_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
            continue;
        };
        if name.starts_with('.') || IGNORED_SCAN_DIRS.contains(&name.as_str()) {
            continue;
        }
        child_entries.push((name, path));
    }
    child_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, child_path) in child_entries {
        if child_path.join(".git").exists()
            && let Ok(repo) = GitRepo::open(&child_path, runner)
        {
            discovered.push((PathBuf::from(name), child_path, repo));
        }
    }

    if discovered.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: format!("no git repositories found under {}", root.display()),
        });
    }

    let run_id = generate_run_id();
    sink.emit(CoreEvent::RunStarted {
        command: "setup".to_string(),
        run_id: run_id.clone(),
        total_repos: discovered.len(),
    });

    let mut used_names = HashSet::new();
    let mut repos_cfg = Vec::with_capacity(discovered.len());
    let mut branch_counts: HashMap<String, usize> = HashMap::new();
    let mut remote_counts: HashMap<String, usize> = HashMap::new();
    let mut repo_reports = Vec::with_capacity(discovered.len());

    for (rel_path, abs_path, git_repo) in &discovered {
        let name = derive_unique_repo_name(rel_path, &root, &mut used_names);
        if let Ok(branches) = git_repo.list_local_branches() {
            for b in branches {
                *branch_counts.entry(b).or_insert(0) += 1;
            }
        }
        if let Ok(remotes) = git_repo.list_remotes() {
            for r in remotes {
                *remote_counts.entry(r).or_insert(0) += 1;
            }
        }

        let snap = repo_status_clean_mogit(git_repo, &root)
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st));

        repos_cfg.push(RepoConfig {
            name: name.clone(),
            path: rel_path.clone(),
            tags: vec!["default".to_string()],
            push_tier: Some(0),
            depends_on: Vec::new(),
            default_branch: None,
            remote: None,
        });

        let mut report = RepoReport::new(
            name,
            abs_path.clone(),
            0,
            if opts.dry_run {
                RepoAction::Planned
            } else {
                RepoAction::Ok
            },
        );
        report.before = snap.clone();
        report.after = snap;
        report.detail = Some(format!("discovered at {}", rel_path.display()));
        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        repo_reports.push(report);
    }

    let main_branch = if let Some(explicit) = &opts.main_branch {
        explicit.clone()
    } else if branch_counts.contains_key("main") && !branch_counts.contains_key("master") {
        "main".to_string()
    } else if branch_counts.contains_key("master") && !branch_counts.contains_key("main") {
        "master".to_string()
    } else if branch_counts.contains_key("main") && branch_counts.contains_key("master") {
        if branch_counts["main"] >= branch_counts["master"] {
            "main".to_string()
        } else {
            "master".to_string()
        }
    } else {
        branch_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(b, _)| b)
            .unwrap_or_else(|| "master".to_string())
    };

    let default_remote = if remote_counts.contains_key("origin") || remote_counts.is_empty() {
        "origin".to_string()
    } else {
        remote_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(r, _)| r)
            .unwrap_or_else(|| "origin".to_string())
    };

    let protected = if opts.protected.is_empty() {
        vec![main_branch.clone()]
    } else {
        opts.protected.clone()
    };

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "default".to_string(),
        ProfileConfig {
            include_tags: vec!["default".to_string()],
            ..Default::default()
        },
    );

    let config = ConfigV5 {
        version: CONFIG_V5_VERSION,
        workspace: WorkspaceConfig {
            default_profile: "default".to_string(),
            default_remote,
            main: main_branch,
            protected,
        },
        policies: PoliciesConfig::default(),
        repos: repos_cfg,
        profiles,
        flows: BTreeMap::new(),
        state: StateConfig::default(),
    };

    if !opts.dry_run {
        save_v5_atomic(&target_path, &config)?;
    }

    let ws_summary = WorkspaceSummary {
        root,
        config_source: format!("{DOT_MOGIT_DIR}/{CONFIG_FILE_NAME}"),
        profile: "default".to_string(),
        repos: Vec::new(),
        exclude: Vec::new(),
        push_hint_repos: None,
    };

    let status = if opts.dry_run {
        OverallStatus::Planned
    } else {
        OverallStatus::Succeeded
    };

    Ok(finish_report(
        "setup",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        (status, 0),
        sink,
    ))
}
