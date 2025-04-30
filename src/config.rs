use color_eyre::eyre;
use color_eyre::eyre::eyre;
use derive_builder::Builder;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Builder, Serialize, Deserialize)]
pub struct Config {
    #[serde(skip)]
    #[builder(setter(skip))]
    pub config_path: PathBuf,
    pub modules: Vec<PathBuf>,
    #[serde(default)]
    pub last_selected_from: usize,
    #[serde(default)]
    pub last_selected_to: usize,
    pub main_branch: String,
    pub prod_branch: String,
}

impl Config {
    pub fn file_name() -> &'static str {
        "config.toml"
    }

    pub fn project_dir(&self) -> eyre::Result<&Path> {
        self.config_path
            .parent()
            .ok_or(eyre!("Failed to get parent directory of config path"))
    }

    pub fn from_config_path(config_path: PathBuf) -> color_eyre::Result<Self> {
        let config_toml = std::fs::read_to_string(&config_path)
            .map_err(|e| eyre!("Failed to read config file: {}", e))?;
        let mut config: Config = toml::from_str(&config_toml)
            .map_err(|e| eyre!("Failed to parse config file: {}", e))?;
        config.config_path = config_path;
        Ok(config)
    }

    pub fn save(&self) -> color_eyre::Result<()> {
        let config_toml =
            toml::to_string_pretty(self).map_err(|e| eyre!("Failed to serialize config: {}", e))?;
        std::fs::write(&self.config_path, config_toml)
            .map_err(|e| eyre!("Failed to write config file: {}", e))?;
        Ok(())
    }
}
