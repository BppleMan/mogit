use git_wrapper::{InProgressOp, ProcessGitRunner};
use mgit_core::{
    AbortOptions, CoreError, CoreEvent, EventSink, IssueCode, IssueSeverity, MergeMode,
    MergeRunOptions, MissingBranchPolicy, NonInteractiveProvider, NoopEventSink, OverallStatus,
    PushRunOptions, PushStatus, RepoAction, RepoFilter, RestorePolicy, ResumeOptions,
    has_active_resumable_run, load_checkpoint, run_abort, run_merge, run_push, run_resume,
};
use mock_repo::MockWorkspace;
use std::fs;
use std::sync::Mutex;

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

    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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

    let history = fs::read_to_string(ws.root().join(".mgit/history.jsonl")).expect("history");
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

    let blocked = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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

    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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
    let fail_report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature/x".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            missing_branch: Some(MissingBranchPolicy::Fail),
            non_interactive: true,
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
    let skip_report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature/x".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            missing_branch: Some(MissingBranchPolicy::Skip),
            non_interactive: true,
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

    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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

    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("orphan-docs".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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
    let warn_skip = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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
    let cfg_path = ws.root().join(".mgit/config.toml");
    let cfg_fail = fs::read_to_string(&cfg_path).expect("read cfg").replace(
        "no_tree_change = \"warn_skip\"",
        "no_tree_change = \"fail\"",
    );
    fs::write(&cfg_path, cfg_fail).expect("write fail cfg");

    let fail_res = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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

    let merge_res = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("feature".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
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

    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            materialize_conflicts: false,
            non_interactive: true,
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
    let blocked = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            materialize_conflicts: true,
            non_interactive: true,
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
    let paused = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            materialize_conflicts: true,
            non_interactive: true,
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
    let locked_err = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("active resumable run must block new merge");
    assert!(matches!(locked_err, CoreError::WorkspaceLocked { .. }));

    // 3. Running `resume` before resolving still returns exit 2 with remaining conflict files.
    let still_paused = run_resume(
        ws.root(),
        &ResumeOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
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
        &ResumeOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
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

        let paused = run_merge(
            ws.root(),
            &MergeRunOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                push: Some(false),
                materialize_conflicts: true,
                non_interactive: true,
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
            .merge_no_worktree(git_wrapper::NoWorktreeMergeOpts {
                source_ref: "refs/heads/master".to_string(),
                target_branch: "prod".to_string(),
                message: "local unpushed merge".to_string(),
                sign: false,
            })
            .expect("local merge r1");
        assert_ne!(merged.new_target_oid, r1_pre_prod);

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
        let paused = run_merge(
            ws.root(),
            &MergeRunOptions {
                from: Some("master".to_string()),
                to: Some("prod".to_string()),
                push: Some(true),
                no_fetch: true,
                non_interactive: true,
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
    let merge_report = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(false),
            non_interactive: true,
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

    // Step 2: Standalone `push` with NO `--branch` flag!
    // Must auto-discover `prod` from latest.json, push ONLY ahead repos in ascending tier order!
    let sink = RecordingSink::new();
    let push_report = run_push(
        ws.root(),
        &PushRunOptions::default(),
        &ProcessGitRunner,
        &sink,
    )
    .expect("standalone push");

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
    assert_eq!(idle_push.push_status, PushStatus::SkippedUpToDate);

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

    // Step 3: Re-running standalone `push` skips all 4 repos (`OnlyIfAhead`).
    let noop_push = run_push(
        ws.root(),
        &PushRunOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("second noop push");
    assert_eq!(noop_push.exit_code, 0);
    assert_eq!(noop_push.summary.succeeded, 0);
    assert_eq!(noop_push.summary.skipped, 4);
    assert!(
        noop_push
            .repos
            .iter()
            .all(|r| r.push_status == PushStatus::SkippedUpToDate)
    );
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
    let report = run_merge(
        ws.root(),
        &MergeRunOptions {
            filter: RepoFilter::default(),
            flow: Some("prod".to_string()),
            push: Some(true),
            no_fetch: true,
            restore: Some(RestorePolicy::Original),
            non_interactive: true,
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

    let missing_err = run_merge(
        ws.root(),
        &MergeRunOptions {
            non_interactive: true,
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

    let dry = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            dry_run: true,
            no_fetch: true,
            non_interactive: true,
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

    let paused = run_merge(
        ws.root(),
        &MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(true),
            no_fetch: true,
            non_interactive: true,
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
        &ResumeOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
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
