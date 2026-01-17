use crate::core::config::config_v1::ConfigV1;
use crate::core::config::prompt::{detect_branches, detect_main, detect_modules, detect_prod};
use crate::core::config::{Config, ConfigVersion};
use color_eyre::Result;
use color_eyre::eyre::eyre;
use git_wrapper::list_branches;
use inquire::MultiSelect;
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

impl Config for ConfigV2 {
    fn project_dir(&self) -> &PathBuf {
        &self.project_dir
    }

    fn save(&mut self) -> color_eyre::Result<()> {
        let config_version = ConfigVersion::V2(std::mem::take(self));
        config_version.save()?;
        *self = match config_version {
            ConfigVersion::V2(saved) => saved,
            _ => unreachable!(),
        };
        Ok(())
    }

    fn init(cwd: impl AsRef<Path>) -> Result<ConfigVersion> {
        let cwd = cwd.as_ref().canonicalize()?;
        let config_path = cwd.join(Self::file_name());
        if config_path.exists() {
            return Err(eyre!(
                "Config file '{}' already exists in '{}'",
                Self::file_name(),
                cwd.display()
            ));
        }
        let project_dir = cwd.clone();
        let modules = detect_modules(&cwd)?;
        let branches = detect_branches(&cwd, &modules)?;
        let main_branch = detect_main(&branches)?;
        let prod_branch = detect_prod(&branches)?;
        let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?;
        let config = ConfigVersion::V2(Self {
            project_dir,
            modules,
            main_branch,
            prod_branch,
            need_fetch_branches,
            ..Default::default()
        });
        println!("Config: {:#?}", config);

        Ok(config)
    }
}
