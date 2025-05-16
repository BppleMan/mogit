use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Default, Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ConfigV0 {
    pub modules: Vec<PathBuf>,
    #[serde(default)]
    pub last_selected_from: usize,
    #[serde(default)]
    pub last_selected_to: usize,
    pub main_branch: String,
    pub prod_branch: String,
}

// impl DeprecatedConfig for ConfigV0 {
//     fn migrate_with_project_dir(self, project_dir: impl AsRef<Path>) -> color_eyre::Result<Config> {
//         let branches = list_branches(project_dir.as_ref().join(&self.modules[0]))?;
//         let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
//             .with_vim_mode(true)
//             .with_page_size(10)
//             .prompt()?;
//         let config = Config {
//             version: crate::config::ConfigVersion::V1,
//             project_dir: project_dir.as_ref().to_path_buf(),
//             modules: self.modules,
//             main_branch: self.main_branch,
//             prod_branch: self.prod_branch,
//             need_fetch_branches,
//             last_feature: None,
//             last_target: None,
//         };
//         config.save()?;
//         Ok(config)
//     }
// }
