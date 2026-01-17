use crate::core::config::{Config, LatestConfig};
use color_eyre::eyre::eyre;
use color_eyre::owo_colors::OwoColorize;
use std::path::{Path, PathBuf};

pub fn search_project_dir(cwd: impl AsRef<Path>) -> color_eyre::Result<PathBuf> {
    if !cwd.as_ref().is_dir() {
        return Err(eyre!("{} is not a directory", cwd.as_ref().display()));
    }
    for ancestor in cwd.as_ref().canonicalize()?.ancestors() {
        let config_path = ancestor.join(LatestConfig::file_name());
        if config_path.is_file() {
            // 明确检查是否为文件
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(eyre!(
        "Config file '{}' not found in any parent directory of '{}'",
        LatestConfig::file_name(),
        cwd.as_ref().display()
    ))
}

pub fn print_section(title: impl AsRef<str>, padding: usize, min_width: Option<usize>) {
    // 计算内容部分宽度：标题长度 + 左右边距总和
    let mut content_width = title.as_ref().len() + 2 * padding;
    if let Some(min) = min_width {
        content_width = content_width.max(min);
    }

    // 生成顶部和底部边框（双线）
    let top_border = format!("╔{}╗", "═".repeat(content_width));
    let bottom_border = format!("╚{}╝", "═".repeat(content_width));

    // 计算标题左右空格分布（居中）
    let total_padding = content_width - title.as_ref().len();
    let left_padding = total_padding / 2;
    let right_padding = total_padding - left_padding;

    // 生成标题行
    let title_line = format!(
        "║{}{}{}║",
        " ".repeat(left_padding),
        title.as_ref(),
        " ".repeat(right_padding)
    );

    // 输出结果
    println!(
        "{}\n{}\n{}",
        top_border.blue(),
        title_line.blue(),
        bottom_border.blue()
    );
}

pub fn print_separator() {
    println!("{}", "─".repeat(80).blue());
}

pub fn common_prefix<'a>(strings: &[&'a str]) -> &'a str {
    if strings.is_empty() {
        return "";
    };

    let first = strings[0];
    let chars_iter = strings
        .iter()
        .skip(1)
        .map(|s| s.char_indices().collect::<Vec<_>>())
        .collect::<Vec<_>>();

    let mut end_byte = 0;
    for (i, ch) in first.char_indices() {
        if chars_iter.iter().any(|it| it[i] != (i, ch)) {
            break;
        }
        end_byte = i + ch.len_utf8();
    }

    &first[..end_byte]
}
