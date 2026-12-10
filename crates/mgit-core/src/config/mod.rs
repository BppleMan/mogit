pub mod legacy;
pub mod migrate;
pub mod v5;

pub use legacy::{ConfigV0, ConfigV1, ConfigV2, ConfigV3, ConfigV4};
pub use migrate::{
    derive_unique_repo_name, is_legacy_mgit_table, migrate_v0_to_v5, migrate_v1_to_v5,
    migrate_v2_to_v5, migrate_v3_to_v5, migrate_v4_to_v5,
};
pub use v5::{
    CONFIG_V5_VERSION, ConfigV5, DirtyWorktreePolicy, FlowConfig, FlowStep, MAX_USED_BRANCHES,
    MergeEditorPolicy, MergeStrategy, MissingBranchPolicy, NoTreeChangePolicy, PoliciesConfig,
    ProfileConfig, PushNoopPolicy, RejectedPushPolicy, RepoConfig, RestorePolicy, StateConfig,
    WorkspaceConfig,
};

use crate::CoreError;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigSource {
    DotMgit(PathBuf),
    LegacyRoot {
        path: PathBuf,
        legacy_version: String,
    },
}

impl ConfigSource {
    pub fn path(&self) -> &Path {
        match self {
            ConfigSource::DotMgit(p) | ConfigSource::LegacyRoot { path: p, .. } => p,
        }
    }

    pub fn display_relative(&self, workspace_root: &Path) -> String {
        self.path()
            .strip_prefix(workspace_root)
            .unwrap_or_else(|_| self.path())
            .to_string_lossy()
            .into_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    pub workspace_root: PathBuf,
    pub source: ConfigSource,
    pub config: ConfigV5,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationResult {
    pub workspace_root: PathBuf,
    pub source_path: PathBuf,
    pub source_version: String,
    pub target_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub already_v5: bool,
    pub wrote_files: bool,
    pub preview_toml: String,
    pub config: ConfigV5,
}

fn normalize_start_dir(start_dir: &Path) -> Result<PathBuf, CoreError> {
    let resolved = if start_dir.exists() {
        fs::canonicalize(start_dir)?
    } else if start_dir.is_absolute() {
        start_dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(start_dir)
    };
    if resolved.is_file() {
        Ok(resolved.parent().map(Path::to_path_buf).unwrap_or(resolved))
    } else {
        Ok(resolved)
    }
}

/// Walks upward from `start_dir` to find `.mgit/config.toml` or a legacy `mgit` root `config.toml`.
pub fn discover_config(start_dir: &Path) -> Result<(PathBuf, ConfigSource), CoreError> {
    let start = normalize_start_dir(start_dir)?;
    for dir in start.ancestors() {
        let dot_mgit = dir.join(".mgit").join("config.toml");
        if dot_mgit.is_file() {
            return Ok((dir.to_path_buf(), ConfigSource::DotMgit(dot_mgit)));
        }

        let legacy_root = dir.join("config.toml");
        if legacy_root.is_file()
            && let Ok(raw) = fs::read_to_string(&legacy_root)
            && let Ok(table) = raw.parse::<toml::Table>()
            && let Some(legacy_version) = is_legacy_mgit_table(&table)
        {
            return Ok((
                dir.to_path_buf(),
                ConfigSource::LegacyRoot {
                    path: legacy_root,
                    legacy_version,
                },
            ));
        }
    }

    Err(CoreError::ConfigNotFound {
        start_dir: start_dir.to_path_buf(),
    })
}

/// Loads workspace config from `.mgit/config.toml` or migrates legacy V0–V4 root `config.toml`
/// purely in memory without touching disk.
pub fn load_workspace_config(start_dir: &Path) -> Result<LoadedConfig, CoreError> {
    let (workspace_root, source) = discover_config(start_dir)?;
    let path = source.path().to_path_buf();
    let raw = fs::read_to_string(&path)?;

    let table: toml::Table =
        raw.parse()
            .map_err(|err: toml::de::Error| CoreError::ConfigParse {
                path: path.clone(),
                detail: err.to_string(),
            })?;

    let config = match table.get("version") {
        None => {
            let v0: ConfigV0 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                path: path.clone(),
                detail: err.to_string(),
            })?;
            migrate_v0_to_v5(v0, &workspace_root)
        }
        Some(toml::Value::String(ver)) => match ver.as_str() {
            "V0" => {
                let v0: ConfigV0 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                    path: path.clone(),
                    detail: err.to_string(),
                })?;
                migrate_v0_to_v5(v0, &workspace_root)
            }
            "V1" => {
                let v1: ConfigV1 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                    path: path.clone(),
                    detail: err.to_string(),
                })?;
                migrate_v1_to_v5(v1, &workspace_root)
            }
            "V2" => {
                let v2: ConfigV2 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                    path: path.clone(),
                    detail: err.to_string(),
                })?;
                migrate_v2_to_v5(v2, &workspace_root)
            }
            "V3" => {
                let v3: ConfigV3 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                    path: path.clone(),
                    detail: err.to_string(),
                })?;
                migrate_v3_to_v5(v3, &workspace_root)
            }
            "V4" => {
                let v4: ConfigV4 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                    path: path.clone(),
                    detail: err.to_string(),
                })?;
                migrate_v4_to_v5(v4, &workspace_root)
            }
            other => {
                return Err(CoreError::ConfigMigration {
                    detail: format!("unsupported legacy config version `{other}`"),
                });
            }
        },
        Some(toml::Value::Integer(5)) => {
            let v5: ConfigV5 = toml::from_str(&raw).map_err(|err| CoreError::ConfigParse {
                path: path.clone(),
                detail: err.to_string(),
            })?;
            if v5.version != CONFIG_V5_VERSION {
                return Err(CoreError::ConfigMigration {
                    detail: format!("unexpected config version {}", v5.version),
                });
            }
            v5
        }
        Some(other) => {
            return Err(CoreError::ConfigMigration {
                detail: format!("unsupported config version `{other}`"),
            });
        }
    };

    Ok(LoadedConfig {
        workspace_root,
        source,
        config,
    })
}

/// Atomically serializes and writes a V5 config file via `<path>.tmp.<pid>` + `sync_all` + `rename`.
pub fn save_v5_atomic(path: &Path, config: &ConfigV5) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let rendered = toml::to_string_pretty(config).map_err(|err| CoreError::ConfigParse {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;

    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    Ok(())
}

/// Persists updated `[state]` back to `.mgit/config.toml` ONLY when the workspace is already V5.
/// Legacy root `config.toml` files are never modified implicitly.
pub fn save_state_if_v5(loaded: &LoadedConfig) -> Result<bool, CoreError> {
    match &loaded.source {
        ConfigSource::DotMgit(path) => {
            save_v5_atomic(path, &loaded.config)?;
            Ok(true)
        }
        ConfigSource::LegacyRoot { .. } => Ok(false),
    }
}

/// Previews or executes migration from legacy root `config.toml` to `.mgit/config.toml` (V5).
pub fn migrate_legacy_config(start_dir: &Path, write: bool) -> Result<MigrationResult, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let target_path = loaded.workspace_root.join(".mgit").join("config.toml");
    let preview_toml =
        toml::to_string_pretty(&loaded.config).map_err(|err| CoreError::ConfigParse {
            path: target_path.clone(),
            detail: err.to_string(),
        })?;

    match loaded.source {
        ConfigSource::DotMgit(source_path) => Ok(MigrationResult {
            workspace_root: loaded.workspace_root,
            source_path,
            source_version: "V5".to_string(),
            target_path,
            backup_path: None,
            already_v5: true,
            wrote_files: false,
            preview_toml,
            config: loaded.config,
        }),
        ConfigSource::LegacyRoot {
            path: source_path,
            legacy_version,
        } => {
            let backup_path = loaded.workspace_root.join("config.toml.bak");
            let mut wrote_files = false;
            if write {
                save_v5_atomic(&target_path, &loaded.config)?;
                if fs::rename(&source_path, &backup_path).is_err() {
                    fs::copy(&source_path, &backup_path)?;
                    fs::remove_file(&source_path)?;
                }
                wrote_files = true;
            }
            Ok(MigrationResult {
                workspace_root: loaded.workspace_root,
                source_path,
                source_version: legacy_version,
                target_path,
                backup_path: Some(backup_path),
                already_v5: false,
                wrote_files,
                preview_toml,
                config: loaded.config,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discover_skips_unrelated_config_toml_and_finds_parent_dot_mgit() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let nested = root.join("sub").join("deep");
        fs::create_dir_all(&nested).expect("mkdir");

        // Write an unrelated app config.toml in nested dir.
        fs::write(
            root.join("sub").join("config.toml"),
            "[server]\nhost = \"127.0.0.1\"\nport = 8080\n",
        )
        .expect("write unrelated");

        let v5 = ConfigV5::default();
        let dot_mgit = root.join(".mgit").join("config.toml");
        save_v5_atomic(&dot_mgit, &v5).expect("save v5");

        let (ws_root, source) = discover_config(&nested).expect("discover");
        assert_eq!(ws_root, root);
        assert_eq!(source, ConfigSource::DotMgit(dot_mgit));
    }

    #[test]
    fn save_state_if_v5_never_modifies_legacy_root_config() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let legacy_path = root.join("config.toml");
        let original = "version = \"V4\"\nproject_dir = \"/tmp/x\"\nmodules = [\".\"]\nmain = \"main\"\nprod = \"main\"\nprotected = [\"main\"]\nused_branches = []\n";
        fs::write(&legacy_path, original).expect("write legacy");

        let mut loaded = load_workspace_config(&root).expect("load legacy");
        loaded.config.state.record_used_branch("feature/new");
        let saved = save_state_if_v5(&loaded).expect("save_state_if_v5");
        assert!(!saved);
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("read legacy"),
            original
        );
        assert!(!root.join(".mgit").exists());
    }
}
