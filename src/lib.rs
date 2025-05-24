use crate::core::config::Config;
use color_eyre::eyre::eyre;
use std::path::{Path, PathBuf};

pub mod cli;
pub mod commands;
pub mod core;
pub mod print;

pub fn search_project_dir(cwd: impl AsRef<Path>) -> color_eyre::Result<PathBuf> {
    if !cwd.as_ref().is_dir() {
        return Err(eyre!("{} is not a directory", cwd.as_ref().display()));
    }
    for ancestor in cwd.as_ref().canonicalize()?.ancestors() {
        let config_path = ancestor.join(Config::file_name());
        if config_path.is_file() {
            // 明确检查是否为文件
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(eyre!(
        "Config file '{}' not found in any parent directory of '{}'",
        Config::file_name(),
        cwd.as_ref().display()
    ))
}
