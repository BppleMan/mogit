use color_eyre::owo_colors::OwoColorize;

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
