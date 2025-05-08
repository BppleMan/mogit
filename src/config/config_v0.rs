use crate::config::{Config, ConfigProtocol};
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
    pub need_fetch_branches: Vec<String>,
    pub last_fetched: Vec<usize>,
}

impl ConfigV0 {
    pub fn migrate(self, project_dir: impl AsRef<Path>) -> color_eyre::Result<Config> {
        let config = Config {
            version: crate::config::ConfigVersion::V1,
            project_dir: project_dir.as_ref().to_path_buf(),
            modules: self.modules,
            last_selected_from: self.last_selected_from,
            last_selected_to: self.last_selected_to,
            main_branch: self.main_branch,
            prod_branch: self.prod_branch,
            need_fetch_branches: self.need_fetch_branches,
            last_fetched: self.last_fetched,
        };
        config.save()?;
        Ok(config)
    }
}
