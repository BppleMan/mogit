use crate::CoreError;
use crate::config::{LoadedConfig, RepoConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRepo {
    pub config: RepoConfig,
    pub abs_path: PathBuf,
    pub effective_push_tier: u32,
    pub remote: String,
    pub default_branch: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFilter {
    pub profile: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    Visiting,
    Visited(u32),
}

/// Returns the display name of the active profile for `WorkspaceSummary`.
pub fn active_profile_name(loaded: &LoadedConfig, filter: &RepoFilter) -> String {
    if let Some(profile) = &filter.profile {
        profile.clone()
    } else if !loaded.config.workspace.default_profile.is_empty() {
        loaded.config.workspace.default_profile.clone()
    } else {
        "default".to_string()
    }
}

/// Resolves DAG-derived `push_tier` values, applies profile / `--repos` / `--exclude` filters,
/// and returns selected repositories sorted deterministically by `(effective_push_tier, original_index)`.
pub fn select_repos(
    loaded: &LoadedConfig,
    filter: &RepoFilter,
) -> Result<Vec<SelectedRepo>, CoreError> {
    let repos = &loaded.config.repos;
    let mut name_to_idx: HashMap<&str, usize> = HashMap::with_capacity(repos.len());
    for (idx, repo) in repos.iter().enumerate() {
        if name_to_idx.insert(repo.name.as_str(), idx).is_some() {
            return Err(CoreError::InvalidArguments {
                detail: format!("duplicate repository name `{}` in config", repo.name),
            });
        }
    }

    // Compute effective push_tier for every configured repo via DFS with cycle detection.
    let mut states = vec![VisitState::Unvisited; repos.len()];
    let mut tiers = vec![0u32; repos.len()];
    for (idx, tier_slot) in tiers.iter_mut().enumerate() {
        *tier_slot = compute_tier(idx, repos, &name_to_idx, &mut states)?;
    }

    // Validate explicit `--repos` names against configured repositories.
    let explicit_repos: HashSet<&str> = filter.repos.iter().map(String::as_str).collect();
    for requested in &filter.repos {
        if !name_to_idx.contains_key(requested.as_str()) {
            return Err(CoreError::InvalidArguments {
                detail: format!("unknown repository `{requested}` in --repos filter"),
            });
        }
    }

    // Resolve profile filter (skipped when `--repos` is explicitly specified without `--profile`).
    let profile_cfg = if let Some(profile_name) = &filter.profile {
        let cfg = loaded.config.profiles.get(profile_name).ok_or_else(|| {
            CoreError::InvalidArguments {
                detail: format!("unknown profile `{profile_name}`"),
            }
        })?;
        Some(cfg)
    } else if explicit_repos.is_empty() {
        loaded
            .config
            .profiles
            .get(&loaded.config.workspace.default_profile)
    } else {
        None
    };

    let excluded_repos: HashSet<&str> = filter.exclude.iter().map(String::as_str).collect();

    let mut selected_with_order: Vec<(u32, usize, SelectedRepo)> = Vec::new();
    for (idx, repo) in repos.iter().enumerate() {
        if let Some(profile) = profile_cfg {
            let has_includes =
                !profile.include_tags.is_empty() || !profile.include_repos.is_empty();
            let included = if has_includes {
                repo.tags.iter().any(|t| profile.include_tags.contains(t))
                    || profile.include_repos.iter().any(|r| r == &repo.name)
            } else {
                true
            };
            if !included {
                continue;
            }
            let excluded_by_profile = repo.tags.iter().any(|t| profile.exclude_tags.contains(t))
                || profile.exclude_repos.iter().any(|r| r == &repo.name);
            if excluded_by_profile {
                continue;
            }
        }

        if !explicit_repos.is_empty() && !explicit_repos.contains(repo.name.as_str()) {
            continue;
        }
        if excluded_repos.contains(repo.name.as_str()) {
            continue;
        }

        let abs_path = if repo.path.is_absolute() {
            repo.path.clone()
        } else {
            loaded.workspace_root.join(&repo.path)
        };
        let remote = repo
            .remote
            .clone()
            .unwrap_or_else(|| loaded.config.workspace.default_remote.clone());
        let default_branch = repo
            .default_branch
            .clone()
            .unwrap_or_else(|| loaded.config.workspace.main.clone());

        selected_with_order.push((
            tiers[idx],
            idx,
            SelectedRepo {
                config: repo.clone(),
                abs_path,
                effective_push_tier: tiers[idx],
                remote,
                default_branch,
            },
        ));
    }

    selected_with_order.sort_by_key(|(tier, orig_idx, _)| (*tier, *orig_idx));
    Ok(selected_with_order
        .into_iter()
        .map(|(_, _, repo)| repo)
        .collect())
}

fn compute_tier(
    idx: usize,
    repos: &[RepoConfig],
    name_to_idx: &HashMap<&str, usize>,
    states: &mut [VisitState],
) -> Result<u32, CoreError> {
    match states[idx] {
        VisitState::Visited(tier) => return Ok(tier),
        VisitState::Visiting => {
            return Err(CoreError::InvalidArguments {
                detail: format!(
                    "dependency cycle detected involving repository `{}`",
                    repos[idx].name
                ),
            });
        }
        VisitState::Unvisited => {}
    }

    states[idx] = VisitState::Visiting;

    let mut derived = repos[idx].push_tier.unwrap_or(0);
    for dep_name in &repos[idx].depends_on {
        let Some(&dep_idx) = name_to_idx.get(dep_name.as_str()) else {
            return Err(CoreError::InvalidArguments {
                detail: format!(
                    "repository `{}` depends on unknown repository `{dep_name}`",
                    repos[idx].name
                ),
            });
        };
        let dep_tier = compute_tier(dep_idx, repos, name_to_idx, states)?;
        derived = derived.max(dep_tier.saturating_add(1));
    }

    states[idx] = VisitState::Visited(derived);
    Ok(derived)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigSource, ConfigV5, ProfileConfig};
    use std::collections::BTreeMap;

    fn loaded_with_repos(repos: Vec<RepoConfig>) -> LoadedConfig {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "default".to_string(),
            ProfileConfig {
                include_tags: vec!["default".to_string()],
                ..Default::default()
            },
        );
        LoadedConfig {
            workspace_root: PathBuf::from("/ws"),
            source: ConfigSource::DotMgit(PathBuf::from("/ws/.mgit/config.toml")),
            config: ConfigV5 {
                repos,
                profiles,
                ..Default::default()
            },
        }
    }

    fn repo(name: &str, tier: Option<u32>, deps: &[&str], tags: &[&str]) -> RepoConfig {
        RepoConfig {
            name: name.to_string(),
            path: PathBuf::from(name),
            tags: tags.iter().map(|t| (*t).to_string()).collect(),
            push_tier: tier,
            depends_on: deps.iter().map(|d| (*d).to_string()).collect(),
            default_branch: None,
            remote: None,
        }
    }

    #[test]
    fn derives_tiers_from_depends_on_and_sorts_deterministically() {
        let loaded = loaded_with_repos(vec![
            repo("app", None, &["service"], &["default"]),
            repo("service", Some(1), &["core"], &["default"]),
            repo("core", None, &[], &["default"]),
            repo("cli", Some(5), &["core"], &["default"]),
        ]);

        let selected = select_repos(&loaded, &RepoFilter::default()).expect("select");
        let summary: Vec<(&str, u32)> = selected
            .iter()
            .map(|r| (r.config.name.as_str(), r.effective_push_tier))
            .collect();
        assert_eq!(
            summary,
            vec![("core", 0), ("service", 1), ("app", 2), ("cli", 5)]
        );
    }

    #[test]
    fn rejects_dependency_cycles_and_unknown_dependencies() {
        let cyclic = loaded_with_repos(vec![
            repo("a", None, &["b"], &["default"]),
            repo("b", None, &["a"], &["default"]),
        ]);
        assert!(matches!(
            select_repos(&cyclic, &RepoFilter::default()),
            Err(CoreError::InvalidArguments { .. })
        ));

        let unknown = loaded_with_repos(vec![repo("a", None, &["missing"], &["default"])]);
        assert!(matches!(
            select_repos(&unknown, &RepoFilter::default()),
            Err(CoreError::InvalidArguments { .. })
        ));
    }

    #[test]
    fn applies_profile_repos_and_exclude_filters() {
        let loaded = loaded_with_repos(vec![
            repo("core", None, &[], &["default"]),
            repo("api", None, &[], &["default"]),
            repo("extra", None, &[], &["optional"]),
        ]);

        let default_sel = select_repos(&loaded, &RepoFilter::default()).expect("default");
        assert_eq!(
            default_sel
                .iter()
                .map(|r| r.config.name.as_str())
                .collect::<Vec<_>>(),
            vec!["core", "api"]
        );

        let filtered = select_repos(
            &loaded,
            &RepoFilter {
                profile: None,
                repos: vec!["extra".to_string(), "core".to_string()],
                exclude: vec!["core".to_string()],
            },
        )
        .expect("explicit repos");
        assert_eq!(
            filtered
                .iter()
                .map(|r| r.config.name.as_str())
                .collect::<Vec<_>>(),
            vec!["extra"]
        );
    }
}
