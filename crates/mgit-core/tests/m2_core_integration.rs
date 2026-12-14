use git_wrapper::{MergePreview, ProcessGitRunner, RefRelation};
use mgit_core::{
    CommitOptions, ConfigMigrateOptions, ConfigSource, CoreError, ExecOptions, FetchOptions,
    InitOptions, InteractionError, IssueCode, MissingBranchPolicy, NonInteractiveProvider,
    NoopEventSink, OverallStatus, RenameOptions, RepoAction, RepoFilter, StatusOptions,
    SwitchOptions, WorkspaceLock, common_prefix, load_workspace_config, migrate_legacy_config,
    run_commit, run_config_migrate, run_exec, run_fetch, run_init, run_rename, run_status,
    run_switch, select_repos,
};
use mock_repo::{MockRepo, MockWorkspace, TempWorkspace};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[test]
fn scenario_12_utf8_chinese_branches_and_spaced_filenames() {
    assert_eq!(
        common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]),
        "fs-feature/中文"
    );

    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build workspace");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .checkout_new_branch("fs-feature/中文一")
        .expect("branch 1");
    alpha.create_branch("fs-feature/中文二").expect("branch 2");

    let chinese_spaced_path = "文档 目录/开发 笔记.txt";
    alpha
        .write_file(chinese_spaced_path, "第一行内容\n第二行内容\n")
        .expect("write chinese file");

    // 1. status reports exact unescaped UTF-8 filename with spaces.
    let status_report = run_status(
        ws.root(),
        &StatusOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_status");
    assert_eq!(status_report.exit_code, 0);
    let alpha_status = status_report
        .repos
        .iter()
        .find(|r| r.name == "alpha")
        .expect("alpha report");
    let before = alpha_status.before.as_ref().expect("before snap");
    assert_eq!(before.branch.as_deref(), Some("fs-feature/中文一"));
    assert!(before.dirty);
    assert!(
        before.dirty_files.iter().any(|p| p == chinese_spaced_path),
        "expected exact UTF-8 path in {:?}",
        before.dirty_files
    );

    // 2. commit explicitly stages and commits the UTF-8 spaced path.
    let mut files_by_repo = BTreeMap::new();
    files_by_repo.insert("alpha".to_string(), vec![chinese_spaced_path.to_string()]);
    let commit_report = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "feat: 添加中文空格文件".to_string(),
            files_by_repo,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_commit");
    assert_eq!(commit_report.exit_code, 0);
    assert_eq!(commit_report.status, OverallStatus::Succeeded);
    let alpha_commit = commit_report
        .repos
        .iter()
        .find(|r| r.name == "alpha")
        .expect("alpha commit");
    assert_eq!(alpha_commit.action, RepoAction::Committed);
    assert!(!alpha_commit.after.as_ref().expect("after").dirty);
    let beta_commit = commit_report
        .repos
        .iter()
        .find(|r| r.name == "beta")
        .expect("beta commit");
    assert_eq!(beta_commit.action, RepoAction::Skipped);

    // 3. rename renames both Chinese branches cleanly using UTF-8 prefix replacement.
    let rename_report = run_rename(
        ws.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec![
                "fs-feature/中文一".to_string(),
                "fs-feature/中文二".to_string(),
            ],
            from_prefix: Some("fs-feature/中文".to_string()),
            to_prefix: Some("release/版本".to_string()),
            delete_remote: false,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run_rename");
    assert_eq!(rename_report.exit_code, 0);
    assert_eq!(rename_report.status, OverallStatus::Succeeded);

    let git_alpha = alpha.open_git_repo().expect("open alpha");
    let branches = git_alpha.list_local_branches().expect("list branches");
    assert!(branches.contains(&"release/版本一".to_string()));
    assert!(branches.contains(&"release/版本二".to_string()));
    assert!(!branches.contains(&"fs-feature/中文一".to_string()));
    assert!(!branches.contains(&"fs-feature/中文二".to_string()));
}

#[test]
fn scenario_13_legacy_v0_to_v4_readonly_and_explicit_migrate_write() {
    let cases = ["V0", "V1", "V2", "V3", "V4"];
    for version_tag in cases {
        let ws = MockWorkspace::builder()
            .with_repos(["svc-a", "svc-b"])
            .with_bare_remotes(false)
            .build()
            .expect("build ws");

        let config_path = match version_tag {
            "V0" => ws.write_legacy_config_v0("master", "prod").expect("v0"),
            "V1" => ws
                .write_legacy_config_v1("master", "prod", &["master", "prod"])
                .expect("v1"),
            "V2" => ws
                .write_legacy_config_v2(
                    "master",
                    "prod",
                    &["master", "prod"],
                    Some("feat/old"),
                    Some("test"),
                )
                .expect("v2"),
            "V3" => ws
                .write_legacy_config_v3(
                    "master",
                    "prod",
                    &["master", "prod", "uat"],
                    Some("feat/old"),
                    Some("test"),
                )
                .expect("v3"),
            "V4" => ws
                .write_legacy_config_v4(
                    "master",
                    "prod",
                    &["master", "prod", "uat"],
                    &["feat/a", "feat/b", "feat/a"],
                    Some("feat/a"),
                    Some("test"),
                )
                .expect("v4"),
            _ => unreachable!(),
        };

        let original_bytes = fs::read(&config_path).expect("read original");
        let original_mtime = fs::metadata(&config_path)
            .expect("meta")
            .modified()
            .expect("mtime");

        let loaded = load_workspace_config(ws.root()).expect("load legacy");
        assert!(matches!(
            loaded.source,
            ConfigSource::LegacyRoot { ref legacy_version, .. } if legacy_version == version_tag
        ));
        assert_eq!(loaded.config.version, 5);
        assert_eq!(loaded.config.workspace.main, "master");
        assert_eq!(loaded.config.repos.len(), 2);
        assert_eq!(loaded.config.flows["prod"].steps.len(), 1);
        assert_eq!(loaded.config.flows["prod"].steps[0].from, "master");
        assert_eq!(loaded.config.flows["prod"].steps[0].to, "prod");
        if version_tag == "V4" {
            assert_eq!(loaded.config.state.used_branches, vec!["feat/a", "feat/b"]);
            assert_eq!(loaded.config.state.last_source.as_deref(), Some("feat/a"));
            assert_eq!(loaded.config.state.last_target.as_deref(), Some("test"));
        }

        // Read-only status & preview migrate MUST NOT modify config.toml or create .mgit/.
        let st = run_status(
            ws.root(),
            &StatusOptions::default(),
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("status on legacy");
        assert_eq!(st.exit_code, 0);

        let preview_report = run_config_migrate(
            ws.root(),
            &ConfigMigrateOptions { write: false },
            &NoopEventSink,
        )
        .expect("preview migrate");
        assert_eq!(preview_report.exit_code, 0);
        assert_eq!(preview_report.status, OverallStatus::Planned);
        assert_eq!(fs::read(&config_path).expect("read after"), original_bytes);
        assert_eq!(
            fs::metadata(&config_path)
                .expect("meta after")
                .modified()
                .expect("mtime after"),
            original_mtime
        );
        assert!(
            !ws.root().join(".mgit").exists(),
            ".mgit must NOT be created for read-only status/migrate preview ({version_tag})"
        );

        // Explicit --write creates .mgit/config.toml (V5) and backs up config.toml -> config.toml.bak.
        let write_report = run_config_migrate(
            ws.root(),
            &ConfigMigrateOptions { write: true },
            &NoopEventSink,
        )
        .expect("write migrate");
        assert_eq!(write_report.exit_code, 0);
        assert_eq!(write_report.status, OverallStatus::Succeeded);

        let dot_mgit_config = ws.root().join(".mgit").join("config.toml");
        let backup_path = ws.root().join("config.toml.bak");
        assert!(dot_mgit_config.is_file());
        assert!(backup_path.is_file());
        assert!(!config_path.exists());
        assert_eq!(fs::read(&backup_path).expect("read backup"), original_bytes);

        let v5_raw = fs::read_to_string(&dot_mgit_config).expect("read v5");
        assert!(v5_raw.contains("version = 5"));
        assert!(!v5_raw.contains("project_dir"));

        let reloaded = load_workspace_config(ws.root()).expect("reload v5");
        assert!(matches!(reloaded.source, ConfigSource::DotMgit(_)));
        assert_eq!(reloaded.config.version, 5);

        let second = migrate_legacy_config(ws.root(), true).expect("already v5");
        assert!(second.already_v5);
        assert!(!second.wrote_files);
    }

    // Also verify read-only loading of the repository's own legacy V4 config.toml.
    let mgit_repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let root_config_path = mgit_repo_root.join("config.toml");
    let before_bytes = fs::read(&root_config_path).expect("read repo config.toml");
    let loaded_self = load_workspace_config(mgit_repo_root).expect("load repo legacy V4 config");
    assert!(matches!(
        loaded_self.source,
        ConfigSource::LegacyRoot {
            ref legacy_version,
            ..
        } if legacy_version == "V4"
    ));
    assert_eq!(loaded_self.config.workspace.main, "main");
    assert_eq!(fs::read(&root_config_path).expect("re-read"), before_bytes);
}

#[test]
fn scenario_14_workspace_lock_contention() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let lock = WorkspaceLock::acquire(ws.root()).expect("acquire primary lock");

    let err_acquire = WorkspaceLock::acquire(ws.root()).expect_err("contending acquire must fail");
    assert!(matches!(err_acquire, CoreError::WorkspaceLocked { .. }));

    let err_check =
        WorkspaceLock::check_unlocked_if_exists(ws.root()).expect_err("check must see lock");
    assert!(matches!(err_check, CoreError::WorkspaceLocked { .. }));

    // Contending fetch and switch --dry-run must both fail with WorkspaceLocked.
    let err_fetch = run_fetch(
        ws.root(),
        &FetchOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect_err("fetch must fail while locked");
    assert!(matches!(err_fetch, CoreError::WorkspaceLocked { .. }));

    let err_switch_dry = run_switch(
        ws.root(),
        &SwitchOptions {
            filter: RepoFilter::default(),
            branch: Some("master".to_string()),
            missing_branch: None,
            dry_run: true,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("dry-run switch must detect existing lock");
    assert!(matches!(err_switch_dry, CoreError::WorkspaceLocked { .. }));

    drop(lock);

    // Once released, operations succeed cleanly.
    let ok_fetch = run_fetch(
        ws.root(),
        &FetchOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("fetch succeeds after unlock");
    assert_eq!(ok_fetch.exit_code, 0);
}

#[test]
fn topology_depends_on_tier_derivation_and_cycle_rejection() {
    let ws = MockWorkspace::builder()
        .with_repos(["app", "service", "core"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");

    ws.write_config_v5(
        r#"
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master"]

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

[profiles.default]
include_tags = ["default"]
"#,
    )
    .expect("write v5");

    let loaded = load_workspace_config(ws.root()).expect("load");
    let selected = select_repos(&loaded, &RepoFilter::default()).expect("select");
    let ordered: Vec<(&str, u32)> = selected
        .iter()
        .map(|r| (r.config.name.as_str(), r.effective_push_tier))
        .collect();
    assert_eq!(ordered, vec![("core", 0), ("service", 1), ("app", 2)]);

    // Status preserves topological tier order.
    let st = run_status(
        ws.root(),
        &StatusOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("status");
    let names: Vec<&str> = st.repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["core", "service", "app"]);

    // Cycle is rejected.
    ws.write_config_v5(
        r#"
version = 5

[[repos]]
name = "a"
path = "app"
depends_on = ["b"]

[[repos]]
name = "b"
path = "service"
depends_on = ["a"]
"#,
    )
    .expect("write cyclic");
    let cyclic_loaded = load_workspace_config(ws.root()).expect("load cyclic");
    assert!(matches!(
        select_repos(&cyclic_loaded, &RepoFilter::default()),
        Err(CoreError::InvalidArguments { .. })
    ));
}

#[test]
fn status_compare_and_fetch_ff_only_respects_protected_branches() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let alpha = ws.repo("alpha").expect("alpha");
    alpha.checkout_new_branch("feature/sync").expect("branch");
    alpha
        .commit_file("feat.txt", "v1\n", "feature v1")
        .expect("commit v1");
    alpha
        .push_set_upstream("origin", "feature/sync")
        .expect("push feature/sync");

    // Status with --compare master reports FastForwardable + Clean preview.
    let st = run_status(
        ws.root(),
        &StatusOptions {
            filter: RepoFilter::default(),
            fetch: false,
            compare: Some("master".to_string()),
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("status compare");
    assert_eq!(st.exit_code, 0);
    let cmp = st.repos[0].compare.as_ref().expect("compare info");
    assert_eq!(cmp.target_ref, "master");
    assert!(matches!(
        cmp.relation,
        RefRelation::FastForwardable { ahead: 1 }
    ));
    assert!(matches!(cmp.preview, Some(MergePreview::Clean { .. })));

    // Advance BOTH remote master (protected) and remote feature/sync (non-protected).
    let local_master_before = alpha.rev_parse("refs/heads/master").expect("local master");
    let _remote_master_new = ws
        .advance_remote_branch("alpha", "master", "remote_master.txt", "m2\n", "master m2")
        .expect("advance master");
    let remote_feat_new = ws
        .advance_remote_branch(
            "alpha",
            "feature/sync",
            "remote_feat.txt",
            "f2\n",
            "feat f2",
        )
        .expect("advance feat");

    // Run fetch --ff-only.
    let fetch_report = run_fetch(
        ws.root(),
        &FetchOptions {
            filter: RepoFilter::default(),
            remote: None,
            ff_only: true,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_fetch");
    assert_eq!(fetch_report.exit_code, 0);
    assert_eq!(fetch_report.repos[0].action, RepoAction::Fetched);

    // Non-protected feature/sync MUST be fast-forwarded to remote_feat_new.
    assert_eq!(
        alpha
            .rev_parse("refs/heads/feature/sync")
            .expect("local feat"),
        remote_feat_new
    );
    // Protected master MUST NOT be mutated!
    assert_eq!(
        alpha.rev_parse("refs/heads/master").expect("local master"),
        local_master_before
    );
}

#[test]
fn switch_missing_branch_skip_vs_fail_and_dirty_worktree_guard() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let alpha = ws.repo("alpha").expect("alpha");
    alpha.create_branch("feature/x").expect("create feature/x");

    // Non-interactive without branch arg returns Interaction(NonInteractiveRequired).
    let ni_err = run_switch(
        ws.root(),
        &SwitchOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("non-interactive switch without branch");
    assert!(matches!(
        ni_err,
        CoreError::Interaction(InteractionError::NonInteractiveRequired { .. })
    ));

    // Under missing_branch = fail -> exit 3, zero mutations!
    let fail_report = run_switch(
        ws.root(),
        &SwitchOptions {
            filter: RepoFilter::default(),
            branch: Some("feature/x".to_string()),
            missing_branch: Some(MissingBranchPolicy::Fail),
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("switch fail");
    assert_eq!(fail_report.exit_code, 3);
    assert_eq!(fail_report.status, OverallStatus::Blocked);
    assert_eq!(
        alpha.current_branch().expect("cur").as_deref(),
        Some("master")
    );

    // Under default missing_branch = skip -> alpha switches, beta skipped, V5 state updated.
    let skip_report = run_switch(
        ws.root(),
        &SwitchOptions {
            filter: RepoFilter::default(),
            branch: Some("feature/x".to_string()),
            missing_branch: Some(MissingBranchPolicy::Skip),
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("switch skip");
    assert_eq!(skip_report.exit_code, 0);
    assert_eq!(
        alpha.current_branch().expect("cur").as_deref(),
        Some("feature/x")
    );
    let beta_res = skip_report
        .repos
        .iter()
        .find(|r| r.name == "beta")
        .expect("beta");
    assert_eq!(beta_res.action, RepoAction::Skipped);

    let reloaded = load_workspace_config(ws.root()).expect("reload v5");
    assert_eq!(
        reloaded
            .config
            .state
            .used_branches
            .first()
            .map(String::as_str),
        Some("feature/x")
    );

    // Dirty worktree blocks switching back to master (exit 3, zero switches).
    alpha
        .write_file("dirty.txt", "uncommitted\n")
        .expect("dirty file");
    let dirty_report = run_switch(
        ws.root(),
        &SwitchOptions {
            filter: RepoFilter::default(),
            branch: Some("master".to_string()),
            missing_branch: None,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dirty switch");
    assert_eq!(dirty_report.exit_code, 3);
    assert_eq!(dirty_report.status, OverallStatus::Blocked);
    assert_eq!(
        alpha.current_branch().expect("still feature/x").as_deref(),
        Some("feature/x")
    );
}

#[test]
fn commit_explicit_staging_rejects_wildcards_and_diff_check_conflict_markers() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    // Wildcards and empty arguments rejected.
    for bad in [".", "-A", "--all", "*"] {
        let mut map = BTreeMap::new();
        map.insert("alpha".to_string(), vec![bad.to_string()]);
        let err = run_commit(
            ws.root(),
            &CommitOptions {
                filter: RepoFilter::default(),
                message: "bad".to_string(),
                files_by_repo: map,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect_err("wildcard must be rejected");
        assert!(matches!(err, CoreError::InvalidArguments { .. }));
    }

    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .write_file("keep.txt", "clean content\n")
        .expect("keep");
    alpha
        .write_file("unlisted.txt", "leave me dirty\n")
        .expect("unlisted");

    let mut map = BTreeMap::new();
    map.insert("alpha".to_string(), vec!["keep.txt".to_string()]);
    let ok_report = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "feat: commit only keep.txt".to_string(),
            files_by_repo: map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("selective commit");
    assert_eq!(ok_report.exit_code, 0);
    let alpha_after = alpha.open_git_repo().expect("open").status().expect("st");
    assert_eq!(alpha_after.untracked_files, vec!["unlisted.txt"]);

    // Conflict markers in beta must trigger diff_check -> Blocked (exit 3) with no commit.
    let beta = ws.repo("beta").expect("beta");
    let beta_head_before = beta.head_oid().expect("head before");
    beta.write_file(
        "broken.txt",
        "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feat\n",
    )
    .expect("write markers");

    let mut bad_map = BTreeMap::new();
    bad_map.insert("beta".to_string(), vec!["broken.txt".to_string()]);
    let blocked_report = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "chore: broken".to_string(),
            files_by_repo: bad_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("diff check blocked");
    assert_eq!(blocked_report.exit_code, 3);
    assert_eq!(blocked_report.status, OverallStatus::Blocked);
    let beta_rep = blocked_report
        .repos
        .iter()
        .find(|r| r.name == "beta")
        .expect("beta rep");
    assert_eq!(beta_rep.action, RepoAction::Blocked);
    assert!(
        beta_rep
            .issues
            .iter()
            .any(|i| i.code == IssueCode::DiffCheckFailed)
    );
    assert_eq!(beta.head_oid().expect("head unchanged"), beta_head_before);
}

#[test]
fn rename_enforces_protected_branch_guardrail() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    let blocked = run_rename(
        ws.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec!["master".to_string()],
            from_prefix: Some("mas".to_string()),
            to_prefix: Some("old-mas".to_string()),
            delete_remote: false,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("protected rename");
    assert_eq!(blocked.exit_code, 3);
    assert_eq!(blocked.status, OverallStatus::Blocked);
    assert!(
        blocked
            .issues
            .iter()
            .any(|i| i.code == IssueCode::ProtectedBranchBlocked)
    );

    let alpha_branches = ws
        .repo("alpha")
        .expect("alpha")
        .open_git_repo()
        .expect("open")
        .list_local_branches()
        .expect("branches");
    assert!(alpha_branches.contains(&"master".to_string()));
}

#[test]
fn init_scans_workspace_and_refuses_overwrite() {
    let tmp = TempWorkspace::new().expect("tmp");
    let root = fs::canonicalize(tmp.root()).expect("canonical");

    let repo_a = MockRepo::init(root.join("svc-a"), "main").expect("init a");
    repo_a
        .commit_file("a.txt", "a\n", "init a")
        .expect("commit a");
    let repo_b = MockRepo::init(root.join("svc-b"), "main").expect("init b");
    repo_b
        .commit_file("b.txt", "b\n", "init b")
        .expect("commit b");

    let init_report = run_init(
        &root,
        &InitOptions {
            scan: true,
            main_branch: None,
            protected: Vec::new(),
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_init");
    assert_eq!(init_report.exit_code, 0);
    assert_eq!(init_report.repos.len(), 2);

    let loaded = load_workspace_config(&root).expect("load generated v5");
    assert_eq!(loaded.config.version, 5);
    assert_eq!(loaded.config.workspace.main, "main");
    let rel_paths: Vec<String> = loaded
        .config
        .repos
        .iter()
        .map(|r| r.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(rel_paths, vec!["svc-a", "svc-b"]);

    // Second init refuses overwrite.
    let overwrite_err = run_init(
        &root,
        &InitOptions {
            scan: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect_err("must refuse overwrite");
    assert!(matches!(overwrite_err, CoreError::InvalidArguments { .. }));

    // Single-repo root `.` discovery works as well.
    let single_tmp = TempWorkspace::new().expect("single tmp");
    let single_root = fs::canonicalize(single_tmp.root()).expect("canonical single");
    let single_repo = MockRepo::init(&single_root, "main").expect("init single");
    single_repo
        .commit_file("README.md", "hi\n", "init")
        .expect("commit");
    let single_report = run_init(
        &single_root,
        &InitOptions {
            scan: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("single init");
    assert_eq!(single_report.repos.len(), 1);
    let single_loaded = load_workspace_config(&single_root).expect("load single");
    assert_eq!(single_loaded.config.repos[0].path, Path::new("."));
}

#[test]
fn exec_runs_argv_and_shell_deterministically_and_propagates_nonzero_exit() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta", "gamma"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    // argv mode
    let ok = run_exec(
        ws.root(),
        &ExecOptions {
            filter: RepoFilter::default(),
            shell: false,
            cmd: vec!["pwd".to_string()],
            timeout_secs: None,
            dry_run: false,
        },
        &NoopEventSink,
    )
    .expect("exec pwd");
    assert_eq!(ok.exit_code, 0);
    assert_eq!(ok.status, OverallStatus::Succeeded);
    let names: Vec<&str> = ok.repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
    for r in &ok.repos {
        assert_eq!(r.action, RepoAction::Executed);
        assert!(r.raw_outputs[0].stdout.trim().ends_with(&r.name));
    }

    // shell mode where beta exits non-zero
    let failed = run_exec(
        ws.root(),
        &ExecOptions {
            filter: RepoFilter::default(),
            shell: true,
            cmd: vec![
                "case $(basename \"$PWD\") in beta) echo boom >&2; exit 7 ;; *) echo ok ;; esac"
                    .to_string(),
            ],
            timeout_secs: None,
            dry_run: false,
        },
        &NoopEventSink,
    )
    .expect("exec shell");
    assert_eq!(failed.exit_code, 1);
    assert_eq!(failed.status, OverallStatus::Failed);
    let beta = failed
        .repos
        .iter()
        .find(|r| r.name == "beta")
        .expect("beta");
    assert_eq!(beta.action, RepoAction::Failed);
    assert_eq!(beta.raw_outputs[0].exit_code, Some(7));
    assert!(beta.raw_outputs[0].stderr.contains("boom"));
}

#[test]
fn selective_commit_preserves_unrelated_prestaged_files_and_reports_exact_commit() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let alpha = ws.repo("alpha").expect("alpha");
    alpha
        .write_file("pre-staged.txt", "keep staged\n")
        .expect("write pre-staged");
    alpha.stage(&["pre-staged.txt"]).expect("stage pre-staged");
    alpha
        .write_file("requested.txt", "only commit this\n")
        .expect("write requested");

    let mut files_by_repo = BTreeMap::new();
    files_by_repo.insert("alpha".to_string(), vec!["requested.txt".to_string()]);

    let report = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "feat: selective commit".to_string(),
            files_by_repo,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("commit");

    assert_eq!(report.exit_code, 0);
    assert_eq!(report.repos[0].action, RepoAction::Committed);
    assert_eq!(report.repos[0].changed_files, vec!["requested.txt"]);

    // Verify commit actually contains ONLY requested.txt.
    let committed_files = alpha
        .run_git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])
        .expect("diff-tree");
    assert_eq!(committed_files.stdout.trim(), "requested.txt");

    // Verify pre-staged.txt is STILL staged in the index!
    let after_st = alpha.open_git_repo().expect("open").status().expect("st");
    assert_eq!(after_st.staged_files, vec!["pre-staged.txt"]);
}

#[test]
fn root_repo_dot_path_ignores_mgit_lock_and_runs_while_blocking_dirty_user_files() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root_repo = mock_repo::MockRepo::init(dir.path(), "master").expect("init root");
    root_repo
        .write_file(
            ".mgit/config.toml",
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
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[[repos]]
name = "root"
path = "."
tags = ["default"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
        )
        .expect("write v5");
    root_repo.stage(&[".mgit/config.toml"]).expect("stage cfg");
    root_repo
        .run_git(&["commit", "-m", "add mgit config"])
        .expect("commit cfg");
    root_repo.create_branch("prod").expect("prod");
    root_repo
        .commit_file("app.rs", "pub fn ok() {}\n", "feat app")
        .expect("commit app");
    root_repo.checkout("prod").expect("checkout prod");

    // Clean root repo on `prod` (worktree merge) MUST NOT be blocked by `.mgit/lock` created by mgit!
    let ok = mgit_core::run_merge(
        dir.path(),
        &mgit_core::MergeRunOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            push: Some(false),
            no_fetch: true,
            non_interactive: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge root repo");
    assert_eq!(ok.exit_code, 0, "report: {ok:?}");
    assert_eq!(ok.repos[0].action, RepoAction::Merged);

    // Dirty user file MUST still block switch!
    root_repo
        .write_file("user_edit.txt", "uncommitted\n")
        .expect("write user file");
    let blocked = run_switch(
        dir.path(),
        &SwitchOptions {
            branch: Some("master".to_string()),
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("switch blocked");
    assert_eq!(blocked.exit_code, 3);
    assert_eq!(blocked.repos[0].action, RepoAction::Blocked);
}

#[test]
fn machine_mode_status_does_not_double_scan_for_workspace_ready() {
    use git_wrapper::{GitError, GitInvocation, GitOutput, GitRunner};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRunner {
        status_calls: AtomicUsize,
        rev_parse_open_calls: AtomicUsize,
    }
    impl GitRunner for CountingRunner {
        fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
            if invocation.args.first().and_then(|s| s.to_str()) == Some("status") {
                self.status_calls.fetch_add(1, Ordering::Relaxed);
            }
            if invocation.args.first().and_then(|s| s.to_str()) == Some("rev-parse")
                && invocation
                    .args
                    .iter()
                    .any(|s| s.to_str() == Some("--show-toplevel"))
            {
                self.rev_parse_open_calls.fetch_add(1, Ordering::Relaxed);
            }
            ProcessGitRunner.run(invocation)
        }
    }

    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let runner = CountingRunner {
        status_calls: AtomicUsize::new(0),
        rev_parse_open_calls: AtomicUsize::new(0),
    };
    let report = run_status(
        ws.root(),
        &StatusOptions::default(),
        &runner,
        &NoopEventSink,
    )
    .expect("status");
    assert_eq!(report.exit_code, 0);
    assert_eq!(
        runner.status_calls.load(Ordering::Relaxed),
        2,
        "2 repos in machine mode should invoke `git status` exactly once per repo"
    );
    assert_eq!(
        runner.rev_parse_open_calls.load(Ordering::Relaxed),
        2,
        "2 repos in machine mode should invoke `git rev-parse --show-toplevel` exactly once per repo"
    );
}

#[test]
fn rename_delete_remote_blocks_unmerged_remote_commits_and_pushes_before_lease_delete() {
    // Subcase A: Remote old branch has unmerged commit from another clone -> Blocked (exit 3).
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master"])
            .expect("write v5");
        let api = ws.repo("api").expect("api");
        api.checkout_new_branch("old/feat")
            .expect("create old/feat");
        api.commit_file("a.txt", "local\n", "local commit")
            .expect("commit local");
        api.push_set_upstream("origin", "old/feat")
            .expect("push old/feat");

        // Colleague pushes an extra commit to remote `old/feat`.
        ws.advance_remote_branch(
            "api",
            "old/feat",
            "colleague.txt",
            "unmerged\n",
            "colleague commit",
        )
        .expect("advance remote old/feat");

        let blocked = run_rename(
            ws.root(),
            &RenameOptions {
                filter: RepoFilter::default(),
                branches: vec!["old/feat".to_string()],
                from_prefix: Some("old/".to_string()),
                to_prefix: Some("new/".to_string()),
                delete_remote: true,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("run_rename blocked");

        assert_eq!(blocked.exit_code, 3, "report: {blocked:?}");
        assert_eq!(blocked.status, OverallStatus::Blocked);
        assert_eq!(blocked.repos[0].action, RepoAction::Blocked);
        // Both local and remote `old/feat` remain intact.
        assert_eq!(
            api.current_branch().expect("cur").as_deref(),
            Some("old/feat")
        );
        let git = api.open_git_repo().expect("open");
        assert!(
            git.ls_remote_head("origin", "old/feat")
                .expect("ls")
                .is_some()
        );
    }

    // Subcase B: Remote old branch is an ancestor of local -> pushes `new/feat` and deletes `old/feat`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master"])
            .expect("write v5");
        let api = ws.repo("api").expect("api");
        api.checkout_new_branch("old/feat")
            .expect("create old/feat");
        api.commit_file("a.txt", "v1\n", "v1").expect("v1");
        api.push_set_upstream("origin", "old/feat")
            .expect("push old/feat");
        let local_new_oid = api
            .commit_file("b.txt", "v2\n", "v2")
            .expect("commit local ahead");

        let ok = run_rename(
            ws.root(),
            &RenameOptions {
                filter: RepoFilter::default(),
                branches: vec!["old/feat".to_string()],
                from_prefix: Some("old/".to_string()),
                to_prefix: Some("new/".to_string()),
                delete_remote: true,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("run_rename ok");

        assert_eq!(ok.exit_code, 0, "report: {ok:?}");
        assert_eq!(ok.repos[0].action, RepoAction::Renamed);
        let git = api.open_git_repo().expect("open");
        assert_eq!(
            git.ls_remote_head("origin", "new/feat").expect("ls new"),
            Some(local_new_oid)
        );
        assert_eq!(
            git.ls_remote_head("origin", "old/feat").expect("ls old"),
            None
        );
    }
}

#[test]
fn exclude_filter_trims_whitespace_and_rejects_unknown_repo_names() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api", "gateway"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let loaded = load_workspace_config(ws.root()).expect("load");

    // Whitespace around comma-separated names must trim cleanly.
    let selected = select_repos(
        &loaded,
        &RepoFilter {
            profile: None,
            repos: Vec::new(),
            exclude: vec![" core ".to_string(), " gateway".to_string()],
        },
    )
    .expect("select trimmed exclude");
    let names: Vec<&str> = selected.iter().map(|r| r.config.name.as_str()).collect();
    assert_eq!(names, vec!["api"]);

    // Typo in --exclude must fail with InvalidArguments instead of silently running on all repos.
    let err = select_repos(
        &loaded,
        &RepoFilter {
            profile: None,
            repos: Vec::new(),
            exclude: vec!["nonexistent".to_string()],
        },
    )
    .expect_err("unknown exclude must fail");
    assert!(matches!(err, CoreError::InvalidArguments { .. }));
}

#[test]
fn selective_commit_validates_scope_normalizes_paths_handles_renames_and_rolls_back_conflict_markers()
 {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let alpha = ws.repo("alpha").expect("alpha");
    let beta = ws.repo("beta").expect("beta");

    alpha
        .commit_file("old.txt", "hello\n", "add old.txt")
        .expect("old");
    alpha
        .commit_file("rm.txt", "bye\n", "add rm.txt")
        .expect("rm");
    beta.write_file("beta.txt", "beta\n").expect("write beta");

    // 1. Reject repo keys excluded by filter (--repos alpha, map mentions beta).
    let mut excluded_map = BTreeMap::new();
    excluded_map.insert("beta".to_string(), vec!["beta.txt".to_string()]);
    let err_scope = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            message: "bad scope".to_string(),
            files_by_repo: excluded_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect_err("must reject excluded repo in files_by_repo");
    assert!(matches!(err_scope, CoreError::InvalidArguments { .. }));

    // 2. Reject `.` / `./.` / `..` paths.
    for bad in [".", "./.", "../beta/beta.txt"] {
        let mut bad_map = BTreeMap::new();
        bad_map.insert("alpha".to_string(), vec![bad.to_string()]);
        let err = run_commit(
            ws.root(),
            &CommitOptions {
                filter: RepoFilter::default(),
                message: "bad path".to_string(),
                files_by_repo: bad_map,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect_err("must reject invalid path");
        assert!(
            matches!(err, CoreError::InvalidArguments { .. }),
            "bad={bad}"
        );
    }

    // 3. Conflict marker file fails diff --check AND rolls back any newly staged paths!
    alpha
        .write_file("clean.txt", "clean content\n")
        .expect("write clean");
    alpha
        .write_file(
            "bad_marker.txt",
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feat\n",
        )
        .expect("write markers");
    let mut marker_map = BTreeMap::new();
    marker_map.insert(
        "alpha".to_string(),
        vec!["./clean.txt".to_string(), "bad_marker.txt".to_string()],
    );
    let marker_rep = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            message: "should block markers".to_string(),
            files_by_repo: marker_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("marker report");
    assert_eq!(marker_rep.exit_code, 3);
    assert_eq!(marker_rep.status, OverallStatus::Blocked);
    let alpha_git = alpha.open_git_repo().expect("open alpha");
    assert!(
        alpha_git.status().expect("st").staged_files.is_empty(),
        "failed commit must not leave clean.txt or bad_marker.txt staged"
    );
    fs::remove_file(alpha.path().join("bad_marker.txt")).expect("rm marker");

    // 4. `git mv old.txt new.txt` + `git rm rm.txt` + `./clean.txt` + absolute path commit cleanly!
    alpha
        .run_git(&["mv", "old.txt", "new.txt"])
        .expect("git mv");
    alpha.run_git(&["rm", "rm.txt"]).expect("git rm");
    alpha
        .write_file("abs.txt", "absolute\n")
        .expect("write abs");
    let abs_path = alpha.path().join("abs.txt").to_string_lossy().into_owned();

    let mut ok_map = BTreeMap::new();
    ok_map.insert(
        "alpha".to_string(),
        vec![
            "new.txt".to_string(),
            "rm.txt".to_string(),
            "./clean.txt".to_string(),
            abs_path,
        ],
    );
    let ok_rep = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            message: "commit rename, delete, normalized paths".to_string(),
            files_by_repo: ok_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("ok commit");
    assert_eq!(ok_rep.exit_code, 0, "ok_rep: {ok_rep:?}");
    assert_eq!(ok_rep.repos[0].action, RepoAction::Committed);

    // Everything requested (including old.txt deletion from git mv) must be committed cleanly.
    let st_final = alpha_git.status().expect("final status");
    assert!(!st_final.is_dirty(), "leftover dirty state: {st_final:?}");
}

#[test]
fn round2_finding_4_empty_repos_exclude_and_unknown_default_profile_fail() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let loaded = load_workspace_config(ws.root()).expect("load");

    for bad_repos in [vec![""], vec![","], vec![" "], vec!["core,"]] {
        let err = select_repos(
            &loaded,
            &RepoFilter {
                repos: bad_repos.into_iter().map(String::from).collect(),
                ..Default::default()
            },
        )
        .expect_err("empty --repos must fail");
        assert!(matches!(err, CoreError::InvalidArguments { .. }));
    }

    for bad_excl in [vec![""], vec![","], vec![" "]] {
        let err = select_repos(
            &loaded,
            &RepoFilter {
                exclude: bad_excl.into_iter().map(String::from).collect(),
                ..Default::default()
            },
        )
        .expect_err("empty --exclude must fail");
        assert!(matches!(err, CoreError::InvalidArguments { .. }));
    }

    // Unknown `default_profile` in config must fail instead of silently selecting all repos.
    let cfg_path = ws.root().join(".mgit/config.toml");
    let orig = fs::read_to_string(&cfg_path).expect("read cfg");
    fs::write(
        &cfg_path,
        orig.replace(
            "default_profile = \"default\"",
            "default_profile = \"typo\"",
        ),
    )
    .expect("write bad default_profile");
    let bad_loaded = load_workspace_config(ws.root()).expect("load bad");
    let err = select_repos(&bad_loaded, &RepoFilter::default())
        .expect_err("unknown default_profile must fail");
    assert!(matches!(err, CoreError::InvalidArguments { .. }));
}

#[test]
fn round2_finding_8_commit_pre_commit_hook_globs_work_while_brackets_stay_literal() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["web"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let web = ws.repo("web").expect("web");

    // Install pre-commit hook using wildcard glob `'*.js'` to reject `debugger`.
    let hook = web.path().join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        r#"#!/bin/sh
files=$(git diff --cached --name-only -- '*.js')
if [ -n "$files" ]; then
  if git grep -q 'debugger' -- '*.js'; then
    echo 'blocked: debugger found in js file' >&2
    exit 1
  fi
fi
exit 0
"#,
    )
    .expect("write pre-commit");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    web.write_file("src/app.js", "function run() { debugger; }\n")
        .expect("write app.js");
    let mut bad_map = BTreeMap::new();
    bad_map.insert("web".to_string(), vec!["src/app.js".to_string()]);
    let blocked = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "try debugger".to_string(),
            files_by_repo: bad_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_commit");
    assert_eq!(
        blocked.exit_code, 1,
        "hook must reject debugger: {blocked:?}"
    );
    assert!(
        blocked.repos[0]
            .issues
            .iter()
            .any(|i| i.message.contains("debugger found in js file")),
        "issues: {:?}",
        blocked.repos[0].issues
    );

    // Bracket file `pages/[id].tsx` still commits literally without touching `pages/i.tsx`.
    web.write_file("pages/[id].tsx", "export default 1;\n")
        .expect("write bracket");
    web.write_file("pages/i.tsx", "export default 2;\n")
        .expect("write i");
    let mut lit_map = BTreeMap::new();
    lit_map.insert("web".to_string(), vec!["pages/[id].tsx".to_string()]);
    let ok = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "add bracket page".to_string(),
            files_by_repo: lit_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("commit literal");
    assert_eq!(ok.exit_code, 0, "ok: {ok:?}");
    let st = web.open_git_repo().expect("open").status().expect("st");
    assert!(st.untracked_files.contains(&"pages/i.tsx".to_string()));
}

#[test]
fn round2_finding_9_commit_does_not_commit_unlisted_new_file_at_git_mv_old_path() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let api = ws.repo("api").expect("api");
    api.commit_file("settings.env", "TEMPLATE=1\n", "add template")
        .expect("commit template");

    // Rename settings.env -> settings.env.example, then create a brand new secret settings.env!
    api.run_git(&["mv", "settings.env", "settings.env.example"])
        .expect("git mv");
    api.write_file("settings.env", "DB_PASSWORD=super_secret\n")
        .expect("write secret");

    let mut files = BTreeMap::new();
    files.insert("api".to_string(), vec!["settings.env.example".to_string()]);
    let rep = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "add example env".to_string(),
            files_by_repo: files,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("commit");
    assert_eq!(rep.exit_code, 0, "rep: {rep:?}");

    // The secret `DB_PASSWORD=super_secret` MUST NOT be in HEAD!
    let show = api.run_git(&["show", "HEAD"]).expect("git show HEAD");
    assert!(
        !show.stdout.contains("super_secret"),
        "unlisted secret settings.env was committed!\n{}",
        show.stdout
    );
}

#[test]
fn round2_finding_14_exec_scrubs_git_dir_rejects_subdir_and_honors_optional_timeout() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    // 1. Optional `--timeout 1` terminates `sleep 10` quickly (~1s).
    let start = std::time::Instant::now();
    let timed = run_exec(
        ws.root(),
        &ExecOptions {
            filter: RepoFilter::default(),
            shell: true,
            cmd: vec!["sleep 10".to_string()],
            timeout_secs: Some(1),
            dry_run: false,
        },
        &NoopEventSink,
    )
    .expect("exec timeout");
    assert_eq!(timed.exit_code, 1);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "exec --timeout 1 took too long: {:?}",
        start.elapsed()
    );
    assert!(
        timed.repos[0]
            .issues
            .iter()
            .any(|i| i.message.contains("timed out after 1s")),
        "issues: {:?}",
        timed.repos[0].issues
    );

    // 2. Non-repo subdirectory configured in config fails cleanly instead of running in outer repo.
    let sub = ws.repo("api").expect("api").path().join("src");
    fs::create_dir_all(&sub).expect("mkdir src");
    let cfg_path = ws.root().join(".mgit/config.toml");
    let mut cfg = fs::read_to_string(&cfg_path).expect("read cfg");
    cfg.push_str("\n[[repos]]\nname = \"ghost\"\npath = \"api/src\"\ntags = [\"default\"]\n");
    fs::write(&cfg_path, cfg).expect("write cfg");

    let ghost_res = run_exec(
        ws.root(),
        &ExecOptions {
            filter: RepoFilter {
                repos: vec!["ghost".to_string()],
                ..Default::default()
            },
            shell: false,
            cmd: vec!["pwd".to_string()],
            timeout_secs: None,
            dry_run: false,
        },
        &NoopEventSink,
    )
    .expect("exec ghost");
    assert_eq!(ghost_res.exit_code, 1);
    assert_eq!(ghost_res.repos[0].action, RepoAction::Failed);
}

#[cfg(unix)]
#[test]
fn round3_p1_12_commit_rename_ignores_dangling_excluded_symlink_at_old_path() {
    use std::os::unix::fs::symlink;

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let api = ws.repo("api").expect("api");
    api.commit_file("f", "orig\n", "add f").expect("commit f");

    // Rename `f` -> `new.js`, ignore `/f`, and place a dangling symlink at `f`.
    api.run_git(&["mv", "f", "new.js"]).expect("git mv");
    let exclude = api.path().join(".git/info/exclude");
    fs::write(&exclude, "/f\n").expect("write exclude");
    symlink("missing", api.path().join("f")).expect("create dangling symlink");

    let mut files = BTreeMap::new();
    files.insert("api".to_string(), vec!["new.js".to_string()]);
    let rep = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "commit renamed file only".to_string(),
            files_by_repo: files,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("commit");
    assert_eq!(rep.exit_code, 0, "rep: {rep:?}");

    let ls_f = api.run_git(&["ls-tree", "HEAD", "f"]).expect("ls-tree f");
    assert!(
        !ls_f.stdout.starts_with("120000"),
        "ignored dangling symlink `f` must not be committed as a symlink:\n{}",
        ls_f.stdout
    );
    let show_names = api
        .run_git(&["show", "--name-status", "--format=", "HEAD"])
        .expect("show --name-status");
    assert!(
        show_names.stdout.contains("new.js") && !show_names.stdout.contains("\tf\n"),
        "commit must only include `new.js`, not unlisted `f`:\n{}",
        show_names.stdout
    );
}

#[test]
fn round3_s3_5_unknown_default_profile_fails_even_without_profiles_table() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    let cfg_path = ws.root().join(".mgit/config.toml");
    fs::create_dir_all(cfg_path.parent().expect("parent")).expect("mkdir .mgit");
    fs::write(
        &cfg_path,
        r#"version = 5

[workspace]
default_profile = "nonexistent"
default_remote = "origin"
main = "master"

[[repos]]
name = "api"
path = "api"
"#,
    )
    .expect("write minimal config without [profiles]");

    let err = run_status(
        ws.root(),
        &StatusOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect_err("unknown default_profile without [profiles] must fail");
    assert!(matches!(err, CoreError::InvalidArguments { .. }), "{err:?}");
}

#[test]
fn commit_preserves_leading_and_trailing_whitespace_filenames() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "init f").expect("commit f");

    a.write_file("f", "not requested\n").expect("modify f");
    a.write_file(" f", "leading\n")
        .expect("write leading space");
    a.write_file("f ", "trailing\n")
        .expect("write trailing space");

    let mut files = BTreeMap::new();
    files.insert("a".to_string(), vec![" f".to_string(), "f ".to_string()]);
    let rep = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "commit spaced filenames".to_string(),
            files_by_repo: files,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_commit");
    assert_eq!(rep.exit_code, 0, "rep: {rep:?}");
    assert_eq!(rep.repos[0].action, RepoAction::Committed);

    assert_eq!(
        a.run_git(&["show", "HEAD:f"]).expect("show f").stdout,
        "base\n"
    );
    assert_eq!(
        a.run_git(&["show", "HEAD: f"]).expect("show ' f'").stdout,
        "leading\n"
    );
    assert_eq!(
        a.run_git(&["show", "HEAD:f "]).expect("show 'f '").stdout,
        "trailing\n"
    );
    assert_eq!(
        fs::read_to_string(a.path().join("f")).expect("read worktree f"),
        "not requested\n"
    );
}

#[test]
fn commit_rollback_preserves_partial_staging_on_diff_check_and_hook_failure() {
    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "init f").expect("commit f");

    // Partial staging on `f`: index has "staged\n", worktree has "not staged\n".
    a.write_file("f", "staged\n").expect("write staged f");
    a.stage(&["f"]).expect("stage f");
    a.write_file("f", "not staged\n").expect("write unstaged f");
    a.write_file("x", "bad whitespace   \n").expect("write x");

    let index_path = a.path().join(".git/index");
    let prior_index = fs::read(&index_path).expect("read index before diff-check failure");

    let mut diff_check_files = BTreeMap::new();
    diff_check_files.insert("a".to_string(), vec!["f".to_string(), "x".to_string()]);
    let blocked = run_commit(
        ws.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "blocked by diff check".to_string(),
            files_by_repo: diff_check_files,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_commit blocked");
    assert_eq!(blocked.exit_code, 3, "blocked: {blocked:?}");
    assert_eq!(blocked.status, OverallStatus::Blocked);
    assert_eq!(
        fs::read(&index_path).expect("read index after diff-check rollback"),
        prior_index,
        "index must be restored byte-for-byte after diff --cached --check failure"
    );
    assert_eq!(
        a.run_git(&["show", ":f"]).expect("show :f").stdout,
        "staged\n"
    );
    assert_eq!(
        fs::read_to_string(a.path().join("f")).expect("read worktree f"),
        "not staged\n"
    );
    let cached_names = a
        .run_git(&["diff", "--cached", "--name-only"])
        .expect("cached names")
        .stdout;
    assert!(
        !cached_names.lines().any(|l| l == "x"),
        "x must not remain staged: {cached_names:?}"
    );

    // Also verify byte-for-byte index rollback when a `pre-commit` hook rejects the commit.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        a.remove_file("x").expect("remove x");
        a.write_file("y", "clean\n").expect("write y");
        let hook = a.path().join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write pre-commit hook");
        let mut perms = fs::metadata(&hook).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).expect("chmod pre-commit");

        let prior_index_hook = fs::read(&index_path).expect("read index before hook failure");
        let mut hook_files = BTreeMap::new();
        hook_files.insert("a".to_string(), vec!["f".to_string(), "y".to_string()]);
        let failed = run_commit(
            ws.root(),
            &CommitOptions {
                filter: RepoFilter::default(),
                message: "rejected by hook".to_string(),
                files_by_repo: hook_files,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("run_commit hook failure");
        assert_eq!(failed.exit_code, 1, "failed: {failed:?}");
        assert_eq!(failed.status, OverallStatus::Failed);
        assert_eq!(
            fs::read(&index_path).expect("read index after hook rollback"),
            prior_index_hook,
            "index must be restored byte-for-byte after pre-commit hook failure"
        );
        assert_eq!(
            a.run_git(&["show", ":f"]).expect("show :f").stdout,
            "staged\n"
        );
        assert_eq!(
            fs::read_to_string(a.path().join("f")).expect("read worktree f"),
            "not staged\n"
        );
        let cached_after_hook = a
            .run_git(&["diff", "--cached", "--name-only"])
            .expect("cached names after hook")
            .stdout;
        assert!(
            !cached_after_hook.lines().any(|l| l == "y"),
            "y must not remain staged after hook failure: {cached_after_hook:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn rename_delete_remote_retry_completes_after_pre_receive_rejection() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(true)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    let bare = ws.bare_remote_path("a").expect("bare a");

    let set_pre_receive = |exit_code: u8| {
        let hook = bare.join("hooks/pre-receive");
        fs::write(&hook, format!("#!/bin/sh\nexit {exit_code}\n")).expect("write pre-receive");
        let mut perms = fs::metadata(&hook).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).expect("chmod pre-receive");
    };

    // 1. Explicit `--branches` retry (Case 21).
    a.checkout_new_branch("feature").expect("create feature");
    a.commit_file("feat.txt", "feature\n", "add feature")
        .expect("commit feature");
    a.push_set_upstream("origin", "feature")
        .expect("push feature");
    a.checkout("master").expect("checkout master");

    set_pre_receive(1);
    let explicit_opts = RenameOptions {
        filter: RepoFilter::default(),
        branches: vec!["feature".to_string()],
        from_prefix: Some("feature".to_string()),
        to_prefix: Some("newbranch".to_string()),
        delete_remote: true,
        dry_run: false,
    };
    let run1 = run_rename(
        ws.root(),
        &explicit_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run1");
    assert_eq!(run1.exit_code, 1, "run1 must fail on pre-receive: {run1:?}");

    set_pre_receive(0);
    let run2 = run_rename(
        ws.root(),
        &explicit_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run2");
    assert_eq!(
        run2.exit_code, 0,
        "run2 retry must publish rename: {run2:?}"
    );
    assert_eq!(run2.repos[0].action, RepoAction::Renamed);

    let git_bare = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(args)
            .output()
            .expect("run git in bare")
    };
    let bare_new =
        String::from_utf8_lossy(&git_bare(&["for-each-ref", "refs/heads/newbranch"]).stdout)
            .trim()
            .to_string();
    let bare_old =
        String::from_utf8_lossy(&git_bare(&["for-each-ref", "refs/heads/feature"]).stdout)
            .trim()
            .to_string();
    assert!(!bare_new.is_empty(), "remote newbranch must exist");
    assert!(bare_old.is_empty(), "remote feature must be deleted");
    let bare_new_tip =
        String::from_utf8_lossy(&git_bare(&["rev-parse", "refs/heads/newbranch"]).stdout)
            .trim()
            .to_string();
    let local_new_tip = a
        .run_git(&["rev-parse", "refs/heads/newbranch"])
        .expect("local newbranch tip")
        .stdout
        .trim()
        .to_string();
    assert_eq!(bare_new_tip, local_new_tip);

    // 2. Prefix-only retry (empty `--branches`) + `--dry-run` preview.
    a.checkout_new_branch("feat/retry")
        .expect("create feat/retry");
    a.commit_file("retry.txt", "retry\n", "add retry")
        .expect("commit retry");
    a.push_set_upstream("origin", "feat/retry")
        .expect("push feat/retry");
    a.checkout("master").expect("checkout master");

    set_pre_receive(1);
    let prefix_opts = RenameOptions {
        filter: RepoFilter::default(),
        branches: Vec::new(),
        from_prefix: Some("feat/".to_string()),
        to_prefix: Some("rel/".to_string()),
        delete_remote: true,
        dry_run: false,
    };
    let p_run1 = run_rename(
        ws.root(),
        &prefix_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("prefix run1");
    assert_eq!(p_run1.exit_code, 1, "prefix run1 must fail: {p_run1:?}");

    let mut prefix_dry = prefix_opts.clone();
    prefix_dry.dry_run = true;
    let p_dry = run_rename(
        ws.root(),
        &prefix_dry,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("prefix dry-run retry");
    assert_eq!(p_dry.exit_code, 0, "prefix dry-run: {p_dry:?}");
    assert_eq!(p_dry.repos[0].action, RepoAction::Planned);
    assert!(
        p_dry.repos[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("would publish rename")),
        "dry-run detail must report unfinished remote publish: {:?}",
        p_dry.repos[0].detail
    );

    set_pre_receive(0);
    let p_run2 = run_rename(
        ws.root(),
        &prefix_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("prefix run2");
    assert_eq!(p_run2.exit_code, 0, "prefix run2 must succeed: {p_run2:?}");
    assert_eq!(p_run2.repos[0].action, RepoAction::Renamed);

    let bare_rel =
        String::from_utf8_lossy(&git_bare(&["for-each-ref", "refs/heads/rel/retry"]).stdout)
            .trim()
            .to_string();
    let bare_feat =
        String::from_utf8_lossy(&git_bare(&["for-each-ref", "refs/heads/feat/retry"]).stdout)
            .trim()
            .to_string();
    assert!(!bare_rel.is_empty(), "remote rel/retry must exist");
    assert!(bare_feat.is_empty(), "remote feat/retry must be deleted");
}

#[test]
fn status_does_not_refresh_git_index_after_mtime_change() {
    use std::time::{Duration, SystemTime};

    let ws = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");
    let a = ws.repo("a").expect("a");
    a.commit_file("f", "base\n", "init f").expect("commit f");

    let index_path = a.path().join(".git/index");
    let prior_index = fs::read(&index_path).expect("read initial index");

    let f = fs::OpenOptions::new()
        .write(true)
        .open(a.path().join("f"))
        .expect("open f for mtime update");
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_550_000_000))
        .expect("set mtime on f");
    drop(f);

    let rep = run_status(
        ws.root(),
        &StatusOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_status");
    assert_eq!(rep.exit_code, 0, "rep: {rep:?}");
    assert_eq!(
        fs::read(&index_path).expect("read index after status"),
        prior_index,
        "read-only mgit status must not refresh .git/index"
    );
}

#[test]
fn case_52_rename_ledger_ignores_untouched_draft_and_blocks_drift_while_retrying_owned_failure() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");
    let bare_a = ws.bare_remote_path("a").expect("bare a").to_path_buf();
    let bare_b = ws.bare_remote_path("b").expect("bare b").to_path_buf();

    let git_bare = |bare: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(args)
            .output()
            .expect("git bare");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Repo `a`: genuine `topic/login` present locally & on remote.
    a.checkout_new_branch("topic/login").expect("a topic");
    a.commit_file("a.txt", "a login\n", "a login")
        .expect("a commit");
    a.push_set_upstream("origin", "topic/login")
        .expect("a push");
    let a_oid = a.rev_parse("topic/login").expect("a oid");
    a.checkout("master").expect("a master");

    // Repo `b`: NEVER had local `topic/login` renamed — only remote `topic/login` PLUS an
    // unrelated local draft `release/login` (that even descends from remote `topic/login`!).
    b.checkout_new_branch("topic/login").expect("b topic");
    b.commit_file("b.txt", "b remote topic\n", "b topic")
        .expect("b topic commit");
    b.push_set_upstream("origin", "topic/login")
        .expect("b push topic");
    let b_remote_topic_oid = b.rev_parse("topic/login").expect("b topic oid");
    b.checkout_new_branch("release/login")
        .expect("b local draft");
    b.commit_file("draft.txt", "private draft\n", "private draft")
        .expect("b draft commit");
    let b_draft_oid = b.rev_parse("release/login").expect("b draft oid");
    b.checkout("master").expect("b master");
    b.run_git(&["branch", "-D", "topic/login"])
        .expect("delete local b topic/login");

    // Block remote push on `a` on run 1 so `a` records `.mgit/pending_renames.json`.
    let hook_a = bare_a.join("hooks/pre-receive");
    let set_hook_a = |code: i32| {
        fs::write(&hook_a, format!("#!/bin/sh\nexit {code}\n")).expect("write hook");
        let mut perms = fs::metadata(&hook_a).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_a, perms).expect("chmod");
    };
    set_hook_a(1);

    let opts = RenameOptions {
        filter: RepoFilter::default(),
        branches: Vec::new(),
        from_prefix: Some("topic/".to_string()),
        to_prefix: Some("release/".to_string()),
        delete_remote: true,
        dry_run: false,
    };

    // Run 1: `a` renames locally & fails remote push; `b` MUST be skipped (untouched!).
    let run1 = run_rename(
        ws.root(),
        &opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run1");
    assert_eq!(run1.exit_code, 1, "run1: {run1:?}");
    let rep_b1 = run1.repos.iter().find(|r| r.name == "b").expect("b");
    assert_eq!(rep_b1.action, RepoAction::Skipped, "b must be skipped");
    assert_eq!(
        git_bare(&bare_b, &["rev-parse", "refs/heads/topic/login"]),
        b_remote_topic_oid.as_str(),
        "b remote topic/login must remain intact"
    );
    assert!(
        git_bare(&bare_b, &["for-each-ref", "refs/heads/release/login"]).is_empty(),
        "b local draft release/login must NOT be pushed to remote!"
    );
    assert!(
        ws.root().join(".mgit/pending_renames.json").is_file(),
        "pending_renames.json ledger must be persisted for `a`"
    );

    // Run 2 (hook unblocked): `a` completes via ledger; `b` STILL untouched!
    set_hook_a(0);
    let run2 = run_rename(
        ws.root(),
        &opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("run2");
    assert_eq!(run2.exit_code, 0, "run2: {run2:?}");
    let rep_a2 = run2.repos.iter().find(|r| r.name == "a").expect("a");
    let rep_b2 = run2.repos.iter().find(|r| r.name == "b").expect("b");
    assert_eq!(rep_a2.action, RepoAction::Renamed);
    assert_eq!(rep_b2.action, RepoAction::Skipped);
    assert_eq!(
        git_bare(&bare_a, &["rev-parse", "refs/heads/release/login"]),
        a_oid.as_str(),
        "a remote release/login must be published"
    );
    assert!(
        git_bare(&bare_a, &["for-each-ref", "refs/heads/topic/login"]).is_empty(),
        "a remote topic/login must be deleted"
    );
    assert_eq!(
        git_bare(&bare_b, &["rev-parse", "refs/heads/topic/login"]),
        b_remote_topic_oid.as_str(),
        "b remote topic/login must STILL remain intact"
    );
    assert!(
        git_bare(&bare_b, &["for-each-ref", "refs/heads/release/login"]).is_empty(),
        "b local draft release/login must STILL NOT be pushed"
    );
    assert_eq!(b.rev_parse("release/login").expect("b draft"), b_draft_oid);
    assert!(
        !ws.root().join(".mgit/pending_renames.json").exists(),
        "ledger file must be removed once empty"
    );

    // Drift guard: if local branch moves after a failed remote publish, retry MUST block (exit 3).
    a.checkout_new_branch("topic/drift").expect("a drift");
    a.commit_file("drift.txt", "v1\n", "drift v1").expect("v1");
    a.push_set_upstream("origin", "topic/drift")
        .expect("push drift");
    a.checkout("master").expect("master");

    set_hook_a(1);
    let drift1 = run_rename(
        ws.root(),
        &opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("drift1");
    assert_eq!(drift1.exit_code, 1);
    // Advance local `release/drift` after the failure.
    a.checkout("release/drift").expect("checkout release/drift");
    a.commit_file("drift.txt", "v2\n", "drift v2").expect("v2");
    a.checkout("master").expect("master");

    set_hook_a(0);
    let drift2 = run_rename(
        ws.root(),
        &opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("drift2");
    assert_eq!(
        drift2.exit_code, 3,
        "drifted local branch must block retry: {drift2:?}"
    );
    assert!(
        git_bare(&bare_a, &["for-each-ref", "refs/heads/release/drift"]).is_empty(),
        "drifted local branch must NOT be pushed"
    );
    assert!(
        !git_bare(&bare_a, &["for-each-ref", "refs/heads/topic/drift"]).is_empty(),
        "remote topic/drift must NOT be deleted on drift"
    );
}

#[test]
fn adjacent_p1_2_and_p2_1_rename_checks_push_url_target_identity_and_missing_local_branch() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let git_bare = |bare: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(args)
            .output()
            .expect("git bare");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Subcase A (adjacent 01): Split fetch (`a.git`) vs push (`write.git`) destination where
    // `a.git` already has `release` at the same OID, while `write.git` only has `feature`.
    // Rename MUST publish `release` to `write.git` before deleting `feature` on `write.git`.
    let ws1 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws1");
    ws1.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a1 = ws1.repo("a").expect("a1");
    let read_bare = ws1.bare_remote_path("a").expect("bare a").to_path_buf();
    let write_bare = ws1.root().join("write.git");

    a1.checkout_new_branch("feature").expect("feature");
    a1.commit_file("f.txt", "feat\n", "feat").expect("feat c");
    a1.push_set_upstream("origin", "feature")
        .expect("push feat");
    let expected_oid = a1.rev_parse("feature").expect("feat oid");
    a1.checkout("master").expect("master");

    // Clone `read_bare` -> `write_bare` (only has `master` and `feature`), then create `release`
    // ONLY on `read_bare`, and point `remote.origin.pushurl` to `write_bare`.
    let clone_out = Command::new("git")
        .args(["clone", "--bare"])
        .arg(&read_bare)
        .arg(&write_bare)
        .output()
        .expect("clone bare");
    assert!(clone_out.status.success());
    a1.run_git(&["push", "origin", "feature:refs/heads/release"])
        .expect("push release to read_bare");
    a1.run_git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        write_bare.to_str().expect("write utf8"),
    ])
    .expect("set pushurl");

    let rename_opts = RenameOptions {
        filter: RepoFilter::default(),
        branches: vec!["feature".to_string()],
        from_prefix: Some("feature".to_string()),
        to_prefix: Some("release".to_string()),
        delete_remote: true,
        dry_run: false,
    };
    let r1 = run_rename(
        ws1.root(),
        &rename_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("split pushurl rename");
    assert_eq!(r1.exit_code, 0, "split pushurl rename: {r1:?}");
    assert_eq!(
        git_bare(&write_bare, &["rev-parse", "refs/heads/release"]),
        expected_oid.as_str(),
        "write.git MUST receive refs/heads/release"
    );
    assert!(
        git_bare(&write_bare, &["for-each-ref", "refs/heads/feature"]).is_empty(),
        "write.git MUST have refs/heads/feature deleted after release is confirmed"
    );

    // Subcase B (adjacent 02) & Subcase C (adjacent 03): Retargeted remote URL blocks pending
    // retry; deleted local `new_branch` fails loudly instead of returning 0 / `no matching branch`.
    let ws2 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws2");
    ws2.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a2 = ws2.repo("a").expect("a2");
    let bare2 = ws2.bare_remote_path("a").expect("bare2").to_path_buf();
    a2.checkout_new_branch("feature").expect("feature");
    a2.commit_file("f.txt", "feat\n", "feat").expect("feat c");
    a2.push_set_upstream("origin", "feature")
        .expect("push feat");
    a2.checkout("master").expect("master");

    let hook = bare2.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let fail_first = run_rename(
        ws2.root(),
        &rename_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("first rename fails push");
    assert_eq!(fail_first.exit_code, 1);
    fs::write(&hook, "#!/bin/sh\nexit 0\n").expect("unblock hook");

    // Retarget `origin` to a cloned `fork.git` -> retry MUST block (exit 3) leaving `fork.git` untouched!
    let fork_bare = ws2.root().join("fork.git");
    let fork_clone = Command::new("git")
        .args(["clone", "--bare"])
        .arg(&bare2)
        .arg(&fork_bare)
        .output()
        .expect("clone fork");
    assert!(fork_clone.status.success());
    let fork_before = git_bare(&fork_bare, &["show-ref", "--heads"]);
    a2.run_git(&[
        "remote",
        "set-url",
        "origin",
        fork_bare.to_str().expect("fork utf8"),
    ])
    .expect("retarget origin");

    let retargeted = run_rename(
        ws2.root(),
        &rename_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("retargeted retry");
    assert_eq!(
        retargeted.exit_code, 3,
        "retargeted remote MUST block pending retry: {retargeted:?}"
    );
    assert_eq!(
        git_bare(&fork_bare, &["show-ref", "--heads"]),
        fork_before,
        "retargeted fork.git must remain untouched"
    );

    // Restore original `origin`, then delete local `release` -> retry MUST fail (exit != 0)
    // and keep remote `feature` and `.mgit/pending_renames.json` intact!
    a2.run_git(&[
        "remote",
        "set-url",
        "origin",
        bare2.to_str().expect("bare2 utf8"),
    ])
    .expect("restore origin");
    a2.run_git(&["branch", "-D", "release"])
        .expect("delete local release");

    let lost_local = run_rename(
        ws2.root(),
        &rename_opts,
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("lost local retry");
    assert_ne!(
        lost_local.exit_code, 0,
        "missing local new_branch on pending rename must fail: {lost_local:?}"
    );
    assert!(
        !git_bare(&bare2, &["for-each-ref", "refs/heads/feature"]).is_empty(),
        "remote feature must remain intact"
    );
    assert!(
        ws2.root().join(".mgit/pending_renames.json").is_file(),
        "pending_renames.json must remain when unfinished"
    );
}

#[test]
fn round6_p1_2_and_p2_1_rename_blocks_onbranch_pushurl_switch_and_multi_pushurl_dry_run() {
    use std::process::Command;

    let git_bare_refs = |bare: &Path| {
        let out = Command::new("git")
            .arg("-C")
            .arg(bare)
            .args([
                "for-each-ref",
                "--format=%(refname:short) %(objectname)",
                "refs/heads/feature",
                "refs/heads/release",
            ])
            .output()
            .expect("git bare refs");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Subcase A & B: `includeIf.onbranch:release` switches `origin`'s effective pushurl to
    // `write.git` right when `git branch -m feature release` renames the checked-out branch.
    // Both when `read.git` already has `release` and when it does not, `write.git` MUST remain
    // completely untouched and rename MUST block before any remote write.
    for precreate_release_on_read in [true, false] {
        let ws = MockWorkspace::builder()
            .with_repos(["a"])
            .build()
            .expect("ws onbranch");
        ws.write_default_config_v5("master", &["master"])
            .expect("v5");
        let a = ws.repo("a").expect("a");
        let read_bare = ws.bare_remote_path("a").expect("read bare").to_path_buf();
        let write_bare = ws.root().join("write.git");

        a.checkout_new_branch("feature").expect("feature");
        a.commit_file("f.txt", "feat\n", "feat").expect("feat c");
        a.push_set_upstream("origin", "feature")
            .expect("push feature");
        // Keep `feature` checked out!
        let clone_out = Command::new("git")
            .args(["clone", "--bare"])
            .arg(&read_bare)
            .arg(&write_bare)
            .output()
            .expect("clone write bare");
        assert!(clone_out.status.success());

        if precreate_release_on_read {
            a.run_git(&["push", "origin", "feature:refs/heads/release"])
                .expect("precreate release on read");
        }

        let cond_conf = ws.root().join("release.conf");
        a.run_git(&[
            "config",
            "--file",
            cond_conf.to_str().expect("conf utf8"),
            "remote.origin.pushurl",
            write_bare.to_str().expect("write utf8"),
        ])
        .expect("write release.conf");
        a.run_git(&[
            "config",
            "--local",
            "includeIf.onbranch:release.path",
            cond_conf.to_str().expect("conf utf8"),
        ])
        .expect("set includeIf");

        let read_before = git_bare_refs(&read_bare);
        let write_before = git_bare_refs(&write_bare);

        let res = run_rename(
            ws.root(),
            &RenameOptions {
                filter: RepoFilter::default(),
                branches: vec!["feature".to_string()],
                from_prefix: Some("feature".to_string()),
                to_prefix: Some("release".to_string()),
                delete_remote: true,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("onbranch rename");
        assert_eq!(
            res.exit_code, 3,
            "onbranch pushurl switch (precreate={precreate_release_on_read}) must block before remote writes: {res:?}"
        );
        assert_eq!(
            git_bare_refs(&write_bare),
            write_before,
            "write.git MUST remain untouched when pushurl switched on branch rename"
        );
        assert_eq!(
            git_bare_refs(&read_bare),
            read_before,
            "read.git MUST remain untouched when blocked after rename"
        );
        assert!(
            ws.root().join(".mgit/pending_renames.json").is_file(),
            "pending_renames.json must record the blocked remote rename for safe recovery"
        );
    }

    // Subcase C (P2-1): Multiple pushurls on `origin` MUST block in BOTH `--dry-run` and real
    // execution, leaving both remotes completely untouched.
    let ws3 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws multi");
    ws3.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a3 = ws3.repo("a").expect("a3");
    let read3 = ws3.bare_remote_path("a").expect("read3").to_path_buf();
    let write3 = ws3.root().join("write.git");
    a3.checkout_new_branch("feature").expect("feature");
    a3.commit_file("f.txt", "feat\n", "feat").expect("feat c");
    a3.push_set_upstream("origin", "feature").expect("push");
    let clone3 = Command::new("git")
        .args(["clone", "--bare"])
        .arg(&read3)
        .arg(&write3)
        .output()
        .expect("clone write3");
    assert!(clone3.status.success());

    a3.run_git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        write3.to_str().expect("write3 utf8"),
    ])
    .expect("set pushurl 1");
    a3.run_git(&[
        "remote",
        "set-url",
        "--push",
        "--add",
        "origin",
        read3.to_str().expect("read3 utf8"),
    ])
    .expect("add pushurl 2");

    let read3_before = git_bare_refs(&read3);
    let write3_before = git_bare_refs(&write3);

    let preview = run_rename(
        ws3.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec!["feature".to_string()],
            from_prefix: Some("feature".to_string()),
            to_prefix: Some("release".to_string()),
            delete_remote: true,
            dry_run: true,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("multi pushurl dry-run");
    assert_eq!(
        preview.exit_code, 3,
        "multi-pushurl --dry-run MUST block consistently with real run: {preview:?}"
    );
    assert_eq!(preview.status, OverallStatus::Blocked);

    let real = run_rename(
        ws3.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec!["feature".to_string()],
            from_prefix: Some("feature".to_string()),
            to_prefix: Some("release".to_string()),
            delete_remote: true,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("multi pushurl real");
    assert_eq!(
        real.exit_code, 3,
        "multi-pushurl real run must block: {real:?}"
    );
    assert_eq!(git_bare_refs(&read3), read3_before);
    assert_eq!(git_bare_refs(&write3), write3_before);
}

#[test]
fn swarm_audit_c1_c2_c3_c4_rename_flag_injection_mirror_rewrite_rm_cached_and_leaf_symlink() {
    use std::process::Command;

    // 1. [C-1]: `rename --to-prefix=--force` must fail with InvalidArguments (exit 4) and leave
    // checked-out protected `master` + `feat` completely untouched.
    let ws1 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws1");
    ws1.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a1 = ws1.repo("a").expect("a1");
    a1.checkout_new_branch("feat").expect("feat");
    a1.commit_file("feat.txt", "feat\n", "feat commit")
        .expect("fc");
    let feat_oid = a1.rev_parse("feat").expect("feat oid");
    a1.checkout("master").expect("master");
    let master_oid = a1.rev_parse("master").expect("master oid");

    let err = run_rename(
        ws1.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec!["feat".to_string()],
            from_prefix: Some("feat".to_string()),
            to_prefix: Some("--force".to_string()),
            delete_remote: false,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("--force target branch name must be rejected");
    assert!(matches!(err, CoreError::InvalidArguments { .. }));
    assert_eq!(a1.rev_parse("master").expect("master intact"), master_oid);
    assert_eq!(a1.rev_parse("feat").expect("feat intact"), feat_oid);

    // 2. [C-2]: Asymmetric `insteadOf` (mirror) + `pushInsteadOf` (primary) must block
    // `rename --delete-remote` (exit 3) without deleting `primary`'s branch.
    let ws2 = MockWorkspace::builder()
        .with_repos(["a"])
        .build()
        .expect("ws2");
    ws2.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a2 = ws2.repo("a").expect("a2");
    let primary = ws2.bare_remote_path("a").expect("primary").to_path_buf();
    let mirror = ws2.root().join("mirror.git");
    a2.checkout_new_branch("feature").expect("feature");
    a2.commit_file("f.txt", "feat\n", "feat").expect("fc");
    a2.push_set_upstream("origin", "feature").expect("pf");
    a2.checkout("master").expect("master");
    let clone_m = Command::new("git")
        .args(["clone", "--bare"])
        .arg(&primary)
        .arg(&mirror)
        .output()
        .expect("clone mirror");
    assert!(clone_m.status.success());
    a2.run_git(&[
        "push",
        mirror.to_str().expect("mirror utf8"),
        "feature:refs/heads/release",
    ])
    .expect("push release to mirror");
    let origin_url = a2
        .run_git(&["remote", "get-url", "origin"])
        .expect("origin url")
        .stdout
        .trim()
        .to_string();
    let mirror_url = format!("file://{}", mirror.to_str().expect("mirror utf8"));
    a2.run_git(&[
        "config",
        &format!("url.{mirror_url}.insteadOf"),
        &origin_url,
    ])
    .expect("insteadOf");
    a2.run_git(&[
        "config",
        &format!("url.{origin_url}.pushInsteadOf"),
        &origin_url,
    ])
    .expect("pushInsteadOf");

    let blocked_c2 = run_rename(
        ws2.root(),
        &RenameOptions {
            filter: RepoFilter::default(),
            branches: vec!["feature".to_string()],
            from_prefix: Some("feature".to_string()),
            to_prefix: Some("release".to_string()),
            delete_remote: true,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("rename c2");
    assert_eq!(
        blocked_c2.exit_code, 3,
        "asymmetric mirror rewrite must block: {blocked_c2:?}"
    );
    let primary_heads = Command::new("git")
        .arg("-C")
        .arg(&primary)
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .output()
        .expect("primary heads");
    let primary_heads_s = String::from_utf8_lossy(&primary_heads.stdout);
    assert!(
        primary_heads_s.lines().any(|l| l == "feature"),
        "primary remote feature branch must remain intact: {primary_heads_s}"
    );

    // 3. [C-3] & [C-4]: `git rm --cached secret.env` must commit the deletion (NOT re-add disk
    // file) while preserving unrelated pre-staged files; absolute path to leaf symlink must NOT
    // dereference and commit an unlisted target file.
    let ws3 = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("ws3");
    ws3.write_default_config_v5("master", &["master"])
        .expect("v5");
    let a3 = ws3.repo("a").expect("a3");
    a3.commit_file("secret.env", "old\n", "add secret")
        .expect("s");
    a3.commit_file("keep.txt", "v1\n", "add keep").expect("k");
    a3.commit_file("unrelated.txt", "u1\n", "add unrelated")
        .expect("u");
    a3.commit_file("sub/target.txt", "t1\n", "add target")
        .expect("t");

    a3.write_file("unrelated.txt", "staged-unrelated\n")
        .expect("edit unrelated");
    a3.stage(&["unrelated.txt"]).expect("stage unrelated");
    a3.run_git(&["rm", "--cached", "secret.env"])
        .expect("rm cached secret");
    a3.write_file("secret.env", "PROD_SECRET=do_not_commit\n")
        .expect("write secret on disk");
    a3.write_file("keep.txt", "v2\n").expect("edit keep");

    let mut files_map = BTreeMap::new();
    files_map.insert(
        "a".to_string(),
        vec!["secret.env".to_string(), "keep.txt".to_string()],
    );
    let c3 = run_commit(
        ws3.root(),
        &CommitOptions {
            filter: RepoFilter::default(),
            message: "chore: untrack secret.env and update keep.txt".to_string(),
            files_by_repo: files_map,
            dry_run: false,
        },
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("commit rm --cached");
    assert_eq!(c3.exit_code, 0, "rm --cached commit must succeed: {c3:?}");
    let head_tree = a3
        .run_git(&["ls-tree", "--name-only", "HEAD"])
        .expect("ls-tree")
        .stdout;
    assert!(
        !head_tree.lines().any(|l| l == "secret.env"),
        "secret.env MUST be deleted from HEAD, got:\n{head_tree}"
    );
    assert_eq!(
        a3.run_git(&["show", "HEAD:keep.txt"]).expect("keep").stdout,
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(a3.path().join("secret.env")).expect("secret on disk"),
        "PROD_SECRET=do_not_commit\n"
    );
    assert_eq!(
        a3.run_git(&["show", ":unrelated.txt"])
            .expect("unrelated still staged")
            .stdout,
        "staged-unrelated\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        a3.write_file("sub/target.txt", "unlisted-edit\n")
            .expect("edit target");
        symlink("sub/target.txt", a3.path().join("link.txt")).expect("symlink leaf");
        let alias_dir = ws3.root().join("alias_a");
        symlink(a3.path(), &alias_dir).expect("symlink dir");
        let abs_link = alias_dir.join("link.txt").to_string_lossy().into_owned();

        let mut sym_map = BTreeMap::new();
        sym_map.insert("a".to_string(), vec![abs_link]);
        let c4 = run_commit(
            ws3.root(),
            &CommitOptions {
                filter: RepoFilter::default(),
                message: "feat: commit symlink itself".to_string(),
                files_by_repo: sym_map,
                dry_run: false,
            },
            &ProcessGitRunner,
            &NoopEventSink,
        )
        .expect("commit leaf symlink");
        assert_eq!(c4.exit_code, 0, "leaf symlink commit: {c4:?}");
        assert_eq!(
            a3.run_git(&["show", "HEAD:sub/target.txt"])
                .expect("target unchanged in HEAD")
                .stdout,
            "t1\n",
            "unlisted symlink target sub/target.txt must NOT be committed"
        );
        let head_files = a3
            .run_git(&["ls-tree", "--name-only", "HEAD"])
            .expect("ls-tree")
            .stdout;
        assert!(
            head_files.lines().any(|l| l == "link.txt"),
            "link.txt itself must be committed"
        );
    }
}
