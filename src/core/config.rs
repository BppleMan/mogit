mod config_v0;
pub mod config_v1;
pub mod config_v2;

use crate::core::config::config_v0::ConfigV0;
use crate::core::config::config_v1::ConfigV1;
use crate::core::config::config_v2::ConfigV2;
use color_eyre::eyre::eyre;
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
#[serde(tag = "version")]
pub enum Config {
    V0(ConfigV0),
    V1(ConfigV1),
    V2(ConfigV2),
}

impl Config {
    pub fn file_name() -> &'static str {
        "config.toml"
    }

    pub fn init(cwd: impl AsRef<Path>) -> color_eyre::Result<Config> {
        ConfigV2::init(cwd)
    }

    pub fn last(config_v2: ConfigV2) -> Config {
        Config::V2(config_v2)
    }

    pub fn project_dir(&self) -> &PathBuf {
        match self {
            Config::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
            Config::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
            Config::V2(config) => &config.project_dir,
        }
    }

    pub fn file_path(&self) -> PathBuf {
        self.project_dir().join(Self::file_name())
    }

    pub fn module_path(&self, module: impl AsRef<Path>) -> PathBuf {
        self.project_dir().join(module)
    }

    pub fn save(&self) -> color_eyre::Result<()> {
        let config_toml =
            toml::to_string_pretty(self).map_err(|e| eyre!("Failed to serialize config: {}", e))?;
        std::fs::write(self.file_path(), config_toml)
            .map_err(|e| eyre!("Failed to write config file: {}", e))?;
        Ok(())
    }

    pub fn from_project_dir(project_dir: PathBuf) -> color_eyre::Result<Config> {
        let config_path = project_dir.join(Self::file_name());
        let config_toml = std::fs::read_to_string(&config_path)
            .map_err(|e| eyre!("Failed to read config file: {}", e))?;
        let config: Config = toml::from_str(&config_toml)
            .map_err(|e| eyre!("Failed to parse config file: {}", e))?;

        let config: ConfigV2 = {
            let mut current: Config = config;
            loop {
                current = match current {
                    Config::V0(config) => Config::V1(config.try_into()?),
                    Config::V1(config) => Config::V2(config.try_into()?),
                    Config::V2(config) => break config,
                };
                current.save()?;
            }
        };
        Ok(Config::last(config))
    }
}

impl Deref for Config {
    type Target = ConfigV2;

    fn deref(&self) -> &Self::Target {
        match self {
            Config::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
            Config::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
            Config::V2(config) => config,
        }
    }
}

impl DerefMut for Config {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Config::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
            Config::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
            Config::V2(config) => config,
        }
    }
}

impl AsRef<ConfigV2> for Config {
    fn as_ref(&self) -> &ConfigV2 {
        match self {
            Config::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
            Config::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
            Config::V2(config) => config,
        }
    }
}

impl AsMut<ConfigV2> for Config {
    fn as_mut(&mut self) -> &mut ConfigV2 {
        match self {
            Config::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
            Config::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
            Config::V2(config) => config,
        }
    }
}
