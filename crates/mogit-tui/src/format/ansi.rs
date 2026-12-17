/// Single unified ANSI escape stripper shared across `mogit-tui` and `mogit-cli`.
///
/// Includes a zero-scan fast-path when `input` contains no `\x1b`, and strips CSI
/// (`\x1b[...[@-~]`), OSC (`\x1b]...(\x07|\x1b\\)`), 3-byte charset designators (`\x1b(B`),
/// 2-byte escapes, and stray `\x1b` bytes so non-interactive / JSON / plain stdout is strictly
/// free of terminal escape sequences.
pub fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Returns the terminal display width of `s` (accounting for wide CJK characters and ignoring ANSI).
pub fn display_width(s: &str) -> usize {
    console::measure_text_width(s)
}

/// Guarantees that a rendered terminal line occupies strictly one physical row (display width
/// `<= max_cols.max(20)`) with no embedded newlines, preventing soft-wrapping from shifting
/// cursor row counts in the fixed Top Board.
pub fn clamp_single_line(line: &str, max_cols: usize, use_color: bool) -> String {
    let mut sanitized = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\r' => {}
            '\n' => sanitized.push(' '),
            '\t' => sanitized.push_str("    "),
            _ => sanitized.push(c),
        }
    }
    let limit = max_cols.max(20);
    if display_width(&sanitized) <= limit {
        return sanitized;
    }
    let mut truncated = console::truncate_str(&sanitized, limit, "…").into_owned();
    if use_color && !truncated.ends_with("\x1b[0m") {
        truncated.push_str("\x1b[0m");
    }
    truncated
}

/// Packs file paths horizontally separated by two spaces into `avail_cols`, appending
/// `  ... (+K more)` when paths exceed the remaining row budget.
pub fn format_inline_files(files: &[String], avail_cols: usize) -> String {
    if files.is_empty() || avail_cols < 8 {
        return String::new();
    }

    let mut items: Vec<&str> = Vec::new();
    let mut line_len = 0usize;

    for (idx, file) in files.iter().enumerate() {
        let item = file.as_str();
        let item_w = display_width(item);
        let sep_w = if items.is_empty() { 0 } else { 2 };
        let next_len = line_len + sep_w + item_w;
        let remaining_after = files.len() - (idx + 1);
        let overflow_w = if remaining_after > 0 {
            format!("  ... (+{remaining_after} more)").len()
        } else {
            0
        };

        if next_len + overflow_w > avail_cols {
            break;
        }

        items.push(item);
        line_len = next_len;
    }

    if items.is_empty() {
        if files.len() == 1 {
            return console::truncate_str(&files[0], avail_cols, "…").into_owned();
        }
        let summary = format!("... (+{} more)", files.len());
        return if summary.len() <= avail_cols {
            summary
        } else {
            String::new()
        };
    }

    let mut rendered = items.join("  ");
    if items.len() < files.len() {
        let overflow = files.len() - items.len();
        rendered.push_str(&format!("  ... (+{overflow} more)"));
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::{clamp_single_line, display_width, format_inline_files, strip_ansi};

    #[test]
    fn strip_ansi_handles_fast_path_csi_osc_charset_and_trailing_esc() {
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(
            strip_ansi("\x1b[31;1merror\x1b[0m: bad flag"),
            "error: bad flag"
        );
        assert_eq!(
            strip_ansi(
                "link \x1b]8;;https://example.test\x1b\\click\x1b]8;;\x1b\\ \x1b]0;title\x07reset\x1b(B ok\x1b"
            ),
            "link click reset ok"
        );
    }

    #[test]
    fn clamp_single_line_enforces_width_and_resets_color() {
        let plain = clamp_single_line("abcdefghijklmnopqrstuvwxyz0123456789", 24, false);
        assert!(display_width(&plain) <= 24);
        assert!(plain.ends_with('…'));
        assert!(!plain.contains('\x1b'));

        let colored = clamp_single_line("\x1b[32mabcdefghijklmnopqrstuvwxyz0123456789", 24, true);
        assert!(display_width(&colored) <= 24);
        assert!(colored.ends_with("\x1b[0m"));
    }

    #[test]
    fn format_inline_files_packs_and_appends_overflow_count() {
        let files: Vec<String> = (1..=6).map(|i| format!("src/f{i}.rs")).collect();
        let inline = format_inline_files(&files, 38);
        assert!(display_width(&inline) <= 38, "inline: {inline}");
        assert!(inline.contains("... (+") && inline.ends_with(" more)"));
    }
}
