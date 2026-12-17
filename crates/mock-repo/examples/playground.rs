use mock_repo::{MockRepoError, MockWorkspace};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

fn main() -> Result<(), MockRepoError> {
    let base_dir = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/mogit-playground"));

    validate_target_dir(&base_dir)?;
    reset_dir(&base_dir)?;

    let ws = build_unified_playground(&base_dir)?;

    println!("=== mogit 试用工作区已就绪 ===");
    println!("工作区路径: {}", ws.root().display());
    println!("本地远端库: {}", ws.remotes_dir().display());
    println!("包含仓库  : core (tier 0) -> api (tier 1) -> gateway (tier 2), admin (tier 1)");
    println!();
    println!("随时一键重置:");
    println!("  cargo run -p mock-repo --example playground");

    Ok(())
}

const PLAYGROUND_MARKER: &str = ".mogit-playground";
const PLAYGROUND_MARKER_V1: &str = "mogit-playground-v1\n";
const PLAYGROUND_MARKER_LEGACY: &str = "mogit playground workspace\n";

fn has_valid_playground_marker(path: &Path) -> Result<bool, MockRepoError> {
    let marker = path.join(PLAYGROUND_MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.file_type().is_file() => {
            let content = fs::read_to_string(&marker)?;
            Ok(content == PLAYGROUND_MARKER_V1 || content == PLAYGROUND_MARKER_LEGACY)
        }
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn validate_target_dir(path: &Path) -> Result<(), MockRepoError> {
    if path == Path::new("/") || path.as_os_str().is_empty() {
        return Err(MockRepoError::InvalidFixture(
            "refusing to use `/` or empty path as playground root".to_string(),
        ));
    }
    if let Ok(cwd) = env::current_dir()
        && let (Ok(c_cwd), Ok(c_path)) = (fs::canonicalize(&cwd), fs::canonicalize(path))
        && (c_cwd == c_path || c_cwd.starts_with(&c_path))
    {
        return Err(MockRepoError::InvalidFixture(
            "refusing to use current repository directory or its ancestor as playground root"
                .to_string(),
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(MockRepoError::InvalidFixture(format!(
                "refusing to reset `{}`: target path is not a real directory",
                path.display()
            )));
        }
        Ok(_) => {
            let mut entries = Vec::new();
            for entry in fs::read_dir(path)? {
                entries.push(entry?);
            }
            if entries.is_empty() {
                return Ok(());
            }
            if !has_valid_playground_marker(path)? {
                return Err(MockRepoError::InvalidFixture(format!(
                    "refusing to reset non-empty directory `{}` without a valid `{PLAYGROUND_MARKER}` ownership marker",
                    path.display()
                )));
            }
            for entry in entries {
                let name = entry.file_name();
                let ft = entry.file_type()?;
                if name == OsStr::new(PLAYGROUND_MARKER) {
                    if !ft.is_file() {
                        return Err(MockRepoError::InvalidFixture(format!(
                            "refusing to reset `{}`: `{PLAYGROUND_MARKER}` is not a regular file",
                            path.display()
                        )));
                    }
                } else if name == OsStr::new("workspace") || name == OsStr::new("remotes") {
                    if !ft.is_dir() {
                        return Err(MockRepoError::InvalidFixture(format!(
                            "refusing to reset `{}`: `{}` is not a real directory",
                            path.display(),
                            name.to_string_lossy()
                        )));
                    }
                } else {
                    return Err(MockRepoError::InvalidFixture(format!(
                        "refusing to reset `{}`: directory contains unrelated entry `{}`; use an empty directory or dedicated playground path",
                        path.display(),
                        name.to_string_lossy()
                    )));
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn remove_playground_subdir(path: &Path) -> Result<(), MockRepoError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)?;
                Ok(())
            } else {
                Err(MockRepoError::InvalidFixture(format!(
                    "refusing to remove non-directory `{}`",
                    path.display()
                )))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn reset_dir(path: &Path) -> Result<(), MockRepoError> {
    if path.exists() {
        remove_playground_subdir(&path.join("workspace"))?;
        remove_playground_subdir(&path.join("remotes"))?;
    }
    fs::create_dir_all(path)?;
    fs::write(path.join(PLAYGROUND_MARKER), PLAYGROUND_MARKER_V1)?;
    Ok(())
}

fn build_unified_playground(dir: &Path) -> Result<MockWorkspace, MockRepoError> {
    let ws = MockWorkspace::builder()
        .with_repos(["core", "api", "gateway", "admin"])
        .build_at(dir)?;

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
concurrency = 4

[[repos]]
name = "core"
path = "core"
tags = ["default"]
push_tier = 0
depends_on = []

[[repos]]
name = "api"
path = "api"
tags = ["default"]
depends_on = ["core"]

[[repos]]
name = "admin"
path = "admin"
tags = ["default"]
push_tier = 1
depends_on = []

[[repos]]
name = "gateway"
path = "gateway"
tags = ["default"]
depends_on = ["api"]

[profiles.default]
include_tags = ["default"]

[flows.test]
steps = [
  { from = "feature/auth", to = "test" },
]

[flows.prod]
steps = [
  { from = "master", to = "prod" },
]

[state]
used_branches = ["feature/auth", "feature/conflict-demo"]
last_source = "feature/auth"
last_target = "test"
last_profile = "default"
"#,
    )?;

    for name in ["core", "api", "gateway", "admin"] {
        let repo = ws.repo(name)?;
        repo.create_branch("test")?;
        repo.push_set_upstream("origin", "test")?;
        repo.create_branch("prod")?;
        repo.push_set_upstream("origin", "prod")?;
    }

    // 1. core (tier 0):
    //    - prod & test start at init; master advances 2 commits; feature/auth branches off master (+1)
    //    - bare remote `origin/test` advances 1 commit ahead (UNFETCHED) -> great for `mogit fetch` + diamond merge
    //    - HEAD stays on `feature/auth` with an uncommitted dirty file `wip_draft.rs`
    let core = ws.repo("core")?;
    core.commit_file(
        "src/jwt.rs",
        "pub struct Claims { pub sub: String }\n",
        "feat(core): add jwt claims",
    )?;
    core.commit_file(
        "src/verify.rs",
        "pub fn verify(token: &str) -> bool { !token.is_empty() }\n",
        "feat(core): add token verifier",
    )?;
    core.push("origin", "master")?;
    core.checkout_new_branch("feature/auth")?;
    core.commit_file(
        "src/oauth2.rs",
        "pub fn oauth2_login() -> &'static str { \"ok\" }\n",
        "feat(core): add oauth2 login",
    )?;
    core.push_set_upstream("origin", "feature/auth")?;
    core.checkout("master")?;
    core.checkout_new_branch("feature/conflict-demo")?;
    core.commit_file(
        "src/rate_limit.rs",
        "pub fn allow_request() -> bool { true }\n",
        "feat(core): add rate limiter",
    )?;
    core.push_set_upstream("origin", "feature/conflict-demo")?;
    core.checkout("feature/auth")?;
    ws.advance_remote_branch(
        "core",
        "test",
        "conf/staging.toml",
        "env = \"staging\"\n",
        "chore(core): teammate update staging config",
    )?;
    core.write_file("wip_draft.rs", "// uncommitted draft in core\n")?;

    // 2. api (tier 1, depends_on core):
    //    - master advances 1 commit; feature/auth edits src/login.rs (clean vs remote test!)
    //    - feature/conflict-demo edits README.md line 1 (conflicts with teammate's remote test commit!)
    //    - bare remote `origin/test` advances 1 commit editing README.md (UNFETCHED)
    //    - HEAD stays on `feature/auth` (clean worktree)
    let api = ws.repo("api")?;
    api.commit_file(
        "src/router.rs",
        "pub fn mount_v2() {}\n",
        "feat(api): add v2 router",
    )?;
    api.push("origin", "master")?;
    api.checkout_new_branch("feature/auth")?;
    api.commit_file(
        "src/login.rs",
        "pub fn handle_login() -> u16 { 200 }\n",
        "feat(api): wire login endpoint",
    )?;
    api.push_set_upstream("origin", "feature/auth")?;
    api.checkout("master")?;
    api.checkout_new_branch("feature/conflict-demo")?;
    api.commit_file(
        "README.md",
        "# api (conflict-demo)\nlocal branch edit\n",
        "feat(api): conflict demo edit on README",
    )?;
    api.push_set_upstream("origin", "feature/conflict-demo")?;
    api.checkout("feature/auth")?;
    ws.advance_remote_branch(
        "api",
        "test",
        "README.md",
        "# api (staging hotfix)\nteammate edit\n",
        "fix(api): teammate staging readme",
    )?;

    // 3. gateway (tier 2, depends_on api):
    //    - master advances 1 commit; feature/auth branches off master (+1)
    //    - HEAD is checked out directly on `test` (clean) -> triggers automatic worktree merge fallback
    let gateway = ws.repo("gateway")?;
    gateway.commit_file(
        "src/middleware.rs",
        "pub fn check_auth() -> bool { true }\n",
        "feat(gateway): add auth middleware",
    )?;
    gateway.push("origin", "master")?;
    gateway.checkout_new_branch("feature/auth")?;
    gateway.commit_file(
        "src/callback.rs",
        "pub fn oauth_callback() {}\n",
        "feat(gateway): expose /oauth callback",
    )?;
    gateway.push_set_upstream("origin", "feature/auth")?;
    gateway.checkout("master")?;
    gateway.checkout_new_branch("feature/conflict-demo")?;
    gateway.commit_file(
        "src/throttle.rs",
        "pub fn throttle_ip() {}\n",
        "feat(gateway): add IP throttle",
    )?;
    gateway.push_set_upstream("origin", "feature/conflict-demo")?;
    gateway.checkout("test")?;

    // 4. admin (tier 1):
    //    - master == test == prod at init; does NOT have `feature/auth`
    //    - demonstrates `Skipped(missing source branch)` on `feature/auth -> test`
    //      and `Skipped(already merged)` on `master -> prod`
    let admin = ws.repo("admin")?;
    admin.checkout("master")?;

    Ok(ws)
}
