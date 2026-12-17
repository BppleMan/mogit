pub mod ansi;
pub mod board;
pub mod details;
pub mod summary;

pub use ansi::{clamp_single_line, display_width, format_inline_files, strip_ansi};
pub use board::{format_board_active_line, format_board_initial_line, format_board_settled_line};
pub use details::{extract_bottom_details, format_repo_settled, format_repo_settled_with_layout};
pub use summary::{format_error_line, format_run_summary, format_run_summary_lines};

use console::Style;

/// Terminal layout parameters controlling repo column alignment and single-row clamping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOpts {
    pub name_width: usize,
    pub term_cols: usize,
    pub verbose: bool,
    pub use_color: bool,
}

impl LayoutOpts {
    pub fn default_for(verbose: bool, use_color: bool) -> Self {
        Self {
            name_width: 0,
            term_cols: 120,
            verbose,
            use_color,
        }
    }
}

pub(crate) fn styled(text: &str, style: Style, use_color: bool) -> String {
    if use_color {
        style.force_styling(true).apply_to(text).to_string()
    } else {
        text.to_string()
    }
}

pub(crate) fn format_padded_name(name: &str, width: usize, use_color: bool) -> String {
    let disp_w = display_width(name);
    let pad = width.saturating_sub(disp_w);
    let styled_name = styled(name, Style::new().bold(), use_color);
    if pad == 0 {
        styled_name
    } else {
        format!("{styled_name}{}", " ".repeat(pad))
    }
}

pub(crate) fn short_oid(oid: &str) -> &str {
    match oid.char_indices().nth(7) {
        Some((idx, _)) => &oid[..idx],
        None => oid,
    }
}

pub(crate) fn format_oid_range(prev: Option<&str>, new: Option<&str>) -> Option<String> {
    match (prev, new) {
        (Some(p), Some(n)) => Some(format!("{}..{}", short_oid(p), short_oid(n))),
        (None, Some(n)) => Some(short_oid(n).to_string()),
        _ => None,
    }
}
