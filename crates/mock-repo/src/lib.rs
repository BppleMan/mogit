use mogit_git::{
    DEFAULT_LOCAL_TIMEOUT, ExecutionMode, GitError, GitInvocation, GitOutput, GitRepo, GitRunner,
    Oid, ProcessGitRunner,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[derive(Debug, thiserror::Error)]
pub enum MockRepoError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("invalid mock-repo fixture: {0}")]
    InvalidFixture(String),
}

pub struct TempWorkspace {
    dir: TempDir,
}

impl TempWorkspace {
    pub fn new() -> Result<Self, MockRepoError> {
        let dir = TempDir::new()?;
        Ok(Self { dir })
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }
}

/// A real Git repository on disk managed for automated integration tests.
#[derive(Debug, Clone)]
pub struct MockRepo {
    path: PathBuf,
}

impl MockRepo {
    /// Initializes a new non-bare Git repository with deterministic test identity
    /// and GPG signing disabled.
    pub fn init(path: impl Into<PathBuf>, initial_branch: &str) -> Result<Self, MockRepoError> {
        let path = path.into();
        fs::create_dir_all(&path)?;
        let canonical = fs::canonicalize(&path)?;
        let repo = Self { path: canonical };
        repo.run_git(&["init", "-b", initial_branch])?;
        repo.configure_test_identity()?;
        Ok(repo)
    }

    /// Initializes a new bare Git repository suitable as a local `file://` remote.
    pub fn init_bare(
        path: impl Into<PathBuf>,
        initial_branch: &str,
    ) -> Result<PathBuf, MockRepoError> {
        let path = path.into();
        fs::create_dir_all(&path)?;
        let canonical = fs::canonicalize(&path)?;
        run_git_in(&canonical, &["init", "--bare", "-b", initial_branch])?;
        Ok(canonical)
    }

    /// Wraps an existing repository directory (e.g., a linked worktree).
    pub fn from_existing(path: impl AsRef<Path>) -> Result<Self, MockRepoError> {
        let canonical = fs::canonicalize(path)?;
        Ok(Self { path: canonical })
    }

    /// Formats an absolute path as a `file://` Git remote URL.
    pub fn file_url(path: &Path) -> Result<String, MockRepoError> {
        let canonical = fs::canonicalize(path)?;
        Ok(format!("file://{}", canonical.display()))
    }

    fn configure_test_identity(&self) -> Result<(), MockRepoError> {
        let config_path = self.path.join(".git").join("config");
        if config_path.is_file() {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().append(true).open(&config_path)?;
            file.write_all(
                b"\n[user]\n\tname = mogit-test\n\temail = mogit-test@example.com\n\
                  [commit]\n\tgpgsign = false\n\
                  [tag]\n\tgpgsign = false\n\
                  [core]\n\tautocrlf = false\n",
            )?;
            return Ok(());
        }
        self.run_git(&["config", "user.name", "mogit-test"])?;
        self.run_git(&["config", "user.email", "mogit-test@example.com"])?;
        self.run_git(&["config", "commit.gpgsign", "false"])?;
        self.run_git(&["config", "tag.gpgsign", "false"])?;
        self.run_git(&["config", "core.autocrlf", "false"])?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn open_git_repo(&self) -> Result<GitRepo<ProcessGitRunner>, MockRepoError> {
        Ok(GitRepo::open(&self.path, ProcessGitRunner)?)
    }

    pub fn run_git(&self, args: &[&str]) -> Result<GitOutput, MockRepoError> {
        run_git_in(&self.path, args)
    }

    pub fn write_file(
        &self,
        rel_path: impl AsRef<Path>,
        content: &str,
    ) -> Result<(), MockRepoError> {
        self.write_bytes(rel_path, content.as_bytes())
    }

    pub fn write_bytes(
        &self,
        rel_path: impl AsRef<Path>,
        content: &[u8],
    ) -> Result<(), MockRepoError> {
        let full = self.path.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, content)?;
        Ok(())
    }

    pub fn remove_file(&self, rel_path: impl AsRef<Path>) -> Result<(), MockRepoError> {
        let full = self.path.join(rel_path);
        if full.exists() {
            fs::remove_file(full)?;
        }
        Ok(())
    }

    pub fn rename_file(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
    ) -> Result<(), MockRepoError> {
        let src = self.path.join(from);
        let dst = self.path.join(to);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(src, dst)?;
        Ok(())
    }

    pub fn stage_all(&self) -> Result<(), MockRepoError> {
        self.run_git(&["add", "-A"])?;
        Ok(())
    }

    pub fn stage(&self, paths: &[&str]) -> Result<(), MockRepoError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args = vec!["add", "--"];
        args.extend_from_slice(paths);
        self.run_git(&args)?;
        Ok(())
    }

    pub fn commit(&self, message: &str) -> Result<Oid, MockRepoError> {
        self.run_git(&["commit", "-m", message])?;
        self.head_oid()
    }

    pub fn commit_file(
        &self,
        rel_path: impl AsRef<Path>,
        content: &str,
        message: &str,
    ) -> Result<Oid, MockRepoError> {
        self.write_file(rel_path, content)?;
        self.stage_all()?;
        self.commit(message)
    }

    pub fn commit_bytes(
        &self,
        rel_path: impl AsRef<Path>,
        content: &[u8],
        message: &str,
    ) -> Result<Oid, MockRepoError> {
        self.write_bytes(rel_path, content)?;
        self.stage_all()?;
        self.commit(message)
    }

    pub fn create_branch(&self, name: &str) -> Result<(), MockRepoError> {
        self.run_git(&["branch", name])?;
        Ok(())
    }

    pub fn checkout(&self, branch: &str) -> Result<(), MockRepoError> {
        self.run_git(&["switch", branch])?;
        Ok(())
    }

    pub fn checkout_new_branch(&self, name: &str) -> Result<(), MockRepoError> {
        self.run_git(&["switch", "-c", name])?;
        Ok(())
    }

    pub fn create_orphan_branch(
        &self,
        name: &str,
        file: &str,
        content: &str,
        message: &str,
    ) -> Result<Oid, MockRepoError> {
        self.run_git(&["switch", "--orphan", name])?;
        self.write_file(file, content)?;
        self.stage_all()?;
        self.commit(message)
    }

    pub fn merge_no_ff(&self, source: &str, message: &str) -> Result<Oid, MockRepoError> {
        self.run_git(&["merge", "--no-ff", "-m", message, source])?;
        self.head_oid()
    }

    pub fn cherry_pick(&self, oid: &Oid) -> Result<Oid, MockRepoError> {
        self.run_git(&["cherry-pick", oid.as_str()])?;
        self.head_oid()
    }

    pub fn add_remote(&self, name: &str, url: &str) -> Result<(), MockRepoError> {
        self.run_git(&["remote", "add", name, url])?;
        Ok(())
    }

    pub fn push(&self, remote: &str, branch: &str) -> Result<(), MockRepoError> {
        self.run_git(&["push", remote, branch])?;
        Ok(())
    }

    pub fn push_set_upstream(&self, remote: &str, branch: &str) -> Result<(), MockRepoError> {
        self.run_git(&["push", "-u", remote, branch])?;
        Ok(())
    }

    /// Creates a linked Git worktree (`git worktree add`) whose `.git` is a file pointing
    /// back into the primary repository's `worktrees/` directory.
    pub fn add_worktree(
        &self,
        worktree_path: impl AsRef<Path>,
        branch: &str,
        create_branch: bool,
    ) -> Result<MockRepo, MockRepoError> {
        let wt_path = worktree_path.as_ref();
        if let Some(parent) = wt_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let wt_str = wt_path.to_str().ok_or_else(|| {
            MockRepoError::InvalidFixture(format!("non-utf8 worktree path: {}", wt_path.display()))
        })?;
        if create_branch {
            self.run_git(&["worktree", "add", "-b", branch, wt_str])?;
        } else {
            self.run_git(&["worktree", "add", wt_str, branch])?;
        }
        MockRepo::from_existing(wt_path)
    }

    pub fn head_oid(&self) -> Result<Oid, MockRepoError> {
        self.rev_parse("HEAD")
    }

    pub fn rev_parse(&self, reference: &str) -> Result<Oid, MockRepoError> {
        let out = self.run_git(&["rev-parse", "--verify", reference])?;
        Ok(Oid::parse(out.stdout.trim())?)
    }

    pub fn current_branch(&self) -> Result<Option<String>, MockRepoError> {
        let git_repo = self.open_git_repo()?;
        Ok(git_repo.symbolic_head_branch()?)
    }
}

/// Builder for multi-repo test workspaces backed by real local Git repositories and bare remotes.
#[derive(Debug, Clone)]
pub struct MockWorkspaceBuilder {
    repo_names: Vec<String>,
    default_branch: String,
    remote_name: String,
    with_bare_remotes: bool,
}

impl Default for MockWorkspaceBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MockWorkspaceBuilder {
    pub fn new() -> Self {
        Self {
            repo_names: Vec::new(),
            default_branch: "master".to_string(),
            remote_name: "origin".to_string(),
            with_bare_remotes: true,
        }
    }

    pub fn default_branch(mut self, branch: impl Into<String>) -> Self {
        self.default_branch = branch.into();
        self
    }

    pub fn remote_name(mut self, remote: impl Into<String>) -> Self {
        self.remote_name = remote.into();
        self
    }

    pub fn with_bare_remotes(mut self, enabled: bool) -> Self {
        self.with_bare_remotes = enabled;
        self
    }

    pub fn with_repo(mut self, name: impl Into<String>) -> Self {
        self.repo_names.push(name.into());
        self
    }

    pub fn with_repos<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            self.repo_names.push(name.into());
        }
        self
    }

    pub fn build(self) -> Result<MockWorkspace, MockRepoError> {
        let dir = TempDir::new()?;
        let mut ws = self.build_at(dir.path())?;
        ws._dir = Some(dir);
        Ok(ws)
    }

    /// Builds the workspace at an explicit persistent directory on disk (not auto-deleted on drop).
    pub fn build_at(self, base_dir: impl AsRef<Path>) -> Result<MockWorkspace, MockRepoError> {
        let base_dir = base_dir.as_ref();
        fs::create_dir_all(base_dir)?;
        let base = fs::canonicalize(base_dir)?;
        let workspace_root = base.join("workspace");
        let remotes_root = base.join("remotes");
        fs::create_dir_all(&workspace_root)?;
        fs::create_dir_all(&remotes_root)?;

        let mut repos = BTreeMap::new();
        let mut remotes = BTreeMap::new();

        for name in self.repo_names {
            if repos.contains_key(&name) {
                return Err(MockRepoError::InvalidFixture(format!(
                    "duplicate repository name `{name}`"
                )));
            }
            let repo_path = workspace_root.join(&name);
            let repo = MockRepo::init(&repo_path, &self.default_branch)?;
            repo.commit_file(
                "README.md",
                &format!("# {name}\ninitial\n"),
                &format!("init {name}"),
            )?;

            if self.with_bare_remotes {
                let bare_path = MockRepo::init_bare(
                    remotes_root.join(format!("{name}.git")),
                    &self.default_branch,
                )?;
                let url = MockRepo::file_url(&bare_path)?;
                repo.add_remote(&self.remote_name, &url)?;
                repo.push_set_upstream(&self.remote_name, &self.default_branch)?;
                remotes.insert(name.clone(), bare_path);
            }

            repos.insert(name, repo);
        }

        Ok(MockWorkspace {
            _dir: None,
            base,
            workspace_root,
            remotes_root,
            repos,
            remotes,
            default_branch: self.default_branch,
            remote_name: self.remote_name,
        })
    }
}

/// Real multi-repo workspace fixture for automated integration tests.
pub struct MockWorkspace {
    _dir: Option<TempDir>,
    base: PathBuf,
    workspace_root: PathBuf,
    remotes_root: PathBuf,
    repos: BTreeMap<String, MockRepo>,
    remotes: BTreeMap<String, PathBuf>,
    default_branch: String,
    remote_name: String,
}

impl MockWorkspace {
    pub fn builder() -> MockWorkspaceBuilder {
        MockWorkspaceBuilder::new()
    }

    pub fn root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn remotes_dir(&self) -> &Path {
        &self.remotes_root
    }

    pub fn default_branch(&self) -> &str {
        &self.default_branch
    }

    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }

    pub fn repo(&self, name: &str) -> Result<&MockRepo, MockRepoError> {
        self.repos
            .get(name)
            .ok_or_else(|| MockRepoError::InvalidFixture(format!("unknown repo `{name}`")))
    }

    pub fn repo_names(&self) -> Vec<&str> {
        self.repos.keys().map(String::as_str).collect()
    }

    pub fn bare_remote_path(&self, repo_name: &str) -> Result<&Path, MockRepoError> {
        self.remotes
            .get(repo_name)
            .map(PathBuf::as_path)
            .ok_or_else(|| {
                MockRepoError::InvalidFixture(format!(
                    "no bare remote configured for `{repo_name}`"
                ))
            })
    }

    pub fn bare_remote_url(&self, repo_name: &str) -> Result<String, MockRepoError> {
        MockRepo::file_url(self.bare_remote_path(repo_name)?)
    }

    /// Advances a branch directly on the bare remote using an isolated scratch clone,
    /// leaving the local workspace clone untouched (ideal for `NonFastForward` tests).
    pub fn advance_remote_branch(
        &self,
        repo_name: &str,
        branch: &str,
        file: &str,
        content: &str,
        message: &str,
    ) -> Result<Oid, MockRepoError> {
        let bare_url = self.bare_remote_url(repo_name)?;
        let scratch = TempDir::new_in(&self.base)?;
        let scratch_path = fs::canonicalize(scratch.path())?;
        let scratch_str = scratch_path.to_str().ok_or_else(|| {
            MockRepoError::InvalidFixture("non-utf8 scratch clone path".to_string())
        })?;
        run_git_in(&self.base, &["clone", "-b", branch, &bare_url, scratch_str])?;
        let clone_repo = MockRepo::from_existing(&scratch_path)?;
        clone_repo.configure_test_identity()?;
        let oid = clone_repo.commit_file(file, content, message)?;
        clone_repo.push("origin", branch)?;
        Ok(oid)
    }

    /// Creates a deterministic same-line merge conflict between `branch_a` and `branch_b`
    /// rooted at `base_branch`, then restores checkout to `base_branch`.
    pub fn create_conflict_pair(
        &self,
        repo_name: &str,
        base_branch: &str,
        branch_a: &str,
        branch_b: &str,
        file: &str,
    ) -> Result<(Oid, Oid), MockRepoError> {
        let repo = self.repo(repo_name)?;
        repo.checkout(base_branch)?;
        repo.commit_file(file, "line 1: base\nline 2: shared\n", "conflict base")?;

        repo.checkout_new_branch(branch_a)?;
        let oid_a = repo.commit_file(
            file,
            &format!("line 1: change from {branch_a}\nline 2: shared\n"),
            &format!("edit {file} on {branch_a}"),
        )?;

        repo.checkout(base_branch)?;
        repo.checkout_new_branch(branch_b)?;
        let oid_b = repo.commit_file(
            file,
            &format!("line 1: change from {branch_b}\nline 2: shared\n"),
            &format!("edit {file} on {branch_b}"),
        )?;

        repo.checkout(base_branch)?;
        Ok((oid_a, oid_b))
    }

    /// Creates UTF-8 / Chinese branch fixtures and a spaced UTF-8 file in a repository.
    pub fn create_utf8_fixture(
        &self,
        repo_name: &str,
        branch: &str,
        rel_path: &str,
        content: &str,
    ) -> Result<Oid, MockRepoError> {
        let repo = self.repo(repo_name)?;
        repo.checkout_new_branch(branch)?;
        repo.commit_file(rel_path, content, &format!("add utf8 fixture {rel_path}"))
    }

    /// Writes a legacy V0 root `config.toml` (explicitly omitting `version`).
    pub fn write_legacy_config_v0(
        &self,
        main_branch: &str,
        prod_branch: &str,
    ) -> Result<PathBuf, MockRepoError> {
        let modules = format_toml_array(&self.repo_names());
        let content = format!(
            "modules = {modules}\n\
             last_selected_from = 0\n\
             last_selected_to = 0\n\
             main_branch = {}\n\
             prod_branch = {}\n",
            toml_quote(main_branch),
            toml_quote(prod_branch),
        );
        self.write_root_config(&content)
    }

    /// Writes a legacy V1 root `config.toml`.
    pub fn write_legacy_config_v1(
        &self,
        main_branch: &str,
        prod_branch: &str,
        need_fetch_branches: &[&str],
    ) -> Result<PathBuf, MockRepoError> {
        let modules = format_toml_array(&self.repo_names());
        let need_fetch = format_toml_array(need_fetch_branches);
        let content = format!(
            "version = \"V1\"\n\
             project_dir = {}\n\
             modules = {modules}\n\
             last_selected_from = 0\n\
             last_selected_to = 0\n\
             main_branch = {}\n\
             prod_branch = {}\n\
             need_fetch_branches = {need_fetch}\n\
             last_fetched = [0]\n",
            toml_quote(&self.workspace_root.to_string_lossy()),
            toml_quote(main_branch),
            toml_quote(prod_branch),
        );
        self.write_root_config(&content)
    }

    /// Writes a legacy V2 root `config.toml`.
    pub fn write_legacy_config_v2(
        &self,
        main_branch: &str,
        prod_branch: &str,
        need_fetch_branches: &[&str],
        last_feature: Option<&str>,
        last_target: Option<&str>,
    ) -> Result<PathBuf, MockRepoError> {
        let modules = format_toml_array(&self.repo_names());
        let need_fetch = format_toml_array(need_fetch_branches);
        let mut content = format!(
            "version = \"V2\"\n\
             project_dir = {}\n\
             modules = {modules}\n\
             main_branch = {}\n\
             prod_branch = {}\n\
             need_fetch_branches = {need_fetch}\n",
            toml_quote(&self.workspace_root.to_string_lossy()),
            toml_quote(main_branch),
            toml_quote(prod_branch),
        );
        if let Some(lf) = last_feature {
            content.push_str(&format!("last_feature = {}\n", toml_quote(lf)));
        }
        if let Some(lt) = last_target {
            content.push_str(&format!("last_target = {}\n", toml_quote(lt)));
        }
        self.write_root_config(&content)
    }

    /// Writes a legacy V3 root `config.toml`.
    pub fn write_legacy_config_v3(
        &self,
        main_branch: &str,
        prod_branch: &str,
        protected_branches: &[&str],
        last_feature: Option<&str>,
        last_target: Option<&str>,
    ) -> Result<PathBuf, MockRepoError> {
        let modules = format_toml_array(&self.repo_names());
        let protected = format_toml_array(protected_branches);
        let mut content = format!(
            "version = \"V3\"\n\
             project_dir = {}\n\
             modules = {modules}\n\
             main_branch = {}\n\
             prod_branch = {}\n\
             protected_branches = {protected}\n",
            toml_quote(&self.workspace_root.to_string_lossy()),
            toml_quote(main_branch),
            toml_quote(prod_branch),
        );
        if let Some(lf) = last_feature {
            content.push_str(&format!("last_feature = {}\n", toml_quote(lf)));
        }
        if let Some(lt) = last_target {
            content.push_str(&format!("last_target = {}\n", toml_quote(lt)));
        }
        self.write_root_config(&content)
    }

    /// Writes a legacy V4 root `config.toml`.
    pub fn write_legacy_config_v4(
        &self,
        main: &str,
        prod: &str,
        protected: &[&str],
        used_branches: &[&str],
        last_feature: Option<&str>,
        last_target: Option<&str>,
    ) -> Result<PathBuf, MockRepoError> {
        let modules = format_toml_array(&self.repo_names());
        let protected_arr = format_toml_array(protected);
        let used_arr = format_toml_array(used_branches);
        let mut content = format!(
            "version = \"V4\"\n\
             project_dir = {}\n\
             modules = {modules}\n\
             main = {}\n\
             prod = {}\n\
             protected = {protected_arr}\n\
             used_branches = {used_arr}\n",
            toml_quote(&self.workspace_root.to_string_lossy()),
            toml_quote(main),
            toml_quote(prod),
        );
        if let Some(lf) = last_feature {
            content.push_str(&format!("last_feature = {}\n", toml_quote(lf)));
        }
        if let Some(lt) = last_target {
            content.push_str(&format!("last_target = {}\n", toml_quote(lt)));
        }
        self.write_root_config(&content)
    }

    /// Writes raw V5 TOML content into `<workspace_root>/.mogit/config.toml`.
    pub fn write_config_v5(&self, content: &str) -> Result<PathBuf, MockRepoError> {
        let dir = self.workspace_root.join(".mogit");
        fs::create_dir_all(&dir)?;
        let path = dir.join("config.toml");
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Writes a valid default V5 `.mogit/config.toml` listing all repositories in this workspace.
    pub fn write_default_config_v5(
        &self,
        main: &str,
        protected: &[&str],
    ) -> Result<PathBuf, MockRepoError> {
        let mut out = format!(
            "version = 5\n\n\
             [workspace]\n\
             default_profile = \"default\"\n\
             default_remote = {}\n\
             main = {}\n\
             protected = {}\n\n\
             [policies]\n\
             missing_branch = \"skip\"\n\
             dirty_worktree = \"fail\"\n\
             merge_strategy = \"no_ff\"\n\
             no_worktree_merge = true\n\
             no_tree_change = \"warn_skip\"\n\
             push_noop = \"only_if_ahead\"\n\
             rejected_push = \"rebase_merges_once\"\n\
             merge_editor = \"none\"\n\
             restore = \"original\"\n\
             concurrency = 4\n\n",
            toml_quote(&self.remote_name),
            toml_quote(main),
            format_toml_array(protected),
        );

        for name in self.repo_names() {
            out.push_str(&format!(
                "[[repos]]\n\
                 name = {}\n\
                 path = {}\n\
                 tags = [\"default\"]\n\
                 push_tier = 0\n\
                 depends_on = []\n\n",
                toml_quote(name),
                toml_quote(name),
            ));
        }

        out.push_str(
            "[profiles.default]\ninclude_tags = [\"default\"]\n\n[state]\nused_branches = []\n",
        );
        self.write_config_v5(&out)
    }

    fn write_root_config(&self, content: &str) -> Result<PathBuf, MockRepoError> {
        let path = self.workspace_root.join("config.toml");
        fs::write(&path, content)?;
        Ok(path)
    }
}

fn run_git_in(cwd: &Path, args: &[&str]) -> Result<GitOutput, MockRepoError> {
    let inv = GitInvocation {
        cwd: cwd.to_path_buf(),
        args: args.iter().map(OsString::from).collect(),
        envs: Vec::new(),
        stdin: None,
        mode: ExecutionMode::Captured {
            timeout: DEFAULT_LOCAL_TIMEOUT,
        },
    };
    let out = ProcessGitRunner.run(&inv)?;
    if out.exit_code == Some(0) {
        Ok(out)
    } else {
        Err(MockRepoError::Git(GitError::CommandFailed {
            cmd: out.command_display,
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        }))
    }
}

fn toml_quote(raw: &str) -> String {
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn format_toml_array(items: &[&str]) -> String {
    let rendered: Vec<String> = items.iter().map(|item| toml_quote(item)).collect();
    format!("[{}]", rendered.join(", "))
}

#[cfg(test)]
mod tests {
    use super::{MockWorkspace, TempWorkspace};

    #[test]
    fn creates_temporary_workspace_directory() {
        let ws = TempWorkspace::new().expect("temp workspace should be created");
        assert!(ws.root().is_dir());
    }

    #[test]
    fn builds_multi_repo_workspace_with_bare_remotes() {
        let ws = MockWorkspace::builder()
            .with_repos(["alpha", "beta"])
            .build()
            .expect("build workspace");

        assert_eq!(ws.repo_names(), vec!["alpha", "beta"]);
        assert!(ws.bare_remote_path("alpha").expect("bare alpha").is_dir());
        assert!(
            ws.bare_remote_url("beta")
                .expect("url beta")
                .starts_with("file://")
        );
    }

    #[test]
    fn builds_persistent_workspace_at_explicit_path() {
        let holder = tempfile::tempdir().expect("holder dir");
        let target = holder.path().join("persistent");
        let root_path = {
            let ws = MockWorkspace::builder()
                .with_repos(["alpha"])
                .build_at(&target)
                .expect("build persistent workspace");
            ws.root().to_path_buf()
        };
        assert!(root_path.join("alpha").is_dir());
    }

    #[test]
    fn mock_repo_init_configures_deterministic_identity_and_signing_flags() {
        let ws = TempWorkspace::new().expect("temp ws");
        let repo = super::MockRepo::init(ws.root().join("alpha"), "main").expect("init repo");
        assert_eq!(
            repo.run_git(&["config", "--get", "user.name"])
                .expect("user.name")
                .stdout
                .trim(),
            "mogit-test"
        );
        assert_eq!(
            repo.run_git(&["config", "--get", "user.email"])
                .expect("user.email")
                .stdout
                .trim(),
            "mogit-test@example.com"
        );
        assert_eq!(
            repo.run_git(&["config", "--get", "commit.gpgsign"])
                .expect("commit.gpgsign")
                .stdout
                .trim(),
            "false"
        );
        assert_eq!(
            repo.run_git(&["config", "--get", "core.autocrlf"])
                .expect("core.autocrlf")
                .stdout
                .trim(),
            "false"
        );
    }
}
