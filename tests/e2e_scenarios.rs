use git_wrapper::{GitRepo, InProgressOp, ProcessGitRunner};
use mock_repo::MockWorkspace;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const MGIT_BIN: &str = env!("CARGO_BIN_EXE_mgit");

struct CmdResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn run_mgit(cwd: &Path, args: &[&str]) -> CmdResult {
    let output = Command::new(MGIT_BIN)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("spawn mgit binary");
    CmdResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).expect("stdout utf-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr utf-8"),
    }
}

fn run_mgit_json(cwd: &Path, args: &[&str]) -> (i32, Value) {
    let res = run_mgit(cwd, args);
    assert!(
        !res.stdout.contains('\x1b'),
        "stdout must contain zero ANSI escape bytes for args {args:?}, got:\n{}",
        res.stdout
    );
    let json: Value = serde_json::from_str(&res.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout must be 100% valid JSON for args {args:?} (exit={}): {err}\nstdout:\n{}\nstderr:\n{}",
            res.exit_code, res.stdout, res.stderr
        )
    });
    assert_eq!(
        json["schema_version"], 1,
        "schema_version must be 1 for args {args:?}: {json}"
    );
    assert_eq!(
        json["exit_code"].as_i64(),
        Some(i64::from(res.exit_code)),
        "JSON exit_code must match process exit code for args {args:?}: {json}"
    );
    (res.exit_code, json)
}

fn setup_branch_pair(ws: &MockWorkspace, repo_name: &str, target_branch: &str) {
    let repo = ws.repo(repo_name).expect("repo");
    repo.checkout("master").expect("checkout master");
    repo.checkout_new_branch(target_branch)
        .expect("create target");
    repo.push_set_upstream("origin", target_branch)
        .expect("push target");
    repo.checkout("master").expect("back to master");
}

fn bare_rev_parse(bare_path: &Path, rev: &str) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(bare_path)
        .args(["rev-parse", "--verify", rev])
        .output()
        .expect("git rev-parse in bare remote");
    assert!(out.status.success(), "bare rev-parse failed for {rev}");
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}

fn find_repo<'a>(json: &'a Value, name: &str) -> &'a Value {
    json["repos"]
        .as_array()
        .expect("repos array")
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("repo `{name}` not found in {json}"))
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
            &format!("pub fn {name}() {{}}\n"),
            &format!("feat: {name}"),
        )
        .expect("commit master");
        repo.push("origin", "master").expect("push master");

        repo.checkout_new_branch("feature").expect("switch feature");
        repo.write_file("README.md", &format!("# {name}\ndirty tracked\n"))
            .expect("dirty tracked");
        repo.write_file("wip.tmp", "untracked wip\n")
            .expect("dirty untracked");
    }

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "master", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(json["status"], "succeeded");
    assert_eq!(json["summary"]["succeeded"], 3);
    assert_eq!(json["summary"]["skipped"], 0);

    for name in ["alpha", "beta", "gamma"] {
        let r = find_repo(&json, name);
        assert_eq!(r["merge_mode"], "no_worktree");
        assert_eq!(r["action"], "merged");
        assert_eq!(r["push_status"], "pushed");
        assert_eq!(r["merge_parents_count"], 2);
        assert_eq!(r["after"]["branch"], "feature");
        assert_eq!(r["after"]["dirty"], true);

        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("branch").as_deref(),
            Some("feature")
        );
        assert!(repo.path().join("wip.tmp").exists());
        assert!(
            fs::read_to_string(repo.path().join("README.md"))
                .expect("read")
                .contains("dirty tracked")
        );

        let bare_oid = bare_rev_parse(ws.bare_remote_path(name).expect("bare"), "refs/heads/prod");
        assert_eq!(r["new_target_oid"].as_str(), Some(bare_oid.as_str()));
    }
}

#[test]
fn scenario_02_head_equals_target_worktree_fallback() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let repo = ws.repo("alpha").expect("repo");
    repo.commit_file("src/a.rs", "pub const A: u8 = 1;\n", "feat: a")
        .expect("commit");
    repo.push("origin", "master").expect("push master");
    repo.checkout("prod").expect("checkout prod");

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "master", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(json["status"], "succeeded");
    let r = find_repo(&json, "alpha");
    assert_eq!(r["merge_mode"], "worktree");
    assert_eq!(r["action"], "merged");
    assert_eq!(r["push_status"], "pushed");
    assert_eq!(r["merge_parents_count"], 2);
    assert_eq!(
        repo.current_branch().expect("branch").as_deref(),
        Some("prod")
    );
}

#[test]
fn scenario_03_partial_repo_missing_source_branch_skip_and_fail() {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2", "r3", "r4", "r5"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    for name in ["r1", "r2", "r3", "r4", "r5"] {
        setup_branch_pair(&ws, name, "prod");
    }
    for name in ["r1", "r2"] {
        let repo = ws.repo(name).expect("repo");
        repo.checkout_new_branch("feature/x")
            .expect("create feature/x");
        repo.commit_file(format!("{name}.txt"), "change\n", "feat: x")
            .expect("commit");
        repo.push_set_upstream("origin", "feature/x")
            .expect("push feature/x");
    }

    let before_r1 = ws.repo("r1").expect("r1").rev_parse("prod").expect("oid");
    let before_r2 = ws.repo("r2").expect("r2").rev_parse("prod").expect("oid");
    let before_remotes: Vec<(String, String)> = ["r3", "r4", "r5"]
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                bare_rev_parse(ws.bare_remote_path(name).expect("bare"), "refs/heads/prod"),
            )
        })
        .collect();

    // 1. `--missing-branch fail` -> exit 3, zero mutations
    let (fail_code, fail_json) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "feature/x",
            "--to",
            "prod",
            "--push",
            "--missing-branch",
            "fail",
            "--json",
        ],
    );
    assert_eq!(fail_code, 3);
    assert_eq!(fail_json["status"], "blocked");
    assert_eq!(
        ws.repo("r1").expect("r1").rev_parse("prod").expect("oid"),
        before_r1
    );
    assert_eq!(
        ws.repo("r2").expect("r2").rev_parse("prod").expect("oid"),
        before_r2
    );

    // 2. Default `skip` -> exit 0, 2 merged & pushed, 3 skipped & NOT pushed
    let (skip_code, skip_json) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "feature/x",
            "--to",
            "prod",
            "--push",
            "--json",
        ],
    );
    assert_eq!(skip_code, 0);
    assert_eq!(skip_json["summary"]["succeeded"], 2);
    assert_eq!(skip_json["summary"]["skipped"], 3);

    for name in ["r1", "r2"] {
        let r = find_repo(&skip_json, name);
        assert_eq!(r["action"], "merged");
        assert_eq!(r["push_status"], "pushed");
    }
    for (name, remote_before) in before_remotes {
        let r = find_repo(&skip_json, &name);
        assert_eq!(r["action"], "skipped");
        assert_eq!(r["push_status"], "skipped_not_merged");
        assert_eq!(r["issues"][0]["code"], "missing_source_branch");
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path(&name).expect("bare"), "refs/heads/prod",),
            remote_before
        );
    }
}

#[test]
fn scenario_04_already_merged_skip_and_not_pushed() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let repo = ws.repo("alpha").expect("repo");
    repo.checkout_new_branch("feature").expect("feature");
    repo.commit_file("feat.txt", "hello\n", "feat")
        .expect("commit feat");
    repo.push_set_upstream("origin", "feature")
        .expect("push feature");

    repo.checkout("prod").expect("prod");
    repo.merge_no_ff("feature", "merge feature")
        .expect("merge feature");
    repo.commit_file("hotfix.txt", "newer prod commit\n", "hotfix")
        .expect("newer prod");
    repo.push("origin", "prod").expect("push prod");
    let prod_before = repo.rev_parse("prod").expect("oid");
    repo.checkout("feature").expect("back to feature");

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "feature", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(json["summary"]["skipped"], 1);
    let r = find_repo(&json, "alpha");
    assert_eq!(r["action"], "skipped");
    assert_ne!(r["push_status"], "pushed");
    assert_eq!(r["issues"][0]["code"], "already_merged");
    assert_eq!(repo.rev_parse("prod").expect("oid"), prod_before);
}

#[test]
fn scenario_05_unrelated_histories_exit_3_zero_mutations() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let repo = ws.repo("alpha").expect("repo");
    let prod_before = repo.rev_parse("prod").expect("oid");
    repo.create_orphan_branch("orphan-x", "orphan.txt", "independent\n", "orphan init")
        .expect("orphan");
    repo.push_set_upstream("origin", "orphan-x")
        .expect("push orphan");

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "orphan-x", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 3);
    assert_eq!(json["status"], "blocked");
    let r = find_repo(&json, "alpha");
    assert_eq!(r["action"], "blocked");
    assert_eq!(r["issues"][0]["code"], "unrelated_histories");
    assert_eq!(repo.rev_parse("prod").expect("oid"), prod_before);
}

#[test]
fn scenario_06_cherry_pick_content_equivalence_clean_no_tree_change() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let repo = ws.repo("alpha").expect("repo");

    // Advance prod independently first to guarantee distinct graph parents (no same-second SHA-1 collision).
    repo.checkout("prod").expect("prod");
    repo.commit_file("prod_only.txt", "prod side\n", "prod side")
        .expect("prod side");

    repo.checkout("master").expect("master");
    repo.checkout_new_branch("feature").expect("feature");
    let feat_oid = repo
        .commit_file("shared.txt", "same tree content\n", "feat change")
        .expect("feat commit");
    repo.push_set_upstream("origin", "feature")
        .expect("push feature");

    repo.checkout("prod").expect("prod");
    repo.cherry_pick(&feat_oid).expect("cherry-pick");
    repo.push("origin", "prod").expect("push prod");
    let prod_before = repo.rev_parse("prod").expect("oid");
    repo.checkout("feature").expect("feature");

    // 1. Default `no_tree_change = "warn_skip"` -> exit 0, skipped with warning, NOT pushed
    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "feature", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 0);
    let r = find_repo(&json, "alpha");
    assert_eq!(r["action"], "skipped");
    assert_eq!(r["push_status"], "skipped_not_merged");
    assert_eq!(r["issues"][0]["code"], "no_tree_change");
    assert_eq!(r["issues"][0]["severity"], "warning");
    assert_eq!(repo.rev_parse("prod").expect("oid"), prod_before);

    // 2. `no_tree_change = "fail"` -> exit 3, blocked, zero mutations
    let cfg_path = ws.root().join(".mgit/config.toml");
    let orig_cfg = fs::read_to_string(&cfg_path).expect("read cfg");
    fs::write(
        &cfg_path,
        orig_cfg.replace(
            "no_tree_change = \"warn_skip\"",
            "no_tree_change = \"fail\"",
        ),
    )
    .expect("write fail policy");
    let (fail_code, fail_json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "feature", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(fail_code, 3);
    assert_eq!(fail_json["status"], "blocked");
    let r_fail = find_repo(&fail_json, "alpha");
    assert_eq!(r_fail["action"], "blocked");
    assert_eq!(r_fail["issues"][0]["code"], "no_tree_change");
    assert_eq!(repo.rev_parse("prod").expect("oid"), prod_before);

    // 3. `no_tree_change = "merge"` -> exit 0, 2-parent merge commit created & pushed
    fs::write(
        &cfg_path,
        orig_cfg.replace(
            "no_tree_change = \"warn_skip\"",
            "no_tree_change = \"merge\"",
        ),
    )
    .expect("write merge policy");
    let (merge_code, merge_json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "feature", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(merge_code, 0);
    let r_merge = find_repo(&merge_json, "alpha");
    assert_eq!(r_merge["action"], "merged");
    assert_eq!(r_merge["push_status"], "pushed");
    assert_eq!(r_merge["merge_parents_count"], 2);
    let prod_after = repo.rev_parse("prod").expect("oid after");
    assert_ne!(prod_after, prod_before);
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("alpha").expect("bare"),
            "refs/heads/prod",
        ),
        prod_after.as_str()
    );
}

#[test]
fn scenario_07_predicted_conflict_halts_pre_mutation_exit_2() {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2", "r3"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    for name in ["r1", "r3"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        repo.commit_file(format!("{name}.txt"), "clean\n", "clean change")
            .expect("commit");
        repo.push("origin", "master").expect("push");
        repo.checkout_new_branch("feature").expect("feature");
    }

    // r2 conflict between master and prod
    ws.create_conflict_pair("r2", "master", "src_tmp", "prod", "src/conflict.txt")
        .expect("conflict pair");
    let r2 = ws.repo("r2").expect("r2");
    r2.checkout("master").expect("master");
    r2.run_git(&["reset", "--hard", "src_tmp"]).expect("reset");
    r2.push("origin", "master").expect("push master");
    r2.push_set_upstream("origin", "prod").expect("push prod");
    r2.checkout_new_branch("feature").expect("feature");

    let r1_prod_before = ws.repo("r1").expect("r1").rev_parse("prod").expect("oid");
    let r2_prod_before = r2.rev_parse("prod").expect("oid");
    let r3_prod_before = ws.repo("r3").expect("r3").rev_parse("prod").expect("oid");

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "master", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 2);
    assert_eq!(json["status"], "paused_for_intervention");
    let r2_rep = find_repo(&json, "r2");
    assert_eq!(r2_rep["action"], "conflict_predicted");
    assert_eq!(
        r2_rep["conflict_files"],
        serde_json::json!(["src/conflict.txt"])
    );

    // Zero mutations across all 3 repos
    assert_eq!(
        ws.repo("r1").expect("r1").rev_parse("prod").expect("oid"),
        r1_prod_before
    );
    assert_eq!(r2.rev_parse("prod").expect("oid"), r2_prod_before);
    assert_eq!(
        ws.repo("r3").expect("r3").rev_parse("prod").expect("oid"),
        r3_prod_before
    );
    for name in ["r1", "r2", "r3"] {
        let repo = ws.repo(name).expect("repo");
        assert_eq!(
            repo.current_branch().expect("branch").as_deref(),
            Some("feature")
        );
        let st = GitRepo::open(repo.path(), ProcessGitRunner)
            .expect("open")
            .status()
            .expect("status");
        assert!(st.in_progress.is_none());
    }
}

#[test]
fn scenario_08_materialize_conflict_and_resume_restores_branch() {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2", "r3"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    for name in ["r1", "r3"] {
        setup_branch_pair(&ws, name, "prod");
        let repo = ws.repo(name).expect("repo");
        repo.commit_file(format!("{name}.txt"), "clean\n", "clean change")
            .expect("commit");
        repo.push("origin", "master").expect("push");
        repo.checkout_new_branch("feature").expect("feature");
    }

    ws.create_conflict_pair("r2", "master", "src_tmp", "prod", "src/conflict.txt")
        .expect("conflict pair");
    let r2 = ws.repo("r2").expect("r2");
    r2.checkout("master").expect("master");
    r2.run_git(&["reset", "--hard", "src_tmp"]).expect("reset");
    r2.push("origin", "master").expect("push master");
    r2.push_set_upstream("origin", "prod").expect("push prod");
    r2.checkout_new_branch("feature").expect("feature");

    // 1. Materialize conflict
    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "master",
            "--to",
            "prod",
            "--push",
            "--materialize-conflicts",
            "--json",
        ],
    );
    assert_eq!(code, 2);
    assert_eq!(json["checkpoint"]["resumable"], true);
    assert_eq!(
        ws.repo("r1")
            .expect("r1")
            .current_branch()
            .expect("b")
            .as_deref(),
        Some("feature")
    );
    assert_eq!(
        ws.repo("r3")
            .expect("r3")
            .current_branch()
            .expect("b")
            .as_deref(),
        Some("feature")
    );
    assert_eq!(r2.current_branch().expect("b").as_deref(), Some("prod"));
    assert_eq!(
        r2.open_git_repo()
            .expect("open")
            .status()
            .expect("st")
            .in_progress,
        Some(git_wrapper::InProgressOp::Merging)
    );

    // 2. Resolve conflict in r2 and stage
    r2.write_file("src/conflict.txt", "line 1: resolved\nline 2: shared\n")
        .expect("resolve");
    r2.stage(&["src/conflict.txt"]).expect("stage");

    // 3. Resume -> merges remaining repos, pushes all 3, restores r2 back to feature
    let (resume_code, resume_json) = run_mgit_json(ws.root(), &["resume", "--json"]);
    assert_eq!(resume_code, 0);
    assert_eq!(resume_json["status"], "succeeded");
    assert_eq!(resume_json["summary"]["succeeded"], 3);
    assert_eq!(resume_json["checkpoint"]["resumable"], false);

    for name in ["r1", "r2", "r3"] {
        let r = find_repo(&resume_json, name);
        assert_eq!(r["action"], "merged");
        assert_eq!(r["push_status"], "pushed");
        assert_eq!(r["merge_parents_count"], 2);
        assert_eq!(
            ws.repo(name)
                .expect("repo")
                .current_branch()
                .expect("b")
                .as_deref(),
            Some("feature")
        );
    }
}

#[test]
fn scenario_09_abort_safety_and_already_pushed_protection() {
    // Subcase A: r1 locally merged (unpushed) + r2 materialized MERGE_HEAD conflict on `prod`
    // -> `mgit abort --json` aborts r2, resets r1's local `prod` ref to prev_target_oid, and restores r2 to `feature`.
    {
        let ws = MockWorkspace::builder()
            .with_repos(["r1", "r2"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "prod"])
            .expect("write v5");
        setup_branch_pair(&ws, "r1", "prod");
        let r1 = ws.repo("r1").expect("r1");
        let r1_prod_before = r1.rev_parse("prod").expect("r1 prod before");
        r1.commit_file("a.txt", "v1\n", "feat a").expect("commit");
        r1.push("origin", "master").expect("push r1 master");
        r1.checkout_new_branch("feature").expect("r1 feature");

        ws.create_conflict_pair("r2", "master", "src_tmp", "prod", "src/c.txt")
            .expect("conflict pair");
        let r2 = ws.repo("r2").expect("r2");
        let r2_prod_before = r2.rev_parse("prod").expect("r2 prod before");
        r2.checkout("master").expect("r2 master");
        r2.run_git(&["reset", "--hard", "src_tmp"]).expect("reset");
        r2.push("origin", "master").expect("push r2 master");
        r2.push_set_upstream("origin", "prod")
            .expect("push r2 prod");
        r2.checkout_new_branch("feature").expect("r2 feature");

        // Materialize conflict on r2 (switches r2 to `prod` in MERGE_HEAD state)
        let (m_code, _) = run_mgit_json(
            ws.root(),
            &[
                "merge",
                "--from",
                "master",
                "--to",
                "prod",
                "--no-push",
                "--materialize-conflicts",
                "--json",
            ],
        );
        assert_eq!(m_code, 2);
        let r2_gw = GitRepo::open(r2.path(), ProcessGitRunner).expect("open r2");
        assert_eq!(
            r2_gw.status().expect("r2 st").in_progress,
            Some(InProgressOp::Merging)
        );
        assert_eq!(r2.current_branch().expect("r2 b").as_deref(), Some("prod"));

        // Perform local unpushed no-worktree merge on r1 and record it in the active checkpoint
        let r1_gw = GitRepo::open(r1.path(), ProcessGitRunner).expect("open r1");
        let r1_outcome = r1_gw
            .merge_no_worktree(git_wrapper::NoWorktreeMergeOpts {
                source_ref: "refs/heads/master".to_string(),
                target_branch: "prod".to_string(),
                message: "Merge master into prod".to_string(),
                sign: false,
            })
            .expect("local merge r1");
        assert_ne!(r1.rev_parse("prod").expect("oid"), r1_prod_before);

        let mut cp = mgit_core::load_checkpoint(ws.root(), None).expect("load cp");
        let r1_cp = cp.repos.iter_mut().find(|r| r.name == "r1").expect("r1 cp");
        r1_cp.new_target_oid = Some(r1_outcome.new_target_oid.to_string());
        r1_cp.state = mgit_core::RepoCheckpointState::Merged;
        r1_cp.push_status = mgit_core::PushStatus::NotRequested;
        mgit_core::save_checkpoint(ws.root(), &cp).expect("save cp");

        let (a_code, a_json) = run_mgit_json(ws.root(), &["abort", "--json"]);
        assert_eq!(a_code, 0);
        assert_eq!(a_json["status"], "aborted");
        assert_eq!(find_repo(&a_json, "r1")["action"], "aborted");
        assert_eq!(find_repo(&a_json, "r2")["action"], "aborted");
        assert_eq!(r1.rev_parse("prod").expect("oid"), r1_prod_before);
        assert_eq!(r1.current_branch().expect("b").as_deref(), Some("feature"));
        assert_eq!(r2.rev_parse("prod").expect("oid"), r2_prod_before);
        assert_eq!(r2.current_branch().expect("b").as_deref(), Some("feature"));
        assert!(r2_gw.status().expect("r2 st after").in_progress.is_none());
    }

    // Subcase B: r1 (tier 0) already pushed, r2 (tier 1) hits RebaseConflict -> abort refuses to reset r1
    {
        let ws = MockWorkspace::builder()
            .with_repos(["r1", "r2"])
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
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 2

[[repos]]
name = "r1"
path = "r1"
tags = ["default"]
push_tier = 0
depends_on = []

[[repos]]
name = "r2"
path = "r2"
tags = ["default"]
push_tier = 1
depends_on = ["r1"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
        )
        .expect("write v5");

        for name in ["r1", "r2"] {
            setup_branch_pair(&ws, name, "prod");
        }
        let r1 = ws.repo("r1").expect("r1");
        r1.commit_file("r1.txt", "r1 change\n", "r1")
            .expect("commit r1");
        r1.push("origin", "master").expect("push r1");
        r1.checkout_new_branch("feature").expect("r1 feature");

        let r2 = ws.repo("r2").expect("r2");
        let r2_prod_before = r2.rev_parse("prod").expect("r2 prod before");
        r2.commit_file("README.md", "# r2\nlocal master edit\n", "r2 master edit")
            .expect("commit r2");
        r2.push("origin", "master").expect("push r2");
        r2.checkout_new_branch("feature").expect("r2 feature");

        // Advance bare remote `prod` on r2 with conflicting edit on README.md
        ws.advance_remote_branch(
            "r2",
            "prod",
            "README.md",
            "# r2\nremote prod edit\n",
            "remote prod conflict",
        )
        .expect("advance remote");

        // Merge with --no-fetch so r1 pushes (tier 0) and r2 hits NonFastForward -> RebaseConflict (tier 1)
        let (m_code, m_json) = run_mgit_json(
            ws.root(),
            &[
                "merge",
                "--from",
                "master",
                "--to",
                "prod",
                "--push",
                "--no-fetch",
                "--json",
            ],
        );
        assert_eq!(m_code, 2);
        assert_eq!(find_repo(&m_json, "r1")["push_status"], "pushed");
        assert_eq!(find_repo(&m_json, "r2")["action"], "paused_conflict");
        let r1_pushed_oid = r1.rev_parse("prod").expect("r1 pushed oid");

        let (a_code, a_json) = run_mgit_json(ws.root(), &["abort", "--json"]);
        assert_eq!(a_code, 0);
        let r1_ab = find_repo(&a_json, "r1");
        let r2_ab = find_repo(&a_json, "r2");
        assert_eq!(r1_ab["action"], "aborted_skipped_already_pushed");
        assert_eq!(
            r1_ab["issues"][0]["code"],
            "already_pushed_cannot_auto_rollback"
        );
        assert_eq!(r1.rev_parse("prod").expect("r1 oid"), r1_pushed_oid);
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path("r1").expect("bare"), "refs/heads/prod"),
            r1_pushed_oid.as_str()
        );

        assert_eq!(r2_ab["action"], "aborted");
        assert_eq!(r2.rev_parse("prod").expect("r2 oid"), r2_prod_before);
        assert_eq!(r2.current_branch().expect("b").as_deref(), Some("feature"));
        let r2_gw = GitRepo::open(r2.path(), ProcessGitRunner).expect("open r2");
        assert!(r2_gw.status().expect("r2 st").in_progress.is_none());
    }
}

#[test]
fn scenario_10_two_step_no_push_and_standalone_tiered_push() {
    let ws = MockWorkspace::builder()
        .with_repos(["base", "mid", "app"])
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
no_worktree_merge = true
no_tree_change = "warn_skip"
push_noop = "only_if_ahead"
rejected_push = "rebase_merges_once"
merge_editor = "none"
restore = "original"
concurrency = 4

[[repos]]
name = "base"
path = "base"
tags = ["default"]
push_tier = 0
depends_on = []

[[repos]]
name = "mid"
path = "mid"
tags = ["default"]
depends_on = ["base"]

[[repos]]
name = "app"
path = "app"
tags = ["default"]
depends_on = ["mid"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
    )
    .expect("write v5");

    for name in ["base", "mid", "app"] {
        setup_branch_pair(&ws, name, "prod");
    }
    for name in ["base", "app"] {
        let repo = ws.repo(name).expect("repo");
        repo.commit_file(format!("{name}.rs"), "pub fn run() {}\n", "feat")
            .expect("commit");
        repo.push("origin", "master").expect("push master");
        repo.checkout_new_branch("feature").expect("feature");
    }
    ws.repo("mid")
        .expect("mid")
        .checkout_new_branch("feature")
        .expect("feature");

    let base_remote_before = bare_rev_parse(
        ws.bare_remote_path("base").expect("bare"),
        "refs/heads/prod",
    );
    let mid_remote_before =
        bare_rev_parse(ws.bare_remote_path("mid").expect("bare"), "refs/heads/prod");
    let app_remote_before =
        bare_rev_parse(ws.bare_remote_path("app").expect("bare"), "refs/heads/prod");

    // Step 1: merge --no-push
    let (m_code, m_json) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "master",
            "--to",
            "prod",
            "--no-push",
            "--json",
        ],
    );
    assert_eq!(m_code, 0);
    let base_local = ws
        .repo("base")
        .expect("base")
        .rev_parse("prod")
        .expect("base prod");
    let app_local = ws
        .repo("app")
        .expect("app")
        .rev_parse("prod")
        .expect("app prod");
    assert_eq!(find_repo(&m_json, "base")["action"], "merged");
    assert_eq!(
        find_repo(&m_json, "base")["changed_files"],
        serde_json::json!(["base.rs"])
    );
    assert_eq!(
        find_repo(&m_json, "base")["new_target_oid"],
        base_local.as_str()
    );
    assert_eq!(find_repo(&m_json, "mid")["action"], "skipped");
    assert_eq!(find_repo(&m_json, "app")["action"], "merged");
    assert_eq!(
        find_repo(&m_json, "app")["changed_files"],
        serde_json::json!(["app.rs"])
    );
    assert_eq!(
        find_repo(&m_json, "app")["new_target_oid"],
        app_local.as_str()
    );
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("base").expect("bare"),
            "refs/heads/prod"
        ),
        base_remote_before
    );
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("app").expect("bare"), "refs/heads/prod"),
        app_remote_before
    );

    // Step 2: standalone `mgit push --jsonl` verifies real-time ascending tier execution order + JSON envelope
    let p_out = run_mgit(ws.root(), &["push", "--jsonl"]);
    assert_eq!(p_out.exit_code, 0, "stderr: {}", p_out.stderr);
    let p_stdout = p_out.stdout;
    assert!(!p_stdout.contains('\x1b'));
    let events: Vec<Value> = p_stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid jsonl"))
        .collect();
    let pushed_order: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "repo_finished" && e["repo"]["action"] == "pushed")
        .map(|e| e["repo"]["name"].as_str().expect("repo name"))
        .collect();
    assert_eq!(pushed_order, vec!["base", "app"]);

    let p_json = &events.last().expect("run_finished")["envelope"];
    let repos_arr = p_json["repos"].as_array().expect("repos");
    let tiers: Vec<u64> = repos_arr
        .iter()
        .map(|r| r["push_tier"].as_u64().expect("tier"))
        .collect();
    assert_eq!(tiers, vec![0, 1, 2]);
    assert_eq!(find_repo(p_json, "base")["action"], "pushed");
    assert_eq!(find_repo(p_json, "mid")["action"], "skipped");
    assert_eq!(
        find_repo(p_json, "mid")["push_status"],
        "skipped_up_to_date"
    );
    assert_eq!(find_repo(p_json, "app")["action"], "pushed");

    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("base").expect("bare"),
            "refs/heads/prod"
        ),
        base_local.as_str()
    );
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("mid").expect("bare"), "refs/heads/prod"),
        mid_remote_before
    );
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("app").expect("bare"), "refs/heads/prod"),
        app_local.as_str()
    );
}

#[test]
fn scenario_11_push_non_fast_forward_rebase_merges_once_recovery() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    setup_branch_pair(&ws, "alpha", "prod");
    let repo = ws.repo("alpha").expect("repo");
    repo.commit_file("src/feature.rs", "pub fn f() {}\n", "feat: f")
        .expect("commit");
    repo.push("origin", "master").expect("push master");
    repo.checkout_new_branch("feature").expect("feature");

    let remote_hotfix = ws
        .advance_remote_branch("alpha", "prod", "docs/hotfix.md", "hotfix\n", "hotfix")
        .expect("advance remote");

    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "master",
            "--to",
            "prod",
            "--push",
            "--no-fetch",
            "--json",
        ],
    );
    assert_eq!(code, 0);
    let r = find_repo(&json, "alpha");
    assert_eq!(r["action"], "merged");
    assert_eq!(r["push_status"], "rebased_and_pushed");
    assert_eq!(r["merge_parents_count"], 2);
    assert_eq!(
        repo.current_branch().expect("b").as_deref(),
        Some("feature")
    );

    let git_repo = repo.open_git_repo().expect("open");
    let prod_oid = repo.rev_parse("prod").expect("oid");
    let parents = git_repo.commit_parents(prod_oid.as_str()).expect("parents");
    assert_eq!(parents.len(), 2);
    assert_eq!(parents[0], remote_hotfix);
}

#[test]
fn scenario_12_utf8_chinese_branches_and_spaced_filenames() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("write v5");

    let repo = ws.repo("alpha").expect("repo");
    repo.create_branch("fs-feature/中文一").expect("b1");
    repo.create_branch("fs-feature/中文二").expect("b2");
    repo.write_file("文档/测试 文件.txt", "你好世界\n")
        .expect("write utf8 file");

    let (st_code, st_json) = run_mgit_json(ws.root(), &["status", "--json"]);
    assert_eq!(st_code, 0);
    assert_eq!(
        find_repo(&st_json, "alpha")["after"]["dirty_files"],
        serde_json::json!(["文档/测试 文件.txt"])
    );

    let (cm_code, cm_json) = run_mgit_json(
        ws.root(),
        &[
            "commit",
            "-m",
            "chore: 提交中文文件",
            "--files-json",
            r#"{"alpha":["文档/测试 文件.txt"]}"#,
            "--json",
        ],
    );
    assert_eq!(cm_code, 0);
    assert_eq!(find_repo(&cm_json, "alpha")["action"], "committed");

    assert_eq!(
        mgit_core::common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]),
        "fs-feature/中文"
    );

    let (rn_code, rn_json) = run_mgit_json(
        ws.root(),
        &[
            "rename",
            "--branches",
            "fs-feature/中文一,fs-feature/中文二",
            "--from-prefix",
            "fs-feature/中文",
            "--to-prefix",
            "release/版本",
            "--json",
        ],
    );
    assert_eq!(rn_code, 0);
    assert_eq!(find_repo(&rn_json, "alpha")["action"], "renamed");

    let branches = repo
        .open_git_repo()
        .expect("open")
        .list_local_branches()
        .expect("list");
    assert!(branches.contains(&"release/版本一".to_string()));
    assert!(branches.contains(&"release/版本二".to_string()));
}

#[test]
fn scenario_13_legacy_v0_to_v4_readonly_compat_and_config_migrate_write() {
    let versions = ["V0", "V1", "V2", "V3", "V4"];
    for ver in versions {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha", "beta"])
            .build()
            .expect("build ws");
        let cfg_path = match ver {
            "V0" => ws.write_legacy_config_v0("master", "prod").expect("v0"),
            "V1" => ws
                .write_legacy_config_v1("master", "prod", &["master", "prod"])
                .expect("v1"),
            "V2" => ws
                .write_legacy_config_v2("master", "prod", &["master"], Some("feat/a"), Some("prod"))
                .expect("v2"),
            "V3" => ws
                .write_legacy_config_v3("master", "prod", &["master", "prod"], None, None)
                .expect("v3"),
            "V4" => ws
                .write_legacy_config_v4(
                    "master",
                    "prod",
                    &["master", "prod"],
                    &["feat/a"],
                    Some("feat/a"),
                    Some("prod"),
                )
                .expect("v4"),
            _ => unreachable!(),
        };
        let original_bytes = fs::read(&cfg_path).expect("read legacy cfg");

        let (st_code, st_json) = run_mgit_json(ws.root(), &["status", "--json"]);
        assert_eq!(st_code, 0, "status failed for {ver}");
        assert_eq!(st_json["workspace"]["config_source"], "config.toml");

        let (mig_code, mig_json) = run_mgit_json(ws.root(), &["config", "migrate", "--json"]);
        assert_eq!(mig_code, 0, "preview migrate failed for {ver}");
        assert_eq!(mig_json["status"], "planned");

        // Strictly zero disk writes on read-only status & preview migrate
        assert_eq!(fs::read(&cfg_path).expect("re-read"), original_bytes);
        assert!(!ws.root().join(".mgit").join("config.toml").exists());

        if ver == "V4" {
            let (w_code, w_json) =
                run_mgit_json(ws.root(), &["config", "migrate", "--write", "--json"]);
            assert_eq!(w_code, 0);
            assert_eq!(w_json["status"], "succeeded");
            assert!(ws.root().join(".mgit").join("config.toml").exists());
            assert!(!cfg_path.exists());
            let backup = ws.root().join("config.toml.bak");
            assert!(backup.exists());
            assert_eq!(fs::read(&backup).expect("read bak"), original_bytes);

            let (post_code, post_json) = run_mgit_json(ws.root(), &["status", "--json"]);
            assert_eq!(post_code, 0);
            assert_eq!(post_json["workspace"]["config_source"], ".mgit/config.toml");
        }
    }
}

#[test]
fn scenario_14_workspace_lock_contention_exits_5_json() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");
    setup_branch_pair(&ws, "alpha", "prod");

    let lock_path = ws.root().join(".mgit").join("lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    lock_file.try_lock().expect("acquire OS exclusive lock");

    // Spawn real mgit child process while parent holds OS lock
    let (code, json) = run_mgit_json(
        ws.root(),
        &[
            "merge", "--from", "master", "--to", "prod", "--push", "--json",
        ],
    );
    assert_eq!(code, 5);
    assert_eq!(json["status"], "failed");
    assert_eq!(json["issues"][0]["code"], "workspace_locked");

    drop(lock_file);

    let (st_code, _) = run_mgit_json(ws.root(), &["status", "--json"]);
    assert_eq!(st_code, 0);
}

#[test]
fn scenario_15_non_interactive_stdout_purity_across_all_subcommands() {
    // 1. `init` success + error (already exists)
    let init_ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .build()
        .expect("init ws");
    let (c, j) = run_mgit_json(init_ws.root(), &["init", "--scan", "--yes", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "init");
    let (c, j) = run_mgit_json(init_ws.root(), &["init", "--scan", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["status"], "failed");

    // Prepare main multi-repo workspace for all remaining subcommands
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .build()
        .expect("ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");
    for name in ["alpha", "beta"] {
        setup_branch_pair(&ws, name, "prod");
    }

    // 2. `status` success + error (missing config in empty dir)
    let (c, j) = run_mgit_json(ws.root(), &["status", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "status");
    let empty_dir = TempDir::new().expect("empty dir");
    let (c, j) = run_mgit_json(empty_dir.path(), &["status", "--json"]);
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");

    // 3. `fetch` success + error (unknown remote)
    let (c, j) = run_mgit_json(ws.root(), &["fetch", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "fetch");
    let (c, _) = run_mgit_json(ws.root(), &["fetch", "--remote", "nonexistent", "--json"]);
    assert_eq!(c, 1);

    // 4. `switch` success + error (missing branch arg in non-interactive mode)
    ws.repo("alpha")
        .expect("alpha")
        .create_branch("dev")
        .expect("dev");
    ws.repo("beta")
        .expect("beta")
        .create_branch("dev")
        .expect("dev");
    let (c, j) = run_mgit_json(ws.root(), &["switch", "dev", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "switch");
    let (c, j) = run_mgit_json(ws.root(), &["switch", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "non_interactive_required");

    // 5. `commit` success + error (missing --files-json/--files-file -> exit 4)
    ws.repo("alpha")
        .expect("alpha")
        .write_file("note.txt", "hello\n")
        .expect("write");
    let (c, j) = run_mgit_json(
        ws.root(),
        &[
            "commit",
            "-m",
            "chore: note",
            "--files-json",
            r#"{"alpha":["note.txt"]}"#,
            "--json",
        ],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "commit");
    let (c, j) = run_mgit_json(
        ws.root(),
        &["commit", "-m", "chore: missing files", "--json"],
    );
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");

    // 6. `merge` success + error (missing --from/--to in non-interactive -> exit 4)
    ws.repo("alpha")
        .expect("alpha")
        .checkout("master")
        .expect("m");
    ws.repo("alpha")
        .expect("alpha")
        .commit_file("m.txt", "m\n", "m")
        .expect("c");
    ws.repo("alpha")
        .expect("alpha")
        .push("origin", "master")
        .expect("p");
    let (c, j) = run_mgit_json(
        ws.root(),
        &[
            "merge",
            "--from",
            "master",
            "--to",
            "prod",
            "--no-push",
            "--json",
        ],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "merge");
    let (c, j) = run_mgit_json(ws.root(), &["merge", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "non_interactive_required");

    // 7. `push` success + error (unknown profile -> exit 4)
    let (c, j) = run_mgit_json(ws.root(), &["push", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "push");
    let (c, j) = run_mgit_json(
        ws.root(),
        &["push", "--profile", "no-such-profile", "--json"],
    );
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");

    // 8. `resume` error (not resumable / no checkpoint) + success via materialized conflict
    let (c, j) = run_mgit_json(ws.root(), &["resume", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["status"], "failed");

    let resume_ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("resume ws");
    resume_ws
        .write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    resume_ws
        .create_conflict_pair("alpha", "master", "src_tmp", "prod", "c.txt")
        .expect("conflict");
    let r_alpha = resume_ws.repo("alpha").expect("alpha");
    r_alpha.checkout("master").expect("m");
    r_alpha
        .run_git(&["reset", "--hard", "src_tmp"])
        .expect("reset");
    r_alpha.push("origin", "master").expect("pm");
    r_alpha.push_set_upstream("origin", "prod").expect("pp");
    let (c, _) = run_mgit_json(
        resume_ws.root(),
        &[
            "merge",
            "--from",
            "master",
            "--to",
            "prod",
            "--materialize-conflicts",
            "--no-push",
            "--json",
        ],
    );
    assert_eq!(c, 2);
    r_alpha
        .write_file("c.txt", "line 1: resolved\nline 2: shared\n")
        .expect("resolve");
    r_alpha.stage(&["c.txt"]).expect("stage");
    let (c, j) = run_mgit_json(resume_ws.root(), &["resume", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "resume");

    // 9. `abort` success + error (missing run_id)
    let (c, j) = run_mgit_json(resume_ws.root(), &["abort", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "abort");
    let (c, j) = run_mgit_json(
        resume_ws.root(),
        &["abort", "--run-id", "20990101-000000-ffff", "--json"],
    );
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");

    // 10. `rename` success + error (protected branch blocked -> exit 3)
    ws.repo("alpha")
        .expect("alpha")
        .create_branch("tmp/a")
        .expect("tmp/a");
    let (c, j) = run_mgit_json(
        ws.root(),
        &[
            "rename",
            "--branches",
            "tmp/a",
            "--from-prefix",
            "tmp/",
            "--to-prefix",
            "done/",
            "--json",
        ],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "rename");
    let (c, j) = run_mgit_json(
        ws.root(),
        &[
            "rename",
            "--branches",
            "master",
            "--from-prefix",
            "m",
            "--to-prefix",
            "x",
            "--json",
        ],
    );
    assert_eq!(c, 3);
    assert_eq!(j["status"], "blocked");

    // 11. `exec` success + error (empty cmd -> exit 4; failing cmd -> exit 1)
    let (c, j) = run_mgit_json(ws.root(), &["exec", "--json", "--", "echo", "hello"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "exec");
    let (c, j) = run_mgit_json(ws.root(), &["exec", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");
    let (c, j) = run_mgit_json(ws.root(), &["exec", "--shell", "--json", "--", "exit 7"]);
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");

    // 12. `config migrate` success + error (no config in empty dir)
    let (c, j) = run_mgit_json(ws.root(), &["config", "migrate", "--json"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "config migrate");
    let (c, j) = run_mgit_json(empty_dir.path(), &["config", "migrate", "--json"]);
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");

    // 13. Bonus: clap CLI parse error with `--json` MUST still emit valid JSON v1 with exit 4 & zero ANSI!
    let (c, j) = run_mgit_json(ws.root(), &["deploy", "--prod", "--json"]);
    assert_eq!(c, 4);
    assert_eq!(j["status"], "failed");
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");

    // 14. Bonus: `--jsonl` streaming emits 1 valid JSON object per line with zero ANSI!
    let jsonl_res = run_mgit(ws.root(), &["status", "--jsonl"]);
    assert_eq!(jsonl_res.exit_code, 0);
    assert!(!jsonl_res.stdout.contains('\x1b'));
    let lines: Vec<&str> = jsonl_res.stdout.lines().collect();
    assert!(lines.len() >= 3, "expected repo events + run_finished line");
    for line in &lines {
        let v: Value = serde_json::from_str(line).expect("valid jsonl line");
        assert_eq!(v["schema_version"], 1);
    }
    let last: Value = serde_json::from_str(lines.last().expect("last")).expect("last json");
    assert_eq!(last["event"], "run_finished");
    assert_eq!(last["envelope"]["exit_code"], 0);
}
