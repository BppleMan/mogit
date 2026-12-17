pub mod legacy;
pub mod migrate;
pub mod v5;

pub use legacy::{ConfigV0, ConfigV1, ConfigV2, ConfigV3, ConfigV4};
pub use migrate::{
    derive_unique_repo_name, is_legacy_mogit_table, migrate_v0_to_v5, migrate_v1_to_v5,
    migrate_v2_to_v5, migrate_v3_to_v5, migrate_v4_to_v5,
};
pub use v5::{
    CONFIG_V5_VERSION, ConfigV5, DirtyWorktreePolicy, FlowConfig, FlowStep, MergeEditorPolicy,
    MergeStrategy, MissingBranchPolicy, NoTreeChangePolicy, PoliciesConfig, ProfileConfig,
    PushNoopPolicy, RejectedPushPolicy, RepoConfig, RestorePolicy, StateConfig, WorkspaceConfig,
};

use crate::CoreError;
use crate::fs_util::write_atomic;
use crate::lock::{MigrateLock, WorkspaceLock};
use crate::workspace_paths::{config_path, legacy_root_config_path};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigSource {
    DotMogit(PathBuf),
    LegacyRoot {
        path: PathBuf,
        legacy_version: String,
    },
}

impl ConfigSource {
    pub fn path(&self) -> &Path {
        match self {
            ConfigSource::DotMogit(p) | ConfigSource::LegacyRoot { path: p, .. } => p,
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

/// Walks upward from `start_dir` to find `.mogit/config.toml` or a verified legacy `mogit` root `config.toml`.
pub fn discover_config(start_dir: &Path) -> Result<(PathBuf, ConfigSource), CoreError> {
    let start = normalize_start_dir(start_dir)?;
    for dir in start.ancestors() {
        let dot_mogit = config_path(dir);
        if dot_mogit.is_file() {
            return Ok((dir.to_path_buf(), ConfigSource::DotMogit(dot_mogit)));
        }

        let legacy_root = legacy_root_config_path(dir);
        if legacy_root.is_file()
            && let Ok(raw) = fs::read_to_string(&legacy_root)
            && let Ok(table) = raw.parse::<toml::Table>()
            && let Some(legacy_version) = is_legacy_mogit_table(&table)
        {
            return Ok((
                dir.to_path_buf(),
                ConfigSource::LegacyRoot {
                    path: legacy_root,
                    legacy_version,
                },
            ));
        }

        // Re-check `.mogit/config.toml` in case a concurrent `mogit` invocation completed
        // automatic legacy migration while `legacy_root` was being inspected.
        if dot_mogit.is_file() {
            return Ok((dir.to_path_buf(), ConfigSource::DotMogit(dot_mogit)));
        }
    }

    Err(CoreError::ConfigNotFound {
        start_dir: start_dir.to_path_buf(),
    })
}

fn parse_config_from_raw(
    path: &Path,
    raw: &str,
    workspace_root: &Path,
) -> Result<ConfigV5, CoreError> {
    let table: toml::Table =
        raw.parse()
            .map_err(|err: toml::de::Error| CoreError::ConfigParse {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;

    let config = match table.get("version") {
        None => {
            let v0: ConfigV0 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;
            migrate_v0_to_v5(v0, workspace_root)
        }
        Some(toml::Value::String(ver)) => match ver.as_str() {
            "V0" => {
                let v0: ConfigV0 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
                migrate_v0_to_v5(v0, workspace_root)
            }
            "V1" => {
                let v1: ConfigV1 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
                migrate_v1_to_v5(v1, workspace_root)
            }
            "V2" => {
                let v2: ConfigV2 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
                migrate_v2_to_v5(v2, workspace_root)
            }
            "V3" => {
                let v3: ConfigV3 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
                migrate_v3_to_v5(v3, workspace_root)
            }
            "V4" => {
                let v4: ConfigV4 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    detail: err.to_string(),
                })?;
                migrate_v4_to_v5(v4, workspace_root)
            }
            other => {
                return Err(CoreError::ConfigMigration {
                    detail: format!("unsupported legacy config version `{other}`"),
                });
            }
        },
        Some(toml::Value::Integer(5)) => {
            let v5: ConfigV5 = toml::from_str(raw).map_err(|err| CoreError::ConfigParse {
                path: path.to_path_buf(),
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

    Ok(config)
}

fn remove_verified_legacy_file_if_present(path: &Path) -> Result<(), CoreError> {
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CoreError::Io(err)),
    };
    if let Ok(table) = raw.parse::<toml::Table>()
        && is_legacy_mogit_table(&table).is_some()
    {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CoreError::Io(err)),
        }
    }
    Ok(())
}

/// Loads workspace config from `.mogit/config.toml`, automatically migrating a verified legacy
/// V0–V4 root `config.toml` to `.mogit/config.toml` and deleting the legacy root `config.toml`
/// (with zero `.bak` residue) under `.mogit/lock`.
pub fn load_workspace_config(start_dir: &Path) -> Result<LoadedConfig, CoreError> {
    load_workspace_config_with_mode(start_dir, false)
}

/// Loads workspace config with explicit `dry_run` control:
/// - `dry_run == false`: performs locked atomic V0–V4 -> `.mogit/config.toml` migration and removes old `config.toml`.
/// - `dry_run == true`: migrates V0–V4 purely in memory with strictly zero disk writes or directory creation.
pub fn load_workspace_config_with_mode(
    start_dir: &Path,
    dry_run: bool,
) -> Result<LoadedConfig, CoreError> {
    let (workspace_root, source) = discover_config(start_dir)?;
    match source {
        ConfigSource::DotMogit(dot_mogit_path) => {
            let raw = fs::read_to_string(&dot_mogit_path)?;
            let config = parse_config_from_raw(&dot_mogit_path, &raw, &workspace_root)?;
            Ok(LoadedConfig {
                workspace_root,
                source: ConfigSource::DotMogit(dot_mogit_path),
                config,
            })
        }
        ConfigSource::LegacyRoot {
            path: legacy_path,
            legacy_version,
        } => {
            let dot_mogit_path = config_path(&workspace_root);
            if dry_run {
                match fs::read_to_string(&legacy_path) {
                    Ok(raw) => {
                        let config = parse_config_from_raw(&legacy_path, &raw, &workspace_root)?;
                        return Ok(LoadedConfig {
                            workspace_root,
                            source: ConfigSource::LegacyRoot {
                                path: legacy_path,
                                legacy_version,
                            },
                            config,
                        });
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::NotFound
                            && dot_mogit_path.is_file() =>
                    {
                        let raw = fs::read_to_string(&dot_mogit_path)?;
                        let config = parse_config_from_raw(&dot_mogit_path, &raw, &workspace_root)?;
                        return Ok(LoadedConfig {
                            workspace_root,
                            source: ConfigSource::DotMogit(dot_mogit_path),
                            config,
                        });
                    }
                    Err(err) => return Err(CoreError::Io(err)),
                }
            }

            WorkspaceLock::check_unlocked_if_exists(&workspace_root)?;
            let _migrate_lock = MigrateLock::acquire_blocking(&workspace_root)?;

            // Double-check under lock: another concurrent `mogit` invocation may have just finished migrating.
            if dot_mogit_path.is_file() {
                let v5_raw = fs::read_to_string(&dot_mogit_path)?;
                let config = parse_config_from_raw(&dot_mogit_path, &v5_raw, &workspace_root)?;
                remove_verified_legacy_file_if_present(&legacy_path)?;
                return Ok(LoadedConfig {
                    workspace_root,
                    source: ConfigSource::DotMogit(dot_mogit_path),
                    config,
                });
            }

            let raw = fs::read_to_string(&legacy_path)?;
            let config = parse_config_from_raw(&legacy_path, &raw, &workspace_root)?;
            save_v5_atomic(&dot_mogit_path, &config)?;
            match fs::remove_file(&legacy_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(CoreError::Io(err)),
            }

            Ok(LoadedConfig {
                workspace_root,
                source: ConfigSource::DotMogit(dot_mogit_path),
                config,
            })
        }
    }
}

/// Atomically serializes and writes a V5 config file via `<path>.tmp.<pid>.<seq>` + `sync_all` + `rename`.
pub fn save_v5_atomic(path: &Path, config: &ConfigV5) -> Result<(), CoreError> {
    let rendered = toml::to_string_pretty(config).map_err(|err| CoreError::ConfigParse {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    write_atomic(path, rendered.as_bytes())
}

/// Persists updated `[state]` back to `.mogit/config.toml` ONLY when the workspace source is V5
/// (`ConfigSource::DotMogit`). In-memory `--dry-run` legacy loads (`ConfigSource::LegacyRoot`)
/// never write to disk.
pub fn save_state_if_v5(loaded: &LoadedConfig) -> Result<bool, CoreError> {
    match &loaded.source {
        ConfigSource::DotMogit(path) => {
            save_v5_atomic(path, &loaded.config)?;
            Ok(true)
        }
        ConfigSource::LegacyRoot { .. } => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discover_skips_unrelated_config_toml_and_finds_parent_dot_mogit() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let nested = root.join("sub").join("deep");
        fs::create_dir_all(&nested).expect("mkdir");

        // Write an unrelated app config.toml in nested dir.
        let app_cfg = root.join("sub").join("config.toml");
        let app_content = "[server]\nhost = \"127.0.0.1\"\nport = 8080\n";
        fs::write(&app_cfg, app_content).expect("write unrelated");

        let v5 = ConfigV5::default();
        let dot_mogit = root.join(".mogit").join("config.toml");
        save_v5_atomic(&dot_mogit, &v5).expect("save v5");

        let (ws_root, source) = discover_config(&nested).expect("discover");
        assert_eq!(ws_root, root);
        assert_eq!(source, ConfigSource::DotMogit(dot_mogit));
        assert_eq!(
            fs::read_to_string(&app_cfg).expect("unrelated intact"),
            app_content
        );
    }

    #[test]
    fn dry_run_mode_never_touches_disk_while_normal_load_auto_migrates_and_deletes_legacy_config() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let legacy_path = root.join("config.toml");
        let original = "version = \"V4\"\nproject_dir = \"/tmp/x\"\nmodules = [\".\"]\nmain = \"main\"\nprod = \"prod\"\nprotected = [\"main\", \"prod\"]\nused_branches = [\"feat/a\"]\n";
        fs::write(&legacy_path, original).expect("write legacy");

        // 1. `dry_run == true` migrates purely in memory with zero disk changes.
        let mut dry_loaded =
            load_workspace_config_with_mode(&root, true).expect("load legacy dry-run");
        assert!(matches!(dry_loaded.source, ConfigSource::LegacyRoot { .. }));
        dry_loaded.config.state.record_used_branch("feature/new");
        let saved = save_state_if_v5(&dry_loaded).expect("save_state_if_v5");
        assert!(!saved);
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("read legacy"),
            original
        );
        assert!(!root.join(".mogit").exists());

        // 2. Normal `load_workspace_config` atomically writes `.mogit/config.toml`, removes `config.toml`,
        //    creates zero `config.toml.bak`, and enables V5 `[state]` persistence immediately.
        let mut migrated = load_workspace_config(&root).expect("auto-migrate legacy");
        assert_eq!(
            migrated.source,
            ConfigSource::DotMogit(root.join(".mogit").join("config.toml"))
        );
        assert!(!legacy_path.exists());
        assert!(!root.join("config.toml.bak").exists());
        assert!(root.join(".mogit/config.toml").is_file());
        assert_eq!(migrated.config.flows["prod"].steps[0].from, "main");
        assert_eq!(migrated.config.flows["prod"].steps[0].to, "prod");
        assert_eq!(migrated.config.state.used_branches, vec!["feat/a"]);

        migrated.config.state.record_used_branch("feat/b");
        assert!(save_state_if_v5(&migrated).expect("save v5 state"));
        let reloaded = load_workspace_config(&root).expect("reload v5");
        assert_eq!(
            reloaded.config.state.used_branches,
            vec!["feat/b", "feat/a"]
        );
    }

    #[test]
    fn concurrent_parallel_opens_of_v4_workspace_succeed_without_race_errors() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let legacy_path = root.join("config.toml");
        let original = "version = \"V4\"\nproject_dir = \"/tmp/x\"\nmodules = [\"alpha\", \"beta\"]\nmain = \"master\"\nprod = \"prod\"\nprotected = [\"master\", \"prod\"]\nused_branches = [\"feat/x\"]\n";
        fs::write(&legacy_path, original).expect("write legacy");

        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                handles.push(s.spawn(|| {
                    barrier.wait();
                    load_workspace_config(&root)
                }));
            }
            for h in handles {
                let loaded = h.join().expect("thread join").expect("parallel open ok");
                assert_eq!(
                    loaded.source,
                    ConfigSource::DotMogit(root.join(".mogit").join("config.toml"))
                );
                assert_eq!(loaded.config.repos.len(), 2);
                assert_eq!(loaded.config.flows["prod"].steps[0].to, "prod");
            }
        });

        assert!(!legacy_path.exists());
        assert!(!root.join("config.toml.bak").exists());
        assert!(root.join(".mogit/config.toml").is_file());
    }
}
