use crate::config::config_v0::ConfigV0;
use crate::git_wrapper::list_branches;
use inquire::{Confirm, MultiSelect, Text};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Default, Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ConfigV1 {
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

impl TryFrom<ConfigV0> for ConfigV1 {
    type Error = color_eyre::Report;

    fn try_from(value: ConfigV0) -> Result<Self, Self::Error> {
        let cwd = std::env::current_dir()?;
        let use_cwd = Confirm::new("是否使用当前目录作为项目目录？")
            .with_starting_input(cwd.to_string_lossy().as_ref())
            .with_default(true)
            .prompt()?;
        let project_dir = if use_cwd {
            cwd
        } else {
            let text = Text::new("请输入项目目录")
                .with_default(cwd.to_string_lossy().as_ref())
                .prompt()?;
            PathBuf::from(text)
        };
        let branches = list_branches(project_dir.join(&value.modules[0]))?;
        let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let config = ConfigV1 {
            project_dir,
            modules: value.modules,
            last_selected_from: value.last_selected_from,
            last_selected_to: value.last_selected_to,
            main_branch: value.main_branch,
            prod_branch: value.prod_branch,
            need_fetch_branches,
            last_fetched: vec![],
        };
        Ok(config)
    }
}

// impl DeprecatedConfig for ConfigV1 {
//     fn migrate(self) -> color_eyre::Result<Config> {
//         let branches = list_branches(self.project_dir().join(&self.modules[0]))?;
//         let config = Config {
//             version: ConfigVersion::V1,
//             project_dir: self.project_dir,
//             modules: self.modules,
//             main_branch: self.main_branch,
//             prod_branch: self.prod_branch,
//             need_fetch_branches: self.need_fetch_branches,
//             last_feature: branches.get(self.last_selected_from).cloned(),
//             last_target: branches.get(self.last_selected_to).cloned(),
//         };
//         config.save()?;
//         Ok(config)
//     }
// }
