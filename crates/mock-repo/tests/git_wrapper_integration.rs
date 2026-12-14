use git_wrapper::{
    GitError, GitRepo, InProgressOp, MergeOpts, MergePreview, NoWorktreeMergeOpts,
    ProcessGitRunner, PushOpts, RefRelation, check_git_version,
};
use mock_repo::{MockRepo, MockWorkspace};
use std::fs;

#[test]
fn real_git_version_meets_minimum_requirement() {
    let version = check_git_version(&ProcessGitRunner).expect("system git must be >= 2.38.0");
    assert!(!version.is_empty());
}

#[test]
fn open_handles_normal_repo_linked_worktree_and_non_git_dir() {
    let ws = MockWorkspace::builder()
        .with_repo("core")
        .build()
        .expect("build workspace");

    let core = ws.repo("core").expect("core repo");
    let git_repo = core.open_git_repo().expect("open core");
    assert_eq!(git_repo.toplevel(), core.path());
    assert_eq!(git_repo.git_dir(), git_repo.git_common_dir());

    // Create a linked worktree where `.git` is a file, not a directory.
    let wt_dir = ws.root().join("core-wt");
    let wt_mock = core
        .add_worktree(&wt_dir, "wt-branch", true)
        .expect("add linked worktree");
    assert!(wt_mock.path().join(".git").is_file());

    let wt_repo = wt_mock.open_git_repo().expect("open linked worktree");
    assert_eq!(wt_repo.toplevel(), wt_mock.path());
    assert_ne!(wt_repo.git_dir(), wt_repo.git_common_dir());
    assert_eq!(wt_repo.git_common_dir(), git_repo.git_common_dir());
    assert_eq!(
        wt_repo.symbolic_head_branch().expect("wt head"),
        Some("wt-branch".to_string())
    );

    // Non-git directory returns NotAGitRepo.
    let non_git = tempfile::tempdir().expect("tempdir");
    let err = GitRepo::open(non_git.path(), ProcessGitRunner).expect_err("not a git repo");
    assert!(matches!(err, GitError::NotAGitRepo(_)));
}

#[test]
fn compare_refs_covers_all_five_relations_including_orphan_branch() {
    let ws = MockWorkspace::builder()
        .with_repo("svc")
        .build()
        .expect("workspace");
    let repo = ws.repo("svc").expect("svc");

    // Same
    repo.create_branch("same-branch").expect("same branch");
    let git = repo.open_git_repo().expect("open");
    assert!(matches!(
        git.compare_refs("same-branch", "master").expect("same"),
        RefRelation::Same { .. }
    ));

    // FastForwardable: feature is 2 commits ahead of master
    repo.checkout_new_branch("feat-ff").expect("feat-ff");
    repo.commit_file("a.txt", "1\n", "c1").expect("c1");
    repo.commit_file("b.txt", "2\n", "c2").expect("c2");
    assert_eq!(
        git.compare_refs("feat-ff", "master").expect("ff"),
        RefRelation::FastForwardable { ahead: 2 }
    );

    // AlreadyMerged: master is 2 commits behind feat-ff (source=master, target=feat-ff)
    assert!(matches!(
        git.compare_refs("master", "feat-ff").expect("already merged"),
        RefRelation::AlreadyMerged { behind: 2, ref merge_bases } if !merge_bases.is_empty()
    ));

    // Diverged: create commit on master while feat-ff has 2 commits
    repo.checkout("master").expect("checkout master");
    repo.commit_file("master.txt", "m\n", "m1").expect("m1");
    assert!(matches!(
        git.compare_refs("feat-ff", "master").expect("diverged"),
        RefRelation::Diverged { ahead: 2, behind: 1, ref merge_bases } if !merge_bases.is_empty()
    ));

    // Unrelated: orphan branch
    repo.create_orphan_branch("orphan-doc", "doc.md", "orphan\n", "orphan root")
        .expect("orphan");
    assert!(matches!(
        git.compare_refs("orphan-doc", "master").expect("unrelated"),
        RefRelation::Unrelated { .. }
    ));
}

#[test]
fn preview_merge_detects_clean_clean_no_tree_change_and_conflict() {
    let ws = MockWorkspace::builder()
        .with_repo("app")
        .build()
        .expect("workspace");
    let repo = ws.repo("app").expect("app");
    let git = repo.open_git_repo().expect("open");

    // 1. Clean disjoint merge
    repo.checkout_new_branch("feat-clean").expect("feat-clean");
    let feat_oid = repo
        .commit_file("feature.txt", "hello\n", "add feature")
        .expect("commit feature");
    repo.checkout("master").expect("master");
    repo.commit_file("master_only.txt", "world\n", "add master")
        .expect("commit master");

    assert!(matches!(
        git.preview_merge("master", "feat-clean")
            .expect("clean preview"),
        MergePreview::Clean { .. }
    ));

    // 2. CleanNoTreeChange via cherry-pick (different commit history, identical resulting tree)
    repo.checkout_new_branch("target-cp").expect("target-cp");
    repo.cherry_pick(&feat_oid).expect("cherry-pick");
    assert!(matches!(
        git.preview_merge("target-cp", "feat-clean")
            .expect("no-tree-change preview"),
        MergePreview::CleanNoTreeChange { .. }
    ));

    // 3. Conflict via deterministic same-line conflict pair
    ws.create_conflict_pair("app", "master", "conflict-a", "conflict-b", "shared.txt")
        .expect("conflict pair");
    assert_eq!(
        git.preview_merge("conflict-a", "conflict-b")
            .expect("conflict preview"),
        MergePreview::Conflict {
            files: vec!["shared.txt".to_string()],
        }
    );
}

#[test]
fn merge_no_worktree_succeeds_while_dirty_on_feature_and_guards_checked_out_target() {
    let ws = MockWorkspace::builder()
        .with_repo("svc")
        .build()
        .expect("workspace");
    let repo = ws.repo("svc").expect("svc");

    // Prepare target `prod` and source `master` with disjoint commits.
    repo.create_branch("prod").expect("create prod");
    repo.commit_file("release.txt", "v1\nline2\n", "master release")
        .expect("master commit");

    // Switch to `feature/dirty` and leave tracked + untracked dirty files.
    repo.checkout_new_branch("feature/dirty")
        .expect("checkout feature/dirty");
    repo.write_file("README.md", "dirty local edits\n")
        .expect("dirty tracked");
    repo.write_file("scratch.tmp", "untracked dirty\n")
        .expect("dirty untracked");

    let git = repo.open_git_repo().expect("open");
    let prev_prod = git.resolve_commit("prod").expect("prev prod");

    // Zero-checkout merge `master` into `prod` while dirty on `feature/dirty`.
    let outcome = git
        .merge_no_worktree(NoWorktreeMergeOpts {
            source_ref: "master".to_string(),
            target_branch: "prod".to_string(),
            message: "Merge branch 'master' into prod".to_string(),
            sign: false,
        })
        .expect("no-worktree merge should succeed despite dirty feature worktree");

    assert_eq!(outcome.prev_target_oid, prev_prod);
    assert_eq!(outcome.parents.len(), 2);
    assert_eq!(outcome.diff_stat.files, 1);
    assert_eq!(outcome.diff_stat.insertions, 2);
    assert_eq!(outcome.changed_files, vec!["release.txt"]);

    // Verify `prod` points to a real 2-parent merge commit.
    let prod_parents = git.commit_parents("prod").expect("prod parents");
    assert_eq!(prod_parents.len(), 2);
    assert_eq!(prod_parents[0], prev_prod);

    // Verify worktree remained untouched on `feature/dirty` with dirty files intact!
    let st = git.status().expect("status");
    assert_eq!(st.branch.as_deref(), Some("feature/dirty"));
    assert!(st.is_dirty());
    assert_eq!(
        fs::read_to_string(repo.path().join("README.md")).expect("read README"),
        "dirty local edits\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("scratch.tmp")).expect("read scratch"),
        "untracked dirty\n"
    );

    // Hard guard: refuse no-worktree merge when target branch IS checked out.
    let err = git
        .merge_no_worktree(NoWorktreeMergeOpts {
            source_ref: "master".to_string(),
            target_branch: "feature/dirty".to_string(),
            message: "should fail".to_string(),
            sign: false,
        })
        .expect_err("must refuse checked-out target");
    assert!(matches!(
        err,
        GitError::TargetBranchCheckedOut { branch, .. } if branch == "feature/dirty"
    ));
}

#[test]
fn status_and_diffs_handle_utf8_spaced_paths_renames_and_binary_files() {
    let ws = MockWorkspace::builder()
        .with_repo("docs")
        .build()
        .expect("workspace");
    let repo = ws.repo("docs").expect("docs");

    let base_oid = repo
        .commit_file(
            "目录 一/旧 文件.txt",
            "line1\nline2\nline3\n",
            "add utf8 file",
        )
        .expect("commit utf8");

    // Rename the Chinese spaced file and add a binary file + untracked spaced file.
    repo.rename_file("目录 一/旧 文件.txt", "目录 二/新 文件.txt")
        .expect("rename utf8 file");
    repo.write_bytes("assets/图标 logo.bin", &[0u8, 159, 146, 150, 0, 1, 2, 3])
        .expect("write binary");
    repo.stage_all().expect("stage rename + binary");

    repo.write_file("未跟踪 文件.log", "temp\n")
        .expect("write untracked");

    let git = repo.open_git_repo().expect("open");
    let st = git.status().expect("status");
    assert!(st.staged_files.contains(&"目录 二/新 文件.txt".to_string()));
    assert!(
        st.staged_files
            .contains(&"assets/图标 logo.bin".to_string())
    );
    assert_eq!(st.untracked_files, vec!["未跟踪 文件.log"]);

    let new_oid = git
        .commit("rename utf8 and add binary")
        .expect("commit via git-wrapper");

    let (stat, files) = git
        .diff_numstat_between(&base_oid, &new_oid)
        .expect("diff_numstat_between");
    assert_eq!(stat.files, 2);
    assert_eq!(stat.insertions, 0);
    assert_eq!(stat.deletions, 0);
    assert!(files.contains(&"目录 二/新 文件.txt".to_string()));
    assert!(files.contains(&"assets/图标 logo.bin".to_string()));

    let name_status = git
        .diff_name_status(&format!("{base_oid}..{new_oid}"))
        .expect("diff_name_status");
    let renamed = name_status
        .iter()
        .find(|e| e.status.starts_with('R'))
        .expect("rename entry");
    assert_eq!(renamed.orig_path.as_deref(), Some("目录 一/旧 文件.txt"));
    assert_eq!(renamed.path, "目录 二/新 文件.txt");
}

#[test]
fn worktree_merge_conflict_continue_abort_and_push_non_fast_forward_recovery() {
    let ws = MockWorkspace::builder()
        .with_repo("api")
        .build()
        .expect("workspace");
    let repo = ws.repo("api").expect("api");
    let git = repo.open_git_repo().expect("open");

    // 1. Worktree conflict -> InProgressOp::Merging -> resolve -> merge_continue -> 2 parents
    ws.create_conflict_pair("api", "master", "target-m", "source-m", "conf.txt")
        .expect("conflict pair");
    git.switch("target-m").expect("switch target-m");
    let err = git
        .merge_worktree(
            "source-m",
            MergeOpts {
                no_ff: true,
                no_commit: false,
                edit: false,
                message: Some("Merge source-m into target-m".to_string()),
            },
        )
        .expect_err("must conflict");
    assert!(
        matches!(err, GitError::MergeConflict { ref files, .. } if files == &vec!["conf.txt".to_string()])
    );

    let st = git.status().expect("conflict status");
    assert_eq!(st.in_progress, Some(InProgressOp::Merging));
    assert_eq!(st.unmerged_files, vec!["conf.txt"]);

    // Test merge_abort cleans in_progress state.
    git.merge_abort().expect("merge abort");
    assert_eq!(git.status().expect("post-abort status").in_progress, None);

    // Re-trigger conflict, resolve cleanly, stage, diff_check, and merge_continue.
    let _ = git.merge_worktree(
        "source-m",
        MergeOpts {
            no_ff: true,
            no_commit: false,
            edit: false,
            message: Some("Merge source-m into target-m".to_string()),
        },
    );
    repo.write_file("conf.txt", "line 1: resolved\nline 2: shared\n")
        .expect("resolve conflict");
    git.stage_paths(["conf.txt"]).expect("stage resolved");
    git.diff_check(true).expect("diff check clean");
    git.merge_continue(false).expect("merge continue");
    assert_eq!(git.commit_parents("HEAD").expect("parents").len(), 2);

    // 2. Push NonFastForward detection + fetch + rebase --rebase-merges + retry push
    git.push(PushOpts {
        remote: "origin".to_string(),
        refspec: "target-m:target-m".to_string(),
        set_upstream: true,
        dry_run: false,
        force_with_lease: false,
    })
    .expect("initial push target-m");
    assert_eq!(
        git.upstream_branch("target-m").expect("upstream"),
        Some("origin/target-m".to_string())
    );

    // Advance remote branch independently to trigger NonFastForward.
    ws.advance_remote_branch(
        "api",
        "target-m",
        "remote.txt",
        "remote change\n",
        "remote advance",
    )
    .expect("advance remote");

    // Make a local merge commit on target-m.
    repo.checkout_new_branch("feat-extra").expect("feat-extra");
    repo.commit_file("extra.txt", "extra\n", "add extra")
        .expect("commit extra");
    git.switch("target-m").expect("back to target-m");
    git.merge_worktree(
        "feat-extra",
        MergeOpts {
            no_ff: true,
            no_commit: false,
            edit: false,
            message: Some("Merge feat-extra".to_string()),
        },
    )
    .expect("local merge");

    let push_err = git
        .push(PushOpts {
            remote: "origin".to_string(),
            refspec: "target-m:target-m".to_string(),
            set_upstream: false,
            dry_run: false,
            force_with_lease: false,
        })
        .expect_err("must fail non-ff");
    assert!(matches!(
        push_err,
        GitError::NonFastForward { ref remote, ref branch, .. }
        if remote == "origin" && branch == "target-m"
    ));

    // Fetch & rebase --rebase-merges preserves 2-parent merge commit and succeeds on push retry.
    git.fetch_remote("origin", true).expect("fetch");
    git.rebase("origin/target-m", true)
        .expect("rebase --rebase-merges");
    assert_eq!(
        git.commit_parents("HEAD").expect("rebased parents").len(),
        2
    );

    git.push(PushOpts {
        remote: "origin".to_string(),
        refspec: "target-m:target-m".to_string(),
        set_upstream: false,
        dry_run: false,
        force_with_lease: false,
    })
    .expect("retry push succeeds");

    // 3. Branch lifecycle & fast_forward_local_branch (non-checked-out)
    git.create_branch("local-track", Some("origin/master"))
        .expect("create local-track");
    let new_remote_master = ws
        .advance_remote_branch("api", "master", "m2.txt", "m2\n", "advance master")
        .expect("advance remote master");
    git.fetch_remote("origin", true).expect("fetch master");
    git.fast_forward_local_branch("local-track", &new_remote_master, Some("target-m"))
        .expect("ff non-checked-out branch");
    assert_eq!(
        git.resolve_commit("local-track")
            .expect("resolved local-track"),
        new_remote_master
    );

    git.rename_branch("local-track", "local-renamed")
        .expect("rename");
    assert!(
        git.list_local_branches()
            .expect("branches")
            .contains(&"local-renamed".to_string())
    );

    git.delete_remote_branch("origin", "target-m")
        .expect("delete remote branch");
    assert_eq!(git.list_remotes().expect("remotes"), vec!["origin"]);

    // Verify reset_hard works cleanly.
    let target_before = git.resolve_commit("HEAD~1").expect("HEAD~1");
    git.reset_hard(target_before.as_str()).expect("reset hard");
    assert_eq!(
        git.resolve_commit("HEAD").expect("head after reset"),
        target_before
    );
}

#[test]
fn mock_workspace_writes_v0_through_v5_config_fixtures() {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "edge"])
        .build()
        .expect("workspace");

    let v0_path = ws
        .write_legacy_config_v0("master", "prod")
        .expect("write v0");
    let v0 = fs::read_to_string(&v0_path).expect("read v0");
    assert!(!v0.contains("version ="));
    assert!(v0.contains("main_branch = \"master\""));
    assert!(v0.contains("prod_branch = \"prod\""));

    let v1_path = ws
        .write_legacy_config_v1("master", "prod", &["master", "prod"])
        .expect("write v1");
    let v1 = fs::read_to_string(&v1_path).expect("read v1");
    assert!(v1.contains("version = \"V1\""));
    assert!(v1.contains("need_fetch_branches"));

    let v2_path = ws
        .write_legacy_config_v2("master", "prod", &["master"], Some("feat/a"), Some("test"))
        .expect("write v2");
    let v2 = fs::read_to_string(&v2_path).expect("read v2");
    assert!(v2.contains("version = \"V2\""));
    assert!(v2.contains("last_feature = \"feat/a\""));

    let v3_path = ws
        .write_legacy_config_v3("master", "prod", &["master", "prod"], Some("feat/b"), None)
        .expect("write v3");
    let v3 = fs::read_to_string(&v3_path).expect("read v3");
    assert!(v3.contains("version = \"V3\""));
    assert!(v3.contains("protected_branches"));

    let v4_path = ws
        .write_legacy_config_v4(
            "master",
            "prod",
            &["master", "prod"],
            &["feat/a", "feat/b"],
            Some("feat/a"),
            Some("prod"),
        )
        .expect("write v4");
    let v4 = fs::read_to_string(&v4_path).expect("read v4");
    assert!(v4.contains("version = \"V4\""));
    assert!(v4.contains("used_branches"));

    let v5_path = ws
        .write_default_config_v5("master", &["master", "prod"])
        .expect("write v5");
    assert!(v5_path.ends_with(".mgit/config.toml"));
    let v5 = fs::read_to_string(&v5_path).expect("read v5");
    assert!(v5.contains("version = 5"));
    assert!(v5.contains("[[repos]]"));

    // Verify standalone MockRepo::init helper works with zero panics.
    let solo_dir = tempfile::tempdir().expect("solo dir");
    let solo = MockRepo::init(solo_dir.path().join("solo"), "main").expect("solo init");
    let oid = solo
        .commit_file("hello.txt", "hi\n", "solo init")
        .expect("solo commit");
    assert_eq!(solo.head_oid().expect("solo head"), oid);
}

#[test]
fn merge_no_worktree_conflict_leaves_refs_unchanged_and_rebase_conflict_aborts_cleanly() {
    let ws = MockWorkspace::builder()
        .with_repo("engine")
        .build()
        .expect("workspace");
    let repo = ws.repo("engine").expect("engine");
    ws.create_conflict_pair("engine", "master", "branch-a", "branch-b", "core.rs")
        .expect("conflict pair");

    let git = repo.open_git_repo().expect("open");
    let before_a = git.resolve_commit("branch-a").expect("before branch-a");

    // Checked out on `master`, so `branch-a` is eligible for merge_no_worktree,
    // which must return MergeConflict and leave `branch-a` untouched.
    let err = git
        .merge_no_worktree(NoWorktreeMergeOpts {
            source_ref: "branch-b".to_string(),
            target_branch: "branch-a".to_string(),
            message: "conflicting merge".to_string(),
            sign: false,
        })
        .expect_err("must conflict");
    assert!(matches!(
        err,
        GitError::MergeConflict { ref files, .. } if files == &vec!["core.rs".to_string()]
    ));
    assert_eq!(
        git.resolve_commit("branch-a").expect("after branch-a"),
        before_a
    );

    // Rebase conflict detection + InProgressOp::Rebasing + rebase_abort.
    git.switch("branch-b").expect("switch branch-b");
    let rebase_err = git.rebase("branch-a", false).expect_err("rebase conflict");
    assert!(matches!(
        rebase_err,
        GitError::RebaseConflict { ref files, .. } if files == &vec!["core.rs".to_string()]
    ));
    assert_eq!(
        git.status().expect("rebasing status").in_progress,
        Some(InProgressOp::Rebasing)
    );
    git.rebase_abort().expect("rebase abort");
    assert_eq!(git.status().expect("post rebase abort").in_progress, None);

    // Detached HEAD detection in status() and symbolic_head_branch().
    repo.run_git(&["checkout", "--detach", "HEAD"])
        .expect("detach HEAD");
    assert_eq!(git.symbolic_head_branch().expect("detached symref"), None);
    let detached_status = git.status().expect("detached status");
    assert!(detached_status.detached);
    assert_eq!(detached_status.branch, None);
}

#[test]
fn preview_merge_isolates_ephemeral_objects_from_repo_odb() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .with_bare_remotes(false)
        .build()
        .expect("workspace");
    let repo = ws.repo("alpha").expect("alpha");
    repo.commit_file("a.txt", "line1\nline2\nline3\n", "base")
        .expect("base");
    repo.checkout_new_branch("feat").expect("feat");
    repo.commit_file("a.txt", "line1-feat\nline2\nline3\n", "feat edit")
        .expect("feat edit");
    repo.checkout("master").expect("master");
    repo.commit_file("a.txt", "line1\nline2\nline3-main\n", "main edit")
        .expect("main edit");

    let before_counts = repo
        .run_git(&["count-objects", "-v"])
        .expect("count-objects before");

    let git = repo.open_git_repo().expect("open");
    let preview = git.preview_merge("master", "feat").expect("preview merge");
    assert!(matches!(preview, MergePreview::Clean { .. }));

    let after_counts = repo
        .run_git(&["count-objects", "-v"])
        .expect("count-objects after");
    assert_eq!(
        before_counts, after_counts,
        "read-only preview_merge must not write loose objects into the repo ODB"
    );
}

#[test]
fn linked_worktree_blocks_no_worktree_merge_and_fast_forward() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .build()
        .expect("workspace");
    let repo = ws.repo("alpha").expect("alpha");
    repo.create_branch("prod").expect("prod");
    repo.push_set_upstream("origin", "prod").expect("push prod");
    repo.checkout_new_branch("feature").expect("feature");
    repo.commit_file("feature.txt", "new feature\n", "feat commit")
        .expect("feat commit");

    // Check out `prod` in a separate linked worktree.
    let wt_dir = ws.root().join("wt-prod");
    repo.add_worktree(&wt_dir, "prod", false)
        .expect("add linked worktree");
    let wt_git = GitRepo::open(&wt_dir, ProcessGitRunner).expect("open linked wt");
    assert!(!wt_git.status().expect("wt status before").is_dirty());

    let git = repo.open_git_repo().expect("open main repo");
    let err = git
        .merge_no_worktree(NoWorktreeMergeOpts {
            source_ref: "refs/heads/feature".to_string(),
            target_branch: "prod".to_string(),
            message: "Merge feature into prod".to_string(),
            sign: false,
        })
        .expect_err("must reject when target is checked out in linked worktree");
    assert!(matches!(
        err,
        GitError::TargetBranchCheckedOut { ref branch, .. } if branch == "prod"
    ));

    let feat_oid = repo.rev_parse("feature").expect("feat oid");
    let ff_err = git
        .fast_forward_local_branch("prod", &feat_oid, Some("feature"))
        .expect_err("fast_forward must reject when branch is checked out in linked worktree");
    assert!(matches!(
        ff_err,
        GitError::TargetBranchCheckedOut { ref branch, .. } if branch == "prod"
    ));

    // Linked worktree remains completely clean.
    assert!(!wt_git.status().expect("wt status after").is_dirty());
}

#[test]
fn open_rejects_subdirectory_of_enclosing_repo() {
    let ws = MockWorkspace::builder()
        .with_repos(["api"])
        .with_bare_remotes(false)
        .build()
        .expect("workspace");
    let api = ws.repo("api").expect("api");
    let sub = api.path().join("src");
    std::fs::create_dir_all(&sub).expect("create src");

    let err = GitRepo::open(&sub, ProcessGitRunner).expect_err("must reject subdir");
    assert!(matches!(err, GitError::NotAGitRepo { .. }));
}

#[test]
fn stale_rebase_head_file_does_not_report_rebasing() {
    let ws = MockWorkspace::builder()
        .with_repos(["alpha"])
        .with_bare_remotes(false)
        .build()
        .expect("workspace");
    let repo = ws.repo("alpha").expect("alpha");
    let head = repo.rev_parse("HEAD").expect("head");
    std::fs::write(repo.path().join(".git/REBASE_HEAD"), format!("{head}\n"))
        .expect("write stale REBASE_HEAD");

    let git = repo.open_git_repo().expect("open");
    let st = git.status().expect("status");
    assert_eq!(
        st.in_progress, None,
        "stale .git/REBASE_HEAD without rebase-merge/rebase-apply must not block as Rebasing"
    );
}

#[test]
fn status_records_git_mv_rename_pair_and_literal_pathspec_handles_brackets() {
    let ws = MockWorkspace::builder()
        .with_repos(["web"])
        .with_bare_remotes(false)
        .build()
        .expect("workspace");
    let repo = ws.repo("web").expect("web");
    repo.commit_file("a.txt", "alpha\n", "add a.txt")
        .expect("commit a");
    repo.run_git(&["mv", "a.txt", "b.txt"]).expect("git mv");

    let git = repo.open_git_repo().expect("open");
    let st = git.status().expect("status");
    assert_eq!(
        st.renamed_files,
        vec![("b.txt".to_string(), "a.txt".to_string())]
    );
    assert_eq!(st.dirty_files.len(), 1);
    git.commit("commit mv").expect("commit mv");

    // Bracket glob-like filename `pages/[id].tsx` must not match `pages/i.tsx`.
    repo.write_file("pages/[id].tsx", "export default function Id() {}\n")
        .expect("write bracket file");
    repo.write_file("pages/i.tsx", "export default function I() {}\n")
        .expect("write i file");

    git.stage_paths(["pages/[id].tsx"]).expect("stage literal");
    git.commit_only_paths("add bracket page", ["pages/[id].tsx"])
        .expect("commit literal");

    let st_after = git.status().expect("status after");
    assert_eq!(st_after.untracked_files, vec!["pages/i.tsx".to_string()]);
    assert!(st_after.staged_files.is_empty());
}
