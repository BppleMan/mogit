use crate::core::config::prompt::{
    detect_branches, detect_main, detect_modules, detect_prod, detect_protected,
};
use crate::core::config::{Config, ConfigV3, ConfigVersion};
use color_eyre::eyre::eyre;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ConfigV4 {
    pub project_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub main: String,
    pub prod: String,
    pub protected: Vec<String>,
    pub used_branches: Vec<String>,
    #[serde(default)]
    pub last_feature: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
}

impl ConfigV4 {
    pub fn use_branch(&mut self, branch: String) {
        self.last_feature = Some(branch.clone());
        if let Some((i, _)) = self
            .used_branches
            .iter()
            .enumerate()
            .find(|(_, b)| *b == &branch)
        {
            self.used_branches.swap(0, i);
            return;
        }
        self.used_branches.insert(0, branch);
    }
}

impl TryFrom<ConfigV3> for ConfigV4 {
    type Error = color_eyre::Report;

    fn try_from(value: ConfigV3) -> Result<Self, Self::Error> {
        let config = ConfigV4 {
            project_dir: value.project_dir,
            modules: value.modules,
            main: value.main_branch,
            prod: value.prod_branch,
            protected: value.protected_branches,
            last_feature: value.last_feature,
            last_target: value.last_target,
            used_branches: Vec::new(),
        };
        Ok(config)
    }
}

impl Config for ConfigV4 {
    fn project_dir(&self) -> &PathBuf {
        &self.project_dir
    }

    fn save(&mut self) -> color_eyre::Result<()> {
        let config_version = ConfigVersion::V4(std::mem::take(self));
        config_version.save()?;
        *self = match config_version {
            ConfigVersion::V4(saved) => saved,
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
        let main = detect_main(&branches)?;
        let prod = detect_prod(&branches)?;
        let protected = detect_protected(&branches)?;
        let used_branches = Vec::new();

        let config = ConfigVersion::V4(Self {
            project_dir,
            modules,
            main,
            prod,
            protected,
            used_branches,
            ..Default::default()
        });
        println!("Config: {:#?}", config);
        Ok(config)
    }
}
