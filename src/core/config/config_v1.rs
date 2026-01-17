use crate::core::config::config_v0::ConfigV0;
use crate::core::config::{Config, ConfigVersion};
use git_wrapper::list_branches;
use inquire::{Confirm, MultiSelect, Text};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

impl Config for ConfigV1 {
    fn project_dir(&self) -> &PathBuf {
        &self.project_dir
    }

    fn save(&mut self) -> color_eyre::Result<()> {
        let config_version = ConfigVersion::V1(std::mem::take(self));
        config_version.save()?;
        *self = match config_version {
            ConfigVersion::V1(saved) => saved,
            _ => unreachable!(),
        };
        Ok(())
    }

    fn init(_cwd: impl AsRef<Path>) -> color_eyre::Result<ConfigVersion> {
        panic!("过旧的配置文件，请重新初始化");
    }
}
