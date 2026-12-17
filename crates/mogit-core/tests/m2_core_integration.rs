use mock_repo::{MockRepo, MockWorkspace, TempWorkspace};
use mogit_core::{
    ConfigSource, CoreError, DeployExecutionMode, DeployOptions, EventSink, ExecOptions,
    ExecutionReport, InteractionProvider, IssueCode, NonInteractiveProvider, NoopEventSink,
    OverallStatus, PassthroughOptions, PushStatus, RenameOptions, RepoAction, RepoFilter,
    SetupOptions, WorkspaceLock, common_prefix, execute_prepared_passthrough,
    load_workspace_config, load_workspace_config_with_mode, prepare_passthrough, run_deploy,
    run_exec, run_rename, run_setup, select_repos,
};
use mogit_git::{GitRunner, ProcessGitRunner};
use std::ffi::OsString;
use std::fs;
use std::path::Path;

fn os_args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn run_captured_passthrough<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &PassthroughOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let prepared = prepare_passthrough(start_dir, opts, runner, interaction)?;
    execute_prepared_passthrough(&prepared, opts, runner, sink)
}

fn run_passthrough_args(start_dir: &Path, args: &[&str]) -> Result<ExecutionReport, CoreError> {
    run_captured_passthrough(
        start_dir,
        &PassthroughOptions {
            args: os_args(args),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
}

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

    // 1. Bare `status` passthrough reports exact unescaped UTF-8 filename with spaces.
    let status_report = run_passthrough_args(ws.root(), &["status"]).expect("status passthrough");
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

    // 2. Passthrough `add` + `commit` stages and commits the UTF-8 spaced path cleanly.
    let alpha_filter = RepoFilter {
        repos: vec!["alpha".to_string()],
        ..Default::default()
    };
    let add_report = run_captured_passthrough(
        ws.root(),
        &PassthroughOptions {
            filter: alpha_filter.clone(),
            args: os_args(&["add", "--", chinese_spaced_path]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("passthrough add");
    assert_eq!(add_report.exit_code, 0);

    let commit_report = run_captured_passthrough(
        ws.root(),
        &PassthroughOptions {
            filter: alpha_filter,
            args: os_args(&["commit", "-m", "feat: 添加中文空格文件"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("passthrough commit");
    assert_eq!(commit_report.exit_code, 0);
    assert_eq!(commit_report.status, OverallStatus::Succeeded);
    assert_eq!(commit_report.repos[0].action, RepoAction::Committed);
    assert!(!commit_report.repos[0].after.as_ref().expect("after").dirty);

    // 3. `rename` renames both Chinese branches cleanly using UTF-8 prefix replacement.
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
fn scenario_13_legacy_v0_to_v4_dry_run_in_memory_and_auto_migrate_on_open() {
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

        // 1. `--dry-run` mode (`load_workspace_config_with_mode(..., true)` and `run_exec` dry-run)
        //    MUST migrate purely in memory with zero disk writes.
        let dry_loaded =
            load_workspace_config_with_mode(ws.root(), true).expect("dry-run load legacy");
        assert!(matches!(
            dry_loaded.source,
            ConfigSource::LegacyRoot { ref legacy_version, .. } if legacy_version == version_tag
        ));
        assert_eq!(dry_loaded.config.version, 5);
        assert_eq!(dry_loaded.config.workspace.main, "master");
        assert_eq!(dry_loaded.config.repos.len(), 2);
        assert_eq!(dry_loaded.config.flows["prod"].steps.len(), 1);
        assert_eq!(dry_loaded.config.flows["prod"].steps[0].from, "master");
        assert_eq!(dry_loaded.config.flows["prod"].steps[0].to, "prod");
        if version_tag == "V4" {
            assert_eq!(
                dry_loaded.config.state.used_branches,
                vec!["feat/a", "feat/b"]
            );
            assert_eq!(
                dry_loaded.config.state.last_source.as_deref(),
                Some("feat/a")
            );
            assert_eq!(dry_loaded.config.state.last_target.as_deref(), Some("test"));
        }

        let dry_exec = run_exec(
            ws.root(),
            &ExecOptions {
                filter: RepoFilter::default(),
                shell: false,
                cmd: vec!["echo".to_string(), "preview".to_string()],
                timeout_secs: None,
                dry_run: true,
            },
            &NoopEventSink,
        )
        .expect("dry-run exec on legacy");
        assert_eq!(dry_exec.exit_code, 0);
        assert_eq!(dry_exec.status, OverallStatus::Planned);
        assert_eq!(fs::read(&config_path).expect("read after"), original_bytes);
        assert_eq!(
            fs::metadata(&config_path)
                .expect("meta after")
                .modified()
                .expect("mtime after"),
            original_mtime
        );
        assert!(
            !ws.root().join(".mogit").exists(),
            ".mogit must NOT be created for --dry-run on legacy config ({version_tag})"
        );

        // 2. First normal command (`status` passthrough) automatically migrates V0-V4 -> `.mogit/config.toml`
        //    and deletes legacy root `config.toml` WITHOUT creating `config.toml.bak`!
        let st = run_passthrough_args(ws.root(), &["status"]).expect("status auto-migrates legacy");
        assert_eq!(st.exit_code, 0);
        assert_eq!(st.workspace.config_source, ".mogit/config.toml");

        let dot_mogit_config = ws.root().join(".mogit").join("config.toml");
        assert!(dot_mogit_config.is_file());
        assert!(!config_path.exists());
        assert!(
            !ws.root().join("config.toml.bak").exists(),
            "auto-migration must NOT leave config.toml.bak"
        );

        let v5_raw = fs::read_to_string(&dot_mogit_config).expect("read v5");
        assert!(v5_raw.contains("version = 5"));
        assert!(!v5_raw.contains("project_dir"));

        let reloaded = load_workspace_config(ws.root()).expect("reload v5");
        assert!(matches!(reloaded.source, ConfigSource::DotMogit(_)));
        assert_eq!(reloaded.config.version, 5);
        assert_eq!(reloaded.config.flows["prod"].steps[0].from, "master");
        assert_eq!(reloaded.config.flows["prod"].steps[0].to, "prod");
        if version_tag == "V4" {
            assert_eq!(
                reloaded.config.state.used_branches,
                vec!["feat/a", "feat/b"]
            );
        }
    }

    let mogit_repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let root_config_path = mogit_repo_root.join("config.toml");
    if root_config_path.is_file() {
        let before_bytes = fs::read(&root_config_path).expect("read repo config.toml");
        let loaded_self = load_workspace_config_with_mode(mogit_repo_root, true)
            .expect("dry-run load repo legacy V4 config");
        assert!(matches!(
            loaded_self.source,
            ConfigSource::LegacyRoot {
                ref legacy_version,
                ..
            } if legacy_version == "V4"
        ));
        assert_eq!(loaded_self.config.workspace.main, "main");
        assert_eq!(fs::read(&root_config_path).expect("re-read"), before_bytes);

        let copy_dir = TempWorkspace::new().expect("temp copy");
        fs::write(copy_dir.root().join("config.toml"), &before_bytes).expect("copy legacy v4");
        let migrated_copy = load_workspace_config(copy_dir.root()).expect("auto-migrate copy");
        assert!(matches!(migrated_copy.source, ConfigSource::DotMogit(_)));
        assert!(!copy_dir.root().join("config.toml").exists());
        assert!(!copy_dir.root().join("config.toml.bak").exists());
        assert!(copy_dir.root().join(".mogit/config.toml").is_file());
    }

    // Unrelated business `config.toml` in root must NEVER be claimed or deleted.
    let unrelated_ws = TempWorkspace::new().expect("unrelated ws");
    let unrelated_cfg = unrelated_ws.root().join("config.toml");
    let unrelated_bytes = b"[database]\nurl = \"postgres://localhost/app\"\npool = 8\n";
    fs::write(&unrelated_cfg, unrelated_bytes).expect("write unrelated config.toml");
    let err = load_workspace_config(unrelated_ws.root())
        .expect_err("unrelated config.toml must not be treated as mogit config");
    assert!(matches!(err, CoreError::ConfigNotFound { .. }));
    assert_eq!(
        fs::read(&unrelated_cfg).expect("unrelated config intact"),
        unrelated_bytes
    );
    assert!(!unrelated_ws.root().join(".mogit").exists());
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

    // Contending passthrough and `rename --dry-run` must both fail with WorkspaceLocked.
    let err_passthrough = run_passthrough_args(ws.root(), &["fetch"])
        .expect_err("passthrough must fail while locked");
    assert!(matches!(err_passthrough, CoreError::WorkspaceLocked { .. }));

    let err_rename_dry = run_rename(
        ws.root(),
        &RenameOptions {
            branches: vec!["master".to_string()],
            from_prefix: Some("mas".to_string()),
            to_prefix: Some("rel".to_string()),
            dry_run: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("dry-run rename must detect existing lock");
    assert!(matches!(err_rename_dry, CoreError::WorkspaceLocked { .. }));

    drop(lock);

    let ok_fetch =
        run_passthrough_args(ws.root(), &["fetch"]).expect("fetch succeeds after unlock");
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

    // Passthrough `status` preserves topological tier order.
    let st = run_passthrough_args(ws.root(), &["status"]).expect("status");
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
fn setup_scans_workspace_and_refuses_overwrite() {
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

    let setup_report = run_setup(
        &root,
        &SetupOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_setup");
    assert_eq!(setup_report.command, "setup");
    assert_eq!(setup_report.exit_code, 0);
    assert_eq!(setup_report.repos.len(), 2);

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

    // Second setup refuses overwrite.
    let overwrite_err = run_setup(
        &root,
        &SetupOptions::default(),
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
    let single_report = run_setup(
        &single_root,
        &SetupOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("single setup");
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
fn root_repo_dot_path_ignores_mogit_lock_and_runs_while_blocking_dirty_user_files() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root_repo = mock_repo::MockRepo::init(dir.path(), "master").expect("init root");
    root_repo
        .write_file(
            ".mogit/config.toml",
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
    root_repo.stage(&[".mogit/config.toml"]).expect("stage cfg");
    root_repo
        .run_git(&["commit", "-m", "add mogit config"])
        .expect("commit cfg");
    root_repo.create_branch("prod").expect("prod");
    root_repo
        .commit_file("app.rs", "pub fn ok() {}\n", "feat app")
        .expect("commit app");
    root_repo.checkout("prod").expect("checkout prod");

    // Clean root repo on `prod` (worktree merge) MUST NOT be blocked by `.mogit/lock` created by mogit!
    let ok = run_deploy(
        dir.path(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            no_fetch: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("merge root repo");
    assert_eq!(ok.exit_code, 0, "report: {ok:?}");
    assert_eq!(ok.repos[0].action, RepoAction::Merged);

    // Dirty user file MUST still block worktree merge on `prod`!
    root_repo.checkout("master").expect("checkout master");
    root_repo
        .commit_file("app2.rs", "pub fn two() {}\n", "feat app2")
        .expect("commit app2");
    root_repo.checkout("prod").expect("checkout prod again");
    root_repo
        .write_file("user_edit.txt", "uncommitted\n")
        .expect("write user file");
    let blocked = run_deploy(
        dir.path(),
        &DeployOptions {
            from: Some("master".to_string()),
            to: Some("prod".to_string()),
            mode: DeployExecutionMode::LocalOnly,
            no_fetch: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("dirty merge blocked");
    assert_eq!(blocked.exit_code, 3);
    assert_eq!(blocked.repos[0].action, RepoAction::Blocked);

    // Root repo (`modules = ["."]`) auto-migrated from V4 creates `.mogit/migrate.lock` and
    // `.mogit/config.toml`; once `.mogit/config.toml` is committed, `.mogit/migrate.lock` MUST
    // NOT report the repository as dirty in `status`!
    let v4_dir = tempfile::TempDir::new().expect("v4 root tempdir");
    let v4_root = mock_repo::MockRepo::init(v4_dir.path(), "master").expect("init v4 root");
    v4_root
        .write_file(
            "config.toml",
            "version = \"V4\"\nproject_dir = \"/tmp/x\"\nmodules = [\".\"]\nmain = \"master\"\nprod = \"prod\"\nprotected = [\"master\", \"prod\"]\nused_branches = []\n",
        )
        .expect("write v4 root config");
    let _ = run_passthrough_args(v4_dir.path(), &["status"]).expect("auto-migrate v4 root");
    assert!(v4_dir.path().join(".mogit/migrate.lock").is_file());
    assert!(v4_dir.path().join(".mogit/config.toml").is_file());
    assert!(!v4_dir.path().join("config.toml").exists());

    v4_root
        .stage(&[".mogit/config.toml"])
        .expect("stage migrated v5");
    v4_root
        .run_git(&["commit", "-m", "chore: commit migrated .mogit/config.toml"])
        .expect("commit migrated v5");
    let clean_st = run_passthrough_args(v4_dir.path(), &["status"])
        .expect("clean status after committing migrated v5");
    let snap = clean_st.repos[0].after.as_ref().expect("after snap");
    assert!(
        !snap.dirty && snap.dirty_files.is_empty(),
        "root repo must ignore `.mogit/migrate.lock`, got: {snap:?}"
    );
}

#[test]
fn machine_mode_status_does_not_double_scan_for_workspace_ready() {
    use mogit_git::{GitError, GitInvocation, GitOutput};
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
    let report = run_captured_passthrough(
        ws.root(),
        &PassthroughOptions {
            args: os_args(&["status"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &runner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("status");
    assert_eq!(report.exit_code, 0);
    // Passthrough `status` runs user `git status` once + post-execution `repo_status_clean_mogit`
    // adapter once per repo, and zero extra `WorkspaceReady` scan when `wants_workspace_ready() == false`.
    assert_eq!(runner.status_calls.load(Ordering::Relaxed), 4);
    assert_eq!(runner.rev_parse_open_calls.load(Ordering::Relaxed), 4);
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

    let cfg_path = ws.root().join(".mogit/config.toml");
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
fn round2_finding_14_exec_scrubs_git_dir_rejects_subdir_and_honors_optional_timeout() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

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

    let sub = ws.repo("api").expect("api").path().join("src");
    fs::create_dir_all(&sub).expect("mkdir src");
    let cfg_path = ws.root().join(".mogit/config.toml");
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

    // Passthrough validation on a subdirectory inside an outer repo MUST report accurate `InvalidWorkspaceRepo`.
    let passthrough_ghost_err = run_captured_passthrough(
        ws.root(),
        &PassthroughOptions {
            filter: RepoFilter {
                repos: vec!["ghost".to_string()],
                ..Default::default()
            },
            args: os_args(&["status"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect_err("subdir repo must fail worktree validation");
    assert!(
        matches!(
            passthrough_ghost_err,
            CoreError::InvalidWorkspaceRepo { .. }
        ),
        "expected InvalidWorkspaceRepo, got: {passthrough_ghost_err:?}"
    );
}

#[test]
fn round3_s3_5_unknown_default_profile_fails_even_without_profiles_table() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    let cfg_path = ws.root().join(".mogit/config.toml");
    fs::create_dir_all(cfg_path.parent().expect("parent")).expect("mkdir .mogit");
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

    let err = run_passthrough_args(ws.root(), &["status"])
        .expect_err("unknown default_profile without [profiles] must fail");
    assert!(matches!(err, CoreError::InvalidArguments { .. }), "{err:?}");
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

    // 1. Explicit `--branches` retry.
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

    let rep = run_passthrough_args(ws.root(), &["status"]).expect("passthrough status");
    assert_eq!(rep.exit_code, 0, "rep: {rep:?}");
    assert_eq!(
        fs::read(&index_path).expect("read index after status"),
        prior_index,
        "read-only mogit status must not refresh .git/index"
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

    a.checkout_new_branch("topic/login").expect("a topic");
    a.commit_file("a.txt", "a login\n", "a login")
        .expect("a commit");
    a.push_set_upstream("origin", "topic/login")
        .expect("a push");
    let a_oid = a.rev_parse("topic/login").expect("a oid");
    a.checkout("master").expect("a master");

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
        b_remote_topic_oid.as_str()
    );
    assert!(git_bare(&bare_b, &["for-each-ref", "refs/heads/release/login"]).is_empty());
    assert!(ws.root().join(".mogit/pending_renames.json").is_file());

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
        a_oid.as_str()
    );
    assert!(git_bare(&bare_a, &["for-each-ref", "refs/heads/topic/login"]).is_empty());
    assert_eq!(
        git_bare(&bare_b, &["rev-parse", "refs/heads/topic/login"]),
        b_remote_topic_oid.as_str()
    );
    assert!(git_bare(&bare_b, &["for-each-ref", "refs/heads/release/login"]).is_empty());
    assert_eq!(b.rev_parse("release/login").expect("b draft"), b_draft_oid);
    assert!(!ws.root().join(".mogit/pending_renames.json").exists());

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
    assert!(git_bare(&bare_a, &["for-each-ref", "refs/heads/release/drift"]).is_empty());
    assert!(!git_bare(&bare_a, &["for-each-ref", "refs/heads/topic/drift"]).is_empty());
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
        expected_oid.as_str()
    );
    assert!(git_bare(&write_bare, &["for-each-ref", "refs/heads/feature"]).is_empty());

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
    assert_eq!(git_bare(&fork_bare, &["show-ref", "--heads"]), fork_before);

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
    assert_ne!(lost_local.exit_code, 0);
    assert!(!git_bare(&bare2, &["for-each-ref", "refs/heads/feature"]).is_empty());
    assert!(ws2.root().join(".mogit/pending_renames.json").is_file());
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
        assert_eq!(res.exit_code, 3);
        assert_eq!(git_bare_refs(&write_bare), write_before);
        assert_eq!(git_bare_refs(&read_bare), read_before);
        assert!(ws.root().join(".mogit/pending_renames.json").is_file());
    }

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
    assert_eq!(preview.exit_code, 3);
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
    assert_eq!(real.exit_code, 3);
    assert_eq!(git_bare_refs(&read3), read3_before);
    assert_eq!(git_bare_refs(&write3), write3_before);
}

#[test]
fn swarm_audit_c1_and_c2_rename_flag_injection_and_asymmetric_mirror_rewrite() {
    use std::process::Command;

    // 1. [C-1]: `rename --to-prefix=--force` must fail with InvalidArguments (exit 4).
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
    assert_eq!(blocked_c2.exit_code, 3);
    let primary_heads = Command::new("git")
        .arg("-C")
        .arg(&primary)
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .output()
        .expect("primary heads");
    let primary_heads_s = String::from_utf8_lossy(&primary_heads.stdout);
    assert!(primary_heads_s.lines().any(|l| l == "feature"));
}

#[test]
fn passthrough_adapters_aliases_partial_stage_fetch_no_prune_and_safety_guards() {
    let setup_ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .build()
        .expect("build setup_ws");
    let setup_rep = run_setup(
        setup_ws.root(),
        &SetupOptions::default(),
        &ProcessGitRunner,
        &NoopEventSink,
    )
    .expect("run_setup");
    assert_eq!(setup_rep.command, "setup");
    assert_eq!(setup_rep.exit_code, 0);

    for retired_cmd in [&["migrate"][..], &["config", "migrate"][..]] {
        let rep = run_captured_passthrough(
            setup_ws.root(),
            &PassthroughOptions {
                filter: RepoFilter {
                    repos: vec!["alpha".to_string()],
                    ..Default::default()
                },
                args: os_args(retired_cmd),
                strict_utf8_output: true,
                ..Default::default()
            },
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect("retired migrate passthrough");
        assert_eq!(rep.exit_code, 1);
        assert!(
            rep.issues
                .iter()
                .any(|iss| iss.message.contains("migrated automatically")),
            "expected auto-migration hint for {retired_cmd:?}, got: {:?}",
            rep.issues
        );
    }

    let alpha = setup_ws.repo("alpha").expect("alpha");
    let beta = setup_ws.repo("beta").expect("beta");

    alpha
        .run_git(&["config", "alias.probe", "status -sb"])
        .expect("set alias alpha");
    beta.run_git(&["config", "alias.probe", "status -sb"])
        .expect("set alias beta");
    let alias_rep = run_passthrough_args(setup_ws.root(), &["probe"]).expect("alias probe");
    assert_eq!(alias_rep.exit_code, 0);
    assert_eq!(alias_rep.command, "probe");
    assert!(alias_rep.repos[0].raw_outputs[0].stdout.contains("##"));

    alpha
        .write_file("README.md", "staged line\n")
        .expect("staged");
    alpha.stage(&["README.md"]).expect("stage readme");
    alpha
        .write_file("README.md", "staged line\nunstaged wip\n")
        .expect("unstaged");
    let commit_rep = run_captured_passthrough(
        setup_ws.root(),
        &PassthroughOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            args: os_args(&["commit", "-m", "feat: partial stage"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("passthrough commit");
    assert_eq!(commit_rep.exit_code, 0);
    assert_eq!(commit_rep.repos[0].action, RepoAction::Committed);
    assert_eq!(
        alpha
            .run_git(&["show", "HEAD:README.md"])
            .expect("show")
            .stdout,
        "staged line\n"
    );
    assert_eq!(
        fs::read_to_string(alpha.path().join("README.md")).expect("disk"),
        "staged line\nunstaged wip\n"
    );

    let restore_rep = run_captured_passthrough(
        setup_ws.root(),
        &PassthroughOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            args: os_args(&["checkout", "--", "README.md"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("passthrough checkout path");
    assert_eq!(restore_rep.exit_code, 0);
    assert_eq!(restore_rep.repos[0].action, RepoAction::Ok);

    alpha
        .checkout_new_branch("temp-remote")
        .expect("temp-remote");
    alpha
        .push_set_upstream("origin", "temp-remote")
        .expect("push temp-remote");
    alpha.checkout("master").expect("back master");
    let alpha_bare = setup_ws.bare_remote_path("alpha").expect("alpha bare");
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(alpha_bare)
            .args(["branch", "-D", "temp-remote"])
            .status()
            .expect("delete remote branch")
            .success()
    );
    let fetch_no_prune = run_captured_passthrough(
        setup_ws.root(),
        &PassthroughOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            args: os_args(&["fetch", "origin"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("fetch without prune");
    assert_eq!(fetch_no_prune.exit_code, 0);
    assert_eq!(fetch_no_prune.repos[0].action, RepoAction::Fetched);
    assert!(
        alpha
            .run_git(&["rev-parse", "--verify", "refs/remotes/origin/temp-remote"])
            .is_ok()
    );

    let push_rep = run_captured_passthrough(
        setup_ws.root(),
        &PassthroughOptions {
            filter: RepoFilter {
                repos: vec!["alpha".to_string()],
                ..Default::default()
            },
            args: os_args(&["push", "origin", "master"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        &ProcessGitRunner,
        &NoopEventSink,
        &NonInteractiveProvider,
    )
    .expect("passthrough push");
    assert_eq!(push_rep.exit_code, 0);
    assert_eq!(push_rep.repos[0].action, RepoAction::Pushed);
    assert_eq!(push_rep.repos[0].push_status, PushStatus::Pushed);
    assert!(!setup_ws.root().join(".mogit/runs").exists());

    for bad_opts in [
        PassthroughOptions {
            args: os_args(&["config", "--global", "user.name"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        PassthroughOptions {
            args: os_args(&["init"]),
            strict_utf8_output: true,
            ..Default::default()
        },
        PassthroughOptions {
            args: os_args(&["push"]),
            dry_run: true,
            strict_utf8_output: true,
            ..Default::default()
        },
    ] {
        let err = run_captured_passthrough(
            setup_ws.root(),
            &bad_opts,
            &ProcessGitRunner,
            &NoopEventSink,
            &NonInteractiveProvider,
        )
        .expect_err("must reject unsafe passthrough option");
        assert!(matches!(err, CoreError::InvalidArguments { .. }));
    }
}
