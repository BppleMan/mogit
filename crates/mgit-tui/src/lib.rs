pub mod format;
pub mod prompt;
pub mod sink;

pub use format::{format_error_line, format_repo_settled, format_run_summary};
pub use prompt::InquireProvider;
pub use sink::DualZoneEventSink;

use std::io::Write;

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Prompt(#[from] inquire::InquireError),
}

pub fn write_summary_line(writer: &mut impl Write, summary: &str) -> Result<(), TuiError> {
    writeln!(writer, "{summary}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_summary_line;

    #[test]
    fn writes_summary_line_into_buffer() {
        let mut buf = Vec::new();
        write_summary_line(&mut buf, "Done: 3 merged, 2 skipped").expect("write to Vec succeeds");
        assert_eq!(
            String::from_utf8(buf).expect("valid utf-8"),
            "Done: 3 merged, 2 skipped\n"
        );
    }
}
