use crate::core::config::Config;
use crate::core::config::config_v1::ConfigV1;
use color_eyre::eyre::eyre;
use git_wrapper::list_branches;
use inquire::{MultiSelect, Select};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ConfigV2 {
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main_branch: String,
    pub prod_branch: String,
    pub need_fetch_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}

impl TryFrom<ConfigV1> for ConfigV2 {
    type Error = color_eyre::Report;

    fn try_from(value: ConfigV1) -> Result<Self, Self::Error> {
        let branches = list_branches(value.project_dir.join(&value.modules[0]))?;
        let config = ConfigV2 {
            project_dir: value.project_dir,
            modules: value.modules,
            main_branch: value.main_branch,
            prod_branch: value.prod_branch,
            need_fetch_branches: value.need_fetch_branches,
            last_feature: branches.get(value.last_selected_from).cloned(),
            last_target: branches.get(value.last_selected_to).cloned(),
        };
        Ok(config)
    }
}

impl ConfigV2 {
    pub fn init(cwd: impl AsRef<Path>) -> color_eyre::Result<Config> {
        let cwd = cwd.as_ref().canonicalize()?;
        let config_path = cwd.join(Config::file_name());
        if config_path.exists() {
            return Err(eyre!(
                "Config file '{}' already exists in '{}'",
                Config::file_name(),
                cwd.display()
            ));
        }
        let mut modules = std::fs::read_dir(&cwd)?
            .flatten()
            .flat_map(|m| m.path().strip_prefix(&cwd).map(|p| p.to_owned()))
            .map(|m| m.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        modules.insert(0, PathBuf::from(".").to_string_lossy().to_string());
        let selected_modules = MultiSelect::new(&format!("选择模块 [{}]", cwd.display()), modules)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?
            .into_iter()
            .map(|m| PathBuf::from(m.trim().to_string()))
            .collect::<Vec<_>>();
        let first_module = cwd.join(&selected_modules[0]);
        let branches = list_branches(first_module)?;
        let main_branch = Select::new("选择主分支", branches.clone())
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let prod_branch = Select::new("选择生产分支", branches.clone())
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let config = Config::last(Self {
            project_dir: cwd.clone(),
            modules: selected_modules,
            main_branch,
            prod_branch,
            need_fetch_branches,
            ..Default::default()
        });
        println!("Config: {:#?}", config);
        config.save()?;
        Ok(config)
    }
}
