use color_eyre::eyre::eyre;
use derive_builder::Builder;
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::path::PathBuf;

#[derive(Debug, Default, Builder, Serialize, Deserialize)]
pub struct Config {
    #[serde(skip)]
    #[builder(setter(skip))]
    pub config_path: PathBuf,
    pub modules: Vec<PathBuf>,
}

impl Config {
    pub fn file_name() -> &'static str {
        "config.toml"
    }

    pub fn from_config_path(config_path: PathBuf) -> color_eyre::Result<Self> {
        let config_toml = std::fs::read_to_string(&config_path)
            .map_err(|e| eyre!("Failed to read config file: {}", e))?;
        let mut config: Config = toml::from_str(&config_toml)
            .map_err(|e| eyre!("Failed to parse config file: {}", e))?;
        config.config_path = config_path;
        Ok(config)
    }
}
