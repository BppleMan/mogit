use mock_repo::MockWorkspace;
use mogit_core::{
    AbortOptions, CoreError, CoreEvent, DeployExecutionMode, DeployOptions, EventSink, IssueCode,
    IssueSeverity, MergeMode, MissingBranchPolicy, NonInteractiveProvider, NoopEventSink,
    OverallStatus, PushStatus, RepoAction, RepoCheckpointState, RepoExecutionStage, RepoFilter,
    RestorePolicy, ResumeOptions, generate_run_id, has_active_resumable_run, load_checkpoint,
    load_workspace_config, run_abort, run_deploy, run_resume, save_checkpoint, select_repos,
};
use mogit_git::{GitError, GitRepo, InProgressOp, ProcessGitRunner, PushOpts, RefRelation};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

/// Materializes an authentic pre-retirement `"command": "push"` paused rebase-conflict checkpoint
/// directly as on-disk JSON in `.mogit/runs/<run_id>.json` and `.mogit/runs/latest.json`, so
/// `run_resume` and `run_abort` backward-compatibility recovery of legacy `"push"` checkpoints
/// continues to be exercised end-to-end after standalone `run_push` removal.
fn simulate_paused_legacy_push_checkpoint(
    ws_root: &Path,
    branch_override: Option<&str>,
    set_upstream: bool,
) -> String {
    let loaded = load_workspace_config(ws_root).expect("load config for legacy push fixture");
    let selected = select_repos(&loaded, &RepoFilter::default()).expect("select repos");
    let run_id = generate_run_id();

    let mut by_tier: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, repo) in selected.iter().enumerate() {
        by_tier
            .entry(repo.effective_push_tier)
            .or_default()
            .push(idx);
    }

    let mut target_branches = vec![String::new(); selected.len()];
    let mut repo_jsons = vec![serde_json::Value::Null; selected.len()];
    let mut paused_any = false;

    for (_tier, indices) in by_tier {
        let mut paused_this_tier = false;
        for idx in indices {
            let repo = &selected[idx];
            let git_repo = GitRepo::open(&repo.abs_path, ProcessGitRunner).expect("open repo");
            let st = git_repo.status().expect("status");
            let branch = branch_override
                .map(str::to_string)
                .or_else(|| st.branch.clone())
                .expect("branch");
            target_branches[idx] = branch.clone();

            let local_ref = format!("refs/heads/{branch}");
            let local_oid = git_repo.resolve_commit(&local_ref).expect("local_oid");
            let remote_ref = format!("refs/remotes/{}/{branch}", repo.remote);
            let parents_count = git_repo
                .commit_parents(local_oid.as_str())
                .ok()
                .map(|p| p.len());

            let is_up_to_date = matches!(
                git_repo.compare_refs(&local_ref, &remote_ref),
                Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. })
            );

            if is_up_to_date {
                repo_jsons[idx] = serde_json::json!({
                    "name": repo.config.name,
                    "path": repo.abs_path,
                    "rel_path": repo.config.path,
                    "remote": repo.remote,
                    "push_tier": repo.effective_push_tier,
                    "target_branch": branch,
                    "source_ref": null,
                    "initial_branch": st.branch,
                    "initial_oid": st.head_oid.as_ref().map(ToString::to_string),
                    "initial_dirty": st.is_dirty(),
                    "prev_target_oid": local_oid.to_string(),
                    "new_target_oid": local_oid.to_string(),
                    "confirmed_push_oid": local_oid.to_string(),
                    "merge_mode": null,
                    "planned_action": "skip",
                    "state": "skipped",
                    "execution_stage": "not_started",
                    "switched_worktree": false,
                    "push_status": "skipped_up_to_date",
                    "rebased_on_push_retry": false,
                    "paused_in_rebase": false,
                    "merge_parents_count": parents_count,
                    "diff_stat": null,
                    "skip_reason": "already_merged",
                    "issues": []
                });
                continue;
            }

            if paused_any {
                repo_jsons[idx] = serde_json::json!({
                    "name": repo.config.name,
                    "path": repo.abs_path,
                    "rel_path": repo.config.path,
                    "remote": repo.remote,
                    "push_tier": repo.effective_push_tier,
                    "target_branch": branch,
                    "source_ref": null,
                    "initial_branch": st.branch,
                    "initial_oid": st.head_oid.as_ref().map(ToString::to_string),
                    "initial_dirty": st.is_dirty(),
                    "prev_target_oid": local_oid.to_string(),
                    "new_target_oid": local_oid.to_string(),
                    "confirmed_push_oid": local_oid.to_string(),
                    "merge_mode": null,
                    "planned_action": "merge_no_worktree",
                    "state": "merged",
                    "execution_stage": "not_started",
                    "switched_worktree": false,
                    "push_status": "not_requested",
                    "rebased_on_push_retry": false,
                    "paused_in_rebase": false,
                    "merge_parents_count": parents_count,
                    "diff_stat": null,
                    "skip_reason": null,
                    "issues": []
                });
                continue;
            }

            let push_res = git_repo.push(PushOpts {
                remote: repo.remote.clone(),
                refspec: format!("{local_oid}:refs/heads/{branch}"),
                set_upstream: false,
                dry_run: false,
                force_with_lease: false,
            });
            match push_res {
                Ok(_) => {
                    if set_upstream {
                        let _ = git_repo
                            .set_branch_upstream(&branch, &format!("{}/{branch}", repo.remote));
                    }
                    repo_jsons[idx] = serde_json::json!({
                        "name": repo.config.name,
                        "path": repo.abs_path,
                        "rel_path": repo.config.path,
                        "remote": repo.remote,
                        "push_tier": repo.effective_push_tier,
                        "target_branch": branch,
                        "source_ref": null,
                        "initial_branch": st.branch,
                        "initial_oid": st.head_oid.as_ref().map(ToString::to_string),
                        "initial_dirty": st.is_dirty(),
                        "prev_target_oid": local_oid.to_string(),
                        "new_target_oid": local_oid.to_string(),
                        "confirmed_push_oid": local_oid.to_string(),
                        "merge_mode": null,
                        "planned_action": "merge_no_worktree",
                        "state": "merged",
                        "execution_stage": "not_started",
                        "switched_worktree": false,
                        "push_status": "pushed",
                        "rebased_on_push_retry": false,
                        "paused_in_rebase": false,
                        "merge_parents_count": parents_count,
                        "diff_stat": null,
                        "skip_reason": null,
                        "issues": []
                    });
                }
                Err(GitError::NonFastForward { .. }) => {
                    git_repo
                        .fetch_remote(&repo.remote, true)
                        .expect("fetch before rebase");
                    let mut switched = false;
                    if st.branch.as_deref() != Some(branch.as_str()) {
                        git_repo.switch(&branch).expect("switch for rebase");
                        switched = true;
                    }
                    let onto = format!("refs/remotes/{}/{branch}", repo.remote);
                    let onto_oid = git_repo.resolve_commit(&onto).expect("onto oid");
                    let files = match git_repo.rebase(&onto, true) {
                        Err(GitError::RebaseConflict { files, .. }) => files,
                        other => panic!("expected RebaseConflict in fixture, got {other:?}"),
                    };
                    paused_this_tier = true;
                    repo_jsons[idx] = serde_json::json!({
                        "name": repo.config.name,
                        "path": repo.abs_path,
                        "rel_path": repo.config.path,
                        "remote": repo.remote,
                        "push_tier": repo.effective_push_tier,
                        "target_branch": branch,
                        "source_ref": null,
                        "initial_branch": st.branch,
                        "initial_oid": st.head_oid.as_ref().map(ToString::to_string),
                        "initial_dirty": st.is_dirty(),
                        "prev_target_oid": local_oid.to_string(),
                        "new_target_oid": local_oid.to_string(),
                        "confirmed_push_oid": local_oid.to_string(),
                        "merge_mode": null,
                        "planned_action": "merge_no_worktree",
                        "state": "paused_conflict",
                        "execution_stage": "in_progress",
                        "switched_worktree": switched,
                        "push_status": "failed",
                        "rebased_on_push_retry": false,
                        "paused_in_rebase": true,
                        "rebase_onto_oid": onto_oid.to_string(),
                        "merge_parents_count": parents_count,
                        "diff_stat": null,
                        "conflict_files": files,
                        "original_conflict_files": files,
                        "skip_reason": null,
                        "issues": [{
                            "code": "rebase_conflict",
                            "severity": "error",
                            "message": format!("rebase conflict while retrying push of `{branch}` onto `{}/{branch}`", repo.remote),
                            "files": files
                        }]
                    });
                }
                Err(other) => panic!("unexpected push error in legacy fixture: {other:?}"),
            }
        }
        if paused_this_tier {
            paused_any = true;
        }
    }

    assert!(paused_any, "legacy push fixture expected a rebase conflict");
    let cp_target = branch_override
        .map(str::to_string)
        .or_else(|| target_branches.first().cloned())
        .unwrap_or_default();
    let cp_json = serde_json::json!({
        "run_id": run_id,
        "command": "push",
        "created_at_epoch_secs": 1_700_000_000u64,
        "workspace_root": loaded.workspace_root,
        "status": "paused_for_intervention",
        "resumable": true,
        "zero_mutation": false,
        "source": "",
        "target": cp_target,
        "local_only": false,
        "prepare_mode": false,
        "awaiting_external_check": false,
        "push_intent": true,
        "push_confirmed": true,
        "set_upstream": set_upstream,
        "no_fetch": false,
        "restore_policy": loaded.config.policies.restore,
        "merge_strategy": loaded.config.policies.merge_strategy,
        "no_worktree_merge": loaded.config.policies.no_worktree_merge,
        "rejected_push": loaded.config.policies.rejected_push,
        "push_noop": loaded.config.policies.push_noop,
        "tier_delay_secs": loaded.config.policies.tier_delay_secs,
        "concurrency": loaded.config.policies.concurrency,
        "repos": repo_jsons
    });
    let runs_dir = loaded.workspace_root.join(".mogit/runs");
    fs::create_dir_all(&runs_dir).expect("mkdir runs");
    let bytes = serde_json::to_vec_pretty(&cp_json).expect("serialize legacy push cp");
    fs::write(runs_dir.join(format!("{run_id}.json")), &bytes).expect("write run json");
    fs::write(runs_dir.join("latest.json"), &bytes).expect("write latest json");
    run_id
}

fn bare_rev_parse(bare_path: impl AsRef<Path>, reference: &str) -> String {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(bare_path.as_ref())
        .args(["rev-parse", reference])
        .output()
        .expect("bare rev-parse");
    assert!(
        out.status.success(),
        "bare rev-parse failed for {}: {}",
        reference,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct RecordingSink {
    events: Mutex<Vec<CoreEvent>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<CoreEvent> {
        self.events.lock().expect("lock events").clone()
    }
}

impl EventSink for RecordingSink {
    fn emit(&self, event: CoreEvent) {
        self.events.lock().expect("lock events").push(event);
    }
}

fn setup_branch_pair(ws: &MockWorkspace, repo_name: &str, target_branch: &str) {
    let repo = ws.repo(repo_name).expect("repo");
    repo.checkout("master").expect("switch master");
    repo.checkout_new_branch(target_branch)
        .expect("create target");
    repo.push_set_upstream("origin", target_branch)
        .expect("push target");
    repo.checkout("master").expect("back to master");
}

#[test]
fn scenario_01_zero_checkout_merge_while_dirty_on_feature() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta", "gamma"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    for name in ["alpha", "beta", "gamma"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        repo.commit_file(
            format!("src/{name}.rs"),
            &format!("pub fn {name}() -> &'static str {{ \"{name}\" }}\n"),
            &format!("feat: add {name} implementation"),
        )
        .expect("commit master");
        repo.push("origin", "master").expect("push master");

        repo.checkout_new_branch("feature").expect("switch feature");
        // Both modified tracked file and untracked file remain dirty on `feature`.
        repo.write_file("README.md", &format!("# {name}\ndirty local edit\n"))
            .expect("dirty tracked");
        repo.write_file("scratch.tmp", "untracked wip\n")
            .expect("dirty untracked");
    }

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run_merge");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.status, OverallStatus::Succeeded);
    assert_eq!(report.summary.succeeded, 3);
    assert_eq!(report.summary.skipped, 0);
    assert_eq!(report.summary.failed, 0);
    assert!(report.checkpoint.as_ref().is_some_and(|c| !c.resumable));
    assert!(
        has_active_resumable_run(ws.root())
            .expect("check resumable")
            .is_none()
    );

    for repo_report in &report.repos {
        assert_eq!(repo_report.merge_mode, Some(MergeMode::NoWorktree));
        assert_eq!(repo_report.action, RepoAction::Merged);
        assert_eq!(repo_report.push_status, PushStatus::Pushed);
        assert_eq!(repo_report.merge_parents_count, Some(2));
        assert!(repo_report.diff_stat.is_some());
        assert_eq!(
            repo_report.changed_files,
            vec![format!("src/{}.rs", repo_report.name)]
        );
        assert_eq!(
            repo_report.after.as_ref().and_then(|s| s.branch.as_deref()),
            Some("feature")
        );
        assert!(repo_report.after.as_ref().is_some_and(|s| s.dirty));

        let repo = ws.repo(&repo_report.name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("cur branch").as_deref(),
            Some("feature")
        );
        let readme = fs::read_to_string(repo.path().join("README.md")).expect("read readme");
        assert!(readme.contains("dirty local edit"));
        let scratch = fs::read_to_string(repo.path().join("scratch.tmp")).expect("read scratch");
        assert_eq!(scratch, "untracked wip\n");

        let git_repo = repo.open_git_repo().expect("open git repo");
        let prod_oid = git_repo
            .resolve_commit("refs/heads/prod")
            .expect("prod oid");
        assert_eq!(
            Some(prod_oid.to_string()),
            repo_report.new_target_oid,
            "local prod matches reported new_target_oid"
        );
        let parents = git_repo
            .commit_parents(prod_oid.as_str())
            .expect("commit parents");
        assert_eq!(parents.len(), 2, "must be a 2-parent merge commit");

        let remote_prod = git_repo
            .resolve_commit("refs/remotes/origin/prod")
            .expect("remote prod");
        assert_eq!(remote_prod, prod_oid, "remote prod updated by push");
    }

    let history = fs::read_to_string(ws.root().join(".mogit/history.jsonl")).expect("history");
    assert_eq!(history.lines().count(), 1);
}

#[test]
fn scenario_02_head_equals_target_fallback_to_worktree_merge() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("lib.rs", "pub fn v2() {}\n", "feat: v2")
        .expect("commit master");
    alpha.push("origin", "master").expect("push master");

    // Checked out directly on `prod` with a dirty file -> blocked cleanly (exit 3).
    alpha.checkout("prod").expect("checkout prod");
    alpha
        .write_file("README.md", "dirty on prod\n")
        .expect("dirty prod");

    let blocked = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("blocked merge");
    assert_eq!(blocked.exit_code, 3);
    assert_eq!(blocked.status, OverallStatus::Blocked);
    assert!(
        blocked.repos[0]
            .issues
            .iter()
            .any(|i| i.code == IssueCode::DirtyWorktree)
    );

    // Clean worktree on `prod` -> seamlessly executes Worktree merge (exit 0).
    alpha
        .run_git(&["checkout", "--", "README.md"])
        .expect("clean readme");

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("worktree merge");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.status, OverallStatus::Succeeded);
    let r = &report.repos[0];
    assert_eq!(r.merge_mode, Some(MergeMode::Worktree));
    assert_eq!(r.action, RepoAction::Merged);
    assert_eq!(r.push_status, PushStatus::Pushed);
    assert_eq!(r.merge_parents_count, Some(2));
    assert_eq!(r.changed_files, vec!["lib.rs"]);
    assert_eq!(
        alpha.current_branch().expect("cur").as_deref(),
        Some("prod")
    );
}

#[test]
fn scenario_03_partial_repo_missing_source_branch_skip_and_fail_policies() {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2", "r3", "r4", "r5"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    let mut pre_prod_oids = std::collections::BTreeMap::new();
    for name in ["r1", "r2", "r3", "r4", "r5"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        pre_prod_oids.insert(name, repo.rev_parse("refs/heads/prod").expect("prod oid"));
    }

    // Only r1 and r2 have `feature/x`.
    for name in ["r1", "r2"] {
        let repo = ws.repo(name).expect("repo");
        repo.checkout_new_branch("feature/x")
            .expect("create feature/x");
        repo.commit_file("feat.txt", &format!("feature in {name}\n"), "add feat")
            .expect("commit feat");
    }

    // 1. `missing_branch = Fail` -> exit 3, ZERO mutations across all 5 repos.
    let fail_report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature/x".to_string()),
            to: Some("prod".to_string()),
            missing_branch: Some(MissingBranchPolicy::Fail),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("fail mode");

    assert_eq!(fail_report.exit_code, 3);
    assert_eq!(fail_report.status, OverallStatus::Blocked);
    for name in ["r1", "r2", "r3", "r4", "r5"] {
        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.rev_parse("refs/heads/prod").expect("prod"),
            pre_prod_oids[name],
            "zero mutations on Fail policy for {name}"
        );
    }

    // 2. Default `missing_branch = Skip` -> 2 merged & pushed, 3 skipped & NOT pushed (exit 0).
    let skip_report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature/x".to_string()),
            to: Some("prod".to_string()),
            missing_branch: Some(MissingBranchPolicy::Skip),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("skip mode");

    assert_eq!(skip_report.exit_code, 0);
    assert_eq!(skip_report.status, OverallStatus::Succeeded);
    assert_eq!(skip_report.summary.succeeded, 2);
    assert_eq!(skip_report.summary.skipped, 3);

    for r in &skip_report.repos {
        if r.name == "r1" || r.name == "r2" {
            assert_eq!(r.action, RepoAction::Merged);
            assert_eq!(r.push_status, PushStatus::Pushed);
            assert_eq!(r.merge_parents_count, Some(2));
        } else {
            assert_eq!(r.action, RepoAction::Skipped);
            assert_eq!(r.push_status, PushStatus::SkippedNotMerged);
            assert!(
                r.issues
                    .iter()
                    .any(|i| i.code == IssueCode::MissingSourceBranch)
            );
            let repo = ws.repo(&r.name).expect("repo");
            assert_eq!(
                repo.rev_parse("refs/heads/prod").expect("prod"),
                pre_prod_oids[r.name.as_str()]
            );
        }
    }
}

#[test]
fn scenario_04_already_merged_skip_even_when_target_has_newer_commits() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha.checkout_new_branch("feature").expect("feature");
    alpha
        .commit_file("feat.txt", "already landed\n", "feat commit")
        .expect("commit feat");

    // Merge feature into prod, then add a newer commit on prod and push prod.
    alpha.checkout("prod").expect("checkout prod");
    alpha
        .merge_no_ff("feature", "merge feature into prod")
        .expect("merge");
    let newer_prod = alpha
        .commit_file("hotfix.txt", "newer prod commit\n", "prod hotfix")
        .expect("commit prod");
    alpha.push("origin", "prod").expect("push prod");
    alpha.checkout("feature").expect("back to feature");

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("already merged run");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.status, OverallStatus::Succeeded);
    assert_eq!(report.summary.skipped, 1);
    assert_eq!(report.summary.succeeded, 0);
    let r = &report.repos[0];
    assert_eq!(r.action, RepoAction::Skipped);
    assert_eq!(r.push_status, PushStatus::SkippedNotMerged);
    assert!(r.issues.iter().any(|i| i.code == IssueCode::AlreadyMerged));
    assert_eq!(
        alpha.rev_parse("refs/heads/prod").expect("prod oid"),
        newer_prod
    );
}

#[test]
fn scenario_05_unrelated_histories_orphan_branch_blocked() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    let pre_prod = alpha.rev_parse("refs/heads/prod").expect("prod");
    alpha
        .create_orphan_branch("orphan-docs", "DOCS.md", "orphan\n", "orphan init")
        .expect("orphan");

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("orphan-docs".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("unrelated run");

    assert_eq!(report.exit_code, 3);
    assert_eq!(report.status, OverallStatus::Blocked);
    let r = &report.repos[0];
    assert_eq!(r.action, RepoAction::Blocked);
    assert!(
        r.issues
            .iter()
            .any(|i| i.code == IssueCode::UnrelatedHistories)
    );
    assert_eq!(alpha.rev_parse("refs/heads/prod").expect("prod"), pre_prod);
}

#[test]
fn scenario_06_cherry_pick_clean_no_tree_change_policies() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha.checkout_new_branch("feature").expect("feature");
    let feat_oid = alpha
        .commit_file("same.txt", "identical content\n", "feat change")
        .expect("commit feat");

    // Advance `prod` with an independent commit so cherry-pick has a distinct parent
    // (guarantees distinct commit OIDs regardless of 1-second Git timestamp granularity),
    // then cherry-pick `feat_oid` onto `prod` so merging `feature` into `prod` yields
    // `MergePreview::CleanNoTreeChange`.
    alpha.checkout("prod").expect("prod");
    alpha
        .commit_file("prod_only.txt", "prod commit\n", "prod independent commit")
        .expect("prod commit");
    alpha.cherry_pick(&feat_oid).expect("cherry-pick");
    alpha.push("origin", "prod").expect("push prod");
    let pre_prod = alpha.rev_parse("refs/heads/prod").expect("pre prod");
    alpha.checkout("feature").expect("back to feature");

    // 1. Default `no_tree_change = "warn_skip"` -> exit 0, Skipped with Warning, NOT pushed.
    let warn_skip = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("warn_skip");
    assert_eq!(warn_skip.exit_code, 0);
    assert_eq!(warn_skip.repos[0].action, RepoAction::Skipped);
    assert_eq!(warn_skip.repos[0].push_status, PushStatus::SkippedNotMerged);
    assert!(
        warn_skip.repos[0]
            .issues
            .iter()
            .any(|i| { i.code == IssueCode::NoTreeChange && i.severity == IssueSeverity::Warning })
    );
    assert_eq!(alpha.rev_parse("refs/heads/prod").expect("prod"), pre_prod);

    // 2. `no_tree_change = "fail"` -> exit 3, Blocked, zero mutations.
    let cfg_path = ws.root().join(".mogit/config.toml");
    let cfg_fail = fs::read_to_string(&cfg_path).expect("read cfg").replace(
        "no_tree_change = \"warn_skip\"",
        "no_tree_change = \"fail\"",
    );
    fs::write(&cfg_path, cfg_fail).expect("write fail cfg");

    let fail_res = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("fail policy");
    assert_eq!(fail_res.exit_code, 3);
    assert_eq!(fail_res.status, OverallStatus::Blocked);
    assert!(
        fail_res.repos[0]
            .issues
            .iter()
            .any(|i| i.code == IssueCode::NoTreeChange)
    );
    assert_eq!(alpha.rev_parse("refs/heads/prod").expect("prod"), pre_prod);

    // 3. `no_tree_change = "merge"` -> merges cleanly (2 parents) & pushes.
    let cfg_merge = fs::read_to_string(&cfg_path)
        .expect("read cfg")
        .replace("no_tree_change = \"fail\"", "no_tree_change = \"merge\"");
    fs::write(&cfg_path, cfg_merge).expect("write merge cfg");

    let merge_res = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge policy");
    assert_eq!(merge_res.exit_code, 0);
    assert_eq!(merge_res.repos[0].action, RepoAction::Merged);
    assert_eq!(merge_res.repos[0].push_status, PushStatus::Pushed);
    assert_eq!(merge_res.repos[0].merge_parents_count, Some(2));
}

fn build_three_repo_conflict_workspace() -> MockWorkspace {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2", "r3"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    // r1 and r3: clean changes on master ahead of prod.
    for name in ["r1", "r3"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        repo.commit_file(format!("{name}.txt"), "clean change\n", "clean commit")
            .expect("commit");
        repo.push("origin", "master").expect("push master");
        repo.checkout_new_branch("feature").expect("feature");
    }

    // r2: deterministic same-line conflict on `shared.txt` between master and prod.
    let r2 = ws.repo("r2").expect("r2");
    r2.checkout("master").expect("master");
    r2.commit_file("shared.txt", "line1: base\nline2: keep\n", "base shared")
        .expect("base");
    r2.checkout_new_branch("prod").expect("prod");
    r2.commit_file(
        "shared.txt",
        "line1: prod change\nline2: keep\n",
        "prod edit",
    )
    .expect("prod edit");
    r2.push_set_upstream("origin", "prod").expect("push prod");

    r2.checkout("master").expect("master");
    r2.commit_file(
        "shared.txt",
        "line1: master change\nline2: keep\n",
        "master edit",
    )
    .expect("master edit");
    r2.push("origin", "master").expect("push master");
    r2.checkout_new_branch("feature").expect("r2 feature");

    ws
}

#[test]
fn scenario_07_predicted_conflict_halts_pre_mutation() {
    let ws = build_three_repo_conflict_workspace();
    let pre_oids: Vec<_> = ["r1", "r2", "r3"]
        .iter()
        .map(|n| {
            ws.repo(n)
                .expect("repo")
                .rev_parse("refs/heads/prod")
                .expect("oid")
        })
        .collect();

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: false,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("predicted conflict run");

    assert_eq!(report.exit_code, 2);
    assert_eq!(report.status, OverallStatus::PausedForIntervention);
    assert!(report.checkpoint.is_none());
    assert!(
        has_active_resumable_run(ws.root())
            .expect("check resumable")
            .is_none()
    );

    let r2_rep = report.repos.iter().find(|r| r.name == "r2").expect("r2");
    assert_eq!(r2_rep.action, RepoAction::ConflictPredicted);
    assert_eq!(r2_rep.conflict_files, vec!["shared.txt"]);

    for (name, pre_oid) in ["r1", "r2", "r3"].iter().zip(pre_oids) {
        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("branch").as_deref(),
            Some("feature"),
            "{name} untouched on feature"
        );
        assert_eq!(
            repo.rev_parse("refs/heads/prod").expect("prod"),
            pre_oid,
            "{name} prod ref untouched"
        );
        let st = repo
            .open_git_repo()
            .expect("open")
            .status()
            .expect("status");
        assert!(st.in_progress.is_none());
    }
}

#[test]
fn scenario_08_materialize_conflict_and_resume_restores_all_repos() {
    let ws = build_three_repo_conflict_workspace();

    // Keep r1 and r3 dirty on feature to verify non-conflicted repos stay untouched!
    ws.repo("r1")
        .expect("r1")
        .write_file("wip1.txt", "dirty r1\n")
        .expect("dirty r1");
    ws.repo("r3")
        .expect("r3")
        .write_file("wip3.txt", "dirty r3\n")
        .expect("dirty r3");

    // 1. If conflicted repo r2 is dirty -> Blocked with DirtyWorktreeCannotMaterialize (exit 3), zero switches.
    ws.repo("r2")
        .expect("r2")
        .write_file("dirty_r2.txt", "wip\n")
        .expect("dirty r2");
    let blocked = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("blocked dirty materialize");
    assert_eq!(blocked.exit_code, 3);
    assert_eq!(blocked.status, OverallStatus::Blocked);
    let r2_blocked = blocked.repos.iter().find(|r| r.name == "r2").expect("r2");
    assert!(
        r2_blocked
            .issues
            .iter()
            .any(|i| i.code == IssueCode::DirtyWorktreeCannotMaterialize)
    );
    assert_eq!(
        ws.repo("r2")
            .expect("r2")
            .current_branch()
            .expect("branch")
            .as_deref(),
        Some("feature")
    );

    // Clean r2; keep r1 and r3 dirty!
    ws.repo("r2")
        .expect("r2")
        .remove_file("dirty_r2.txt")
        .expect("clean r2");

    // 2. Materialize conflict: ONLY r2 switches to prod and enters MERGE_HEAD.
    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize conflict");

    assert_eq!(paused.exit_code, 2);
    assert_eq!(paused.status, OverallStatus::PausedForIntervention);
    assert!(paused.checkpoint.as_ref().is_some_and(|c| c.resumable));

    // Only r2 switched to prod and has MERGE_HEAD.
    assert_eq!(
        ws.repo("r2")
            .expect("r2")
            .current_branch()
            .expect("b")
            .as_deref(),
        Some("prod")
    );
    let r2_st = ws
        .repo("r2")
        .expect("r2")
        .open_git_repo()
        .expect("open")
        .status()
        .expect("st");
    assert_eq!(r2_st.in_progress, Some(InProgressOp::Merging));
    assert_eq!(r2_st.unmerged_files, vec!["shared.txt"]);

    // r1 and r3 stayed untouched on feature with dirty files intact.
    for (name, wip) in [("r1", "wip1.txt"), ("r3", "wip3.txt")] {
        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("b").as_deref(),
            Some("feature")
        );
        assert!(repo.path().join(wip).is_file());
    }

    // Active resumable run blocks starting a new merge (exit 5 / WorkspaceLocked).
    let locked_err = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("active resumable run must block new merge");
    assert!(matches!(locked_err, CoreError::RunPaused { .. }));

    // 3. Running `resume` before resolving still returns exit 2 with remaining conflict files.
    let still_paused = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume while unresolved");
    assert_eq!(still_paused.exit_code, 2);
    assert_eq!(still_paused.status, OverallStatus::PausedForIntervention);
    let r2_still = still_paused
        .repos
        .iter()
        .find(|r| r.name == "r2")
        .expect("r2");
    assert_eq!(r2_still.conflict_files, vec!["shared.txt"]);

    // 4. Resolve shared.txt in r2 and `git add shared.txt`, then run `resume`.
    let r2 = ws.repo("r2").expect("r2");
    r2.write_file("shared.txt", "line1: resolved both\nline2: keep\n")
        .expect("resolve");
    r2.stage(&["shared.txt"]).expect("stage resolved");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume after resolve");

    assert_eq!(resumed.exit_code, 0, "resume failed: {:?}", resumed.repos);
    assert_eq!(resumed.status, OverallStatus::Succeeded);
    assert!(resumed.checkpoint.as_ref().is_some_and(|c| !c.resumable));
    assert!(
        has_active_resumable_run(ws.root())
            .expect("no active run")
            .is_none()
    );

    for name in ["r1", "r2", "r3"] {
        let rep = resumed.repos.iter().find(|r| r.name == name).expect("rep");
        assert_eq!(rep.action, RepoAction::Merged);
        assert_eq!(rep.push_status, PushStatus::Pushed);
        assert_eq!(rep.merge_parents_count, Some(2));

        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("restored").as_deref(),
            Some("feature"),
            "{name} restored back to feature"
        );
        let git_repo = repo.open_git_repo().expect("open");
        let prod_oid = git_repo.resolve_commit("refs/heads/prod").expect("prod");
        let remote_oid = git_repo
            .resolve_commit("refs/remotes/origin/prod")
            .expect("remote prod");
        assert_eq!(prod_oid, remote_oid);
        assert_eq!(
            git_repo
                .commit_parents(prod_oid.as_str())
                .expect("parents")
                .len(),
            2
        );
    }

    // Dirty WIP files in r1 and r3 remain intact!
    assert!(ws.repo("r1").expect("r1").path().join("wip1.txt").is_file());
    assert!(ws.repo("r3").expect("r3").path().join("wip3.txt").is_file());
}

#[test]
fn scenario_09_abort_safety_and_already_pushed_protection() {
    // Sub-case A: r1 locally merged (unpushed), r2 conflicted -> abort rolls back r1, aborts r2, restores feature.
    {
        let ws = build_three_repo_conflict_workspace();
        let r1_pre_prod = ws
            .repo("r1")
            .expect("r1")
            .rev_parse("refs/heads/prod")
            .expect("r1 pre");
        let r2_pre_prod = ws
            .repo("r2")
            .expect("r2")
            .rev_parse("refs/heads/prod")
            .expect("r2 pre");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("materialize");
        assert_eq!(paused.exit_code, 2);

        // Simulate r1 already locally merged (unpushed, no_worktree) before abort.
        let r1_git = ws.repo("r1").expect("r1").open_git_repo().expect("open r1");
        let merged = r1_git
            .merge_no_worktree(mogit_git::NoWorktreeMergeOpts {
                source_ref: "refs/heads/master".to_string(),
                target_branch: "prod".to_string(),
                message: "local unpushed merge".to_string(),
                sign: false,
            })
            .expect("local merge r1");
        assert_ne!(merged.new_target_oid, r1_pre_prod);
        let mut cp = load_checkpoint(ws.root(), None).expect("load cp");
        let r1_cp = cp.repos.iter_mut().find(|r| r.name == "r1").expect("r1 cp");
        r1_cp.new_target_oid = Some(merged.new_target_oid);
        r1_cp.state = RepoCheckpointState::Merged;
        r1_cp.push_status = PushStatus::NotRequested;
        save_checkpoint(ws.root(), &cp).expect("save cp");

        let aborted = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("run_abort subcase A");

        assert_eq!(aborted.exit_code, 0);
        assert_eq!(aborted.status, OverallStatus::Aborted);
        assert!(
            has_active_resumable_run(ws.root())
                .expect("cleared")
                .is_none()
        );

        assert_eq!(
            ws.repo("r1")
                .expect("r1")
                .rev_parse("refs/heads/prod")
                .expect("r1 rolled back"),
            r1_pre_prod,
            "unpushed r1 prod rolled back to prev_target_oid"
        );
        assert_eq!(
            ws.repo("r2")
                .expect("r2")
                .rev_parse("refs/heads/prod")
                .expect("r2 prod"),
            r2_pre_prod
        );
        assert_eq!(
            ws.repo("r2")
                .expect("r2")
                .current_branch()
                .expect("r2 restored")
                .as_deref(),
            Some("feature")
        );
        let r2_st = ws
            .repo("r2")
            .expect("r2")
            .open_git_repo()
            .expect("open")
            .status()
            .expect("st");
        assert!(r2_st.in_progress.is_none());
    }

    // Sub-case B: Real tiered push where tier-0 repo (r1) ALREADY PUSHED and tier-1 repo (r2)
    // hits a RebaseConflict during push retry -> `abort` refuses to reset r1 and reports
    // `AlreadyPushedCannotAutoRollback`, while safely aborting & rolling back unpushed r2!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["r1", "r2"])
            .build()
            .expect("build ws");

        ws.write_config_v5(
            r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod"]

[policies]
rejected_push = "rebase_merges_once"
no_worktree_merge = true
restore = "original"

[[repos]]
name = "r1"
path = "r1"
tags = ["default"]
push_tier = 0

[[repos]]
name = "r2"
path = "r2"
tags = ["default"]
push_tier = 1
depends_on = ["r1"]

[profiles.default]
include_tags = ["default"]
"#,
        )
        .expect("write v5");

        // Setup r1 (tier 0): clean merge & push.
        setup_branch_pair(&ws, "r1", "prod");
        let r1 = ws.repo("r1").expect("r1");
        r1.commit_file("r1.txt", "r1 master change\n", "r1 feat")
            .expect("r1 commit");
        r1.push("origin", "master").expect("r1 push master");
        r1.checkout_new_branch("feature").expect("r1 feature");

        // Setup r2 (tier 1): local merge clean against old prod, but remote prod advances with
        // conflicting edit on `conflict.txt`, triggering a RebaseConflict during push retry!
        let r2 = ws.repo("r2").expect("r2");
        r2.commit_file("conflict.txt", "line1: base\n", "base conflict file")
            .expect("base");
        r2.push("origin", "master").expect("push base");
        setup_branch_pair(&ws, "r2", "prod");
        let r2_pre_prod = r2.rev_parse("refs/heads/prod").expect("r2 pre prod");
        r2.commit_file("conflict.txt", "line1: master side\n", "r2 master edit")
            .expect("r2 master");
        r2.push("origin", "master").expect("r2 push master");
        r2.checkout_new_branch("feature").expect("r2 feature");

        // Advance bare remote `prod` on r2 with a conflicting edit on `conflict.txt`.
        ws.advance_remote_branch(
            "r2",
            "prod",
            "conflict.txt",
            "line1: remote prod side\n",
            "remote prod conflicting commit",
        )
        .expect("advance remote r2 prod");

        // Run merge with `--no-fetch --push`:
        // - r1 merges & pushes in tier 0 (Pushed!)
        // - r2 merges cleanly against stale local prod, then push fails NonFastForward,
        //   fetches, switches to prod, runs rebase --rebase-merges -> RebaseConflict -> pauses (exit 2)!
        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                no_fetch: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("tiered push pause");

        assert_eq!(paused.exit_code, 2);
        assert_eq!(paused.status, OverallStatus::PausedForIntervention);
        let r1_pushed_oid = ws
            .repo("r1")
            .expect("r1")
            .rev_parse("refs/heads/prod")
            .expect("r1 pushed oid");

        let cp = load_checkpoint(ws.root(), None).expect("load cp");
        assert!(cp.resumable);
        assert_eq!(
            cp.repos
                .iter()
                .find(|r| r.name == "r1")
                .unwrap()
                .push_status,
            PushStatus::Pushed
        );

        // Now run `abort`: r1 MUST NOT be reset; r2 MUST be aborted & rolled back to r2_pre_prod & restored to feature!
        let aborted = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("run_abort subcase B");

        assert_eq!(aborted.exit_code, 0);
        assert_eq!(aborted.status, OverallStatus::Aborted);

        let r1_rep = aborted.repos.iter().find(|r| r.name == "r1").expect("r1");
        assert_eq!(r1_rep.action, RepoAction::AbortedSkippedAlreadyPushed);
        assert!(
            r1_rep
                .issues
                .iter()
                .any(|i| i.code == IssueCode::AlreadyPushedCannotAutoRollback)
        );
        assert_eq!(
            ws.repo("r1")
                .expect("r1")
                .rev_parse("refs/heads/prod")
                .expect("r1 prod intact"),
            r1_pushed_oid,
            "already-pushed r1 MUST remain at pushed commit"
        );

        let r2_rep = aborted.repos.iter().find(|r| r.name == "r2").expect("r2");
        assert_eq!(r2_rep.action, RepoAction::Aborted);
        assert_eq!(
            ws.repo("r2")
                .expect("r2")
                .rev_parse("refs/heads/prod")
                .expect("r2 rolled back"),
            r2_pre_prod
        );
        assert_eq!(
            ws.repo("r2")
                .expect("r2")
                .current_branch()
                .expect("r2 restored")
                .as_deref(),
            Some("feature")
        );
        let r2_st = ws
            .repo("r2")
            .expect("r2")
            .open_git_repo()
            .expect("open")
            .status()
            .expect("st");
        assert!(r2_st.in_progress.is_none());
    }
}

#[test]
fn scenario_10_two_step_no_push_and_standalone_tiered_push() {
    let ws = MockWorkspace::builder()
        .with_repos(["app", "service", "core", "idle"])
        .build()
        .expect("build ws");

    ws.write_config_v5(
        r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod"]

[policies]
no_worktree_merge = true
push_noop = "only_if_ahead"
restore = "original"
concurrency = 2

[[repos]]
name = "app"
path = "app"
tags = ["default"]
depends_on = ["service"]

[[repos]]
name = "service"
path = "service"
tags = ["default"]
depends_on = ["core"]

[[repos]]
name = "core"
path = "core"
tags = ["default"]

[[repos]]
name = "idle"
path = "idle"
tags = ["default"]

[profiles.default]
include_tags = ["default"]
"#,
    )
    .expect("write v5");

    for name in ["core", "service", "app", "idle"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        if name != "idle" {
            repo.commit_file(format!("{name}.rs"), "pub fn run() {}\n", "feat")
                .expect("commit");
            repo.push("origin", "master").expect("push master");
        }
        repo.checkout_new_branch("feature").expect("feature");
        repo.write_file("local_wip.txt", "keep dirty\n")
            .expect("dirty");
    }

    // Step 1: `merge --no-push` merges locally via NoWorktree; repos stay on `feature`.
    let merge_report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge --no-push");

    assert_eq!(merge_report.exit_code, 0);
    assert_eq!(merge_report.status, OverallStatus::Succeeded);
    assert!(
        merge_report
            .checkpoint
            .as_ref()
            .is_some_and(|c| !c.resumable),
        "merge --no-push must NOT leave workspace in resumable blocked state"
    );

    for name in ["core", "service", "app"] {
        let rep = merge_report
            .repos
            .iter()
            .find(|r| r.name == name)
            .expect("rep");
        assert_eq!(rep.action, RepoAction::Merged);
        assert_eq!(rep.push_status, PushStatus::NotRequested);
        assert_eq!(rep.changed_files, vec![format!("{name}.rs")]);
        assert!(rep.new_target_oid.is_some());

        // Remote prod MUST still be at prev_target_oid (not pushed yet).
        let git_repo = ws.repo(name).expect("repo").open_git_repo().expect("open");
        let remote_oid = git_repo
            .resolve_commit("refs/remotes/origin/prod")
            .expect("remote");
        assert_eq!(Some(remote_oid.to_string()), rep.prev_target_oid);
    }
    let idle_merge = merge_report
        .repos
        .iter()
        .find(|r| r.name == "idle")
        .expect("idle");
    assert_eq!(idle_merge.action, RepoAction::Skipped);

    // Step 2: Re-running `deploy` (`push: Some(true)`) publishes the already-merged-locally `prod`
    // branches in ascending tier order (`core` -> `service` -> `app`), skipping `idle`!
    let sink = RecordingSink::new();
    let push_report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &sink,
        &NonInteractiveProvider,
    )
    .expect("deploy tiered push of already-merged prod");

    assert_eq!(push_report.exit_code, 0);
    assert_eq!(push_report.status, OverallStatus::Succeeded);
    assert_eq!(push_report.summary.succeeded, 3);
    assert_eq!(push_report.summary.skipped, 1);

    // Verify ascending tier push order via recorded `RepoProgress` pushing events.
    let pushed_order: Vec<String> = sink
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            CoreEvent::RepoProgress { repo, phase } if phase.starts_with("pushing ") => Some(repo),
            _ => None,
        })
        .collect();
    assert_eq!(pushed_order, vec!["core", "service", "app"]);

    let idle_push = push_report
        .repos
        .iter()
        .find(|r| r.name == "idle")
        .expect("idle");
    assert_eq!(idle_push.action, RepoAction::Skipped);

    for name in ["core", "service", "app"] {
        let rep = push_report
            .repos
            .iter()
            .find(|r| r.name == name)
            .expect("rep");
        assert_eq!(rep.action, RepoAction::Pushed);
        assert_eq!(rep.push_status, PushStatus::Pushed);

        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("branch").as_deref(),
            Some("feature")
        );
        let git_repo = repo.open_git_repo().expect("open");
        let local_oid = git_repo.resolve_commit("refs/heads/prod").expect("local");
        let remote_oid = git_repo
            .resolve_commit("refs/remotes/origin/prod")
            .expect("remote");
        assert_eq!(local_oid, remote_oid);
    }

    // Step 3: Re-running `deploy` (`push: Some(true)`) skips all 4 repos once remotes are up-to-date.
    let noop_push = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("second noop deploy");
    assert_eq!(noop_push.exit_code, 0);
    assert_eq!(noop_push.summary.succeeded, 0);
    assert_eq!(noop_push.summary.skipped, 4);
}

#[test]
fn scenario_11_push_non_fast_forward_rebase_merges_once_and_flow_route() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");

    ws.write_config_v5(
        r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod"]

[policies]
no_worktree_merge = true
rejected_push = "rebase_merges_once"
restore = "original"

[[repos]]
name = "alpha"
path = "alpha"
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[flows.prod]
steps = [
  { from = "master", to = "prod" }
]
"#,
    )
    .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("feature_a.txt", "feature a\n", "feat: add a")
        .expect("commit master");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout_new_branch("feature").expect("feature");

    // Advance bare remote `prod` on a non-conflicting file so push rejects with NonFastForward.
    let remote_hotfix_oid = ws
        .advance_remote_branch(
            "alpha",
            "prod",
            "hotfix_b.txt",
            "remote hotfix\n",
            "hotfix: remote prod advance",
        )
        .expect("advance remote prod");

    // Execute via data-only `--flow prod` with `--no-fetch --push` to trigger real NonFastForward on push.
    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            filter: RepoFilter::default(),
            flow: Some("prod".to_string()),
            no_fetch: true,
            restore: Some(RestorePolicy::Original),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("rebase_merges_once recovery");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.status, OverallStatus::Succeeded);
    let r = &report.repos[0];
    assert_eq!(r.action, RepoAction::Merged);
    assert_eq!(r.push_status, PushStatus::RebasedAndPushed);
    assert_eq!(r.merge_parents_count, Some(2));

    // Verify worktree was restored back to `feature` after temporary switch to `prod` for rebase!
    assert_eq!(
        alpha.current_branch().expect("restored").as_deref(),
        Some("feature")
    );

    let git_repo = alpha.open_git_repo().expect("open");
    let prod_oid = git_repo.resolve_commit("refs/heads/prod").expect("prod");
    let remote_prod_oid = git_repo
        .resolve_commit("refs/remotes/origin/prod")
        .expect("remote prod");
    assert_eq!(prod_oid, remote_prod_oid);

    // Verify rebased merge commit has 2 parents and parent[0] is the remote hotfix commit!
    let parents = git_repo.commit_parents(prod_oid.as_str()).expect("parents");
    assert_eq!(parents.len(), 2, "must preserve 2-parent merge commit");
    assert_eq!(
        parents[0], remote_hotfix_oid,
        "first parent must be the advanced remote prod tip"
    );
}

#[test]
fn merge_dry_run_preconditions_and_rebase_conflict_resume() {
    // 1. Missing --from/--to in non-interactive mode returns CoreError::Interaction (CLI exit 4).
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");
    setup_branch_pair(&ws, "alpha", "prod");

    let missing_err = run_deploy(
        ws.root(),
        &DeployOptions {
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("missing args must request interaction");
    assert!(matches!(missing_err, CoreError::Interaction(_)));

    // 2. Dry-run returns OverallStatus::Planned with zero mutations.
    let alpha = ws.repo("alpha").expect("alpha");
    let pre_prod = alpha.rev_parse("refs/heads/prod").expect("pre prod");
    alpha
        .commit_file("conflict.txt", "line1: base\n", "base")
        .expect("base");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout("prod").expect("prod");
    alpha.merge_no_ff("master", "sync base").expect("sync");
    alpha.push("origin", "prod").expect("push prod");
    let synced_prod = alpha.rev_parse("refs/heads/prod").expect("synced prod");
    assert_ne!(synced_prod, pre_prod);

    alpha.checkout("master").expect("master");
    alpha
        .commit_file("conflict.txt", "line1: master side\n", "master edit")
        .expect("master edit");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout_new_branch("feature").expect("feature");

    let dry = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::DryRun,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dry run");
    assert_eq!(dry.exit_code, 0);
    assert_eq!(dry.status, OverallStatus::Planned);
    assert_eq!(dry.repos[0].action, RepoAction::Planned);
    assert_eq!(dry.repos[0].merge_mode, Some(MergeMode::NoWorktree));
    assert_eq!(
        alpha.rev_parse("refs/heads/prod").expect("prod unchanged"),
        synced_prod
    );

    // 3. RebaseConflict during push retry -> resolve -> `resume` completes rebase, pushes, and restores!
    ws.advance_remote_branch(
        "alpha",
        "prod",
        "conflict.txt",
        "line1: remote prod side\n",
        "remote conflict",
    )
    .expect("advance remote");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("pause on rebase conflict");
    assert_eq!(paused.exit_code, 2);
    assert_eq!(paused.status, OverallStatus::PausedForIntervention);
    assert!(paused.checkpoint.as_ref().is_some_and(|c| c.resumable));

    // Resolve conflict and stage, then run `resume`.
    alpha
        .write_file("conflict.txt", "line1: resolved rebase\n")
        .expect("resolve");
    alpha.stage(&["conflict.txt"]).expect("stage");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume rebase conflict");
    assert_eq!(resumed.exit_code, 0, "resume failed: {:?}", resumed.repos);
    assert_eq!(resumed.status, OverallStatus::Succeeded);
    assert_eq!(resumed.repos[0].push_status, PushStatus::Pushed);
    assert_eq!(resumed.repos[0].merge_parents_count, Some(2));
    assert_eq!(
        alpha.current_branch().expect("restored").as_deref(),
        Some("feature")
    );
}

#[test]
fn interactive_merge_emits_pre_push_preview_before_push_confirm() {
    use mogit_core::{BranchChoice, CoreEvent, EventSink, InteractionError, InteractionProvider};
    use std::sync::{Arc, Mutex};

    struct RecordingSink {
        log: Arc<Mutex<Vec<String>>>,
    }
    impl EventSink for RecordingSink {
        fn emit(&self, event: CoreEvent) {
            if let CoreEvent::PrePushPreview(reports) = event {
                let summary: Vec<String> = reports
                    .iter()
                    .map(|r| {
                        format!(
                            "{}:{:?}:files={}",
                            r.name,
                            r.action,
                            r.changed_files.join(",")
                        )
                    })
                    .collect();
                self.log
                    .lock()
                    .expect("lock")
                    .push(format!("preview:{}", summary.join("|")));
            }
        }
    }

    struct ConfirmProvider {
        log: Arc<Mutex<Vec<String>>>,
        answer: bool,
    }
    impl InteractionProvider for ConfirmProvider {
        fn select_branch(
            &self,
            _prompt: &str,
            _choices: &[BranchChoice],
            _default: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _prompt: &str,
            _choices: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            self.log
                .lock()
                .expect("lock")
                .push(format!("confirm:{prompt}"));
            Ok(self.answer)
        }
        fn input_text(
            &self,
            _prompt: &str,
            _default: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");
    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("src/feature.rs", "pub fn x() {}\n", "feat")
        .expect("commit");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout_new_branch("feature").expect("feature");

    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = RecordingSink {
        log: Arc::clone(&log),
    };
    let provider = ConfirmProvider {
        log: Arc::clone(&log),
        answer: false,
    };

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            ..Default::default()
        },
        &ProcessGitRunner,
        &sink,
        &provider,
    )
    .expect("interactive merge");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.repos[0].action, RepoAction::Merged);
    assert_eq!(report.repos[0].push_status, PushStatus::NotRequested);

    let events = log.lock().expect("lock").clone();
    assert_eq!(events.len(), 2, "expected preview then confirm: {events:?}");
    assert_eq!(events[0], "preview:alpha:Merged:files=src/feature.rs");
    assert!(
        events[1].starts_with("confirm:Push `prod` in alpha?"),
        "unexpected confirm prompt: {}",
        events[1]
    );
}

#[test]
fn resume_and_abort_honor_global_dry_run_without_mutations() {
    let ws = build_three_repo_conflict_workspace();
    let r2 = ws.repo("r2").expect("r2");
    let r1_bare = ws.bare_remote_path("r1").expect("r1 bare");
    let r2_bare = ws.bare_remote_path("r2").expect("r2 bare");
    let r1_remote_before = bare_rev_parse(r1_bare, "refs/heads/prod");
    let r2_remote_before = bare_rev_parse(r2_bare, "refs/heads/prod");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize");
    assert_eq!(paused.exit_code, 2);

    // Resolve conflict in r2 and stage.
    r2.write_file("shared.txt", "resolved\n").expect("write");
    r2.stage(&["shared.txt"]).expect("stage");
    let r2_head_before = r2.rev_parse("HEAD").expect("head before");

    // 1. `resume --dry-run` MUST NOT commit, merge r1/r3, or push remotes!
    let dry_resume = run_resume(
        ws.root(),
        &ResumeOptions {
            run_id: None,
            dry_run: true,
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dry resume");
    assert_eq!(dry_resume.exit_code, 0);
    assert_eq!(dry_resume.status, OverallStatus::Planned);
    assert_eq!(bare_rev_parse(r1_bare, "refs/heads/prod"), r1_remote_before);
    assert_eq!(bare_rev_parse(r2_bare, "refs/heads/prod"), r2_remote_before);
    assert_eq!(r2.rev_parse("HEAD").expect("head after"), r2_head_before);
    assert!(
        has_active_resumable_run(ws.root())
            .expect("check resumable")
            .is_some()
    );

    // 2. `abort --dry-run` MUST NOT abort merge or switch branches!
    let dry_abort = run_abort(
        ws.root(),
        &AbortOptions {
            run_id: None,
            dry_run: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("dry abort");
    assert_eq!(dry_abort.exit_code, 0);
    assert_eq!(dry_abort.status, OverallStatus::Planned);
    assert_eq!(
        r2.current_branch().expect("branch").as_deref(),
        Some("prod")
    );
    assert_eq!(
        r2.open_git_repo()
            .expect("open")
            .status()
            .expect("st")
            .in_progress,
        Some(mogit_git::InProgressOp::Merging)
    );
    assert!(
        has_active_resumable_run(ws.root())
            .expect("still resumable")
            .is_some()
    );
}

#[test]
fn abort_refuses_dirty_tracked_worktree_and_post_run_extra_commits() {
    // Subcase A: tracked file modified after `merge --no-push` on checked-out target -> abort blocks (exit 3) & keeps edits.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "alpha", "prod");
        let alpha = ws.repo("alpha").expect("alpha");
        alpha
            .commit_file("app.rs", "v1\n", "feat app")
            .expect("commit");
        alpha.push("origin", "master").expect("push master");
        alpha.checkout("prod").expect("checkout prod");

        let merged = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge --no-push");
        assert_eq!(merged.exit_code, 0);
        let merged_oid = alpha.rev_parse("prod").expect("merged oid");

        // User edits a tracked file after merge --no-push.
        alpha
            .write_file("app.rs", "user local edit after merge\n")
            .expect("edit tracked file");

        let aborted = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(aborted.exit_code, 3);
        assert_eq!(aborted.status, OverallStatus::Blocked);
        assert_eq!(aborted.repos[0].action, RepoAction::Blocked);
        assert_eq!(alpha.rev_parse("prod").expect("prod intact"), merged_oid);
        assert_eq!(
            std::fs::read_to_string(alpha.path().join("app.rs")).expect("read edit"),
            "user local edit after merge\n"
        );
    }

    // Subcase B: user adds an extra commit after `merge --no-push` -> abort blocks (exit 3) & keeps extra commit.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "alpha", "prod");
        let alpha = ws.repo("alpha").expect("alpha");
        alpha
            .commit_file("app.rs", "v1\n", "feat app")
            .expect("commit");
        alpha.push("origin", "master").expect("push master");
        alpha.checkout_new_branch("feature").expect("feature");

        let merged = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge --no-push");
        assert_eq!(merged.exit_code, 0);

        alpha.checkout("prod").expect("checkout prod");
        let extra_oid = alpha
            .commit_file("extra.txt", "post-merge commit\n", "extra user commit")
            .expect("extra commit");
        alpha.checkout("feature").expect("back to feature");

        let aborted = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(aborted.exit_code, 3);
        assert_eq!(aborted.status, OverallStatus::Blocked);
        assert_eq!(alpha.rev_parse("prod").expect("extra intact"), extra_oid);
    }
}

#[test]
fn standalone_push_rebase_conflict_abort_preserves_pre_push_local_commits() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let alpha = ws.repo("alpha").expect("alpha");
    let local_oid = alpha
        .commit_file("README.md", "# alpha\nlocal commit\n", "local work")
        .expect("local commit");

    // Advance remote master with conflicting README edit.
    ws.advance_remote_branch(
        "alpha",
        "master",
        "README.md",
        "# alpha\nremote commit\n",
        "remote work",
    )
    .expect("advance remote");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), Some("master"), false);

    let aborted = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort push");
    assert_eq!(aborted.exit_code, 0);
    assert_eq!(
        alpha.rev_parse("master").expect("master after abort"),
        local_oid,
        "aborting standalone push must restore the pre-push local commit, NOT reset to remote!"
    );
}

#[test]
fn abort_detects_commit_published_from_another_clone_via_ls_remote() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("a.txt", "hello\n", "feat a")
        .expect("commit");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout_new_branch("feature").expect("feature");

    let merged = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge --no-push");
    assert_eq!(merged.exit_code, 0);
    let merged_oid = alpha.rev_parse("prod").expect("merged oid");

    // Push `prod` directly from a separate clone so `alpha`'s `refs/remotes/origin/prod` stays stale!
    let other_dir = tempfile::TempDir::new().expect("other clone");
    let alpha_path = alpha.path().to_string_lossy().into_owned();
    let bare_path = ws
        .bare_remote_path("alpha")
        .expect("bare")
        .to_string_lossy()
        .into_owned();
    let status = std::process::Command::new("git")
        .args(["clone", &alpha_path, other_dir.path().to_str().unwrap()])
        .status()
        .expect("clone");
    assert!(status.success());
    let push_st = std::process::Command::new("git")
        .current_dir(other_dir.path())
        .args(["push", &bare_path, &format!("{merged_oid}:refs/heads/prod")])
        .status()
        .expect("push from clone");
    assert!(push_st.success());

    let aborted = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(aborted.exit_code, 0);
    assert_eq!(
        aborted.repos[0].action,
        RepoAction::AbortedSkippedAlreadyPushed
    );
    assert!(
        aborted.repos[0]
            .issues
            .iter()
            .any(|i| i.code == IssueCode::AlreadyPushedCannotAutoRollback)
    );
    assert_eq!(
        alpha.rev_parse("prod").expect("prod preserved"),
        merged_oid,
        "already-published merge commit must NOT be rolled back!"
    );
}

#[test]
fn interactive_push_refuses_when_target_branch_moves_after_preview() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::path::PathBuf;

    struct MutatingConfirmProvider {
        repo_path: PathBuf,
    }
    impl InteractionProvider for MutatingConfirmProvider {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, _prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            // Simulate another terminal appending an unconfirmed commit onto `prod` during prompt!
            std::fs::write(self.repo_path.join("sneaky.txt"), "unconfirmed\n").unwrap();
            assert!(
                std::process::Command::new("git")
                    .current_dir(&self.repo_path)
                    .args(["add", "sneaky.txt"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                std::process::Command::new("git")
                    .current_dir(&self.repo_path)
                    .args(["commit", "-m", "sneaky commit"])
                    .status()
                    .unwrap()
                    .success()
            );
            Ok(true)
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("a.txt", "feat\n", "feat")
        .expect("commit");
    alpha.push("origin", "master").expect("push");
    alpha.checkout("prod").expect("checkout prod");
    let bare = ws.bare_remote_path("alpha").expect("bare");
    let remote_before = bare_rev_parse(bare, "refs/heads/prod");

    let provider = MutatingConfirmProvider {
        repo_path: alpha.path().to_path_buf(),
    };
    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &provider,
    )
    .expect("run_merge");

    assert_eq!(report.exit_code, 1);
    assert_eq!(report.repos[0].push_status, PushStatus::Failed);
    assert_eq!(
        bare_rev_parse(bare, "refs/heads/prod"),
        remote_before,
        "unconfirmed commit appended after preview must NEVER be pushed!"
    );
}

#[test]
fn standalone_push_without_branch_flag_resumes_per_repo_branches() {
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");

    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");

    // Repo A stays on `master` with a clean local commit.
    let a_oid = a.commit_file("a.txt", "a\n", "a commit").expect("a commit");

    // Repo B is on `topic` with a conflicting edit vs remote `topic`.
    b.checkout_new_branch("topic").expect("b topic");
    b.push_set_upstream("origin", "topic")
        .expect("push topic base");
    b.commit_file("README.md", "# b\nlocal topic\n", "b local topic")
        .expect("b local");
    ws.advance_remote_branch(
        "b",
        "topic",
        "README.md",
        "# b\nremote topic\n",
        "b remote topic",
    )
    .expect("advance b remote topic");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), None, false);

    // Resolve rebase conflict on B's `topic` branch and resume.
    b.write_file("README.md", "# b\nresolved topic\n")
        .expect("resolve");
    b.stage(&["README.md"]).expect("stage");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(resumed.exit_code, 0, "resumed: {resumed:?}");

    let a_bare = ws.bare_remote_path("a").expect("a bare");
    let b_bare = ws.bare_remote_path("b").expect("b bare");
    assert_eq!(bare_rev_parse(a_bare, "refs/heads/master"), a_oid.as_str());
    let b_local_topic = b.rev_parse("topic").expect("b topic oid");
    assert_eq!(
        bare_rev_parse(b_bare, "refs/heads/topic"),
        b_local_topic.as_str(),
        "resume must push B's per-repo `topic` branch, not A's `master`!"
    );
}

#[test]
fn resume_rejects_manual_merge_abort_before_merging_or_pushing_any_repo() {
    let ws = build_three_repo_conflict_workspace();
    let r1_bare = ws.bare_remote_path("r1").expect("r1 bare");
    let r2_bare = ws.bare_remote_path("r2").expect("r2 bare");
    let r3_bare = ws.bare_remote_path("r3").expect("r3 bare");
    let r1_remote_before = bare_rev_parse(r1_bare, "refs/heads/prod");
    let r2_remote_before = bare_rev_parse(r2_bare, "refs/heads/prod");
    let r3_remote_before = bare_rev_parse(r3_bare, "refs/heads/prod");
    let r1_local_before = ws.repo("r1").expect("r1").rev_parse("prod").expect("r1");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize");
    assert_eq!(paused.exit_code, 2);

    // User manually runs `git merge --abort` instead of resolving conflict!
    ws.repo("r2")
        .expect("r2")
        .run_git(&["merge", "--abort"])
        .expect("manual merge abort");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(resumed.exit_code, 1);
    assert_eq!(resumed.status, OverallStatus::Failed);
    // ZERO pending merges and ZERO remote pushes should have occurred!
    assert_eq!(
        ws.repo("r1").expect("r1").rev_parse("prod").expect("r1"),
        r1_local_before
    );
    assert_eq!(bare_rev_parse(r1_bare, "refs/heads/prod"), r1_remote_before);
    assert_eq!(bare_rev_parse(r2_bare, "refs/heads/prod"), r2_remote_before);
    assert_eq!(bare_rev_parse(r3_bare, "refs/heads/prod"), r3_remote_before);
}

#[test]
fn merge_blocks_linked_worktree_and_defers_target_fast_forward_until_all_repos_pass_preflight() {
    // Subcase A: Repo A's `prod` is behind remote, Repo B misses source under `missing_branch = fail`
    // -> exits 3 with Repo A's local `prod` and worktree 100% untouched!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "a", "prod");
        setup_branch_pair(&ws, "b", "prod");

        let a = ws.repo("a").expect("a");
        let a_prod_before = a.rev_parse("prod").expect("a prod before");
        a.checkout_new_branch("feat-only-in-a").expect("feat");
        a.commit_file("feat.txt", "feat\n", "feat")
            .expect("commit feat");
        a.checkout("prod").expect("checkout prod");

        // Advance bare remote `prod` on A so A's local `prod` is behind remote.
        ws.advance_remote_branch("a", "prod", "remote_only.txt", "remote\n", "remote prod")
            .expect("advance remote");

        let report = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat-only-in-a".to_string()),
                to: Some("prod".to_string()),
                missing_branch: Some(MissingBranchPolicy::Fail),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge blocked");

        assert_eq!(report.exit_code, 3);
        assert_eq!(report.status, OverallStatus::Blocked);
        assert_eq!(
            a.rev_parse("prod").expect("a prod after"),
            a_prod_before,
            "Repo A local target must NOT be fast-forwarded when workspace pre-flight blocks!"
        );
        assert!(
            !a.path().join("remote_only.txt").exists(),
            "Repo A working tree must NOT be mutated when workspace pre-flight blocks!"
        );
    }

    // Subcase B: target branch checked out in a separate linked worktree -> merge blocks (exit 3) cleanly.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "alpha", "prod");
        let alpha = ws.repo("alpha").expect("alpha");
        alpha
            .commit_file("feature.txt", "feat\n", "feat")
            .expect("commit");
        alpha.push("origin", "master").expect("push master");
        alpha.checkout_new_branch("feature").expect("feature");

        let wt_dir = ws.root().join("linked-prod");
        alpha
            .add_worktree(&wt_dir, "prod", false)
            .expect("add linked wt");
        let wt_git = mogit_git::GitRepo::open(&wt_dir, ProcessGitRunner).expect("open wt");

        let report = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge blocked by linked wt");

        assert_eq!(report.exit_code, 3);
        assert_eq!(report.status, OverallStatus::Blocked);
        assert!(!wt_git.status().expect("wt clean").is_dirty());
    }
}

#[test]
fn cancelled_push_confirm_restores_worktree_and_saves_completed_local_checkpoint() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};

    struct CancellingConfirm;
    impl InteractionProvider for CancellingConfirm {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, _prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_config_v5(
        r#"version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod"]

[policies]
missing_branch = "skip"
dirty_worktree = "fail"
merge_strategy = "no_ff"
no_worktree_merge = false
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[[repos]]
name = "alpha"
path = "alpha"
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
    )
    .expect("v5");
    setup_branch_pair(&ws, "alpha", "prod");
    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .commit_file("a.rs", "pub fn a() {}\n", "feat a")
        .expect("commit");
    alpha.push("origin", "master").expect("push master");
    alpha.checkout_new_branch("feature").expect("feature");

    let report = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &CancellingConfirm,
    )
    .expect("cancelled push confirm should still finalize local merge");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.status, OverallStatus::Succeeded);
    assert_eq!(report.repos[0].action, RepoAction::Merged);
    assert_eq!(report.repos[0].push_status, PushStatus::NotRequested);
    // Worktree MUST be restored back to `feature` despite `no_worktree_merge = false`!
    assert_eq!(
        alpha.current_branch().expect("restored").as_deref(),
        Some("feature")
    );
    let cp = load_checkpoint(ws.root(), None).expect("cp");
    assert_eq!(cp.status, OverallStatus::Succeeded);
    assert!(!cp.resumable);
    assert!(!cp.push_intent);
}

#[test]
fn finding_1_stale_local_source_uses_origin_head_resolves_and_all_missing_blocks() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "alpha", "prod");
    setup_branch_pair(&ws, "beta", "prod");

    let alpha = ws.repo("alpha").expect("alpha");
    let beta = ws.repo("beta").expect("beta");
    alpha
        .checkout_new_branch("feature/work")
        .expect("alpha feat");
    beta.checkout_new_branch("feature/work").expect("beta feat");

    // Advance remote `master` on alpha while local `master` stays stale!
    let remote_master_oid = ws
        .advance_remote_branch(
            "alpha",
            "master",
            "from_remote.txt",
            "remote master\n",
            "remote master",
        )
        .expect("advance alpha master");
    // Advance remote `prod` on beta so beta is behind remote prod (and already merged wrt master).
    let beta_remote_prod = ws
        .advance_remote_branch("beta", "prod", "beta_prod.txt", "beta prod\n", "beta prod")
        .expect("advance beta prod");

    // 1. Typo `--from nonexistent-branch` missing in ALL repos must return Blocked (exit 3).
    let typo_rep = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("nonexistent-branch".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("typo merge");
    assert_eq!(typo_rep.exit_code, 3);
    assert_eq!(typo_rep.status, OverallStatus::Blocked);

    // 2. Merge `--from master --to prod`: alpha must merge newer `origin/master` commit (not stale local master),
    // and skipped beta's local `prod` must be fast-forwarded to `origin/prod` after Step 4 passes.
    let ok = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge stale local master");
    assert_eq!(ok.exit_code, 0, "ok: {ok:?}");
    let alpha_git = alpha.open_git_repo().expect("open alpha");
    let alpha_prod_oid = alpha.rev_parse("prod").expect("alpha prod oid");
    assert!(
        alpha_git
            .is_ancestor(&remote_master_oid, &alpha_prod_oid)
            .expect("ancestor"),
        "alpha prod must contain newer origin/master commit"
    );
    assert_eq!(
        beta.rev_parse("prod").expect("beta prod"),
        beta_remote_prod,
        "skipped beta local prod must fast-forward to origin/prod"
    );

    // 3. `--from HEAD` resolves cleanly.
    alpha
        .commit_file("head_feat.txt", "head\n", "commit on HEAD")
        .expect("head commit");
    let head_oid = alpha.rev_parse("HEAD").expect("head oid");
    let head_merge = run_deploy(
        ws.root(),
        &DeployOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            from: Some("HEAD".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            no_fetch: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge HEAD");
    assert_eq!(head_merge.exit_code, 0, "head_merge: {head_merge:?}");
    let alpha_prod_after_head = alpha.rev_parse("prod").expect("alpha prod after head");
    assert!(
        alpha_git
            .is_ancestor(&head_oid, &alpha_prod_after_head)
            .expect("head ancestor")
    );
}

#[test]
fn finding_2_deploy_pushes_already_merged_ahead_repos_and_fails_cleanly_on_non_ff() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "core", "prod");
    setup_branch_pair(&ws, "api", "prod");

    for name in ["core", "api"] {
        let r = ws.repo(name).expect("repo");
        r.checkout_new_branch("feat").expect("feat");
        r.commit_file(format!("{name}.txt"), "v1\n", "feat commit")
            .expect("commit");
    }

    // Step 1: Local-only `merge` (no push) creates local merges on `prod`.
    let local_merge = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("local merge");
    assert_eq!(local_merge.exit_code, 0);

    // Step 2: `deploy` pushes both AlreadyMerged+ahead repos cleanly!
    let deploy_ok = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy ahead");
    assert_eq!(deploy_ok.exit_code, 0, "deploy_ok: {deploy_ok:?}");
    for name in ["core", "api"] {
        let rep = deploy_ok
            .repos
            .iter()
            .find(|r| r.name == name)
            .expect("rep");
        assert_eq!(rep.action, RepoAction::Pushed);
        assert_eq!(rep.push_status, PushStatus::Pushed);
        let bare = ws.bare_remote_path(name).expect("bare");
        assert_eq!(
            bare_rev_parse(bare, "refs/heads/prod"),
            ws.repo(name)
                .expect("r")
                .rev_parse("prod")
                .expect("local")
                .as_str()
        );
    }

    // Step 3: If an AlreadyMerged local target diverged from remote, deploy fails cleanly (no auto-rebase).
    let core = ws.repo("core").expect("core");
    core.checkout("prod").expect("checkout prod");
    let local_div_oid = core
        .commit_file("local_hist.txt", "local\n", "local hist")
        .expect("local hist");
    core.checkout("feat").expect("back to feat");
    ws.advance_remote_branch("core", "prod", "remote_hist.txt", "remote\n", "remote hist")
        .expect("advance remote");

    let deploy_div = run_deploy(
        ws.root(),
        &DeployOptions {
            filter: RepoFilter {
                repos: vec!["core".to_string()],
                ..Default::default()
            },
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            no_fetch: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy diverged");
    assert_eq!(deploy_div.exit_code, 1);
    assert_eq!(deploy_div.status, OverallStatus::Failed);
    // Local historical commit must NOT have been rebased.
    assert_eq!(core.rev_parse("prod").expect("prod"), local_div_oid);
}

#[test]
fn finding_4_multistep_flow_stops_on_cancel_and_resumes_remaining_steps() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};

    struct DeclineConfirm;
    impl InteractionProvider for DeclineConfirm {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, _prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            Ok(false)
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    // Subcase A: Declining push confirm on Step 1 stops the flow without touching `prod`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_config_v5(
            r#"version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "test", "prod"]

[policies]
missing_branch = "skip"
dirty_worktree = "fail"
merge_strategy = "no_ff"
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[flows.release]
steps = [
  { from = "feature", to = "test" },
  { from = "test", to = "prod" },
]

[[repos]]
name = "api"
path = "api"
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
        )
        .expect("v5");
        setup_branch_pair(&ws, "api", "test");
        setup_branch_pair(&ws, "api", "prod");
        let api = ws.repo("api").expect("api");
        let prod_before = api.rev_parse("prod").expect("prod before");
        api.checkout_new_branch("feature").expect("feature");
        api.commit_file("f.txt", "feat\n", "feat").expect("commit");

        let rep = run_deploy(
            ws.root(),
            &DeployOptions {
                flow: Some("release".to_string()),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &DeclineConfirm,
        )
        .expect("flow stopped");
        assert_eq!(rep.exit_code, 0);
        // Step 1 merged into `test` locally, Step 2 MUST NOT have touched `prod`!
        assert_ne!(api.rev_parse("test").expect("test"), prod_before);
        assert_eq!(api.rev_parse("prod").expect("prod"), prod_before);
    }

    // Subcase B: Conflict on Step 1 pauses, and `run_resume` completes Step 1 AND runs Step 2 (`test -> prod`)!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_config_v5(
            r#"version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "test", "prod"]

[policies]
missing_branch = "skip"
dirty_worktree = "fail"
merge_strategy = "no_ff"
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[flows.release]
steps = [
  { from = "feature", to = "test" },
  { from = "test", to = "prod" },
]

[[repos]]
name = "api"
path = "api"
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
        )
        .expect("v5");
        setup_branch_pair(&ws, "api", "prod");
        ws.create_conflict_pair("api", "master", "test", "feature", "conf.txt")
            .expect("conflict pair");
        let api = ws.repo("api").expect("api");
        api.push_set_upstream("origin", "test").expect("push test");
        api.push_set_upstream("origin", "feature")
            .expect("push feature");
        let prod_before = api.rev_parse("prod").expect("prod before");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                flow: Some("release".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("paused step 1");
        assert_eq!(paused.exit_code, 2);

        api.write_file("conf.txt", "resolved cleanly\n")
            .expect("resolve");
        api.stage(&["conf.txt"]).expect("stage");

        let resumed = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume flow");
        assert_eq!(resumed.exit_code, 0, "resumed: {resumed:?}");

        let bare = ws.bare_remote_path("api").expect("bare");
        assert_ne!(
            bare_rev_parse(bare, "refs/heads/prod"),
            prod_before.as_str(),
            "resume must continue remaining step `test -> prod` and push prod!"
        );
    }
}

#[test]
fn finding_5_abort_and_resume_honor_repo_filters_and_reject_unknown_names() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "core", "prod");
    setup_branch_pair(&ws, "api", "prod");

    for name in ["core", "api"] {
        let r = ws.repo(name).expect("r");
        r.checkout_new_branch("feat").expect("feat");
        r.commit_file(format!("{name}.txt"), "v1\n", "feat")
            .expect("commit");
    }
    let core_prod_before = ws.repo("core").expect("c").rev_parse("prod").expect("c");
    let api_prod_before = ws.repo("api").expect("a").rev_parse("prod").expect("a");

    let merged = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge");
    assert_eq!(merged.exit_code, 0);
    let core_prod_merged = ws.repo("core").expect("c").rev_parse("prod").expect("c");
    assert_ne!(core_prod_merged, core_prod_before);

    // Unknown repo filter on abort/resume returns InvalidArguments.
    assert!(matches!(
        run_abort(
            ws.root(),
            &AbortOptions {
                filter: RepoFilter {
                    repos: vec!["typo".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
        ),
        Err(CoreError::InvalidArguments { .. })
    ));
    assert!(matches!(
        run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    exclude: vec!["typo".to_string()],
                    ..Default::default()
                },
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        ),
        Err(CoreError::InvalidArguments { .. })
    ));

    // Abort ONLY `api` -> `api` rolls back to `api_prod_before`, `core` stays merged!
    let partial_abort = run_abort(
        ws.root(),
        &AbortOptions {
            filter: RepoFilter {
                repos: vec!["api".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("partial abort");
    assert_eq!(partial_abort.exit_code, 0);
    assert_eq!(
        ws.repo("api").expect("a").rev_parse("prod").expect("a"),
        api_prod_before
    );
    assert_eq!(
        ws.repo("core").expect("c").rev_parse("prod").expect("c"),
        core_prod_merged
    );
}

#[test]
fn findings_7_and_13_abort_protects_untouched_repos_handles_pre_mutation_conflict_and_post_ide_commit()
 {
    // Subcase A: Pre-mutation conflict (`materialize_conflicts = false`) updates latest.json
    // so a subsequent `abort` does NOT roll back an earlier completed merge run!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "api", "prod");
        let api = ws.repo("api").expect("api");
        api.checkout_new_branch("clean-feat").expect("clean-feat");
        api.commit_file("clean.txt", "clean\n", "clean commit")
            .expect("clean");

        let first = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("clean-feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("first clean merge");
        assert_eq!(first.exit_code, 0);
        let prod_after_first = api.rev_parse("prod").expect("prod after first");

        // Now create a conflict pair and run non-materializing merge -> exit 2.
        ws.create_conflict_pair("api", "master", "test", "bad-feat", "conf.txt")
            .expect("conflict pair");
        api.push_set_upstream("origin", "test").expect("push test");
        api.push_set_upstream("origin", "bad-feat")
            .expect("push bad-feat");

        let second = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("bad-feat".to_string()),
                to: Some("test".to_string()),
                materialize_conflicts: false,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("second conflict predict");
        assert_eq!(second.exit_code, 2);

        // Running `abort` now targets the second (zero-mutation) run, NOT the first run!
        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort second");
        assert_eq!(ab.exit_code, 0);
        assert_eq!(
            api.rev_parse("prod").expect("prod still intact"),
            prod_after_first
        );
    }

    // Subcase B: Paused conflict in r2, r1 untouched Pending with user's manual git merge ->
    // user resolves & commits r2 in IDE -> `mogit abort` rolls back r2 cleanly AND leaves r1's manual merge untouched!
    {
        let ws = build_three_repo_conflict_workspace();
        let r1 = ws.repo("r1").expect("r1");
        let r2 = ws.repo("r2").expect("r2");
        let r2_prod_before = r2.rev_parse("prod").expect("r2 prod before");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("materialize");
        assert_eq!(paused.exit_code, 2);

        // User starts an unrelated manual `git merge --no-commit` in untouched Pending repo `r1`.
        r1.checkout_new_branch("manual-other")
            .expect("manual-other");
        r1.commit_file("manual.txt", "m\n", "manual")
            .expect("manual");
        r1.checkout("master").expect("back to master");
        r1.run_git(&["merge", "--no-ff", "--no-commit", "manual-other"])
            .expect("start manual merge in r1");

        // User resolves AND commits the paused conflict in `r2` inside IDE.
        r2.write_file("shared.txt", "resolved in IDE\n")
            .expect("resolve r2");
        r2.stage(&["shared.txt"]).expect("stage r2");
        r2.run_git(&["commit", "--no-edit"]).expect("IDE commit r2");

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort post-IDE commit");
        assert_eq!(ab.exit_code, 0, "ab: {ab:?}");
        // r2 rolled back cleanly to pre-merge OID!
        assert_eq!(r2.rev_parse("prod").expect("r2 prod after"), r2_prod_before);
        // r1's unrelated manual merge is STILL in progress (untouched by mogit abort)!
        assert_eq!(
            r1.open_git_repo()
                .expect("open r1")
                .status()
                .expect("st")
                .in_progress,
            Some(InProgressOp::Merging)
        );
    }
}

#[test]
fn finding_12_resume_keeps_resumable_on_transient_error_blocks_markers_and_accepts_fixup_commit() {
    // Subcase A: Conflict markers staged -> resume blocks (keeps resumable), then transient
    // `.git/index.lock` failure keeps resumable, then removing lock + retry succeeds!
    {
        let ws = build_three_repo_conflict_workspace();
        let r2 = ws.repo("r2").expect("r2");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("materialize");
        assert_eq!(paused.exit_code, 2);

        // Stage unresolved conflict markers -> diff --cached --check blocks resume.
        r2.write_file(
            "shared.txt",
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> master\n",
        )
        .expect("write markers");
        r2.stage(&["shared.txt"]).expect("stage markers");
        let blocked = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume blocked by markers");
        assert_eq!(blocked.exit_code, 2);
        assert_eq!(blocked.status, OverallStatus::PausedForIntervention);
        assert!(
            blocked
                .repos
                .iter()
                .find(|r| r.name == "r2")
                .expect("r2")
                .issues
                .iter()
                .any(|i| i.code == IssueCode::DiffCheckFailed)
        );
        assert!(load_checkpoint(ws.root(), None).expect("cp").resumable);

        // Resolve cleanly, add a post-resolution fixup commit, AND advance `origin/master`
        // to verify pinned `source_oid` + 2-parent ancestry verification!
        r2.write_file("shared.txt", "resolved cleanly\n")
            .expect("resolve");
        r2.stage(&["shared.txt"]).expect("stage");
        r2.run_git(&["commit", "--no-edit"]).expect("commit merge");
        r2.commit_file("fixup.txt", "fixup after merge\n", "fixup")
            .expect("fixup commit");
        ws.advance_remote_branch("r2", "master", "later.txt", "later\n", "later master")
            .expect("advance master after pause");

        // Inject a transient `.git/index.lock` on r1 (or r2) to simulate failure during resume?
        // Actually put `.git/index.lock` on r2? No, r2 is already committed on `prod`, and needs checkout back to `master`!
        let lock_file = r2.path().join(".git/index.lock");
        fs::write(&lock_file, "locked").expect("write index.lock");
        let transient = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("transient fail");
        assert_eq!(transient.exit_code, 1);
        assert!(
            load_checkpoint(ws.root(), None).expect("cp").resumable,
            "checkpoint MUST remain resumable after transient failure"
        );

        // Remove lock and retry resume -> succeeds!
        fs::remove_file(&lock_file).expect("rm index.lock");
        let recovered = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("retry resume");
        assert_eq!(recovered.exit_code, 0, "recovered: {recovered:?}");
        assert!(!load_checkpoint(ws.root(), None).expect("cp").resumable);
    }
}

#[test]
fn finding_14_push_surfaces_remote_pre_receive_hook_stderr() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");

    let bare = ws.bare_remote_path("api").expect("bare");
    let hook = bare.join("hooks/pre-receive");
    fs::write(
        &hook,
        "#!/bin/sh\necho 'policy: JIRA ticket missing' >&2\nexit 1\n",
    )
    .expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let api = ws.repo("api").expect("api");
    api.commit_file("a.txt", "hello\n", "add a")
        .expect("commit");
    api.push("origin", "master").ok();

    let pushed = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy push rejected");
    assert_eq!(pushed.exit_code, 1);
    let rep = &pushed.repos[0];
    assert_eq!(rep.action, RepoAction::Failed);
    let joined_issues: String = rep
        .issues
        .iter()
        .map(|i| i.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined_issues.contains("policy: JIRA ticket missing"),
        "hook stderr must surface in issues: {joined_issues}"
    );
    assert!(
        rep.raw_outputs
            .iter()
            .any(|r| r.stderr.contains("policy: JIRA ticket missing")),
        "hook stderr must surface in raw_outputs: {:?}",
        rep.raw_outputs
    );
}

#[test]
fn round2_finding_1_resume_prompts_interactively_and_excludes_aborted_repos_in_flow() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::sync::Mutex as StdMutex;

    struct RecordingConfirm {
        prompts: StdMutex<Vec<String>>,
        answers: StdMutex<Vec<bool>>,
    }
    impl InteractionProvider for RecordingConfirm {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            self.prompts.lock().expect("lock").push(prompt.to_string());
            let mut q = self.answers.lock().expect("lock");
            Ok(if q.is_empty() { true } else { q.remove(0) })
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");
    ws.write_config_v5(
        r#"version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "test", "prod"]

[policies]
missing_branch = "skip"
dirty_worktree = "fail"
merge_strategy = "no_ff"
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[flows.release]
steps = [
  { from = "feature", to = "test" },
  { from = "test", to = "prod" },
]

[[repos]]
name = "core"
path = "core"
tags = ["default"]

[[repos]]
name = "api"
path = "api"
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
    )
    .expect("v5");

    setup_branch_pair(&ws, "core", "test");
    setup_branch_pair(&ws, "core", "prod");
    let core = ws.repo("core").expect("core");
    core.checkout_new_branch("feature").expect("core feat");
    core.commit_file("core.txt", "core feat\n", "core feat")
        .expect("core commit");
    core.push_set_upstream("origin", "feature").expect("push");

    setup_branch_pair(&ws, "api", "prod");
    ws.create_conflict_pair("api", "master", "test", "feature", "conf.txt")
        .expect("api conflict");
    let api = ws.repo("api").expect("api");
    api.push_set_upstream("origin", "test").expect("push test");
    api.push_set_upstream("origin", "feature")
        .expect("push feat");
    let api_prod_before =
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod");
    let core_prod_before = bare_rev_parse(
        ws.bare_remote_path("core").expect("bare"),
        "refs/heads/prod",
    );

    // Step 1 interactive deploy (push: None) materializes conflict on `api`.
    let confirm_materialize = RecordingConfirm {
        prompts: StdMutex::new(Vec::new()),
        answers: StdMutex::new(vec![true]),
    };
    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            flow: Some("release".to_string()),
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &confirm_materialize,
    )
    .expect("paused");
    assert_eq!(paused.exit_code, 2);

    // Abort ONLY `api` -> `api` must NOT participate in Step 2 (`test -> prod`)!
    let ab = run_abort(
        ws.root(),
        &AbortOptions {
            filter: RepoFilter {
                repos: vec!["api".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort api");
    assert_eq!(ab.exit_code, 0);

    // Interactive `resume` answers Yes to pushing `test`, and No to pushing `prod`!
    let confirm_resume = RecordingConfirm {
        prompts: StdMutex::new(Vec::new()),
        answers: StdMutex::new(vec![true, false]),
    };
    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: false,
            yes: false,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &confirm_resume,
    )
    .expect("interactive resume");
    assert_eq!(resumed.exit_code, 0, "resumed: {resumed:?}");

    let prompts = confirm_resume.prompts.lock().expect("lock").clone();
    assert_eq!(
        prompts.len(),
        2,
        "interactive resume must ask before pushing BOTH test and prod: {prompts:?}"
    );
    assert!(prompts[0].contains("test"), "prompt 0: {}", prompts[0]);
    assert!(prompts[1].contains("prod"), "prompt 1: {}", prompts[1]);

    // Declined pushing `prod`, so neither remote `prod` moved; and aborted `api` wasn't even merged locally into `prod`!
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("core").expect("bare"),
            "refs/heads/prod"
        ),
        core_prod_before
    );
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod"),
        api_prod_before
    );
    assert_eq!(
        api.rev_parse("prod").expect("api prod").as_str(),
        api_prod_before
    );
}

#[test]
fn round2_finding_3_push_refuses_auto_rebase_when_local_history_was_rewritten() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let api = ws.repo("api").expect("api");
    let base_oid = api.rev_parse("HEAD").expect("base");
    api.checkout_new_branch("feature").expect("feature");
    api.push_set_upstream("origin", "feature")
        .expect("push base");
    let old_oid = api
        .commit_file("secret.txt", "SECRET=leaked\n", "accidental secret")
        .expect("commit secret");
    // Push `old_oid` directly to bare remote URL so `refs/remotes/origin/feature` stays at `base_oid`
    // (simulating stale tracking ref under `--no-fetch` so preflight proceeds to `execute_tiered_push`).
    let bare_url = ws
        .bare_remote_path("api")
        .expect("bare")
        .to_str()
        .expect("utf8")
        .to_string();
    api.run_git(&["push", &bare_url, "feature:refs/heads/feature"])
        .expect("push secret to bare");
    let _ = base_oid;

    // User locally amends the commit to remove the secret!
    api.write_file("secret.txt", "CLEAN=true\n")
        .expect("clean secret");
    api.stage(&["secret.txt"]).expect("stage clean");
    api.run_git(&["commit", "--amend", "-m", "clean commit"])
        .expect("amend");
    let amended_oid = api.rev_parse("HEAD").expect("amended");
    assert_ne!(amended_oid, old_oid);
    api.checkout_new_branch("topic-merge").expect("topic");
    api.commit_file("extra.txt", "ok\n", "extra")
        .expect("extra");
    api.checkout("feature").expect("back feature");

    // `deploy` MUST refuse auto-rebase when local target history was rewritten instead of resurrecting `old_oid`!
    let res = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("topic-merge".to_string()),
            to: Some("feature".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy rewritten guard");
    assert_eq!(res.exit_code, 1);
    assert_eq!(res.repos[0].action, RepoAction::Failed);
    assert!(
        res.repos[0]
            .issues
            .iter()
            .any(|i| i.message.contains("rewritten") && i.message.contains("--force-with-lease")),
        "issues: {:?}",
        res.repos[0].issues
    );
    // Remote `feature` stayed at `old_oid` and local `feature` was NOT rebased onto `old_oid`!
    assert!(
        !api.open_git_repo()
            .expect("open")
            .is_ancestor(&old_oid, &api.rev_parse("HEAD").expect("head after"))
            .expect("is_ancestor")
    );
}

#[test]
fn round2_finding_5_abort_rolls_back_failed_push_and_retries_after_index_lock() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "test");

    let api = ws.repo("api").expect("api");
    let test_before = api.rev_parse("test").expect("test before");
    api.checkout_new_branch("feat").expect("feat");
    api.commit_file("f.txt", "feat\n", "feat").expect("commit");

    // Install rejecting pre-receive hook so deploy merges locally then push fails (`state = Failed`).
    let hook = ws
        .bare_remote_path("api")
        .expect("bare")
        .join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho 'rejected' >&2\nexit 1\n").expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let deploy = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("test".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy fail push");
    assert_eq!(deploy.exit_code, 1);
    assert_ne!(api.rev_parse("test").expect("test merged"), test_before);

    // `mogit abort` MUST roll back `api`'s local `test` merge commit even though its state was `Failed`!
    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort failed push");
    assert_eq!(ab.exit_code, 0, "ab: {ab:?}");
    assert_eq!(ab.repos[0].action, RepoAction::Aborted);
    assert_eq!(
        api.rev_parse("test").expect("test rolled back"),
        test_before
    );
}

#[test]
fn round2_finding_6_abort_refuses_to_discard_extra_commits_after_rebase_continue() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feat").expect("feat");
    api.push_set_upstream("origin", "feat").expect("push feat");
    api.commit_file("README.md", "# api\nlocal edit\n", "local edit")
        .expect("local edit");
    ws.advance_remote_branch(
        "api",
        "feat",
        "README.md",
        "# api\nremote edit\n",
        "remote edit",
    )
    .expect("remote edit");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), None, false);

    // User finishes rebase AND adds 2 brand-new commits!
    api.write_file("README.md", "# api\nresolved\n")
        .expect("resolve");
    api.stage(&["README.md"]).expect("stage");
    api.run_git(&["-c", "core.editor=true", "rebase", "--continue"])
        .expect("rebase continue");
    api.commit_file("extra1.txt", "e1\n", "extra 1")
        .expect("extra1");
    let extra2 = api
        .commit_file("extra2.txt", "e2\n", "extra 2")
        .expect("extra2");

    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort blocked");
    assert_eq!(
        ab.exit_code, 3,
        "must refuse discarding post-rebase commits: {ab:?}"
    );
    assert_eq!(ab.status, OverallStatus::Blocked);
    assert_eq!(api.rev_parse("HEAD").expect("head intact"), extra2);
}

#[test]
fn round2_finding_7_abort_verifies_merge_head_and_blocked_run_updates_latest() {
    // Subcase A: User aborts mogit's conflict and starts their own manual merge -> mogit abort must NOT abort it.
    {
        let ws = build_three_repo_conflict_workspace();
        let r2 = ws.repo("r2").expect("r2");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("paused");
        assert_eq!(paused.exit_code, 2);

        // User aborts mogit's merge and starts their OWN merge of a different branch.
        r2.run_git(&["merge", "--abort"])
            .expect("abort mogit merge");
        r2.checkout_new_branch("my-other-branch").expect("other");
        r2.commit_file("mine.txt", "mine\n", "my commit")
            .expect("my commit");
        r2.checkout("prod").expect("back to prod");
        r2.run_git(&["merge", "--no-ff", "--no-commit", "my-other-branch"])
            .expect("start user merge");

        let _ = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        // User's manual merge MUST STILL be active (not aborted by mogit)!
        assert_eq!(
            r2.open_git_repo()
                .expect("open")
                .status()
                .expect("st")
                .in_progress,
            Some(InProgressOp::Merging)
        );
    }

    // Subcase B: Clean merge succeeds, then next merge is Blocked (exit 3) -> abort does NOT roll back first merge!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "api", "prod");
        let api = ws.repo("api").expect("api");
        api.checkout_new_branch("feat").expect("feat");
        api.commit_file("a.txt", "a\n", "a").expect("a");

        let ok = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("first merge");
        assert_eq!(ok.exit_code, 0);
        let prod_after_first = api.rev_parse("prod").expect("prod after first");

        // Second merge is blocked (unrelated orphan branch).
        api.create_orphan_branch("orphan-b", "o.txt", "o\n", "orphan")
            .expect("orphan");
        let blocked = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("orphan-b".to_string()),
                to: Some("prod".to_string()),
                no_fetch: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("second merge blocked");
        assert_eq!(blocked.exit_code, 3);

        // `mogit abort` now targets the zero-mutation blocked run, preserving `prod_after_first`!
        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(ab.exit_code, 0);
        assert_eq!(
            api.rev_parse("prod").expect("prod intact"),
            prod_after_first
        );
    }
}

#[test]
fn round2_finding_10_diverged_source_branch_blocks_instead_of_dropping_remote_commits() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    let prod_before = api.rev_parse("prod").expect("prod before");

    // Local `master` adds an unpushed commit AND colleague pushes a commit to `origin/master`.
    api.commit_file("local_m.txt", "local\n", "local master")
        .expect("local master");
    ws.advance_remote_branch("api", "master", "colleague.txt", "fix\n", "colleague fix")
        .expect("remote master");
    api.checkout_new_branch("work").expect("work");

    let rep = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("diverged source");
    assert_eq!(rep.exit_code, 3, "rep: {rep:?}");
    assert_eq!(rep.status, OverallStatus::Blocked);
    assert_eq!(
        rep.repos[0].issues[0].code,
        IssueCode::TargetDivergedFromRemote
    );
    assert_eq!(api.rev_parse("prod").expect("prod untouched"), prod_before);
}

#[test]
fn round2_finding_12_resume_allows_trailing_whitespace_while_blocking_real_markers() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("v5");
    ws.create_conflict_pair("api", "master", "test", "feat", "README.md")
        .expect("conflict pair");
    let api = ws.repo("api").expect("api");
    // Source branch ALSO brings a Markdown file with trailing spaces & CRLF!
    api.checkout("feat").expect("feat");
    api.commit_file(
        "NOTES.md",
        "line with two trailing spaces  \r\n\r\n",
        "add notes",
    )
    .expect("notes");
    api.push_set_upstream("origin", "test").expect("push test");
    api.push_set_upstream("origin", "feat").expect("push feat");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("test".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("paused");
    assert_eq!(paused.exit_code, 2);

    // Resolve README.md cleanly (NOTES.md still has trailing spaces & CRLF!).
    api.write_file("README.md", "resolved cleanly\n")
        .expect("resolve");
    api.stage(&["README.md"]).expect("stage");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume with trailing spaces");
    assert_eq!(
        resumed.exit_code, 0,
        "trailing whitespace must NOT block resume: {resumed:?}"
    );
}

#[test]
fn round2_finding_13_resume_handles_amended_commit_no_remote_and_ahead_retry() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["with_remote", "local_only"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("v5");
    let local_only = ws.repo("local_only").expect("local_only");
    local_only.create_branch("test").expect("create test");
    local_only
        .run_git(&["remote", "remove", "origin"])
        .expect("remove remote");

    // Create conflict in `with_remote` and clean commit in `local_only`.
    ws.create_conflict_pair("with_remote", "master", "test", "feat", "c.txt")
        .expect("conflict");
    let wr = ws.repo("with_remote").expect("wr");
    wr.push_set_upstream("origin", "test").expect("push test");
    wr.push_set_upstream("origin", "feat").expect("push feat");

    local_only.checkout_new_branch("feat").expect("lo feat");
    local_only
        .commit_file("lo.txt", "local\n", "lo")
        .expect("commit lo");

    // Reject push on `with_remote` once so we can test amending on `test` then retrying `resume`.
    let hook = ws
        .bare_remote_path("with_remote")
        .expect("bare")
        .join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho 'fix msg' >&2\nexit 1\n").expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("test".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("paused");
    assert_eq!(paused.exit_code, 2);

    wr.write_file("c.txt", "resolved\n").expect("resolve");
    wr.stage(&["c.txt"]).expect("stage");

    // First resume fails push due to hook; checkpoint stays resumable.
    let fail_push = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("fail push");
    assert_eq!(fail_push.exit_code, 1);
    assert!(load_checkpoint(ws.root(), None).expect("cp").resumable);

    // User fixes hook AND adds a fixup commit on `test` -> retry resume succeeds AND clears `resumable`
    // even though `local_only` has no remote (`SkippedNoRemote`)!
    fs::remove_file(&hook).expect("rm hook");
    wr.checkout("test").expect("checkout test");
    wr.commit_file("fixup.txt", "fixup\n", "fixup msg")
        .expect("fixup");
    wr.checkout("feat").expect("back to feat");

    let ok = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("retry resume ok");
    assert_eq!(ok.exit_code, 0, "ok: {ok:?}");
    assert!(
        !load_checkpoint(ws.root(), None).expect("cp").resumable,
        "remote-less repo must NOT keep checkpoint locked as resumable"
    );
}

#[test]
fn round2_finding_15_deploy_dry_run_reports_ahead_unpushed_repos_as_planned_with_diff() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("v5");
    for name in ["core", "api"] {
        setup_branch_pair(&ws, name, "test");
        let r = ws.repo(name).expect("r");
        r.checkout_new_branch("feat").expect("feat");
        r.commit_file(format!("{name}.rs"), "pub fn f() {}\n", "feat")
            .expect("commit");
    }

    // Step 1: Local-only merge into `test`.
    let merged = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("test".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("local merge");
    assert_eq!(merged.exit_code, 0);

    // Step 2: `deploy --dry-run` MUST show Planned (would push) with prev != new OID and changed_files!
    let plan = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("test".to_string()),
            mode: DeployExecutionMode::DryRun,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy dry-run");
    assert_eq!(plan.exit_code, 0);
    assert_eq!(plan.status, OverallStatus::Planned);
    for name in ["core", "api"] {
        let rep = plan.repos.iter().find(|r| r.name == name).expect("rep");
        assert_eq!(rep.action, RepoAction::Planned, "rep: {rep:?}");
        assert!(
            rep.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("would push")),
            "detail: {:?}",
            rep.detail
        );
        assert_ne!(rep.prev_target_oid, rep.new_target_oid);
        assert_eq!(rep.changed_files, vec![format!("{name}.rs")]);
    }
}

#[test]
fn round3_p1_1_and_2_partial_resume_binds_confirm_per_repo_oid_and_no_keeps_other_resumable() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;

    struct ScriptedConfirm {
        answers: Mutex<VecDeque<bool>>,
        prompts: Mutex<Vec<String>>,
    }
    impl InteractionProvider for ScriptedConfirm {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, prompt: &str, _: bool) -> Result<bool, InteractionError> {
            self.prompts.lock().expect("lock").push(prompt.to_string());
            Ok(self
                .answers
                .lock()
                .expect("lock")
                .pop_front()
                .expect("expected scripted answer"))
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    // Subcase A (P1-2): `a` & `b` both conflict; `resume --repos a` answers No -> `b` MUST stay
    // resumable so `resume --repos b` succeeds!
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    ws.create_conflict_pair("a", "master", "prod", "feat", "c.txt")
        .expect("conflict a");
    ws.create_conflict_pair("b", "master", "prod", "feat", "c.txt")
        .expect("conflict b");
    for name in ["a", "b"] {
        let r = ws.repo(name).expect("repo");
        r.push_set_upstream("origin", "prod").expect("push prod");
        r.push_set_upstream("origin", "feat").expect("push feat");
    }

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize both");
    assert_eq!(paused.exit_code, 2);

    // Resolve `a` only and decline pushing `a`.
    let ra = ws.repo("a").expect("a");
    ra.write_file("c.txt", "resolved a\n").expect("write a");
    ra.stage(&["c.txt"]).expect("stage a");
    let decline_a = ScriptedConfirm {
        answers: Mutex::new(VecDeque::from([false])),
        prompts: Mutex::new(Vec::new()),
    };
    let r_a = run_resume(
        ws.root(),
        &ResumeOptions {
            filter: RepoFilter {
                repos: vec!["a".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &decline_a,
    )
    .expect("resume a No");
    assert_eq!(r_a.exit_code, 2, "b still paused -> exit 2: {r_a:?}");
    assert!(
        load_checkpoint(ws.root(), None).expect("cp").resumable,
        "declining push on `a` MUST NOT close resumability for `b`"
    );

    // Now resolve `b` and confirm pushing `b`.
    let rb = ws.repo("b").expect("b");
    rb.write_file("c.txt", "resolved b\n").expect("write b");
    rb.stage(&["c.txt"]).expect("stage b");
    let accept_b = ScriptedConfirm {
        answers: Mutex::new(VecDeque::from([true])),
        prompts: Mutex::new(Vec::new()),
    };
    let r_b = run_resume(
        ws.root(),
        &ResumeOptions {
            filter: RepoFilter {
                repos: vec!["b".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &accept_b,
    )
    .expect("resume b Yes");
    assert_eq!(r_b.exit_code, 0, "r_b: {r_b:?}");
    assert_eq!(accept_b.prompts.lock().expect("lock").len(), 1);
    assert!(
        accept_b.prompts.lock().expect("lock")[0].contains('b'),
        "prompts: {:?}",
        accept_b.prompts.lock().expect("lock")
    );

    // Subcase B (P1-1): Confirming `a` MUST NOT skip confirmation for `b`, and adding a commit
    // after push rejection MUST re-prompt for the new OID!
    let ws2 = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws2");
    ws2.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    ws2.create_conflict_pair("a", "master", "prod", "feat", "c.txt")
        .expect("conflict a");
    ws2.create_conflict_pair("b", "master", "prod", "feat", "c.txt")
        .expect("conflict b");
    for name in ["a", "b"] {
        let r = ws2.repo(name).expect("repo");
        r.push_set_upstream("origin", "prod").expect("push prod");
        r.push_set_upstream("origin", "feat").expect("push feat");
    }

    let _ = run_deploy(
        ws2.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize ws2");

    // Reject push on `a` once.
    let hook_a = ws2
        .bare_remote_path("a")
        .expect("bare a")
        .join("hooks/pre-receive");
    fs::write(&hook_a, "#!/bin/sh\nexit 1\n").expect("write hook_a");
    let mut perms = fs::metadata(&hook_a).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook_a, perms).expect("chmod");

    let ra2 = ws2.repo("a").expect("a");
    ra2.write_file("c.txt", "resolved a\n").expect("write a");
    ra2.stage(&["c.txt"]).expect("stage a");
    let prompt_a1 = ScriptedConfirm {
        answers: Mutex::new(VecDeque::from([true])),
        prompts: Mutex::new(Vec::new()),
    };
    let fail_a = run_resume(
        ws2.root(),
        &ResumeOptions {
            filter: RepoFilter {
                repos: vec!["a".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &prompt_a1,
    )
    .expect("resume a fail push");
    assert_eq!(fail_a.exit_code, 1);
    assert_eq!(prompt_a1.prompts.lock().expect("lock").len(), 1);

    // User adds a new commit on `a` (`prod`) and removes the hook -> MUST prompt again!
    fs::remove_file(&hook_a).expect("rm hook_a");
    ra2.checkout("prod").expect("checkout prod");
    ra2.commit_file("extra.txt", "extra\n", "extra fixup")
        .expect("extra commit");
    let prompt_a2 = ScriptedConfirm {
        answers: Mutex::new(VecDeque::from([true])),
        prompts: Mutex::new(Vec::new()),
    };
    let ok_a = run_resume(
        ws2.root(),
        &ResumeOptions {
            filter: RepoFilter {
                repos: vec!["a".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &prompt_a2,
    )
    .expect("resume a ok");
    assert_eq!(ok_a.exit_code, 2, "b still paused");
    assert_eq!(
        prompt_a2.prompts.lock().expect("lock").len(),
        1,
        "new commit OID on `a` MUST re-prompt"
    );

    // Now resolve `b` and run `resume --repos b` -> MUST prompt for `b` too!
    let rb2 = ws2.repo("b").expect("b");
    rb2.write_file("c.txt", "resolved b\n").expect("write b");
    rb2.stage(&["c.txt"]).expect("stage b");
    let prompt_b = ScriptedConfirm {
        answers: Mutex::new(VecDeque::from([true])),
        prompts: Mutex::new(Vec::new()),
    };
    let ok_b = run_resume(
        ws2.root(),
        &ResumeOptions {
            filter: RepoFilter {
                repos: vec!["b".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &prompt_b,
    )
    .expect("resume b ok");
    assert_eq!(ok_b.exit_code, 0, "ok_b: {ok_b:?}");
    assert_eq!(
        prompt_b.prompts.lock().expect("lock").len(),
        1,
        "`b` MUST NOT reuse `a`'s push confirmation"
    );
}

#[test]
fn round3_p1_6_push_detects_rewritten_history_beyond_64_reflog_entries() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feature").expect("feature");
    api.push_set_upstream("origin", "feature")
        .expect("push base");
    let orig_a = api
        .commit_file("a.txt", "SECRET\n", "commit A")
        .expect("commit A");
    let bare_url = ws
        .bare_remote_path("api")
        .expect("bare")
        .to_str()
        .expect("utf8")
        .to_string();
    api.run_git(&["push", &bare_url, "feature:refs/heads/feature"])
        .expect("push A to bare");

    // Amend A -> A', then add 66 commits on top so A falls past the old `-n 64` reflog limit!
    api.write_file("a.txt", "CLEAN\n").expect("write clean");
    api.stage(&["a.txt"]).expect("stage clean");
    api.run_git(&["commit", "--amend", "-m", "commit A prime"])
        .expect("amend A");
    for i in 0..66 {
        api.commit_file("counter.txt", &format!("{i}\n"), &format!("c{i}"))
            .expect("commit");
    }
    let head_before = api.rev_parse("HEAD").expect("head before");

    api.checkout_new_branch("topic-merge").expect("topic");
    api.commit_file("extra.txt", "ok\n", "extra")
        .expect("extra");
    api.checkout("feature").expect("back feature");

    let res = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("topic-merge".to_string()),
            to: Some("feature".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy rewritten guard >64 reflog");
    assert_eq!(res.exit_code, 1, "must refuse auto-rebase: {res:?}");
    assert!(
        res.repos[0]
            .issues
            .iter()
            .any(|i| i.message.contains("rewritten")),
        "issues: {:?}",
        res.repos[0].issues
    );
    assert!(
        !api.open_git_repo()
            .expect("open")
            .is_ancestor(&orig_a, &api.rev_parse("HEAD").expect("head after"))
            .expect("is_ancestor")
    );
    assert_ne!(head_before, orig_a);
}

#[test]
fn round3_p1_7_abort_protects_post_rebase_extra_commit_even_when_duplicate_patch_skipped() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feature").expect("feature");
    api.commit_file("f.txt", "base\n", "base").expect("base");
    api.push_set_upstream("origin", "feature")
        .expect("push base");

    // Remote advances `feature` modifying `f.txt` AND adding identical `dup.txt`.
    ws.advance_remote_branch("api", "feature", "f.txt", "remote\n", "remote f")
        .expect("adv f");
    ws.advance_remote_branch("api", "feature", "dup.txt", "same patch\n", "remote dup")
        .expect("adv dup");

    // Local has 2 commits: conflicting `f.txt` + identical `dup.txt`.
    api.commit_file("f.txt", "local\n", "local f")
        .expect("local f");
    api.commit_file("dup.txt", "same patch\n", "local dup")
        .expect("local dup");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), None, false);

    // Resolve `f.txt` and `git rebase --continue`: Git skips `dup.txt`, leaving 1 commit above remote.
    api.write_file("f.txt", "merged\n").expect("resolve f");
    api.stage(&["f.txt"]).expect("stage f");
    api.run_git(&["-c", "core.editor=true", "rebase", "--continue"])
        .expect("rebase continue");

    // User adds 1 brand-new commit -> total commits above remote is 2 (equal to original 2!).
    let user_extra = api
        .commit_file("user_extra.txt", "keep me\n", "user extra work")
        .expect("user extra");

    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(
        ab.exit_code, 3,
        "abort MUST refuse discarding user's extra commit: {ab:?}"
    );
    assert_eq!(api.rev_parse("HEAD").expect("head"), user_extra);
}

#[test]
fn round3_p1_8_abort_and_resume_refuse_hijacking_user_merge_on_other_branch_or_rebase_onto_alt() {
    // Subcase A: Merge variant (same MERGE_HEAD on a different branch `other`).
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    ws.create_conflict_pair("api", "master", "prod", "feat", "c.txt")
        .expect("conflict");
    let api = ws.repo("api").expect("api");
    api.push_set_upstream("origin", "prod").expect("push prod");
    api.push_set_upstream("origin", "feat").expect("push feat");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize");
    assert_eq!(paused.exit_code, 2);

    // User manually aborts mogit's merge, switches to `other`, and starts a conflicting merge of `feat`.
    api.run_git(&["merge", "--abort"]).expect("merge abort");
    api.checkout("master").expect("checkout master");
    api.checkout_new_branch("other").expect("other");
    api.commit_file("c.txt", "other line\n", "other commit")
        .expect("other commit");
    let _ = api.run_git(&["merge", "--no-ff", "feat"]);
    assert!(api.path().join(".git/MERGE_HEAD").exists());

    // `resume` MUST fail without committing `other`.
    let res = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(res.exit_code, 1, "resume must fail: {res:?}");
    assert!(api.path().join(".git/MERGE_HEAD").exists());

    // `abort` MUST block (exit 3) without aborting user's merge on `other`.
    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(ab.exit_code, 3, "abort must block: {ab:?}");
    assert!(api.path().join(".git/MERGE_HEAD").exists());

    // Subcase B: Rebase variant (same head-name & orig-head, different `onto` branch `alt`).
    let ws2 = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws2");
    ws2.write_default_config_v5("master", &["master"])
        .expect("v5");
    let api2 = ws2.repo("api").expect("api2");
    api2.checkout_new_branch("feature").expect("feature");
    api2.commit_file("f.txt", "base\n", "base").expect("base");
    api2.push_set_upstream("origin", "feature").expect("push");
    api2.checkout_new_branch("alt").expect("alt");
    api2.commit_file("f.txt", "alt\n", "alt").expect("alt c");
    api2.checkout("feature").expect("checkout feature");
    ws2.advance_remote_branch("api", "feature", "f.txt", "remote\n", "remote")
        .expect("adv");
    api2.commit_file("f.txt", "local\n", "local")
        .expect("local");

    let _paused_rb_id = simulate_paused_legacy_push_checkpoint(ws2.root(), None, false);

    api2.run_git(&["rebase", "--abort"]).expect("rebase abort");
    let _ = api2.run_git(&["rebase", "alt"]);
    assert!(api2.path().join(".git/rebase-merge").is_dir());

    let res_rb = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume rebase");
    assert_eq!(res_rb.exit_code, 1);
    assert!(api2.path().join(".git/rebase-merge").is_dir());

    let ab_rb = run_abort(
        ws2.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort rebase");
    assert_eq!(ab_rb.exit_code, 3);
    assert!(api2.path().join(".git/rebase-merge").is_dir());
}

#[test]
fn round3_p1_9_resume_detects_staged_markers_preserves_original_conflict_list_and_custom_marker_size()
 {
    // Subcase 1: Stage markers into index, then clean working tree WITHOUT re-staging.
    let ws1 = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws1");
    ws1.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    ws1.create_conflict_pair("api", "master", "prod", "feat", "c.txt")
        .expect("conflict");
    let api1 = ws1.repo("api").expect("api1");
    api1.push_set_upstream("origin", "prod").expect("push prod");
    api1.push_set_upstream("origin", "feat").expect("push feat");
    let _ = run_deploy(
        ws1.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize");
    // Stage the conflicted file WITH markers, then overwrite worktree cleanly without `git add`.
    api1.stage(&["c.txt"]).expect("stage markers");
    api1.write_file("c.txt", "clean worktree only\n")
        .expect("clean wt");
    let r1 = run_resume(
        ws1.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume staged markers");
    assert_eq!(r1.exit_code, 2, "must detect markers in staged index blob!");

    // Subcase 2: Two conflicted files `f.txt` & `g.txt`; stage `f.txt` with markers, run resume #1,
    // then resolve `g.txt` and run resume #2 -> MUST still catch `f.txt`!
    let ws2 = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws2");
    ws2.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    let api2 = ws2.repo("api").expect("api2");
    api2.commit_file("f.txt", "base\n", "base f").expect("bf");
    api2.commit_file("g.txt", "base\n", "base g").expect("bg");
    api2.checkout_new_branch("prod").expect("prod");
    api2.commit_file("f.txt", "prod f\n", "pf").expect("pf");
    api2.commit_file("g.txt", "prod g\n", "pg").expect("pg");
    api2.push_set_upstream("origin", "prod").expect("push prod");
    api2.checkout("master").expect("master");
    api2.checkout_new_branch("feat").expect("feat");
    api2.commit_file("f.txt", "feat f\n", "ff").expect("ff");
    api2.commit_file("g.txt", "feat g\n", "fg").expect("fg");
    api2.push_set_upstream("origin", "feat").expect("push feat");

    let _ = run_deploy(
        ws2.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize 2 files");

    api2.stage(&["f.txt"]).expect("stage broken f.txt");
    let first = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #1");
    assert_eq!(first.exit_code, 2);

    api2.write_file("g.txt", "resolved g\n").expect("resolve g");
    api2.stage(&["g.txt"]).expect("stage g");
    let second = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #2");
    assert_eq!(
        second.exit_code, 2,
        "resume #2 MUST still catch markers staged in f.txt: {second:?}"
    );

    // Subcase 3: Custom `.gitattributes` `conflict-marker-size=12`.
    let ws3 = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws3");
    ws3.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    let api3 = ws3.repo("api").expect("api3");
    api3.commit_file(".gitattributes", "* conflict-marker-size=12\n", "attrs")
        .expect("attrs");
    api3.commit_file("c.txt", "base\n", "base").expect("base");
    api3.checkout_new_branch("prod").expect("prod");
    api3.commit_file("c.txt", "prod\n", "prod c").expect("pc");
    api3.push_set_upstream("origin", "prod").expect("push prod");
    api3.checkout("master").expect("master");
    api3.checkout_new_branch("feat").expect("feat");
    api3.commit_file("c.txt", "feat\n", "feat c").expect("fc");
    api3.push_set_upstream("origin", "feat").expect("push feat");

    let _ = run_deploy(
        ws3.root(),
        &DeployOptions {
            from: Some("feat".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("materialize 12-char");
    let raw = fs::read_to_string(api3.path().join("c.txt")).expect("read c.txt");
    assert!(raw.contains("<<<<<<<<<<<<"), "raw:\n{raw}");
    api3.stage(&["c.txt"]).expect("stage 12-char markers");
    let r3 = run_resume(
        ws3.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume 12-char");
    assert_eq!(
        r3.exit_code, 2,
        "12-char conflict markers MUST be caught: {r3:?}"
    );
}

#[test]
fn round3_p1_10_ff_only_forbids_standalone_push_auto_rebase() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    let cfg_path = ws.root().join(".mogit/config.toml");
    let cfg = fs::read_to_string(&cfg_path)
        .expect("read cfg")
        .replace("merge_strategy = \"no_ff\"", "merge_strategy = \"ff_only\"");
    fs::write(&cfg_path, cfg).expect("write ff_only");

    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feature").expect("feature");
    let feat_oid = api
        .commit_file("f.txt", "feat\n", "feat")
        .expect("commit feat");
    api.push_set_upstream("origin", "feature")
        .expect("push feat");

    // Step 1: local `mogit merge --from feature --to prod` (fast-forwards `prod` to `feat_oid`).
    let merged = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge ff_only");
    assert_eq!(merged.exit_code, 0, "merged: {merged:?}");

    // Another clone advances remote `prod`.
    ws.advance_remote_branch("api", "prod", "other.txt", "other\n", "other")
        .expect("advance prod");

    // Step 2: `deploy` (`push: Some(true), no_fetch: true`) MUST NOT auto-rebase under `ff_only`!
    let pushed = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            no_fetch: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy push ff_only");
    assert_eq!(pushed.exit_code, 1, "pushed: {pushed:?}");
    assert_eq!(pushed.repos[0].push_status, PushStatus::Failed);
    assert_eq!(api.rev_parse("prod").expect("prod"), feat_oid);
}

#[test]
fn round3_s3_checkpoint_and_abort_consistency_guards() {
    use mogit_core::PlannedRepoAction;
    use std::os::unix::fs::PermissionsExt;

    // S3-1: Interrupted conflict materialization (`b` left `Pending + MaterializeConflict`)
    // MUST materialize `b` on `resume` BEFORE pushing `a` or `c`!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b", "c"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        ws.create_conflict_pair("a", "master", "prod", "feat", "c.txt")
            .expect("conflict a");
        ws.create_conflict_pair("b", "master", "prod", "feat", "c.txt")
            .expect("conflict b");
        setup_branch_pair(&ws, "c", "prod");
        let rc = ws.repo("c").expect("c");
        rc.checkout_new_branch("feat").expect("c feat");
        rc.commit_file("c_clean.txt", "ok\n", "ok").expect("c ok");
        for name in ["a", "b", "c"] {
            let r = ws.repo(name).expect("repo");
            r.push_set_upstream("origin", "prod").expect("push prod");
            r.push_set_upstream("origin", "feat").expect("push feat");
        }
        let c_remote_before =
            bare_rev_parse(ws.bare_remote_path("c").expect("bare c"), "refs/heads/prod");

        let _ = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("materialize");

        // Simulate `Ctrl-C` interrupting BEFORE `b` was materialized: reset `b` back to clean `feat`
        // and set `b.state = Pending` while keeping `b.planned_action = MaterializeConflict`.
        let rb = ws.repo("b").expect("b");
        rb.run_git(&["merge", "--abort"]).expect("abort b");
        rb.checkout("feat").expect("checkout feat");
        let mut cp = load_checkpoint(ws.root(), None).expect("cp");
        let cp_b = cp.repos.iter_mut().find(|r| r.name == "b").expect("cp b");
        cp_b.state = RepoCheckpointState::Pending;
        cp_b.planned_action = PlannedRepoAction::MaterializeConflict;
        cp_b.switched_worktree = false;
        save_checkpoint(ws.root(), &cp).expect("save cp");

        // Resolve `a`, then `resume`: MUST materialize `b` (exit 2) and NOT push `c`!
        let ra = ws.repo("a").expect("a");
        ra.write_file("c.txt", "resolved a\n").expect("write a");
        ra.stage(&["c.txt"]).expect("stage a");
        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume s3-1");
        assert_eq!(res.exit_code, 2, "must pause on b conflict: {res:?}");
        assert!(rb.path().join(".git/MERGE_HEAD").exists());
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path("c").expect("bare c"), "refs/heads/prod"),
            c_remote_before,
            "`c` MUST NOT be pushed while `b` still has unmaterialized conflict"
        );
    }

    // S3-2 & S3-3: `resume --repos a` in multi-step flow keeps scope strictly on `a` and preserves
    // `no_fetch` & `missing_branch`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "test", "prod"])
            .expect("v5");
        let cfg_path = ws.root().join(".mogit/config.toml");
        let mut cfg = fs::read_to_string(&cfg_path).expect("cfg");
        cfg.push_str(
            "\n[flows.ship]\nsteps = [{ from = \"feat\", to = \"test\" }, { from = \"test\", to = \"prod\" }]\n",
        );
        fs::write(&cfg_path, cfg).expect("write flow");

        ws.create_conflict_pair("a", "master", "test", "feat", "c.txt")
            .expect("conflict a");
        let ra = ws.repo("a").expect("a");
        ra.checkout("master").expect("a master");
        ra.checkout_new_branch("prod").expect("a prod");
        ra.push_set_upstream("origin", "test").expect("a push test");
        ra.push_set_upstream("origin", "prod").expect("a push prod");
        ra.push_set_upstream("origin", "feat").expect("a push feat");

        setup_branch_pair(&ws, "b", "test");
        setup_branch_pair(&ws, "b", "prod");
        let rb = ws.repo("b").expect("b");
        rb.checkout_new_branch("feat").expect("b feat");
        rb.commit_file("b.txt", "b\n", "b").expect("b commit");
        rb.push_set_upstream("origin", "feat").expect("b push feat");

        let b_prod_before =
            bare_rev_parse(ws.bare_remote_path("b").expect("bare b"), "refs/heads/prod");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                flow: Some("ship".to_string()),
                no_fetch: true,
                missing_branch: Some(MissingBranchPolicy::Fail),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("flow pause");
        assert_eq!(paused.exit_code, 2);
        let cp = load_checkpoint(ws.root(), None).expect("cp");
        assert!(cp.no_fetch);
        assert_eq!(cp.missing_branch, Some(MissingBranchPolicy::Fail));

        // Abort `b`, resolve `a`, and run `resume --repos a`.
        let _ = run_abort(
            ws.root(),
            &AbortOptions {
                filter: RepoFilter {
                    repos: vec!["b".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort b");
        ra.write_file("c.txt", "resolved\n").expect("write a");
        ra.stage(&["c.txt"]).expect("stage a");
        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    repos: vec!["a".to_string()],
                    ..Default::default()
                },
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume a flow");
        assert_eq!(res.exit_code, 0, "res: {res:?}");
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path("b").expect("bare b"), "refs/heads/prod"),
            b_prod_before,
            "`b` prod MUST NOT be touched by `resume --repos a`"
        );
    }

    // S3-4, S3-6, S3-7, S3-8, S3-9, S3-10:
    // S3-6: Predicted-conflict zero-mutation checkpoint MUST NOT roll back a later manual merge.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        ws.create_conflict_pair("api", "master", "prod", "feat", "c.txt")
            .expect("conflict");
        let api = ws.repo("api").expect("api");
        api.push_set_upstream("origin", "prod").expect("push prod");
        api.push_set_upstream("origin", "feat").expect("push feat");

        let predicted = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: false,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("predicted");
        assert_eq!(predicted.exit_code, 2);

        // User manually merges `feat` into `prod`!
        api.checkout("prod").expect("checkout prod");
        let _ = api.run_git(&["merge", "--no-ff", "feat"]);
        api.write_file("c.txt", "manual\n").expect("write manual");
        api.stage(&["c.txt"]).expect("stage manual");
        api.run_git(&["commit", "-m", "manual merge"])
            .expect("commit manual");
        let manual_oid = api.rev_parse("prod").expect("manual oid");

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort zero_mutation");
        assert_eq!(ab.exit_code, 0);
        assert_eq!(
            api.rev_parse("prod").expect("prod after"),
            manual_oid,
            "zero-mutation checkpoint MUST NOT roll back user's later manual merge"
        );
    }

    // S3-7 & S3-8: Offline/unreachable remote blocks abort rollback; untracked `f/draft` blocks
    // rollback restoring deleted file `f`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        let api = ws.repo("api").expect("api");
        api.commit_file("f", "original file\n", "add f")
            .expect("add f");
        api.push("origin", "master").expect("push master");
        setup_branch_pair(&ws, "api", "prod");
        api.checkout_new_branch("feat").expect("feat");
        api.run_git(&["rm", "f"]).expect("rm f");
        api.run_git(&["commit", "-m", "delete f"])
            .expect("commit rm f");
        api.push_set_upstream("origin", "feat").expect("push feat");
        api.checkout("prod").expect("checkout prod");

        let merged = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge delete f");
        assert_eq!(merged.exit_code, 0);
        let merged_oid = api.rev_parse("prod").expect("merged oid");

        // S3-8: Create untracked directory `f/draft` where deleted file `f` used to live!
        fs::create_dir_all(api.path().join("f")).expect("mkdir f");
        fs::write(api.path().join("f/draft"), "precious\n").expect("write draft");
        let ab_dir = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort with f/draft");
        assert_eq!(
            ab_dir.exit_code, 3,
            "abort MUST block instead of deleting f/draft: {ab_dir:?}"
        );
        assert!(api.path().join("f/draft").is_file());
        fs::remove_dir_all(api.path().join("f")).expect("cleanup f/");

        // S3-7: Make remote unreachable -> `abort` MUST preserve local merge!
        let bare = ws.bare_remote_path("api").expect("bare").to_path_buf();
        let moved = bare.with_extension("offline");
        fs::rename(&bare, &moved).expect("move bare offline");
        let ab_off = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort offline");
        assert_eq!(
            ab_off.repos[0].action,
            RepoAction::AbortedSkippedAlreadyPushed,
            "unreachable remote must preserve local ref: {ab_off:?}"
        );
        assert_eq!(api.rev_parse("prod").expect("prod intact"), merged_oid);
        fs::rename(&moved, &bare).expect("restore bare");
    }

    // S3-9: Copying workspace and deleting repo `b` from copy's config MUST NOT touch original `ws/b`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        for name in ["a", "b"] {
            setup_branch_pair(&ws, name, "prod");
            let r = ws.repo(name).expect("repo");
            r.checkout_new_branch("feat").expect("feat");
            r.commit_file("x.txt", "x\n", "x").expect("x");
            r.push_set_upstream("origin", "feat").expect("push feat");
        }
        let merged = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge");
        assert_eq!(merged.exit_code, 0);
        let orig_b_oid = ws.repo("b").expect("b").rev_parse("prod").expect("b prod");

        let copy_tmp = tempfile::TempDir::new().expect("tempdir");
        let copy_ws = copy_tmp.path().join("ws_copy");
        let status = std::process::Command::new("cp")
            .args(["-R"])
            .arg(ws.root())
            .arg(&copy_ws)
            .status()
            .expect("cp -R");
        assert!(status.success());

        // Remove repo `b` from `ws_copy/.mogit/config.toml`!
        let copy_cfg_path = copy_ws.join(".mogit/config.toml");
        let copy_cfg = fs::read_to_string(&copy_cfg_path).expect("read copy cfg");
        let cut = copy_cfg
            .find("[[repos]]\nname = \"b\"")
            .expect("find b entry");
        fs::write(&copy_cfg_path, &copy_cfg[..cut]).expect("truncate b");

        let _ = run_abort(
            &copy_ws,
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort in copy");
        assert_eq!(
            ws.repo("b").expect("b").rev_parse("prod").expect("orig b"),
            orig_b_oid,
            "abort in copied workspace MUST NEVER mutate original workspace's `b`"
        );
    }

    // S3-4 & S3-10: AlreadyMerged+ahead target replaced with unrelated commit refuses push,
    // and partial `abort --repos a` keeps checkpoint resumable for Failed `b`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("v5");
        for name in ["a", "b"] {
            setup_branch_pair(&ws, name, "prod");
            let r = ws.repo(name).expect("repo");
            r.checkout_new_branch("feat").expect("feat");
            r.commit_file("m.txt", "m\n", "m").expect("m");
            r.push_set_upstream("origin", "feat").expect("push feat");
        }
        // Merge locally first so both are AlreadyMerged + ahead.
        let _ = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("local merge");

        // Block push on both remotes so deploy fails and saves a resumable checkpoint.
        for name in ["a", "b"] {
            let hook = ws
                .bare_remote_path(name)
                .expect("bare")
                .join("hooks/pre-receive");
            fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("hook");
            let mut p = fs::metadata(&hook).expect("meta").permissions();
            p.set_mode(0o755);
            fs::set_permissions(&hook, p).expect("chmod");
        }
        let dep_fail = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feat".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy fail");
        assert_eq!(dep_fail.exit_code, 1);

        // Mark checkpoint resumable (as produced when a paused conflict resume fails push on
        // both repos) to verify partial `abort --repos a` keeps Failed `b` resumable (S3-10),
        // and replacing `b`'s target branch with a wrong commit refuses push on `resume` (S3-4).
        let mut cp = load_checkpoint(ws.root(), None).expect("cp");
        cp.resumable = true;
        save_checkpoint(ws.root(), &cp).expect("save resumable cp");

        // S3-10: Partial `abort --repos a` MUST keep checkpoint resumable for Failed `b`!
        let ab_a = run_abort(
            ws.root(),
            &AbortOptions {
                filter: RepoFilter {
                    repos: vec!["a".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort a");
        assert_eq!(ab_a.exit_code, 0);
        assert!(
            load_checkpoint(ws.root(), None).expect("cp").resumable,
            "partial abort on `a` MUST keep checkpoint resumable for Failed `b`"
        );

        // S3-4: Remove hook on `b`, replace `b`'s `prod` with a commit NOT containing `feat`!
        fs::remove_file(
            ws.bare_remote_path("b")
                .expect("bare b")
                .join("hooks/pre-receive"),
        )
        .expect("rm hook b");
        let rb = ws.repo("b").expect("b");
        rb.checkout("prod").expect("checkout prod");
        rb.run_git(&["reset", "--hard", "HEAD~1"])
            .expect("reset prod back");
        rb.commit_file("wrong.txt", "wrong\n", "wrong commit")
            .expect("wrong commit");
        let b_remote_before =
            bare_rev_parse(ws.bare_remote_path("b").expect("bare b"), "refs/heads/prod");

        let bad_res = run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    repos: vec!["b".to_string()],
                    ..Default::default()
                },
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume b wrong commit");
        assert_eq!(
            bad_res.exit_code, 1,
            "must refuse wrong commit: {bad_res:?}"
        );
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path("b").expect("bare b"), "refs/heads/prod"),
            b_remote_before,
            "wrong commit MUST NOT be pushed to remote `prod`"
        );
    }
}

#[test]
fn round3_s4_3_deploy_dry_run_new_remote_branch_counts_all_unpushed_commits_and_files() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "release"])
        .expect("v5");
    let api = ws.repo("api").expect("api");
    // Create local `release` with 3 commits touching 2 files, NEVER pushed to `origin` yet.
    api.checkout_new_branch("release").expect("release");
    api.commit_file("x.txt", "1\n", "c1").expect("c1");
    api.commit_file("y.txt", "2\n", "c2").expect("c2");
    api.commit_file("x.txt", "3\n", "c3").expect("c3");

    let plan = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("release".to_string()),
            mode: DeployExecutionMode::DryRun,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dry run new remote branch");

    assert_eq!(plan.exit_code, 0, "plan: {plan:?}");
    let rep = &plan.repos[0];
    assert_eq!(rep.action, RepoAction::Planned, "rep: {rep:?}");
    assert_eq!(
        rep.detail.as_deref(),
        Some("would push 3 commits to `release`")
    );
    assert!(
        rep.prev_target_oid.is_none(),
        "new remote branch must have prev_target_oid == None: {rep:?}"
    );
    assert!(rep.new_target_oid.is_some());
    assert_eq!(rep.changed_files, vec!["x.txt", "y.txt"]);
}

#[test]
fn round3_p1_11_source_compare_failure_blocks_instead_of_deploying_stale_local() {
    use mogit_git::{GitError, GitInvocation, GitOutput, GitRunner};

    struct FailSourceMergeBaseRunner;
    impl GitRunner for FailSourceMergeBaseRunner {
        fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
            let args: Vec<String> = invocation
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            if args.first().map(String::as_str) == Some("merge-base")
                && args.iter().any(|a| a == "refs/remotes/origin/master")
            {
                return Err(GitError::CommandFailed {
                    cmd: "git merge-base --all refs/remotes/origin/master refs/heads/master"
                        .to_string(),
                    exit_code: Some(128),
                    stdout: String::new(),
                    stderr: "fatal: injected merge-base failure\n".to_string(),
                });
            }
            ProcessGitRunner.run(invocation)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");
    ws.advance_remote_branch("api", "master", "remote_only.txt", "remote\n", "remote fix")
        .expect("advance master");
    let api = ws.repo("api").expect("api");
    api.commit_file("local_only.txt", "local\n", "local commit")
        .expect("local commit");

    let prod_remote_before =
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod");

    let res = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &FailSourceMergeBaseRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run_merge");
    assert_eq!(
        res.exit_code, 3,
        "compare failure MUST block instead of deploying stale local source: {res:?}"
    );
    assert_eq!(res.repos[0].action, RepoAction::Blocked);
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod"),
        prod_remote_before
    );
}

#[test]
fn round4_dry_run_multistep_flow_conflict_and_zero_write_invariants() {
    // Subcase A (Case 16): Multi-step `--flow --dry-run` simulates step 1 (`feature -> master`)
    // in `DryRunOdb` and detects the resulting conflict in step 2 (`master -> out`) with zero writes.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("build ws");
        fs::create_dir_all(ws.root().join(".mogit")).expect("mkdir .mogit");
        fs::write(
            ws.root().join(".mogit/config.toml"),
            r#"version = 5

[flows.release]
steps = [
  { from = "feature", to = "master" },
  { from = "master", to = "out" },
]

[[repos]]
name = "a"
path = "a"
push_tier = 0
"#,
        )
        .expect("write config");

        let a = ws.repo("a").expect("a");
        a.checkout_new_branch("out").expect("out");
        a.commit_file("feature.txt", "out\n", "out feature.txt")
            .expect("commit out");
        a.push_set_upstream("origin", "out").expect("push out");

        a.checkout("master").expect("master");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("feature.txt", "feature\n", "feature.txt")
            .expect("commit feature");
        a.push_set_upstream("origin", "feature")
            .expect("push feature");
        a.checkout("master").expect("back master");

        let _ = fs::remove_file(a.path().join(".git/FETCH_HEAD"));
        let preview = run_deploy(
            ws.root(),
            &DeployOptions {
                flow: Some("release".to_string()),
                mode: DeployExecutionMode::DryRun,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("flow dry-run");

        assert_eq!(
            preview.exit_code, 2,
            "must detect step-2 conflict: {preview:?}"
        );
        assert_eq!(preview.repos[0].action, RepoAction::ConflictPredicted);
        assert_eq!(preview.repos[0].conflict_files, vec!["feature.txt"]);
        assert!(
            !ws.root().join(".mogit/lock").exists(),
            "dry-run must not create .mogit/lock"
        );
        assert!(
            !a.path().join(".git/FETCH_HEAD").exists(),
            "dry-run must not write .git/FETCH_HEAD"
        );
    }

    // Subcase B (Case 18): `--dry-run` (with default fetch enabled) must not prune stale
    // `refs/remotes/origin/tmp`, must not create `.mogit/lock`, and must not write `FETCH_HEAD`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("feature.txt", "feature\n", "feature")
            .expect("commit");
        a.push_set_upstream("origin", "feature")
            .expect("push feature");
        a.checkout("master").expect("master");
        a.run_git(&["branch", "tmp"]).expect("branch tmp");
        a.push_set_upstream("origin", "tmp").expect("push tmp");

        // Delete `tmp` from bare remote while stale `refs/remotes/origin/tmp` stays locally.
        let bare = ws.bare_remote_path("a").expect("bare a");
        let del = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(bare)
            .args(["branch", "-D", "tmp"])
            .output()
            .expect("delete remote tmp");
        assert!(del.status.success());
        let _ = fs::remove_file(a.path().join(".git/FETCH_HEAD"));
        assert!(!ws.root().join(".mogit/lock").exists());

        let preview = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                mode: DeployExecutionMode::DryRun,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("merge dry-run");

        assert_eq!(preview.exit_code, 0, "preview: {preview:?}");
        assert!(
            !a.run_git(&["for-each-ref", "refs/remotes/origin/tmp"])
                .expect("for-each-ref")
                .stdout
                .trim()
                .is_empty(),
            "stale remote tracking ref must not be pruned on --dry-run"
        );
        assert!(!ws.root().join(".mogit/lock").exists());
        assert!(!a.path().join(".git/FETCH_HEAD").exists());
    }

    // Subcase C (Case 46): Deleted remote target branch with stale local `refs/remotes/origin/master`
    // previews accurately as a new remote branch (`prev_target_oid == None`) without pruning or fetching.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.checkout_new_branch("out").expect("out");
        a.push_set_upstream("origin", "out").expect("push out");
        a.checkout("master").expect("master");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("feature.txt", "feature\n", "feature")
            .expect("commit feature");
        a.push_set_upstream("origin", "feature")
            .expect("push feature");
        a.checkout("master").expect("master");
        a.run_git(&["merge", "--ff-only", "feature"])
            .expect("ff feature");
        a.commit_file("file2", "more\n", "file2").expect("file2");
        a.commit_file("file3", "more\n", "file3").expect("file3");
        let local_tip = a.rev_parse("refs/heads/master").expect("tip");

        let bare = ws.bare_remote_path("a").expect("bare a");
        assert!(
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["symbolic-ref", "HEAD", "refs/heads/out"])
                .status()
                .expect("symref")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["branch", "-D", "master"])
                .status()
                .expect("del master")
                .success()
        );
        let _ = fs::remove_file(a.path().join(".git/FETCH_HEAD"));

        let preview = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                mode: DeployExecutionMode::DryRun,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy dry-run");

        assert_eq!(preview.exit_code, 0, "preview: {preview:?}");
        let row = &preview.repos[0];
        assert_eq!(row.action, RepoAction::Planned);
        assert!(row.prev_target_oid.is_none());
        assert_eq!(row.new_target_oid.as_deref(), Some(local_tip.as_str()));
        assert_eq!(row.changed_files, vec!["file2", "file3"]);
        assert!(
            !a.run_git(&["for-each-ref", "refs/remotes/origin/master"])
                .expect("stale ref")
                .stdout
                .trim()
                .is_empty(),
            "stale remote tracking ref must remain intact on --dry-run"
        );
        assert!(!a.path().join(".git/FETCH_HEAD").exists());
    }
}

#[test]
fn round4_provenance_pending_manual_merges_and_post_decline_or_rejection_commits() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::os::unix::fs::PermissionsExt;

    struct FixedConfirm(bool);
    impl InteractionProvider for FixedConfirm {
        fn select_branch(
            &self,
            _prompt: &str,
            _choices: &[BranchChoice],
            _default: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _prompt: &str,
            _choices: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, _prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            Ok(self.0)
        }
        fn input_text(
            &self,
            _prompt: &str,
            _default: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    // Subcase A (Case 23): Untouched `Pending` repo with a user's manual in-progress merge is
    // left completely untouched by `abort`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");

        let b = ws.repo("b").expect("b");
        b.checkout_new_branch("feature").expect("feature");
        b.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        b.push_set_upstream("origin", "feature").expect("push feat");
        b.checkout("master").expect("master");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy");
        assert_eq!(paused.exit_code, 2);
        assert!(!b.path().join(".git/MERGE_HEAD").exists());

        b.run_git(&["merge", "--no-ff", "--no-commit", "feature"])
            .expect("manual merge");
        b.write_file("manual-only", "manual work\n").expect("write");
        b.run_git(&["add", "manual-only"]).expect("stage");

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(ab.exit_code, 0, "abort: {ab:?}");
        assert!(b.path().join(".git/MERGE_HEAD").is_file());
        assert_eq!(
            b.run_git(&["show", ":manual-only"])
                .expect("show")
                .stdout
                .trim(),
            "manual work"
        );
    }

    // Subcase B (Case 24): Untouched `Pending` repo with a user's manual committed merge is
    // preserved by `abort`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");

        let b = ws.repo("b").expect("b");
        b.checkout_new_branch("feature").expect("feature");
        b.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        b.push_set_upstream("origin", "feature").expect("push feat");
        b.checkout("master").expect("master");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy");
        assert_eq!(paused.exit_code, 2);

        b.run_git(&["merge", "--no-ff", "--no-edit", "feature"])
            .expect("manual commit merge");
        let manual_tip = b.rev_parse("refs/heads/master").expect("tip");

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(ab.exit_code, 0, "abort: {ab:?}");
        assert_eq!(b.rev_parse("refs/heads/master").expect("tip"), manual_tip);
    }

    // Subcase C (Case 27): Declining push on subset `a`, adding a manual commit on `a`, resuming
    // all repos, and then running `abort` must neither push nor roll back `a`'s manual commit.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        for name in ["a", "b"] {
            let r = ws.repo(name).expect("repo");
            r.commit_file("f", "base\n", "base").expect("base");
            r.checkout_new_branch("feature").expect("feature");
            r.commit_file("f", "feature\n", "feat").expect("feat");
            r.push_set_upstream("origin", "feature").expect("push feat");
            r.checkout("master").expect("master");
            r.commit_file("f", "main\n", "main").expect("main");
            r.push("origin", "master").expect("push master");
        }
        let a = ws.repo("a").expect("a");
        let b = ws.repo("b").expect("b");
        let a_remote_before = bare_rev_parse(
            ws.bare_remote_path("a").expect("bare a"),
            "refs/heads/master",
        );

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        a.write_file("f", "resolved\n").expect("resolve a");
        a.run_git(&["add", "f"]).expect("stage a");
        let res_a = run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    repos: vec!["a".to_string()],
                    ..Default::default()
                },
                non_interactive: false,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &FixedConfirm(false),
        )
        .expect("resume a decline");
        assert_eq!(res_a.exit_code, 2);
        assert!(load_checkpoint(ws.root(), None).expect("cp").resumable);

        a.commit_file("manual-only", "user commit\n", "user commit")
            .expect("manual commit");
        let user_tip = a.rev_parse("refs/heads/master").expect("user tip");

        b.write_file("f", "resolved\n").expect("resolve b");
        b.run_git(&["add", "f"]).expect("stage b");
        let res_all = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume all");
        assert_eq!(res_all.exit_code, 0);
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("a").expect("bare a"),
                "refs/heads/master"
            ),
            a_remote_before,
            "declined repo `a` must not be pushed on subsequent resume"
        );

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(
            ab.exit_code, 3,
            "abort must block on extra user commit: {ab:?}"
        );
        assert_eq!(a.rev_parse("refs/heads/master").expect("tip"), user_tip);
        assert!(a.path().join("manual-only").exists());
    }

    // Subcase D (Case 30): Extra commit added to an `AlreadyMerged + ahead_of_remote` repo before
    // `resume` refreshes both `ahead_commits` (`ready to push (2 commits)`) and `changed_files` in
    // `PrePushPreview` and the persisted checkpoint.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");

        let b = ws.repo("b").expect("b");
        b.checkout_new_branch("feature").expect("feature");
        b.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        b.push_set_upstream("origin", "feature").expect("push feat");
        b.checkout("master").expect("master");
        b.run_git(&["merge", "--ff-only", "feature"])
            .expect("ff feature");

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        b.commit_file("extra.txt", "new file\n", "extra")
            .expect("extra commit");
        a.write_file("f", "resolved\n").expect("resolve a");
        a.run_git(&["add", "f"]).expect("stage a");

        let sink = RecordingSink::new();
        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: false,
                ..Default::default()
            },
            &ProcessGitRunner,
            &sink,
            &FixedConfirm(true),
        )
        .expect("interactive resume");
        assert_eq!(res.exit_code, 0, "resume: {res:?}");
        let preview_b = sink
            .events()
            .into_iter()
            .find_map(|ev| match ev {
                CoreEvent::PrePushPreview(reps) => reps.into_iter().find(|r| r.name == "b"),
                _ => None,
            })
            .expect("PrePushPreview for b");
        assert_eq!(
            preview_b.detail.as_deref(),
            Some("ready to push (2 commits)")
        );
        assert_eq!(preview_b.changed_files, vec!["extra.txt", "feature.txt"]);
        let cp_b = load_checkpoint(ws.root(), None)
            .expect("cp")
            .repos
            .into_iter()
            .find(|r| r.name == "b")
            .expect("cp b");
        assert_eq!(cp_b.changed_files, vec!["extra.txt", "feature.txt"]);
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("b").expect("bare b"),
                "refs/heads/master"
            ),
            b.rev_parse("refs/heads/master").expect("b tip").as_str()
        );
    }

    // Subcase E (Case 33): Commit added after a push rejection, refreshed during interactive
    // `resume` where push is declined, must NOT overwrite `rollback_target_oid` so `abort` blocks
    // and preserves the user's commit.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        a.write_file("f", "resolved\n").expect("resolve a");
        a.run_git(&["add", "f"]).expect("stage a");
        let hook = ws
            .bare_remote_path("a")
            .expect("bare a")
            .join("hooks/pre-receive");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write hook");
        let mut perm = fs::metadata(&hook).expect("meta").permissions();
        perm.set_mode(0o755);
        fs::set_permissions(&hook, perm).expect("chmod");

        assert_eq!(
            run_resume(
                ws.root(),
                &ResumeOptions {
                    non_interactive: true,
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("resume rejected")
            .exit_code,
            1
        );

        a.commit_file("manual-only", "do not delete\n", "manual")
            .expect("manual commit");
        let user_tip = a.rev_parse("refs/heads/master").expect("user tip");

        let _ = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: false,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &FixedConfirm(false),
        )
        .expect("resume decline");

        let ab = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort");
        assert_eq!(
            ab.exit_code, 3,
            "abort must block on post-rejection user commit: {ab:?}"
        );
        assert_eq!(a.rev_parse("refs/heads/master").expect("tip"), user_tip);
        assert!(a.path().join("manual-only").exists());
    }
}

#[test]
fn round4_abort_blocks_when_ignored_file_occupies_deleted_ancestor_dir() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws");
    ws.write_default_config_v5("prune", &["base"]).expect("v5");
    let a = ws.repo("a").expect("a");
    a.checkout_new_branch("base").expect("base");
    a.commit_file("cache/conf", "tracked\n", "add cache/conf")
        .expect("commit cache/conf");
    a.checkout_new_branch("prune").expect("prune");
    a.run_git(&["rm", "cache/conf"]).expect("rm cache/conf");
    a.commit_file(".gitignore", "/cache\n", "ignore cache")
        .expect("commit gitignore");
    a.checkout("base").expect("back to base");

    let merged = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("prune".to_string()),
            to: Some("base".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge prune -> base");
    assert_eq!(merged.exit_code, 0);

    a.write_file("cache", "local only\n").expect("write cache");

    let preview = run_abort(
        ws.root(),
        &AbortOptions {
            dry_run: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort dry-run");
    assert_eq!(preview.exit_code, 3, "dry-run must block: {preview:?}");
    assert_eq!(preview.repos[0].action, RepoAction::Blocked);

    let aborted = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(aborted.exit_code, 3, "abort must block: {aborted:?}");
    assert_eq!(aborted.repos[0].action, RepoAction::Blocked);
    assert!(a.path().join("cache").is_file());
    assert_eq!(
        fs::read_to_string(a.path().join("cache")).expect("read cache"),
        "local only\n"
    );
}

#[test]
fn round4_resume_checks_target_branch_conflict_markers_after_switch() {
    // Subcase A (Case 22): Committing unresolved markers on `master` and switching back to
    // `feature` must still be caught by `resume` reading `refs/heads/master:f`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");
        a.checkout("feature").expect("switch feature");
        let remote_before = bare_rev_parse(
            ws.bare_remote_path("a").expect("bare a"),
            "refs/heads/master",
        );

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        a.run_git(&["add", "f"]).expect("stage markers");
        a.run_git(&["commit", "-m", "resolve in IDE"])
            .expect("commit markers");
        assert!(
            a.run_git(&["show", "master:f"])
                .expect("show")
                .stdout
                .contains("<<<<<<<")
        );
        a.checkout("feature").expect("switch back feature");

        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume");
        assert_eq!(
            res.exit_code, 2,
            "must reject markers on target ref: {res:?}"
        );
        assert!(
            res.repos[0]
                .issues
                .iter()
                .any(|i| i.code == IssueCode::DiffCheckFailed)
        );
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("a").expect("bare a"),
                "refs/heads/master"
            ),
            remote_before
        );
    }

    // Subcase B (Case 37 control): Valid manual resolution committed on `master` followed by
    // switching back to `feature` resumes cleanly and pushes `master`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");
        a.checkout("feature").expect("switch feature");

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        a.write_file("f", "resolved\n").expect("resolve");
        a.run_git(&["add", "f"]).expect("stage");
        a.run_git(&["commit", "-m", "resolved"]).expect("commit");
        a.checkout("feature").expect("switch back feature");

        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume");
        assert_eq!(
            res.exit_code, 0,
            "clean manual resolution must succeed: {res:?}"
        );
        assert_eq!(res.repos[0].push_status, PushStatus::Pushed);
        assert_eq!(
            a.current_branch().expect("branch").as_deref(),
            Some("feature")
        );
    }
}

#[test]
fn round4_deferred_materialize_conflict_syncs_remote_target_before_merge() {
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b", "c"])
        .build()
        .expect("ws");
    ws.write_default_config_v5("feature", &["master"])
        .expect("v5");

    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "base").expect("base");
    a.checkout_new_branch("feature").expect("feature");
    a.commit_file("f", "feature\n", "feat").expect("feat");
    a.push_set_upstream("origin", "feature").expect("push feat");
    a.checkout("master").expect("master");
    a.commit_file("f", "main\n", "main").expect("main");
    a.push("origin", "master").expect("push master");

    for name in ["b", "c"] {
        let r = ws.repo(name).expect("repo");
        r.checkout_new_branch("feature").expect("feature");
        r.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        r.push_set_upstream("origin", "feature").expect("push feat");
        r.checkout("master").expect("master");
    }

    let b = ws.repo("b").expect("b");
    let b_local_before = b.rev_parse("refs/heads/master").expect("b local");
    ws.advance_remote_branch(
        "b",
        "master",
        "feature.txt",
        "remote addition\n",
        "remote addition",
    )
    .expect("advance remote b");

    let remotes_before: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|name| {
            bare_rev_parse(
                ws.bare_remote_path(name).expect("bare"),
                "refs/heads/master",
            )
        })
        .collect();

    assert_eq!(
        run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy")
        .exit_code,
        2
    );

    // Simulate interruption right after `a` materialized before `b` synced/merged.
    b.run_git(&["merge", "--abort"]).expect("abort b");
    b.run_git(&["reset", "--hard", b_local_before.as_str()])
        .expect("reset b local behind origin");
    let mut cp = load_checkpoint(ws.root(), None).expect("cp");
    let b_cp = cp.repos.iter_mut().find(|r| r.name == "b").expect("b cp");
    b_cp.state = RepoCheckpointState::Pending;
    b_cp.execution_stage = RepoExecutionStage::NotStarted;
    save_checkpoint(ws.root(), &cp).expect("save interrupted cp");

    a.write_file("f", "resolved\n").expect("resolve a");
    a.run_git(&["add", "f"]).expect("stage a");

    let res1 = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume 1");
    assert_eq!(
        res1.exit_code, 2,
        "must pause on b's remote conflict: {res1:?}"
    );
    assert!(b.path().join(".git/MERGE_HEAD").is_file());

    let remotes_after: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|name| {
            bare_rev_parse(
                ws.bare_remote_path(name).expect("bare"),
                "refs/heads/master",
            )
        })
        .collect();
    assert_eq!(
        remotes_before, remotes_after,
        "no sibling repo may be pushed before b's deferred conflict is resolved"
    );
}

#[test]
fn round4_push_set_upstream_preserved_across_rebase_conflict_and_resume() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "base").expect("base");
    a.push("origin", "master").expect("push base");
    a.run_git(&["branch", "--unset-upstream", "master"])
        .expect("unset upstream");
    a.commit_file("f", "local\n", "local").expect("local");
    ws.advance_remote_branch("a", "master", "f", "remote\n", "remote")
        .expect("advance remote");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), None, true);
    assert!(load_checkpoint(ws.root(), None).expect("cp").set_upstream);

    a.write_file("f", "resolved\n").expect("resolve");
    a.run_git(&["add", "f"]).expect("stage");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(resumed.exit_code, 0, "resume: {resumed:?}");
    assert_eq!(
        a.run_git(&["for-each-ref", "--format=%(upstream)", "refs/heads/master"])
            .expect("upstream")
            .stdout
            .trim(),
        "refs/remotes/origin/master"
    );
    let bare = ws.bare_remote_path("a").expect("bare a");
    let show = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["show", "master:f"])
        .output()
        .expect("show remote");
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), "resolved");
}

#[test]
fn round4_partial_abort_scope_isolation_and_missing_remote_detail() {
    // Subcase A (Case 29): Partial `abort --repos a` keeps checkpoint resumable for a
    // never-attempted `Skipped + ahead_of_remote` repo `b`, which `resume --repos b` then pushes.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "main\n", "main").expect("main");
        a.push("origin", "master").expect("push master");

        let b = ws.repo("b").expect("b");
        b.checkout_new_branch("feature").expect("feature");
        b.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        b.push_set_upstream("origin", "feature").expect("push feat");
        b.checkout("master").expect("master");
        b.run_git(&["merge", "--ff-only", "feature"])
            .expect("ff feature");

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );

        assert_eq!(
            run_abort(
                ws.root(),
                &AbortOptions {
                    filter: RepoFilter {
                        repos: vec!["a".to_string()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
            )
            .expect("abort a")
            .exit_code,
            0
        );
        assert!(
            load_checkpoint(ws.root(), None).expect("cp").resumable,
            "checkpoint must stay resumable for unpushed ahead repo `b`"
        );

        let res_b = run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    repos: vec!["b".to_string()],
                    ..Default::default()
                },
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume b");
        assert_eq!(res_b.exit_code, 0, "resume b: {res_b:?}");
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("b").expect("bare b"),
                "refs/heads/master"
            ),
            b.rev_parse("refs/heads/master").expect("b tip").as_str()
        );
    }

    // Subcase B (Case 28): Partial `resume --repos b` leaves an already-aborted repo `a`'s
    // current branch (`out`) completely untouched.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        for name in ["a", "b"] {
            let r = ws.repo(name).expect("repo");
            r.commit_file("f", "base\n", "base").expect("base");
            r.checkout_new_branch("out").expect("out");
            r.checkout("master").expect("master");
            r.checkout_new_branch("feature").expect("feature");
            r.commit_file("f", "feature\n", "feat").expect("feat");
            r.push_set_upstream("origin", "feature").expect("push feat");
            r.checkout("master").expect("master");
            r.commit_file("f", "main\n", "main").expect("main");
            r.push("origin", "master").expect("push master");
        }
        let a = ws.repo("a").expect("a");
        let b = ws.repo("b").expect("b");
        a.checkout("feature").expect("switch a feature");

        assert_eq!(
            run_deploy(
                ws.root(),
                &DeployOptions {
                    from: Some("feature".to_string()),
                    to: Some("master".to_string()),
                    materialize_conflicts: true,
                    mode: DeployExecutionMode::Direct {
                        auto_confirm_push: true
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("deploy")
            .exit_code,
            2
        );
        assert_eq!(
            run_abort(
                ws.root(),
                &AbortOptions {
                    filter: RepoFilter {
                        repos: vec!["a".to_string()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
            )
            .expect("abort a")
            .exit_code,
            0
        );
        a.checkout("out").expect("switch a out");
        b.write_file("f", "resolved\n").expect("resolve b");
        b.run_git(&["add", "f"]).expect("stage b");

        let res_b = run_resume(
            ws.root(),
            &ResumeOptions {
                filter: RepoFilter {
                    repos: vec!["b".to_string()],
                    ..Default::default()
                },
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume b");
        assert_eq!(res_b.exit_code, 0, "resume b: {res_b:?}");
        assert_eq!(
            a.current_branch().expect("a branch").as_deref(),
            Some("out"),
            "aborted repo `a` branch must not be modified by `resume --repos b`"
        );
    }

    // Subcase C (Case 32): Missing configured remote (`origin` renamed to `upstream`) on an
    // `AlreadyMerged` repo emits `PushStatus::SkippedNoRemote` and never claims `"already pushed"`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("feature", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("feature.txt", "feature\n", "feat")
            .expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.run_git(&["merge", "--ff-only", "feature"])
            .expect("ff feature");
        a.run_git(&["remote", "rename", "origin", "upstream"])
            .expect("rename remote");

        let dep = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy missing remote");
        assert_eq!(dep.exit_code, 0, "deploy: {dep:?}");
        assert_eq!(dep.repos[0].push_status, PushStatus::SkippedNoRemote);
        let detail = dep.repos[0].detail.as_deref().unwrap_or("");
        assert!(
            !detail.contains("already pushed") && detail.contains("no remote"),
            "unexpected detail for missing remote: {detail:?}"
        );
    }
}

#[test]
fn case_47_and_48_repeated_resume_keeps_rejected_marker_commit_blocked_until_repaired() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    let bare = ws.bare_remote_path("a").expect("bare a").to_path_buf();

    a.commit_file("f", "base\n", "base").expect("base");
    a.push_set_upstream("origin", "master").expect("push base");
    a.checkout_new_branch("feature").expect("feature");
    a.commit_file("f", "feature\n", "feat").expect("feat");
    a.push_set_upstream("origin", "feature").expect("push feat");
    a.checkout("master").expect("master");
    a.commit_file("f", "master\n", "master change")
        .expect("master c");
    a.push_set_upstream("origin", "master")
        .expect("push master");
    let remote_before = bare_rev_parse(&bare, "refs/heads/master");

    // 1. Trigger conflict & materialize.
    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("master".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy conflict");
    assert_eq!(paused.exit_code, 2);

    // 2. Resolve cleanly, block push via pre-receive hook so resume #1 commits locally & fails push.
    let hook = bare.join("hooks/pre-receive");
    let set_hook = |code: i32| {
        fs::write(&hook, format!("#!/bin/sh\nexit {code}\n")).expect("write hook");
        let mut perms = fs::metadata(&hook).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).expect("chmod");
    };
    set_hook(1);
    a.write_file("f", "clean resolved\n").expect("resolve f");
    a.run_git(&["add", "f"]).expect("add f");

    let push_fail = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume push fail");
    assert_eq!(push_fail.exit_code, 1);
    assert_eq!(bare_rev_parse(&bare, "refs/heads/master"), remote_before);

    // 3. Unblock remote, then add a fixup commit containing unresolved conflict markers!
    set_hook(0);
    a.commit_file(
        "f",
        "<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> feature\n",
        "bad fixup",
    )
    .expect("bad fixup");
    let bad_oid = a.rev_parse("master").expect("bad oid");

    // Resume #1, #2, #3 on the SAME rejected commit MUST ALL fail (exit 1) and NEVER push!
    for attempt in 1..=3 {
        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume blocked");
        assert_eq!(
            res.exit_code, 1,
            "attempt {attempt} must remain blocked on unchanged marker commit: {res:?}"
        );
        assert_eq!(
            bare_rev_parse(&bare, "refs/heads/master"),
            remote_before,
            "attempt {attempt} must not push rejected commit {bad_oid}"
        );
        assert!(
            res.repos[0]
                .issues
                .iter()
                .any(|i| i.code == IssueCode::DiffCheckFailed),
            "attempt {attempt} expected DiffCheckFailed: {:?}",
            res.repos[0].issues
        );
    }

    // 4. Case #48 control: repair conflict markers in a new commit -> next resume MUST succeed!
    a.commit_file("f", "repaired clean\n", "repair fixup")
        .expect("repair");
    let fixed_oid = a.rev_parse("master").expect("fixed oid");
    let ok = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume repaired");
    assert_eq!(
        ok.exit_code, 0,
        "repaired commit must resume cleanly: {ok:?}"
    );
    assert_eq!(
        bare_rev_parse(&bare, "refs/heads/master"),
        fixed_oid.as_str(),
        "remote master must receive repaired commit"
    );
}

#[test]
fn case_49_resume_reads_target_branch_hierarchical_gitattributes_after_branch_switch() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    let bare = ws.bare_remote_path("a").expect("bare a").to_path_buf();

    a.commit_file("sub/f", "base\n", "base").expect("base");
    a.push_set_upstream("origin", "master").expect("push base");

    // `feature` has NO `.gitattributes` (so default marker size 7 if read from feature worktree!).
    a.checkout_new_branch("feature").expect("feature");
    a.commit_file("sub/f", "feature\n", "feat").expect("feat");
    a.push_set_upstream("origin", "feature").expect("push feat");

    // `master` sets root `conflict-marker-size=9` overridden by `sub/.gitattributes` `=12`!
    a.checkout("master").expect("master");
    a.commit_file(".gitattributes", "* conflict-marker-size=9\n", "root attrs")
        .expect("root attrs");
    a.commit_file(
        "sub/.gitattributes",
        "f conflict-marker-size=12\n",
        "sub attrs",
    )
    .expect("sub attrs");
    a.commit_file("sub/f", "master\n", "master f")
        .expect("master f");
    a.push_set_upstream("origin", "master")
        .expect("push master");
    let remote_before = bare_rev_parse(&bare, "refs/heads/master");

    // Start from `feature` and materialize conflict on `master`.
    a.checkout("feature").expect("checkout feature");
    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("master".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy conflict");
    assert_eq!(paused.exit_code, 2);

    // User manually stages the 12-char conflicted file, commits in IDE, AND switches back to `feature`!
    let raw = fs::read_to_string(a.path().join("sub/f")).expect("read sub/f");
    assert!(
        raw.contains("<<<<<<<<<<<<"),
        "expected 12-char marker:\n{raw}"
    );
    a.run_git(&["add", "sub/f"]).expect("add");
    a.run_git(&["commit", "--no-edit"]).expect("manual commit");
    a.checkout("feature").expect("switch back to feature");

    let res = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(
        res.exit_code, 2,
        "resume must detect 12-char markers from master's sub/.gitattributes even while checked out on feature: {res:?}"
    );
    assert_eq!(
        bare_rev_parse(&bare, "refs/heads/master"),
        remote_before,
        "remote master must not receive commit with 12-char conflict markers"
    );
}

#[test]
fn case_50_resume_hitting_user_merge_on_pending_repo_does_not_confer_abort_ownership() {
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");

    // Repo `a`: conflicts between `feature` and `master`.
    a.commit_file("f", "base\n", "base").expect("a base");
    a.push_set_upstream("origin", "master").expect("a push");
    a.checkout_new_branch("feature").expect("a feat");
    a.commit_file("f", "feature\n", "a feat").expect("a feat c");
    a.push_set_upstream("origin", "feature").expect("a push f");
    a.checkout("master").expect("a master");
    a.commit_file("f", "master\n", "a master")
        .expect("a master c");
    a.push_set_upstream("origin", "master").expect("a push m");

    // Repo `b`: clean merge between `feature` and `master`, PLUS an unrelated branch `side`.
    b.commit_file("g", "base\n", "b base").expect("b base");
    b.push_set_upstream("origin", "master").expect("b push");
    b.checkout_new_branch("feature").expect("b feat");
    b.commit_file("g", "feature\n", "b feat").expect("b feat c");
    b.push_set_upstream("origin", "feature").expect("b push f");
    b.checkout("master").expect("b master");
    b.checkout_new_branch("side").expect("b side");
    b.commit_file("side.txt", "side\n", "side").expect("side c");
    b.checkout("master").expect("b master");
    b.commit_file("side.txt", "master side\n", "master side")
        .expect("master side");
    b.push_set_upstream("origin", "master").expect("b push m");

    // Materialize conflict on `a`; `b` stays `Pending + NotStarted`.
    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("master".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge conflict");
    assert_eq!(paused.exit_code, 2);

    // Resolve `a`, and meanwhile user manually starts their OWN merge + stages `draft.txt` in `b`!
    a.write_file("f", "resolved a\n").expect("resolve a");
    a.run_git(&["add", "f"]).expect("add a");
    let _ = b.run_git(&["merge", "side"]); // conflicts on side.txt -> MERGE_HEAD exists!
    assert!(b.path().join(".git/MERGE_HEAD").exists());
    b.write_file("draft.txt", "user staged draft\n")
        .expect("write draft");
    b.run_git(&["add", "draft.txt"]).expect("stage draft");

    // Resume fails on `b` with ActiveOperationInProgress and MUST keep `b` as `NotStarted`!
    let res = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(res.exit_code, 1, "resume must fail on b: {res:?}");
    let cp_after_resume = load_checkpoint(ws.root(), None).expect("cp");
    let b_cp = cp_after_resume
        .repos
        .iter()
        .find(|r| r.name == "b")
        .expect("b cp");
    assert_eq!(
        b_cp.execution_stage,
        RepoExecutionStage::NotStarted,
        "failed Pending repo must never be promoted to InProgress"
    );

    // Subsequent `abort` rolls back `a` while leaving `b`'s manual merge & `draft.txt` 100% intact!
    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(ab.exit_code, 0, "abort: {ab:?}");
    assert!(
        b.path().join(".git/MERGE_HEAD").exists(),
        "b's user MERGE_HEAD must NOT be aborted"
    );
    assert_eq!(
        fs::read_to_string(b.path().join("draft.txt")).expect("draft intact"),
        "user staged draft\n",
        "b's user draft.txt must remain intact"
    );
    let b_staged = b
        .run_git(&["diff", "--cached", "--name-only"])
        .expect("b staged");
    assert!(
        b_staged.stdout.lines().any(|l| l == "draft.txt"),
        "draft.txt must remain staged in b's index: {}",
        b_staged.stdout
    );
}

#[test]
fn case_51_user_commit_before_first_resume_is_never_rolled_back_by_abort() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");

    a.commit_file("f", "base\n", "base").expect("base");
    a.push_set_upstream("origin", "master").expect("push base");
    a.checkout_new_branch("feature").expect("feature");
    a.commit_file("f", "feature\n", "feat").expect("feat");
    a.push_set_upstream("origin", "feature").expect("push feat");
    a.checkout("master").expect("master");
    a.commit_file("f", "master\n", "master c")
        .expect("master c");
    a.push_set_upstream("origin", "master")
        .expect("push master");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("master".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge conflict");
    assert_eq!(paused.exit_code, 2);

    // User resolves conflict, commits merge `M` manually in IDE, AND appends extra commit `U`!
    a.write_file("f", "resolved\n").expect("resolve");
    a.run_git(&["add", "f"]).expect("add");
    a.run_git(&["commit", "--no-edit"]).expect("commit merge M");
    let merge_oid = a.rev_parse("master").expect("merge oid M");

    a.commit_file("personal.txt", "my extra work\n", "personal commit")
        .expect("commit U");
    let user_tip_oid = a.rev_parse("master").expect("user tip U");
    assert_ne!(user_tip_oid, merge_oid);

    // First `resume` succeeds (accepting `U` as target tip) WITHOUT granting rollback ownership of `U`!
    let res = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume");
    assert_eq!(res.exit_code, 0, "resume: {res:?}");

    let cp = load_checkpoint(ws.root(), None).expect("cp");
    assert_eq!(
        cp.repos[0].rollback_target_oid.as_ref(),
        Some(&merge_oid),
        "rollback_target_oid must stay pinned to direct merge M, never user commit U"
    );

    // Subsequent `abort` MUST refuse to roll back `U` (exit 3) and preserve `personal.txt`!
    let ab = run_abort(
        ws.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(
        ab.exit_code, 3,
        "abort must block over user commit U: {ab:?}"
    );
    assert_eq!(
        a.rev_parse("master").expect("master after abort"),
        user_tip_oid,
        "master tip must stay at user commit U"
    );
    assert_eq!(
        fs::read_to_string(a.path().join("personal.txt")).expect("personal intact"),
        "my extra work\n"
    );
}

#[test]
fn case_56_multistep_flow_dry_run_tracks_virtual_head_and_strategies_without_dot_git_writes() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "out"])
        .expect("write v5");

    // Append 2-step flow: step 1 `feature -> master`, step 2 `HEAD -> out`.
    let cfg_path = ws.root().join(".mogit/config.toml");
    let mut cfg = fs::read_to_string(&cfg_path).expect("read cfg");
    cfg.push_str(
        "\n[flows.release]\nsteps = [\n  { from = \"feature\", to = \"master\" },\n  { from = \"HEAD\", to = \"out\" },\n]\n",
    );
    fs::write(&cfg_path, cfg).expect("write flow cfg");

    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "base").expect("base");
    a.push_set_upstream("origin", "master")
        .expect("push master");

    a.checkout_new_branch("out").expect("out");
    a.commit_file("f", "out side\n", "out c").expect("out c");
    a.push_set_upstream("origin", "out").expect("push out");

    a.checkout("master").expect("master");
    a.checkout_new_branch("feature").expect("feature");
    a.commit_file("f", "feature side\n", "feat c")
        .expect("feat c");
    a.push_set_upstream("origin", "feature").expect("push feat");

    // Case A: Checked out on `master`. Step 1 (`feature -> master`) cleanly updates virtual `master`,
    // so Step 2 (`HEAD -> out`) MUST follow virtual `master` and predict a conflict on `f` (exit 2)!
    a.checkout("master").expect("checkout master");
    let master_before = a.rev_parse("master").expect("master before");
    let out_before = a.rev_parse("out").expect("out before");
    let objects_before: Vec<_> = fs::read_dir(a.path().join(".git/objects"))
        .expect("read objects")
        .map(|e| e.expect("e").file_name())
        .collect();

    let dry_on_master = run_deploy(
        ws.root(),
        &DeployOptions {
            flow: Some("release".to_string()),
            mode: DeployExecutionMode::DryRun,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dry-run on master");
    assert_eq!(
        dry_on_master.exit_code, 2,
        "step 2 HEAD -> out must predict conflict from virtual master: {dry_on_master:?}"
    );
    assert_eq!(dry_on_master.repos[0].action, RepoAction::ConflictPredicted);
    assert_eq!(a.rev_parse("master").expect("master after"), master_before);
    assert_eq!(a.rev_parse("out").expect("out after"), out_before);
    let objects_after: Vec<_> = fs::read_dir(a.path().join(".git/objects"))
        .expect("read objects after")
        .map(|e| e.expect("e").file_name())
        .collect();
    assert_eq!(
        objects_after, objects_before,
        "dry-run must not write any objects into .git/objects"
    );

    // Case B: Detached HEAD at `master` (not a symbolic ref) stays at original commit ->
    // `HEAD -> out` is already merged (base is ancestor of out) and exits 0!
    a.run_git(&["checkout", "--detach", "master"])
        .expect("detach head");
    let dry_detached = run_deploy(
        ws.root(),
        &DeployOptions {
            flow: Some("release".to_string()),
            mode: DeployExecutionMode::DryRun,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dry-run detached");
    assert_eq!(
        dry_detached.exit_code, 0,
        "detached HEAD does not follow virtual master: {dry_detached:?}"
    );
}

#[test]
fn cross_review_p1_rebase_continue_retry_and_fixup_rebase_conflict_rollback_protection() {
    use std::os::unix::fs::PermissionsExt;

    // Subcase A: Transient `rebase --continue` failure (e.g. commit-msg hook) on resume #1
    // MUST recover cleanly on resume #2 once the hook is fixed (no deadlock!).
    let ws1 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws1");
    ws1.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a1 = ws1.repo("a").expect("a1");
    let bare1 = ws1.bare_remote_path("a").expect("bare1").to_path_buf();
    a1.commit_file("f", "base\n", "base").expect("base");
    a1.push_set_upstream("origin", "master").expect("push base");
    ws1.advance_remote_branch("a", "master", "f", "remote change\n", "remote")
        .expect("adv remote");
    a1.commit_file("f", "local change\n", "local")
        .expect("local c");

    let _paused1_id = simulate_paused_legacy_push_checkpoint(ws1.root(), None, false);

    a1.write_file("f", "resolved rebase\n").expect("resolve");
    a1.run_git(&["add", "f"]).expect("add f");

    // Simulate a transient `CommandFailed` during `rebase --continue` leaving
    // `state = Failed` while `paused_in_rebase = true` and `new_target_oid = Some(...)`.
    let mut cp_transient = load_checkpoint(ws1.root(), None).expect("load paused cp");
    assert!(cp_transient.repos[0].paused_in_rebase);
    assert!(cp_transient.repos[0].new_target_oid.is_some());
    cp_transient.repos[0].state = RepoCheckpointState::Failed;
    cp_transient.repos[0].push_status = PushStatus::Failed;
    save_checkpoint(ws1.root(), &cp_transient).expect("save transient failed cp");

    let ok2 = run_resume(
        ws1.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume retry after transient rebase-continue failure");
    assert_eq!(
        ok2.exit_code, 0,
        "resume #2 after transient rebase --continue failure must succeed without deadlock: {ok2:?}"
    );
    assert_eq!(
        bare_rev_parse(&bare1, "refs/heads/master"),
        a1.rev_parse("master").expect("a1 tip").as_str()
    );

    // Subcase B: User adds a manual fixup commit on top of a merged branch after push failure,
    // then hits a push-retry `RebaseConflict`, resolves & runs `git rebase --continue` manually ->
    // `mogit abort` MUST NOT wipe the user's fixup commit!
    let ws2 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws2");
    ws2.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a2 = ws2.repo("a").expect("a2");
    let bare2 = ws2.bare_remote_path("a").expect("bare2").to_path_buf();

    a2.commit_file("f", "base\n", "base").expect("base");
    a2.push_set_upstream("origin", "master").expect("push base");
    a2.checkout_new_branch("feature").expect("feature");
    a2.commit_file("f", "feature\n", "feat").expect("feat");
    a2.push_set_upstream("origin", "feature")
        .expect("push feat");
    a2.checkout("master").expect("master");
    a2.commit_file("f", "master\n", "master c")
        .expect("master c");
    a2.push_set_upstream("origin", "master")
        .expect("push master");

    let paused2 = run_deploy(
        ws2.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("master".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("deploy conflict");
    assert_eq!(paused2.exit_code, 2);

    // Block remote push so resume #1 commits the merge locally and fails push.
    let pr_hook = bare2.join("hooks/pre-receive");
    let set_pr_hook = |code: i32| {
        fs::write(&pr_hook, format!("#!/bin/sh\nexit {code}\n")).expect("write hook");
        let mut perms = fs::metadata(&pr_hook).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&pr_hook, perms).expect("chmod");
    };
    set_pr_hook(1);
    a2.write_file("f", "merged clean\n").expect("resolve");
    a2.run_git(&["add", "f"]).expect("add f");
    let fail_push = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume fail push");
    assert_eq!(fail_push.exit_code, 1);

    // Unblock remote, user adds personal fixup commit `F` AND colleague pushes conflicting commit `R`.
    set_pr_hook(0);
    a2.commit_file("personal.txt", "my fixup\n", "user fixup")
        .expect("user fixup");
    ws2.advance_remote_branch("a", "master", "f", "colleague change\n", "colleague")
        .expect("adv remote");

    // Resume #2 hits push-retry `RebaseConflict`; `rollback_target_oid` MUST be cleared!
    let paused_rb = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume rebase conflict");
    assert_eq!(
        paused_rb.exit_code, 2,
        "expected rebase conflict: {paused_rb:?}"
    );
    let cp_rb = load_checkpoint(ws2.root(), None).expect("cp_rb");
    assert_eq!(
        cp_rb.repos[0].rollback_target_oid, None,
        "rebase conflict over user fixup must clear rollback_target_oid"
    );

    // User resolves rebase manually (`git rebase --continue`) -> `mogit abort` MUST block (exit 3)
    // and preserve `personal.txt`!
    a2.write_file("f", "merged + colleague\n")
        .expect("resolve rb");
    a2.run_git(&["add", "f"]).expect("add rb");
    a2.run_git(&["-c", "core.editor=true", "rebase", "--continue"])
        .expect("rebase continue");
    let tip_after_rb = a2.rev_parse("master").expect("tip after rb");

    let ab = run_abort(
        ws2.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(
        ab.exit_code, 3,
        "abort must refuse to wipe rebased user fixup commit: {ab:?}"
    );
    assert_eq!(
        a2.rev_parse("master").expect("master after abort"),
        tip_after_rb
    );
    assert_eq!(
        fs::read_to_string(a2.path().join("personal.txt")).expect("personal intact"),
        "my fixup\n"
    );
}

#[test]
fn adjacent_p1_1_and_p2_2_not_started_materialize_retry_and_missing_tier_target_gate() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::sync::atomic::{AtomicBool, Ordering};

    // Interactive provider that runs a caller-supplied closure right when the
    // "Open conflict..." prompt fires (simulating concurrent terminal actions during the dialog).
    struct HookConfirmProvider<F: Fn() + Send + Sync> {
        hook: F,
        called: AtomicBool,
    }
    impl<F: Fn() + Send + Sync> InteractionProvider for HookConfirmProvider<F> {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::NonInteractiveRequired {
                prompt: "unexpected select_branch".to_string(),
            })
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::NonInteractiveRequired {
                prompt: "unexpected multi_select_branches".to_string(),
            })
        }
        fn confirm(&self, _: &str, _: bool) -> Result<bool, InteractionError> {
            if !self.called.swap(true, Ordering::SeqCst) {
                (self.hook)();
            }
            Ok(true)
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::NonInteractiveRequired {
                prompt: "unexpected input_text".to_string(),
            })
        }
    }

    // Subcase A (adjacent 05): During conflict prompt, user starts their own merge + stages `mine`.
    // Deploy records `NotStarted + Failed`; repeated `mogit resume` MUST NOT commit or push `mine`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws a");
        ws.write_default_config_v5("master", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        let bare = ws.bare_remote_path("a").expect("bare a").to_path_buf();
        a.commit_file("f", "base\n", "base").expect("base");
        a.push_set_upstream("origin", "master").expect("push base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "master\n", "master c").expect("mc");
        a.push_set_upstream("origin", "master").expect("push mc");
        let remote_before = bare_rev_parse(&bare, "refs/heads/master");
        let local_before = a.rev_parse("master").expect("local before");

        let provider = HookConfirmProvider {
            hook: || {
                let _ = a.run_git(&["merge", "--no-commit", "feature"]);
                a.write_file("f", "resolved\n").expect("resolve");
                a.run_git(&["add", "f"]).expect("add f");
                a.write_file("mine", "unrelated staged work\n")
                    .expect("mine");
                a.run_git(&["add", "mine"]).expect("add mine");
            },
            called: AtomicBool::new(false),
        };
        let _ = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: false,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &provider,
        )
        .expect("deploy prompt");

        let cp = load_checkpoint(ws.root(), None).expect("cp");
        assert_eq!(cp.repos[0].execution_stage, RepoExecutionStage::NotStarted);
        assert_eq!(cp.repos[0].state, RepoCheckpointState::Failed);

        for attempt in 1..=2 {
            let res = run_resume(
                ws.root(),
                &ResumeOptions {
                    non_interactive: true,
                    ..Default::default()
                },
                &ProcessGitRunner,
                &NoopEventSink,
                &NonInteractiveProvider,
            )
            .expect("resume");
            assert_ne!(
                res.exit_code, 0,
                "attempt {attempt} must refuse adopting user merge: {res:?}"
            );
            assert_eq!(bare_rev_parse(&bare, "refs/heads/master"), remote_before);
            assert_eq!(a.rev_parse("master").expect("tip"), local_before);
            assert!(a.path().join(".git/MERGE_HEAD").exists());
            assert_eq!(
                a.run_git(&["show", ":mine"]).expect("show :mine").stdout,
                "unrelated staged work\n"
            );
        }
    }

    // Subcase B (adjacent 06): During conflict prompt, an untracked file blocks materialization
    // (`NotStarted + Failed`). Once removed, `mogit resume` cleanly materializes into `PausedConflict`
    // (exit 2, `.git/MERGE_HEAD` created).
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws b");
        ws.write_default_config_v5("master", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        a.commit_file("f", "base\n", "base").expect("base");
        a.push_set_upstream("origin", "master").expect("push base");
        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f", "feature\n", "feat").expect("feat");
        a.push_set_upstream("origin", "feature").expect("push feat");
        a.checkout("master").expect("master");
        a.commit_file("f", "master\n", "master c").expect("mc");
        a.push_set_upstream("origin", "master").expect("push mc");

        let provider = HookConfirmProvider {
            hook: || {
                a.write_file("notes", "temp dirty file\n").expect("notes");
            },
            called: AtomicBool::new(false),
        };
        let _ = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: false,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &provider,
        )
        .expect("deploy dirty prompt");
        assert!(!a.path().join(".git/MERGE_HEAD").exists());

        fs::remove_file(a.path().join("notes")).expect("remove notes");
        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume after removing dirty file");
        assert_eq!(
            res.exit_code, 2,
            "resume must materialize conflict once dirty file is gone: {res:?}"
        );
        assert!(
            a.path().join(".git/MERGE_HEAD").exists(),
            "MERGE_HEAD must now be created by mogit"
        );
    }

    // Subcase C (adjacent 08): Lower tier `a` conflicts while higher tier `b` is AlreadyMerged +
    // ahead of remote; while paused, user deletes local `master` in `b`. `mogit resume` MUST detect
    // missing local `b/master` before pushing `a`, leaving BOTH remotes unchanged.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("ws c");
        ws.write_default_config_v5("master", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        let b = ws.repo("b").expect("b");
        let bare_a = ws.bare_remote_path("a").expect("bare a").to_path_buf();
        let bare_b = ws.bare_remote_path("b").expect("bare b").to_path_buf();

        // Repo `a`: conflict.
        a.commit_file("f", "base\n", "base").expect("a base");
        a.push_set_upstream("origin", "master").expect("a push");
        a.checkout_new_branch("feature").expect("a feat");
        a.commit_file("f", "feature\n", "a feat").expect("a feat c");
        a.push_set_upstream("origin", "feature").expect("a pf");
        a.checkout("master").expect("a master");
        a.commit_file("f", "master\n", "a master").expect("a mc");
        a.push_set_upstream("origin", "master").expect("a pm");

        // Repo `b`: feature fast-forwarded into local `master` (ahead of remote), checked out on `feature`.
        b.commit_file("g", "base\n", "b base").expect("b base");
        b.push_set_upstream("origin", "master").expect("b push");
        b.checkout_new_branch("feature").expect("b feat");
        b.commit_file("g", "feature\n", "b feat").expect("b feat c");
        b.push_set_upstream("origin", "feature").expect("b pf");
        b.checkout("master").expect("b master");
        b.run_git(&["merge", "--ff-only", "feature"])
            .expect("b ff master");
        b.checkout("feature").expect("b switch feature");

        let bare_a_before = bare_rev_parse(&bare_a, "refs/heads/master");
        let bare_b_before = bare_rev_parse(&bare_b, "refs/heads/master");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("master".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy conflict");
        assert_eq!(paused.exit_code, 2);

        a.write_file("f", "resolved a\n").expect("resolve a");
        a.run_git(&["add", "f"]).expect("add a");
        b.run_git(&["branch", "-D", "master"])
            .expect("delete b local master");

        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume with missing b/master");
        assert_eq!(
            res.exit_code, 1,
            "missing local target in tier-1 repo b must fail resume: {res:?}"
        );
        assert_eq!(
            bare_rev_parse(&bare_a, "refs/heads/master"),
            bare_a_before,
            "tier-0 repo a MUST NOT be pushed when tier-1 repo b is missing local target branch"
        );
        assert_eq!(bare_rev_parse(&bare_b, "refs/heads/master"), bare_b_before);
    }
}

#[test]
fn round6_p1_1_standalone_push_resume_retries_failed_middle_tier_without_skipping() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let bare_rev_parse = |bare: &Path, rev: &str| {
        let out = Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(["rev-parse", rev])
            .output()
            .expect("git bare rev-parse");
        assert!(out.status.success(), "bare rev-parse {rev} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let ws = MockWorkspace::builder()
        .with_repos(["a", "b", "c"])
        .build()
        .expect("build ws");
    // Assign distinct push tiers: a = 0, b = 1, c = 2.
    let cfg = r#"version = 5

[workspace]
main = "master"
protected = ["master"]

[policies]
no_worktree_merge = true
merge_strategy = "ff"
rejected_push = "rebase_merges_once"
tier_delay_secs = 0
concurrency = 2

[[repos]]
name = "a"
path = "a"
push_tier = 0

[[repos]]
name = "b"
path = "b"
push_tier = 1

[[repos]]
name = "c"
path = "c"
push_tier = 2
"#;
    fs::create_dir_all(ws.root().join(".mogit")).expect("create .mogit");
    fs::write(ws.root().join(".mogit/config.toml"), cfg).expect("write v5 config");

    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");
    let c = ws.repo("c").expect("c");
    let bare_a = ws.bare_remote_path("a").expect("bare a").to_path_buf();
    let bare_b = ws.bare_remote_path("b").expect("bare b").to_path_buf();
    let bare_c = ws.bare_remote_path("c").expect("bare c").to_path_buf();

    // Base commit synced on all 3 repos.
    for r in [&a, &b, &c] {
        r.commit_file("f", "base\n", "base").expect("base");
        r.push_set_upstream("origin", "master").expect("push base");
    }

    // Create conflicting remote commit on `a.git` via a separate clone so `a` hits rebase conflict.
    let other_a = ws.root().join("other-a");
    let clone_status = Command::new("git")
        .args(["clone", "-q"])
        .arg(&bare_a)
        .arg(&other_a)
        .status()
        .expect("clone a");
    assert!(clone_status.success());
    fs::write(other_a.join("f"), "remote change\n").expect("write remote f");
    for args in [
        &["add", "f"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "remote change",
        ][..],
        &["push", "origin", "master"][..],
    ] {
        let st = Command::new("git")
            .arg("-C")
            .arg(&other_a)
            .args(args)
            .status()
            .expect("git other_a");
        assert!(st.success(), "git {args:?} failed");
    }

    a.commit_file("f", "local change\n", "local change")
        .expect("local a");
    b.commit_file("own", "work for b\n", "work b")
        .expect("local b");
    c.commit_file("own", "work for c\n", "work c")
        .expect("local c");

    let initial_b = bare_rev_parse(&bare_b, "refs/heads/master");
    let initial_c = bare_rev_parse(&bare_c, "refs/heads/master");

    // Initial standalone push pauses on tier-0 repo `a` rebase conflict (exit 2).
    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), Some("master"), false);

    // Resolve `a`, then reject pushes on tier-1 repo `b.git`.
    a.write_file("f", "resolved\n").expect("resolve a");
    a.run_git(&["add", "f"]).expect("add f");

    let hook_b = bare_b.join("hooks/pre-receive");
    let set_hook_b = |code: i32| {
        fs::write(&hook_b, format!("#!/bin/sh\nexit {code}\n")).expect("write hook");
        let mut perms = fs::metadata(&hook_b).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_b, perms).expect("chmod");
    };
    set_hook_b(1);

    // Resume #1: `a` pushes cleanly, `b` fails push, `c` is NOT pushed.
    let res1 = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #1");
    assert_eq!(res1.exit_code, 1, "resume #1 must fail on b: {res1:?}");
    assert!(
        res1.checkpoint.as_ref().is_some_and(|cp| cp.resumable),
        "checkpoint must remain resumable after b failure"
    );
    assert_eq!(
        bare_rev_parse(&bare_a, "refs/heads/master"),
        a.rev_parse("master").expect("a").as_str()
    );
    assert_eq!(bare_rev_parse(&bare_b, "refs/heads/master"), initial_b);
    assert_eq!(bare_rev_parse(&bare_c, "refs/heads/master"), initial_c);

    // Resume #2 (while b's hook STILL rejects): MUST NOT skip `b` or push `c`!
    let res2 = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #2");
    assert_eq!(
        res2.exit_code, 1,
        "resume #2 while b still rejects must fail (not skip b): {res2:?}"
    );
    assert!(
        res2.checkpoint.as_ref().is_some_and(|cp| cp.resumable),
        "checkpoint must stay resumable while b is rejected"
    );
    assert_eq!(bare_rev_parse(&bare_b, "refs/heads/master"), initial_b);
    assert_eq!(
        bare_rev_parse(&bare_c, "refs/heads/master"),
        initial_c,
        "tier-2 repo c MUST NOT be pushed while tier-1 repo b is still rejected"
    );

    // Unblock `b.git` hook, but temporarily rename `b`'s local `master` -> `saved` to exercise
    // Phase 2.5 preflight failure followed by recovery.
    set_hook_b(0);
    b.run_git(&["branch", "-m", "master", "saved"])
        .expect("rename b master -> saved");
    let res3 = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #3 missing b master");
    assert_eq!(
        res3.exit_code, 1,
        "resume #3 with missing b/master must fail"
    );
    assert!(res3.checkpoint.as_ref().is_some_and(|cp| cp.resumable));
    assert_eq!(bare_rev_parse(&bare_b, "refs/heads/master"), initial_b);
    assert_eq!(bare_rev_parse(&bare_c, "refs/heads/master"), initial_c);

    // Restore `b`'s local `master` and resume #4: BOTH `b` and `c` must now push cleanly!
    b.run_git(&["branch", "-m", "saved", "master"])
        .expect("restore b master");
    let res4 = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume #4 recovery");
    assert_eq!(res4.exit_code, 0, "resume #4 must succeed: {res4:?}");
    assert!(
        res4.checkpoint.as_ref().is_some_and(|cp| !cp.resumable),
        "checkpoint must close cleanly after all 3 tiers publish"
    );
    assert_eq!(
        bare_rev_parse(&bare_a, "refs/heads/master"),
        a.rev_parse("master").expect("a").as_str()
    );
    assert_eq!(
        bare_rev_parse(&bare_b, "refs/heads/master"),
        b.rev_parse("master").expect("b").as_str()
    );
    assert_eq!(
        bare_rev_parse(&bare_c, "refs/heads/master"),
        c.rev_parse("master").expect("c").as_str()
    );
}

#[test]
fn swarm_audit_m1_and_m5_push_abort_preserves_user_commit_and_resume_rejects_rebase_skip() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    // 1. [M-1]: Standalone `push` paused on tier-0 `a`; user commits `personal.txt` on tier-1 `b`;
    // `b` auto-rebases on `resume` and fails `pre-receive` -> `mogit abort` MUST block (exit 3) and
    // preserve `personal.txt` instead of hard-resetting `b` back to pre-push OID.
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("ws m1");
    let cfg = r#"version = 5

[workspace]
main = "master"
protected = ["master"]

[policies]
no_worktree_merge = true
merge_strategy = "ff"
rejected_push = "rebase_merges_once"
tier_delay_secs = 0
concurrency = 2

[[repos]]
name = "a"
path = "a"
push_tier = 0

[[repos]]
name = "b"
path = "b"
push_tier = 1
"#;
    fs::create_dir_all(ws.root().join(".mogit")).expect("mkdir .mogit");
    fs::write(ws.root().join(".mogit/config.toml"), cfg).expect("cfg");

    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");
    let bare_a = ws.bare_remote_path("a").expect("bare a").to_path_buf();
    for r in [&a, &b] {
        r.commit_file("f", "base\n", "base").expect("base");
        r.push_set_upstream("origin", "master").expect("push base");
    }

    let push_remote = |bare: &Path, clone_name: &str, file: &str, body: &str| {
        let dir = ws.root().join(clone_name);
        let st = Command::new("git")
            .args(["clone", "-q"])
            .arg(bare)
            .arg(&dir)
            .status()
            .expect("clone");
        assert!(st.success());
        fs::write(dir.join(file), body).expect("write");
        for args in [
            &["add", file][..],
            &[
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.com",
                "commit",
                "-qm",
                "remote",
            ][..],
            &["push", "origin", "master"][..],
        ] {
            let s = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .expect("git");
            assert!(s.success());
        }
    };
    push_remote(&bare_a, "other-a", "f", "remote a\n");
    a.commit_file("f", "local a\n", "local a").expect("la");
    b.commit_file("b1", "b1\n", "b1").expect("b1");

    let _paused_id = simulate_paused_legacy_push_checkpoint(ws.root(), Some("master"), false);

    // [M-5]: If user runs `git rebase --skip` on `a`, `mogit resume` MUST reject it (exit != 0)!
    a.run_git(&["rebase", "--skip"]).expect("rebase skip");
    let after_skip = run_resume(
        ws.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume after skip");
    assert_ne!(
        after_skip.exit_code, 0,
        "resume MUST fail when user ran `git rebase --skip` dropping local commits: {after_skip:?}"
    );

    // Now test [M-1] cleanly on a fresh workspace.
    let ws2 = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("ws2");
    fs::create_dir_all(ws2.root().join(".mogit")).expect("mkdir .mogit");
    fs::write(ws2.root().join(".mogit/config.toml"), cfg).expect("cfg");
    let a2 = ws2.repo("a").expect("a2");
    let b2 = ws2.repo("b").expect("b2");
    let bare_a2 = ws2.bare_remote_path("a").expect("bare a2").to_path_buf();
    let bare_b2 = ws2.bare_remote_path("b").expect("bare b2").to_path_buf();
    for r in [&a2, &b2] {
        r.commit_file("f", "base\n", "base").expect("base");
        r.push_set_upstream("origin", "master").expect("push base");
    }
    let push_remote2 = |bare: &Path, clone_name: &str, file: &str, body: &str| {
        let dir = ws2.root().join(clone_name);
        let st = Command::new("git")
            .args(["clone", "-q"])
            .arg(bare)
            .arg(&dir)
            .status()
            .expect("clone");
        assert!(st.success());
        fs::write(dir.join(file), body).expect("write");
        for args in [
            &["add", file][..],
            &[
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.com",
                "commit",
                "-qm",
                "remote",
            ][..],
            &["push", "origin", "master"][..],
        ] {
            let s = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .expect("git");
            assert!(s.success());
        }
    };
    push_remote2(&bare_a2, "other-a2", "f", "remote a\n");
    a2.commit_file("f", "local a\n", "local a").expect("la");
    b2.commit_file("b1", "b1\n", "b1").expect("b1");

    let _paused2_id = simulate_paused_legacy_push_checkpoint(ws2.root(), Some("master"), false);

    // Resolve `a2`, add non-conflicting remote commit on `b2`, commit `personal.txt` on `b2`,
    // and reject `b2` push via pre-receive hook so `b2` auto-rebases then fails push.
    a2.write_file("f", "resolved a\n").expect("resolve a2");
    a2.run_git(&["add", "f"]).expect("add a2");
    push_remote2(&bare_b2, "other-b2", "remote_only", "remote b\n");
    b2.commit_file("personal.txt", "do not delete\n", "user personal commit")
        .expect("personal");
    let hook_b2 = bare_b2.join("hooks/pre-receive");
    fs::write(&hook_b2, "#!/bin/sh\nexit 1\n").expect("hook");
    let mut perms = fs::metadata(&hook_b2).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook_b2, perms).expect("chmod");

    let r2 = run_resume(
        ws2.root(),
        &ResumeOptions {
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume b2 fail");
    assert_eq!(r2.exit_code, 1);
    assert!(b2.path().join("personal.txt").is_file());

    let ab = run_abort(
        ws2.root(),
        &AbortOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("abort");
    assert_eq!(
        ab.exit_code, 3,
        "abort MUST block rather than wiping user commit personal.txt on b2: {ab:?}"
    );
    assert!(
        b2.path().join("personal.txt").is_file(),
        "user personal.txt MUST remain intact after abort"
    );
}

#[test]
fn stage3_deploy_local_only_and_mode_mutual_exclusion() {
    let ws = build_three_repo_conflict_workspace();

    // 1. `--local-only` and `--prepare` are mutually exclusive.
    let mutex_err = DeployExecutionMode::from_flags(false, true, true, false)
        .expect_err("local_only + prepare must be rejected");
    assert!(matches!(mutex_err, CoreError::InvalidArguments { .. }));

    // 2. Clean `deploy --local-only` (even if caller passes `push: Some(true), yes: true`):
    //    merges `r1` and `r3` locally without pushing to bare remotes.
    let r1_bare = ws.bare_remote_path("r1").expect("r1 bare").to_path_buf();
    let r3_bare = ws.bare_remote_path("r3").expect("r3 bare").to_path_buf();
    let r1_remote_before = bare_rev_parse(&r1_bare, "refs/heads/prod");
    let r3_remote_before = bare_rev_parse(&r3_bare, "refs/heads/prod");

    let clean_local = run_deploy(
        ws.root(),
        &DeployOptions {
            filter: RepoFilter {
                repos: vec!["r1".to_string(), "r3".to_string()],
                ..Default::default()
            },
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("clean deploy --local-only");

    assert_eq!(clean_local.command, "deploy");
    assert_eq!(clean_local.exit_code, 0);
    assert_eq!(clean_local.status, OverallStatus::Succeeded);
    assert_eq!(clean_local.workspace.push_hint_repos, Some(Vec::new()));
    assert!(
        clean_local
            .checkpoint
            .as_ref()
            .is_some_and(|cp| !cp.resumable)
    );
    for rep in &clean_local.repos {
        assert_eq!(rep.action, RepoAction::Merged);
        assert_eq!(rep.push_status, PushStatus::NotRequested);
    }
    assert_eq!(
        bare_rev_parse(&r1_bare, "refs/heads/prod"),
        r1_remote_before,
        "r1 bare remote must remain untouched under --local-only"
    );
    assert_eq!(
        bare_rev_parse(&r3_bare, "refs/heads/prod"),
        r3_remote_before,
        "r3 bare remote must remain untouched under --local-only"
    );

    // 3. Conflict + resume under `--local-only`: `run_resume` inherits `local_only` and finishes
    //    locally without pushing even with `yes: true, non_interactive: true`.
    let r2_bare = ws.bare_remote_path("r2").expect("r2 bare").to_path_buf();
    let r2_remote_before = bare_rev_parse(&r2_bare, "refs/heads/prod");

    let paused = run_deploy(
        ws.root(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            materialize_conflicts: true,
            mode: DeployExecutionMode::LocalOnly,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("local_only conflict pause");
    assert_eq!(paused.exit_code, 2);
    assert_eq!(paused.status, OverallStatus::PausedForIntervention);
    let cp_paused = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("load paused cp");
    assert!(cp_paused.local_only);
    assert!(!cp_paused.push_intent);
    assert!(cp_paused.resumable);

    let r2 = ws.repo("r2").expect("r2");
    r2.write_file("shared.txt", "line1: resolved local only\nline2: keep\n")
        .expect("resolve r2");
    r2.stage(&["shared.txt"]).expect("stage r2");

    let resumed = run_resume(
        ws.root(),
        &ResumeOptions {
            run_id: Some(paused.run_id.clone()),
            yes: true,
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("resume local_only");
    assert_eq!(resumed.exit_code, 0, "resumed: {resumed:?}");
    assert_eq!(resumed.status, OverallStatus::Succeeded);
    assert!(resumed.checkpoint.as_ref().is_some_and(|c| !c.resumable));
    assert_eq!(resumed.workspace.push_hint_repos, Some(Vec::new()));
    assert_eq!(
        r2.current_branch().expect("restored").as_deref(),
        Some("feature")
    );
    assert_eq!(
        bare_rev_parse(&r1_bare, "refs/heads/prod"),
        r1_remote_before,
        "resume of --local-only must not push previously merged r1"
    );
    assert_eq!(
        bare_rev_parse(&r2_bare, "refs/heads/prod"),
        r2_remote_before,
        "resume of --local-only must not push resolved r2"
    );
    assert_eq!(
        bare_rev_parse(&r3_bare, "refs/heads/prod"),
        r3_remote_before,
        "resume of --local-only must not push previously merged r3"
    );
}

#[test]
fn stage3_d1_prepare_and_direct_deploy_candidate_isolation_and_empty_candidates() {
    let setup_d1_workspace = || {
        let ws = MockWorkspace::builder()
            .with_repos(["core", "gateway", "api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "test"])
            .expect("write v5");
        for name in ["core", "gateway", "api"] {
            setup_branch_pair(&ws, name, "test");
        }

        // `core`: has `feature/x` to merge into `test`.
        let core = ws.repo("core").expect("core");
        core.checkout_new_branch("feature/x").expect("core feat");
        core.commit_file("core_feat.rs", "pub fn core_feat() {}\n", "core feat")
            .expect("commit core feat");
        core.push_set_upstream("origin", "feature/x")
            .expect("push core feat");

        // `gateway`: already merged `feature/x` into local `test` (ahead of `origin/test`).
        let gw = ws.repo("gateway").expect("gateway");
        gw.checkout_new_branch("feature/x").expect("gw feat");
        gw.commit_file("gw_feat.rs", "pub fn gw_feat() {}\n", "gw feat")
            .expect("commit gw feat");
        gw.push_set_upstream("origin", "feature/x")
            .expect("push gw feat");
        gw.checkout("test").expect("gw test");
        gw.merge_no_ff("feature/x", "local pre-merged gw")
            .expect("gw local merge");
        gw.checkout("feature/x").expect("gw back to feat");

        // `api`: missing `feature/x`, AND has an unrelated unpushed local draft commit on `test`!
        let api = ws.repo("api").expect("api");
        api.checkout("test").expect("api test");
        let draft_oid = api
            .commit_file(
                "unrelated_draft.rs",
                "// do NOT push me!\n",
                "wip unrelated draft on test",
            )
            .expect("api draft");
        api.checkout("master").expect("api master");

        (ws, draft_oid)
    };

    // Subcase A: `deploy --prepare` -> `run_resume` pushes `core` and `gateway`, NEVER `api`'s draft,
    // and follow-up `deploy --prepare` with empty candidate set completes immediately (`resumable = false`).
    {
        let (ws, api_draft_oid) = setup_d1_workspace();
        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let gw_bare = ws
            .bare_remote_path("gateway")
            .expect("gw bare")
            .to_path_buf();
        let api_bare = ws.bare_remote_path("api").expect("api bare").to_path_buf();
        let api_remote_before = bare_rev_parse(&api_bare, "refs/heads/test");
        assert_ne!(api_remote_before, api_draft_oid.as_str());

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("deploy --prepare");

        assert_eq!(prepared.exit_code, 0);
        assert_eq!(prepared.status, OverallStatus::Succeeded);
        assert!(prepared.checkpoint.as_ref().is_some_and(|c| c.resumable));

        let cp = load_checkpoint(ws.root(), Some(&prepared.run_id)).expect("load prepare cp");
        assert!(cp.prepare_mode);
        assert!(cp.awaiting_external_check);
        assert!(cp.resumable);

        let core_cp = cp.repos.iter().find(|r| r.name == "core").expect("core cp");
        let gw_cp = cp
            .repos
            .iter()
            .find(|r| r.name == "gateway")
            .expect("gw cp");
        let api_cp = cp.repos.iter().find(|r| r.name == "api").expect("api cp");
        assert!(core_cp.push_candidate);
        assert!(
            core_cp
                .push_target_id
                .as_deref()
                .is_some_and(|id| id.starts_with("v1:"))
        );
        assert!(gw_cp.push_candidate);
        assert!(!api_cp.push_candidate);
        assert!(api_cp.push_target_id.is_none());

        // Remotes are completely untouched before approval resume.
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/test"),
            api_remote_before
        );

        let pushed = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume approved prepare");
        assert_eq!(pushed.exit_code, 0, "pushed: {pushed:?}");
        assert!(pushed.checkpoint.as_ref().is_some_and(|c| !c.resumable));

        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/test")
                .expect("core test")
                .as_str()
        );
        assert_eq!(
            bare_rev_parse(&gw_bare, "refs/heads/test"),
            ws.repo("gateway")
                .expect("gw")
                .rev_parse("refs/heads/test")
                .expect("gw test")
                .as_str()
        );
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/test"),
            api_remote_before,
            "missing-source repo api with unrelated unpushed draft on test MUST NOT be pushed"
        );

        // Empty candidate set: re-running `deploy --prepare` now finds `core` & `gateway` up-to-date
        // and `api` still skipped for `MissingSourceBranch` (with its local draft still ahead!).
        // Must complete immediately with `resumable = false` and zero pushes!
        let empty_prepare = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("empty candidate prepare");
        assert_eq!(empty_prepare.exit_code, 0);
        assert_eq!(empty_prepare.status, OverallStatus::Succeeded);
        assert!(
            empty_prepare
                .checkpoint
                .as_ref()
                .is_some_and(|c| !c.resumable),
            "empty candidate set must finish immediately without leaving a paused checkpoint"
        );
        assert!(
            has_active_resumable_run(ws.root())
                .expect("active check")
                .is_none()
        );
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/test"),
            api_remote_before
        );
    }

    // Subcase B: Direct `deploy` preserves exact candidate set (pushes `core` + `gateway`, never `api`).
    {
        let (ws, _) = setup_d1_workspace();
        let api_bare = ws.bare_remote_path("api").expect("api bare").to_path_buf();
        let api_remote_before = bare_rev_parse(&api_bare, "refs/heads/test");

        let direct = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("direct deploy");
        assert_eq!(direct.exit_code, 0);
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/test"),
            api_remote_before,
            "direct deploy must never push unrelated drafts in missing-source repos"
        );
    }
}

#[test]
fn stage3_d2_prepare_clean_external_check_resume_abort_and_approval_invalidations() {
    let build_tiered_prepare_ws = || {
        let ws = MockWorkspace::builder()
            .with_repos(["core", "app"])
            .build()
            .expect("build ws");
        ws.write_config_v5(
            r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "test"]

[policies]
no_worktree_merge = true
rejected_push = "rebase_merges_once"
restore = "original"

[[repos]]
name = "core"
path = "core"
tags = ["default"]
push_tier = 0

[[repos]]
name = "app"
path = "app"
tags = ["default"]
push_tier = 1
depends_on = ["core"]

[profiles.default]
include_tags = ["default"]
"#,
        )
        .expect("write v5");

        for name in ["core", "app"] {
            setup_branch_pair(&ws, name, "test");
            let repo = ws.repo(name).expect("repo");
            repo.checkout_new_branch("feature/x").expect("feat");
            repo.commit_file(format!("{name}.rs"), "pub fn v1() {}\n", "feat v1")
                .expect("commit feat");
            repo.push_set_upstream("origin", "feature/x")
                .expect("push feat");
            // Stay checked out on `feature/x` with dirty local WIP.
            repo.write_file("wip.txt", "dirty worktree on feature/x\n")
                .expect("dirty wip");
        }
        ws
    };

    // Subcase A: Zero-checkout `--prepare` -> `--dry-run` resume -> approved `run_resume` in tier order.
    {
        let ws = build_tiered_prepare_ws();
        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let app_bare = ws.bare_remote_path("app").expect("app bare").to_path_buf();
        let core_remote_before = bare_rev_parse(&core_bare, "refs/heads/test");
        let app_remote_before = bare_rev_parse(&app_bare, "refs/heads/test");

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare");
        assert_eq!(prepared.exit_code, 0);
        assert!(prepared.checkpoint.as_ref().is_some_and(|c| c.resumable));

        // Worktrees remain on `feature/x` with dirty WIP untouched, and bare remotes untouched.
        for name in ["core", "app"] {
            let repo = ws.repo(name).expect("repo");
            assert_eq!(
                repo.current_branch().expect("branch").as_deref(),
                Some("feature/x")
            );
            assert!(repo.path().join("wip.txt").is_file());
        }
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_remote_before
        );
        assert_eq!(
            bare_rev_parse(&app_bare, "refs/heads/test"),
            app_remote_before
        );

        let dry_resume = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                dry_run: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("dry resume");
        assert_eq!(dry_resume.exit_code, 0);
        assert_eq!(dry_resume.status, OverallStatus::Planned);
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_remote_before
        );

        let sink = RecordingSink::new();
        let approved = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &sink,
            &NonInteractiveProvider,
        )
        .expect("approved resume");
        assert_eq!(approved.exit_code, 0, "approved: {approved:?}");
        assert!(approved.checkpoint.as_ref().is_some_and(|c| !c.resumable));

        let pushed_order: Vec<String> = sink
            .events()
            .into_iter()
            .filter_map(|ev| match ev {
                CoreEvent::RepoProgress { repo, phase } if phase.starts_with("pushing ") => {
                    Some(repo)
                }
                _ => None,
            })
            .collect();
        assert_eq!(pushed_order, vec!["core", "app"]);
        for rep in &approved.repos {
            let bare = ws.bare_remote_path(&rep.name).expect("bare");
            assert_eq!(
                Some(bare_rev_parse(bare, "refs/heads/test")),
                rep.new_target_oid
            );
        }
    }

    // Subcase B: External check rejects -> `run_abort` rolls back unpushed prepared merges cleanly.
    {
        let ws = build_tiered_prepare_ws();
        let core_pre = ws
            .repo("core")
            .expect("core")
            .rev_parse("refs/heads/test")
            .expect("core pre");
        let app_pre = ws
            .repo("app")
            .expect("app")
            .rev_parse("refs/heads/test")
            .expect("app pre");

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare");
        assert_eq!(prepared.exit_code, 0);

        let aborted = run_abort(
            ws.root(),
            &AbortOptions {
                run_id: Some(prepared.run_id.clone()),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort prepared");
        assert_eq!(aborted.exit_code, 0);
        assert_eq!(aborted.status, OverallStatus::Aborted);
        assert!(
            has_active_resumable_run(ws.root())
                .expect("cleared")
                .is_none()
        );
        assert_eq!(
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/test")
                .expect("core rolled back"),
            core_pre
        );
        assert_eq!(
            ws.repo("app")
                .expect("app")
                .rev_parse("refs/heads/test")
                .expect("app rolled back"),
            app_pre
        );
    }

    // Subcase C: Local target branch amended / extra commit appended after `--prepare` invalidates
    // approval and blocks `run_resume` (exit 3) BEFORE pushing even tier-0 `core`!
    {
        let ws = build_tiered_prepare_ws();
        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let app_bare = ws.bare_remote_path("app").expect("app bare").to_path_buf();
        let core_remote_before = bare_rev_parse(&core_bare, "refs/heads/test");
        let app_remote_before = bare_rev_parse(&app_bare, "refs/heads/test");

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare");
        assert_eq!(prepared.exit_code, 0);

        let app = ws.repo("app").expect("app");
        app.remove_file("wip.txt").expect("clean wip");
        app.checkout("test").expect("checkout test");
        app.commit_file(
            "unapproved.rs",
            "// sneaky\n",
            "unapproved post-prepare commit",
        )
        .expect("extra commit on test");
        app.checkout("feature/x").expect("back to feat");

        let blocked = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                yes: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume after local target mutation");
        assert_eq!(
            blocked.exit_code, 3,
            "must block unapproved OID: {blocked:?}"
        );
        assert_eq!(blocked.status, OverallStatus::Blocked);
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_remote_before,
            "tier-0 core MUST NOT be pushed when tier-1 app approval is invalidated"
        );
        assert_eq!(
            bare_rev_parse(&app_bare, "refs/heads/test"),
            app_remote_before
        );
    }

    // Subcase D: Bare remote target advances after `--prepare` -> `run_resume` blocks (exit 3)
    // WITHOUT auto-rebasing (`rejected_push = "rebase_merges_once"` ignored!) and WITHOUT pushing
    // tier-0 `core`; subsequent `run_abort` cleanly rolls back both local prepared merges!
    {
        let ws = build_tiered_prepare_ws();
        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let app_bare = ws.bare_remote_path("app").expect("app bare").to_path_buf();
        let core_pre = ws
            .repo("core")
            .expect("core")
            .rev_parse("refs/heads/test")
            .expect("core pre");
        let app_pre = ws
            .repo("app")
            .expect("app")
            .rev_parse("refs/heads/test")
            .expect("app pre");
        let core_remote_before = bare_rev_parse(&core_bare, "refs/heads/test");

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare");
        assert_eq!(prepared.exit_code, 0);
        let app_approved_oid = ws
            .repo("app")
            .expect("app")
            .rev_parse("refs/heads/test")
            .expect("app approved");

        let remote_hotfix = ws
            .advance_remote_branch(
                "app",
                "test",
                "remote_hotfix.txt",
                "colleague commit\n",
                "remote advance after prepare",
            )
            .expect("advance bare app test");

        let blocked = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                yes: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume after remote advance");
        assert_eq!(
            blocked.exit_code, 3,
            "remote movement must invalidate approval without auto-rebase: {blocked:?}"
        );
        assert_eq!(blocked.status, OverallStatus::Blocked);
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_remote_before,
            "tier-0 core MUST NOT be pushed when tier-1 app remote moved"
        );
        assert_eq!(
            bare_rev_parse(&app_bare, "refs/heads/test"),
            remote_hotfix.as_str()
        );
        assert_eq!(
            ws.repo("app")
                .expect("app")
                .rev_parse("refs/heads/test")
                .expect("app local not rebased"),
            app_approved_oid,
            "local app/test must NOT have been rebased to an unapproved OID"
        );

        // Subsequent `run_abort` cleanly rolls back both `core` and `app`!
        let aborted = run_abort(
            ws.root(),
            &AbortOptions {
                run_id: Some(prepared.run_id.clone()),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort invalidated prepare");
        assert_eq!(aborted.exit_code, 0, "aborted: {aborted:?}");
        assert_eq!(
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/test")
                .expect("core rolled back"),
            core_pre
        );
        assert_eq!(
            ws.repo("app")
                .expect("app")
                .rev_parse("refs/heads/test")
                .expect("app rolled back"),
            app_pre
        );
    }

    // Subcase E: Changing remote push destination URL after `--prepare` invalidates `push_target_id`.
    {
        let ws = build_tiered_prepare_ws();
        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let app_bare = ws.bare_remote_path("app").expect("app bare").to_path_buf();
        let core_remote_before = bare_rev_parse(&core_bare, "refs/heads/test");
        let app_remote_before = bare_rev_parse(&app_bare, "refs/heads/test");

        let prepared = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".to_string()),
                to: Some("test".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare");
        assert_eq!(prepared.exit_code, 0);

        let rogue_bare = ws.root().join("rogue-core.git");
        let init_st = std::process::Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&rogue_bare)
            .status()
            .expect("init rogue bare");
        assert!(init_st.success());
        ws.repo("core")
            .expect("core")
            .run_git(&[
                "remote",
                "set-url",
                "--push",
                "origin",
                &rogue_bare.to_string_lossy(),
            ])
            .expect("set-url --push");

        let blocked = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(prepared.run_id.clone()),
                yes: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume after pushurl change");
        assert_eq!(blocked.exit_code, 3);
        assert_eq!(blocked.status, OverallStatus::Blocked);
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_remote_before
        );
        assert_eq!(
            bare_rev_parse(&app_bare, "refs/heads/test"),
            app_remote_before
        );
    }
}

#[test]
fn stage3_d4_prepare_conflict_barrier_and_multistep_flow_prepare() {
    // Subcase A: Conflict barrier under `--prepare` — resolving conflict and calling `run_resume`
    // (even with `yes: true, non_interactive: true`) MUST stop at `awaiting_external_check = true`
    // without pushing; only the second `run_resume` pushes!
    {
        let ws = build_three_repo_conflict_workspace();
        let r1_bare = ws.bare_remote_path("r1").expect("r1 bare").to_path_buf();
        let r2_bare = ws.bare_remote_path("r2").expect("r2 bare").to_path_buf();
        let r3_bare = ws.bare_remote_path("r3").expect("r3 bare").to_path_buf();
        let r1_remote_before = bare_rev_parse(&r1_bare, "refs/heads/prod");
        let r2_remote_before = bare_rev_parse(&r2_bare, "refs/heads/prod");
        let r3_remote_before = bare_rev_parse(&r3_bare, "refs/heads/prod");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("prepare conflict pause");
        assert_eq!(paused.exit_code, 2);
        assert_eq!(paused.status, OverallStatus::PausedForIntervention);

        // Verify `CoreError::RunPaused` and conflict hints point to `mogit deploy --resume/--abort`.
        let paused_err = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect_err("must report RunPaused");
        let paused_msg = paused_err.to_string();
        assert!(
            paused_msg.contains("mogit deploy --resume")
                && paused_msg.contains("mogit deploy --abort"),
            "RunPaused message must reference mogit deploy --resume/--abort: {paused_msg}"
        );
        let r2_issue_msg = &paused
            .repos
            .iter()
            .find(|r| r.name == "r2")
            .expect("r2")
            .issues[0]
            .message;
        assert!(
            r2_issue_msg.contains("mogit deploy --resume"),
            "conflict hint must reference mogit deploy --resume: {r2_issue_msg}"
        );

        let cp0 = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("cp0");
        assert!(cp0.prepare_mode);
        assert!(!cp0.awaiting_external_check);
        assert!(cp0.resumable);

        // Resolve conflict in `r2` and call Resume #1 with `yes: true, non_interactive: true`.
        let r2 = ws.repo("r2").expect("r2");
        r2.write_file("shared.txt", "line1: resolved for prepare\nline2: keep\n")
            .expect("resolve r2");
        r2.stage(&["shared.txt"]).expect("stage r2");

        let resume1 = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(paused.run_id.clone()),
                yes: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume #1 must stop at prepare barrier");
        assert_eq!(resume1.exit_code, 0, "resume1: {resume1:?}");
        assert_eq!(resume1.status, OverallStatus::Succeeded);
        assert!(
            resume1.checkpoint.as_ref().is_some_and(|c| c.resumable),
            "resume #1 must stay resumable at awaiting_external_check barrier"
        );
        assert_eq!(
            r2.current_branch().expect("r2 restored").as_deref(),
            Some("feature")
        );

        let cp1 = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("cp1");
        assert!(cp1.prepare_mode);
        assert!(cp1.awaiting_external_check);
        assert!(cp1.resumable);
        for repo_cp in &cp1.repos {
            assert!(repo_cp.push_candidate);
            assert!(repo_cp.validated_push_oid.is_some());
            assert!(repo_cp.push_target_id.is_some());
            assert_eq!(repo_cp.push_status, PushStatus::NotRequested);
        }

        // Bare remotes MUST still be untouched after Resume #1!
        assert_eq!(
            bare_rev_parse(&r1_bare, "refs/heads/prod"),
            r1_remote_before
        );
        assert_eq!(
            bare_rev_parse(&r2_bare, "refs/heads/prod"),
            r2_remote_before
        );
        assert_eq!(
            bare_rev_parse(&r3_bare, "refs/heads/prod"),
            r3_remote_before
        );

        // Resume #2 (external verification passed): now pushes all 3 repos and closes checkpoint!
        let resume2 = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(paused.run_id.clone()),
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume #2 pushes approved candidates");
        assert_eq!(resume2.exit_code, 0, "resume2: {resume2:?}");
        assert!(resume2.checkpoint.as_ref().is_some_and(|c| !c.resumable));
        for (name, bare) in [("r1", &r1_bare), ("r2", &r2_bare), ("r3", &r3_bare)] {
            assert_eq!(
                bare_rev_parse(bare, "refs/heads/prod"),
                ws.repo(name)
                    .expect("repo")
                    .rev_parse("refs/heads/prod")
                    .expect("local prod")
                    .as_str()
            );
        }
    }

    // Subcase B: Multi-step `--flow` with `--prepare` — each step stops independently at
    // `awaiting_external_check = true`; Step 1 approval never auto-pushes Step 2!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["core", "api"])
            .build()
            .expect("build flow ws");
        ws.write_config_v5(
            r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "test", "prod"]

[policies]
no_worktree_merge = true
restore = "original"

[[repos]]
name = "core"
path = "core"
tags = ["default"]
push_tier = 0

[[repos]]
name = "api"
path = "api"
tags = ["default"]
push_tier = 1
depends_on = ["core"]

[profiles.default]
include_tags = ["default"]

[flows.release]
steps = [
  { from = "feature", to = "test" },
  { from = "test", to = "prod" },
]
"#,
        )
        .expect("write flow v5");

        for name in ["core", "api"] {
            setup_branch_pair(&ws, name, "test");
            setup_branch_pair(&ws, name, "prod");
            let repo = ws.repo(name).expect("repo");
            repo.checkout_new_branch("feature").expect("feature");
            repo.commit_file(format!("{name}_flow.rs"), "pub fn release() {}\n", "feat")
                .expect("commit feat");
            repo.push_set_upstream("origin", "feature")
                .expect("push feat");
        }

        let core_bare = ws
            .bare_remote_path("core")
            .expect("core bare")
            .to_path_buf();
        let api_bare = ws.bare_remote_path("api").expect("api bare").to_path_buf();
        let core_test_before = bare_rev_parse(&core_bare, "refs/heads/test");
        let core_prod_before = bare_rev_parse(&core_bare, "refs/heads/prod");
        let api_prod_before = bare_rev_parse(&api_bare, "refs/heads/prod");

        // 1. `deploy --flow release --prepare` prepares Step 1 (`feature -> test`) ONLY.
        let step1_prep = run_deploy(
            ws.root(),
            &DeployOptions {
                flow: Some("release".to_string()),
                mode: DeployExecutionMode::Prepare,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("flow step 1 prepare");
        assert_eq!(step1_prep.exit_code, 0);
        assert!(step1_prep.checkpoint.as_ref().is_some_and(|c| c.resumable));
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            core_test_before,
            "Step 1 remote test not pushed yet"
        );
        assert_eq!(
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/prod")
                .expect("local prod")
                .as_str(),
            core_prod_before,
            "Step 2 local prod not merged yet"
        );

        // 2. Resume #1 approves Step 1 (`test` is pushed!), then prepares Step 2 (`test -> prod`)
        //    and STOPS at Step 2's `awaiting_external_check = true` without pushing `prod`!
        let step2_prep = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(step1_prep.run_id.clone()),
                yes: true,
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume step 1 -> prepare step 2");
        assert_eq!(step2_prep.exit_code, 0, "step2_prep: {step2_prep:?}");
        assert_ne!(step2_prep.run_id, step1_prep.run_id);
        assert!(
            step2_prep.checkpoint.as_ref().is_some_and(|c| c.resumable),
            "Step 2 must stop at prepare barrier awaiting external check"
        );

        // Step 1 (`test`) IS pushed on bare remote, while Step 2 (`prod`) is merged locally ONLY!
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/test"),
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/test")
                .expect("core test")
                .as_str()
        );
        assert_ne!(
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/prod")
                .expect("core local prod")
                .as_str(),
            core_prod_before,
            "Step 2 local prod must be merged and prepared"
        );
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/prod"),
            core_prod_before,
            "Step 1 approval MUST NOT auto-push Step 2 remote prod"
        );
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/prod"),
            api_prod_before,
            "Step 1 approval MUST NOT auto-push Step 2 remote prod"
        );

        // 3. Resume #2 approves Step 2 (`prod` is pushed!) and completes the entire flow!
        let step2_push = run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(step2_prep.run_id.clone()),
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume step 2 -> push prod");
        assert_eq!(step2_push.exit_code, 0, "step2_push: {step2_push:?}");
        assert!(step2_push.checkpoint.as_ref().is_some_and(|c| !c.resumable));
        assert_eq!(
            bare_rev_parse(&core_bare, "refs/heads/prod"),
            ws.repo("core")
                .expect("core")
                .rev_parse("refs/heads/prod")
                .expect("core prod")
                .as_str()
        );
        assert_eq!(
            bare_rev_parse(&api_bare, "refs/heads/prod"),
            ws.repo("api")
                .expect("api")
                .rev_parse("refs/heads/prod")
                .expect("api prod")
                .as_str()
        );
    }
}

#[test]
fn stage3_d3_and_d6_dry_run_preserves_latest_and_legacy_checkpoints_remain_recoverable() {
    // Subcase A (D3): `--dry-run` NEVER writes `.mogit/runs/<id>.json` or overwrites `latest.json`
    // (even when conflicts are predicted or preflight blocks).
    {
        let ws = build_three_repo_conflict_workspace();
        let initial = run_deploy(
            ws.root(),
            &DeployOptions {
                filter: RepoFilter {
                    repos: vec!["r1".to_string()],
                    ..Default::default()
                },
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("initial local_only run");
        assert_eq!(initial.exit_code, 0);

        let latest_path = ws.root().join(".mogit/runs/latest.json");
        let latest_bytes_before = fs::read(&latest_path).expect("read latest.json");
        let runs_count_before = fs::read_dir(ws.root().join(".mogit/runs"))
            .expect("read runs dir")
            .count();

        // Dry-run predicting a conflict (`exit 2`).
        let dry_conflict = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::DryRun,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("dry-run conflict");
        assert_eq!(dry_conflict.exit_code, 2);
        assert_eq!(dry_conflict.status, OverallStatus::Planned);
        assert!(dry_conflict.checkpoint.is_none());
        assert!(
            !ws.root()
                .join(format!(".mogit/runs/{}.json", dry_conflict.run_id))
                .exists()
        );
        assert_eq!(
            fs::read(&latest_path).expect("read latest after dry conflict"),
            latest_bytes_before,
            "dry-run predicting conflict must NEVER overwrite prior latest.json"
        );

        // Dry-run hitting preflight block (`exit 3`: all missing source branch).
        let dry_blocked = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("nonexistent-branch".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::DryRun,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("dry-run blocked");
        assert_eq!(dry_blocked.exit_code, 3);
        assert!(dry_blocked.checkpoint.is_none());
        assert_eq!(
            fs::read(&latest_path).expect("read latest after dry block"),
            latest_bytes_before
        );
        assert_eq!(
            fs::read_dir(ws.root().join(".mogit/runs"))
                .expect("runs dir")
                .count(),
            runs_count_before
        );
    }

    // Subcase B (D6): Legacy pre-Stage-3 `"merge"`, `"push"`, and `"deploy"` checkpoints (JSON
    // files lacking `local_only`, `prepare_mode`, `awaiting_external_check`, `push_target_id`,
    // `push_candidate`, `prepared_remote_oid`, `prepared_remote_known`) remain safely recoverable!
    let strip_stage3_fields = |path: &Path| {
        let raw = fs::read_to_string(path).expect("read cp json");
        let mut val: serde_json::Value = serde_json::from_str(&raw).expect("parse cp json");
        if let Some(obj) = val.as_object_mut() {
            obj.remove("local_only");
            obj.remove("prepare_mode");
            obj.remove("awaiting_external_check");
            if let Some(repos) = obj.get_mut("repos").and_then(|r| r.as_array_mut()) {
                for r in repos {
                    if let Some(ro) = r.as_object_mut() {
                        ro.remove("push_target_id");
                        ro.remove("push_candidate");
                        ro.remove("prepared_remote_oid");
                        ro.remove("prepared_remote_known");
                    }
                }
            }
        }
        fs::write(path, serde_json::to_vec_pretty(&val).expect("serialize")).expect("write legacy");
    };

    // 1) Legacy `"merge"` checkpoint -> `run_resume` completes locally without pushing.
    {
        let ws = build_three_repo_conflict_workspace();
        let r2_bare = ws.bare_remote_path("r2").expect("r2 bare").to_path_buf();
        let r2_remote_before = bare_rev_parse(&r2_bare, "refs/heads/prod");

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::LocalOnly,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("legacy merge pause");
        assert_eq!(paused.exit_code, 2);

        let mut legacy_cp = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("load cp");
        legacy_cp.command = "merge".to_string();
        save_checkpoint(ws.root(), &legacy_cp).expect("save legacy merge command");

        strip_stage3_fields(
            &ws.root()
                .join(format!(".mogit/runs/{}.json", paused.run_id)),
        );
        strip_stage3_fields(&ws.root().join(".mogit/runs/latest.json"));

        let r2 = ws.repo("r2").expect("r2");
        r2.write_file("shared.txt", "line1: legacy merge resolved\nline2: keep\n")
            .expect("resolve");
        r2.stage(&["shared.txt"]).expect("stage");

        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume legacy merge");
        assert_eq!(res.exit_code, 0);
        assert_eq!(
            bare_rev_parse(&r2_bare, "refs/heads/prod"),
            r2_remote_before,
            "legacy merge checkpoint must complete locally without pushing"
        );
    }

    // 2) Legacy `"push"` checkpoint -> `run_abort` aborts rebase & preserves pre-push local work.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("ws");
        ws.write_default_config_v5("master", &["master"])
            .expect("v5");
        let alpha = ws.repo("alpha").expect("alpha");
        let local_oid = alpha
            .commit_file("README.md", "# alpha\nlocal work\n", "local work")
            .expect("local commit");
        ws.advance_remote_branch(
            "alpha",
            "master",
            "README.md",
            "# alpha\nremote work\n",
            "remote work",
        )
        .expect("remote commit");

        let paused_run_id =
            simulate_paused_legacy_push_checkpoint(ws.root(), Some("master"), false);

        strip_stage3_fields(&ws.root().join(format!(".mogit/runs/{paused_run_id}.json")));
        strip_stage3_fields(&ws.root().join(".mogit/runs/latest.json"));

        let aborted = run_abort(
            ws.root(),
            &AbortOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("abort legacy push");
        assert_eq!(aborted.exit_code, 0);
        assert_eq!(alpha.rev_parse("master").expect("master"), local_oid);
    }

    // 3) Legacy `"deploy"` checkpoint -> `run_resume` resolves & pushes cleanly.
    {
        let ws = build_three_repo_conflict_workspace();
        let r2_bare = ws.bare_remote_path("r2").expect("r2 bare").to_path_buf();

        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                materialize_conflicts: true,
                mode: DeployExecutionMode::Direct {
                    auto_confirm_push: true,
                },
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("legacy deploy pause");
        assert_eq!(paused.exit_code, 2);

        let mut legacy_cp = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("load cp");
        legacy_cp.command = "merge".to_string();
        save_checkpoint(ws.root(), &legacy_cp).expect("save legacy merge command");

        strip_stage3_fields(
            &ws.root()
                .join(format!(".mogit/runs/{}.json", paused.run_id)),
        );
        strip_stage3_fields(&ws.root().join(".mogit/runs/latest.json"));

        let r2 = ws.repo("r2").expect("r2");
        r2.write_file("shared.txt", "line1: legacy deploy resolved\nline2: keep\n")
            .expect("resolve");
        r2.stage(&["shared.txt"]).expect("stage");

        let res = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume legacy deploy");
        assert_eq!(res.exit_code, 0, "res: {res:?}");
        assert_eq!(
            bare_rev_parse(&r2_bare, "refs/heads/prod"),
            r2.rev_parse("refs/heads/prod").expect("r2 prod").as_str()
        );
    }
}

#[test]
fn bug_b_conflict_materialization_honors_cli_restore_policy_override() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};
    use std::path::PathBuf;

    struct EnableMergeDriverOnConfirm {
        repo_b_path: PathBuf,
    }

    impl InteractionProvider for EnableMergeDriverOnConfirm {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }

        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }

        fn confirm(&self, prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            assert!(
                prompt.contains("Open conflict in"),
                "expected conflict materialization prompt, got: {prompt}"
            );
            // Configure a repo-local `.git/info/attributes` merge driver in `b` after preflight
            // predicted a conflict so `b` switches worktree (`feature` -> `prod`), merges cleanly
            // during `materialize_predicted_conflicts`, and exercises `restore_switched_worktrees`
            // directly inside `handle_predicted_conflicts` while `a` stays paused on `prod`.
            let info_dir = self.repo_b_path.join(".git/info");
            fs::create_dir_all(&info_dir).expect("create .git/info");
            fs::write(info_dir.join("attributes"), "auto.txt merge=keepours\n")
                .expect("write info/attributes");
            let st = std::process::Command::new("git")
                .current_dir(&self.repo_b_path)
                .args(["config", "merge.keepours.driver", "true"])
                .status()
                .expect("git config merge driver");
            assert!(st.success());
            Ok(true)
        }

        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let build_conflicting_ws = |config_restore: &str| -> MockWorkspace {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("write v5");
        let cfg_path = ws.root().join(".mogit/config.toml");
        let raw_cfg = fs::read_to_string(&cfg_path).expect("read config");
        let updated_cfg = raw_cfg.replace(
            "restore = \"original\"",
            &format!("restore = \"{config_restore}\""),
        );
        assert!(
            updated_cfg.contains(&format!("restore = \"{config_restore}\"")),
            "expected config to set restore = {config_restore}"
        );
        fs::write(&cfg_path, updated_cfg).expect("write config");

        for (name, file) in [("a", "conflict.txt"), ("b", "auto.txt")] {
            setup_branch_pair(&ws, name, "prod");
            let repo = ws.repo(name).expect("repo");
            repo.commit_file(file, "base\n", "chore: base")
                .expect("base");
            repo.push("origin", "master").expect("push master");

            repo.checkout("prod").expect("checkout prod");
            repo.run_git(&["merge", "--ff-only", "master"])
                .expect("ff prod");
            repo.commit_file(file, "prod side\n", "fix: prod edit")
                .expect("prod edit");
            repo.push("origin", "prod").expect("push prod");

            repo.checkout_new_branch("feature").expect("create feature");
            repo.run_git(&["reset", "--hard", "master"])
                .expect("reset feature to master");
            repo.commit_file(file, "feature side\n", "feat: feature edit")
                .expect("feature edit");
        }
        ws
    };

    // Case 1: Config `restore = "original"`, CLI override `restore = Some(RestorePolicy::None)`
    // -> `b` (which switched `feature -> prod` and completed merge during conflict materialization)
    // must NOT be restored back to `feature`!
    {
        let ws = build_conflicting_ws("original");
        let provider = EnableMergeDriverOnConfirm {
            repo_b_path: ws.repo("b").expect("b").path().to_path_buf(),
        };
        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                restore: Some(RestorePolicy::None),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &provider,
        )
        .expect("deploy conflict materialization with restore=none override");

        assert_eq!(paused.exit_code, 2);
        assert_eq!(paused.status, OverallStatus::PausedForIntervention);
        assert_eq!(
            ws.repo("b")
                .expect("b")
                .current_branch()
                .expect("b branch")
                .as_deref(),
            Some("prod"),
            "CLI --restore none must override config restore=original on conflict materialization path"
        );
        let cp = load_checkpoint(ws.root(), Some(&paused.run_id)).expect("load cp");
        assert_eq!(cp.restore_policy, RestorePolicy::None);
    }

    // Case 2: Config `restore = "none"`, CLI override `restore = Some(RestorePolicy::Original)`
    // -> `b` must be restored back to `feature` immediately during conflict materialization, and
    // `a` must also be restored back to `feature` after `resume`!
    {
        let ws = build_conflicting_ws("none");
        let provider = EnableMergeDriverOnConfirm {
            repo_b_path: ws.repo("b").expect("b").path().to_path_buf(),
        };
        let paused = run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature".to_string()),
                to: Some("prod".to_string()),
                mode: DeployExecutionMode::LocalOnly,
                restore: Some(RestorePolicy::Original),
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &provider,
        )
        .expect("deploy conflict materialization with restore=original override");

        assert_eq!(paused.exit_code, 2);
        assert_eq!(
            ws.repo("b")
                .expect("b")
                .current_branch()
                .expect("b branch")
                .as_deref(),
            Some("feature"),
            "CLI --restore original must override config restore=none on conflict materialization path"
        );

        let a = ws.repo("a").expect("a");
        a.write_file("conflict.txt", "resolved\n")
            .expect("resolve a");
        a.stage(&["conflict.txt"]).expect("stage a");

        let resumed = run_resume(
            ws.root(),
            &ResumeOptions {
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("resume after resolving a");
        assert_eq!(resumed.exit_code, 0);
        assert_eq!(
            a.current_branch().expect("a branch").as_deref(),
            Some("feature"),
            "persisted restore_policy=Original must also restore `a` upon resume"
        );
    }
}

#[test]
fn bug_c_direct_auto_confirm_and_interactive_yes_unify_missing_remote_handling() {
    use mogit_core::{BranchChoice, InteractionError, InteractionProvider};

    struct InteractiveYesProvider {
        prompts: Mutex<Vec<String>>,
    }

    impl InteractionProvider for InteractiveYesProvider {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }

        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }

        fn confirm(&self, prompt: &str, _default: bool) -> Result<bool, InteractionError> {
            self.prompts.lock().expect("lock").push(prompt.to_string());
            Ok(true)
        }

        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
    }

    let build_mixed_remote_ws = || -> MockWorkspace {
        let ws = MockWorkspace::builder()
            .with_repos(["with_remote", "local_repo"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("write v5");

        for name in ["with_remote", "local_repo"] {
            setup_branch_pair(&ws, name, "prod");
            let repo = ws.repo(name).expect("repo");
            repo.checkout_new_branch("feature").expect("feature");
            repo.commit_file("feature.txt", &format!("feat in {name}\n"), "feat: work")
                .expect("commit feature");
        }
        // Remove `origin` from `local_repo` so it is a purely local repository inside the workspace.
        ws.repo("local_repo")
            .expect("local_repo")
            .run_git(&["remote", "remove", "origin"])
            .expect("remove origin");
        ws
    };

    // Mode 1: `Direct { auto_confirm_push: true }` (`mogit -y deploy` / machine mode).
    let ws_auto = build_mixed_remote_ws();
    let rep_auto = run_deploy(
        ws_auto.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: true,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("auto_confirm_push deploy");

    // Mode 2: `Direct { auto_confirm_push: false }` answered `Yes` interactively.
    let ws_interactive = build_mixed_remote_ws();
    let yes_provider = InteractiveYesProvider {
        prompts: Mutex::new(Vec::new()),
    };
    let rep_interactive = run_deploy(
        ws_interactive.root(),
        &DeployOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::Direct {
                auto_confirm_push: false,
            },
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &yes_provider,
    )
    .expect("interactive yes deploy");

    let prompts = yes_provider.prompts.lock().expect("lock");
    assert_eq!(prompts.len(), 1, "expected 1 push prompt: {prompts:?}");

    for (label, ws, rep) in [
        ("auto_confirm", &ws_auto, &rep_auto),
        ("interactive_yes", &ws_interactive, &rep_interactive),
    ] {
        assert_eq!(rep.exit_code, 0, "{label} failed: {rep:?}");
        assert_eq!(rep.status, OverallStatus::Succeeded, "{label} status");

        let r_remote = rep
            .repos
            .iter()
            .find(|r| r.name == "with_remote")
            .expect("with_remote report");
        assert_eq!(r_remote.action, RepoAction::Merged, "{label} with_remote");
        assert_eq!(
            r_remote.push_status,
            PushStatus::Pushed,
            "{label} with_remote push_status"
        );
        let bare = ws.bare_remote_path("with_remote").expect("bare");
        assert_eq!(
            bare_rev_parse(bare, "refs/heads/prod"),
            ws.repo("with_remote")
                .expect("with_remote")
                .rev_parse("refs/heads/prod")
                .expect("local prod")
                .as_str(),
            "{label} remote prod updated"
        );

        let r_local = rep
            .repos
            .iter()
            .find(|r| r.name == "local_repo")
            .expect("local_repo report");
        assert_eq!(r_local.action, RepoAction::Merged, "{label} local_repo");
        assert_eq!(
            r_local.push_status,
            PushStatus::SkippedNoRemote,
            "{label} local_repo push_status must consistently be SkippedNoRemote"
        );
    }
}

#[test]
fn always_pushes_only_synchronized_eligible_targets_and_pins_approval() {
    let ws = MockWorkspace::builder()
        .with_repos(["base", "missing"])
        .build()
        .unwrap();
    let config = ws
        .write_default_config_v5("master", &["master", "test"])
        .unwrap();
    let original = fs::read_to_string(&config).unwrap();
    fs::write(&config, original.replace("only_if_ahead", "always")).unwrap();
    for name in ["base", "missing"] {
        setup_branch_pair(&ws, name, "test");
    }
    let base = ws.repo("base").unwrap();
    base.checkout_new_branch("feature/x").unwrap();
    let deploy = |mode| {
        run_deploy(
            ws.root(),
            &DeployOptions {
                from: Some("feature/x".into()),
                to: Some("test".into()),
                mode,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .unwrap()
    };
    let resume = |id| {
        run_resume(
            ws.root(),
            &ResumeOptions {
                run_id: Some(id),
                non_interactive: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .unwrap()
    };
    let preview = deploy(DeployExecutionMode::DryRun);
    assert_eq!(preview.repos[0].action, RepoAction::Planned);
    assert_eq!(preview.repos[1].action, RepoAction::Skipped);
    let local = deploy(DeployExecutionMode::LocalOnly);
    assert_eq!(local.exit_code, 0);
    assert!(!local.checkpoint.unwrap().resumable);
    let assert_push = |report: mogit_core::ExecutionReport| {
        assert_eq!(report.exit_code, 0, "{report:?}");
        let r = &report.repos[0];
        assert_eq!(r.push_status, PushStatus::Pushed);
        assert!(
            r.raw_outputs
                .iter()
                .any(|out| out.label == "push" && out.exit_code == Some(0))
        );
        assert!(r.prev_target_oid.is_some());
        assert_eq!(r.prev_target_oid, r.new_target_oid);
        assert_eq!(report.repos[1].action, RepoAction::Skipped);
        assert!(
            !report.repos[1]
                .raw_outputs
                .iter()
                .any(|out| out.label == "push")
        );
    };
    assert_push(deploy(DeployExecutionMode::Direct {
        auto_confirm_push: true,
    }));
    let prepared = deploy(DeployExecutionMode::Prepare);
    assert!(prepared.checkpoint.unwrap().resumable);
    assert_eq!(
        prepared.repos[0].prev_target_oid,
        prepared.repos[0].new_target_oid
    );
    assert_push(resume(prepared.run_id));

    let prepared = deploy(DeployExecutionMode::Prepare);
    base.checkout("test").unwrap();
    base.commit_file("draft", "draft", "not approved").unwrap();
    base.checkout("feature/x").unwrap();
    let blocked = resume(prepared.run_id);
    assert_eq!(blocked.exit_code, 3, "{blocked:?}");
    assert!(
        !blocked.repos[0]
            .raw_outputs
            .iter()
            .any(|out| out.label == "push")
    );
}
