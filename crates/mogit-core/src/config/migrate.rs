use crate::RecentList;
use crate::config::legacy::{ConfigV0, ConfigV1, ConfigV2, ConfigV3, ConfigV4};
use crate::config::v5::{
    CONFIG_V5_VERSION, ConfigV5, FlowConfig, FlowStep, MAX_USED_BRANCHES, PoliciesConfig,
    ProfileConfig, RepoConfig, StateConfig, WorkspaceConfig,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path};

pub const LEGACY_VERSIONS: &[&str] = &["V0", "V1", "V2", "V3", "V4"];

/// Checks whether a parsed root `config.toml` table carries the signature of a legacy `mogit` config.
pub fn is_legacy_mogit_table(table: &toml::Table) -> Option<String> {
    let has_modules = matches!(table.get("modules"), Some(toml::Value::Array(_)));
    if !has_modules {
        return None;
    }

    if let Some(toml::Value::String(ver)) = table.get("version")
        && LEGACY_VERSIONS.contains(&ver.as_str())
    {
        return Some(ver.clone());
    }

    let has_main_key = matches!(table.get("main_branch"), Some(toml::Value::String(_)))
        || matches!(table.get("main"), Some(toml::Value::String(_)));
    if has_main_key && table.get("version").is_none() {
        return Some("V0".to_string());
    }

    None
}

impl From<ConfigV0> for ConfigV1 {
    fn from(v0: ConfigV0) -> Self {
        Self {
            project_dir: Default::default(),
            modules: v0.modules,
            last_selected_from: v0.last_selected_from,
            last_selected_to: v0.last_selected_to,
            main_branch: v0.main_branch,
            prod_branch: v0.prod_branch,
            need_fetch_branches: Vec::new(),
            last_fetched: Vec::new(),
        }
    }
}

impl From<ConfigV1> for ConfigV2 {
    fn from(v1: ConfigV1) -> Self {
        Self {
            project_dir: v1.project_dir,
            modules: v1.modules,
            main_branch: v1.main_branch,
            prod_branch: v1.prod_branch,
            need_fetch_branches: v1.need_fetch_branches,
            last_feature: None,
            last_target: None,
        }
    }
}

impl From<ConfigV2> for ConfigV3 {
    fn from(v2: ConfigV2) -> Self {
        Self {
            project_dir: v2.project_dir,
            modules: v2.modules,
            main_branch: v2.main_branch,
            prod_branch: v2.prod_branch,
            protected_branches: v2.need_fetch_branches,
            last_feature: v2.last_feature,
            last_target: v2.last_target,
        }
    }
}

impl From<ConfigV3> for ConfigV4 {
    fn from(v3: ConfigV3) -> Self {
        Self {
            project_dir: v3.project_dir,
            modules: v3.modules,
            main: v3.main_branch,
            prod: v3.prod_branch,
            protected: v3.protected_branches,
            used_branches: Vec::new(),
            last_feature: v3.last_feature,
            last_target: v3.last_target,
        }
    }
}

pub fn migrate_v0_to_v5(v0: ConfigV0, workspace_root: &Path) -> ConfigV5 {
    let v1 = ConfigV1::from(v0);
    migrate_v1_to_v5(v1, workspace_root)
}

pub fn migrate_v1_to_v5(v1: ConfigV1, workspace_root: &Path) -> ConfigV5 {
    let v2 = ConfigV2::from(v1);
    migrate_v2_to_v5(v2, workspace_root)
}

pub fn migrate_v2_to_v5(v2: ConfigV2, workspace_root: &Path) -> ConfigV5 {
    let v3 = ConfigV3::from(v2);
    migrate_v3_to_v5(v3, workspace_root)
}

pub fn migrate_v3_to_v5(v3: ConfigV3, workspace_root: &Path) -> ConfigV5 {
    let v4 = ConfigV4::from(v3);
    migrate_v4_to_v5(v4, workspace_root)
}

pub fn migrate_v4_to_v5(v4: ConfigV4, workspace_root: &Path) -> ConfigV5 {
    let main = if v4.main.trim().is_empty() {
        "master".to_string()
    } else {
        v4.main.trim().to_string()
    };

    let mut protected = Vec::new();
    let mut seen_protected = HashSet::new();
    for branch in v4.protected {
        let trimmed = branch.trim();
        if !trimmed.is_empty() && seen_protected.insert(trimmed.to_string()) {
            protected.push(trimmed.to_string());
        }
    }

    let mut used_names = HashSet::new();
    let mut repos = Vec::with_capacity(v4.modules.len());
    for module_path in v4.modules {
        let name = derive_unique_repo_name(&module_path, workspace_root, &mut used_names);
        repos.push(RepoConfig {
            name,
            path: module_path,
            tags: vec!["default".to_string()],
            push_tier: None,
            depends_on: Vec::new(),
            default_branch: None,
            remote: None,
        });
    }

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "default".to_string(),
        ProfileConfig {
            include_tags: vec!["default".to_string()],
            exclude_tags: Vec::new(),
            include_repos: Vec::new(),
            exclude_repos: Vec::new(),
        },
    );

    let mut flows = BTreeMap::new();
    let prod = v4.prod.trim();
    if !prod.is_empty() && prod != main {
        flows.insert(
            "prod".to_string(),
            FlowConfig {
                steps: vec![FlowStep {
                    from: main.clone(),
                    to: prod.to_string(),
                }],
            },
        );
    }

    let used_branches = RecentList::from_mru(
        MAX_USED_BRANCHES,
        v4.used_branches
            .into_iter()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty()),
    )
    .into_vec();

    let last_source = v4
        .last_feature
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let last_target = v4
        .last_target
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    ConfigV5 {
        version: CONFIG_V5_VERSION,
        workspace: WorkspaceConfig {
            default_profile: "default".to_string(),
            default_remote: "origin".to_string(),
            main,
            protected,
        },
        policies: PoliciesConfig::default(),
        repos,
        profiles,
        flows,
        state: StateConfig {
            used_branches,
            last_source,
            last_target,
            last_profile: Some("default".to_string()),
        },
    }
}

/// Derives a clean, unique repository name from a relative module path without performing any IO.
pub fn derive_unique_repo_name(
    module_path: &Path,
    workspace_root: &Path,
    used: &mut HashSet<String>,
) -> String {
    let normal_parts: Vec<String> = module_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => {
                let s = os.to_string_lossy().trim().to_string();
                if s.is_empty() { None } else { Some(s) }
            }
            _ => None,
        })
        .collect();

    let base = if normal_parts.is_empty() {
        workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("root")
            .to_string()
    } else {
        normal_parts
            .last()
            .cloned()
            .unwrap_or_else(|| "repo".to_string())
    };

    if used.insert(base.clone()) {
        return base;
    }

    if normal_parts.len() > 1 {
        let joined = normal_parts.join("-");
        if used.insert(joined.clone()) {
            return joined;
        }
    }

    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pure_migration_v0_with_empty_modules_never_panics() {
        let v0 = ConfigV0 {
            modules: Vec::new(),
            last_selected_from: 0,
            last_selected_to: 0,
            main_branch: "master".to_string(),
            prod_branch: "prod".to_string(),
        };
        let v5 = migrate_v0_to_v5(v0, Path::new("/ws/demo"));
        assert_eq!(v5.version, 5);
        assert!(v5.repos.is_empty());
        assert_eq!(v5.workspace.main, "master");
        assert_eq!(v5.flows["prod"].steps.len(), 1);
        assert_eq!(v5.flows["prod"].steps[0].from, "master");
        assert_eq!(v5.flows["prod"].steps[0].to, "prod");
    }

    #[test]
    fn migration_disambiguates_duplicate_module_basenames_and_dot_root() {
        let v4 = ConfigV4 {
            project_dir: PathBuf::from("/ignored/path"),
            modules: vec![
                PathBuf::from("."),
                PathBuf::from("services/api"),
                PathBuf::from("tools/api"),
                PathBuf::from("tools/api"),
            ],
            main: "main".to_string(),
            prod: "main".to_string(),
            protected: vec!["main".to_string(), "main".to_string()],
            used_branches: vec![
                "feat/a".to_string(),
                "feat/b".to_string(),
                "feat/a".to_string(),
            ],
            last_feature: Some("feat/a".to_string()),
            last_target: Some("main".to_string()),
        };

        let v5 = migrate_v4_to_v5(v4, Path::new("/tmp/my-workspace"));
        let names: Vec<&str> = v5.repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["my-workspace", "api", "tools-api", "api-2"]);
        assert!(v5.flows.is_empty(), "prod == main must not synthesize flow");
        assert_eq!(v5.workspace.protected, vec!["main"]);
        assert_eq!(v5.state.used_branches, vec!["feat/a", "feat/b"]);
    }
}
