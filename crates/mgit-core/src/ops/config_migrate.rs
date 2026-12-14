use crate::CoreError;
use crate::config::migrate_legacy_config;
use crate::ops::{finish_report, generate_run_id};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, OverallStatus, RawCommandOutput, RepoAction, RepoReport, WorkspaceSummary,
};
use std::path::Path;

#[derive(Debug, Clone, Copy, Default)]
pub struct ConfigMigrateOptions {
    pub write: bool,
}

/// Wraps `migrate_legacy_config` into a structured `ExecutionReport`.
/// When `opts.write == false`, performs zero disk writes.
pub fn run_config_migrate(
    start_dir: &Path,
    opts: &ConfigMigrateOptions,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let migration = migrate_legacy_config(start_dir, opts.write)?;
    let run_id = generate_run_id();

    let ws_summary = WorkspaceSummary {
        root: migration.workspace_root.clone(),
        config_source: if migration.wrote_files {
            ".mgit/config.toml".to_string()
        } else {
            migration
                .source_path
                .strip_prefix(&migration.workspace_root)
                .unwrap_or(&migration.source_path)
                .to_string_lossy()
                .into_owned()
        },
        profile: migration.config.workspace.default_profile.clone(),
        repos: Vec::new(),
        exclude: Vec::new(),
        push_hint_repos: None,
    };

    sink.emit(CoreEvent::RunStarted {
        command: "config migrate".to_string(),
        run_id: run_id.clone(),
        total_repos: migration.config.repos.len(),
    });

    let action = if migration.already_v5 {
        RepoAction::Skipped
    } else if migration.wrote_files {
        RepoAction::Ok
    } else {
        RepoAction::Planned
    };

    let rel_target = migration
        .target_path
        .strip_prefix(&migration.workspace_root)
        .unwrap_or(&migration.target_path)
        .display()
        .to_string();
    let rel_backup = migration
        .backup_path
        .as_ref()
        .map(|p| {
            p.strip_prefix(&migration.workspace_root)
                .unwrap_or(p)
                .display()
                .to_string()
        })
        .unwrap_or_default();

    let detail = if migration.already_v5 {
        "already V5 (.mgit/config.toml)".to_string()
    } else if migration.wrote_files {
        format!(
            "migrated {} -> {} (backup: {})",
            migration.source_version, rel_target, rel_backup
        )
    } else {
        format!(
            "preview {} -> {} (pass --write to apply)",
            migration.source_version, rel_target
        )
    };

    let mut repos = Vec::with_capacity(migration.config.repos.len());
    for (idx, repo_cfg) in migration.config.repos.iter().enumerate() {
        let abs_path = if repo_cfg.path.is_absolute() {
            repo_cfg.path.clone()
        } else {
            migration.workspace_root.join(&repo_cfg.path)
        };
        let mut report = RepoReport::new(
            repo_cfg.name.clone(),
            abs_path,
            repo_cfg.push_tier.unwrap_or(0),
            action,
        );
        report.detail = Some(detail.clone());
        if idx == 0 {
            report.raw_outputs.push(RawCommandOutput {
                label: "v5_config_preview".to_string(),
                command: "mgit config migrate".to_string(),
                exit_code: Some(0),
                stdout: migration.preview_toml.clone(),
                stderr: String::new(),
            });
        }
        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        repos.push(report);
    }

    let status = if migration.already_v5 || migration.wrote_files {
        OverallStatus::Succeeded
    } else {
        OverallStatus::Planned
    };

    Ok(finish_report(
        "config migrate",
        run_id,
        ws_summary,
        repos,
        Vec::new(),
        (status, 0),
        sink,
    ))
}
