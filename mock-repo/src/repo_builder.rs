use crate::handler::fs_handler::FsHandler;
use crate::handler::git_handler::GitHandlerImpl;
use crate::tree_node::TreeNode;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub struct RepoBuilder {
    pub root: TreeNode,
    git_handler: GitHandlerImpl,
}

impl RepoBuilder {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let project_root = root.into();
        let root = TreeNode::Dir {
            path: project_root.clone(),
            children: vec![],
        };
        root.create();
        Self {
            root,
            git_handler: GitHandlerImpl(project_root),
        }
    }

    pub fn git<F>(mut self, action: F) -> color_eyre::Result<Self>
    where
        F: FnOnce(GitHandlerImpl) -> color_eyre::Result<GitHandlerImpl>,
    {
        self.git_handler = action(self.git_handler)?;
        Ok(self)
    }
}

impl FsHandler for RepoBuilder {
    type Appender = TreeNode;
    fn path(&self) -> &Path {
        self.root.path()
    }

    fn name(&self) -> Cow<'_, str> {
        self.root.name()
    }

    fn file(mut self, name: impl AsRef<str>, content: Option<impl Into<String>>) -> Self {
        self.root = self.root.file(name, content);
        self
    }

    fn dir(mut self, name: impl AsRef<str>) -> Self {
        self.root = self.root.dir(name);
        self
    }

    fn dir_recursive<F>(mut self, name: impl AsRef<str>, appender: F) -> Self
    where
        F: FnOnce(Self::Appender) -> Self::Appender,
    {
        self.root = self.root.dir_recursive(name, appender);
        self
    }
}

#[cfg(test)]
mod tests {
    use crate::handler::{fs_handler::FsHandler, git_handler::GitHandler};
    use tempfile::Builder;

    #[test]
    pub fn test_repo_builder() -> color_eyre::Result<()> {
        color_eyre::install()?;

        let temp_dir = Builder::new().prefix("mock-repo-builder").tempdir()?;

        let builder = super::RepoBuilder::new(temp_dir.path().join("repo"))
            .file(
                "README.md",
                Some("# Hello World\n\nThis is a test repository.".to_string()),
            )
            .git(|git| {
                git.init()?
                    .manual("config user.email test@example.com")?
                    .manual("config user.name Test")?
                    .add_all()?
                    .commit("Initial Commit")
            })?
            .dir_recursive("src", |src| {
                src.file(
                    "main.rs",
                    Some("fn main() { println!(\"Hello, world!\"); }".to_string()),
                )
                .file(
                    "lib.rs",
                    Some("pub fn hello() { println!(\"Hello, world!\"); }".to_string()),
                )
            })
            .git(|git| git.add_all()?.commit("Add Test Commit"))?;

        println!("{:?}", builder.root);

        Ok(())
    }
}
