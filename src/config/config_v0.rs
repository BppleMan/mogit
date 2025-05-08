use crate::config::{Config, ConfigProtocol};
use crate::git_wrapper::list_branches;
use inquire::MultiSelect;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigV0 {
    pub modules: Vec<PathBuf>,
    #[serde(default)]
    pub last_selected_from: usize,
    #[serde(default)]
    pub last_selected_to: usize,
    pub main_branch: String,
    pub prod_branch: String,
}

impl ConfigV0 {
    pub fn migrate(self, project_dir: impl AsRef<Path>) -> color_eyre::Result<Config> {
        let branches = list_branches(project_dir.as_ref().join(&self.modules[0]))?;
        let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let config = Config {
            version: crate::config::ConfigVersion::V1,
            project_dir: project_dir.as_ref().to_path_buf(),
            modules: self.modules,
            last_selected_from: self.last_selected_from,
            last_selected_to: self.last_selected_to,
            main_branch: self.main_branch,
            prod_branch: self.prod_branch,
            need_fetch_branches,
            last_fetched: vec![],
        };
        config.save()?;
        Ok(config)
    }
}
