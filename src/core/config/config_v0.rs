use crate::core::config::{Config, ConfigVersion};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

impl Config for ConfigV0 {
    fn project_dir(&self) -> &PathBuf {
        panic!("过旧的配置文件，请重新初始化");
    }

    fn save(&mut self) -> color_eyre::Result<()> {
        let config_version = ConfigVersion::V0(std::mem::take(self));
        config_version.save()?;
        *self = match config_version {
            ConfigVersion::V0(saved) => saved,
            _ => unreachable!(),
        };
        Ok(())
    }

    fn init(_cwd: impl AsRef<Path>) -> color_eyre::Result<ConfigVersion> {
        panic!("过旧的配置文件，请重新初始化");
    }
}
