#![forbid(unsafe_code)]

pub mod format;
pub mod pager;
pub mod prompt;
pub mod sink;

pub use format::{
    LayoutOpts, clamp_single_line, display_width, extract_bottom_details, format_board_active_line,
    format_board_initial_line, format_board_settled_line, format_error_line, format_repo_settled,
    format_repo_settled_with_layout, format_run_summary, format_run_summary_lines, strip_ansi,
};
pub use pager::UnifiedPager;
pub use prompt::InquireProvider;
pub use sink::{DualZoneEventSink, PromptRecord};

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Prompt(#[from] inquire::InquireError),
}
