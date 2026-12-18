use mock_repo::MockWorkspace;
use mogit_git::{GitRepo, InProgressOp, ProcessGitRunner};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const MOGIT_BIN: &str = env!("CARGO_BIN_EXE_mogit");

struct CmdResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn run_mogit(cwd: &Path, args: &[&str]) -> CmdResult {
    let output = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("spawn mogit binary");
    CmdResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).expect("stdout utf-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr utf-8"),
    }
}

fn run_mogit_json(cwd: &Path, args: &[&str]) -> (i32, Value) {
    let res = run_mogit(cwd, args);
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

    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "master", "--to", "prod"],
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

    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "master", "--to", "prod"],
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
    let (fail_code, fail_json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--from",
            "feature/x",
            "--to",
            "prod",
            "--missing-branch",
            "fail",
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
    let (skip_code, skip_json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "feature/x", "--to", "prod"],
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

    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "feature", "--to", "prod"],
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

    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "orphan-x", "--to", "prod"],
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
    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "feature", "--to", "prod"],
    );
    assert_eq!(code, 0);
    let r = find_repo(&json, "alpha");
    assert_eq!(r["action"], "skipped");
    assert_eq!(r["push_status"], "skipped_not_merged");
    assert_eq!(r["issues"][0]["code"], "no_tree_change");
    assert_eq!(r["issues"][0]["severity"], "warning");
    assert_eq!(repo.rev_parse("prod").expect("oid"), prod_before);

    // 2. `no_tree_change = "fail"` -> exit 3, blocked, zero mutations
    let cfg_path = ws.root().join(".mogit/config.toml");
    let orig_cfg = fs::read_to_string(&cfg_path).expect("read cfg");
    fs::write(
        &cfg_path,
        orig_cfg.replace(
            "no_tree_change = \"warn_skip\"",
            "no_tree_change = \"fail\"",
        ),
    )
    .expect("write fail policy");
    let (fail_code, fail_json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "feature", "--to", "prod"],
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
    let (merge_code, merge_json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "feature", "--to", "prod"],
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

    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "master", "--to", "prod"],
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
    let (code, json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
            "--materialize-conflicts",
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
        Some(mogit_git::InProgressOp::Merging)
    );

    // 2. Resolve conflict in r2 and stage
    r2.write_file("src/conflict.txt", "line 1: resolved\nline 2: shared\n")
        .expect("resolve");
    r2.stage(&["src/conflict.txt"]).expect("stage");

    // 3. Resume -> merges remaining repos, pushes all 3, restores r2 back to feature
    let (resume_code, resume_json) = run_mogit_json(ws.root(), &["--json", "deploy", "--resume"]);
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
    // -> `mogit abort --json` aborts r2, resets r1's local `prod` ref to prev_target_oid, and restores r2 to `feature`.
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
        let (m_code, _) = run_mogit_json(
            ws.root(),
            &[
                "--json",
                "deploy",
                "--local-only",
                "--from",
                "master",
                "--to",
                "prod",
                "--materialize-conflicts",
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
            .merge_no_worktree(mogit_git::NoWorktreeMergeOpts {
                source_ref: "refs/heads/master".to_string(),
                target_branch: "prod".to_string(),
                message: "Merge master into prod".to_string(),
                sign: false,
            })
            .expect("local merge r1");
        assert_ne!(r1.rev_parse("prod").expect("oid"), r1_prod_before);

        let mut cp = mogit_core::load_checkpoint(ws.root(), None).expect("load cp");
        let r1_cp = cp.repos.iter_mut().find(|r| r.name == "r1").expect("r1 cp");
        r1_cp.new_target_oid = Some(r1_outcome.new_target_oid);
        r1_cp.state = mogit_core::RepoCheckpointState::Merged;
        r1_cp.push_status = mogit_core::PushStatus::NotRequested;
        mogit_core::save_checkpoint(ws.root(), &cp).expect("save cp");

        let (a_code, a_json) = run_mogit_json(ws.root(), &["--json", "deploy", "--abort"]);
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

        // Deploy with --no-fetch so r1 pushes (tier 0) and r2 hits NonFastForward -> RebaseConflict (tier 1)
        let (m_code, m_json) = run_mogit_json(
            ws.root(),
            &[
                "--json",
                "deploy",
                "--from",
                "master",
                "--to",
                "prod",
                "--no-fetch",
            ],
        );
        assert_eq!(m_code, 2);
        assert_eq!(find_repo(&m_json, "r1")["push_status"], "pushed");
        assert_eq!(find_repo(&m_json, "r2")["action"], "paused_conflict");
        let r1_pushed_oid = r1.rev_parse("prod").expect("r1 pushed oid");

        let (a_code, a_json) = run_mogit_json(ws.root(), &["--json", "deploy", "--abort"]);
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

    // Step 1: `deploy --prepare` freezes local merges without pushing
    let (m_code, m_json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--prepare",
            "--from",
            "master",
            "--to",
            "prod",
        ],
    );
    assert_eq!(m_code, 0);
    assert_eq!(m_json["checkpoint"]["resumable"], true);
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

    #[cfg(unix)]
    let push_order_log = {
        use std::os::unix::fs::PermissionsExt;
        let log_path = ws.root().join("push_order.log");
        for name in ["base", "mid", "app"] {
            let hook = ws
                .bare_remote_path(name)
                .expect("bare")
                .join("hooks/pre-receive");
            fs::write(
                &hook,
                format!(
                    "#!/bin/sh\necho {name} >> '{}'\nexit 0\n",
                    log_path.display()
                ),
            )
            .expect("write pre-receive");
            let mut perms = fs::metadata(&hook).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&hook, perms).expect("chmod");
        }
        log_path
    };

    // Step 2: `mogit --jsonl deploy --resume` verifies ascending `push_tier` execution order + JSON envelope
    let p_out = run_mogit(ws.root(), &["--jsonl", "deploy", "--resume"]);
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
        .filter(|e| e["event"] == "repo_finished" && e["repo"]["push_status"] == "pushed")
        .map(|e| e["repo"]["name"].as_str().expect("repo name"))
        .collect();
    assert_eq!(pushed_order, vec!["base", "app"]);
    #[cfg(unix)]
    {
        let actual_remote_order: Vec<String> = fs::read_to_string(&push_order_log)
            .expect("read push_order.log")
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(actual_remote_order, vec!["base", "app"]);
    }

    let p_json = &events.last().expect("run_finished")["envelope"];
    let repos_arr = p_json["repos"].as_array().expect("repos");
    let tiers: Vec<u64> = repos_arr
        .iter()
        .map(|r| r["push_tier"].as_u64().expect("tier"))
        .collect();
    assert_eq!(tiers, vec![0, 1, 2]);
    assert_eq!(find_repo(p_json, "base")["push_status"], "pushed");
    assert_eq!(find_repo(p_json, "mid")["action"], "skipped");
    assert_eq!(
        find_repo(p_json, "mid")["push_status"],
        "skipped_not_merged"
    );
    assert_eq!(find_repo(p_json, "app")["push_status"], "pushed");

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

    let (code, json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
            "--no-fetch",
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

    let (st_code, st_json) = run_mogit_json(ws.root(), &["--json", "status"]);
    assert_eq!(st_code, 0);
    assert_eq!(
        find_repo(&st_json, "alpha")["after"]["dirty_files"],
        serde_json::json!(["文档/测试 文件.txt"])
    );

    let (add_code, add_json) = run_mogit_json(
        ws.root(),
        &[
            "--repos",
            "alpha",
            "--json",
            "add",
            "--",
            "文档/测试 文件.txt",
        ],
    );
    assert_eq!(add_code, 0);
    assert_eq!(find_repo(&add_json, "alpha")["action"], "ok");

    let (cm_code, cm_json) = run_mogit_json(
        ws.root(),
        &[
            "--repos",
            "alpha",
            "--json",
            "commit",
            "-m",
            "chore: 提交中文文件",
        ],
    );
    assert_eq!(cm_code, 0);
    assert_eq!(find_repo(&cm_json, "alpha")["action"], "committed");

    assert_eq!(
        mogit_core::common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]),
        "fs-feature/中文"
    );

    let (rn_code, rn_json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "rename",
            "--branches",
            "fs-feature/中文一,fs-feature/中文二",
            "--from-prefix",
            "fs-feature/中文",
            "--to-prefix",
            "release/版本",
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
fn scenario_13_legacy_v0_to_v4_auto_migration_dry_run_parallel_and_unrelated_config() {
    let versions = ["V0", "V1", "V2", "V3", "V4"];
    for ver in versions {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha", "beta"])
            .build()
            .expect("build ws");
        for name in ["alpha", "beta"] {
            setup_branch_pair(&ws, name, "prod");
        }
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

        // 1. `--dry-run` on legacy V0-V4 workspace performs in-memory migration with ZERO disk writes!
        let (dry_code, dry_json) = run_mogit_json(
            ws.root(),
            &["--dry-run", "--json", "deploy", "--flow", "prod"],
        );
        assert_eq!(dry_code, 0, "dry-run deploy --flow prod failed for {ver}");
        assert_eq!(dry_json["status"], "planned");
        assert_eq!(dry_json["workspace"]["config_source"], "config.toml");
        assert_eq!(fs::read(&cfg_path).expect("re-read"), original_bytes);
        assert!(!ws.root().join(".mogit").exists());

        // 2. First normal command (`status`, or concurrent parallel `status` on V4) automatically
        //    migrates `config.toml` -> `.mogit/config.toml` and deletes `config.toml` (no `.bak`)!
        if ver == "V4" {
            std::thread::scope(|s| {
                let mut children = Vec::new();
                for _ in 0..4 {
                    children.push(s.spawn(|| run_mogit_json(ws.root(), &["--json", "status"])));
                }
                for h in children {
                    let (c, j) = h.join().expect("join parallel mogit");
                    assert_eq!(c, 0, "parallel open on V4 failed: {j}");
                    assert_eq!(j["workspace"]["config_source"], ".mogit/config.toml");
                }
            });
        } else {
            let (st_code, st_json) = run_mogit_json(ws.root(), &["--json", "status"]);
            assert_eq!(st_code, 0, "status failed for {ver}");
            assert_eq!(st_json["workspace"]["config_source"], ".mogit/config.toml");
        }

        let dot_mogit_cfg = ws.root().join(".mogit").join("config.toml");
        assert!(
            dot_mogit_cfg.is_file(),
            "expected .mogit/config.toml for {ver}"
        );
        assert!(
            !cfg_path.exists(),
            "legacy config.toml must be removed for {ver}"
        );
        assert!(
            !ws.root().join("config.toml.bak").exists(),
            "config.toml.bak must NOT be created for {ver}"
        );
        let migrated_toml = fs::read_to_string(&dot_mogit_cfg).expect("read migrated v5");
        assert!(migrated_toml.contains("[[flows.prod.steps]]"));
        let reloaded_v5 = mogit_core::load_workspace_config(ws.root()).expect("reload migrated v5");
        assert_eq!(reloaded_v5.config.flows["prod"].steps[0].from, "master");
        assert_eq!(reloaded_v5.config.flows["prod"].steps[0].to, "prod");
        if ver == "V4" {
            assert_eq!(reloaded_v5.config.state.used_branches, vec!["feat/a"]);
        }
    }

    // 3. Unrelated application `config.toml` in root is NEVER claimed or deleted!
    let app_dir = TempDir::new().expect("app dir");
    let app_cfg = app_dir.path().join("config.toml");
    let app_raw = "[http]\nlisten = \"0.0.0.0:3000\"\nworkers = 4\n";
    fs::write(&app_cfg, app_raw).expect("write app config.toml");
    let (code, json) = run_mogit_json(app_dir.path(), &["--json", "status"]);
    assert_eq!(code, 1);
    assert_eq!(json["status"], "failed");
    assert_eq!(
        fs::read_to_string(&app_cfg).expect("app cfg intact"),
        app_raw
    );
    assert!(!app_dir.path().join(".mogit").exists());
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

    let lock_path = ws.root().join(".mogit").join("lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    lock_file.try_lock().expect("acquire OS exclusive lock");

    // Spawn real mogit child process while parent holds OS lock (both deploy & passthrough exit 5)
    let (code, json) = run_mogit_json(
        ws.root(),
        &["--json", "deploy", "--from", "master", "--to", "prod"],
    );
    assert_eq!(code, 5);
    assert_eq!(json["status"], "failed");
    assert_eq!(json["issues"][0]["code"], "workspace_locked");

    let (st_locked_code, st_locked_json) = run_mogit_json(ws.root(), &["--json", "status"]);
    assert_eq!(st_locked_code, 5);
    assert_eq!(st_locked_json["issues"][0]["code"], "workspace_locked");

    drop(lock_file);

    let (st_code, _) = run_mogit_json(ws.root(), &["--json", "status"]);
    assert_eq!(st_code, 0);
}

#[test]
fn scenario_15_non_interactive_stdout_purity_across_all_subcommands() {
    // 1. `setup` success + error (already exists without -y) + `init --scan` migration guard
    let init_ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .build()
        .expect("init ws");
    let (c, j) = run_mogit_json(init_ws.root(), &["--yes", "--json", "setup", "--scan"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "setup");
    let (c, j) = run_mogit_json(init_ws.root(), &["--json", "setup", "--scan"]);
    assert_eq!(c, 4);
    assert_eq!(j["status"], "failed");
    let (c, j) = run_mogit_json(init_ws.root(), &["--json", "init", "--scan"]);
    assert_eq!(c, 4);
    assert!(
        j["issues"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("mogit setup --scan")
    );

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

    // 2. `status` passthrough success + missing config hint + suffix `--json` passed to git (NOT mogit JSON mode!)
    let (c, j) = run_mogit_json(ws.root(), &["--json", "status"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "status");
    let empty_dir = TempDir::new().expect("empty dir");
    let (c, j) = run_mogit_json(empty_dir.path(), &["--json", "status"]);
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");
    assert!(
        j["issues"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("mogit setup --scan")
    );
    let suffix_json = run_mogit(ws.root(), &["status", "--json"]);
    assert_ne!(suffix_json.exit_code, 0);
    assert!(
        serde_json::from_str::<Value>(&suffix_json.stdout).is_err(),
        "suffix `--json` after `status` must NOT enter mogit JSON mode: {}",
        suffix_json.stdout
    );

    // 3. `fetch` passthrough success + unknown remote error (exit 1)
    let (c, j) = run_mogit_json(ws.root(), &["--json", "fetch"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "fetch");
    let (c, _) = run_mogit_json(ws.root(), &["--json", "fetch", "nonexistent"]);
    assert_eq!(c, 1);

    // 4. `switch` & `checkout -- <path>` passthrough adapters
    ws.repo("alpha")
        .expect("alpha")
        .create_branch("dev")
        .expect("dev");
    ws.repo("beta")
        .expect("beta")
        .create_branch("dev")
        .expect("dev");
    let (c, j) = run_mogit_json(ws.root(), &["--json", "switch", "dev"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "switch");
    assert_eq!(find_repo(&j, "alpha")["action"], "switched");
    let (c, _) = run_mogit_json(ws.root(), &["--json", "switch"]);
    assert_eq!(c, 1);
    ws.repo("alpha")
        .expect("alpha")
        .write_file("README.md", "dirty restore\n")
        .expect("dirty readme");
    let (co_c, co_j) = run_mogit_json(
        ws.root(),
        &["--repos", "alpha", "--json", "checkout", "--", "README.md"],
    );
    assert_eq!(co_c, 0);
    assert_eq!(
        find_repo(&co_j, "alpha")["action"],
        "ok",
        "path restore `checkout -- README.md` must NOT report `switched`"
    );

    // 5. `add` + `commit` passthrough success + `commit` without `-m` failing via `GIT_EDITOR=false`
    ws.repo("alpha")
        .expect("alpha")
        .write_file("note.txt", "hello\n")
        .expect("write");
    let (c, _) = run_mogit_json(
        ws.root(),
        &["--repos", "alpha", "--json", "add", "note.txt"],
    );
    assert_eq!(c, 0);
    let (c, j) = run_mogit_json(
        ws.root(),
        &["--repos", "alpha", "--json", "commit", "-m", "chore: note"],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "commit");
    assert_eq!(find_repo(&j, "alpha")["action"], "committed");

    ws.repo("alpha")
        .expect("alpha")
        .write_file("note2.txt", "needs editor\n")
        .expect("write note2");
    ws.repo("alpha")
        .expect("alpha")
        .stage(&["note2.txt"])
        .expect("stage note2");
    let (c, _) = run_mogit_json(ws.root(), &["--repos", "alpha", "--json", "commit"]);
    assert_eq!(
        c, 1,
        "captured commit without -m must fail via GIT_EDITOR=false"
    );
    ws.repo("alpha")
        .expect("alpha")
        .run_git(&["reset", "--hard", "HEAD"])
        .expect("clean note2");

    // 6. `deploy --local-only` success + missing `--from/--to` in non-interactive -> exit 4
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
    let (c, j) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--local-only",
            "--from",
            "master",
            "--to",
            "prod",
        ],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "deploy");
    let (c, j) = run_mogit_json(ws.root(), &["--json", "deploy", "--local-only"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "non_interactive_required");

    // 7. `push` passthrough success + prefix `--dry-run` rejection (exit 4) + unknown `--profile` (exit 4)
    let (c, j) = run_mogit_json(ws.root(), &["--json", "push", "origin", "prod"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "push");
    let (c, j) = run_mogit_json(ws.root(), &["--dry-run", "--json", "push"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");
    let (c, j) = run_mogit_json(
        ws.root(),
        &["--profile", "no-such-profile", "--json", "push"],
    );
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");

    // 8. `deploy --resume` error (not resumable / no checkpoint) + success via materialized conflict
    let (c, j) = run_mogit_json(ws.root(), &["--json", "deploy", "--resume"]);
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
    let (c, _) = run_mogit_json(
        resume_ws.root(),
        &[
            "--json",
            "deploy",
            "--local-only",
            "--from",
            "master",
            "--to",
            "prod",
            "--materialize-conflicts",
        ],
    );
    assert_eq!(c, 2);
    r_alpha
        .write_file("c.txt", "line 1: resolved\nline 2: shared\n")
        .expect("resolve");
    r_alpha.stage(&["c.txt"]).expect("stage");
    let (c, j) = run_mogit_json(resume_ws.root(), &["--json", "deploy", "--resume"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "resume");

    // 9. `deploy --abort` success + error (missing run_id) + retired `manual` passthrough note
    let (c, j) = run_mogit_json(resume_ws.root(), &["--json", "deploy", "--abort"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "abort");
    let (c, j) = run_mogit_json(
        resume_ws.root(),
        &[
            "--json",
            "deploy",
            "--abort",
            "--run-id",
            "20990101-000000-ffff",
        ],
    );
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");
    let (c, j) = run_mogit_json(ws.root(), &["--repos", "alpha", "--json", "manual"]);
    assert_eq!(c, 1);
    assert!(j["issues"].as_array().expect("issues").iter().any(|iss| {
        iss["message"]
            .as_str()
            .unwrap_or_default()
            .contains("mogit exec")
    }));

    // 10. `rename` success + error (protected branch blocked -> exit 3)
    ws.repo("alpha")
        .expect("alpha")
        .create_branch("tmp/a")
        .expect("tmp/a");
    let (c, j) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "rename",
            "--branches",
            "tmp/a",
            "--from-prefix",
            "tmp/",
            "--to-prefix",
            "done/",
        ],
    );
    assert_eq!(c, 0);
    assert_eq!(j["command"], "rename");
    let (c, j) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "rename",
            "--branches",
            "master",
            "--from-prefix",
            "m",
            "--to-prefix",
            "x",
        ],
    );
    assert_eq!(c, 3);
    assert_eq!(j["status"], "blocked");

    // 11. `exec` success + error (empty cmd -> exit 4; failing cmd -> exit 1)
    let (c, j) = run_mogit_json(ws.root(), &["--json", "exec", "--", "echo", "hello"]);
    assert_eq!(c, 0);
    assert_eq!(j["command"], "exec");
    let (c, j) = run_mogit_json(ws.root(), &["--json", "exec"]);
    assert_eq!(c, 4);
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");
    let (c, j) = run_mogit_json(ws.root(), &["--json", "exec", "--shell", "--", "exit 7"]);
    assert_eq!(c, 1);
    assert_eq!(j["status"], "failed");

    // 12. Retired `migrate` & `config migrate` fail via Git passthrough (exit 1) with automatic-migration hint
    for retired in [
        &["--repos", "alpha", "--json", "migrate"][..],
        &["--repos", "alpha", "--json", "config", "migrate"][..],
    ] {
        let (c, j) = run_mogit_json(ws.root(), retired);
        assert_eq!(c, 1);
        assert_eq!(j["status"], "failed");
        assert!(
            j["issues"]
                .as_array()
                .expect("issues")
                .iter()
                .any(|iss| iss["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("migrated automatically")),
            "expected automatic-migration hint for {retired:?}: {j}"
        );
    }

    // 13. Bonus: own-command parse error with prefix `--json` MUST emit valid JSON v1 with exit 4 & zero ANSI!
    let (c, j) = run_mogit_json(ws.root(), &["--json", "deploy", "--prod"]);
    assert_eq!(c, 4);
    assert_eq!(j["status"], "failed");
    assert_eq!(j["issues"][0]["code"], "invalid_arguments");

    // 14. Bonus: `--jsonl` streaming emits 1 valid JSON object per line with zero ANSI!
    let jsonl_res = run_mogit(ws.root(), &["--jsonl", "status"]);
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

#[test]
fn resume_and_abort_cli_dry_run_e2e() {
    let ws = MockWorkspace::builder()
        .with_repos(["r1", "r2"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");

    for name in ["r1", "r2"] {
        setup_branch_pair(&ws, name, "prod");
    }

    // r1: clean commit on master -> pushed to origin/master, checked out on feature.
    let r1 = ws.repo("r1").expect("r1");
    r1.commit_file("r1.txt", "clean change\n", "feat r1")
        .expect("r1 commit");
    r1.push("origin", "master").expect("push r1 master");
    r1.checkout_new_branch("feature").expect("r1 feature");

    // r2: conflicting shared.txt between prod and master, both pushed to origin, checked out on feature.
    let r2 = ws.repo("r2").expect("r2");
    r2.checkout("prod").expect("r2 prod");
    r2.commit_file("shared.txt", "prod line\n", "prod shared")
        .expect("r2 prod commit");
    r2.push("origin", "prod").expect("push r2 prod");
    r2.checkout("master").expect("r2 master");
    r2.commit_file("shared.txt", "master line\n", "master shared")
        .expect("r2 master commit");
    r2.push("origin", "master").expect("push r2 master");
    r2.checkout_new_branch("feature").expect("r2 feature");

    let (m_code, _m_json) = run_mogit_json(
        ws.root(),
        &[
            "--json",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
            "--materialize-conflicts",
        ],
    );
    assert_eq!(m_code, 2);

    let r1_bare = ws.bare_remote_path("r1").expect("r1 bare");
    let r2_bare = ws.bare_remote_path("r2").expect("r2 bare");
    let r1_remote_before = bare_rev_parse(r1_bare, "refs/heads/prod");
    let r2_remote_before = bare_rev_parse(r2_bare, "refs/heads/prod");
    let r2_prod_before = r2.rev_parse("HEAD").expect("r2 head before");

    // 1. `--dry-run --json deploy --abort` must be read-only and keep MERGE_HEAD + resumable checkpoint.
    let (a_code, a_json) = run_mogit_json(ws.root(), &["--dry-run", "--json", "deploy", "--abort"]);
    assert_eq!(a_code, 0);
    assert_eq!(a_json["status"], "planned");
    assert_eq!(
        r2.current_branch().expect("r2 branch").as_deref(),
        Some("prod")
    );
    let r2_gw = GitRepo::open(r2.path(), ProcessGitRunner).expect("open r2");
    assert_eq!(
        r2_gw.status().expect("r2 status").in_progress,
        Some(InProgressOp::Merging)
    );
    let latest_after_abort: Value = serde_json::from_str(
        &fs::read_to_string(ws.root().join(".mogit/runs/latest.json")).expect("read latest.json"),
    )
    .expect("parse latest.json");
    assert_eq!(latest_after_abort["resumable"], true);

    // 2. Resolve shared.txt in r2, then `--dry-run --json deploy --resume` must not commit or push.
    r2.write_file("shared.txt", "resolved\n").expect("write");
    r2.stage(&["shared.txt"]).expect("stage");

    let (r_code, r_json) =
        run_mogit_json(ws.root(), &["--dry-run", "--json", "deploy", "--resume"]);
    assert_eq!(r_code, 0);
    assert_eq!(r_json["status"], "planned");
    assert_eq!(bare_rev_parse(r1_bare, "refs/heads/prod"), r1_remote_before);
    assert_eq!(bare_rev_parse(r2_bare, "refs/heads/prod"), r2_remote_before);
    assert_eq!(r2.rev_parse("HEAD").expect("r2 head after"), r2_prod_before);
    assert_eq!(
        r2_gw.status().expect("r2 status after").in_progress,
        Some(InProgressOp::Merging)
    );
    let latest_after_resume: Value = serde_json::from_str(
        &fs::read_to_string(ws.root().join(".mogit/runs/latest.json")).expect("read latest.json"),
    )
    .expect("parse latest.json");
    assert_eq!(latest_after_resume["resumable"], true);
}

#[test]
fn finding_3_sigint_waits_for_git_halts_next_tier_and_exits_130() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let ws = MockWorkspace::builder()
        .with_repos(["tier0", "tier1"])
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
name = "tier0"
path = "tier0"
tags = ["default"]
push_tier = 0

[[repos]]
name = "tier1"
path = "tier1"
tags = ["default"]
push_tier = 1
depends_on = ["tier0"]

[profiles.default]
include_tags = ["default"]

[state]
used_branches = []
"#,
    )
    .expect("v5");

    for name in ["tier0", "tier1"] {
        setup_branch_pair(&ws, name, "prod");
        let r = ws.repo(name).expect("repo");
        r.commit_file(format!("{name}.txt"), "v1\n", "feat")
            .expect("commit");
        r.push("origin", "master").expect("push master");
        r.checkout_new_branch("feature").expect("feature");
    }

    let tier1_remote_before = bare_rev_parse(
        ws.bare_remote_path("tier1").expect("bare"),
        "refs/heads/prod",
    );

    let marker = ws.root().join("tier0_hook_started");
    let hook = ws
        .bare_remote_path("tier0")
        .expect("bare")
        .join("hooks/pre-receive");
    fs::write(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\nsleep 2\nexit 0\n", marker.display()),
    )
    .expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args([
            "-y",
            "--non-interactive",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn mogit deploy");

    // Wait until tier0's pre-receive hook is actively running.
    let wait_start = Instant::now();
    while !marker.exists() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(10),
            "timed out waiting for tier0 pre-receive hook marker"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Send SIGINT directly to `mogit`.
    let kill_status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT");
    assert!(kill_status.success());

    let output = child.wait_with_output().expect("wait mogit");
    #[cfg(unix)]
    let terminated_by_sigint = {
        use std::os::unix::process::ExitStatusExt;
        output.status.signal() == Some(2) || output.status.code() == Some(130)
    };
    #[cfg(not(unix))]
    let terminated_by_sigint = output.status.code() == Some(130);
    assert!(
        terminated_by_sigint,
        "expected SIGINT termination (signal 2 / exit 130); status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("tier1").expect("bare"),
            "refs/heads/prod"
        ),
        tier1_remote_before,
        "tier1 MUST NOT be pushed after SIGINT during tier0 push"
    );
}

#[test]
fn finding_15_exec_preserves_duplicate_and_blank_lines_e2e() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");

    let res = run_mogit(
        ws.root(),
        &[
            "--non-interactive",
            "exec",
            "--shell",
            "--",
            "printf 'hi\\nhi\\n\\ndone\\n'",
        ],
    );
    assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
    assert!(
        res.stdout.contains("    hi\n    hi\n\n    done\n"),
        "expected duplicate and blank lines preserved verbatim, got:\n{:?}",
        res.stdout
    );
}

#[test]
fn cli_bare_mogit_and_help_pages_are_clean_and_documented() {
    let bare = Command::new(MOGIT_BIN).output().expect("run bare mogit");
    let bare_stdout = String::from_utf8(bare.stdout).expect("utf8");
    let bare_stderr = String::from_utf8(bare.stderr).expect("utf8");
    assert_eq!(bare.status.code(), Some(0), "stderr: {bare_stderr}");
    assert!(
        bare_stdout.contains("Usage: mogit"),
        "bare stdout:\n{bare_stdout}"
    );
    assert!(
        !bare_stdout.contains("✗ error:") && !bare_stderr.contains("✗ error:"),
        "bare mogit must not print error prefix; stdout:\n{bare_stdout}\nstderr:\n{bare_stderr}"
    );

    let top_help = Command::new(MOGIT_BIN)
        .arg("--help")
        .output()
        .expect("--help");
    let top_out = String::from_utf8(top_help.stdout).expect("utf8");
    assert_eq!(top_help.status.code(), Some(0));
    assert!(
        top_out.contains("Built-in Commands:")
            && !top_out.contains("Own Commands:")
            && top_out.contains("deploy")
            && top_out.contains("setup")
            && top_out.contains("rename")
            && top_out.contains("exec")
            && !top_out.contains("  migrate ")
            && top_out.contains("Git Passthrough"),
        "top help:\n{top_out}"
    );

    let deploy_help = Command::new(MOGIT_BIN)
        .args(["deploy", "--help"])
        .output()
        .expect("deploy --help");
    let deploy_out = String::from_utf8(deploy_help.stdout).expect("utf8");
    assert_eq!(deploy_help.status.code(), Some(0));
    assert!(
        deploy_out.contains("push_tier")
            && deploy_out.contains("--from")
            && deploy_out.contains("--local-only")
            && deploy_out.contains("--prepare")
            && deploy_out.contains("--resume")
            && deploy_out.contains("--abort"),
        "deploy help:\n{deploy_out}"
    );
}

#[test]
fn round2_finding_2_sigint_aborts_parent_shell_loop_before_next_deploy_step() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "test");
    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    api.commit_file("f.txt", "feat\n", "feat").expect("commit");
    api.push("origin", "master").expect("push master");
    api.checkout_new_branch("feature").expect("feature");

    let prod_remote_before =
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod");

    let marker = ws.root().join("hook_started");
    let hook = ws
        .bare_remote_path("api")
        .expect("bare")
        .join("hooks/pre-receive");
    fs::write(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\nsleep 2\nexit 0\n", marker.display()),
    )
    .expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    // Run a real `bash` loop deploying `test` then `prod` in its own process group,
    // and send SIGINT to the process group when `test` starts pushing!
    let mut sh_cmd = Command::new("bash");
    sh_cmd
        .args([
            "-c",
            "for t in test prod; do \"$1\" -C \"$2\" -y --non-interactive deploy --from master --to \"$t\"; done",
            "bash",
            MOGIT_BIN,
            ws.root().to_str().expect("ws utf8"),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        sh_cmd.process_group(0);
    }
    let sh_child = sh_cmd.spawn().expect("spawn bash loop");
    let pgid = sh_child.id();

    let wait_start = Instant::now();
    while !marker.exists() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(10),
            "timed out waiting for pre-receive hook"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Send SIGINT to bash + mogit process group (simulating terminal Ctrl-C).
    // Pass a negative process group ID directly to the OS. External kill implementations
    // disagree on whether a negative argument is a signal option or a process group.
    mogit_git::signal_process_group(pgid as i32, mogit_git::SIGINT);

    let _output = sh_child.wait_with_output().expect("wait bash");
    // Because mogit re-raises SIGINT via WCE, bash MUST abort the `for` loop and NEVER push `prod`!
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod"),
        prod_remote_before,
        "bash loop continued to `prod` after SIGINT!"
    );
}

#[test]
fn round2_findings_4_and_11_empty_repos_cli_fails_and_docs_match_v5_cli() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");

    let (code, json) = run_mogit_json(
        ws.root(),
        &[
            "-y", "--repos", "", "--json", "deploy", "--from", "master", "--to", "prod",
        ],
    );
    assert_eq!(code, 4, "empty --repos must exit 4: {json}");
    assert_eq!(json["issues"][0]["code"], "invalid_arguments");

    // Verify docs contain zero outdated `merge ... --no-push` commands.
    for rel in [
        "README.md",
        "docs/spec/architecture.md",
        "skills/mogit/SKILL.md",
        "skills/mogit/references/cli-reference.md",
        "skills/mogit/references/json-protocol.md",
        "skills/mogit/references/config-and-topology.md",
        "docs/archive/dev-journal.md",
        "docs/archive/guide.md",
        "docs/archive/milestones.md",
    ] {
        let content =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).expect("read doc");
        assert!(
            !content.contains("--no-push"),
            "{rel} still contains obsolete `--no-push` flag"
        );
    }
}

#[cfg(unix)]
#[test]
fn double_sigint_waits_on_first_and_force_kills_process_group_on_second() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    fn wait_for_pid_file(path: &Path) -> String {
        let start = Instant::now();
        loop {
            if let Ok(content) = fs::read_to_string(path) {
                let trimmed = content.trim();
                if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                    return trimmed.to_string();
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for pid file {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_pid_dead(pid: &str) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1000) {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = Command::new("kill").args(["-9", pid]).status();
        panic!("grandchild process {pid} survived second SIGINT force-kill");
    }

    // Case A: `git push` itself traps/ignores SIGINT (simulating a stuck or non-interruptible git
    // subprocess holding a child process open). Put a tiny `git` shim ahead of real `git` on PATH
    // that delegates all commands except `push` to real git.
    let real_git = String::from_utf8(
        Command::new("which")
            .arg("git")
            .output()
            .expect("which git")
            .stdout,
    )
    .expect("utf8 git path")
    .trim()
    .to_string();

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    api.commit_file("a.txt", "feat\n", "feat").expect("commit");
    api.push("origin", "master").expect("push master");

    let git_sleep_pid_file = ws.root().join("git_sleep.pid");
    let shim_dir = ws.root().join(".test-bin");
    fs::create_dir_all(&shim_dir).expect("mkdir shim_dir");
    let git_shim = shim_dir.join("git");
    fs::write(
        &git_shim,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"push\" ]; then\n    trap '' INT\n    sleep 30 &\n    spid=$!\n    echo \"$spid\" > '{}'\n    wait \"$spid\"\n    exit 0\n  fi\ndone\nexec '{}' \"$@\"\n",
            git_sleep_pid_file.display(),
            real_git
        ),
    )
    .expect("write git shim");
    let mut perms = fs::metadata(&git_shim).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&git_shim, perms).expect("chmod");

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(shim_dir.as_os_str());
    new_path.push(":");
    new_path.push(orig_path);

    let mut deploy_child = Command::new(MOGIT_BIN)
        .env("PATH", &new_path)
        .arg("-C")
        .arg(ws.root())
        .args([
            "-y",
            "--non-interactive",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn deploy");

    let git_sleep_pid = wait_for_pid_file(&git_sleep_pid_file);

    // 1st SIGINT: mogit forwards SIGINT once and cooperatively blocks waiting for git.
    assert!(
        Command::new("kill")
            .args(["-INT", &deploy_child.id().to_string()])
            .status()
            .expect("1st SIGINT")
            .success()
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        deploy_child.try_wait().expect("try_wait").is_none(),
        "1st SIGINT must not force-kill git; mogit should wait cooperatively"
    );

    // 2nd SIGINT: mogit immediately SIGKILLs git's process group and exits via SIGINT.
    let force_start = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-INT", &deploy_child.id().to_string()])
            .status()
            .expect("2nd SIGINT")
            .success()
    );
    let deploy_out = deploy_child.wait_with_output().expect("wait deploy");
    assert!(
        force_start.elapsed() < Duration::from_secs(3),
        "2nd SIGINT took too long ({:?})",
        force_start.elapsed()
    );
    assert!(
        deploy_out.status.signal() == Some(2) || deploy_out.status.code() == Some(130),
        "expected SIGINT exit, got {:?}",
        deploy_out.status
    );
    assert_pid_dead(&git_sleep_pid);

    // Case B: `mogit exec` shell command ignores SIGINT.
    let exec_sleep_pid_file = ws.root().join("exec_sleep.pid");
    let exec_script = format!(
        "trap '' INT; sleep 30 & spid=$!; echo \"$spid\" > '{}'; wait \"$spid\"",
        exec_sleep_pid_file.display()
    );
    let mut exec_child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["--non-interactive", "exec", "--shell", "--", &exec_script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn exec");

    let exec_sleep_pid = wait_for_pid_file(&exec_sleep_pid_file);

    // 1st SIGINT: waits cooperatively.
    assert!(
        Command::new("kill")
            .args(["-INT", &exec_child.id().to_string()])
            .status()
            .expect("1st SIGINT exec")
            .success()
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        exec_child.try_wait().expect("try_wait exec").is_none(),
        "1st SIGINT must not force-kill exec child"
    );

    // 2nd SIGINT: immediately SIGKILLs exec process group and exits via SIGINT.
    let exec_force_start = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-INT", &exec_child.id().to_string()])
            .status()
            .expect("2nd SIGINT exec")
            .success()
    );
    let exec_out = exec_child.wait_with_output().expect("wait exec");
    assert!(
        exec_force_start.elapsed() < Duration::from_secs(3),
        "2nd SIGINT on exec took too long ({:?})",
        exec_force_start.elapsed()
    );
    assert!(
        exec_out.status.signal() == Some(2) || exec_out.status.code() == Some(130),
        "expected SIGINT exit for exec, got {:?}",
        exec_out.status
    );
    assert_pid_dead(&exec_sleep_pid);
}

#[cfg(unix)]
#[test]
fn round3_p1_4_second_sigint_kills_surviving_grandchild_after_leader_exits_and_pre_push_hook() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    fn wait_pid(path: &Path) -> String {
        let start = Instant::now();
        loop {
            if let Ok(raw) = fs::read_to_string(path) {
                let s = raw.trim();
                if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                    return s.to_string();
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_dead(pid: &str) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1200) {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = Command::new("kill").args(["-9", pid]).status();
        panic!("grandchild process {pid} survived 2nd SIGINT after leader exited");
    }

    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    api.commit_file("a.txt", "feat\n", "feat").expect("commit");
    api.push("origin", "master").expect("push master");

    // Case A: `mogit exec` direct shell leader exits on 1st SIGINT while grandchild ignores SIGINT.
    let exec_pid_file = ws.root().join("leader_exit_exec.pid");
    let script = format!(
        "trap 'exit 130' INT; (trap '' INT; sleep 30 & echo $! > '{}'; wait) & wait",
        exec_pid_file.display()
    );
    let exec_child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["--non-interactive", "exec", "--shell", "--", &script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn exec");
    let exec_gpid = wait_pid(&exec_pid_file);

    assert!(
        Command::new("kill")
            .args(["-INT", &exec_child.id().to_string()])
            .status()
            .expect("1st SIGINT")
            .success()
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        Command::new("kill")
            .args(["-INT", &exec_child.id().to_string()])
            .status()
            .expect("2nd SIGINT")
            .success()
    );
    let exec_out = exec_child.wait_with_output().expect("wait exec");
    assert!(
        exec_out.status.signal() == Some(2) || exec_out.status.code() == Some(130),
        "exec exit: {:?}",
        exec_out.status
    );
    assert_dead(&exec_gpid);

    // Case B: real `git push` whose `pre-push` hook spawns a SIGINT-ignoring child while `git push`
    // exits on 1st SIGINT.
    let hook_pid_file = ws.root().join("pre_push_grandchild.pid");
    let pre_push = api.path().join(".git/hooks/pre-push");
    fs::write(
        &pre_push,
        format!(
            "#!/bin/sh\ntrap '' INT\nsleep 30 &\necho $! > '{}'\nwait\n",
            hook_pid_file.display()
        ),
    )
    .expect("write pre-push");
    let mut perms = fs::metadata(&pre_push).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&pre_push, perms).expect("chmod");

    let deploy_child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args([
            "-y",
            "--non-interactive",
            "deploy",
            "--from",
            "master",
            "--to",
            "prod",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn deploy");
    let hook_gpid = wait_pid(&hook_pid_file);

    assert!(
        Command::new("kill")
            .args(["-INT", &deploy_child.id().to_string()])
            .status()
            .expect("1st SIGINT deploy")
            .success()
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        Command::new("kill")
            .args(["-INT", &deploy_child.id().to_string()])
            .status()
            .expect("2nd SIGINT deploy")
            .success()
    );
    let deploy_out = deploy_child.wait_with_output().expect("wait deploy");
    assert!(
        deploy_out.status.signal() == Some(2) || deploy_out.status.code() == Some(130),
        "deploy exit: {:?}",
        deploy_out.status
    );
    assert_dead(&hook_gpid);
}

#[cfg(unix)]
#[test]
fn round3_p1_3_raw_mode_sigint_aborts_parent_bash_loop_and_pipeline() {
    for with_pipe in [false, true] {
        let ws = MockWorkspace::builder()
            .with_repos(["api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "test", "prod"])
            .expect("v5");
        setup_branch_pair(&ws, "api", "test");
        setup_branch_pair(&ws, "api", "prod");
        let api = ws.repo("api").expect("api");
        api.commit_file("p.txt", "feat\n", "feat").expect("commit");
        api.push("origin", "master").expect("push master");
        api.checkout_new_branch("feature").expect("feature");

        let prod_before =
            bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod");

        // Drive `/bin/bash` in a real PTY and send raw `\x03` (Ctrl-C) when `inquire`'s Push
        // confirmation prompt appears in raw mode (`!ISIG`).
        let bash_cmd = if with_pipe {
            format!(
                "for t in test prod; do '{}' -C '{}' deploy --from master --to \"$t\" | cat; done",
                MOGIT_BIN,
                ws.root().display()
            )
        } else {
            format!(
                "for t in test prod; do '{}' -C '{}' deploy --from master --to \"$t\"; done",
                MOGIT_BIN,
                ws.root().display()
            )
        };
        let py_driver = r#"
import os, pty, select, subprocess, sys, time

cmd = sys.argv[1]
master, slave = pty.openpty()
proc = subprocess.Popen(
    ["/bin/bash", "-c", cmd],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = b""
sent = False
deadline = time.time() + 15.0
while time.time() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf += chunk
        if not sent and b"Push `test`" in buf:
            time.sleep(0.1)
            os.write(master, b"\x03")
            sent = True
    if proc.poll() is not None:
        break

os.close(master)
rc = proc.wait(timeout=5)
sys.stdout.buffer.write(buf)
sys.exit(0 if sent else 2)
"#;
        let out = Command::new("python3")
            .args(["-c", py_driver, &bash_cmd])
            .output()
            .expect("run python3 pty driver");
        let transcript = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "PTY driver failed (with_pipe={with_pipe}): status={:?}\nstdout:\n{transcript}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !transcript.contains("Push `prod`"),
            "bash loop MUST NOT advance to `prod` after raw-mode Ctrl-C (with_pipe={with_pipe}):\n{transcript}"
        );
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/prod"),
            prod_before,
            "remote `prod` must not be updated after raw-mode Ctrl-C (with_pipe={with_pipe})"
        );
    }
}

#[cfg(unix)]
#[test]
fn round3_p1_5_ctrl_c_at_confirm_restores_switched_worktree_to_original_branch_e2e() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "prod"])
        .expect("v5");
    let cfg_path = ws.root().join(".mogit/config.toml");
    let cfg = fs::read_to_string(&cfg_path)
        .expect("read cfg")
        .replace("no_worktree_merge = true", "no_worktree_merge = false");
    fs::write(&cfg_path, cfg).expect("disable no_worktree_merge");

    setup_branch_pair(&ws, "api", "prod");
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feature").expect("feature");
    api.commit_file("f.txt", "feat\n", "feat").expect("commit");
    api.push_set_upstream("origin", "feature").expect("push");

    let py_driver = r#"
import os, pty, select, subprocess, sys, time

mogit_bin, ws_root = sys.argv[1], sys.argv[2]
master, slave = pty.openpty()
proc = subprocess.Popen(
    [mogit_bin, "-C", ws_root, "deploy", "--from", "feature", "--to", "prod"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = b""
sent = False
deadline = time.time() + 15.0
while time.time() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf += chunk
        if not sent and b"Push `prod`" in buf:
            time.sleep(0.1)
            os.write(master, b"\x03")
            sent = True
    if proc.poll() is not None:
        break

os.close(master)
proc.wait(timeout=5)
sys.stdout.buffer.write(buf)
sys.exit(0 if sent else 2)
"#;
    let out = Command::new("python3")
        .args([
            "-c",
            py_driver,
            MOGIT_BIN,
            ws.root().to_str().expect("ws utf8"),
        ])
        .output()
        .expect("run pty driver");
    assert!(
        out.status.success(),
        "PTY driver failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        api.run_git(&["symbolic-ref", "--short", "HEAD"])
            .expect("head")
            .stdout
            .trim(),
        "feature",
        "worktree MUST be restored back to `feature` after Ctrl-C at push confirm"
    );
}

#[cfg(unix)]
#[test]
fn case_12_merge_push_hint_preserves_repos_and_exclude_scope_e2e() {
    let make_ws = || {
        let ws = MockWorkspace::builder()
            .with_repos(["a", "b"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "main"])
            .expect("v5");
        for name in ["a", "b"] {
            setup_branch_pair(&ws, name, "main");
            let r = ws.repo(name).expect("repo");
            r.checkout("main").expect("main");
            r.checkout_new_branch("feature").expect("feature");
            r.commit_file(format!("{name}_feat.txt"), "feature\n", "feat")
                .expect("commit feature");
            r.push_set_upstream("origin", "feature")
                .expect("push feature");
            r.checkout("main").expect("back to main");
        }
        // Give `b` an extra local-only commit on `main` so pushing `b` would leak unlisted work.
        ws.repo("b")
            .expect("b")
            .commit_file("draft.txt", "unlisted\n", "local draft")
            .expect("draft commit");
        ws
    };

    let run_decline_push_pty = |ws_root: &Path, scope_flag: &str, scope_val: &str| -> String {
        let py_driver = r#"
import os, pty, select, subprocess, sys, time

mogit_bin, ws_root, scope_flag, scope_val = sys.argv[1:5]
master, slave = pty.openpty()
proc = subprocess.Popen(
    [mogit_bin, "-C", ws_root, scope_flag, scope_val, "deploy", "--from", "feature", "--to", "main"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = b""
sent = False
deadline = time.time() + 15.0
while time.time() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf += chunk
        if not sent and b"Push `main`" in buf:
            time.sleep(0.05)
            os.write(master, b"n\r")
            sent = True
    if proc.poll() is not None:
        while True:
            r2, _, _ = select.select([master], [], [], 0.05)
            if not r2:
                break
            try:
                c2 = os.read(master, 4096)
                if not c2:
                    break
                buf += c2
            except OSError:
                break
        break

os.close(master)
rc = proc.wait(timeout=5)
sys.stdout.buffer.write(buf)
sys.exit(0 if (sent and rc == 0) else 2)
"#;
        let out = Command::new("python3")
            .args([
                "-c",
                py_driver,
                MOGIT_BIN,
                ws_root.to_str().expect("ws utf8"),
                scope_flag,
                scope_val,
            ])
            .output()
            .expect("run decline-push pty");
        let transcript = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "decline-push PTY failed: status={:?}\nstdout:\n{transcript}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        mogit_cli::envelope::strip_ansi(&transcript)
    };

    // Subcase A: `--repos a` must be preserved in prefix position before `push origin main`.
    let ws_repos = make_ws();
    let b_remote_before = bare_rev_parse(
        ws_repos.bare_remote_path("b").expect("b bare"),
        "refs/heads/main",
    );
    let plain_repos = run_decline_push_pty(ws_repos.root(), "--repos", "a");
    let hint_repos = plain_repos
        .lines()
        .find(|line| line.contains("Not pushed. Run: mogit"))
        .unwrap_or_else(|| panic!("expected push hint in PTY transcript:\n{plain_repos}"));
    assert!(
        hint_repos.contains("Not pushed. Run: mogit --repos a push origin main"),
        "push hint lost prefix `--repos a` or `push origin main`: {hint_repos}"
    );
    assert!(
        !hint_repos.contains("--exclude"),
        "unexpected `--exclude` in hint: {hint_repos}"
    );
    assert_eq!(
        bare_rev_parse(
            ws_repos.bare_remote_path("b").expect("b bare"),
            "refs/heads/main"
        ),
        b_remote_before
    );
    assert_ne!(
        ws_repos
            .repo("b")
            .expect("b")
            .rev_parse("main")
            .expect("tip")
            .as_str(),
        b_remote_before.as_str()
    );

    // Subcase B: `--exclude b` must also be preserved in prefix position before `push origin main`.
    let ws_excl = make_ws();
    let b_local_before = ws_excl
        .repo("b")
        .expect("b")
        .rev_parse("main")
        .expect("b main tip");
    let plain_excl = run_decline_push_pty(ws_excl.root(), "--exclude", "b");
    let hint_excl = plain_excl
        .lines()
        .find(|line| line.contains("Not pushed. Run: mogit"))
        .unwrap_or_else(|| panic!("expected push hint in PTY transcript:\n{plain_excl}"));
    assert!(
        hint_excl.contains("Not pushed. Run: mogit --exclude b push origin main"),
        "push hint lost prefix `--exclude b` or `push origin main`: {hint_excl}"
    );
    assert!(
        !hint_excl.contains("--repos"),
        "unexpected `--repos` in hint: {hint_excl}"
    );
    assert_eq!(
        ws_excl
            .repo("b")
            .expect("b")
            .rev_parse("main")
            .expect("b tip after"),
        b_local_before,
        "excluded repo `b` must not be modified by deploy"
    );
}

#[cfg(unix)]
#[test]
fn case_31_second_ctrl_c_stops_worktree_restoration_without_starting_next_repo_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "main"])
        .expect("v5");
    let cfg_path = ws.root().join(".mogit/config.toml");
    let cfg = fs::read_to_string(&cfg_path)
        .expect("read cfg")
        .replace("no_worktree_merge = true", "no_worktree_merge = false");
    fs::write(&cfg_path, cfg).expect("disable no_worktree_merge");

    let start_log = ws.root().join("start");
    let done_log = ws.root().join("done");

    for name in ["a", "b"] {
        setup_branch_pair(&ws, name, "main");
        let r = ws.repo(name).expect("repo");
        r.checkout("main").expect("main");
        r.checkout_new_branch("feature").expect("feature");
        r.commit_file(format!("{name}.txt"), "feat\n", "feat")
            .expect("commit");
        r.push_set_upstream("origin", "feature")
            .expect("push feature");

        let hook_path = r.path().join(".git/hooks/post-checkout");
        fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\nif test \"$(git branch --show-current)\" = feature; then\n  echo {name} >> '{}'\n  sleep 2\n  echo {name} >> '{}'\nfi\n",
                start_log.display(),
                done_log.display()
            ),
        )
        .expect("write post-checkout hook");
        let mut perms = fs::metadata(&hook_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms).expect("chmod");
    }

    let py_driver = r#"
import fcntl, os, pty, select, signal, struct, sys, termios, time
from pathlib import Path

mogit_bin, ws_root, start_file, done_file = sys.argv[1:5]
pid, master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 95, 0, 0))
    os.environ.pop("CI", None)
    os.environ["TERM"] = "xterm-256color"
    os.chdir(ws_root)
    os.execv(mogit_bin, [mogit_bin, "deploy", "--from", "feature", "--to", "main"])

buf = b""
def pump(timeout):
    global buf
    end = time.monotonic() + timeout
    while True:
        rem = end - time.monotonic()
        if rem <= 0:
            break
        r, _, _ = select.select([master], [], [], min(rem, 0.05))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk

# Wait for Push `main` prompt, then send 1st Ctrl-C to trigger worktree restoration cleanup.
deadline = time.monotonic() + 15.0
saw_prompt = False
while time.monotonic() < deadline:
    pump(0.05)
    if b"Push `main`" in buf:
        saw_prompt = True
        break
    done_pid, status = os.waitpid(pid, os.WNOHANG)
    if done_pid:
        sys.stderr.write(f"mogit exited before prompt: status={status}\n")
        sys.exit(2)

if not saw_prompt:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.stderr.write("timed out waiting for Push `main` prompt\n")
    sys.exit(2)

time.sleep(0.05)
os.write(master, b"\x03")

# Wait until the first repo's post-checkout hook starts sleeping during restoration.
start_path = Path(start_file)
done_path = Path(done_file)
wait_deadline = time.monotonic() + 10.0
while time.monotonic() < wait_deadline and not start_path.exists():
    pump(0.02)

if not start_path.exists():
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.stderr.write("timed out waiting for first post-checkout hook to start\n")
    sys.exit(3)

pump(0.07)
started = start_path.read_text().splitlines()

# Send 2nd Ctrl-C: must abort restoration immediately without starting the 2nd repo or letting hook finish.
tick = time.monotonic()
os.write(master, b"\x03")

wait_end = time.monotonic() + 8.0
status = None
while time.monotonic() < wait_end:
    pump(0.02)
    done_pid, st = os.waitpid(pid, os.WNOHANG)
    if done_pid:
        status = st
        break

if status is None:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.stderr.write("timed out waiting for mogit to exit after 2nd Ctrl-C\n")
    sys.exit(4)

elapsed = time.monotonic() - tick
os.close(master)
rc = -os.WTERMSIG(status) if os.WIFSIGNALED(status) else os.WEXITSTATUS(status)
now = start_path.read_text().splitlines()
if rc not in (-signal.SIGINT, 130):
    sys.stderr.write(f"unexpected exit rc={rc}\n")
    sys.exit(5)
if now != started:
    sys.stderr.write(f"2nd repo hook started after 2nd Ctrl-C: before={started} after={now}\n")
    sys.exit(6)
if done_path.exists():
    sys.stderr.write(f"post-checkout hook finished after 2nd Ctrl-C: {done_path.read_text()}\n")
    sys.exit(7)
if elapsed >= 1.8:
    sys.stderr.write(f"2nd Ctrl-C took too long ({elapsed:.2f}s)\n")
    sys.exit(8)
sys.exit(0)
"#;

    let out = Command::new("python3")
        .args([
            "-c",
            py_driver,
            MOGIT_BIN,
            ws.root().to_str().expect("ws utf8"),
            start_log.to_str().expect("start utf8"),
            done_log.to_str().expect("done utf8"),
        ])
        .output()
        .expect("run python3 pty driver");
    assert!(
        out.status.success(),
        "double-Ctrl-C restoration test failed: status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn case_20_playground_example_refuses_non_empty_unrelated_dir_e2e() {
    let dir = TempDir::new().expect("temp dir");
    let notes_path = dir.path().join("my-notes.txt");
    let original_contents = "important user notes\n";
    fs::write(&notes_path, original_contents).expect("write notes");

    let profile_dir = Path::new(MOGIT_BIN).parent().expect("mogit bin parent dir");
    let playground_bin = profile_dir.join("examples").join(if cfg!(windows) {
        "playground.exe"
    } else {
        "playground"
    });
    let mut build_cmd = Command::new(env!("CARGO"));
    build_cmd.current_dir(env!("CARGO_MANIFEST_DIR")).args([
        "build",
        "--offline",
        "--locked",
        "--quiet",
        "-p",
        "mock-repo",
        "--example",
        "playground",
    ]);
    if profile_dir.file_name().and_then(|n| n.to_str()) == Some("release") {
        build_cmd.arg("--release");
    }
    let build_out = build_cmd.output().expect("build playground example");
    assert!(
        build_out.status.success(),
        "building playground example failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        playground_bin.is_file(),
        "expected compiled playground example at {}",
        playground_bin.display()
    );

    let out = Command::new(&playground_bin)
        .arg(dir.path())
        .output()
        .expect("run playground example");
    assert!(
        !out.status.success(),
        "playground must refuse non-empty directory containing unrelated files; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        notes_path.is_file(),
        "unrelated file `my-notes.txt` was removed by playground!"
    );
    assert_eq!(
        fs::read_to_string(&notes_path).expect("read notes"),
        original_contents
    );
    assert!(
        !dir.path().join("workspace").exists() && !dir.path().join(".mogit-playground").exists(),
        "refused directory must not be partially initialized"
    );
}

#[test]
fn case_53_and_54_pty_commit_ctrl_c_post_commit_preserves_index_while_pre_commit_rolls_back_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let py_driver = r#"
import fcntl, os, pty, select, signal, struct, sys, termios, time
from pathlib import Path

mogit_bin, cwd, flag_file, msg = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
pid, master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 100, 0, 0))
    os.chdir(cwd)
    try:
        os.execv(mogit_bin, [mogit_bin, "commit", "-m", msg])
    finally:
        os._exit(127)

flag = Path(flag_file)
buf = bytearray()

def pump(timeout=0.05):
    r, _, _ = select.select([master], [], [], timeout)
    if r:
        try:
            chunk = os.read(master, 4096)
            if chunk:
                buf.extend(chunk)
        except OSError:
            pass

deadline = time.monotonic() + 10.0
while time.monotonic() < deadline and not flag.exists():
    pump(0.02)
    done_pid, st = os.waitpid(pid, os.WNOHANG)
    if done_pid:
        sys.stderr.write(f"mogit exited before hook flag: st={st} out={buf.decode(errors='replace')}\n")
        sys.exit(2)

if not flag.exists():
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.stderr.write("timed out waiting for hook flag\n")
    sys.exit(3)

time.sleep(0.05)
os.write(master, b"\x03")
wait_end = time.monotonic() + 10.0
status = None
while time.monotonic() < wait_end:
    pump(0.02)
    done_pid, st = os.waitpid(pid, os.WNOHANG)
    if done_pid:
        status = st
        break

if status is None:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.stderr.write("timed out waiting for mogit to exit after Ctrl-C\n")
    sys.exit(4)

os.close(master)
rc = -os.WTERMSIG(status) if os.WIFSIGNALED(status) else os.WEXITSTATUS(status)
if rc not in (-signal.SIGINT, 130):
    sys.stderr.write(f"unexpected exit rc={rc} out={buf.decode(errors='replace')}\n")
    sys.exit(5)
sys.exit(0)
"#;

    // Subcase A (#53): Ctrl-C inside `post-commit` hook AFTER commit landed ->
    // HEAD, Index, and Worktree MUST all match the landed commit (index NOT rolled back!).
    let ws_post = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("ws post");
    ws_post
        .write_default_config_v5("master", &["master"])
        .expect("v5");
    let a_post = ws_post.repo("a").expect("a");
    a_post
        .commit_file("a.txt", "v1\n", "init a")
        .expect("init a");
    let before_head_post = a_post.rev_parse("HEAD").expect("head before");

    let flag_post = ws_post.root().join("post-hook.started");
    let post_hook = a_post.path().join(".git/hooks/post-commit");
    fs::write(
        &post_hook,
        format!("#!/bin/sh\n: > '{}'\nsleep 3\n", flag_post.display()),
    )
    .expect("write post-commit");
    let mut perms = fs::metadata(&post_hook).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&post_hook, perms).expect("chmod");

    a_post.write_file("a.txt", "v2 landed\n").expect("write v2");
    a_post.run_git(&["add", "a.txt"]).expect("stage v2");

    let out_post = Command::new("python3")
        .args([
            "-c",
            py_driver,
            MOGIT_BIN,
            ws_post.root().to_str().expect("ws utf8"),
            flag_post.to_str().expect("flag utf8"),
            "landed post-commit",
        ])
        .output()
        .expect("run pty post-commit");
    assert!(
        out_post.status.success(),
        "pty post-commit driver failed: stderr={}",
        String::from_utf8_lossy(&out_post.stderr)
    );
    let after_head_post = a_post.rev_parse("HEAD").expect("head after");
    assert_ne!(
        after_head_post, before_head_post,
        "commit must have landed before post-commit hook"
    );
    let index_blob = a_post
        .run_git(&["show", ":a.txt"])
        .expect("git show :a.txt")
        .stdout;
    assert_eq!(
        index_blob, "v2 landed\n",
        "index MUST stay at v2 after post-commit Ctrl-C (must not revert to v1!)"
    );
    let diff_cached = a_post
        .run_git(&["diff", "--cached", "--name-only"])
        .expect("diff cached")
        .stdout;
    assert!(
        diff_cached.trim().is_empty(),
        "index must have zero staged diff against HEAD after landed commit: {diff_cached:?}"
    );

    // Subcase B (#54 control): Ctrl-C inside `pre-commit` hook BEFORE commit lands ->
    // HEAD unchanged AND pre-existing partial staging restored byte-for-byte!
    let ws_pre = MockWorkspace::builder()
        .with_repos(["a"])
        .with_bare_remotes(false)
        .build()
        .expect("ws pre");
    ws_pre
        .write_default_config_v5("master", &["master"])
        .expect("v5");
    let a_pre = ws_pre.repo("a").expect("a");
    a_pre
        .commit_file("a.txt", "v1\n", "init a")
        .expect("init a");
    a_pre
        .commit_file("other.txt", "o1\n", "init other")
        .expect("init other");
    let before_head_pre = a_pre.rev_parse("HEAD").expect("head before");

    // Pre-stage partial content in `other.txt` and `a.txt` before `mogit commit`.
    a_pre.write_file("other.txt", "o2 staged\n").expect("o2");
    a_pre.run_git(&["add", "other.txt"]).expect("stage other");
    a_pre
        .write_file("a.txt", "v1.5 pre-staged\n")
        .expect("v1.5");
    a_pre.run_git(&["add", "a.txt"]).expect("stage v1.5");
    a_pre
        .write_file("a.txt", "v2 worktree\n")
        .expect("v2 worktree");

    let flag_pre = ws_pre.root().join("pre-hook.started");
    let pre_hook = a_pre.path().join(".git/hooks/pre-commit");
    fs::write(
        &pre_hook,
        format!("#!/bin/sh\n: > '{}'\nsleep 3\n", flag_pre.display()),
    )
    .expect("write pre-commit");
    let mut perms_pre = fs::metadata(&pre_hook).expect("meta").permissions();
    perms_pre.set_mode(0o755);
    fs::set_permissions(&pre_hook, perms_pre).expect("chmod");

    let out_pre = Command::new("python3")
        .args([
            "-c",
            py_driver,
            MOGIT_BIN,
            ws_pre.root().to_str().expect("ws utf8"),
            flag_pre.to_str().expect("flag utf8"),
            "aborted pre-commit",
        ])
        .output()
        .expect("run pty pre-commit");
    assert!(
        out_pre.status.success(),
        "pty pre-commit driver failed: stderr={}",
        String::from_utf8_lossy(&out_pre.stderr)
    );
    assert_eq!(
        a_pre.rev_parse("HEAD").expect("head after pre"),
        before_head_pre,
        "HEAD must not advance when interrupted in pre-commit"
    );
    assert_eq!(
        a_pre
            .run_git(&["show", ":a.txt"])
            .expect("show :a.txt")
            .stdout,
        "v1.5 pre-staged\n",
        "pre-existing partial staging of a.txt must be restored"
    );
    assert_eq!(
        a_pre
            .run_git(&["show", ":other.txt"])
            .expect("show :other.txt")
            .stdout,
        "o2 staged\n",
        "pre-existing staging of other.txt must be preserved"
    );
}

#[test]
fn case_55_resume_push_hint_preserves_original_scope_and_excludes_aborted_or_skipped_repos_e2e() {
    let ws = MockWorkspace::builder()
        .with_repos(["a", "b"])
        .build()
        .expect("ws");
    ws.write_default_config_v5("main", &["main"]).expect("v5");

    let a = ws.repo("a").expect("a");
    let b = ws.repo("b").expect("b");
    let bare_b = ws.bare_remote_path("b").expect("bare b").to_path_buf();

    // Repo `a`: conflicting `feature` -> `main`.
    a.checkout_new_branch("main").expect("a main");
    a.commit_file("f", "base\n", "a base").expect("a base");
    a.push_set_upstream("origin", "main").expect("a push main");
    a.checkout_new_branch("feature").expect("a feat");
    a.commit_file("f", "feature\n", "a feat").expect("a feat");
    a.push_set_upstream("origin", "feature")
        .expect("a push feat");
    a.checkout("main").expect("a main");
    a.commit_file("f", "main\n", "a main c").expect("a main c");
    a.push_set_upstream("origin", "main").expect("a push main2");

    // Repo `b`: has an unrelated unpushed local commit on `main`!
    b.checkout_new_branch("main").expect("b main");
    b.commit_file("g", "base\n", "b base").expect("b base");
    b.push_set_upstream("origin", "main").expect("b push main");
    let b_remote_before = bare_rev_parse(&bare_b, "refs/heads/main");
    b.commit_file("unpushed.txt", "do not push\n", "b local only")
        .expect("b local only");

    // 1. `deploy --local-only` with `--repos a` pauses on conflict in `a`.
    let paused = run_mogit(
        ws.root(),
        &[
            "--non-interactive",
            "--repos",
            "a",
            "deploy",
            "--local-only",
            "--from",
            "feature",
            "--to",
            "main",
            "--materialize-conflicts",
        ],
    );
    assert_eq!(paused.exit_code, 2, "stderr: {}", paused.stderr);

    // Simulate a legacy pre-upgrade `mogit merge` checkpoint (`command = "merge"`, `local_only = false`, `push_intent = false`)
    let mut cp = mogit_core::load_checkpoint(ws.root(), None).expect("load paused cp");
    cp.command = "merge".to_string();
    cp.local_only = false;
    cp.push_intent = false;
    mogit_core::save_checkpoint(ws.root(), &cp).expect("save legacy merge cp");

    // 2. Resolve `a` and run FLAGLESS `mogit --non-interactive deploy --resume`!
    a.write_file("f", "resolved\n").expect("resolve a");
    a.run_git(&["add", "f"]).expect("add a");
    let resumed = run_mogit(ws.root(), &["--non-interactive", "deploy", "--resume"]);
    assert_eq!(resumed.exit_code, 0, "stderr: {}", resumed.stderr);

    let hint_line = resumed
        .stdout
        .lines()
        .find(|line| line.contains("Not pushed. Run: mogit"))
        .unwrap_or_else(|| {
            panic!(
                "expected push hint in resume stdout:\n{}\nstderr:\n{}",
                resumed.stdout, resumed.stderr
            )
        });
    assert!(
        hint_line.contains("Not pushed. Run: mogit --repos a push origin main"),
        "flagless resume push hint lost original `--repos a` scope: {hint_line}"
    );

    // 3. Execute the exact suggested command and verify `b` is NEVER pushed!
    let cmd_str = hint_line
        .split("Not pushed. Run: mogit ")
        .nth(1)
        .expect("extract suggested mogit args");
    let suggested_args: Vec<&str> = cmd_str.split_whitespace().collect();
    let mut full_args = vec!["--non-interactive"];
    full_args.extend(suggested_args);
    let pushed = run_mogit(ws.root(), &full_args);
    assert_eq!(
        pushed.exit_code, 0,
        "suggested push failed: {}",
        pushed.stderr
    );
    assert_eq!(
        bare_rev_parse(&bare_b, "refs/heads/main"),
        b_remote_before,
        "executing suggested push command MUST NOT push out-of-scope repo `b`!"
    );
}

#[test]
fn case_57_playground_refuses_unmarked_workspace_and_symlink_but_resets_owned_dir_e2e() {
    let profile_dir = Path::new(MOGIT_BIN).parent().expect("mogit bin parent dir");
    let playground_bin = profile_dir.join("examples").join(if cfg!(windows) {
        "playground.exe"
    } else {
        "playground"
    });
    let mut build_cmd = Command::new(env!("CARGO"));
    build_cmd.current_dir(env!("CARGO_MANIFEST_DIR")).args([
        "build",
        "--offline",
        "--locked",
        "--quiet",
        "-p",
        "mock-repo",
        "--example",
        "playground",
    ]);
    if profile_dir.file_name().and_then(|n| n.to_str()) == Some("release") {
        build_cmd.arg("--release");
    }
    let build_out = build_cmd.output().expect("build playground example");
    assert!(build_out.status.success());

    // 1. Unmarked directory containing `workspace/notes.txt` MUST be refused and preserved!
    let unowned = TempDir::new().expect("unowned dir");
    fs::create_dir_all(unowned.path().join("workspace")).expect("mkdir workspace");
    let notes = unowned.path().join("workspace/notes.txt");
    fs::write(&notes, "precious user notes\n").expect("write notes");
    let res_unowned = Command::new(&playground_bin)
        .arg(unowned.path())
        .output()
        .expect("run playground on unowned");
    assert!(
        !res_unowned.status.success(),
        "playground must refuse unmarked directory even if subdir is named `workspace`"
    );
    assert_eq!(
        fs::read_to_string(&notes).expect("notes intact"),
        "precious user notes\n"
    );
    assert!(!unowned.path().join(".mogit-playground").exists());

    // 2. Empty directory initializes cleanly with `.mogit-playground`, and subsequent reset succeeds.
    let owned = TempDir::new().expect("owned dir");
    let init_out = Command::new(&playground_bin)
        .arg(owned.path())
        .output()
        .expect("init owned playground");
    assert!(
        init_out.status.success(),
        "playground init failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(owned.path().join(".mogit-playground").is_file());
    assert!(owned.path().join("workspace/.mogit/config.toml").is_file());

    let reset_out = Command::new(&playground_bin)
        .arg(owned.path())
        .output()
        .expect("reset owned playground");
    assert!(
        reset_out.status.success(),
        "playground reset failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reset_out.stdout),
        String::from_utf8_lossy(&reset_out.stderr)
    );

    // 3. Symlink target directory MUST be refused without deleting symlink target contents.
    #[cfg(unix)]
    {
        let real_dir = TempDir::new().expect("real dir");
        fs::write(real_dir.path().join("keep.txt"), "keep\n").expect("keep");
        let link_parent = TempDir::new().expect("link parent");
        let link_path = link_parent.path().join("pg-link");
        std::os::unix::fs::symlink(real_dir.path(), &link_path).expect("symlink");
        let res_link = Command::new(&playground_bin)
            .arg(&link_path)
            .output()
            .expect("run playground on symlink");
        assert!(
            !res_link.status.success(),
            "playground must refuse symlink root"
        );
        assert!(real_dir.path().join("keep.txt").is_file());
    }
}

#[test]
fn passthrough_single_repo_raw_nul_and_binary_bytes_and_json_utf8_guard_e2e() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");

    let alpha = ws.repo("alpha").expect("alpha");
    let raw_binary: &[u8] = &[0xff, 0xfe, 0x00, 0x80, b'B', b'I', b'N'];
    fs::write(alpha.path().join("raw.bin"), raw_binary).expect("write raw.bin");
    alpha.run_git(&["add", "raw.bin"]).expect("stage raw.bin");
    alpha
        .run_git(&["commit", "-m", "add binary"])
        .expect("commit raw.bin");
    let blob_oid = alpha
        .run_git(&["rev-parse", "HEAD:raw.bin"])
        .expect("blob oid")
        .stdout
        .trim()
        .to_string();

    alpha.write_file("nul_test.txt", "dirty\n").expect("dirty");

    // 1. Single-repo `status -z` must match native `git status -z` byte-for-byte!
    let git_status_z = Command::new("git")
        .arg("-C")
        .arg(alpha.path())
        .args(["status", "-z"])
        .output()
        .expect("git status -z");
    let mogit_status_z = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["--repos", "alpha", "status", "-z"])
        .output()
        .expect("mogit status -z");
    assert_eq!(mogit_status_z.status.code(), Some(0));
    assert_eq!(mogit_status_z.stdout, git_status_z.stdout);

    // 2. `--json status -z` preserves valid UTF-8 NUL bytes (`\u0000`) inside `raw_outputs`.
    let (jz_code, jz_json) =
        run_mogit_json(ws.root(), &["--repos", "alpha", "--json", "status", "-z"]);
    assert_eq!(jz_code, 0);
    let raw_out = find_repo(&jz_json, "alpha")["raw_outputs"][0]["stdout"]
        .as_str()
        .expect("raw stdout");
    assert!(raw_out.contains('\0'));

    // 3. Single-repo `cat-file blob <oid>` writes exact non-UTF-8 binary bytes with ZERO lossy corruption!
    let mogit_blob = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["--repos", "alpha", "cat-file", "blob", &blob_oid])
        .output()
        .expect("mogit cat-file blob");
    assert_eq!(mogit_blob.status.code(), Some(0));
    assert_eq!(mogit_blob.stdout.as_slice(), raw_binary);

    // 4. `--json cat-file blob <oid>` rejects non-UTF-8 binary stdout instead of emitting U+FFFD!
    let (jb_code, jb_json) = run_mogit_json(
        ws.root(),
        &["--repos", "alpha", "--json", "cat-file", "blob", &blob_oid],
    );
    assert_eq!(jb_code, 1);
    assert_eq!(jb_json["status"], "failed");
    assert!(
        !jb_json.to_string().contains('\u{fffd}'),
        "JSON envelope must never silently substitute U+FFFD"
    );
}

#[test]
fn passthrough_piped_stdin_single_vs_multi_repo_and_piped_log_broken_pipe_e2e() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master"])
        .expect("v5");

    let alpha = ws.repo("alpha").expect("alpha");
    alpha.write_file("stdin.txt", "hello\n").expect("write");
    alpha.stage(&["stdin.txt"]).expect("stage");

    // 1. Multi-repo piped `commit -F -` MUST fail with exit 4 before touching any repo.
    let mut multi_child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["commit", "-F", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn multi stdin commit");
    multi_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"feat: multi stdin\n")
        .expect("write stdin");
    let multi_out = multi_child.wait_with_output().expect("wait multi");
    assert_eq!(multi_out.status.code(), Some(4));

    // 2. Single-repo piped `mogit --repos alpha commit -F -` forwards exact stdin bytes.
    let mut single_child = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["--repos", "alpha", "commit", "-F", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn single stdin commit");
    single_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"feat: piped stdin message\n")
        .expect("write stdin");
    let single_out = single_child.wait_with_output().expect("wait single");
    assert_eq!(
        single_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&single_out.stderr)
    );
    assert_eq!(
        alpha
            .run_git(&["log", "-1", "--format=%s"])
            .expect("log -1")
            .stdout
            .trim(),
        "feat: piped stdin message"
    );

    // 3. Piped `mogit log -5` writes plain grouped text without ANSI, and early downstream close exits cleanly.
    for i in 0..8 {
        alpha
            .commit_file(format!("f{i}.txt"), "x\n", &format!("c{i}"))
            .expect("commit");
    }
    let log_res = run_mogit(ws.root(), &["log", "-3", "--oneline"]);
    assert_eq!(log_res.exit_code, 0);
    assert!(!log_res.stdout.contains('\x1b'));
    assert!(log_res.stdout.contains("=== alpha ==="));
    assert!(log_res.stdout.contains("=== beta ==="));

    let mut early_close = Command::new(MOGIT_BIN)
        .arg("-C")
        .arg(ws.root())
        .args(["log", "--stat"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn piped mogit log");
    {
        let stdout = early_close.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        // Drop `reader` (closing stdout pipe immediately!)
    }
    let early_status = early_close.wait().expect("wait early_close");
    assert_eq!(early_status.code(), Some(0));
}

#[test]
fn passthrough_worktree_root_validation_and_root_repo_zero_mogit_pollution_e2e() {
    // 1. Subdir falling inside parent git repo & duplicate canonical worktree roots fail pre-execution.
    let ws = MockWorkspace::builder()
        .with_repos(["alpha", "beta"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");
    fs::create_dir_all(ws.repo("alpha").expect("alpha").path().join("sub")).expect("mkdir sub");
    ws.write_config_v5(
        r#"version = 5
[workspace]
default_profile = "default"
[[repos]]
name = "alpha_sub"
path = "alpha/sub"
tags = ["default"]
[[repos]]
name = "beta"
path = "beta"
tags = ["default"]
[profiles.default]
include_tags = ["default"]
"#,
    )
    .expect("write subdir cfg");
    let (sub_code, sub_json) = run_mogit_json(ws.root(), &["--json", "checkout", "-b", "nope"]);
    assert_eq!(sub_code, 1);
    assert_eq!(sub_json["status"], "failed");
    assert_ne!(
        ws.repo("beta")
            .expect("beta")
            .current_branch()
            .expect("branch")
            .as_deref(),
        Some("nope"),
        "pre-execution worktree root check must fail before mutating sibling repo `beta`"
    );

    ws.write_config_v5(
        r#"version = 5
[workspace]
default_profile = "default"
[[repos]]
name = "alpha1"
path = "alpha"
tags = ["default"]
[[repos]]
name = "alpha2"
path = "./alpha"
tags = ["default"]
[profiles.default]
include_tags = ["default"]
"#,
    )
    .expect("write dup cfg");
    let (dup_code, dup_json) = run_mogit_json(ws.root(), &["--json", "status"]);
    assert_eq!(dup_code, 1);
    assert_eq!(dup_json["status"], "failed");

    // 2. Root repo (`path = "."`) running `mogit add .` must NEVER create `.mogit/lock` or `.mogit/runs`.
    let root_dir = TempDir::new().expect("root repo dir");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root_dir.path())
            .args(["init", "-b", "master"])
            .status()
            .expect("git init")
            .success()
    );
    fs::create_dir_all(root_dir.path().join(".mogit")).expect("mkdir .mogit");
    fs::write(
        root_dir.path().join(".mogit/config.toml"),
        r#"version = 5
[workspace]
default_profile = "default"
[[repos]]
name = "root"
path = "."
tags = ["default"]
[profiles.default]
include_tags = ["default"]
"#,
    )
    .expect("write root config");
    fs::write(root_dir.path().join("hello.txt"), "hello\n").expect("write hello");

    let add_res = run_mogit(root_dir.path(), &["add", "hello.txt"]);
    assert_eq!(add_res.exit_code, 0, "stderr: {}", add_res.stderr);
    assert!(!root_dir.path().join(".mogit/lock").exists());
    assert!(!root_dir.path().join(".mogit/runs").exists());
    assert!(!root_dir.path().join(".mogit/history.jsonl").exists());
}
