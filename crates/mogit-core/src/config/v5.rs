use crate::RecentList;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const CONFIG_V5_VERSION: u32 = 5;
pub const MAX_USED_BRANCHES: usize = 30;

fn default_version() -> u32 {
    CONFIG_V5_VERSION
}

fn default_profile_name() -> String {
    "default".to_string()
}

fn default_remote_name() -> String {
    "origin".to_string()
}

fn default_main_branch() -> String {
    "master".to_string()
}

fn default_true() -> bool {
    true
}

fn default_concurrency() -> usize {
    4
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV5 {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub policies: PoliciesConfig,
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileConfig>,
    #[serde(default)]
    pub flows: BTreeMap<String, FlowConfig>,
    #[serde(default)]
    pub state: StateConfig,
}

impl Default for ConfigV5 {
    fn default() -> Self {
        Self {
            version: CONFIG_V5_VERSION,
            workspace: WorkspaceConfig::default(),
            policies: PoliciesConfig::default(),
            repos: Vec::new(),
            profiles: BTreeMap::new(),
            flows: BTreeMap::new(),
            state: StateConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    #[serde(default = "default_profile_name")]
    pub default_profile: String,
    #[serde(default = "default_remote_name")]
    pub default_remote: String,
    #[serde(default = "default_main_branch")]
    pub main: String,
    #[serde(default)]
    pub protected: Vec<String>,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            default_profile: default_profile_name(),
            default_remote: default_remote_name(),
            main: default_main_branch(),
            protected: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingBranchPolicy {
    #[default]
    Skip,
    Fail,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirtyWorktreePolicy {
    #[default]
    Fail,
    Stash,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    #[default]
    NoFf,
    Ff,
    FfOnly,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoTreeChangePolicy {
    #[default]
    WarnSkip,
    Merge,
    Fail,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushNoopPolicy {
    #[default]
    OnlyIfAhead,
    Always,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectedPushPolicy {
    #[default]
    RebaseMergesOnce,
    Fail,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeEditorPolicy {
    #[default]
    None,
    Interactive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestorePolicy {
    #[default]
    Original,
    Source,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoliciesConfig {
    #[serde(default)]
    pub missing_branch: MissingBranchPolicy,
    #[serde(default)]
    pub dirty_worktree: DirtyWorktreePolicy,
    #[serde(default)]
    pub merge_strategy: MergeStrategy,
    #[serde(default = "default_true")]
    pub no_worktree_merge: bool,
    #[serde(default)]
    pub no_tree_change: NoTreeChangePolicy,
    #[serde(default)]
    pub push_noop: PushNoopPolicy,
    #[serde(default)]
    pub rejected_push: RejectedPushPolicy,
    #[serde(default)]
    pub merge_editor: MergeEditorPolicy,
    #[serde(default)]
    pub restore: RestorePolicy,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default)]
    pub tier_delay_secs: u64,
}

impl Default for PoliciesConfig {
    fn default() -> Self {
        Self {
            missing_branch: MissingBranchPolicy::default(),
            dirty_worktree: DirtyWorktreePolicy::default(),
            merge_strategy: MergeStrategy::default(),
            no_worktree_merge: default_true(),
            no_tree_change: NoTreeChangePolicy::default(),
            push_noop: PushNoopPolicy::default(),
            rejected_push: RejectedPushPolicy::default(),
            merge_editor: MergeEditorPolicy::default(),
            restore: RestorePolicy::default(),
            concurrency: default_concurrency(),
            tier_delay_secs: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub push_tier: Option<u32>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileConfig {
    #[serde(default)]
    pub include_tags: Vec<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default)]
    pub include_repos: Vec<String>,
    #[serde(default)]
    pub exclude_repos: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowConfig {
    #[serde(default)]
    pub steps: Vec<FlowStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStep {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateConfig {
    #[serde(default)]
    pub used_branches: Vec<String>,
    #[serde(default)]
    pub last_source: Option<String>,
    #[serde(default)]
    pub last_target: Option<String>,
    #[serde(default)]
    pub last_profile: Option<String>,
}

impl StateConfig {
    pub fn record_used_branch(&mut self, branch: &str) {
        let trimmed = branch.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut recent = RecentList::from_mru(MAX_USED_BRANCHES, self.used_branches.drain(..));
        recent.push(trimmed.to_string());
        self.used_branches = recent.into_vec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_defaults_match_spec() {
        let policies = PoliciesConfig::default();
        assert_eq!(policies.missing_branch, MissingBranchPolicy::Skip);
        assert_eq!(policies.dirty_worktree, DirtyWorktreePolicy::Fail);
        assert_eq!(policies.merge_strategy, MergeStrategy::NoFf);
        assert!(policies.no_worktree_merge);
        assert_eq!(policies.no_tree_change, NoTreeChangePolicy::WarnSkip);
        assert_eq!(policies.push_noop, PushNoopPolicy::OnlyIfAhead);
        assert_eq!(policies.rejected_push, RejectedPushPolicy::RebaseMergesOnce);
        assert_eq!(policies.merge_editor, MergeEditorPolicy::None);
        assert_eq!(policies.restore, RestorePolicy::Original);
        assert_eq!(policies.concurrency, 4);
        assert_eq!(policies.tier_delay_secs, 0);
    }

    #[test]
    fn state_config_records_mru_and_caps_at_30() {
        let mut state = StateConfig::default();
        for i in 0..35 {
            state.record_used_branch(&format!("feat/{i}"));
        }
        assert_eq!(state.used_branches.len(), MAX_USED_BRANCHES);
        assert_eq!(state.used_branches[0], "feat/34");

        state.record_used_branch("feat/20");
        assert_eq!(state.used_branches.len(), MAX_USED_BRANCHES);
        assert_eq!(state.used_branches[0], "feat/20");
        assert_eq!(
            state
                .used_branches
                .iter()
                .filter(|b| b.as_str() == "feat/20")
                .count(),
            1
        );
    }
}
