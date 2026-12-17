use mock_repo::{MockRepo, MockWorkspace};
use mogit_git::{GitRepo, InProgressOp, ProcessGitRunner};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const MOGIT_BIN: &str = env!("CARGO_BIN_EXE_mogit");

const FIXED_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "mogit-diff"),
    ("GIT_AUTHOR_EMAIL", "mogit-diff@example.com"),
    ("GIT_COMMITTER_NAME", "mogit-diff"),
    ("GIT_COMMITTER_EMAIL", "mogit-diff@example.com"),
    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ("TZ", "UTC"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("LC_ALL", "C"),
    ("LANGUAGE", "C"),
];

#[derive(Debug, Clone)]
struct RawCmdOutput {
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl RawCmdOutput {
    fn from_output(out: Output) -> Self {
        Self {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: out.stdout,
            stderr: out.stderr,
        }
    }

    fn stdout_utf8(&self) -> String {
        String::from_utf8(self.stdout.clone()).unwrap_or_else(|e| {
            panic!(
                "expected UTF-8 stdout, got invalid bytes: {e}\nlossy: {}",
                String::from_utf8_lossy(&self.stdout)
            )
        })
    }

    fn stderr_utf8(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

fn apply_isolated_git_env(cmd: &mut Command, home: &Path) {
    for &(k, v) in FIXED_GIT_ENV {
        cmd.env(k, v);
    }
    cmd.env("HOME", home);
    cmd.env("XDG_CONFIG_HOME", home.join(".config"));
    cmd.env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"));
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("CI", "1");
}

fn init_isolated_home() -> TempDir {
    let dir = TempDir::new().expect("create isolated HOME");
    fs::create_dir_all(dir.path().join(".config")).expect("create .config");
    fs::write(
        dir.path().join(".gitconfig"),
        "[user]\n\tname = mogit-diff\n\temail = mogit-diff@example.com\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n[core]\n\tautocrlf = false\n",
    )
    .expect("write isolated .gitconfig");
    dir
}

fn run_git_raw<I, S>(
    repo_dir: &Path,
    home: &Path,
    args: I,
    stdin_bytes: Option<&[u8]>,
) -> RawCmdOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_dir).args(args);
    apply_isolated_git_env(&mut cmd, home);
    cmd.env("GIT_EDITOR", "false")
        .env("GIT_SEQUENCE_EDITOR", "false")
        .env("VISUAL", "false")
        .env("EDITOR", "false")
        .env("GIT_PAGER", "cat");

    if let Some(input) = stdin_bytes {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git with stdin");
        if let Some(mut child_in) = child.stdin.take() {
            let _ = child_in.write_all(input);
        }
        RawCmdOutput::from_output(child.wait_with_output().expect("wait git"))
    } else {
        cmd.stdin(Stdio::null());
        RawCmdOutput::from_output(cmd.output().expect("run git"))
    }
}

fn run_mogit_raw<I, S>(cwd: &Path, home: &Path, args: I, stdin_bytes: Option<&[u8]>) -> RawCmdOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(MOGIT_BIN);
    cmd.current_dir(cwd).args(args);
    apply_isolated_git_env(&mut cmd, home);

    if let Some(input) = stdin_bytes {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn mogit with stdin");
        if let Some(mut child_in) = child.stdin.take() {
            let _ = child_in.write_all(input);
        }
        RawCmdOutput::from_output(child.wait_with_output().expect("wait mogit"))
    } else {
        cmd.stdin(Stdio::null());
        RawCmdOutput::from_output(cmd.output().expect("run mogit"))
    }
}

fn run_mogit_at(cwd: &Path, home: &Path, args: &[&str]) -> RawCmdOutput {
    let mut full: Vec<OsString> = vec![OsString::from("-C"), cwd.as_os_str().to_os_string()];
    full.extend(args.iter().map(OsString::from));
    run_mogit_raw(cwd, home, &full, None)
}

fn parse_json_envelope(out: &RawCmdOutput, ctx: &str) -> Value {
    let text = out.stdout_utf8();
    assert!(
        !text.contains('\x1b'),
        "JSON stdout must never contain ANSI escapes ({ctx}):\n{text}"
    );
    let json: Value = serde_json::from_str(&text).unwrap_or_else(|err| {
        panic!(
            "invalid JSON stdout ({ctx}, exit={}): {err}\nstdout:\n{text}\nstderr:\n{}",
            out.exit_code,
            out.stderr_utf8()
        )
    });
    assert_eq!(
        json["schema_version"], 1,
        "schema_version != 1 ({ctx}): {json}"
    );
    assert_eq!(
        json["exit_code"].as_i64(),
        Some(i64::from(out.exit_code)),
        "JSON exit_code mismatch ({ctx}): {json}"
    );
    json
}

fn run_mogit_json(
    cwd: &Path,
    home: &Path,
    prefix_after_json: &[&str],
    cmd_and_args: &[&str],
) -> (i32, Value) {
    let mut full: Vec<&str> = vec!["--json"];
    full.extend_from_slice(prefix_after_json);
    full.extend_from_slice(cmd_and_args);
    let out = run_mogit_at(cwd, home, &full);
    let json = parse_json_envelope(&out, &format!("{full:?}"));
    (out.exit_code, json)
}

fn find_repo<'a>(json: &'a Value, name: &str) -> &'a Value {
    json["repos"]
        .as_array()
        .unwrap_or_else(|| panic!("expected repos array in {json}"))
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("repo `{name}` not found in {json}"))
}

fn bare_rev_parse(bare_path: &Path, rev: &str) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(bare_path)
        .args(["rev-parse", "--verify", rev])
        .output()
        .expect("git rev-parse bare");
    assert!(
        out.status.success(),
        "bare rev-parse `{rev}` failed in {}: {}",
        bare_path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_string()
}

fn bare_refs_map(bare_path: &Path) -> BTreeMap<String, (String, String)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(bare_path)
        .args([
            "for-each-ref",
            "--format=%(refname)\t%(objectname)\t%(tree)",
        ])
        .output()
        .expect("for-each-ref bare");
    assert!(out.status.success(), "for-each-ref failed in bare remote");
    let text = String::from_utf8(out.stdout).expect("utf8");
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() == 3 {
            map.insert(
                parts[0].to_string(),
                (parts[1].to_string(), parts[2].to_string()),
            );
        }
    }
    map
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitStructure {
    tree_oid: String,
    parent_count: usize,
    parent_trees: Vec<String>,
    message: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoStateSnapshot {
    symbolic_head: Option<String>,
    head_commit: Option<CommitStructure>,
    porcelain_v2_z: Vec<u8>,
    ls_files_stage_z: Vec<u8>,
    diff_cached_binary: Vec<u8>,
    diff_worktree_binary: Vec<u8>,
    worktree_files: BTreeMap<Vec<u8>, Vec<u8>>,
    local_branches: BTreeMap<String, CommitStructure>,
    remote_tracking_trees: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    in_progress_markers: BTreeMap<String, bool>,
    bare_remote_trees: Option<BTreeMap<String, String>>,
}

fn walk_worktree_files(root: &Path, current: &Path, out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
    let mut entries: Vec<_> = fs::read_dir(current)
        .expect("read_dir worktree")
        .map(|e| e.expect("dir entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        if name == OsStr::new(".git") || (current == root && name == OsStr::new(".mogit")) {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().expect("file_type");
        if ft.is_dir() {
            walk_worktree_files(root, &path, out);
        } else if ft.is_file() {
            let rel = path.strip_prefix(root).expect("strip_prefix");
            #[cfg(unix)]
            let key = {
                use std::os::unix::ffi::OsStrExt;
                rel.as_os_str().as_bytes().to_vec()
            };
            #[cfg(not(unix))]
            let key = rel.to_string_lossy().as_bytes().to_vec();
            let bytes = fs::read(&path).expect("read worktree file");
            out.insert(key, bytes);
        }
    }
}

fn inspect_commit_structure(repo_dir: &Path, home: &Path, rev: &str) -> Option<CommitStructure> {
    let verify = run_git_raw(repo_dir, home, ["rev-parse", "--verify", rev], None);
    if verify.exit_code != 0 {
        return None;
    }
    let tree_out = run_git_raw(
        repo_dir,
        home,
        ["rev-parse", "--verify", &format!("{rev}^{{tree}}")],
        None,
    );
    assert_eq!(tree_out.exit_code, 0);
    let tree_oid = tree_out.stdout_utf8().trim().to_string();

    let parents_out = run_git_raw(repo_dir, home, ["log", "-1", "--format=%P", rev], None);
    assert_eq!(parents_out.exit_code, 0);
    let parent_oids: Vec<String> = parents_out
        .stdout_utf8()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let mut parent_trees = Vec::with_capacity(parent_oids.len());
    for p in &parent_oids {
        let pt = run_git_raw(
            repo_dir,
            home,
            ["rev-parse", "--verify", &format!("{p}^{{tree}}")],
            None,
        );
        assert_eq!(pt.exit_code, 0);
        parent_trees.push(pt.stdout_utf8().trim().to_string());
    }

    let msg_out = run_git_raw(repo_dir, home, ["log", "-1", "--format=%B", rev], None);
    assert_eq!(msg_out.exit_code, 0);

    Some(CommitStructure {
        tree_oid,
        parent_count: parent_oids.len(),
        parent_trees,
        message: msg_out.stdout,
    })
}

fn snapshot_repo_state(ws: &MockWorkspace, home: &Path, repo_name: &str) -> RepoStateSnapshot {
    let repo = ws.repo(repo_name).expect("repo exists");
    let dir = repo.path();

    let sym = run_git_raw(dir, home, ["symbolic-ref", "-q", "HEAD"], None);
    let symbolic_head = if sym.exit_code == 0 {
        Some(sym.stdout_utf8().trim().to_string())
    } else {
        None
    };

    let head_commit = inspect_commit_structure(dir, home, "HEAD");

    let porcelain_v2_z = run_git_raw(
        dir,
        home,
        [
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
        None,
    )
    .stdout;

    let ls_files_stage_z = run_git_raw(dir, home, ["ls-files", "--stage", "-z"], None).stdout;
    let diff_cached_binary = run_git_raw(dir, home, ["diff", "--cached", "--binary"], None).stdout;
    let diff_worktree_binary = run_git_raw(dir, home, ["diff", "--binary"], None).stdout;

    let mut worktree_files = BTreeMap::new();
    walk_worktree_files(dir, dir, &mut worktree_files);

    let branches_out = run_git_raw(
        dir,
        home,
        ["for-each-ref", "--format=%(refname)", "refs/heads"],
        None,
    );
    assert_eq!(branches_out.exit_code, 0);
    let mut local_branches = BTreeMap::new();
    for br in branches_out.stdout_utf8().lines() {
        let br = br.trim();
        if !br.is_empty()
            && let Some(cs) = inspect_commit_structure(dir, home, br)
        {
            local_branches.insert(br.to_string(), cs);
        }
    }

    let remotes_out = run_git_raw(
        dir,
        home,
        [
            "for-each-ref",
            "--format=%(refname)\t%(tree)",
            "refs/remotes",
        ],
        None,
    );
    assert_eq!(remotes_out.exit_code, 0);
    let mut remote_tracking_trees = BTreeMap::new();
    for line in remotes_out.stdout_utf8().lines() {
        if let Some((r, tree)) = line.split_once('\t') {
            remote_tracking_trees.insert(r.to_string(), tree.to_string());
        }
    }

    let tags_out = run_git_raw(
        dir,
        home,
        ["for-each-ref", "--format=%(refname)\t%(tree)", "refs/tags"],
        None,
    );
    assert_eq!(tags_out.exit_code, 0);
    let mut tags = BTreeMap::new();
    for line in tags_out.stdout_utf8().lines() {
        if let Some((t, tree)) = line.split_once('\t') {
            tags.insert(t.to_string(), tree.to_string());
        }
    }

    let git_dir_out = run_git_raw(dir, home, ["rev-parse", "--git-dir"], None);
    assert_eq!(git_dir_out.exit_code, 0);
    let gd_raw = PathBuf::from(git_dir_out.stdout_utf8().trim());
    let git_dir = if gd_raw.is_absolute() {
        gd_raw
    } else {
        dir.join(gd_raw)
    };
    let mut in_progress_markers = BTreeMap::new();
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "BISECT_LOG",
    ] {
        in_progress_markers.insert(marker.to_string(), git_dir.join(marker).exists());
    }

    let bare_remote_trees = ws.bare_remote_path(repo_name).ok().map(|bare| {
        bare_refs_map(bare)
            .into_iter()
            .map(|(k, (_oid, tree))| (k, tree))
            .collect()
    });

    RepoStateSnapshot {
        symbolic_head,
        head_commit,
        porcelain_v2_z,
        ls_files_stage_z,
        diff_cached_binary,
        diff_worktree_binary,
        worktree_files,
        local_branches,
        remote_tracking_trees,
        tags,
        in_progress_markers,
        bare_remote_trees,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MogitDirSnapshot {
    mogit_dir_exists: bool,
    v5_config_bytes: Option<Vec<u8>>,
    root_config_bytes: Option<Vec<u8>>,
    lock_exists: bool,
    runs_files: BTreeMap<String, Vec<u8>>,
    latest_bytes: Option<Vec<u8>>,
    history_bytes: Option<Vec<u8>>,
    pending_renames_bytes: Option<Vec<u8>>,
}

impl MogitDirSnapshot {
    fn capture(ws_root: &Path) -> Self {
        let mogit_dir = ws_root.join(".mogit");
        let runs_dir = mogit_dir.join("runs");
        let mut runs_files = BTreeMap::new();
        if runs_dir.is_dir() {
            for entry in fs::read_dir(&runs_dir).expect("read runs dir") {
                let entry = entry.expect("runs entry");
                let fname = entry.file_name().to_string_lossy().into_owned();
                if entry.path().is_file() && fname != "latest.json" {
                    runs_files.insert(fname, fs::read(entry.path()).expect("read run file"));
                }
            }
        }
        Self {
            mogit_dir_exists: mogit_dir.exists(),
            v5_config_bytes: fs::read(mogit_dir.join("config.toml")).ok(),
            root_config_bytes: fs::read(ws_root.join("config.toml")).ok(),
            lock_exists: mogit_dir.join("lock").exists(),
            runs_files,
            latest_bytes: fs::read(runs_dir.join("latest.json")).ok(),
            history_bytes: fs::read(mogit_dir.join("history.jsonl")).ok(),
            pending_renames_bytes: fs::read(mogit_dir.join("pending_renames.json")).ok(),
        }
    }
}

/// Real-Git Twin Differential Harness (`docs/spec/git-passthrough.md` §10 L388–399).
struct TwinHarness {
    twin_a: MockWorkspace,
    twin_b: MockWorkspace,
    home_a: TempDir,
    home_b: TempDir,
    repo_names: Vec<String>,
}

impl TwinHarness {
    fn new<F>(repos: &[&str], with_bare_remotes: bool, setup: F) -> Self
    where
        F: Fn(&MockWorkspace, &Path),
    {
        let home_a = init_isolated_home();
        let home_b = init_isolated_home();

        let build_one = |home: &Path| -> MockWorkspace {
            let ws = MockWorkspace::builder()
                .with_repos(repos.iter().copied())
                .with_bare_remotes(with_bare_remotes)
                .build()
                .expect("build twin workspace");
            ws.write_default_config_v5("master", &["master", "test", "prod"])
                .expect("write default config v5");
            // Normalize the initial commit in every repo under FIXED_GIT_ENV so Twin A and Twin B
            // start from deterministic trees, messages, and timestamps.
            for &name in repos {
                let repo = ws.repo(name).expect("repo");
                let out = run_git_raw(
                    repo.path(),
                    home,
                    ["commit", "--amend", "--no-edit", "--reset-author"],
                    None,
                );
                assert_eq!(out.exit_code, 0, "amend init failed: {}", out.stderr_utf8());
                if with_bare_remotes {
                    let push = run_git_raw(
                        repo.path(),
                        home,
                        ["push", "--force", "-u", "origin", "master"],
                        None,
                    );
                    assert_eq!(
                        push.exit_code,
                        0,
                        "force push init failed: {}",
                        push.stderr_utf8()
                    );
                }
            }
            setup(&ws, home);
            ws
        };

        let twin_a = build_one(home_a.path());
        let twin_b = build_one(home_b.path());
        let harness = Self {
            twin_a,
            twin_b,
            home_a,
            home_b,
            repo_names: repos.iter().map(|s| (*s).to_string()).collect(),
        };
        harness.assert_all_repos_equivalent("initial twin setup");
        harness
    }

    fn assert_all_repos_equivalent(&self, context: &str) {
        for name in &self.repo_names {
            let snap_a = snapshot_repo_state(&self.twin_a, self.home_a.path(), name);
            let snap_b = snapshot_repo_state(&self.twin_b, self.home_b.path(), name);
            assert_eq!(
                snap_a, snap_b,
                "Twin A (`git -C`) vs Twin B (`mogit`) divergence in repo `{name}` during `{context}`"
            );
        }
    }

    /// Executes `git -C <repo> <git_args...>` across `selected_repos` on Twin A,
    /// executes `mogit --json <prefix_args...> <git_args...>` on Twin B, and verifies:
    /// 1. All selected & excluded repos match 100% across worktree, index, HEAD, commits, refs, bare remotes, and in-progress markers.
    /// 2. Excluded repos did not mutate a single byte since before execution.
    /// 3. Per-repo exit codes in `mogit --json` `raw_outputs` match `git -C`'s exit codes (and diagnostics are preserved on failure).
    /// 4. `.mogit/` runtime state (`lock`, `runs/`, `latest.json`, `history.jsonl`, `config.toml`) is 100% unpolluted.
    fn run_differential_json(
        &self,
        selected_repos: &[&str],
        mogit_prefix: &[&str],
        git_args: &[&str],
    ) -> (Vec<(String, RawCmdOutput)>, RawCmdOutput, Value) {
        let excluded: Vec<String> = self
            .repo_names
            .iter()
            .filter(|r| !selected_repos.contains(&r.as_str()))
            .cloned()
            .collect();

        let excluded_before: BTreeMap<String, RepoStateSnapshot> = excluded
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    snapshot_repo_state(&self.twin_b, self.home_b.path(), name),
                )
            })
            .collect();
        let mogit_before = MogitDirSnapshot::capture(self.twin_b.root());

        // Twin A: sequential `git -C <repo> <git_args...>`
        let mut git_results = Vec::with_capacity(selected_repos.len());
        for &repo_name in selected_repos {
            let repo_dir = self.twin_a.repo(repo_name).expect("twin_a repo").path();
            let out = run_git_raw(repo_dir, self.home_a.path(), git_args, None);
            git_results.push((repo_name.to_string(), out));
        }

        // Twin B: `mogit -C <ws> --json <mogit_prefix...> <git_args...>`
        let mut full_args: Vec<&str> = Vec::with_capacity(1 + mogit_prefix.len() + git_args.len());
        full_args.push("--json");
        full_args.extend_from_slice(mogit_prefix);
        full_args.extend_from_slice(git_args);

        let mogit_out = run_mogit_at(self.twin_b.root(), self.home_b.path(), &full_args);
        let mogit_json = parse_json_envelope(&mogit_out, &format!("differential {full_args:?}"));

        // 1. `.mogit/` non-pollution check
        let mogit_after = MogitDirSnapshot::capture(self.twin_b.root());
        assert_eq!(
            mogit_before, mogit_after,
            "generic Git passthrough `{git_args:?}` polluted `.mogit/` state!"
        );

        // 2. Excluded repos 100% untouched on Twin B
        for (name, before_snap) in &excluded_before {
            let after_snap = snapshot_repo_state(&self.twin_b, self.home_b.path(), name);
            assert_eq!(
                before_snap, &after_snap,
                "excluded repo `{name}` was mutated during `{full_args:?}`!"
            );
        }

        // 3. Exact selected repository set & per-repo raw exit code parity
        let reported_repos = mogit_json["repos"]
            .as_array()
            .expect("JSON envelope repos array");
        assert_eq!(
            reported_repos.len(),
            selected_repos.len(),
            "selected repo count mismatch for `{full_args:?}`: {mogit_json}"
        );

        let any_git_nonzero = git_results.iter().any(|(_, out)| out.exit_code != 0);
        let expected_overall = if any_git_nonzero { 1 } else { 0 };
        assert_eq!(
            mogit_out.exit_code, expected_overall,
            "overall exit code mismatch for `{full_args:?}`: git_results={git_results:?}, json={mogit_json}"
        );

        for (repo_name, git_out) in &git_results {
            let r = find_repo(&mogit_json, repo_name);
            let raws = r["raw_outputs"]
                .as_array()
                .unwrap_or_else(|| panic!("missing raw_outputs for `{repo_name}` in {mogit_json}"));
            assert!(
                !raws.is_empty(),
                "expected at least one raw_outputs entry for `{repo_name}` in {mogit_json}"
            );
            assert_eq!(
                raws[0]["exit_code"].as_i64(),
                Some(i64::from(git_out.exit_code)),
                "per-repo exit_code mismatch in `{repo_name}` for `{full_args:?}`"
            );
            if git_out.exit_code != 0 {
                assert_eq!(r["action"], "failed");
                let git_err = git_out.stderr_utf8();
                let raw_err = raws[0]["stderr"].as_str().unwrap_or_default();
                if !git_err.trim().is_empty() {
                    assert!(
                        !raw_err.trim().is_empty(),
                        "expected Git diagnostic stderr to be preserved for `{repo_name}`, git stderr was: {git_err}"
                    );
                }
            }
        }

        // 4. Full Git state equivalence across ALL repos (worktree, index, HEAD, commits, refs, bare remotes)
        self.assert_all_repos_equivalent(&format!("after {full_args:?}"));

        (git_results, mogit_out, mogit_json)
    }
}

fn counter_count(path: &Path) -> usize {
    match fs::read_to_string(path) {
        Ok(s) => s.lines().filter(|l| !l.trim().is_empty()).count(),
        Err(_) => 0,
    }
}

#[cfg(unix)]
fn write_executable_hook(repo: &MockRepo, hook_name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook_dir = repo.path().join(".git/hooks");
    fs::create_dir_all(&hook_dir).expect("create hooks dir");
    let hook_path = hook_dir.join(hook_name);
    fs::write(&hook_path, script).expect("write hook");
    let mut perms = fs::metadata(&hook_path).expect("hook meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook_path, perms).expect("chmod hook");
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read src") {
        let entry = entry.expect("entry");
        let ft = entry.file_type().expect("ft");
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path);
        } else if ft.is_file() {
            fs::copy(entry.path(), &dst_path).expect("copy file");
            let perms = fs::metadata(entry.path()).expect("meta").permissions();
            fs::set_permissions(&dst_path, perms).expect("set perms");
        }
    }
}

// ============================================================================
// §1 + §10 A1: Unregistered repo-local aliases (`probe`) with different
// definitions per repo + excluded repo zero-execution side-effect counters
// ============================================================================

#[test]
fn diff_a1_unregistered_probe_alias_per_repo_definitions_and_excluded_untouched() {
    let harness = TwinHarness::new(&["core", "api", "gateway", "admin"], true, |ws, home| {
        let counters_dir = ws.root().parent().expect("base").join("counters");
        fs::create_dir_all(&counters_dir).expect("mkdir counters");

        // Put `api` on `feature/auth` so `rev-parse --abbrev-ref HEAD` differs visibly from `master`.
        let api = ws.repo("api").expect("api");
        assert_eq!(
            run_git_raw(api.path(), home, ["switch", "-c", "feature/auth"], None).exit_code,
            0
        );

        for (name, git_subcmd) in [
            ("core", "git rev-parse --show-toplevel"),
            ("api", "git rev-parse --abbrev-ref HEAD"),
            ("gateway", "git rev-parse --show-toplevel"),
            ("admin", "git rev-parse --show-toplevel"),
        ] {
            let repo = ws.repo(name).expect("repo");
            let counter_file = counters_dir.join(format!("{name}.count"));
            let alias_def = format!(
                "!sh -c 'echo hit >> \"$1\" && {git_subcmd}' sh '{}'",
                counter_file.display()
            );
            let cfg = run_git_raw(
                repo.path(),
                home,
                ["config", "--local", "alias.probe", &alias_def],
                None,
            );
            assert_eq!(cfg.exit_code, 0);
        }
    });

    let (git_res, _mogit_out, json) =
        harness.run_differential_json(&["core", "api"], &["--repos", "core,api"], &["probe"]);

    let core_rep = find_repo(&json, "core");
    let api_rep = find_repo(&json, "api");
    let core_expected = fs::canonicalize(harness.twin_b.repo("core").expect("core").path())
        .expect("canon core")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        core_rep["raw_outputs"][0]["stdout"].as_str().map(str::trim),
        Some(core_expected.as_str())
    );
    assert_eq!(
        api_rep["raw_outputs"][0]["stdout"].as_str().map(str::trim),
        Some("feature/auth")
    );
    assert_eq!(git_res.len(), 2);

    let counters_b = harness
        .twin_b
        .root()
        .parent()
        .expect("base")
        .join("counters");
    assert_eq!(
        counter_count(&counters_b.join("core.count")),
        1,
        "`core` alias.probe must execute exactly once"
    );
    assert_eq!(
        counter_count(&counters_b.join("api.count")),
        1,
        "`api` alias.probe must execute exactly once"
    );
    assert_eq!(
        counter_count(&counters_b.join("gateway.count")),
        0,
        "excluded `gateway` must have zero executions"
    );
    assert_eq!(
        counter_count(&counters_b.join("admin.count")),
        0,
        "excluded `admin` must have zero executions"
    );
}

// ============================================================================
// §2 + §10 A2: Prefix routing boundary, unknown Git command/options,
// literal `"--json"` and `""` values, `--` escape, and `--dry-run` rejection
// ============================================================================

#[test]
fn diff_a2_routing_unknown_cmd_unknown_flags_literal_json_double_dash_and_dry_run_guard() {
    let harness = TwinHarness::new(&["core", "api"], false, |ws, home| {
        let counters_dir = ws.root().parent().expect("base").join("counters");
        fs::create_dir_all(&counters_dir).expect("counters");
        for name in ["core", "api"] {
            let repo = ws.repo(name).expect("repo");
            let cfile = counters_dir.join(format!("{name}.deploy_alias"));
            let alias_def = format!(
                "!sh -c 'echo alias >> \"$1\" && git rev-parse --abbrev-ref HEAD' sh '{}'",
                cfile.display()
            );
            assert_eq!(
                run_git_raw(
                    repo.path(),
                    home,
                    ["config", "--local", "alias.deploy", &alias_def],
                    None
                )
                .exit_code,
                0
            );
        }
    });

    // 1. Unknown Git command -> exit 1, Git diagnostic preserved
    harness.run_differential_json(
        &["core", "api"],
        &["--repos", "core,api"],
        &["no-such-subcommand-xyz"],
    );

    // 2. Adapted command (`status`) with unknown option AND trailing `--repos api` ->
    //    `--repos api` in suffix MUST NOT switch selection to `api`! Only `core` runs.
    let (_git_res, _out, json_unknown_opt) = harness.run_differential_json(
        &["core"],
        &["--repos", "core"],
        &["status", "--future-option", "--repos", "api"],
    );
    assert_eq!(json_unknown_opt["repos"].as_array().expect("arr").len(), 1);
    assert_eq!(json_unknown_opt["repos"][0]["name"], "core");

    // 3. `mogit status --json` -> NOT JSON mode! Suffix `--json` goes to Git (`git status --json`),
    //    which fails on stderr without emitting a JSON envelope on stdout.
    let status_post_json = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--non-interactive", "--repos", "core", "status", "--json"],
    );
    assert_eq!(status_post_json.exit_code, 1);
    assert!(
        serde_json::from_slice::<Value>(&status_post_json.stdout).is_err(),
        "`mogit status --json` must NOT emit a JSON envelope; stdout was: {}",
        status_post_json.stdout_utf8()
    );
    // Keep Twin A aligned (`git status --json` had zero mutations anyway).
    harness.assert_all_repos_equivalent("after mogit status --json");

    // 4. `mogit --json deploy --typo` -> JSON error envelope exit 4, whereas
    //    `mogit deploy --typo --json` -> NOT JSON mode (exit 4 plain stderr)!
    let (typo_code, typo_json) = run_mogit_json(
        harness.twin_b.root(),
        harness.home_b.path(),
        &[],
        &["deploy", "--typo"],
    );
    assert_eq!(typo_code, 4);
    assert_eq!(typo_json["status"], "failed");
    assert_eq!(typo_json["issues"][0]["code"], "invalid_arguments");

    let post_json_typo = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["deploy", "--typo", "--json"],
    );
    assert_eq!(post_json_typo.exit_code, 4);
    assert!(
        post_json_typo.stdout.is_empty(),
        "`mogit deploy --typo --json` must not enter JSON mode on error path! stdout: {}",
        post_json_typo.stdout_utf8()
    );

    // 5. Literal `"--json"` and empty string `""` as Git `-m` values (`commit -m "--json" -m ""`)
    //    in non-JSON mode -> must NOT switch output to JSON, and commit message must match Twin A!
    for (ws, home) in [
        (&harness.twin_a, harness.home_a.path()),
        (&harness.twin_b, harness.home_b.path()),
    ] {
        let core = ws.repo("core").expect("core");
        core.write_file("msg_test.txt", "literal --json\n")
            .expect("write");
        assert_eq!(
            run_git_raw(core.path(), home, ["add", "--", "msg_test.txt"], None).exit_code,
            0
        );
    }
    let git_commit_out = run_git_raw(
        harness.twin_a.repo("core").expect("core").path(),
        harness.home_a.path(),
        ["commit", "-m", "--json", "-m", ""],
        None,
    );
    assert_eq!(git_commit_out.exit_code, 0);

    let mogit_commit_out = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &[
            "--non-interactive",
            "--repos",
            "core",
            "commit",
            "-m",
            "--json",
            "-m",
            "",
        ],
    );
    assert_eq!(
        mogit_commit_out.exit_code,
        0,
        "stderr: {}",
        mogit_commit_out.stderr_utf8()
    );
    assert!(
        serde_json::from_slice::<Value>(&mogit_commit_out.stdout).is_err(),
        "`commit -m \"--json\"` must not switch output to JSON: {}",
        mogit_commit_out.stdout_utf8()
    );
    harness.assert_all_repos_equivalent("after commit -m --json -m ''");

    // 6. `--` passthrough escape (`mogit --repos core -- deploy` invokes Git alias `alias.deploy`,
    //    and `mogit --repos api -c color.ui=never status -v` forwards from `-c` onward).
    let (_git_esc, _mogit_esc, esc_json) =
        harness.run_differential_json(&["core"], &["--repos", "core", "--"], &["deploy"]);
    assert_eq!(
        esc_json["repos"][0]["raw_outputs"][0]["stdout"]
            .as_str()
            .map(str::trim),
        Some("master")
    );
    let counters_b = harness
        .twin_b
        .root()
        .parent()
        .expect("base")
        .join("counters");
    assert_eq!(counter_count(&counters_b.join("core.deploy_alias")), 1);
    assert_eq!(counter_count(&counters_b.join("api.deploy_alias")), 0);

    harness.run_differential_json(
        &["api"],
        &["--repos", "api"],
        &["-c", "color.ui=never", "status", "-v"],
    );

    // 7. Prefix `--dry-run` on generic Git commands (`mogit --dry-run status`, `mogit --dry-run push`)
    //    MUST fail pre-execution with exit 4!
    for git_cmd in ["status", "push", "deploy"] {
        if git_cmd == "deploy" {
            // Escaped `-- deploy` is generic Git passthrough, so `--dry-run -- deploy` must also exit 4!
            let (code, j) = run_mogit_json(
                harness.twin_b.root(),
                harness.home_b.path(),
                &["--dry-run", "--repos", "core", "--"],
                &["deploy"],
            );
            assert_eq!(code, 4, "escaped `--dry-run -- deploy` must exit 4: {j}");
        } else {
            let (code, j) = run_mogit_json(
                harness.twin_b.root(),
                harness.home_b.path(),
                &["--dry-run", "--repos", "core"],
                &[git_cmd],
            );
            assert_eq!(code, 4, "`mogit --dry-run {git_cmd}` must exit 4: {j}");
        }
    }
    assert_eq!(
        counter_count(&counters_b.join("core.deploy_alias")),
        1,
        "rejected `--dry-run -- deploy` must not execute Git alias"
    );
}

// ============================================================================
// §2 + §4 + §10 A3: `--profile`, `--repos`, `--exclude` combinations,
// `--repos` bypassing `default_profile`, invalid `default_profile`, and empty tokens
// ============================================================================

#[test]
fn diff_a3_repo_selection_profiles_bypass_default_intersection_and_empty_tokens() {
    let home = init_isolated_home();
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api", "web", "ops"])
        .with_bare_remotes(false)
        .build()
        .expect("build ws");

    let custom_cfg = r#"version = 5

[workspace]
default_profile = "backend"
default_remote = "origin"
main = "master"
protected = ["master"]

[policies]
concurrency = 4

[[repos]]
name = "core"
path = "core"
tags = ["backend"]

[[repos]]
name = "api"
path = "api"
tags = ["backend"]

[[repos]]
name = "web"
path = "web"
tags = ["frontend"]

[[repos]]
name = "ops"
path = "ops"
tags = ["infra"]

[profiles.backend]
include_tags = ["backend"]

[profiles.frontend]
include_tags = ["frontend"]
"#;
    ws.write_config_v5(custom_cfg).expect("write custom v5");

    let counters_dir = ws.root().parent().expect("base").join("a3_counters");
    fs::create_dir_all(&counters_dir).expect("mkdir counters");
    for name in ["core", "api", "web", "ops"] {
        let repo = ws.repo(name).expect("repo");
        let cfile = counters_dir.join(format!("{name}.cnt"));
        let alias = format!(
            "!sh -c 'echo 1 >> \"$1\" && echo {name}' sh '{}'",
            cfile.display()
        );
        assert_eq!(
            run_git_raw(
                repo.path(),
                home.path(),
                ["config", "--local", "alias.ping", &alias],
                None
            )
            .exit_code,
            0
        );
    }

    let selected_names = |json: &Value| -> Vec<String> {
        json["repos"]
            .as_array()
            .expect("repos")
            .iter()
            .map(|r| r["name"].as_str().expect("name").to_string())
            .collect()
    };

    // 1. Default profile (`backend`) -> `core`, `api`
    let (c1, j1) = run_mogit_json(ws.root(), home.path(), &[], &["ping"]);
    assert_eq!(c1, 0);
    assert_eq!(selected_names(&j1), vec!["core", "api"]);

    // 2. `--repos web` alone MUST bypass `default_profile = "backend"` and select `web`!
    let (c2, j2) = run_mogit_json(ws.root(), home.path(), &["--repos", "web"], &["ping"]);
    assert_eq!(c2, 0);
    assert_eq!(selected_names(&j2), vec!["web"]);

    // 3. Explicit `--profile backend --repos core,web` -> intersection `["core"]`
    let (c3, j3) = run_mogit_json(
        ws.root(),
        home.path(),
        &["--profile", "backend", "--repos", "core,web"],
        &["ping"],
    );
    assert_eq!(c3, 0);
    assert_eq!(selected_names(&j3), vec!["core"]);

    // 4. `--profile backend --exclude core` -> `["api"]`
    let (c4, j4) = run_mogit_json(
        ws.root(),
        home.path(),
        &["--profile", "backend", "--exclude", "core"],
        &["ping"],
    );
    assert_eq!(c4, 0);
    assert_eq!(selected_names(&j4), vec!["api"]);

    // 5. Empty intersection (`--profile backend --repos web`) MUST fail exit 4 and never fall back to all repos!
    let total_hits_before = ["core", "api", "web", "ops"]
        .into_iter()
        .map(|n| counter_count(&counters_dir.join(format!("{n}.cnt"))))
        .sum::<usize>();

    let (c_empty_set, _) = run_mogit_json(
        ws.root(),
        home.path(),
        &["--profile", "backend", "--repos", "web"],
        &["ping"],
    );
    assert_eq!(c_empty_set, 4);

    // 6. Empty tokens (`--repos ""`, `--repos api,`, `--repos ,core`, `--exclude ""`, `--exclude ,api`) -> exit 4, zero executions!
    for bad_prefix in [
        &["--repos", ""][..],
        &["--repos", "api,"][..],
        &["--repos", ",core"][..],
        &["--exclude", ""][..],
        &["--exclude", "api,"][..],
    ] {
        let (code, j) = run_mogit_json(ws.root(), home.path(), bad_prefix, &["ping"]);
        assert_eq!(code, 4, "expected exit 4 for {bad_prefix:?}, got: {j}");
    }

    // 7. Invalid `default_profile` fails exit 4 when `--repos`/`--profile` omitted, zero executions!
    let broken_cfg = custom_cfg.replace(
        "default_profile = \"backend\"",
        "default_profile = \"missing_prof\"",
    );
    ws.write_config_v5(&broken_cfg)
        .expect("write broken default_profile");
    let (c_bad_prof, _) = run_mogit_json(ws.root(), home.path(), &[], &["ping"]);
    assert_eq!(c_bad_prof, 4);

    let total_hits_after = ["core", "api", "web", "ops"]
        .into_iter()
        .map(|n| counter_count(&counters_dir.join(format!("{n}.cnt"))))
        .sum::<usize>();
    assert_eq!(
        total_hits_before, total_hits_after,
        "rejected repo filters must execute zero user Git commands!"
    );
}

// ============================================================================
// §2 + §10 A4: Lossless argv — spaces, leading hyphens, leading/trailing
// whitespace, `[brackets]`, `add -- --repos "a b"`, and Unix non-UTF-8 OsString
// ============================================================================

#[test]
fn diff_a4_lossless_argv_special_paths_brackets_non_utf8_and_add_double_dash() {
    let harness = TwinHarness::new(&["core", "api"], false, |ws, _home| {
        let core = ws.repo("core").expect("core");
        core.write_file("dir with spaces/file name.txt", "spaced\n")
            .expect("spaced");
        core.write_file("-leading-hyphen.txt", "hyphen\n")
            .expect("hyphen");
        core.write_file(" leading_and_trailing ", "padded\n")
            .expect("padded");
        core.write_file("item[0].txt", "bracket zero\n")
            .expect("bracket0");
        core.write_file("item0.txt", "plain zero (must NOT be glob-matched!)\n")
            .expect("plain0");
        core.write_file("--repos", "file literally named --repos\n")
            .expect("--repos file");
        core.write_file("a b", "file named a b\n")
            .expect("a b file");
    });

    // 1. `mogit --repos core add -- --repos "a b"` -> `--`, `--repos`, and `"a b"` all go to Git!
    harness.run_differential_json(
        &["core"],
        &["--repos", "core"],
        &["add", "--", "--repos", "a b"],
    );

    // 2. Stage spaced, leading-hyphen, leading/trailing whitespace, and literal `:(literal)item[0].txt`
    //    AND unescaped `item[0].txt` (verifying `mogit` does zero involuntary shell globbing or trimming;
    //    Git receives exact argv bytes just like `git -C`!).
    harness.run_differential_json(
        &["core"],
        &["--repos", "core"],
        &[
            "add",
            "--",
            "dir with spaces/file name.txt",
            "-leading-hyphen.txt",
            " leading_and_trailing ",
            ":(literal)item[0].txt",
        ],
    );

    harness.run_differential_json(
        &["core"],
        &["--repos", "core"],
        &["commit", "-m", "  preserve   exact   message  whitespace  "],
    );

    // Verify `item0.txt` is still untracked while `item[0].txt` was committed!
    let ls = run_git_raw(
        harness.twin_b.repo("core").expect("core").path(),
        harness.home_b.path(),
        ["ls-files", "-z"],
        None,
    )
    .stdout_utf8();
    assert!(ls.contains("item[0].txt"));
    assert!(!ls.contains("item0.txt"));

    // 3. Unix non-UTF-8 `OsString` passthrough: raw non-UTF-8 bytes must reach `git` untouched
    //    without panicking or being mangled before Git sees them.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let raw_msg = OsStr::from_bytes(b"raw-non-utf8-\xff-\xfe-commit");
        for (ws, home) in [
            (&harness.twin_a, harness.home_a.path()),
            (&harness.twin_b, harness.home_b.path()),
        ] {
            let core = ws.repo("core").expect("core");
            core.write_file("non_utf8_arg.txt", "payload\n")
                .expect("write");
            assert_eq!(
                run_git_raw(core.path(), home, ["add", "--", "non_utf8_arg.txt"], None).exit_code,
                0
            );
        }

        let git_out = run_git_raw(
            harness.twin_a.repo("core").expect("core").path(),
            harness.home_a.path(),
            [
                OsStr::new("-c"),
                OsStr::new("i18n.commitEncoding=ISO-8859-1"),
                OsStr::new("commit"),
                OsStr::new("-m"),
                raw_msg,
            ],
            None,
        );
        let mogit_out = run_mogit_raw(
            harness.twin_b.root(),
            harness.home_b.path(),
            [
                OsStr::new("-C"),
                harness.twin_b.root().as_os_str(),
                OsStr::new("--non-interactive"),
                OsStr::new("--repos"),
                OsStr::new("core"),
                OsStr::new("-c"),
                OsStr::new("i18n.commitEncoding=ISO-8859-1"),
                OsStr::new("commit"),
                OsStr::new("-m"),
                raw_msg,
            ],
            None,
        );
        assert_eq!(git_out.exit_code, 0);
        assert_eq!(mogit_out.exit_code, 0);

        let raw_log_a = run_git_raw(
            harness.twin_a.repo("core").expect("core").path(),
            harness.home_a.path(),
            ["cat-file", "commit", "HEAD"],
            None,
        )
        .stdout;
        let raw_log_b = run_git_raw(
            harness.twin_b.repo("core").expect("core").path(),
            harness.home_b.path(),
            ["cat-file", "commit", "HEAD"],
            None,
        )
        .stdout;
        assert!(
            raw_log_b.windows(3).any(|w| w == [0xff, b'-', 0xfe]),
            "commit object must preserve exact raw non-UTF-8 bytes 0xff '-' 0xfe"
        );
        assert_eq!(
            raw_log_a, raw_log_b,
            "commit object with non-UTF-8 OsString message must match `git -C` byte-for-byte!"
        );
        harness.assert_all_repos_equivalent("after non-UTF-8 OsString commit");
    }
}

// ============================================================================
// §1 + §3 + §10 G1: Partially staged file (staged A, worktree B) + unrelated
// staged file across `commit -m`, `commit -a -m`, and `commit -m ... -- <path>`
// ============================================================================

#[test]
fn diff_g1_commit_partial_staging_all_flag_and_explicit_pathspec_parity() {
    let prepare_partial_staging = |ws: &MockWorkspace, home: &Path| {
        for name in ["core", "api"] {
            let repo = ws.repo(name).expect("repo");
            repo.write_file("shared.txt", "base\n").expect("base");
            repo.write_file("unrelated.txt", "unrelated base\n")
                .expect("unrelated base");
            repo.write_file(".gitignore", "*.ignored\n")
                .expect("gitignore");
            assert_eq!(
                run_git_raw(
                    repo.path(),
                    home,
                    ["add", "--", "shared.txt", "unrelated.txt", ".gitignore"],
                    None
                )
                .exit_code,
                0
            );
            assert_eq!(
                run_git_raw(
                    repo.path(),
                    home,
                    ["commit", "-m", "seed tracked files"],
                    None
                )
                .exit_code,
                0
            );
            repo.write_file("local_cache.ignored", "must survive untouched\n")
                .expect("ignored");

            // Stage version A of `shared.txt`, then overwrite working tree with version B!
            repo.write_file("shared.txt", "version A (staged)\n")
                .expect("vA");
            assert_eq!(
                run_git_raw(repo.path(), home, ["add", "--", "shared.txt"], None).exit_code,
                0
            );
            repo.write_file("shared.txt", "version B (worktree)\n")
                .expect("vB");

            // Also stage an unrelated file change + leave an untracked file.
            repo.write_file("unrelated.txt", "unrelated staged change\n")
                .expect("unrelated staged");
            assert_eq!(
                run_git_raw(repo.path(), home, ["add", "--", "unrelated.txt"], None).exit_code,
                0
            );
            repo.write_file("untracked.tmp", "untracked notes\n")
                .expect("untracked");
        }
    };

    // Subcase G1a: `commit -m` commits ONLY staged version A + unrelated staged, keeping version B in worktree!
    {
        let h = TwinHarness::new(&["core", "api"], false, prepare_partial_staging);
        h.run_differential_json(
            &["core", "api"],
            &["--repos", "core,api"],
            &["commit", "-m", "commit staged index only"],
        );
        let core_dir = h.twin_b.repo("core").expect("core").path();
        assert_eq!(
            run_git_raw(core_dir, h.home_b.path(), ["show", "HEAD:shared.txt"], None).stdout_utf8(),
            "version A (staged)\n"
        );
        assert_eq!(
            fs::read_to_string(core_dir.join("shared.txt")).expect("wt"),
            "version B (worktree)\n"
        );
    }

    // Subcase G1b: `commit -a -m` commits working tree version B + unrelated staged!
    {
        let h = TwinHarness::new(&["core", "api"], false, prepare_partial_staging);
        h.run_differential_json(
            &["core", "api"],
            &["--repos", "core,api"],
            &["commit", "-a", "-m", "commit all tracked"],
        );
        let core_dir = h.twin_b.repo("core").expect("core").path();
        assert_eq!(
            run_git_raw(core_dir, h.home_b.path(), ["show", "HEAD:shared.txt"], None).stdout_utf8(),
            "version B (worktree)\n"
        );
    }

    // Subcase G1c: `commit -m ... -- shared.txt` commits version B of `shared.txt` while leaving
    // `unrelated.txt` staged in the index, matching `git -C` 100%!
    {
        let h = TwinHarness::new(&["core", "api"], false, prepare_partial_staging);
        h.run_differential_json(
            &["core", "api"],
            &["--repos", "core,api"],
            &[
                "commit",
                "-m",
                "commit explicit path only",
                "--",
                "shared.txt",
            ],
        );
        let core_dir = h.twin_b.repo("core").expect("core").path();
        assert_eq!(
            run_git_raw(core_dir, h.home_b.path(), ["show", "HEAD:shared.txt"], None).stdout_utf8(),
            "version B (worktree)\n"
        );
        assert_eq!(
            run_git_raw(core_dir, h.home_b.path(), ["show", ":unrelated.txt"], None).stdout_utf8(),
            "unrelated staged change\n",
            "unrelated staged file must remain staged in index"
        );
    }
}

// ============================================================================
// §10 G2: `pre-commit` failure (no retry, index preserved) and `post-commit`
// failure (commit NOT undone/rolled back!)
// ============================================================================

#[cfg(unix)]
#[test]
fn diff_g2_commit_pre_commit_and_post_commit_hook_failures_preserve_git_semantics() {
    // Subcase G2a: `pre-commit` fails -> invoked once, HEAD unchanged, partial staging preserved
    {
        let h = TwinHarness::new(&["core"], false, |ws, home| {
            let core = ws.repo("core").expect("core");
            let counter = ws.root().parent().expect("base").join("pre_commit.cnt");
            core.write_file("f.txt", "base\n").expect("base");
            assert_eq!(
                run_git_raw(core.path(), home, ["add", "--", "f.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(core.path(), home, ["commit", "-m", "base"], None).exit_code,
                0
            );
            core.write_file("f.txt", "staged A\n").expect("A");
            assert_eq!(
                run_git_raw(core.path(), home, ["add", "--", "f.txt"], None).exit_code,
                0
            );
            core.write_file("f.txt", "worktree B\n").expect("B");

            write_executable_hook(
                core,
                "pre-commit",
                &format!(
                    "#!/bin/sh\necho pre >> '{}'\necho 'pre-commit rejected' >&2\nexit 1\n",
                    counter.display()
                ),
            );
        });

        let before_oid = h
            .twin_b
            .repo("core")
            .expect("core")
            .head_oid()
            .expect("head");
        let (_git_res, mogit_out, _json) = h.run_differential_json(
            &["core"],
            &["--repos", "core"],
            &["commit", "-m", "blocked by pre-commit"],
        );
        assert_eq!(mogit_out.exit_code, 1);
        assert_eq!(
            h.twin_b
                .repo("core")
                .expect("core")
                .head_oid()
                .expect("head"),
            before_oid
        );
        let counter_b = h
            .twin_b
            .root()
            .parent()
            .expect("base")
            .join("pre_commit.cnt");
        assert_eq!(
            counter_count(&counter_b),
            1,
            "pre-commit hook must run exactly once (zero retries)"
        );
    }

    // Subcase G2b: `post-commit` fails after commit lands -> commit MUST remain landed and index clean!
    {
        let h = TwinHarness::new(&["core"], false, |ws, home| {
            let core = ws.repo("core").expect("core");
            let counter = ws.root().parent().expect("base").join("post_commit.cnt");
            core.write_file("landed.txt", "new commit data\n")
                .expect("write");
            assert_eq!(
                run_git_raw(core.path(), home, ["add", "--", "landed.txt"], None).exit_code,
                0
            );
            write_executable_hook(
                core,
                "post-commit",
                &format!(
                    "#!/bin/sh\necho post >> '{}'\necho '[[unparseable post-commit failure]]' >&2\nexit 1\n",
                    counter.display()
                ),
            );
        });

        let before_oid = h
            .twin_b
            .repo("core")
            .expect("core")
            .head_oid()
            .expect("head");
        let (_git_res, mogit_out, json) = h.run_differential_json(
            &["core"],
            &["--repos", "core"],
            &["commit", "-m", "commit survives post-commit failure"],
        );
        // Native Git (`man githooks`) ignores `post-commit` exit status and exits 0;
        // the landed commit MUST remain intact with clean index and `action == "committed"`.
        assert_eq!(mogit_out.exit_code, 0);
        let after_oid = h
            .twin_b
            .repo("core")
            .expect("core")
            .head_oid()
            .expect("head");
        assert_ne!(
            after_oid, before_oid,
            "commit landed before post-commit hook and MUST NOT be undone!"
        );
        let rep = find_repo(&json, "core");
        assert_eq!(rep["action"], "committed");
        assert_eq!(rep["new_target_oid"].as_str(), Some(after_oid.as_str()));
        let counter_b = h
            .twin_b
            .root()
            .parent()
            .expect("base")
            .join("post_commit.cnt");
        assert_eq!(counter_count(&counter_b), 1);
    }
}

// ============================================================================
// §1 + §3 + §10 G3: `switch` with dirty non-overlapping worktree, linked
// `git worktree` branch lock (partial success, no rollback), & `checkout -- <path>`
// ============================================================================

#[test]
fn diff_g3_switch_dirty_non_overlapping_linked_worktree_lock_partial_success_and_checkout_path() {
    let harness = TwinHarness::new(&["r1", "r2"], false, |ws, home| {
        for name in ["r1", "r2"] {
            let repo = ws.repo(name).expect("repo");
            assert_eq!(
                run_git_raw(repo.path(), home, ["switch", "-c", "feature/next"], None).exit_code,
                0
            );
            repo.write_file("feature_only.txt", "on feature\n")
                .expect("write");
            assert_eq!(
                run_git_raw(repo.path(), home, ["add", "--", "feature_only.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["commit", "-m", "feature commit"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["switch", "-c", "feature/locked"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["switch", "master"], None).exit_code,
                0
            );

            // Dirty tracked `README.md` (identical between master and feature/next) + untracked file
            repo.write_file("README.md", &format!("# {name}\ndirty local edit\n"))
                .expect("dirty readme");
            repo.write_file("local.untracked", "keep me\n")
                .expect("untracked");
        }

        // Lock `feature/locked` in a linked worktree ONLY for `r2`!
        let linked_dir = ws.root().parent().expect("base").join("r2-linked-wt");
        let r2 = ws.repo("r2").expect("r2");
        assert_eq!(
            run_git_raw(
                r2.path(),
                home,
                [
                    "worktree",
                    "add",
                    linked_dir.to_str().expect("utf8"),
                    "feature/locked",
                ],
                None
            )
            .exit_code,
            0
        );
    });

    // 1. Dirty worktree without overlap on `switch feature/next` -> both repos switch and keep dirty edits!
    harness.run_differential_json(&["r1", "r2"], &[], &["switch", "feature/next"]);
    assert_eq!(
        harness
            .twin_b
            .repo("r1")
            .expect("r1")
            .current_branch()
            .expect("br")
            .as_deref(),
        Some("feature/next")
    );

    // 2. `switch feature/locked` -> `r1` succeeds, `r2` fails (locked by linked worktree);
    //    `r1` is NOT rolled back!
    let (_git_res, mogit_out, json_lock) =
        harness.run_differential_json(&["r1", "r2"], &[], &["switch", "feature/locked"]);
    assert_eq!(mogit_out.exit_code, 1);
    assert_eq!(find_repo(&json_lock, "r1")["action"], "switched");
    assert_eq!(find_repo(&json_lock, "r2")["action"], "failed");
    assert_eq!(
        harness
            .twin_b
            .repo("r1")
            .expect("r1")
            .current_branch()
            .expect("br")
            .as_deref(),
        Some("feature/locked")
    );
    assert_eq!(
        harness
            .twin_b
            .repo("r2")
            .expect("r2")
            .current_branch()
            .expect("br")
            .as_deref(),
        Some("feature/next")
    );

    // 3. `checkout -- README.md` restores file without changing branch and NEVER reports `switched`!
    let (_git_co, _out_co, json_co) =
        harness.run_differential_json(&["r1", "r2"], &[], &["checkout", "--", "README.md"]);
    assert_eq!(find_repo(&json_co, "r1")["action"], "ok");
    assert_eq!(find_repo(&json_co, "r2")["action"], "ok");

    // Also check plain `--non-interactive` text output does NOT report `Switched` on file restore.
    for (ws, home) in [
        (&harness.twin_a, harness.home_a.path()),
        (&harness.twin_b, harness.home_b.path()),
    ] {
        ws.repo("r1")
            .expect("r1")
            .write_file("README.md", "dirty again\n")
            .expect("dirty again");
        let _ = home;
    }
    let _ = run_git_raw(
        harness.twin_a.repo("r1").expect("r1").path(),
        harness.home_a.path(),
        ["checkout", "--", "README.md"],
        None,
    );
    let plain_co = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &[
            "--non-interactive",
            "--repos",
            "r1",
            "checkout",
            "--",
            "README.md",
        ],
    );
    assert_eq!(plain_co.exit_code, 0);
    assert!(
        !plain_co
            .stdout_utf8()
            .to_ascii_lowercase()
            .contains("switched"),
        "`checkout -- <path>` must never display `Switched`: {}",
        plain_co.stdout_utf8()
    );
    harness.assert_all_repos_equivalent("after plain checkout -- README.md");
}

// ============================================================================
// §3 + §10 G4: Per-repo `fetch` configs & stale remote-tracking refs
// (no forced `--prune`, no forced `--all`, no local branch fast-forwarding)
// ============================================================================

#[test]
fn diff_g4_fetch_per_repo_refspecs_and_stale_tracking_refs_no_forced_prune_or_ff() {
    let harness = TwinHarness::new(&["r1", "r2"], true, |ws, home| {
        for name in ["r1", "r2"] {
            let repo = ws.repo(name).expect("repo");
            let bare = ws.bare_remote_path(name).expect("bare");

            // Create and push `stale-branch` and `release/v1`, fetch them, then delete `stale-branch` on bare remote!
            for br in ["stale-branch", "release/v1"] {
                assert_eq!(
                    run_git_raw(repo.path(), home, ["branch", br], None).exit_code,
                    0
                );
                assert_eq!(
                    run_git_raw(repo.path(), home, ["push", "origin", br], None).exit_code,
                    0
                );
                assert_eq!(
                    run_git_raw(repo.path(), home, ["branch", "-D", br], None).exit_code,
                    0
                );
            }
            assert_eq!(
                run_git_raw(repo.path(), home, ["fetch", "origin"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(bare, home, ["branch", "-D", "stale-branch"], None).exit_code,
                0
            );

            // Advance bare remote `master` and `release/v1` via a scratch clone under FIXED_GIT_ENV
            let bare_url = ws.bare_remote_url(name).expect("url");
            let scratch = TempDir::new().expect("scratch");
            assert_eq!(
                run_git_raw(
                    scratch.path(),
                    home,
                    ["clone", "-b", "master", &bare_url, "cl"],
                    None
                )
                .exit_code,
                0
            );
            let cl = scratch.path().join("cl");
            fs::write(cl.join("remote_master.txt"), "remote advance\n").expect("write");
            assert_eq!(
                run_git_raw(&cl, home, ["add", "remote_master.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(&cl, home, ["commit", "-m", "advance remote master"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(&cl, home, ["push", "origin", "master"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(&cl, home, ["switch", "release/v1"], None).exit_code,
                0
            );
            fs::write(cl.join("rel.txt"), "release v1\n").expect("write rel");
            assert_eq!(
                run_git_raw(&cl, home, ["add", "rel.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(&cl, home, ["commit", "-m", "advance release/v1"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(&cl, home, ["push", "origin", "release/v1"], None).exit_code,
                0
            );
        }

        // Configure `r1` with `fetch.prune = false` (default refspec) and
        // `r2` with restricted refspec `release/*` ONLY (so `origin/master` & `origin/stale-branch` are untouched!).
        let r1 = ws.repo("r1").expect("r1");
        assert_eq!(
            run_git_raw(
                r1.path(),
                home,
                ["config", "--local", "fetch.prune", "false"],
                None
            )
            .exit_code,
            0
        );
        let r2 = ws.repo("r2").expect("r2");
        assert_eq!(
            run_git_raw(
                r2.path(),
                home,
                [
                    "config",
                    "--local",
                    "remote.origin.fetch",
                    "+refs/heads/release/*:refs/remotes/origin/release/*",
                ],
                None
            )
            .exit_code,
            0
        );
    });

    let r1_local_master_before = harness
        .twin_b
        .repo("r1")
        .expect("r1")
        .rev_parse("refs/heads/master")
        .expect("master");
    let r2_origin_master_before = harness
        .twin_b
        .repo("r2")
        .expect("r2")
        .rev_parse("refs/remotes/origin/master")
        .expect("origin/master");

    harness.run_differential_json(&["r1", "r2"], &[], &["fetch"]);

    // `r1` still has `refs/remotes/origin/stale-branch` (no forced `--prune`!) and local `master` did NOT move!
    let r1_b = harness.twin_b.repo("r1").expect("r1");
    assert!(
        r1_b.rev_parse("refs/remotes/origin/stale-branch").is_ok(),
        "`mogit fetch` must NOT force `--prune` on `r1`"
    );
    assert_eq!(
        r1_b.rev_parse("refs/heads/master").expect("master after"),
        r1_local_master_before,
        "`mogit fetch` must NOT fast-forward local branch `master`"
    );

    // `r2` respected its restricted `remote.origin.fetch` (`origin/master` did NOT move, `origin/release/v1` DID move)
    let r2_b = harness.twin_b.repo("r2").expect("r2");
    assert_eq!(
        r2_b.rev_parse("refs/remotes/origin/master").expect("r2 om"),
        r2_origin_master_before
    );
}

// ============================================================================
// §3 + §8 + §10 G5: Native `merge` across repos on different current branches
// (fast-forward, conflict, `merge --abort`, `merge --continue`, zero checkpoints!)
// ============================================================================

#[test]
fn diff_g5_native_merge_different_current_branches_ff_conflict_continue_and_abort_zero_checkpoints()
{
    let harness = TwinHarness::new(&["r1", "r2"], true, |ws, home| {
        // `r1`: `dev` can fast-forward to `topic`, plus bare remote has an unfetched extra commit on `topic`
        let r1 = ws.repo("r1").expect("r1");
        assert_eq!(
            run_git_raw(r1.path(), home, ["branch", "dev"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["switch", "-c", "topic"], None).exit_code,
            0
        );
        r1.write_file("topic.txt", "local topic v1\n")
            .expect("write");
        assert_eq!(
            run_git_raw(r1.path(), home, ["add", "topic.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["commit", "-m", "topic v1"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["push", "-u", "origin", "topic"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["switch", "dev"], None).exit_code,
            0
        );

        // Advance bare remote `topic` on `r1` (UNFETCHED) — native `mogit merge topic` must NOT auto-fetch it!
        let bare_url = ws.bare_remote_url("r1").expect("url");
        let sc = TempDir::new().expect("sc");
        assert_eq!(
            run_git_raw(
                sc.path(),
                home,
                ["clone", "-b", "topic", &bare_url, "c"],
                None
            )
            .exit_code,
            0
        );
        let cl = sc.path().join("c");
        fs::write(cl.join("unfetched.txt"), "remote only\n").expect("write");
        assert_eq!(
            run_git_raw(&cl, home, ["add", "unfetched.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(&cl, home, ["commit", "-m", "unfetched remote topic"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(&cl, home, ["push", "origin", "topic"], None).exit_code,
            0
        );

        // `r2`: `staging` diverges and conflicts with `topic` on `shared.txt`
        let r2 = ws.repo("r2").expect("r2");
        r2.write_file("shared.txt", "line1: base\n").expect("base");
        assert_eq!(
            run_git_raw(r2.path(), home, ["add", "shared.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["commit", "-m", "shared base"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["switch", "-c", "topic"], None).exit_code,
            0
        );
        r2.write_file("shared.txt", "line1: topic edit\n")
            .expect("topic");
        assert_eq!(
            run_git_raw(r2.path(), home, ["add", "shared.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["commit", "-m", "topic edit"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["switch", "master"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["switch", "-c", "staging"], None).exit_code,
            0
        );
        r2.write_file("shared.txt", "line1: staging edit\n")
            .expect("staging");
        assert_eq!(
            run_git_raw(r2.path(), home, ["add", "shared.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["commit", "-m", "staging edit"], None).exit_code,
            0
        );
    });

    // 1. `mogit merge topic`: `r1` fast-forwards `dev` (single parent, no forced `--no-ff`, no auto-fetch!),
    //    `r2` stops in `MERGE_HEAD` on `staging`, zero `.mogit/runs/` or `latest.json` created!
    let (_git_res, mogit_out, json_m) =
        harness.run_differential_json(&["r1", "r2"], &[], &["merge", "topic"]);
    assert_eq!(mogit_out.exit_code, 1);
    assert!(!harness.twin_b.root().join(".mogit/latest.json").exists());
    assert!(!harness.twin_b.root().join(".mogit/runs").exists());
    assert!(
        !harness
            .twin_b
            .repo("r1")
            .expect("r1")
            .path()
            .join("unfetched.txt")
            .exists(),
        "native `mogit merge` must not auto-fetch remote commits"
    );
    assert_eq!(
        find_repo(&json_m, "r2")["issues"][0]["code"],
        "merge_conflict"
    );

    // 2. `mogit --repos r2 merge --abort` -> clears `MERGE_HEAD` cleanly, zero checkpoints!
    harness.run_differential_json(&["r2"], &["--repos", "r2"], &["merge", "--abort"]);
    assert_eq!(
        GitRepo::open(
            harness.twin_b.repo("r2").expect("r2").path(),
            ProcessGitRunner
        )
        .expect("open")
        .status()
        .expect("st")
        .in_progress,
        None
    );

    // 3. Re-trigger conflict in `r2`, resolve + `mogit --repos r2 add` + `mogit --repos r2 merge --continue`
    //    (passing `--no-edit` via `-c core.editor=true` or `commit --no-edit` / `merge --no-edit --continue`?
    //    Note: `git merge --continue` invokes editor unless `GIT_EDITOR=true` or `-c core.editor=true`!).
    harness.run_differential_json(&["r2"], &["--repos", "r2"], &["merge", "topic"]);
    for ws in [&harness.twin_a, &harness.twin_b] {
        ws.repo("r2")
            .expect("r2")
            .write_file("shared.txt", "line1: resolved\n")
            .expect("resolve");
    }
    harness.run_differential_json(&["r2"], &["--repos", "r2"], &["add", "--", "shared.txt"]);
    harness.run_differential_json(
        &["r2"],
        &["--repos", "r2"],
        &["-c", "core.editor=true", "merge", "--continue"],
    );
    assert!(!harness.twin_b.root().join(".mogit/latest.json").exists());
}

// ============================================================================
// §3 + §10 G6: Native `push` with different upstreams, explicit refspec,
// non-fast-forward rejection (no auto-rebase!), and `push --dry-run`
// ============================================================================

#[test]
fn diff_g6_native_push_different_upstreams_explicit_refspec_non_ff_rejection_and_push_dry_run() {
    let harness = TwinHarness::new(&["r1", "r2"], true, |ws, home| {
        // `r1`: on `feature/a` tracking `origin/feature/a`, 1 commit ahead
        let r1 = ws.repo("r1").expect("r1");
        assert_eq!(
            run_git_raw(r1.path(), home, ["switch", "-c", "feature/a"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["push", "-u", "origin", "feature/a"], None).exit_code,
            0
        );
        r1.write_file("a.txt", "ahead 1\n").expect("write a");
        assert_eq!(
            run_git_raw(r1.path(), home, ["add", "a.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["commit", "-m", "r1 ahead"], None).exit_code,
            0
        );

        // `r2`: on `local-work` tracking differently-named `origin/published-work` (`push.default = upstream`)
        let r2 = ws.repo("r2").expect("r2");
        assert_eq!(
            run_git_raw(r2.path(), home, ["switch", "-c", "local-work"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(
                r2.path(),
                home,
                ["push", "origin", "HEAD:refs/heads/published-work"],
                None
            )
            .exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["fetch", "origin"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(
                r2.path(),
                home,
                [
                    "branch",
                    "--set-upstream-to=origin/published-work",
                    "local-work"
                ],
                None
            )
            .exit_code,
            0
        );
        assert_eq!(
            run_git_raw(
                r2.path(),
                home,
                ["config", "--local", "push.default", "upstream"],
                None
            )
            .exit_code,
            0
        );
        r2.write_file("b.txt", "ahead upstream\n").expect("write b");
        assert_eq!(
            run_git_raw(r2.path(), home, ["add", "b.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r2.path(), home, ["commit", "-m", "r2 ahead"], None).exit_code,
            0
        );
    });

    let r1_bare_before = bare_refs_map(harness.twin_b.bare_remote_path("r1").expect("bare r1"));
    let r2_bare_before = bare_refs_map(harness.twin_b.bare_remote_path("r2").expect("bare r2"));

    // 1. `mogit push --dry-run` -> passed directly to Git, bare remotes 100% unchanged!
    harness.run_differential_json(&["r1", "r2"], &[], &["push", "--dry-run"]);
    assert_eq!(
        bare_refs_map(harness.twin_b.bare_remote_path("r1").expect("bare r1")),
        r1_bare_before
    );
    assert_eq!(
        bare_refs_map(harness.twin_b.bare_remote_path("r2").expect("bare r2")),
        r2_bare_before
    );

    // 2. Bare `mogit push` -> updates `origin/feature/a` in `r1` and `origin/published-work` in `r2`!
    harness.run_differential_json(&["r1", "r2"], &[], &["push"]);
    assert_eq!(
        bare_rev_parse(
            harness.twin_b.bare_remote_path("r2").expect("bare r2"),
            "refs/heads/published-work"
        ),
        harness
            .twin_b
            .repo("r2")
            .expect("r2")
            .head_oid()
            .expect("head")
            .as_str()
    );

    // 3. Explicit refspec `mogit --repos r1 push origin HEAD:refs/heads/custom-ref`
    harness.run_differential_json(
        &["r1"],
        &["--repos", "r1"],
        &["push", "origin", "HEAD:refs/heads/custom-ref"],
    );

    // 4. Non-fast-forward rejection: even though `.mogit/config.toml` has `rejected_push = "rebase_merges_once"`,
    //    native `mogit push` MUST fail with Git's non-fast-forward rejection and NEVER auto-rebase!
    for (ws, home) in [
        (&harness.twin_a, harness.home_a.path()),
        (&harness.twin_b, harness.home_b.path()),
    ] {
        let bare_url = ws.bare_remote_url("r1").expect("url");
        let sc = TempDir::new().expect("sc");
        assert_eq!(
            run_git_raw(
                sc.path(),
                home,
                ["clone", "-b", "feature/a", &bare_url, "c"],
                None
            )
            .exit_code,
            0
        );
        let cl = sc.path().join("c");
        fs::write(cl.join("remote_ non_ff.txt"), "teammate push\n").expect("write");
        assert_eq!(run_git_raw(&cl, home, ["add", "-A"], None).exit_code, 0);
        assert_eq!(
            run_git_raw(&cl, home, ["commit", "-m", "teammate commit"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(&cl, home, ["push", "origin", "feature/a"], None).exit_code,
            0
        );

        let r1 = ws.repo("r1").expect("r1");
        r1.write_file("local_diverged.txt", "local commit\n")
            .expect("write");
        assert_eq!(
            run_git_raw(r1.path(), home, ["add", "local_diverged.txt"], None).exit_code,
            0
        );
        assert_eq!(
            run_git_raw(r1.path(), home, ["commit", "-m", "local diverged"], None).exit_code,
            0
        );
    }

    let r1_local_oid_before = harness
        .twin_b
        .repo("r1")
        .expect("r1")
        .head_oid()
        .expect("head");
    let (_git_nff, mogit_nff, json_nff) =
        harness.run_differential_json(&["r1"], &["--repos", "r1"], &["push"]);
    assert_eq!(mogit_nff.exit_code, 1);
    assert_eq!(
        harness
            .twin_b
            .repo("r1")
            .expect("r1")
            .head_oid()
            .expect("head after"),
        r1_local_oid_before,
        "native `mogit push` must NEVER rewrite/auto-rebase local history on non-fast-forward!"
    );
    assert_eq!(
        find_repo(&json_nff, "r1")["issues"][0]["code"],
        "non_fast_forward"
    );
}

// ============================================================================
// §5 + §10 T1: `log` single-repo, multi-repo `-N`, `--graph`, piped plain
// text (no ANSI/pager), and early downstream pipe close reaping children
// ============================================================================

#[test]
fn diff_t1_log_single_multi_repo_limit_graph_piped_plain_and_early_pipe_close_reaps_children() {
    let harness = TwinHarness::new(&["core", "api"], false, |ws, home| {
        for name in ["core", "api"] {
            let repo = ws.repo(name).expect("repo");
            for i in 1..=5 {
                repo.write_file("history.txt", &format!("{name} commit {i}\n"))
                    .expect("write");
                assert_eq!(
                    run_git_raw(repo.path(), home, ["add", "history.txt"], None).exit_code,
                    0
                );
                assert_eq!(
                    run_git_raw(
                        repo.path(),
                        home,
                        ["commit", "-m", &format!("{name} step {i}")],
                        None
                    )
                    .exit_code,
                    0
                );
            }
            // Add a side-branch merge so `log --graph` renders real graph edges
            assert_eq!(
                run_git_raw(repo.path(), home, ["switch", "-c", "side", "HEAD~2"], None).exit_code,
                0
            );
            repo.write_file("side.txt", "side work\n").expect("side");
            assert_eq!(
                run_git_raw(repo.path(), home, ["add", "side.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["commit", "-m", "side commit"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["switch", "master"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(
                    repo.path(),
                    home,
                    ["merge", "--no-ff", "-m", "merge side", "side"],
                    None
                )
                .exit_code,
                0
            );
        }
    });

    // 1. Single-repo piped `mogit --repos core log -3 --oneline` -> byte-for-byte identical to `git -C`!
    let git_single_log = run_git_raw(
        harness.twin_a.repo("core").expect("core").path(),
        harness.home_a.path(),
        ["log", "-3", "--oneline"],
        None,
    );
    let mogit_single_log = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--repos", "core", "log", "-3", "--oneline"],
    );
    assert_eq!(mogit_single_log.exit_code, 0);
    assert_eq!(mogit_single_log.stdout, git_single_log.stdout);

    // 2. Multi-repo piped `mogit --repos core,api log -2 --oneline` & `--graph` ->
    //    each repo independently emits 2 commits, grouped by header, zero ANSI!
    let multi_log = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--repos", "core,api", "log", "-2", "--oneline"],
    );
    assert_eq!(multi_log.exit_code, 0);
    let multi_text = multi_log.stdout_utf8();
    assert!(
        !multi_text.contains('\x1b'),
        "piped log must contain zero ANSI"
    );
    assert!(multi_text.contains("=== core ==="));
    assert!(multi_text.contains("=== api ==="));
    let non_header_lines: Vec<&str> = multi_text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("=== "))
        .collect();
    assert_eq!(
        non_header_lines.len(),
        4,
        "2 repos x `-2` must yield 4 commit lines, got:\n{multi_text}"
    );

    let graph_log = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--repos", "core,api", "log", "--graph", "--oneline", "-4"],
    );
    assert_eq!(graph_log.exit_code, 0);
    assert!(
        graph_log.stdout_utf8().contains('*') && graph_log.stdout_utf8().contains('\\'),
        "expected `--graph` ASCII topology in:\n{}",
        graph_log.stdout_utf8()
    );

    // 3. `--json` log parity
    harness.run_differential_json(
        &["core", "api"],
        &["--repos", "core,api"],
        &["log", "-3", "--oneline"],
    );

    // 4. Early downstream pipe close: read 24 bytes from a large `log -p` stream, close read pipe,
    //    and verify `mogit` exits cleanly without panic and reaps child `git` processes promptly.
    let big_payload = "line of log padding for pipe buffer saturation\n".repeat(4000);
    harness
        .twin_b
        .repo("core")
        .expect("core")
        .commit_file("huge.txt", &big_payload, "huge commit for EPIPE")
        .expect("commit huge");

    let mut cmd = Command::new(MOGIT_BIN);
    apply_isolated_git_env(&mut cmd, harness.home_b.path());
    cmd.args([
        "-C",
        harness.twin_b.root().to_str().expect("utf8"),
        "--repos",
        "core,api",
        "log",
        "-p",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn mogit log -p");
    {
        let mut out_pipe = child.stdout.take().expect("stdout pipe");
        let mut head = [0u8; 24];
        out_pipe.read_exact(&mut head).expect("read first 24 bytes");
        // `out_pipe` drops here -> closes downstream reader (`BrokenPipe`)!
    }
    let status = child.wait().expect("wait mogit after EPIPE");
    let mut err_text = String::new();
    if let Some(mut err_pipe) = child.stderr.take() {
        let _ = err_pipe.read_to_string(&mut err_text);
    }
    assert!(
        status.success(),
        "early downstream pipe close must exit 0 cleanly without panic; status={status:?}, stderr={err_text}"
    );
    assert!(
        !err_text.contains("panicked"),
        "must not panic on BrokenPipe: {err_text}"
    );
}

// ============================================================================
// §5 + §10 T2: Piped `stdin` single-repo (`commit -F -`, `apply -`) vs
// multi-repo exit-4 rejection, `GIT_EDITOR=false` non-interactive guard, & PTY
// ============================================================================

#[test]
fn diff_t2_piped_stdin_single_vs_multi_repo_editor_false_and_unix_pty_interactive() {
    let harness = TwinHarness::new(&["core", "api"], false, |ws, home| {
        for name in ["core", "api"] {
            let repo = ws.repo(name).expect("repo");
            repo.write_file("target.txt", "line1\nline2\n")
                .expect("write");
            assert_eq!(
                run_git_raw(repo.path(), home, ["add", "target.txt"], None).exit_code,
                0
            );
            assert_eq!(
                run_git_raw(repo.path(), home, ["commit", "-m", "seed target"], None).exit_code,
                0
            );
        }
    });

    // 1. Non-interactive `commit` WITHOUT `-m` when changes are staged ->
    //    MUST fail cleanly (`GIT_EDITOR=false`) rather than silently succeeding via `GIT_EDITOR=true`!
    for (ws, home) in [
        (&harness.twin_a, harness.home_a.path()),
        (&harness.twin_b, harness.home_b.path()),
    ] {
        let core = ws.repo("core").expect("core");
        core.write_file("staged.txt", "needs message\n")
            .expect("write");
        assert_eq!(
            run_git_raw(core.path(), home, ["add", "staged.txt"], None).exit_code,
            0
        );
    }
    let head_before = harness
        .twin_b
        .repo("core")
        .expect("core")
        .head_oid()
        .expect("head");
    let (_git_ed, mogit_ed, _json_ed) =
        harness.run_differential_json(&["core"], &["--repos", "core"], &["commit"]);
    assert_eq!(mogit_ed.exit_code, 1);
    assert_eq!(
        harness
            .twin_b
            .repo("core")
            .expect("core")
            .head_oid()
            .expect("head after"),
        head_before,
        "non-interactive `mogit commit` without `-m` must NOT create a commit!"
    );

    // 2. Multi-repo piped `stdin` (`mogit --repos core,api commit -F -` and `apply -`) -> exit 4, zero mutations!
    let multi_stdin_commit = run_mogit_raw(
        harness.twin_b.root(),
        harness.home_b.path(),
        [
            "-C",
            harness.twin_b.root().to_str().expect("utf8"),
            "--json",
            "--repos",
            "core,api",
            "commit",
            "-F",
            "-",
        ],
        Some(b"should be rejected\n"),
    );
    assert_eq!(multi_stdin_commit.exit_code, 4);
    let _ = parse_json_envelope(&multi_stdin_commit, "multi-repo commit -F -");
    assert_eq!(
        harness
            .twin_b
            .repo("core")
            .expect("core")
            .head_oid()
            .expect("head"),
        head_before
    );

    // 3. Single-repo piped `stdin` (`commit -F -`) -> succeeds and matches `git -C` 100%!
    let stdin_msg = b"Commit title from stdin\n\nBody paragraph via piped stdin.\n";
    let git_f = run_git_raw(
        harness.twin_a.repo("core").expect("core").path(),
        harness.home_a.path(),
        ["commit", "-F", "-"],
        Some(stdin_msg),
    );
    let mogit_f = run_mogit_raw(
        harness.twin_b.root(),
        harness.home_b.path(),
        [
            "-C",
            harness.twin_b.root().to_str().expect("utf8"),
            "--json",
            "--repos",
            "core",
            "commit",
            "-F",
            "-",
        ],
        Some(stdin_msg),
    );
    assert_eq!(git_f.exit_code, 0);
    assert_eq!(mogit_f.exit_code, 0);
    let _ = parse_json_envelope(&mogit_f, "single-repo commit -F -");
    harness.assert_all_repos_equivalent("after single-repo commit -F -");

    // 4. Single-repo piped `stdin` (`apply -`) vs multi-repo `apply -` rejection (exit 4)!
    let patch = b"diff --git a/target.txt b/target.txt\n--- a/target.txt\n+++ b/target.txt\n@@ -1,2 +1,3 @@\n line1\n line2\n+patched via stdin\n";
    let multi_apply = run_mogit_raw(
        harness.twin_b.root(),
        harness.home_b.path(),
        [
            "-C",
            harness.twin_b.root().to_str().expect("utf8"),
            "--json",
            "--repos",
            "core,api",
            "apply",
            "-",
        ],
        Some(patch),
    );
    assert_eq!(multi_apply.exit_code, 4);

    let git_apply = run_git_raw(
        harness.twin_a.repo("core").expect("core").path(),
        harness.home_a.path(),
        ["apply", "-"],
        Some(patch),
    );
    let mogit_apply = run_mogit_raw(
        harness.twin_b.root(),
        harness.home_b.path(),
        [
            "-C",
            harness.twin_b.root().to_str().expect("utf8"),
            "--non-interactive",
            "--repos",
            "core",
            "apply",
            "-",
        ],
        Some(patch),
    );
    assert_eq!(git_apply.exit_code, 0);
    assert_eq!(mogit_apply.exit_code, 0);
    harness.assert_all_repos_equivalent("after single-repo apply -");

    // 5. Real Unix PTY foreground editor test: `mogit --repos api commit` inside a real PTY
    //    invokes the configured `GIT_EDITOR` in foreground and lands the edited commit!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let api = harness.twin_b.repo("api").expect("api");
        api.write_file("pty_edit.txt", "pty content\n")
            .expect("write");
        assert_eq!(
            run_git_raw(
                api.path(),
                harness.home_b.path(),
                ["add", "pty_edit.txt"],
                None
            )
            .exit_code,
            0
        );

        let editor_script = harness
            .twin_b
            .root()
            .parent()
            .expect("base")
            .join("fake_editor.sh");
        fs::write(
            &editor_script,
            "#!/bin/sh\nprintf 'Edited inside foreground PTY\\n' > \"$1\"\n",
        )
        .expect("write editor");
        let mut perms = fs::metadata(&editor_script).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor_script, perms).expect("chmod");

        let py_pty = r#"
import fcntl, os, pty, select, struct, sys, termios, time
mogit_bin, ws_root, home_dir, editor_sh = sys.argv[1:5]
pid, master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 90, 0, 0))
    os.environ.pop("CI", None)
    os.environ["HOME"] = home_dir
    os.environ["GIT_CONFIG_GLOBAL"] = os.path.join(home_dir, ".gitconfig")
    os.environ["GIT_CONFIG_NOSYSTEM"] = "1"
    os.environ["GIT_EDITOR"] = editor_sh
    os.environ["TERM"] = "xterm-256color"
    os.chdir(ws_root)
    os.execv(mogit_bin, [mogit_bin, "--repos", "api", "commit"])

deadline = time.monotonic() + 10.0
status = None
while time.monotonic() < deadline:
    r, _, _ = select.select([master], [], [], 0.05)
    if r:
        try:
            os.read(master, 4096)
        except OSError:
            pass
    done_pid, st = os.waitpid(pid, os.WNOHANG)
    if done_pid:
        status = st
        break

os.close(master)
if status is None or not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
    sys.exit(1)
sys.exit(0)
"#;
        let pty_out = Command::new("python3")
            .args([
                "-c",
                py_pty,
                MOGIT_BIN,
                harness.twin_b.root().to_str().expect("utf8"),
                harness.home_b.path().to_str().expect("utf8"),
                editor_script.to_str().expect("utf8"),
            ])
            .output()
            .expect("run python3 pty");
        assert!(
            pty_out.status.success(),
            "foreground PTY commit failed: stderr={}",
            String::from_utf8_lossy(&pty_out.stderr)
        );
        let msg = run_git_raw(
            api.path(),
            harness.home_b.path(),
            ["log", "-1", "--format=%s"],
            None,
        )
        .stdout_utf8();
        assert_eq!(msg.trim(), "Edited inside foreground PTY");
    }
}

// ============================================================================
// §5 + §6 + §10 T3: Single-repo `-z` & binary blob byte-exact stdout,
// `--json` / `--jsonl` NDJSON protocol, `diff --exit-code` raw exit 1,
// and root-repository (`path = "."`) `mogit add .` non-pollution safety!
// ============================================================================

#[test]
fn diff_t3_raw_nul_and_binary_bytes_json_jsonl_protocol_diff_exit_code_and_root_repo_add_dot() {
    let raw_binary: Vec<u8> = vec![
        0x00, 0xff, 0xfe, 0x80, 0x81, 0x1b, 0x5b, 0x33, 0x31, 0x6d, 0x0a, 0xde, 0xad, 0xbe, 0xef,
    ];

    let harness = TwinHarness::new(&["core", "api"], false, |ws, home| {
        let core = ws.repo("core").expect("core");
        core.write_bytes("blob.bin", &raw_binary)
            .expect("write binary");
        core.write_file("spaced name.txt", "v1\n").expect("spaced");
        assert_eq!(
            run_git_raw(
                core.path(),
                home,
                ["add", "--", "blob.bin", "spaced name.txt"],
                None
            )
            .exit_code,
            0
        );
        assert_eq!(
            run_git_raw(
                core.path(),
                home,
                ["commit", "-m", "add binary and spaced"],
                None
            )
            .exit_code,
            0
        );
        // Dirty `core` so `status -z` has entries and `diff --exit-code` returns 1 (while `api` stays clean -> 0!)
        core.write_file("spaced name.txt", "v2 dirty\n")
            .expect("dirty");
        core.write_file("untracked nul.txt", "untracked\n")
            .expect("untracked");
    });

    // 1. Single-repo `status -z`, `ls-files -z`, and `cat-file blob HEAD:blob.bin` MUST be byte-exact!
    for args in [
        &["status", "-z"][..],
        &["ls-files", "-z"][..],
        &["cat-file", "blob", "HEAD:blob.bin"][..],
    ] {
        let git_raw = run_git_raw(
            harness.twin_a.repo("core").expect("core").path(),
            harness.home_a.path(),
            args,
            None,
        );
        let mogit_raw = run_mogit_at(
            harness.twin_b.root(),
            harness.home_b.path(),
            &[&["--repos", "core"], args].concat(),
        );
        assert_eq!(git_raw.exit_code, 0);
        assert_eq!(mogit_raw.exit_code, 0);
        assert_eq!(
            mogit_raw.stdout, git_raw.stdout,
            "single-repo `{args:?}` stdout must be 100% byte-for-byte identical to `git -C`!"
        );
    }

    // Multi-repo plain `status -z` must reject (exit 4) rather than concatenating unframed NUL streams,
    // whereas `--json` encodes UTF-8 NUL (`\u0000`) losslessly!
    let multi_plain_z = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--non-interactive", "--repos", "core,api", "status", "-z"],
    );
    assert_eq!(multi_plain_z.exit_code, 4);

    let (json_z_code, json_z) = run_mogit_json(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--repos", "core,api"],
        &["status", "-z"],
    );
    assert_eq!(json_z_code, 0);
    assert!(
        find_repo(&json_z, "core")["raw_outputs"][0]["stdout"]
            .as_str()
            .expect("str")
            .contains('\0'),
        "JSON `status -z` must preserve exact NUL characters"
    );

    // Non-UTF-8 binary blob in `--json` mode must NOT silently corrupt bytes into U+FFFD!
    let (bin_json_code, bin_json) = run_mogit_json(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--repos", "core"],
        &["cat-file", "blob", "HEAD:blob.bin"],
    );
    assert_eq!(bin_json_code, 1);
    assert!(
        !bin_json.to_string().contains('\u{fffd}'),
        "JSON output must never disguise binary bytes as lossy U+FFFD: {bin_json}"
    );

    // 2. `--jsonl` NDJSON streaming & `diff --exit-code` mixed exit codes (`core` -> 1, `api` -> 0)
    harness.run_differential_json(
        &["core", "api"],
        &["--repos", "core,api"],
        &["diff", "--exit-code"],
    );

    let jsonl_out = run_mogit_at(
        harness.twin_b.root(),
        harness.home_b.path(),
        &["--jsonl", "--repos", "core,api", "diff", "--exit-code"],
    );
    assert_eq!(jsonl_out.exit_code, 1);
    let jsonl_text = jsonl_out.stdout_utf8();
    assert!(!jsonl_text.contains('\x1b'));
    let events: Vec<Value> = jsonl_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("each JSONL line must be valid JSON"))
        .collect();
    assert!(
        events.iter().any(|e| e["event"] == "repo_finished"
            && e["repo"]["name"] == "core"
            && e["repo"]["raw_outputs"][0]["exit_code"] == 1),
        "expected `core` raw exit_code 1 in JSONL events: {events:?}"
    );
    assert!(
        events.iter().any(|e| e["event"] == "repo_finished"
            && e["repo"]["name"] == "api"
            && e["repo"]["raw_outputs"][0]["exit_code"] == 0),
        "expected `api` raw exit_code 0 in JSONL events: {events:?}"
    );
    assert_eq!(events.last().expect("last")["event"], "run_finished");

    // 3. Root-repository `mogit add .` safety (§4 L179, §10 L398):
    //    Workspace root itself is a configured Git repository (`path = "."`). Running `mogit status`
    //    and `mogit add .` must NEVER create or stage `.mogit/lock`, `runs/`, `latest.json`, or `history.jsonl`!
    let root_dir = TempDir::new().expect("root repo dir");
    let root_home = init_isolated_home();
    let root_repo = MockRepo::init(root_dir.path(), "master").expect("init root repo");
    fs::create_dir_all(root_repo.path().join(".mogit")).expect("mkdir .mogit");
    fs::write(
        root_repo.path().join(".mogit/config.toml"),
        "version = 5\n\n[workspace]\ndefault_profile = \"default\"\nmain = \"master\"\n\n[[repos]]\nname = \"root\"\npath = \".\"\ntags = [\"default\"]\n\n[profiles.default]\ninclude_tags = [\"default\"]\n",
    )
    .expect("write root .mogit/config.toml");
    root_repo
        .write_file("src/lib.rs", "pub fn v1() {}\n")
        .expect("write lib");
    assert_eq!(
        run_git_raw(
            root_repo.path(),
            root_home.path(),
            ["add", ".mogit/config.toml", "src/lib.rs"],
            None
        )
        .exit_code,
        0
    );
    assert_eq!(
        run_git_raw(
            root_repo.path(),
            root_home.path(),
            ["commit", "-m", "init root workspace"],
            None
        )
        .exit_code,
        0
    );

    let (st_code, _) = run_mogit_json(root_repo.path(), root_home.path(), &[], &["status"]);
    assert_eq!(st_code, 0);

    root_repo
        .write_file("src/lib.rs", "pub fn v2() {}\n")
        .expect("edit lib");
    let (add_code, _) = run_mogit_json(root_repo.path(), root_home.path(), &[], &["add", "."]);
    assert_eq!(add_code, 0);

    let staged_files = run_git_raw(
        root_repo.path(),
        root_home.path(),
        ["diff", "--cached", "--name-only"],
        None,
    )
    .stdout_utf8();
    assert_eq!(
        staged_files.trim(),
        "src/lib.rs",
        "`mogit add .` in root repo must ONLY stage `src/lib.rs`, never `.mogit/*` runtime files! Got: {staged_files}"
    );
}

// ============================================================================
// §1 + §7 + §10 D1: `deploy` candidate isolation — missing-source repo with
// unrelated unpushed draft on target vs `AlreadyMerged + ahead`, plus empty `--prepare`
// ============================================================================

#[test]
fn diff_d1_deploy_candidate_isolation_missing_source_draft_already_merged_ahead_and_empty_prepare()
{
    let home = init_isolated_home();
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api", "admin"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("write v5");

    for name in ["core", "api", "admin"] {
        let r = ws.repo(name).expect("repo");
        r.checkout_new_branch("test").expect("test");
        r.push_set_upstream("origin", "test").expect("push test");
        r.checkout("master").expect("master");
    }

    // `core`: has `feature/x` (+1 commit) ready to merge into `test`
    let core = ws.repo("core").expect("core");
    core.checkout_new_branch("feature/x").expect("core feat");
    core.commit_file("core_feat.rs", "pub fn core_x() {}\n", "feat(core): x")
        .expect("commit core");
    core.push_set_upstream("origin", "feature/x")
        .expect("push core feat");

    // `api`: ALREADY merged `feature/x` into local `test`, so local `test` is `AlreadyMerged` AND 1 merge commit ahead of `origin/test`!
    let api = ws.repo("api").expect("api");
    api.checkout_new_branch("feature/x").expect("api feat");
    api.commit_file("api_feat.rs", "pub fn api_x() {}\n", "feat(api): x")
        .expect("commit api");
    api.push_set_upstream("origin", "feature/x")
        .expect("push api feat");
    api.checkout("test").expect("api test");
    api.merge_no_ff("feature/x", "pre-merged feature/x locally")
        .expect("local merge");
    let api_local_test_oid = api.rev_parse("test").expect("api test oid");
    api.checkout("feature/x").expect("api back to feat");

    // `admin`: does NOT have `feature/x`, AND has an UNRELATED local unpushed draft commit on `test`!
    let admin = ws.repo("admin").expect("admin");
    let admin_remote_before = bare_rev_parse(
        ws.bare_remote_path("admin").expect("bare admin"),
        "refs/heads/test",
    );
    admin.checkout("test").expect("admin test");
    admin
        .commit_file(
            "secret_draft.txt",
            "unrelated unpushed work on admin test\n",
            "wip(admin): draft do NOT push",
        )
        .expect("admin draft");
    admin.checkout("master").expect("admin master");

    // 1. Direct `deploy --from feature/x --to test` -> pushes `core` and `api`, NEVER pushes `admin`!
    let (code, json) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--from", "feature/x", "--to", "test"],
    );
    assert_eq!(code, 0, "deploy failed: {json}");
    assert_eq!(find_repo(&json, "core")["action"], "merged");
    assert_eq!(find_repo(&json, "core")["push_status"], "pushed");
    assert_eq!(find_repo(&json, "api")["action"], "pushed");
    assert_eq!(
        find_repo(&json, "api")["issues"][0]["code"],
        "already_merged"
    );
    assert_eq!(find_repo(&json, "api")["push_status"], "pushed");
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("api").expect("bare api"),
            "refs/heads/test"
        ),
        api_local_test_oid.as_str()
    );

    let admin_rep = find_repo(&json, "admin");
    assert_eq!(admin_rep["action"], "skipped");
    assert_eq!(admin_rep["issues"][0]["code"], "missing_source_branch");
    assert_eq!(admin_rep["push_status"], "skipped_not_merged");
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("admin").expect("bare admin"),
            "refs/heads/test"
        ),
        admin_remote_before,
        "missing-source repo `admin` with unrelated draft on `test` MUST NEVER be pushed!"
    );

    // 2. Empty-candidate `deploy --prepare`: now `core` and `api` are up-to-date while `admin` still has its draft ->
    //    candidate set is empty, completes immediately (`resumable == false`) without pushing `admin`!
    let (prep_code, prep_json) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--from", "feature/x", "--to", "test", "--prepare"],
    );
    assert_eq!(prep_code, 0);
    assert_ne!(prep_json["checkpoint"]["resumable"], Value::Bool(true));
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("admin").expect("bare admin"),
            "refs/heads/test"
        ),
        admin_remote_before
    );
}

// ============================================================================
// §7 + §10 D2: Zero-checkout `deploy --prepare` target OID freeze, clean resume,
// local target amend invalidation, and bare remote advance invalidation
// ============================================================================

#[test]
fn diff_d2_deploy_prepare_zero_checkout_target_amend_and_remote_advance_invalidation() {
    let build_d2_ws = || {
        let home = init_isolated_home();
        let ws = MockWorkspace::builder()
            .with_repos(["core", "api"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "test"])
            .expect("write v5");
        for name in ["core", "api"] {
            let r = ws.repo(name).expect("repo");
            r.checkout_new_branch("test").expect("test");
            r.push_set_upstream("origin", "test").expect("push test");
            r.checkout("master").expect("master");
            r.checkout_new_branch("feature/x").expect("feat");
            r.commit_file(format!("{name}_x.rs"), "pub fn x() {}\n", "feat x")
                .expect("commit x");
            r.push_set_upstream("origin", "feature/x")
                .expect("push feat");
            // Leave worktree on `feature/x` with dirty uncommitted work!
            r.write_file(
                "wip_uncommitted.rs",
                "// developer still working on feature/x\n",
            )
            .expect("dirty wip");
        }
        (ws, home)
    };

    // Subcase D2a: Zero-checkout `--prepare` freezes OID while worktree stays on `feature/x`,
    // redacted `push_target_id` contains zero `file://` URL, and clean `--resume` pushes exact OIDs.
    {
        let (ws, home) = build_d2_ws();
        let core_remote_before = bare_rev_parse(
            ws.bare_remote_path("core").expect("bare core"),
            "refs/heads/test",
        );

        let (p_code, p_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--from", "feature/x", "--to", "test", "--prepare"],
        );
        assert_eq!(p_code, 0, "prepare failed: {p_json}");
        assert_eq!(p_json["checkpoint"]["resumable"], true);
        let run_id = p_json["run_id"].as_str().expect("run_id").to_string();
        let approved_core_oid = find_repo(&p_json, "core")["new_target_oid"]
            .as_str()
            .expect("new_target_oid")
            .to_string();

        // Worktree still on `feature/x` with dirty file intact; bare remote STILL unpushed!
        assert_eq!(
            ws.repo("core")
                .expect("core")
                .current_branch()
                .expect("br")
                .as_deref(),
            Some("feature/x")
        );
        assert!(
            ws.repo("core")
                .expect("core")
                .path()
                .join("wip_uncommitted.rs")
                .exists()
        );
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("core").expect("bare core"),
                "refs/heads/test"
            ),
            core_remote_before
        );

        // Checkpoint file must store credential-free `v1:<hex>` push_target_id, not raw `file://` URLs.
        let cp_raw =
            fs::read_to_string(ws.root().join(".mogit/runs").join(format!("{run_id}.json")))
                .expect("read checkpoint");
        assert!(
            !cp_raw.contains("file://"),
            "checkpoint leaked raw URL: {cp_raw}"
        );

        let (r_code, r_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--resume", "--run-id", &run_id],
        );
        assert_eq!(r_code, 0, "resume failed: {r_json}");
        assert_eq!(r_json["checkpoint"]["resumable"], false);
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("core").expect("bare core"),
                "refs/heads/test"
            ),
            approved_core_oid
        );
    }

    // Subcase D2b: Local `test` branch modified/advanced after `--prepare` -> approval invalidated!
    {
        let (ws, home) = build_d2_ws();
        let core_remote_before = bare_rev_parse(
            ws.bare_remote_path("core").expect("bare core"),
            "refs/heads/test",
        );
        let (_, p_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--from", "feature/x", "--to", "test", "--prepare"],
        );
        let run_id = p_json["run_id"].as_str().expect("run_id");

        // Mutate local `refs/heads/test` on `core` to an unapproved commit via `commit-tree` + `update-ref`
        let core_dir = ws.repo("core").expect("core").path();
        let tree = run_git_raw(core_dir, home.path(), ["rev-parse", "test^{tree}"], None)
            .stdout_utf8()
            .trim()
            .to_string();
        let unapproved = run_git_raw(
            core_dir,
            home.path(),
            [
                "commit-tree",
                &tree,
                "-p",
                "test",
                "-m",
                "sneaky unapproved commit",
            ],
            None,
        )
        .stdout_utf8()
        .trim()
        .to_string();
        assert_eq!(
            run_git_raw(
                core_dir,
                home.path(),
                ["update-ref", "refs/heads/test", &unapproved],
                None
            )
            .exit_code,
            0
        );

        let (r_code, r_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--resume", "--run-id", run_id],
        );
        assert_ne!(
            r_code, 0,
            "mutated local target must block prepared resume: {r_json}"
        );
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("core").expect("bare core"),
                "refs/heads/test"
            ),
            core_remote_before,
            "unapproved OID must NEVER be pushed!"
        );
    }

    // Subcase D2c: Bare remote `origin/test` advances after `--prepare` -> approval invalidated,
    // blocks without silently rebasing and pushing a new unapproved OID!
    {
        let (ws, home) = build_d2_ws();
        let (_, p_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--from", "feature/x", "--to", "test", "--prepare"],
        );
        let run_id = p_json["run_id"].as_str().expect("run_id");

        let remote_new = ws
            .advance_remote_branch(
                "core",
                "test",
                "teammate.txt",
                "remote moved ahead\n",
                "teammate commit",
            )
            .expect("advance remote");
        let api_remote_before = bare_rev_parse(
            ws.bare_remote_path("api").expect("bare api"),
            "refs/heads/test",
        );

        let (r_code, r_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--resume", "--run-id", run_id],
        );
        assert_ne!(
            r_code, 0,
            "remote movement after `--prepare` must block resume without auto-rebase: {r_json}"
        );
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("core").expect("bare core"),
                "refs/heads/test"
            ),
            remote_new.as_str()
        );
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("api").expect("bare api"),
                "refs/heads/test"
            ),
            api_remote_before,
            "pre-push verification block on `core` must stop before pushing `api`!"
        );
    }
}

// ============================================================================
// §7 + §8 + §10 D3: Multi-step `--flow` (step 1 pushed, step 2 predicted
// conflict) & `deploy --dry-run` NEVER overwrites existing `latest.json`
// ============================================================================

#[test]
fn diff_d3_deploy_multistep_flow_partial_progress_and_dry_run_preserves_latest_checkpoint() {
    let home = init_isolated_home();
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");

    let cfg = r#"version = 5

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
restore = "original"
concurrency = 2

[[repos]]
name = "core"
path = "core"
tags = ["default"]
push_tier = 0

[[repos]]
name = "api"
path = "api"
tags = ["default"]
depends_on = ["core"]

[profiles.default]
include_tags = ["default"]

[flows.promote]
steps = [
  { from = "feature/x", to = "test" },
  { from = "test", to = "prod" },
]
"#;
    ws.write_config_v5(cfg).expect("write flow v5");

    for name in ["core", "api"] {
        let r = ws.repo(name).expect("repo");
        r.commit_file("shared.txt", "base line\n", "seed shared")
            .expect("seed");
        r.push("origin", "master").expect("push master");
        r.checkout_new_branch("test").expect("test");
        r.push_set_upstream("origin", "test").expect("push test");
        r.checkout_new_branch("prod").expect("prod");
        r.push_set_upstream("origin", "prod").expect("push prod");
        r.checkout("master").expect("master");
    }

    // `prod` in `api` gets a conflicting hotfix
    let api = ws.repo("api").expect("api");
    api.checkout("prod").expect("api prod");
    let api_prod_before = api
        .commit_file("shared.txt", "prod hotfix line\n", "hotfix(api): prod")
        .expect("prod hotfix");
    api.push("origin", "prod").expect("push api prod");
    api.checkout("master").expect("api master");

    let core_prod_before = ws
        .repo("core")
        .expect("core")
        .rev_parse("prod")
        .expect("core prod");

    // `feature/x` edits `shared.txt` in `api` (clean against `test`, conflicts against `prod`!) and `core.txt` in `core`
    let core = ws.repo("core").expect("core");
    core.checkout_new_branch("feature/x").expect("core feat");
    core.commit_file("core.txt", "core feat\n", "feat(core)")
        .expect("core commit");
    core.push_set_upstream("origin", "feature/x")
        .expect("push core feat");

    api.checkout_new_branch("feature/x").expect("api feat");
    api.commit_file("shared.txt", "feature/x line\n", "feat(api)")
        .expect("api commit");
    api.push_set_upstream("origin", "feature/x")
        .expect("push api feat");

    // 1. Run `deploy --flow promote`: step 1 (`feature/x -> test`) merges & pushes, step 2 (`test -> prod`) halts exit 2!
    let (f_code, f_json) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--flow", "promote"],
    );
    assert_eq!(f_code, 2, "expected step 2 conflict exit 2: {f_json}");
    // Step 1 WAS pushed to bare remotes on `test`!
    for name in ["core", "api"] {
        let local_test = ws
            .repo(name)
            .expect("repo")
            .rev_parse("test")
            .expect("test");
        assert_eq!(
            bare_rev_parse(ws.bare_remote_path(name).expect("bare"), "refs/heads/test"),
            local_test.as_str(),
            "step 1 `test` must remain pushed in `{name}`"
        );
    }
    // Step 2 (`prod`) had zero mutations!
    assert_eq!(core.rev_parse("prod").expect("core prod"), core_prod_before);
    assert_eq!(api.rev_parse("prod").expect("api prod"), api_prod_before);

    // 2. Step 1 already wrote `.mogit/runs/latest.json` (`resumable == false` or predicted conflict record).
    //    Verify `deploy --dry-run` predicting a conflict (exit 2) NEVER overwrites `.mogit/runs/latest.json`
    //    or writes any new `.mogit/runs/*.json` file!
    let snap_before_dry = MogitDirSnapshot::capture(ws.root());
    assert!(snap_before_dry.latest_bytes.is_some());

    let (dry_code, dry_json) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--from", "test", "--to", "prod", "--dry-run"],
    );
    assert_eq!(dry_code, 2, "expected dry-run conflict exit 2: {dry_json}");
    assert_eq!(dry_json["status"], "planned");
    let snap_after_dry = MogitDirSnapshot::capture(ws.root());
    assert_eq!(
        snap_before_dry.latest_bytes, snap_after_dry.latest_bytes,
        "`deploy --dry-run` must NEVER overwrite existing `.mogit/runs/latest.json`!"
    );
    assert_eq!(
        snap_before_dry.runs_files, snap_after_dry.runs_files,
        "`deploy --dry-run` must NEVER write `.mogit/runs/*.json`!"
    );

    // Also verify that when an active resumable run exists (`--materialize-conflicts`),
    // `deploy --dry-run` still never overwrites `.mogit/runs/latest.json`!
    let (m_code, _) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &[
            "deploy",
            "--from",
            "test",
            "--to",
            "prod",
            "--materialize-conflicts",
        ],
    );
    assert_eq!(m_code, 2);
    let snap_paused_before = MogitDirSnapshot::capture(ws.root());
    assert!(snap_paused_before.latest_bytes.is_some());
    let _ = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--from", "test", "--to", "prod", "--dry-run"],
    );
    let snap_paused_after = MogitDirSnapshot::capture(ws.root());
    assert_eq!(
        snap_paused_before.latest_bytes, snap_paused_after.latest_bytes,
        "`deploy --dry-run` during paused run must NEVER overwrite `.mogit/runs/latest.json`!"
    );
}

// ============================================================================
// §7 + §10 D4: `deploy --prepare` + materialized conflict two-step resume
// barrier (1st resume stops at prepare even with `-y --json`, 2nd resume pushes)
// ============================================================================

#[test]
fn diff_d4_deploy_prepare_conflict_two_step_resume_barrier() {
    let home = init_isolated_home();
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api"])
        .build()
        .expect("build ws");
    ws.write_default_config_v5("master", &["master", "test"])
        .expect("write v5");

    // `core` clean, `api` has conflict between `feature/x` and `test`
    let core = ws.repo("core").expect("core");
    core.checkout_new_branch("test").expect("core test");
    core.push_set_upstream("origin", "test")
        .expect("push core test");
    core.checkout("master").expect("core master");
    core.checkout_new_branch("feature/x").expect("core feat");
    core.commit_file("core.rs", "pub fn ok() {}\n", "feat(core)")
        .expect("commit core");
    core.push_set_upstream("origin", "feature/x")
        .expect("push core feat");

    ws.create_conflict_pair("api", "master", "feature/x", "test", "src/conflict.rs")
        .expect("conflict pair");
    let api = ws.repo("api").expect("api");
    api.push_set_upstream("origin", "test")
        .expect("push api test");
    api.push_set_upstream("origin", "feature/x")
        .expect("push api feat");
    api.checkout("feature/x").expect("api on feature/x");

    let core_remote_before = bare_rev_parse(
        ws.bare_remote_path("core").expect("bare core"),
        "refs/heads/test",
    );
    let api_remote_before = bare_rev_parse(
        ws.bare_remote_path("api").expect("bare api"),
        "refs/heads/test",
    );

    // 1. `deploy --prepare --materialize-conflicts` -> pauses on `api` conflict (exit 2)
    let (c1, j1) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &[
            "deploy",
            "--from",
            "feature/x",
            "--to",
            "test",
            "--prepare",
            "--materialize-conflicts",
        ],
    );
    assert_eq!(c1, 2);
    let run_id = j1["run_id"].as_str().expect("run_id").to_string();

    // 2. Resolve conflict in `api` and stage using `mogit --repos api add` (verifying passthrough works while run is paused!)
    api.write_file("src/conflict.rs", "line 1: resolved\nline 2: shared\n")
        .expect("resolve");
    let (add_code, _) = run_mogit_json(
        ws.root(),
        home.path(),
        &["--repos", "api"],
        &["add", "--", "src/conflict.rs"],
    );
    assert_eq!(add_code, 0);

    // 3. FIRST `deploy --resume` (even with `-y` and `--json`!) MUST stop at the `--prepare` barrier without pushing!
    let (c2, j2) = run_mogit_json(
        ws.root(),
        home.path(),
        &["-y"],
        &["deploy", "--resume", "--run-id", &run_id],
    );
    assert_eq!(
        c2, 0,
        "1st resume should finish prepare locally with exit 0: {j2}"
    );
    assert_eq!(
        j2["checkpoint"]["resumable"], true,
        "1st resume after conflict MUST remain resumable awaiting external check: {j2}"
    );
    assert_eq!(
        api.current_branch().expect("api br").as_deref(),
        Some("feature/x"),
        "`api` worktree must be restored to `feature/x` at prepare barrier"
    );
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("core").expect("bare"),
            "refs/heads/test"
        ),
        core_remote_before,
        "1st resume MUST NOT bypass external check and push `core`!"
    );
    assert_eq!(
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/test"),
        api_remote_before,
        "1st resume MUST NOT bypass external check and push `api`!"
    );

    // 4. SECOND `deploy --resume` -> external check approved, pushes exact frozen OIDs!
    let (c3, j3) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--resume", "--run-id", &run_id],
    );
    assert_eq!(c3, 0, "2nd resume should push prepared OIDs: {j3}");
    assert_eq!(j3["checkpoint"]["resumable"], false);
    assert_ne!(
        bare_rev_parse(
            ws.bare_remote_path("core").expect("bare"),
            "refs/heads/test"
        ),
        core_remote_before
    );
    assert_ne!(
        bare_rev_parse(ws.bare_remote_path("api").expect("bare"), "refs/heads/test"),
        api_remote_before
    );
}

// ============================================================================
// §7 + §8 + §10 D5: Tiered `push_tier` failure isolation (tier 0 pushed,
// tier 1 rebase conflict, tier 2 held) & `deploy --abort` protecting tier 0
// ============================================================================

#[test]
fn diff_d5_deploy_tier_failure_isolation_and_abort_protects_published_tiers() {
    let home = init_isolated_home();
    let ws = MockWorkspace::builder()
        .with_repos(["t0", "t1", "t2"])
        .build()
        .expect("build ws");

    let cfg = r#"version = 5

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
restore = "original"
concurrency = 2

[[repos]]
name = "t0"
path = "t0"
tags = ["default"]
push_tier = 0

[[repos]]
name = "t1"
path = "t1"
tags = ["default"]
depends_on = ["t0"]

[[repos]]
name = "t2"
path = "t2"
tags = ["default"]
depends_on = ["t1"]

[profiles.default]
include_tags = ["default"]
"#;
    ws.write_config_v5(cfg).expect("write v5");

    for name in ["t0", "t1", "t2"] {
        let r = ws.repo(name).expect("repo");
        r.checkout_new_branch("prod").expect("prod");
        r.push_set_upstream("origin", "prod").expect("push prod");
        r.checkout("master").expect("master");
        r.commit_file("README.md", &format!("# {name}\nfeature change\n"), "feat")
            .expect("commit");
        r.push("origin", "master").expect("push master");
        r.checkout_new_branch("feature").expect("feature");
    }

    let t1_prod_before = ws
        .repo("t1")
        .expect("t1")
        .rev_parse("prod")
        .expect("t1 prod");
    let t2_prod_before = ws
        .repo("t2")
        .expect("t2")
        .rev_parse("prod")
        .expect("t2 prod");
    let t2_remote_before = bare_rev_parse(
        ws.bare_remote_path("t2").expect("bare t2"),
        "refs/heads/prod",
    );

    // Advance `t1` bare remote `prod` with a conflicting README edit (unfetched!)
    ws.advance_remote_branch(
        "t1",
        "prod",
        "README.md",
        "# t1\nconflicting remote prod edit\n",
        "remote prod conflict",
    )
    .expect("advance t1 remote");

    // 1. `deploy --no-fetch`: `t0` (tier 0) pushes, `t1` (tier 1) hits rebase conflict (exit 2), `t2` (tier 2) is NEVER pushed!
    let (d_code, d_json) = run_mogit_json(
        ws.root(),
        home.path(),
        &[],
        &["deploy", "--from", "master", "--to", "prod", "--no-fetch"],
    );
    assert_eq!(d_code, 2, "expected tier 1 conflict exit 2: {d_json}");
    assert_eq!(find_repo(&d_json, "t0")["push_status"], "pushed");
    assert_eq!(find_repo(&d_json, "t1")["action"], "paused_conflict");
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("t2").expect("bare t2"),
            "refs/heads/prod"
        ),
        t2_remote_before,
        "tier 2 `t2` must NOT be pushed when tier 1 `t1` fails!"
    );
    let t0_pushed_oid = ws
        .repo("t0")
        .expect("t0")
        .rev_parse("prod")
        .expect("t0 oid");

    // 2. `deploy --abort`: protects already-published `t0`, aborts & rolls back unpushed `t1` and `t2`!
    let (a_code, a_json) = run_mogit_json(ws.root(), home.path(), &[], &["deploy", "--abort"]);
    assert_eq!(a_code, 0, "abort failed: {a_json}");
    assert_eq!(a_json["status"], "aborted");
    assert_eq!(
        find_repo(&a_json, "t0")["action"],
        "aborted_skipped_already_pushed"
    );
    assert_eq!(
        ws.repo("t0").expect("t0").rev_parse("prod").expect("oid"),
        t0_pushed_oid
    );
    assert_eq!(
        bare_rev_parse(
            ws.bare_remote_path("t0").expect("bare t0"),
            "refs/heads/prod"
        ),
        t0_pushed_oid.as_str()
    );

    for (name, before_oid) in [("t1", t1_prod_before), ("t2", t2_prod_before)] {
        assert_eq!(find_repo(&a_json, name)["action"], "aborted");
        let r = ws.repo(name).expect("repo");
        assert_eq!(r.rev_parse("prod").expect("oid"), before_oid);
        assert_eq!(r.current_branch().expect("br").as_deref(), Some("feature"));
        assert_eq!(
            r.open_git_repo()
                .expect("open")
                .status()
                .expect("st")
                .in_progress,
            None
        );
    }
}

// ============================================================================
// §8 + §10 D6: Legacy `"merge"` / `"push"` / `"deploy"` checkpoint recovery
// via `deploy --resume` / `deploy --abort` AND workspace copy path relocation!
// ============================================================================

#[test]
fn diff_d6_legacy_merge_push_deploy_checkpoints_and_workspace_copy_relocation() {
    let home = init_isolated_home();

    // Subcase D6a: Legacy `"merge"` checkpoint (with `push_intent = false`) + workspace directory copy!
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master", "test"])
            .expect("write v5");

        ws.create_conflict_pair("alpha", "master", "feature/x", "test", "c.txt")
            .expect("conflict pair");
        let alpha = ws.repo("alpha").expect("alpha");
        alpha
            .push_set_upstream("origin", "test")
            .expect("push test");
        alpha
            .push_set_upstream("origin", "feature/x")
            .expect("push feat");
        alpha.checkout("feature/x").expect("on feat");

        // Create a local-only materialized conflict checkpoint, then rewrite `command` to legacy `"merge"`!
        let (c1, j1) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &[
                "deploy",
                "--from",
                "feature/x",
                "--to",
                "test",
                "--local-only",
                "--materialize-conflicts",
            ],
        );
        assert_eq!(c1, 2);
        let run_id = j1["run_id"].as_str().expect("run_id");
        let mut cp = mogit_core::load_checkpoint(ws.root(), Some(run_id)).expect("load cp");
        cp.command = "merge".to_string();
        cp.local_only = false; // legacy `"merge"` had `local_only` absent (`false`) and `push_intent = false`
        cp.push_intent = false;
        mogit_core::save_checkpoint(ws.root(), &cp).expect("save legacy merge cp");

        // Copy the entire workspace directory to an independent temp location!
        let copied_holder = TempDir::new().expect("copied holder");
        let copied_ws_root = copied_holder.path().join("copied_workspace");
        copy_dir_recursive(ws.root(), &copied_ws_root);

        let orig_alpha_head_before = alpha.head_oid().expect("orig head");
        let bare_before = bare_rev_parse(
            ws.bare_remote_path("alpha").expect("bare"),
            "refs/heads/test",
        );

        // Resolve conflict ONLY inside `copied_ws_root/alpha` and run `mogit -C copied_ws_root deploy --resume`!
        fs::write(copied_ws_root.join("alpha/c.txt"), "resolved in copy\n").expect("resolve copy");
        assert_eq!(
            run_git_raw(
                &copied_ws_root.join("alpha"),
                home.path(),
                ["add", "c.txt"],
                None
            )
            .exit_code,
            0
        );

        let (r_code, r_json) = run_mogit_json(
            &copied_ws_root,
            home.path(),
            &[],
            &["deploy", "--resume", "--run-id", run_id],
        );
        assert_eq!(
            r_code, 0,
            "legacy merge resume in copied workspace failed: {r_json}"
        );
        // Legacy `"merge"` (`push_intent = false`) completes locally without pushing!
        assert_eq!(
            bare_rev_parse(
                ws.bare_remote_path("alpha").expect("bare"),
                "refs/heads/test"
            ),
            bare_before
        );

        // Original workspace MUST remain 100% untouched (still in `MERGE_HEAD` conflict state)!
        assert_eq!(
            alpha.head_oid().expect("orig head after"),
            orig_alpha_head_before
        );
        assert_eq!(
            alpha
                .open_git_repo()
                .expect("open")
                .status()
                .expect("st")
                .in_progress,
            Some(InProgressOp::Merging),
            "resuming copied workspace must NEVER touch original workspace!"
        );
    }

    // Subcase D6b: Legacy `"push"` checkpoint recovery via `mogit deploy --abort`
    {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha"])
            .build()
            .expect("build ws");
        ws.write_default_config_v5("master", &["master"])
            .expect("write v5");

        let alpha = ws.repo("alpha").expect("alpha");
        let local_oid = alpha
            .commit_file("README.md", "# alpha\nlocal work\n", "local work")
            .expect("commit local");

        ws.advance_remote_branch(
            "alpha",
            "master",
            "README.md",
            "# alpha\nremote conflicting edit\n",
            "remote edit",
        )
        .expect("advance remote");

        // Materialize rebase conflict and write a genuine pre-Stage-3 legacy `"push"` checkpoint JSON
        // (omitting `local_only`, `prepare_mode`, `awaiting_external_check`), then recover via `mogit deploy --abort`!
        let git_alpha = alpha.open_git_repo().expect("open alpha");
        git_alpha
            .fetch_remote("origin", true)
            .expect("fetch origin");
        let onto_oid = git_alpha
            .resolve_commit("refs/remotes/origin/master")
            .expect("onto oid");
        let _ = git_alpha.rebase("refs/remotes/origin/master", true);
        let legacy_run_id = "20261201-120000-0001";
        let legacy_repo_cp = serde_json::json!({
            "name": "alpha",
            "path": alpha.path(),
            "rel_path": "alpha",
            "remote": "origin",
            "push_tier": 0,
            "target_branch": "master",
            "source_ref": null,
            "initial_branch": "master",
            "initial_oid": local_oid.to_string(),
            "initial_dirty": false,
            "prev_target_oid": local_oid.to_string(),
            "new_target_oid": local_oid.to_string(),
            "confirmed_push_oid": local_oid.to_string(),
            "merge_mode": null,
            "planned_action": "merge_no_worktree",
            "state": "paused_conflict",
            "execution_stage": "in_progress",
            "switched_worktree": false,
            "push_status": "failed",
            "rebased_on_push_retry": false,
            "paused_in_rebase": true,
            "rebase_onto_oid": onto_oid.to_string(),
            "merge_parents_count": 1,
            "diff_stat": null,
            "conflict_files": ["README.md"],
            "original_conflict_files": ["README.md"],
            "skip_reason": null,
            "issues": []
        });
        let legacy_cp = serde_json::json!({
            "run_id": legacy_run_id,
            "command": "push",
            "created_at_epoch_secs": 1_700_000_000u64,
            "workspace_root": ws.root(),
            "status": "paused_for_intervention",
            "resumable": true,
            "zero_mutation": false,
            "source": "",
            "target": "master",
            "push_intent": true,
            "push_confirmed": true,
            "set_upstream": false,
            "no_fetch": false,
            "restore_policy": "original",
            "merge_strategy": "no_ff",
            "no_worktree_merge": true,
            "rejected_push": "rebase_merges_once",
            "push_noop": "only_if_ahead",
            "tier_delay_secs": 0,
            "concurrency": 2,
            "repos": [legacy_repo_cp]
        });
        let runs_dir = ws.root().join(".mogit/runs");
        fs::create_dir_all(&runs_dir).expect("mkdir runs");
        let raw_cp = serde_json::to_vec_pretty(&legacy_cp).expect("ser");
        fs::write(runs_dir.join(format!("{legacy_run_id}.json")), &raw_cp).expect("write run cp");
        fs::write(runs_dir.join("latest.json"), &raw_cp).expect("write latest cp");

        let (a_code, a_json) = run_mogit_json(
            ws.root(),
            home.path(),
            &[],
            &["deploy", "--abort", "--run-id", legacy_run_id],
        );
        assert_eq!(a_code, 0, "legacy push abort failed: {a_json}");
        assert_eq!(alpha.rev_parse("master").expect("master after"), local_oid);
        assert_eq!(
            alpha
                .open_git_repo()
                .expect("open")
                .status()
                .expect("st")
                .in_progress,
            None
        );
    }
}
