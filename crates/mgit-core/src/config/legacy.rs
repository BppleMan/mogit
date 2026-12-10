use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV0 {
    pub modules: Vec<PathBuf>,
    #[serde(default)]
    pub last_selected_from: usize,
    #[serde(default)]
    pub last_selected_to: usize,
    pub main_branch: String,
    #[serde(default)]
    pub prod_branch: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV1 {
    #[serde(default)]
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    #[serde(default)]
    pub last_selected_from: usize,
    #[serde(default)]
    pub last_selected_to: usize,
    pub main_branch: String,
    #[serde(default)]
    pub prod_branch: String,
    #[serde(default)]
    pub need_fetch_branches: Vec<String>,
    #[serde(default)]
    pub last_fetched: Vec<usize>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV2 {
    #[serde(default)]
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main_branch: String,
    #[serde(default)]
    pub prod_branch: String,
    #[serde(default)]
    pub need_fetch_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV3 {
    #[serde(default)]
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main_branch: String,
    #[serde(default)]
    pub prod_branch: String,
    #[serde(default)]
    pub protected_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV4 {
    #[serde(default)]
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main: String,
    #[serde(default)]
    pub prod: String,
    #[serde(default)]
    pub protected: Vec<String>,
    #[serde(default)]
    pub used_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}
