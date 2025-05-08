use crate::config::{ConfigProtocol, ConfigVersion};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigV1 {
    pub version: ConfigVersion,
    pub project_dir: PathBuf,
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

impl Default for ConfigV1 {
    fn default() -> Self {
        Self {
            version: ConfigVersion::V1,
            project_dir: PathBuf::new(),
            modules: vec![],
            last_selected_from: 0,
            last_selected_to: 0,
            main_branch: String::new(),
            prod_branch: String::new(),
            need_fetch_branches: vec![],
            last_fetched: vec![],
        }
    }
}

impl ConfigProtocol for ConfigV1 {
    fn project_dir(&self) -> &PathBuf {
        &self.project_dir
    }
}
