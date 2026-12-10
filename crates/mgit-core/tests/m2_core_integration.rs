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
