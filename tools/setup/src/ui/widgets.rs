use super::term::{
    InputSession, Key, LiveRegion, Theme, clip_plain, display_width, pad_label, term_size, visible,
};
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeSet,
    io::{self, Write},
};

#[derive(Clone, Debug)]
pub enum Badge {
    Ok(String),
    Warn(String),
    Err(String),
    Info(String),
    Muted(String),
}

impl Badge {
    fn plain(&self) -> String {
        let text = match self {
            Self::Ok(s) | Self::Warn(s) | Self::Err(s) | Self::Info(s) | Self::Muted(s) => s,
        };
        format!("[{}]", visible(text))
    }

    fn render(&self, theme: &Theme) -> String {
        let raw = self.plain();
        match self {
            Self::Ok(_) => theme.green_bold(raw),
            Self::Warn(_) => theme.yellow_bold(raw),
            Self::Err(_) => theme.red_bold(raw),
            Self::Info(_) => theme.cyan(raw),
            Self::Muted(_) => theme.muted(raw),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SelectItem {
    pub label: String,
    pub summary: Option<String>,
    pub badge: Option<Badge>,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

impl SelectItem {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            summary: None,
            badge: None,
            enabled: true,
            disabled_reason: None,
        }
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        let text = summary.into();
        if !text.trim().is_empty() {
            self.summary = Some(text);
        }
        self
    }

    pub fn with_badge(mut self, badge: Badge) -> Self {
        self.badge = Some(badge);
        self
    }
}

pub fn select(
    theme: &Theme,
    prompt: &str,
    items: &[SelectItem],
    initial: usize,
    allow_cancel: bool,
) -> Result<Option<usize>> {
    if items.is_empty() {
        return Ok(None);
    }
    if !theme.interactive {
        return select_fallback(prompt, items, allow_cancel);
    }

    let mut cursor = initial.min(items.len() - 1);
    let mut notice: Option<String> = None;
    let mut region = LiveRegion::new();
    let mut input = InputSession::open()?;

    loop {
        let (cols, rows) = term_size();
        let max_visible = rows.saturating_sub(6).clamp(5, 14);
        let (start, end) = viewport(items.len(), cursor, max_visible);
        let mut lines = Vec::with_capacity(max_visible + 4);

        lines.push(format!(
            "{} {}",
            theme.cyan_bold("?"),
            theme.bold(clip_plain(prompt, cols.saturating_sub(4)))
        ));

        if start > 0 {
            lines.push(format!(
                "  {}",
                theme.muted(format!("▲ 上方还有 {start} 项"))
            ));
        }

        for (idx, item) in items.iter().enumerate().take(end).skip(start) {
            let active = idx == cursor;
            lines.push(format_select_row(theme, item, active, cols));
        }

        if end < items.len() {
            lines.push(format!(
                "  {}",
                theme.muted(format!("▼ 下方还有 {} 项", items.len() - end))
            ));
        }

        if let Some(msg) = &notice {
            lines.push(format!(
                "  {}",
                theme.yellow(clip_plain(msg, cols.saturating_sub(4)))
            ));
        }

        let hint = if allow_cancel {
            "↑/↓ 选择  |  Enter/→ 确认  |  ←/Esc 返回"
        } else {
            "↑/↓ 选择  |  Enter/→ 确认"
        };
        lines.push(format!("  {}", theme.muted(hint)));

        region.draw(&lines)?;

        match input.next_key()? {
            Key::Up => {
                notice = None;
                cursor = if cursor == 0 {
                    items.len() - 1
                } else {
                    cursor - 1
                };
            }
            Key::Down => {
                notice = None;
                cursor = (cursor + 1) % items.len();
            }
            Key::Home => {
                notice = None;
                cursor = 0;
            }
            Key::End => {
                notice = None;
                cursor = items.len() - 1;
            }
            Key::PageUp => {
                notice = None;
                cursor = cursor.saturating_sub(max_visible);
            }
            Key::PageDown => {
                notice = None;
                cursor = (cursor + max_visible).min(items.len() - 1);
            }
            Key::Enter | Key::Right => {
                let chosen = &items[cursor];
                if !chosen.enabled {
                    notice = Some(
                        chosen
                            .disabled_reason
                            .clone()
                            .unwrap_or_else(|| "当前选项不可用".into()),
                    );
                    continue;
                }
                input.finish();
                region.clear()?;
                println!(
                    "{} {} {}",
                    theme.cyan_bold(">"),
                    theme.muted(format!("{}：", visible(prompt))),
                    theme.bold(visible(&chosen.label))
                );
                return Ok(Some(cursor));
            }
            Key::Left | Key::Esc if allow_cancel => {
                input.finish();
                region.clear()?;
                return Ok(None);
            }
            Key::Eof => {
                input.finish();
                region.clear()?;
                return Ok(None);
            }
            Key::Interrupt => {
                input.finish();
                region.clear()?;
                bail!("已取消当前操作");
            }
            _ => {}
        }
    }
}

fn format_select_row(theme: &Theme, item: &SelectItem, active: bool, cols: usize) -> String {
    let budget = cols.saturating_sub(6);
    let badge_plain = item.badge.as_ref().map(Badge::plain).unwrap_or_default();
    let badge_cols = if badge_plain.is_empty() {
        0
    } else {
        display_width(&badge_plain) + 1
    };

    let remaining = budget.saturating_sub(badge_cols);
    let label_clean = clip_plain(&item.label, remaining);
    let label_cols = display_width(&label_clean);

    let summary_part = item.summary.as_deref().and_then(|sum| {
        let avail = remaining.saturating_sub(label_cols + 3);
        if avail >= 8 {
            Some(clip_plain(sum, avail))
        } else {
            None
        }
    });

    let pointer = if active {
        theme.cyan_bold(">")
    } else {
        " ".to_owned()
    };

    let badge_rendered = match &item.badge {
        Some(b) => format!("{} ", b.render(theme)),
        None => String::new(),
    };

    let label_rendered = if !item.enabled {
        theme.muted(&label_clean)
    } else if active {
        theme.cyan_bold(&label_clean)
    } else {
        label_clean
    };

    let summary_rendered = match summary_part {
        Some(s) if active && item.enabled => format!("  {}", theme.cyan(format!("- {s}"))),
        Some(s) => format!("  {}", theme.muted(format!("- {s}"))),
        None => String::new(),
    };

    format!("  {pointer} {badge_rendered}{label_rendered}{summary_rendered}")
}

fn select_fallback(
    prompt: &str,
    items: &[SelectItem],
    allow_cancel: bool,
) -> Result<Option<usize>> {
    println!("\n{}", visible(prompt));
    for (idx, item) in items.iter().enumerate() {
        match &item.summary {
            Some(sum) => println!("  {}. {} - {}", idx + 1, visible(&item.label), visible(sum)),
            None => println!("  {}. {}", idx + 1, visible(&item.label)),
        }
    }
    if allow_cancel {
        println!("  0. 返回");
    }
    let Some(raw) = read_line_plain("选择编号：")? else {
        return Ok(None);
    };
    if raw.is_empty() || (allow_cancel && raw == "0") {
        return Ok(None);
    }
    let idx: usize = raw.parse().context("请输入有效的选项编号")?;
    let pos = idx.checked_sub(1).context("选项编号从 1 开始")?;
    let chosen = items.get(pos).context("未知的选项编号")?;
    if !chosen.enabled {
        bail!(
            "{}",
            chosen
                .disabled_reason
                .as_deref()
                .unwrap_or("该选项当前不可用")
        );
    }
    Ok(Some(pos))
}

/// 上下/左右方向键选择「是 / 否」并回车确认。默认光标置于 `default_yes` 对应项（敏感确认默认「否」）。
pub fn confirm(theme: &Theme, prompt: &str, default_yes: bool) -> Result<bool> {
    if !theme.interactive {
        let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
        let Some(text) = read_line_plain(&format!("{} {hint}：", visible(prompt)))? else {
            return Ok(false);
        };
        if text.is_empty() {
            return Ok(default_yes);
        }
        return Ok(text.eq_ignore_ascii_case("y")
            || text.eq_ignore_ascii_case("yes")
            || text == "是");
    }

    let mut yes = default_yes;
    let mut region = LiveRegion::new();
    let mut input = InputSession::open()?;

    loop {
        let (cols, _) = term_size();
        let yes_row = if yes {
            format!("  {} {}", theme.green_bold(">"), theme.green_bold("是"))
        } else {
            format!("    {}", theme.muted("是"))
        };
        let no_row = if !yes {
            format!("  {} {}", theme.yellow_bold(">"), theme.yellow_bold("否"))
        } else {
            format!("    {}", theme.muted("否"))
        };
        let lines = vec![
            format!(
                "{} {}",
                theme.yellow_bold("?"),
                theme.bold(clip_plain(prompt, cols.saturating_sub(4)))
            ),
            yes_row,
            no_row,
            format!(
                "  {}",
                theme.muted("↑/↓/←/→ 切换「是 / 否」  |  Enter 确认  |  Esc 选否返回")
            ),
        ];
        region.draw(&lines)?;

        match input.next_key()? {
            Key::Up | Key::Down | Key::Left | Key::Right | Key::Tab | Key::Space => {
                yes = !yes;
            }
            Key::Enter => {
                input.finish();
                region.clear()?;
                let answer = if yes {
                    theme.green_bold("是")
                } else {
                    theme.muted("否")
                };
                println!(
                    "{} {} {}",
                    theme.cyan_bold("?"),
                    theme.muted(format!("{}：", visible(prompt))),
                    answer
                );
                return Ok(yes);
            }
            Key::Esc | Key::Eof => {
                input.finish();
                region.clear()?;
                println!(
                    "{} {} {}",
                    theme.cyan_bold("?"),
                    theme.muted(format!("{}：", visible(prompt))),
                    theme.muted("否")
                );
                return Ok(false);
            }
            Key::Interrupt => {
                input.finish();
                region.clear()?;
                bail!("已取消当前操作");
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub struct MultiSelectItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub tag: Option<Badge>,
    pub selectable: bool,
    pub unselectable_reason: Option<String>,
    pub selected: bool,
    pub detail_title: String,
    pub details: Vec<(String, String)>,
}

/// 空格多选组件/插件选择器：列表默认只显示名称和描述（及简短状态标签），按 `→` / `Tab` / `i` 可查看完整详细信息。
pub fn multi_select(
    theme: &Theme,
    title: &str,
    mut items: Vec<MultiSelectItem>,
    first_install: bool,
) -> Result<Option<BTreeSet<String>>> {
    if items.is_empty() {
        return Ok(Some(BTreeSet::new()));
    }
    if !theme.interactive {
        return multi_select_fallback(title, &items, first_install);
    }

    let mut cursor = 0usize;
    let mut notice: Option<String> = None;

    loop {
        enum Step {
            Inspect(usize),
            Submit,
            Cancel,
        }

        let step = {
            let mut region = LiveRegion::new();
            let mut input = InputSession::open()?;
            loop {
                let (cols, rows) = term_size();
                let max_visible = rows.saturating_sub(7).clamp(5, 14);
                let (start, end) = viewport(items.len(), cursor, max_visible);
                let checked_count = items.iter().filter(|it| it.selected).count();

                let mut lines = Vec::with_capacity(max_visible + 5);
                lines.push(format!(
                    "{} {} {}",
                    theme.cyan_bold("?"),
                    theme.bold(clip_plain(title, cols.saturating_sub(18))),
                    theme.cyan(format!("（已选 {checked_count} 项）"))
                ));

                if start > 0 {
                    lines.push(format!(
                        "  {}",
                        theme.muted(format!("▲ 上方还有 {start} 项"))
                    ));
                }

                for (idx, item) in items.iter().enumerate().take(end).skip(start) {
                    lines.push(format_multi_row(theme, item, idx == cursor, cols));
                }

                if end < items.len() {
                    lines.push(format!(
                        "  {}",
                        theme.muted(format!("▼ 下方还有 {} 项", items.len() - end))
                    ));
                }

                if let Some(msg) = &notice {
                    lines.push(format!(
                        "  {}",
                        theme.yellow(clip_plain(msg, cols.saturating_sub(4)))
                    ));
                }

                lines.push(format!(
                    "  {}",
                    theme.muted(
                        "↑/↓ 移动 | 空格 勾选/取消 | → 查看详情 | a 全选/清空 | Enter 下一步 | ←/Esc 返回"
                    )
                ));

                region.draw(&lines)?;

                match input.next_key()? {
                    Key::Up => {
                        notice = None;
                        cursor = if cursor == 0 {
                            items.len() - 1
                        } else {
                            cursor - 1
                        };
                    }
                    Key::Down => {
                        notice = None;
                        cursor = (cursor + 1) % items.len();
                    }
                    Key::Home => {
                        notice = None;
                        cursor = 0;
                    }
                    Key::End => {
                        notice = None;
                        cursor = items.len() - 1;
                    }
                    Key::PageUp => {
                        notice = None;
                        cursor = cursor.saturating_sub(max_visible);
                    }
                    Key::PageDown => {
                        notice = None;
                        cursor = (cursor + max_visible).min(items.len() - 1);
                    }
                    Key::Space => {
                        let current = &mut items[cursor];
                        if current.selectable {
                            current.selected = !current.selected;
                            notice = None;
                        } else {
                            notice = Some(
                                current
                                    .unselectable_reason
                                    .clone()
                                    .unwrap_or_else(|| "此项当前不可选".into()),
                            );
                        }
                    }
                    Key::Char('a' | 'A') => {
                        let any_unchecked = items.iter().any(|it| it.selectable && !it.selected);
                        for it in &mut items {
                            if it.selectable {
                                it.selected = any_unchecked;
                            }
                        }
                        notice = None;
                    }
                    Key::Right | Key::Tab | Key::Char('i' | 'I' | 'd' | 'D' | '?') => {
                        input.finish();
                        region.clear()?;
                        break Step::Inspect(cursor);
                    }
                    Key::Enter => {
                        input.finish();
                        region.clear()?;
                        break Step::Submit;
                    }
                    Key::Left | Key::Esc | Key::Eof => {
                        input.finish();
                        region.clear()?;
                        break Step::Cancel;
                    }
                    Key::Interrupt => {
                        input.finish();
                        region.clear()?;
                        bail!("已取消当前操作");
                    }
                    _ => {}
                }
            }
        };

        match step {
            Step::Inspect(idx) => {
                inspect_multi_item(theme, &mut items[idx])?;
            }
            Step::Submit => {
                let ids: BTreeSet<String> = items
                    .into_iter()
                    .filter(|it| it.selected && it.selectable)
                    .map(|it| it.id)
                    .collect();
                return Ok(Some(ids));
            }
            Step::Cancel => return Ok(None),
        }
    }
}

fn format_multi_row(theme: &Theme, item: &MultiSelectItem, active: bool, cols: usize) -> String {
    let pointer = if active {
        theme.cyan_bold(">")
    } else {
        " ".to_owned()
    };

    let checkbox = if !item.selectable {
        theme.muted("[-]")
    } else if item.selected {
        theme.green_bold("[x]")
    } else {
        theme.muted("[ ]")
    };

    let tag_plain = item.tag.as_ref().map(Badge::plain).unwrap_or_default();
    let tag_cols = if tag_plain.is_empty() {
        0
    } else {
        display_width(&tag_plain) + 1
    };

    // 前缀 "  > [x] " 占 8 列，预留右侧余量防止折行
    let budget = cols.saturating_sub(10 + tag_cols);
    let name_clean = clip_plain(&item.name, budget);
    let name_cols = display_width(&name_clean);

    let desc_part = if !item.description.trim().is_empty() {
        let avail = budget.saturating_sub(name_cols + 3);
        if avail >= 8 {
            Some(clip_plain(&item.description, avail))
        } else {
            None
        }
    } else {
        None
    };

    let tag_rendered = match &item.tag {
        Some(tag) => format!("{} ", tag.render(theme)),
        None => String::new(),
    };

    let name_rendered = if !item.selectable {
        theme.muted(&name_clean)
    } else if active {
        theme.cyan_bold(&name_clean)
    } else if item.selected {
        theme.bold(&name_clean)
    } else {
        name_clean
    };

    let desc_rendered = match desc_part {
        Some(d) if active && item.selectable => format!("  {}", theme.cyan(format!("- {d}"))),
        Some(d) => format!("  {}", theme.muted(format!("- {d}"))),
        None => String::new(),
    };

    format!("  {pointer} {checkbox} {tag_rendered}{name_rendered}{desc_rendered}")
}

fn inspect_multi_item(theme: &Theme, item: &mut MultiSelectItem) -> Result<()> {
    let lines = build_detail_box(theme, &item.detail_title, &item.details);
    let (_, rows) = term_size();
    if lines.len() + 6 > rows {
        for line in &lines {
            println!("{line}");
        }
        let mut opts = vec![SelectItem::new("返回组件列表")];
        if item.selectable {
            let toggle_text = if item.selected {
                "取消勾选并返回列表"
            } else {
                "勾选此项并返回列表"
            };
            opts.push(SelectItem::new(toggle_text));
        }
        if select(theme, "详情操作", &opts, 0, true)? == Some(1) {
            item.selected = !item.selected;
        }
        return Ok(());
    }
    let mut region = LiveRegion::new();
    let mut input = InputSession::open()?;
    let mut action_idx = 0usize;

    loop {
        let mut frame = lines.clone();
        frame.push(String::new());
        if item.selectable {
            let toggle_text = if item.selected {
                "取消勾选并返回列表"
            } else {
                "勾选此项并返回列表"
            };
            let opts = ["返回组件列表", toggle_text];
            for (i, label) in opts.iter().enumerate() {
                if i == action_idx {
                    frame.push(format!(
                        "  {} {}",
                        theme.cyan_bold(">"),
                        theme.cyan_bold(label)
                    ));
                } else {
                    frame.push(format!("    {}", theme.muted(label)));
                }
            }
            frame.push(format!(
                "  {}",
                theme.muted("↑/↓ 选择操作 | 空格 切换勾选 | Enter 确认 | ←/Esc 返回列表")
            ));
        } else {
            frame.push(format!(
                "  {} {}",
                theme.cyan_bold(">"),
                theme.cyan_bold("返回组件列表")
            ));
            frame.push(format!(
                "  {}",
                theme.muted("按 Enter / ← / Esc 返回组件列表")
            ));
        }

        region.draw(&frame)?;

        match input.next_key()? {
            Key::Up | Key::Down if item.selectable => {
                action_idx = 1 - action_idx;
            }
            Key::Space if item.selectable => {
                item.selected = !item.selected;
                input.finish();
                region.clear()?;
                return Ok(());
            }
            Key::Enter => {
                if item.selectable && action_idx == 1 {
                    item.selected = !item.selected;
                }
                input.finish();
                region.clear()?;
                return Ok(());
            }
            Key::Left | Key::Esc | Key::Eof => {
                input.finish();
                region.clear()?;
                return Ok(());
            }
            Key::Interrupt => {
                input.finish();
                region.clear()?;
                bail!("已取消当前操作");
            }
            _ => {}
        }
    }
}

fn multi_select_fallback(
    title: &str,
    items: &[MultiSelectItem],
    first_install: bool,
) -> Result<Option<BTreeSet<String>>> {
    println!("\n{}", visible(title));
    let mut eligible = BTreeSet::new();
    let mut defaults = BTreeSet::new();
    for item in items {
        let mark = if item.selected { "[默认勾选]" } else { "" };
        println!(
            "  - {} ({}) {} - {}",
            visible(&item.name),
            visible(&item.id),
            mark,
            visible(&item.description)
        );
        if item.selectable {
            eligible.insert(item.id.clone());
            if item.selected {
                defaults.insert(item.id.clone());
            }
        }
    }
    let prompt = if first_install {
        "输入组件 ID（逗号分隔；回车采用默认项；* 全选；- 返回）："
    } else {
        "输入组件 ID（逗号分隔；* 全选；回车或 - 返回）："
    };
    let Some(raw) = read_line_plain(prompt)? else {
        return Ok(None);
    };
    match raw.as_str() {
        "-" => Ok(None),
        "*" => Ok(Some(eligible)),
        "" if first_install => Ok(Some(defaults)),
        "" => Ok(None),
        other => {
            let mut ids = BTreeSet::new();
            for part in other.split(',') {
                let id = part.trim();
                if !eligible.contains(id) {
                    bail!("离线包未提供可选组件 {}", visible(id));
                }
                if !ids.insert(id.to_owned()) {
                    bail!("重复选择 {}", visible(id));
                }
            }
            Ok(Some(ids))
        }
    }
}

pub fn build_detail_box(theme: &Theme, title: &str, rows: &[(String, String)]) -> Vec<String> {
    let mut lines = Vec::with_capacity(rows.len() + 4);
    let rule = "------------------------------------------------------------";
    lines.push(theme.cyan(rule));
    lines.push(format!("  {}", theme.cyan_bold(visible(title))));
    lines.push(theme.cyan(rule));
    for (k, v) in rows {
        let label = theme.muted(pad_label(k, 16));
        let mut iter = v.lines();
        if let Some(first) = iter.next() {
            lines.push(format!("  {label} {}", visible(first)));
            let indent = " ".repeat(18);
            for rest in iter {
                lines.push(format!("  {indent} {}", visible(rest)));
            }
        }
    }
    lines.push(theme.cyan(rule));
    lines
}

pub fn print_detail_box(theme: &Theme, title: &str, rows: &[(String, String)]) {
    for line in build_detail_box(theme, title, rows) {
        println!("{line}");
    }
}

pub fn ask_input(theme: &Theme, prompt: &str) -> Result<Option<String>> {
    print!("{} {} ", theme.cyan_bold("?"), theme.bold(visible(prompt)));
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 || input.contains('\x1b') || !input.ends_with('\n') {
        return Ok(None);
    }
    Ok(Some(input.trim().to_owned()))
}

fn read_masked_secret(theme: &Theme, prompt: &str) -> Result<Option<String>> {
    if !theme.terminal {
        bail!("管理员密码只能从交互终端输入，请重新打开安装入口");
    }
    let mut keys = InputSession::open()?;
    print!("{} {} ", theme.cyan_bold("?"), theme.bold(visible(prompt)));
    io::stdout().flush()?;
    let mut password = String::new();
    let result = loop {
        match keys.next_key()? {
            Key::Enter => break Some(password),
            Key::Esc | Key::Eof | Key::Interrupt => break None,
            Key::Backspace => {
                if password.pop().is_some() {
                    print!("\u{8} \u{8}");
                    io::stdout().flush()?;
                }
            }
            Key::Char(c) => {
                password.push(c);
                print!("*");
                io::stdout().flush()?;
            }
            Key::Space => {
                password.push(' ');
                print!("*");
                io::stdout().flush()?;
            }
            Key::Tab => {
                password.push('\t');
                print!("*");
                io::stdout().flush()?;
            }
            _ => (),
        }
    };
    keys.finish();
    println!();
    Ok(result)
}

fn prompt_new_password(
    theme: &Theme,
    validate: impl Fn(&str) -> Result<()>,
    mut read: impl FnMut(&Theme, &str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    loop {
        let Some(password) = read(
            theme,
            "管理员密码（12–128 个字符，输入显示为星号，Esc 取消）：",
        )?
        else {
            return Ok(None);
        };
        if let Err(error) = validate(&password) {
            theme.error(format!("{error:#}"));
            continue;
        }
        let Some(confirmation) = read(
            theme,
            "再次输入管理员密码以确认（输入显示为星号，Esc 取消）：",
        )?
        else {
            return Ok(None);
        };
        if password != confirmation {
            theme.error("两次输入的密码不一致，请重新输入密码。");
            continue;
        }
        return Ok(Some(password));
    }
}

pub fn ask_new_password(
    theme: &Theme,
    validate: impl Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    if !theme.terminal {
        bail!("管理员密码只能从交互终端输入，请重新打开安装入口");
    }
    prompt_new_password(theme, validate, read_masked_secret)
}

pub fn retry_valid<T>(
    theme: &Theme,
    mut read: impl FnMut() -> Result<Option<T>>,
    mut validate: impl FnMut(T) -> Result<T>,
) -> Result<Option<T>> {
    loop {
        let Some(value) = read()? else {
            return Ok(None);
        };
        match validate(value) {
            Ok(value) => return Ok(Some(value)),
            Err(error) => theme.error(format!("{error:#}")),
        }
    }
}

pub fn wait_back(theme: &Theme, label: &str) -> Result<()> {
    if !theme.interactive {
        return Ok(());
    }
    let _ = select(theme, "操作完成", &[SelectItem::new(label)], 0, true)?;
    Ok(())
}

fn read_line_plain(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 || !input.ends_with('\n') || input.contains('\x1b') {
        return Ok(None);
    }
    Ok(Some(input.trim().to_owned()))
}

fn viewport(total: usize, cursor: usize, max_visible: usize) -> (usize, usize) {
    if total <= max_visible {
        return (0, total);
    }
    let half = max_visible / 2;
    let mut start = cursor.saturating_sub(half);
    if start + max_visible > total {
        start = total - max_visible;
    }
    (start, start + max_visible)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_password_prompts_again_only_for_password_after_invalid_or_mismatch() -> Result<()> {
        let inputs = [
            "short",
            "123456789012",
            "123456789013",
            "123456789012",
            "123456789012",
        ];
        let mut calls = Vec::new();
        let mut index = 0;
        let password = prompt_new_password(
            &Theme::plain(),
            crate::panel::validate_password,
            |_, prompt| {
                calls.push(if prompt.contains("再次输入") {
                    "确认"
                } else {
                    "密码"
                });
                let value = inputs[index].to_owned();
                index += 1;
                Ok(Some(value))
            },
        )?;
        assert_eq!(password.as_deref(), Some("123456789012"));
        assert_eq!(calls, ["密码", "密码", "确认", "密码", "确认"]);
        Ok(())
    }

    #[test]
    fn invalid_username_is_reasked_without_touching_other_inputs() -> Result<()> {
        let mut attempts = 0;
        let name = retry_valid(
            &Theme::plain(),
            || {
                attempts += 1;
                Ok(Some(
                    if attempts == 1 { "   " } else { " 管理员 " }.to_owned(),
                ))
            },
            |name| crate::panel::validate_username(&name),
        )?;
        assert_eq!(name.as_deref(), Some("管理员"));
        assert_eq!(attempts, 2);
        Ok(())
    }
}
