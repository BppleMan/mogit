mod config_v0;
pub mod config_v1;

use crate::config::config_v0::ConfigV0;
use crate::config::config_v1::ConfigV1;
use color_eyre::eyre::eyre;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use toml::{Table, Value};

pub type Config = ConfigV1;

pub trait ConfigProtocol: Serialize + DeserializeOwned {
    fn project_dir(&self) -> &PathBuf;

    fn file_name() -> &'static str {
        "config.toml"
    }

    fn file_path(&self) -> PathBuf {
        self.project_dir().join(Self::file_name())
    }

    fn module_path(&self, module: impl AsRef<Path>) -> PathBuf {
        self.project_dir().join(module)
    }

    fn save(&self) -> color_eyre::Result<()> {
        let config_toml =
            toml::to_string_pretty(self).map_err(|e| eyre!("Failed to serialize config: {}", e))?;
        std::fs::write(self.file_path(), config_toml)
            .map_err(|e| eyre!("Failed to write config file: {}", e))?;
        Ok(())
    }

    fn from_project_dir(project_dir: PathBuf) -> color_eyre::Result<Config> {
        let config_path = project_dir.join(Self::file_name());
        let config_toml = std::fs::read_to_string(&config_path)
            .map_err(|e| eyre!("Failed to read config file: {}", e))?;
        let config_table: toml::Table = toml::from_str(&config_toml)
            .map_err(|e| eyre!("Failed to parse config file: {}", e))?;
        let version: ConfigVersion = if config_table.contains_key("version") {
            Value::try_into(config_table["version"].clone())?
        } else {
            ConfigVersion::V0
        };
        let config: Config = match version {
            ConfigVersion::V0 => Table::try_into::<ConfigV0>(config_table)?.migrate(project_dir)?,
            ConfigVersion::V1 => Table::try_into(config_table)?,
        };
        Ok(config)
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Copy, Clone, Serialize, Deserialize)]
pub enum ConfigVersion {
    V0,
    V1,
}
