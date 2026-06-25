use crate::core::command::{
    CommandStatus, DeployOutcome, GitStepOutput, MergeSummary, TargetSyncStatus,
};
use color_eyre::owo_colors::OwoColorize;
use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Attribute, Cell, Color, ContentArrangement, Table};
use console::{Alignment, pad_str, style};
use indicatif::{ProgressBar, ProgressStyle};
use std::path::Path;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DeployModuleState {
    Merged,
    Skipped,
    Conflict,
    Failed,
    Paused,
    Pushed,
    PushFailed,
}

impl DeployModuleState {
    fn label(self) -> &'static str {
        match self {
            DeployModuleState::Merged => "已合并",
            DeployModuleState::Skipped => "已跳过",
            DeployModuleState::Conflict => "冲突",
            DeployModuleState::Failed => "失败",
            DeployModuleState::Paused => "已暂停",
            DeployModuleState::Pushed => "已推送",
            DeployModuleState::PushFailed => "推送失败",
        }
    }

    fn color(self) -> Color {
        match self {
            DeployModuleState::Merged | DeployModuleState::Pushed => Color::Green,
            DeployModuleState::Skipped | DeployModuleState::Paused => Color::Yellow,
            DeployModuleState::Conflict
            | DeployModuleState::Failed
            | DeployModuleState::PushFailed => Color::Red,
        }
    }

    pub fn blocks_push(self) -> bool {
        matches!(
            self,
            DeployModuleState::Conflict
                | DeployModuleState::Failed
                | DeployModuleState::Paused
                | DeployModuleState::PushFailed
        )
    }
}

#[derive(Debug, Clone)]
pub struct DeployModuleReport {
    pub name: String,
    pub state: DeployModuleState,
    pub change: String,
    pub note: String,
    pub details: Vec<String>,
    pub steps: Vec<DeployStepReport>,
    pub raw_outputs: Vec<GitStepOutput>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DeployStepTone {
    Success,
    Warning,
    Error,
    Muted,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ModuleCommandState {
    Success,
    Skipped,
    Interrupted,
    Failed,
}

impl ModuleCommandState {
    fn label(self) -> &'static str {
        match self {
            ModuleCommandState::Success => "已完成",
            ModuleCommandState::Skipped => "已跳过",
            ModuleCommandState::Interrupted => "中断",
            ModuleCommandState::Failed => "失败",
        }
    }

    fn color(self) -> Color {
        match self {
            ModuleCommandState::Success => Color::Green,
            ModuleCommandState::Skipped => Color::Yellow,
            ModuleCommandState::Interrupted | ModuleCommandState::Failed => Color::Red,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeployStepReport {
    pub status: String,
    pub message: String,
    pub tone: DeployStepTone,
}

impl DeployStepReport {
    pub fn success(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
            tone: DeployStepTone::Success,
        }
    }

    pub fn warning(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
            tone: DeployStepTone::Warning,
        }
    }

    pub fn error(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
            tone: DeployStepTone::Error,
        }
    }

    pub fn muted(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
            tone: DeployStepTone::Muted,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModuleCommandReport {
    pub name: String,
    pub state: ModuleCommandState,
    pub result: String,
    pub note: String,
    pub steps: Vec<DeployStepReport>,
    pub raw_outputs: Vec<GitStepOutput>,
}

impl ModuleCommandReport {
    pub fn success(
        name: impl Into<String>,
        result: impl Into<String>,
        note: impl Into<String>,
        steps: Vec<DeployStepReport>,
        raw_outputs: Vec<GitStepOutput>,
    ) -> Self {
        Self {
            name: name.into(),
            state: ModuleCommandState::Success,
            result: result.into(),
            note: note.into(),
            steps,
            raw_outputs,
        }
    }

    pub fn skipped(
        name: impl Into<String>,
        result: impl Into<String>,
        note: impl Into<String>,
        steps: Vec<DeployStepReport>,
        raw_outputs: Vec<GitStepOutput>,
    ) -> Self {
        Self {
            name: name.into(),
            state: ModuleCommandState::Skipped,
            result: result.into(),
            note: note.into(),
            steps,
            raw_outputs,
        }
    }

    pub fn interrupted(
        name: impl Into<String>,
        result: impl Into<String>,
        note: impl Into<String>,
        steps: Vec<DeployStepReport>,
        raw_outputs: Vec<GitStepOutput>,
    ) -> Self {
        Self {
            name: name.into(),
            state: ModuleCommandState::Interrupted,
            result: result.into(),
            note: note.into(),
            steps,
            raw_outputs,
        }
    }

    pub fn failed(name: impl Into<String>, error: impl ToString) -> Self {
        let note = short_error(error.to_string());
        Self {
            name: name.into(),
            state: ModuleCommandState::Failed,
            result: "执行失败".to_string(),
            note,
            steps: vec![DeployStepReport::error("失败", "执行失败")],
            raw_outputs: vec![],
        }
    }
}

impl DeployModuleReport {
    pub fn from_outcome(
        name: impl Into<String>,
        from: &str,
        to: &str,
        outcome: DeployOutcome,
    ) -> Self {
        let name = name.into();
        let mut steps = vec![
            DeployStepReport::success("已切换", from),
            DeployStepReport::success("已同步", sync_step_text(to, outcome.target_sync)),
        ];
        match outcome.status {
            CommandStatus::Success => {
                let change = merge_change_text(&outcome.merge_summary);
                steps.push(DeployStepReport::success("已切换", to));
                steps.push(DeployStepReport::success("已合并", &change));
                let note = match outcome.target_sync {
                    TargetSyncStatus::Updated => "目标分支已同步，等待推送",
                    TargetSyncStatus::UpToDate => "目标分支无需更新，等待推送",
                };
                Self {
                    name,
                    state: DeployModuleState::Merged,
                    change,
                    note: note.to_string(),
                    details: vec![],
                    steps,
                    raw_outputs: outcome.raw_outputs,
                }
            }
            CommandStatus::Skipped(reasons) => {
                let reasons = clean_lines(reasons);
                steps.push(DeployStepReport::warning("已跳过", "无新增提交需要合并"));
                Self {
                    name,
                    state: DeployModuleState::Skipped,
                    change: "无新增提交".to_string(),
                    note: match outcome.target_sync {
                        TargetSyncStatus::Updated => "目标分支已同步，无需合并",
                        TargetSyncStatus::UpToDate => "无需处理",
                    }
                    .to_string(),
                    details: reasons,
                    steps,
                    raw_outputs: outcome.raw_outputs,
                }
            }
            CommandStatus::Interrupted(_) => {
                let conflict_count = outcome.merge_summary.conflict_files.len();
                steps.push(DeployStepReport::success("已切换", to));
                steps.push(DeployStepReport::error(
                    "冲突",
                    if conflict_count == 0 {
                        "存在合并冲突".to_string()
                    } else {
                        format!("{} 个文件需要处理", conflict_count)
                    },
                ));
                Self {
                    name,
                    state: DeployModuleState::Conflict,
                    change: if conflict_count == 0 {
                        "存在合并冲突".to_string()
                    } else {
                        format!("{} 个冲突文件", conflict_count)
                    },
                    note: "需要手动处理".to_string(),
                    details: outcome.merge_summary.conflict_files,
                    steps,
                    raw_outputs: outcome.raw_outputs,
                }
            }
        }
    }

    pub fn failed(name: impl Into<String>, error: impl ToString) -> Self {
        Self {
            name: name.into(),
            state: DeployModuleState::Failed,
            change: "执行失败".to_string(),
            note: short_error(error.to_string()),
            details: vec![],
            steps: vec![DeployStepReport::error("失败", "执行失败")],
            raw_outputs: vec![],
        }
    }

    pub fn mark_paused(&mut self) {
        self.state = DeployModuleState::Paused;
        self.note = "等待手动继续".to_string();
        self.steps
            .push(DeployStepReport::warning("已暂停", "等待手动继续"));
    }

    pub fn mark_merge_continued(&mut self, raw_output: GitStepOutput) {
        self.state = DeployModuleState::Merged;
        self.change = "冲突已继续合并".to_string();
        self.note = "等待推送".to_string();
        self.steps
            .push(DeployStepReport::success("已继续", "冲突已继续合并"));
        self.raw_outputs.push(raw_output);
    }

    pub fn mark_merge_continue_failed(&mut self, error: impl ToString) {
        self.state = DeployModuleState::Failed;
        self.change = "继续合并失败".to_string();
        self.note = short_error(error.to_string());
        self.steps
            .push(DeployStepReport::error("失败", "继续合并失败"));
    }

    pub fn mark_push_result(&mut self, pushed: bool, raw_output: Option<GitStepOutput>) {
        if pushed {
            self.state = DeployModuleState::Pushed;
            self.note = "推送完成".to_string();
            self.steps
                .push(DeployStepReport::success("已推送", "目标分支已推送"));
        } else {
            self.state = DeployModuleState::PushFailed;
            self.note = "请检查远端状态".to_string();
            self.steps
                .push(DeployStepReport::error("推送失败", "请检查远端状态"));
        }
        if let Some(raw_output) = raw_output {
            self.raw_outputs.push(raw_output);
        }
    }

    pub fn mark_push_failed(&mut self, error: impl ToString) {
        self.state = DeployModuleState::PushFailed;
        self.note = short_error(error.to_string());
        self.steps
            .push(DeployStepReport::error("推送失败", "请检查远端状态"));
    }

    pub fn mark_restore_failed(&mut self, error: impl ToString) {
        self.state = DeployModuleState::Failed;
        self.change = "恢复分支失败".to_string();
        self.note = short_error(error.to_string());
        self.steps
            .push(DeployStepReport::error("失败", "恢复工作分支失败"));
    }

    pub fn push_raw_output(&mut self, raw_output: GitStepOutput) {
        self.steps
            .push(DeployStepReport::muted("已恢复", "工作分支已恢复"));
        self.raw_outputs.push(raw_output);
    }
}

pub struct DeployProgress {
    bar: ProgressBar,
}

impl DeployProgress {
    pub fn new(total: usize) -> Self {
        let bar = ProgressBar::new(total as u64);
        let style = ProgressStyle::with_template("{spinner:.cyan} {wide_msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner())
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]);
        bar.set_style(style);
        Self { bar }
    }

    pub fn set(&self, index: usize, total: usize, module: &str, action: &str) {
        self.bar.set_message(format!(
            "[{}/{}] {}  {}",
            index,
            total,
            style(module).cyan().bold(),
            action
        ));
    }

    pub fn advance(&self) {
        self.bar.inc(1);
    }

    pub fn finish(&self) {
        self.bar.finish_and_clear();
    }
}

pub fn print_workspace(cwd: &Path) {
    println!(
        "{} {}",
        style("工作目录").dim(),
        cwd.display().to_string().cyan()
    );
}

pub fn print_deploy_plan(from: &str, to: &str, module_count: usize) {
    println!();
    println!("{}", style("发布计划").bold().cyan());
    println!("  {}  {}", style("功能分支").dim(), style(from).green());
    println!("  {}  {}", style("目标分支").dim(), style(to).yellow());
    println!("  {}  {}", style("仓库数量").dim(), module_count);
    println!();
}

pub fn print_command_plan(title: &str, rows: impl IntoIterator<Item = (&'static str, String)>) {
    println!();
    println!("{}", style(title).bold().cyan());
    for (label, value) in rows {
        println!("  {}  {}", style(label).dim(), value);
    }
    println!();
}

pub fn print_module_summary(title: &str, reports: &[ModuleCommandReport]) {
    println!("{}", style(title).bold().cyan());
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("仓库").add_attribute(Attribute::Bold),
            Cell::new("状态").add_attribute(Attribute::Bold),
            Cell::new("结果").add_attribute(Attribute::Bold),
            Cell::new("说明").add_attribute(Attribute::Bold),
        ]);

    for report in reports {
        table.add_row(vec![
            Cell::new(&report.name),
            Cell::new(report.state.label())
                .fg(report.state.color())
                .add_attribute(Attribute::Bold),
            Cell::new(&report.result),
            Cell::new(&report.note),
        ]);
    }

    println!("{table}");
    print_module_counts(reports);
    println!();
}

pub fn print_module_details(title: &str, reports: &[ModuleCommandReport]) {
    if reports.is_empty() {
        return;
    }

    println!("{}", style(title).bold().cyan());
    let total = reports.len();
    for (i, report) in reports.iter().enumerate() {
        println!(
            "[{}/{}] {}",
            i + 1,
            total,
            style(&report.name).cyan().bold()
        );
        for step in &report.steps {
            print_step(step);
        }
        println!();
    }
}

pub fn print_module_verbose_outputs(reports: &[ModuleCommandReport]) {
    let reports_with_output = reports
        .iter()
        .filter(|report| report.raw_outputs.iter().any(GitStepOutput::has_output))
        .collect::<Vec<_>>();
    if reports_with_output.is_empty() {
        return;
    }

    println!("{}", style("Git 原始输出").bold().cyan());
    for report in reports_with_output {
        println!("  {}", style(&report.name).bold());
        for raw_output in &report.raw_outputs {
            if !raw_output.has_output() {
                continue;
            }
            println!("    {}", style(&raw_output.title).dim());
            print_raw_block("stdout", &raw_output.stdout);
            print_raw_block("stderr", &raw_output.stderr);
        }
    }
    println!();
}

pub fn print_deploy_summary(title: &str, reports: &[DeployModuleReport]) {
    println!("{}", style(title).bold().cyan());
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("仓库").add_attribute(Attribute::Bold),
            Cell::new("状态").add_attribute(Attribute::Bold),
            Cell::new("变更").add_attribute(Attribute::Bold),
            Cell::new("说明").add_attribute(Attribute::Bold),
        ]);

    for report in reports {
        table.add_row(vec![
            Cell::new(&report.name),
            Cell::new(report.state.label())
                .fg(report.state.color())
                .add_attribute(Attribute::Bold),
            Cell::new(&report.change),
            Cell::new(&report.note),
        ]);
    }

    println!("{table}");
    print_counts(reports);
    println!();
}

pub fn print_deploy_details(title: &str, reports: &[DeployModuleReport]) {
    if reports.is_empty() {
        return;
    }

    println!("{}", style(title).bold().cyan());
    let total = reports.len();
    for (i, report) in reports.iter().enumerate() {
        println!(
            "[{}/{}] {}",
            i + 1,
            total,
            style(&report.name).cyan().bold()
        );
        for step in &report.steps {
            print_step(step);
        }
        if !report.details.is_empty() {
            match report.state {
                DeployModuleState::Skipped => {
                    for (j, detail) in report.details.iter().enumerate() {
                        let label = if j == 0 { "原因" } else { "" };
                        let label = pad_str(label, 8, Alignment::Left, None);
                        println!("  {}  {}", style(label).dim(), detail);
                    }
                }
                DeployModuleState::Conflict | DeployModuleState::Paused => {
                    for (j, detail) in report.details.iter().enumerate() {
                        let label = if j == 0 { "文件" } else { "" };
                        let label = pad_str(label, 8, Alignment::Left, None);
                        println!("  {}  {}", style(label).dim(), detail);
                    }
                }
                _ => {}
            }
        }
        println!();
    }
}

fn print_step(step: &DeployStepReport) {
    let status = pad_str(&step.status, 8, Alignment::Left, None);
    println!(
        "  {}  {}",
        style_step_status(status.as_ref(), step.tone),
        step.message
    );
}

pub fn print_conflict_details(reports: &[DeployModuleReport]) {
    let conflicted = reports
        .iter()
        .filter(|report| {
            matches!(
                report.state,
                DeployModuleState::Conflict | DeployModuleState::Paused
            ) && !report.details.is_empty()
        })
        .collect::<Vec<_>>();
    if conflicted.is_empty() {
        return;
    }

    println!("{}", style("冲突详情").bold().red());
    for report in conflicted {
        println!("  {}", style(&report.name).red().bold());
        for detail in &report.details {
            println!("    {}", detail);
        }
    }
    println!();
}

fn style_step_status<'a>(status: &'a str, tone: DeployStepTone) -> console::StyledObject<&'a str> {
    match tone {
        DeployStepTone::Success => style(status).green().bold(),
        DeployStepTone::Warning => style(status).yellow().bold(),
        DeployStepTone::Error => style(status).red().bold(),
        DeployStepTone::Muted => style(status).dim(),
    }
}

pub fn print_next_steps(reports: &[DeployModuleReport]) {
    let has_paused = reports
        .iter()
        .any(|report| report.state == DeployModuleState::Paused);
    let has_failed = reports.iter().any(|report| {
        matches!(
            report.state,
            DeployModuleState::Failed | DeployModuleState::PushFailed
        )
    });
    if !has_paused && !has_failed {
        return;
    }

    println!("{}", style("下一步").bold().cyan());
    if has_paused {
        println!("  处理冲突后，在对应仓库完成合并，再重新运行 mgit deploy。");
        println!("  当前不会继续推送，避免部分仓库发布。");
    }
    if has_failed {
        println!("  查看失败仓库的说明；需要 Git 原始输出时，请使用 --verbose 重新执行。");
    }
    println!();
}

pub fn print_verbose_outputs(reports: &[DeployModuleReport]) {
    let reports_with_output = reports
        .iter()
        .filter(|report| report.raw_outputs.iter().any(GitStepOutput::has_output))
        .collect::<Vec<_>>();
    if reports_with_output.is_empty() {
        return;
    }

    println!("{}", style("Git 原始输出").bold().cyan());
    for report in reports_with_output {
        println!("  {}", style(&report.name).bold());
        for raw_output in &report.raw_outputs {
            if !raw_output.has_output() {
                continue;
            }
            println!("    {}", style(&raw_output.title).dim());
            print_raw_block("stdout", &raw_output.stdout);
            print_raw_block("stderr", &raw_output.stderr);
        }
    }
    println!();
}

fn print_raw_block(label: &str, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    println!("      {}", style(label).dim());
    for line in text.trim().lines() {
        println!("        {}", line);
    }
}

fn print_counts(reports: &[DeployModuleReport]) {
    let merged = count_state(reports, DeployModuleState::Merged);
    let pushed = count_state(reports, DeployModuleState::Pushed);
    let skipped = count_state(reports, DeployModuleState::Skipped);
    let paused = count_state(reports, DeployModuleState::Paused);
    let conflicts = count_state(reports, DeployModuleState::Conflict);
    let failed = reports
        .iter()
        .filter(|report| {
            matches!(
                report.state,
                DeployModuleState::Failed | DeployModuleState::PushFailed
            )
        })
        .count();

    println!(
        "{} 已合并 {}  已推送 {}  已跳过 {}  冲突 {}  已暂停 {}  失败 {}",
        style("汇总").dim(),
        merged,
        pushed,
        skipped,
        conflicts,
        paused,
        failed
    );
}

fn print_module_counts(reports: &[ModuleCommandReport]) {
    let success = reports
        .iter()
        .filter(|report| report.state == ModuleCommandState::Success)
        .count();
    let skipped = reports
        .iter()
        .filter(|report| report.state == ModuleCommandState::Skipped)
        .count();
    let interrupted = reports
        .iter()
        .filter(|report| report.state == ModuleCommandState::Interrupted)
        .count();
    let failed = reports
        .iter()
        .filter(|report| report.state == ModuleCommandState::Failed)
        .count();

    println!(
        "{} 已完成 {}  已跳过 {}  中断 {}  失败 {}",
        style("汇总").dim(),
        success,
        skipped,
        interrupted,
        failed
    );
}

fn count_state(reports: &[DeployModuleReport], state: DeployModuleState) -> usize {
    reports
        .iter()
        .filter(|report| report.state == state)
        .count()
}

fn merge_change_text(summary: &MergeSummary) -> String {
    if summary.is_empty() {
        return "已完成".to_string();
    }

    let mut parts = Vec::new();
    if let Some(files_changed) = summary.files_changed {
        parts.push(format!("{} 个文件", files_changed));
    }
    let insertions = summary
        .insertions
        .map(|count| format!("+{}", count))
        .unwrap_or_else(|| "+0".to_string());
    let deletions = summary
        .deletions
        .map(|count| format!("-{}", count))
        .unwrap_or_else(|| "-0".to_string());
    if summary.insertions.is_some() || summary.deletions.is_some() {
        parts.push(format!("{} {}", insertions, deletions));
    }
    parts.join("，")
}

fn sync_step_text(to: &str, status: TargetSyncStatus) -> String {
    match status {
        TargetSyncStatus::Updated => format!("{} <- origin/{}", to, to),
        TargetSyncStatus::UpToDate => format!("{} <- origin/{}（无需更新）", to, to),
    }
}

fn clean_lines(lines: impl IntoIterator<Item = String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn short_error(error: String) -> String {
    error
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
        .unwrap_or("执行失败")
        .trim()
        .to_string()
}
