use crate::core::config::config_v2::ConfigV2;
use crate::core::config::prompt::{
    detect_branches, detect_main, detect_modules, detect_prod, detect_protected,
};
use crate::core::config::{Config, ConfigVersion};
use color_eyre::eyre::eyre;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ConfigV3 {
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main_branch: String,
    pub prod_branch: String,
    pub protected_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}

impl Config for ConfigV3 {
    fn project_dir(&self) -> &PathBuf {
        &self.project_dir
    }

    fn save(&mut self) -> color_eyre::Result<()> {
        let config_version = ConfigVersion::V3(std::mem::take(self));
        config_version.save()?;
        *self = match config_version {
            ConfigVersion::V3(saved) => saved,
            _ => unreachable!(),
        };
        Ok(())
    }

    fn init(cwd: impl AsRef<Path>) -> color_eyre::Result<ConfigVersion> {
        let cwd = cwd.as_ref().canonicalize()?;
        let config_path = cwd.join(ConfigV3::file_name());
        if config_path.exists() {
            return Err(eyre!(
                "Config file '{}' already exists in '{}'",
                ConfigV3::file_name(),
                cwd.display()
            ));
        }
        let project_dir = cwd.clone();
        let modules = detect_modules(&cwd)?;
        let branches = detect_branches(&cwd, &modules)?;
        let main_branch = detect_main(&branches)?;
        let prod_branch = detect_prod(&branches)?;
        let protected_branches = detect_protected(&branches)?;

        let config = ConfigVersion::V3(Self {
            project_dir,
            modules,
            main_branch,
            prod_branch,
            protected_branches,
            ..Default::default()
        });
        println!("Config: {:#?}", config);
        Ok(config)
    }
}

impl TryFrom<ConfigV2> for ConfigV3 {
    type Error = color_eyre::Report;

    fn try_from(value: ConfigV2) -> Result<Self, Self::Error> {
        let config = ConfigV3 {
            project_dir: value.project_dir,
            modules: value.modules,
            main_branch: value.main_branch,
            prod_branch: value.prod_branch,
            protected_branches: value.need_fetch_branches,
            last_feature: value.last_feature,
            last_target: value.last_target,
        };
        Ok(config)
    }
}
