pub mod config_v0;
pub mod config_v1;
pub mod config_v2;
pub mod config_v3;
pub mod config_v4;
mod prompt;

use color_eyre::Result;
pub use config_v0::*;
pub use config_v1::*;
pub use config_v2::*;
pub use config_v3::*;
pub use config_v4::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub type LatestConfig = ConfigV4;

pub trait Config: Serialize + Sized {
    fn file_name() -> &'static str {
        "config.toml"
    }

    fn project_dir(&self) -> &PathBuf;

    fn file_path(&self) -> PathBuf {
        self.project_dir().join(Self::file_name())
    }

    fn module_path(&self, module: impl AsRef<Path>) -> PathBuf {
        self.project_dir().join(module)
    }

    fn save(&mut self) -> Result<()>;

    fn init(cwd: impl AsRef<Path>) -> Result<ConfigVersion>;

    fn from_project_dir(project_dir: PathBuf) -> Result<LatestConfig> {
        let config_path = project_dir.join(Self::file_name());
        let config_toml = std::fs::read_to_string(&config_path)?;
        let config: ConfigVersion = toml::from_str(&config_toml)?;

        let config: LatestConfig = {
            let mut current: ConfigVersion = config;
            loop {
                current = match current {
                    ConfigVersion::V0(config) => ConfigVersion::V1(config.try_into()?),
                    ConfigVersion::V1(config) => ConfigVersion::V2(config.try_into()?),
                    ConfigVersion::V2(config) => ConfigVersion::V3(config.try_into()?),
                    ConfigVersion::V3(config) => ConfigVersion::V4(config.try_into()?),
                    ConfigVersion::V4(mut config) => {
                        // 已经是最新版本，保存后返回
                        config.save()?;
                        break config;
                    }
                };
            }
        };
        Ok(config)
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
#[serde(tag = "version")]
pub enum ConfigVersion {
    V0(ConfigV0),
    V1(ConfigV1),
    V2(ConfigV2),
    V3(ConfigV3),
    V4(ConfigV4),
}

impl ConfigVersion {
    pub fn file_path(&self) -> PathBuf {
        match self {
            ConfigVersion::V0(config) => config.file_path(),
            ConfigVersion::V1(config) => config.file_path(),
            ConfigVersion::V2(config) => config.file_path(),
            ConfigVersion::V3(config) => config.file_path(),
            ConfigVersion::V4(config) => config.file_path(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let config_toml = toml::to_string_pretty(self)?;
        std::fs::write(self.file_path(), config_toml)?;
        Ok(())
    }
}

// impl Deref for ConfigVersion {
//     type Target = LatestConfig;
//
//     fn deref(&self) -> &Self::Target {
//         match self {
//             ConfigVersion::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
//             ConfigVersion::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
//             ConfigVersion::V2(_) => unreachable!("ConfigV2 会尽可能迁移到最新版本"),
//             ConfigVersion::V3(config) => config,
//         }
//     }
// }
//
// impl DerefMut for ConfigVersion {
//     fn deref_mut(&mut self) -> &mut Self::Target {
//         match self {
//             ConfigVersion::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
//             ConfigVersion::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
//             ConfigVersion::V2(_) => unreachable!("ConfigV2 会尽可能迁移到最新版本"),
//             ConfigVersion::V3(config) => config,
//         }
//     }
// }
//
// impl AsRef<LatestConfig> for ConfigVersion {
//     fn as_ref(&self) -> &LatestConfig {
//         match self {
//             ConfigVersion::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
//             ConfigVersion::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
//             ConfigVersion::V2(_) => unreachable!("ConfigV2 会尽可能迁移到最新版本"),
//             ConfigVersion::V3(config) => config,
//         }
//     }
// }
//
// impl AsMut<LatestConfig> for ConfigVersion {
//     fn as_mut(&mut self) -> &mut LatestConfig {
//         match self {
//             ConfigVersion::V0(_) => unreachable!("ConfigV0 会尽可能迁移到最新版本"),
//             ConfigVersion::V1(_) => unreachable!("ConfigV1 会尽可能迁移到最新版本"),
//             ConfigVersion::V2(_) => unreachable!("ConfigV2 会尽可能迁移到最新版本"),
//             ConfigVersion::V3(config) => config,
//         }
//     }
// }
