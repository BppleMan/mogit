use std::path::{Path, PathBuf};

pub struct GitHandlerImpl(pub PathBuf);

impl GitHandler for GitHandlerImpl {
    fn project_dir(&self) -> &Path {
        &self.0
    }
}

pub trait GitHandler {
    fn project_dir(&self) -> &Path;

    fn init(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::init(self.project_dir())?;
        Ok(self)
    }

    fn init_bare(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::init_bare(self.project_dir())?;
        Ok(self)
    }

    fn add_remote(self, name: impl AsRef<str>, url: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::add_remote(name, url, self.project_dir())?;
        Ok(self)
    }

    fn add(self, path: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::add(path, self.project_dir())?;
        Ok(self)
    }

    fn add_all(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::add("--all", self.project_dir())?;
        Ok(self)
    }

    fn commit(self, message: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::commit(message, self.project_dir())?;
        Ok(self)
    }

    fn new_branch(self, branch: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::new_branch(branch, Option::<&str>::None, self.project_dir())?;
        Ok(self)
    }

    fn checkout(self, branch: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::checkout(branch, self.project_dir())?;
        Ok(self)
    }

    fn pull(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::pull(self.project_dir())?;
        Ok(self)
    }

    fn push(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::push(self.project_dir())?;
        Ok(self)
    }

    fn push_force(self) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::push_force(self.project_dir())?;
        Ok(self)
    }

    fn merge(self, branch: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        let output = git_wrapper::enter_merge_pending_message(branch, self.project_dir())?;
        if !output.success() {
            return Err(git_wrapper::git_failure(
                "Failed to enter merge pending state",
                &output,
            ));
        }
        git_wrapper::finish_pending_merge(self.project_dir())?;
        Ok(self)
    }

    fn rebase(self, branch: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::rebase(branch, self.project_dir())?;
        Ok(self)
    }

    fn manual(self, command_string: impl AsRef<str>) -> color_eyre::Result<Self>
    where
        Self: Sized,
    {
        git_wrapper::manual(command_string, self.project_dir())?;
        Ok(self)
    }
}
