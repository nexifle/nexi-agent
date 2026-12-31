#[path = "view/activity.rs"]
mod activity;
#[path = "view/agents.rs"]
mod agents;
#[path = "view/choices.rs"]
mod choices;
#[path = "view/diff.rs"]
mod diff;
#[path = "view/exec.rs"]
mod exec;
#[path = "view/image_overlay.rs"]
mod image_overlay;
#[path = "view/images.rs"]
pub(crate) mod images;
#[path = "view/logo.rs"]
mod logo;
#[path = "view/mention.rs"]
mod mention;
#[path = "view/resume.rs"]
mod resume;
#[path = "view/selection.rs"]
mod selection;
#[path = "view/shimmer.rs"]
pub(crate) mod shimmer;
#[path = "view/welcome.rs"]
mod welcome;
#[path = "view/workspace.rs"]
mod workspace;
use crate::chat::{Chat, Scroll, clean, draft_rows, prefix, wrap, wrap_words};
use crate::markdown::{self, Document};
use std::collections::BTreeMap;
use std::{
    fmt::Write,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const TEXT_COL: usize = 4;
const STRONG: &str = "\x1b[22;1;39m";
const VALUE: &str = "\x1b[22;39m";
const SECONDARY: &str = "\x1b[22;39;2m";
const COPY_GUTTER: usize = 3;

fn composer_gutter(cols: usize) -> usize {
    if cols >= 28 { 2 } else { 0 }
}

fn copy_column(cols: usize) -> Option<usize> {
    (cols >= 16).then(|| cols - 2)
}

fn history_scrollbar_column(cols: usize, gutter: usize) -> usize {
    cols - gutter.saturating_sub(1)
}

const BASE: &str = RESET;
const COMMAND: &str = "\x1b[1;32m";
const SHELL: &str = "\x1b[1;33m";
pub(crate) const ACCENT: &str = "\x1b[22;33m";
pub(crate) const MUTED: &str = "\x1b[39;2m";
const RESET: &str = "\x1b[0m";

fn paint_inset_row(frame: &mut String, row: usize, cols: usize, gutter: usize, surface: &str) {
    if gutter == 0 {
        write!(frame, "\x1b[{row};1H{surface}\x1b[K").unwrap();
        return;
    }
    // Erase in the native background, then fill only the field. Writing cells
    // also works in terminals that erase with the default background.
    let col = gutter + 1;
    write!(frame, "\x1b[{row};1H{BASE}\x1b[K\x1b[{col}G").unwrap();
    if surface != BASE {
        write!(
            frame,
            "{surface}{:width$}\x1b[{col}G",
            "",
            width = cols - 2 * gutter
        )
        .unwrap();
    }
}

fn prompt(frame: &mut String, base: &str) {
    write!(frame, " {ACCENT}›{base} ").unwrap();
}

fn background_tint(background: [u8; 3], light: bool, amount: u16) -> [u8; 3] {
    let opposite = if light { 0 } else { 255 };
    background.map(|cell| {
        let mixed = u16::from(cell) * (100 - amount) + opposite * amount;
        (mixed / 100) as u8
    })
}

// Keep the same blend on indexed terminals, then approximate the result
// with the xterm gray ramp (232..255, intensities 8..238 in steps of 10).
fn tint_sgr(
    style: shimmer::ShimmerStyle,
    background: [u8; 3],
    amount: u16,
    prefix: &str,
) -> String {
    let rgb = background_tint(background, style.light, amount);
    if style.level == shimmer::ColorLevel::Ansi256 {
        let gray = (shimmer::rgb_luminance(rgb) / 1000).saturating_sub(3) / 10;
        format!("\x1b[{prefix};5;{}m", 232 + gray.min(23))
    } else {
        let [r, g, b] = rgb;
        format!("\x1b[{prefix};2;{r};{g};{b}m")
    }
}
fn draw_logo(
    frame: &mut String,
    (width, height): (usize, usize),
    gutter: usize,
    reserved_top: usize,
    background: Option<[u8; 3]>,
    style: shimmer::ShimmerStyle,
) {
    if style.level == shimmer::ColorLevel::NoColor {
        return;
    }
    let lines = logo::rows(width, height.saturating_sub(reserved_top));
    let Some(first) = lines.first() else {
        return;
    };
    if let (shimmer::ColorLevel::TrueColor, Some(background)) = (style.level, background) {
        let [r, g, b] = background_tint(background, style.light, 14);
        write!(frame, "\x1b[22;38;2;{r};{g};{b}m").unwrap();
    } else {
        frame.push_str(MUTED);
    }
    let top = ((height - lines.len()) / 2 + 1).max(reserved_top + 2);
    let col = gutter + (width - first.len()) / 2 + 1;
    for (offset, line) in lines.iter().enumerate() {
        write!(frame, "\x1b[{};{col}H{line}", top + offset).unwrap();
    }
    frame.push_str(RESET);
}

/// One-line hint shown while no model is configured (local mode).
pub(crate) const LOCAL_NOTE: &str = "No model configured — run /provider to add one";

/// Composer placeholder. A configuration that resolves to no model explains the
/// one thing the user has to do; the hint lives only here, so it is never
/// repeated into the history and disappears once a model is configured.
pub(crate) fn placeholder(chat: &Chat) -> &'static str {
    if chat.waiting {
        "Guide the agent…"
    } else if chat.status.is_none() && !chat.config.providers.is_empty() {
        LOCAL_NOTE
    } else {
        "Type a message…"
    }
}

fn decimal(value: f64) -> String {
    format!("{value:.1}").trim_end_matches(".0").to_owned()
}

fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < MB {
        format!("{} KB", decimal(value / KB))
    } else {
        format!("{} MB", decimal(value / MB))
    }
}

fn tokens(count: u64) -> String {
    let mut value = count as f64;
    for unit in ["", "K", "M", "B", "T", "P", "E"] {
        if value < 999.95 {
            return format!("{}{unit}", decimal(value));
        }
        value /= 1000.0;
    }
    count.to_string()
}

fn context_ratio(chat: &Chat) -> Option<f64> {
    let used = chat.displayed_totals().last_input?;
    let window = chat.context_window.filter(|&n| n > 0)?;
    Some(used.min(window) as f64 / window as f64)
}

fn marked(value: String, estimated: bool) -> String {
    if estimated {
        format!("~{value}")
    } else {
        value
    }
}

fn throughput(chat: &Chat) -> Option<String> {
    let output = chat.usage.output.or(chat.estimate.output)?;
    let rate = chat.estimate.rate(output)?;
    Some(marked(decimal(rate), chat.usage.output.is_none()))
}

fn cache_percent(rate: f64) -> String {
    if rate > 0.0 && rate < 0.05 {
        "<0.1".into()
    } else {
        decimal(rate)
    }
}

fn status_text(text: &str) -> String {
    clean(&crate::team::strip_ansi(text)).replace('\n', " ")
}

fn model_parts(status: &str) -> (Option<&str>, &str) {
    match status
        .strip_prefix('(')
        .and_then(|text| text.split_once(") "))
    {
        Some((provider, model)) => (Some(provider), model),
        None => (None, status),
    }
}

fn effort_label(chat: &Chat) -> Option<String> {
    chat.effort
        .as_deref()
        .or(chat.status.as_ref().map(|_| "default"))
        .map(status_text)
}

fn model_label(status: &str, width: usize) -> String {
    let status = status_text(status);
    if status.width() <= width {
        return status;
    }
    let (_, model) = model_parts(&status);
    if model.width() <= width {
        return model.into();
    }
    let Some(width) = width.checked_sub(1) else {
        return String::new();
    };
    let family = model
        .split(['-', '_', '.', ' ', '/'])
        .next()
        .unwrap_or(model);
    let head_width = width
        .div_ceil(2)
        .max(family.width().min(width.saturating_sub(2)));
    let head = prefix(model, head_width);
    let tail = suffix(model, width - head.width());
    format!("{head}…{tail}")
}

pub(crate) fn usage_details(chat: &Chat) -> String {
    let totals = chat.displayed_totals();
    let count = |value: Option<u64>, estimated| {
        value.map_or_else(|| "—".into(), |n| marked(n.to_string(), estimated))
    };
    let status = status_text(chat.status.as_deref().unwrap_or("local"));
    let (provider, model) = model_parts(&status);
    let mut text = format!("Model         {model}");
    if let Some(provider) = provider {
        write!(text, "\nProvider      {provider}").unwrap();
    }
    if chat.status.is_some()
        && let Some(target) = chat.cache_target()
    {
        let id = status_text(&target.model_id);
        if id != model {
            write!(text, "\nModel ID      {id}").unwrap();
        }
        if provider.is_none() {
            write!(
                text,
                "\nProvider      {}",
                status_text(&target.provider_key)
            )
            .unwrap();
        }
    }
    write!(
        text,
        "\nEffort        {}\nInput tokens  {}\nOutput tokens {}\nTotal tokens  {}",
        effort_label(chat).as_deref().unwrap_or("—"),
        count(totals.input, totals.input_estimated),
        count(totals.output, totals.output_estimated),
        count(totals.total(), totals.total_estimated()),
    )
    .unwrap();
    if let Some(ratio) = context_ratio(chat) {
        write!(
            text,
            "\nContext       {}% ({} / {})",
            marked(decimal(ratio * 100.0), totals.last_input_estimated),
            totals.last_input.unwrap(),
            chat.context_window.unwrap()
        )
        .unwrap();
    }
    if let Some(rate) = throughput(chat) {
        write!(text, "\nOutput rate   {rate} tok/s").unwrap();
    }
    for (label, rate) in [
        ("Cached input", chat.totals.cache_rate()),
        ("Cache hit rate", chat.totals.hit_rate()),
    ] {
        if let Some(rate) = rate {
            write!(text, "\n{label}  {}%", cache_percent(rate)).unwrap();
        }
    }
    text
}

fn stats_height(totals: crate::usage::SessionUsage, cols: usize, rows: usize) -> usize {
    if cols < 16 || rows < 8 {
        return 0;
    }
    1 + usize::from(totals.input.is_some() || totals.output.is_some() || totals.total().is_some())
}

#[cfg(test)]
pub(crate) fn footer(frame: &mut String, chat: &Chat, cols: usize, rows: usize) -> usize {
    let height = stats_height(chat.displayed_totals(), cols, rows);
    if height != 0 {
        let mut spans = Vec::new();
        let mut text = Vec::new();
        draw_stats(
            frame,
            chat,
            cols,
            (rows - height + 1, height),
            None,
            (&mut spans, &mut text),
        );
    }
    height
}

fn draw_runs_selected(
    frame: &mut String,
    runs: &[(&'static str, String)],
    first_style_implicit: bool,
    sel: Option<&(Range<usize>, &str)>,
) {
    let Some((range, sel_style)) = sel else {
        for (idx, (style, text)) in runs.iter().enumerate() {
            if idx == 0 && first_style_implicit {
                frame.push_str(text);
            } else {
                write!(frame, "{style}{text}").unwrap();
            }
        }
        return;
    };
    let mut offset = 0;
    let mut after_sel = false;
    for (idx, (style, text)) in runs.iter().enumerate() {
        let end = offset + text.len();
        let a = range.start.max(offset);
        let b = range.end.min(end);
        if a < b {
            let local_a = selection::clamp_char_boundary(text, a - offset);
            let local_b = selection::clamp_char_boundary(text, b - offset);
            if local_a > 0 {
                if idx == 0 && first_style_implicit && !after_sel {
                    frame.push_str(&text[..local_a]);
                } else {
                    write!(frame, "{style}{}", &text[..local_a]).unwrap();
                }
            }
            if local_a < local_b {
                write!(frame, "{sel_style}{}{RESET}", &text[local_a..local_b]).unwrap();
                after_sel = true;
            }
            if local_b < text.len() {
                write!(frame, "{style}{}", &text[local_b..]).unwrap();
            }
        } else if idx == 0 && first_style_implicit && !after_sel {
            frame.push_str(text);
        } else {
            write!(frame, "{style}{text}").unwrap();
        }
        offset = end;
    }
}

fn runs_text(runs: &[(&'static str, String)]) -> String {
    let mut out = String::new();
    for (_, text) in runs {
        out.push_str(text);
    }
    out
}

fn draw_stats(
    frame: &mut String,
    chat: &Chat,
    cols: usize,
    (top, height): (usize, usize),
    selection: Option<(&selection::Selection, &str)>,
    (footer_rows, footer_lines_text): (&mut Vec<selection::RowSpan>, &mut Vec<String>),
) {
    footer_rows.clear();
    footer_lines_text.clear();
    let margin = 2;
    let width = cols - 2 * margin;
    let totals = chat.displayed_totals();
    let ratio = context_ratio(chat);
    let percent = ratio.map(|ratio| {
        marked(
            format!("{}%", decimal(ratio * 100.0)),
            totals.last_input_estimated,
        )
    });
    // Context window of the active model, appended to the `ctx` reading.
    let window = chat
        .context_window
        .filter(|&n| n > 0)
        .map(|n| format!(" / {}", crate::config::format_context(n)))
        .unwrap_or_default();
    let context_value = match (&percent, window.is_empty()) {
        (Some(percent), _) => percent.as_str(),
        (None, false) => "—",
        (None, true) => "",
    };
    let wide = width >= 54;
    let context_top = if (wide || height == 1) && !context_value.is_empty() {
        format!("ctx {context_value}")
    } else {
        String::new()
    };
    let context_space = context_top.width() + usize::from(!context_top.is_empty()) * 2;
    let effort = effort_label(chat)
        .map(|effort| compact(&effort, width.saturating_sub(context_space + 4).min(12)));
    let effort = effort.as_deref().unwrap_or("");
    let gap = if effort.is_empty() { 0 } else { 2 };
    let status = chat.status.as_deref().unwrap_or("local");
    let model_budget = width.saturating_sub(context_space + effort.width() + gap);
    let model = model_label(status, model_budget);
    // The model label and effort claim the row first: the window size joins the
    // context reading only while the full label still fits beside it.
    let window_top = if !context_top.is_empty()
        && status_text(status).width() + window.width() <= model_budget
    {
        window.as_str()
    } else {
        ""
    };
    let context_top = format!("{context_top}{window_top}");
    let context_space = context_top.width() + usize::from(!context_top.is_empty()) * 2;

    let mut left_runs: Vec<(&'static str, String)> = Vec::new();
    let (provider, name) = model_parts(&model);
    if let Some(provider) = provider {
        left_runs.push((SECONDARY, format!("({provider}) ")));
    }
    left_runs.push((STRONG, name.to_owned()));
    if !effort.is_empty() {
        left_runs.push((SECONDARY, format!("{:gap$}{effort}", "")));
    }
    let mut right_runs: Vec<(&'static str, String)> = Vec::new();
    let mut right_col = None;
    if !context_top.is_empty() {
        const METER_WIDTH: usize = 8;
        let col = cols + 1 - margin - context_top.width();
        let room = width.saturating_sub(model.width() + effort.width() + gap + context_space);
        if room > METER_WIDTH
            && let Some(ratio) = ratio
            && let Some(percent) = percent.as_deref()
        {
            let col = col - METER_WIDTH - 1;
            let filled = (ratio * METER_WIDTH as f64).round() as usize;
            let empty = METER_WIDTH - filled;
            right_col = Some(col);
            right_runs.push((SECONDARY, "ctx ".to_owned()));
            right_runs.push((ACCENT, "█".repeat(filled)));
            right_runs.push((SECONDARY, format!("{} ", "░".repeat(empty))));
            right_runs.push((VALUE, percent.to_owned()));
            if !window_top.is_empty() {
                right_runs.push((SECONDARY, window_top.to_owned()));
            }
        } else {
            right_col = Some(col);
            right_runs.push((SECONDARY, context_top.clone()));
        }
    }
    let left_text = runs_text(&left_runs);
    let right_text = runs_text(&right_runs);
    let right_byte_start = if !left_text.is_empty() && !right_text.is_empty() {
        left_text.len() + 2
    } else {
        0
    };
    let line0 = match (left_text.is_empty(), right_text.is_empty()) {
        (false, false) => format!("{left_text}  {right_text}"),
        (false, true) => left_text.clone(),
        (true, false) => right_text.clone(),
        (true, true) => String::new(),
    };
    footer_lines_text.push(line0);
    if !left_text.is_empty() {
        footer_rows.push(selection::RowSpan {
            region: selection::RegionId::Footer,
            screen_row: top - 1,
            box_left: margin + 1,
            col_start: margin + 1,
            col_end: margin + 1 + left_text.width(),
            logical_line: 0,
            byte_start: 0,
            byte_end: left_text.len(),
            text: left_text.clone(),
        });
    }
    if let Some(col) = right_col
        && !right_text.is_empty()
    {
        footer_rows.push(selection::RowSpan {
            region: selection::RegionId::Footer,
            screen_row: top - 1,
            box_left: col,
            col_start: col,
            col_end: col + right_text.width(),
            logical_line: 0,
            byte_start: right_byte_start,
            byte_end: right_byte_start + right_text.len(),
            text: right_text.clone(),
        });
    }
    let left_sel = selection.and_then(|(s, style)| {
        s.row_slice(selection::RegionId::Footer, 0, 0, left_text.len())
            .map(|r| (r, style))
    });
    let right_sel = selection.and_then(|(s, style)| {
        s.row_slice(
            selection::RegionId::Footer,
            0,
            right_byte_start,
            right_byte_start + right_text.len(),
        )
        .map(|r| (r, style))
    });
    write!(frame, "\x1b[{top};1H{BASE}\x1b[K{:margin$}", "").unwrap();
    draw_runs_selected(frame, &left_runs, false, left_sel.as_ref());
    if let Some(col) = right_col {
        write!(frame, "\x1b[{col}G").unwrap();
        draw_runs_selected(frame, &right_runs, true, right_sel.as_ref());
    }

    frame.push_str(RESET);
    if height == 1 {
        return;
    }

    // Narrow panes move `ctx` to the count row, where the window size rides
    // along only while every other field still fits.
    let ctx_on_row = !wide && !context_value.is_empty();
    let ctx_row = stats_row(
        chat,
        totals,
        ctx_on_row.then_some((context_value, "")),
        width,
    );
    let with_window = (ctx_on_row && !window.is_empty())
        .then(|| stats_row(chat, totals, Some((context_value, window.as_str())), width));
    // The window size stays only when it costs nothing else: every field of the
    // plain row remains and the total keeps its full text.
    let keeps_row = |full: &(Vec<Stat>, Vec<Stat>, bool)| {
        full.0.len() == ctx_row.0.len()
            && full.1.len() == ctx_row.1.len()
            && full.0.last().map(|field| (&field.value, &field.suffix))
                == ctx_row.0.last().map(|field| (&field.value, &field.suffix))
    };
    let (left, right, dots) = match with_window {
        Some(full) if keeps_row(&full) => full,
        _ => ctx_row,
    };

    let left_runs = stat_group_runs(&left, dots);
    let right_runs = stat_group_runs(&right, dots);
    let left_text = runs_text(&left_runs);
    let right_text = runs_text(&right_runs);
    let right_byte_start = if !left_text.is_empty() && !right_text.is_empty() {
        left_text.len() + 2
    } else {
        0
    };
    let line1 = match (left_text.is_empty(), right_text.is_empty()) {
        (false, false) => format!("{left_text}  {right_text}"),
        (false, true) => left_text.clone(),
        (true, false) => right_text.clone(),
        (true, true) => String::new(),
    };
    footer_lines_text.push(line1);
    if !left_text.is_empty() {
        footer_rows.push(selection::RowSpan {
            region: selection::RegionId::Footer,
            screen_row: top,
            box_left: margin + 1,
            col_start: margin + 1,
            col_end: margin + 1 + left_text.width(),
            logical_line: 1,
            byte_start: 0,
            byte_end: left_text.len(),
            text: left_text.clone(),
        });
    }
    let right_col = if !right.is_empty() {
        let gap = if dots { 3 } else { 2 };
        let right_width = right.iter().map(Stat::width).sum::<usize>() + (right.len() - 1) * gap;
        let col = cols + 1 - margin - right_width;
        footer_rows.push(selection::RowSpan {
            region: selection::RegionId::Footer,
            screen_row: top,
            box_left: col,
            col_start: col,
            col_end: col + right_text.width(),
            logical_line: 1,
            byte_start: right_byte_start,
            byte_end: right_byte_start + right_text.len(),
            text: right_text.clone(),
        });
        Some(col)
    } else {
        None
    };
    let left_sel = selection.and_then(|(s, style)| {
        s.row_slice(selection::RegionId::Footer, 1, 0, left_text.len())
            .map(|r| (r, style))
    });
    let right_sel = selection.and_then(|(s, style)| {
        s.row_slice(
            selection::RegionId::Footer,
            1,
            right_byte_start,
            right_byte_start + right_text.len(),
        )
        .map(|r| (r, style))
    });

    write!(frame, "\x1b[{};1H{BASE}\x1b[K{:margin$}", top + 1, "").unwrap();
    draw_runs_selected(frame, &left_runs, false, left_sel.as_ref());
    if let Some(col) = right_col {
        write!(frame, "\x1b[{col}G").unwrap();
        draw_runs_selected(frame, &right_runs, false, right_sel.as_ref());
    }
    frame.push_str(RESET);
}

/// Second stats row: session counts on the left, live rates on the right. The
/// `ctx` field carries its own value and optional window note so the note can
/// be dropped without touching the rest of the row.
fn stats_row(
    chat: &Chat,
    totals: crate::usage::SessionUsage,
    ctx: Option<(&str, &str)>,
    width: usize,
) -> (Vec<Stat>, Vec<Stat>, bool) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    if let Some((value, note)) = ctx {
        right.push(Stat::new("ctx ", value.to_owned(), note));
    }
    let mut total = totals.total().map(|n| {
        let amount = marked(tokens(n), totals.total_estimated());
        let unit = if n == 1 { " token" } else { " tokens" };
        Stat::new("", amount, unit)
    });
    let context_width = right.first().map_or(0, Stat::width);
    if let Some(total) = &mut total {
        let budget = width.saturating_sub(context_width + usize::from(context_width != 0) * 2);
        if total.width() > budget {
            total.suffix.clear();
            total.value = compact(&total.value, budget);
        }
        total.value_style = STRONG;
    }
    let mut used = total.as_ref().map_or(0, Stat::width) + context_width;
    if total.is_some() && context_width != 0 {
        used += 2;
    }
    for (count, arrow, estimated, color) in [
        (totals.input, "↑ ", totals.input_estimated, ACCENT),
        (totals.output, "↓ ", totals.output_estimated, COMMAND),
    ] {
        if let Some(count) = count {
            let mut field = Stat::new(arrow, marked(tokens(count), estimated), "");
            field.label_style = color;
            push_stat(&mut left, field, &mut used, width);
        }
    }
    left.extend(total);
    if let Some(rate) = throughput(chat) {
        push_stat(&mut right, Stat::new("", rate, " tok/s"), &mut used, width);
    }
    for (label, rate) in [
        ("cache ", chat.totals.cache_rate()),
        ("hit ", chat.totals.hit_rate()),
    ] {
        if let Some(rate) = rate.filter(|&rate| rate > 0.0) {
            let field = Stat::new(label, format!("{}%", cache_percent(rate)), "");
            push_stat(&mut right, field, &mut used, width);
        }
    }
    let separators = left.len().saturating_sub(1) + right.len().saturating_sub(1);
    let dots = used + separators <= width;
    (left, right, dots)
}

struct Stat {
    label: &'static str,
    value: String,
    suffix: String,
    label_style: &'static str,
    value_style: &'static str,
}

impl Stat {
    fn new(label: &'static str, value: String, suffix: impl Into<String>) -> Self {
        Self {
            label,
            value,
            suffix: suffix.into(),
            label_style: SECONDARY,
            value_style: VALUE,
        }
    }

    fn width(&self) -> usize {
        self.label.width() + self.value.width() + self.suffix.width()
    }
}

fn push_stat(group: &mut Vec<Stat>, field: Stat, used: &mut usize, width: usize) {
    let cells = field.width() + usize::from(*used != 0) * 2;
    if *used + cells <= width {
        *used += cells;
        group.push(field);
    }
}

fn stat_group_runs(group: &[Stat], dots: bool) -> Vec<(&'static str, String)> {
    let mut runs = Vec::new();
    for (index, field) in group.iter().enumerate() {
        if index != 0 {
            runs.push((SECONDARY, if dots { " · " } else { "  " }.to_owned()));
        }
        if !field.label.is_empty() {
            runs.push((field.label_style, field.label.to_owned()));
        }
        runs.push((field.value_style, field.value.clone()));
        if !field.suffix.is_empty() {
            runs.push((SECONDARY, field.suffix.clone()));
        }
    }
    runs
}

fn compact(text: &str, limit: usize) -> String {
    let text = clean(text).replace('\n', " ");
    if text.width() <= limit {
        return text;
    }
    if limit == 0 {
        return String::new();
    }
    format!("…{}", suffix(&text, limit - 1))
}

fn suffix(text: &str, width: usize) -> &str {
    let mut start = text.len();
    let mut used = 0;
    for (i, part) in text.grapheme_indices(true).rev() {
        used += part.width();
        if used > width {
            break;
        }
        start = i;
    }
    &text[start..]
}

fn wrap_message(mark: char, text: &str, width: usize, start: impl FnMut(usize)) {
    if matches!(mark, '›' | '●' | '!') && width >= 12 {
        wrap_words(text, width, start);
    } else {
        wrap(text, width, start);
    }
}

pub(crate) fn has_fullscreen_overlay(chat: &Chat) -> bool {
    chat.panel.is_some() || has_fullscreen_picker(chat) || chat.image_overlay.is_some()
}

fn has_fullscreen_picker(chat: &Chat) -> bool {
    chat.picker
        .as_ref()
        .is_some_and(|picker| picker.inline_command().is_none())
}

fn spinner_glyph(shimmer: shimmer::ShimmerFrame) -> &'static str {
    let tick = if shimmer.style.level.is_animated() {
        shimmer.tick
    } else {
        0
    };
    shimmer::spinner(tick)
}

fn write_gutter(frame: &mut String, color: &str, icon: &str) {
    write!(frame, " {color}{icon}{BASE} ").unwrap();
}

fn merged_pending_id(chat: &Chat) -> Option<usize> {
    (!chat.pending_calls.is_empty())
        .then(|| chat.last_activity().map(|(id, _)| id))
        .flatten()
}

fn merges_pending_into_last_activity(chat: &Chat) -> bool {
    merged_pending_id(chat).is_some()
}

fn pending_actions(calls: &[crate::llm::StreamingCall]) -> Vec<crate::chat::Action> {
    let parallel = calls.len() > 1;
    calls
        .iter()
        .map(|call| {
            let edit_write = call.name_ready && matches!(call.name.as_str(), "write" | "edit");
            let show_size = if parallel && edit_write {
                call.bytes > 0
            } else {
                call.bytes >= 256 && (edit_write || call.target.is_empty())
            };
            let size = show_size.then(|| format_bytes(call.bytes));
            let target = match (call.target.is_empty(), size) {
                (true, None) => String::new(),
                (true, Some(size)) => size,
                (false, None) => call.target.clone(),
                (false, Some(size)) => format!("{} · {size}", call.target),
            };
            crate::chat::Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: if call.name_ready {
                    call.name.clone()
                } else {
                    String::new()
                },
                target,
                state: crate::chat::ActionState::Running,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum MessageImageRow {
    Text { start: usize, end: usize },
    Spacer,
    CardPad { slot: usize },
    CardHeader { slot: usize },
    Image { slot: usize, image_row: usize },
}

struct ImageCard {
    label: String,
    meta: Option<String>,
    card_width: usize,
    pad_x: usize,
}

struct ImageSlot {
    path: PathBuf,
    max_cols: u16,
    columns: u16,
    rows: u16,
    card: Option<ImageCard>,
}

struct MessageImageLayout {
    slots: Vec<ImageSlot>,
    rows: Vec<MessageImageRow>,
}

#[derive(Clone, Copy)]
struct ImageSlice {
    msg_id: usize,
    slot: usize,
    image_row: usize,
    col: usize,
    row: usize,
}

#[derive(Default)]
struct History {
    inspector: exec::Inspector,
    activity: BTreeMap<usize, activity::Rows>,
    activity_preferences: BTreeMap<usize, activity::Preference>,
    active_activity: Option<usize>,
    oldest_diff: Option<(usize, usize)>,
    pending_activity: activity::Rows,
    activity_dirty: Option<usize>,
    activity_epoch: u64,
    activity_focus: Option<usize>,
    activity_reveal: bool,
    surface: Option<String>,
    width: usize,
    padded: bool,
    // Largest unwrapped paragraph. Wider terminals can reuse the same offsets.
    max_width: usize,
    indexed: usize,
    stream: Option<(usize, usize, usize)>,
    parsed: usize,
    documents: BTreeMap<usize, Document>,
    image_layouts: BTreeMap<usize, MessageImageLayout>,
    markdown_links: BTreeMap<usize, Vec<(Range<usize>, PathBuf)>>,
    images_dirty: bool,
    images_epoch: u64,
    // Each message already implies one line. Only continuations need offsets.
    extra: Vec<(usize, usize)>,
    // None follows the live end. Otherwise keep the first visible line pinned.
    top: Option<usize>,
    grab: Option<(bool, usize)>,
}

fn has_padding(role: char) -> bool {
    matches!(role, '›' | '●' | '!' | '◆' | '·' | '$')
}

impl History {
    // Continuation k of the index occupies visual row message_id + k + 1.
    fn start(&self, row: usize) -> (usize, usize) {
        let (mut lo, mut hi) = (0, self.extra.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (id, offset) = self.extra[mid];
            match (id + mid + 1).cmp(&row) {
                std::cmp::Ordering::Equal => return (id, offset),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        (row - lo, 0)
    }

    fn update(&mut self, chat: &Chat, width: usize, padded: bool) {
        self.update_with_images(chat, width, padded, None, None, None);
    }

    fn update_with_images(
        &mut self,
        chat: &Chat,
        width: usize,
        padded: bool,
        graphics: Option<images::TerminalGraphics>,
        cell_size: Option<(u32, u32)>,
        mut cache: Option<&mut images::decode::ImageCache>,
    ) {
        let active = activity::active_id(chat);
        // Evicting an old diff also removes its preview rows from cached history.
        let oldest_diff = chat.edit_diffs.front().copied();
        let evicted = self.oldest_diff.filter(|&key| Some(key) != oldest_diff);
        self.oldest_diff = oldest_diff;
        let dirty = self
            .inspector
            .dirty_from
            .take()
            .into_iter()
            .chain(self.activity_dirty.take())
            .chain(evicted.map(|(id, _)| id))
            .chain(
                (self.active_activity != active)
                    .then_some(self.active_activity)
                    .flatten(),
            )
            .chain((self.active_activity != active).then_some(active).flatten())
            .min();
        self.active_activity = active;
        let mut anchor = self.top.map(|i| self.start(i));
        let activity_anchor = anchor.and_then(|(id, offset)| {
            let offset = offset.checked_sub(usize::from(self.padded))?;
            self.activity.get(&id)?.rows.get(offset).copied()
        });
        let images_dirty = std::mem::take(&mut self.images_dirty);
        if images_dirty {
            self.images_epoch = self.images_epoch.wrapping_add(1);
        }
        if images_dirty
            || self.padded != padded
            || (self.width != width && self.width.min(width) < self.max_width)
        {
            if let Some((id, offset)) = &mut anchor
                && self.padded != padded
                && chat
                    .messages
                    .get(*id)
                    .is_some_and(|(mark, _)| has_padding(*mark))
            {
                *offset = if padded {
                    offset.saturating_add(1)
                } else {
                    offset.saturating_sub(1)
                };
            }
            self.extra.clear();
            self.indexed = 0;
            self.parsed = 0;
            self.max_width = 0;
            self.image_layouts.clear();
            self.markdown_links.clear();
        }
        // Only the current text or activity block changes in place.
        let stream = chat
            .streaming
            .map(|id| (id, chat.messages[id].1.len(), 0))
            .or_else(|| {
                chat.last_activity().map(|(id, group)| {
                    (
                        id,
                        group.actions.len() * 2 + usize::from(group.running()),
                        chat.pending_calls.len(),
                    )
                })
            });
        if let Some(id) = dirty {
            self.activity_epoch = self.activity_epoch.wrapping_add(1);
            self.indexed = self.indexed.min(id);
            self.parsed = self.parsed.min(id);
        }
        if self.stream != stream || dirty.is_some() {
            for &(id, _, _) in self.stream.iter().chain(stream.iter()) {
                self.indexed = self.indexed.min(id);
                self.parsed = self.parsed.min(id);
            }
            let cut = self.parsed;
            self.extra
                .truncate(self.extra.partition_point(|&(msg, _)| msg < cut));
            let _ = self.documents.split_off(&cut);
            let _ = self.activity.split_off(&cut);
            let _ = self.image_layouts.split_off(&cut);
            let _ = self.markdown_links.split_off(&cut);
            self.stream = stream;
        }
        self.width = width;
        self.padded = padded;
        let merged_id = merged_pending_id(chat);
        let inline_supported = graphics
            .is_some_and(|g| g.protocol != images::ImageProtocol::Sixel || cell_size.is_some());
        for (id, (mark, text)) in chat.messages.iter().enumerate().skip(self.parsed) {
            let pad = padded && has_padding(*mark);
            if pad && id > 0 {
                let prev = id - 1;
                let (role, source) = &chat.messages[prev];
                if has_padding(*role) && (*role == '›') == (*mark == '›') {
                    let separator = if *role == '◆' {
                        usize::MAX
                    } else if let Some(layout) = self.image_layouts.get(&prev) {
                        if *role == '›' {
                            layout.rows.len() + 1
                        } else {
                            usize::MAX
                        }
                    } else {
                        self.documents
                            .get(&prev)
                            .map_or(source.len(), |d| d.text.len())
                            + 2
                    };
                    // A streamed reply may have already consumed the separator.
                    if self.extra.last() == Some(&(prev, separator)) {
                        self.extra.pop();
                    }
                }
            }
            if let Some(group) = chat.activities.get(&id) {
                let pending = if merged_id == Some(id) {
                    chat.pending_calls.len()
                } else {
                    0
                };
                let mut layout = activity::Rows::new(
                    group,
                    pending,
                    active == Some(id) || group.running() || pending > 0,
                    self.activity_preferences
                        .get(&id)
                        .copied()
                        .unwrap_or_default(),
                    self.inspector
                        .selected_index(id)
                        .map(|index| (index, self.inspector.rows(id))),
                );
                // The implicit row is either the first activity row or top padding.
                self.extra
                    .extend((1..layout.rows.len() + usize::from(pad)).map(|row| (id, row)));
                layout.focused = self.activity_focus == Some(id);
                self.activity.insert(id, layout);
                if pad {
                    self.extra.push((id, usize::MAX));
                }
                continue;
            }
            if (id >= self.parsed || self.documents.get(&id).is_some_and(|d| d.has_table))
                && matches!(mark, '›' | '●')
            {
                if let Some(doc) =
                    markdown::parse(text, width, chat.images(Some(id)).map(|(range, _)| range))
                {
                    self.documents.insert(id, doc);
                } else {
                    self.documents.remove(&id);
                }
            }
            let doc = self.documents.get(&id);
            let mut md_links: Vec<(Range<usize>, PathBuf)> = Vec::new();
            if let Some(doc) = doc {
                for md_img in &doc.markdown_images {
                    if let Some(path) =
                        images::decode::resolve_local_image_path(&md_img.dest, &chat.root)
                    {
                        md_links.push((md_img.range.clone(), path));
                    }
                }
            }
            let mut fitted_items: Vec<(Range<usize>, bool, usize)> = Vec::new();
            let mut slots: Vec<ImageSlot> = Vec::new();
            if inline_supported
                && matches!(mark, '›' | '●')
                && let (Some(g), Some(cache)) = (graphics, cache.as_deref_mut())
            {
                let max_cols = width.min(u16::MAX as usize) as u16;
                for (range, path) in &md_links {
                    cache.request_meta(path);
                    if let Some(Ok(meta)) = cache.metadata(path)
                        && let Some((columns, rows)) = images::TranscriptImage::fit_inline_size(
                            meta, max_cols, g.protocol, cell_size,
                        )
                    {
                        let slot = slots.len();
                        slots.push(ImageSlot {
                            path: path.clone(),
                            max_cols,
                            columns,
                            rows,
                            card: None,
                        });
                        fitted_items.push((range.clone(), true, slot));
                    }
                }
                let unit_x = image_overlay::cols_per_row(cell_size);
                let pad_x = if width >= 16 { unit_x } else { 1 }.min(width.saturating_sub(2) / 2);
                let max_img_cols = width
                    .saturating_sub(2 * pad_x)
                    .max(1)
                    .min(u16::MAX as usize) as u16;
                for (idx, (raw_range, path)) in chat.images(Some(id)).enumerate() {
                    let range = doc
                        .and_then(|d| d.images.get(idx))
                        .unwrap_or(raw_range)
                        .clone();
                    cache.request_meta(path);
                    if let Some(Ok(meta)) = cache.metadata(path)
                        && let Some((columns, rows)) = images::TranscriptImage::fit_inline_size(
                            meta,
                            max_img_cols,
                            g.protocol,
                            cell_size,
                        )
                    {
                        let label = text
                            .get(raw_range.clone())
                            .map(|s| s.trim_start_matches('[').trim_end_matches(']').trim())
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("#image {}", idx + 1));
                        let meta_label = Some(format!(
                            "{} · {} × {} · {}",
                            meta.format_label,
                            meta.source_size.0,
                            meta.source_size.1,
                            image_overlay::format_size(meta.file_bytes)
                        ));
                        let header_min_w =
                            label.width() + meta_label.as_ref().map_or(0, |s| 2 + s.width()) + 2;
                        let max_inner = width.saturating_sub(2 * pad_x);
                        let inner_w = usize::from(columns).max(header_min_w).min(max_inner);
                        let card_width = (inner_w + 2 * pad_x).min(width);
                        let slot = slots.len();
                        slots.push(ImageSlot {
                            path: path.to_path_buf(),
                            max_cols: max_img_cols,
                            columns,
                            rows,
                            card: Some(ImageCard {
                                label,
                                meta: meta_label,
                                card_width,
                                pad_x,
                            }),
                        });
                        fitted_items.push((range, false, slot));
                    }
                }
            }
            if !md_links.is_empty() {
                self.markdown_links.insert(id, md_links);
            }
            if !slots.is_empty() {
                let mut starts = Vec::new();
                if let Some(doc) = self.documents.get_mut(&id) {
                    doc.wrap(width, |start| starts.push(start));
                } else {
                    wrap_message(*mark, text, width, |start| starts.push(start));
                }
                let visible = self
                    .documents
                    .get(&id)
                    .map_or(text.as_str(), |d| d.text.as_str());
                self.max_width = self.max_width.max(visible.len());
                if starts.is_empty() {
                    starts.push(0);
                }
                fitted_items.sort_by_key(|(range, _, _)| (range.start, range.end));
                let mut placed = vec![false; fitted_items.len()];
                let mut rows = Vec::new();
                let filled_card = self.surface.is_some();
                let push_slot = |rows: &mut Vec<MessageImageRow>, slot: usize, after_text: bool| {
                    let s = &slots[slot];
                    let img_rows = usize::from(s.rows);
                    if s.card.is_some() {
                        rows.push(MessageImageRow::Spacer);
                        if filled_card {
                            rows.push(MessageImageRow::CardPad { slot });
                            rows.push(MessageImageRow::CardHeader { slot });
                            rows.push(MessageImageRow::CardPad { slot });
                            for r in 0..img_rows {
                                rows.push(MessageImageRow::Image { slot, image_row: r });
                            }
                            rows.push(MessageImageRow::CardPad { slot });
                        } else {
                            rows.push(MessageImageRow::CardHeader { slot });
                            rows.push(MessageImageRow::CardPad { slot });
                            for r in 0..img_rows {
                                rows.push(MessageImageRow::Image { slot, image_row: r });
                            }
                        }
                    } else {
                        if after_text {
                            rows.push(MessageImageRow::Spacer);
                        }
                        for r in 0..img_rows {
                            rows.push(MessageImageRow::Image { slot, image_row: r });
                        }
                    }
                };
                for (line_idx, &ls) in starts.iter().enumerate() {
                    let le = starts
                        .get(line_idx + 1)
                        .copied()
                        .unwrap_or(visible.len())
                        .min(visible.len());
                    let slice = &visible[ls..le];
                    let trimmed = slice.trim();
                    let trim_start = ls + (slice.len() - slice.trim_start().len());
                    let trim_end = trim_start + trimmed.len();
                    let standalone =
                        fitted_items
                            .iter()
                            .enumerate()
                            .find_map(|(i, (range, is_md, slot))| {
                                (*is_md
                                    && !placed[i]
                                    && !trimmed.is_empty()
                                    && range.start <= trim_start
                                    && range.end >= trim_end)
                                    .then_some((i, *slot))
                            });
                    if let Some((i, slot)) = standalone {
                        placed[i] = true;
                        let needs_spacer = match rows.last() {
                            Some(MessageImageRow::Text { start, end }) => {
                                !visible[*start..*end].trim().is_empty()
                            }
                            Some(
                                MessageImageRow::CardPad { .. } | MessageImageRow::Image { .. },
                            ) => true,
                            _ => false,
                        };
                        push_slot(&mut rows, slot, needs_spacer);
                        continue;
                    }
                    if !trimmed.is_empty()
                        && matches!(
                            rows.last(),
                            Some(MessageImageRow::CardPad { .. } | MessageImageRow::Image { .. })
                        )
                    {
                        rows.push(MessageImageRow::Spacer);
                    }
                    rows.push(MessageImageRow::Text { start: ls, end: le });
                    for (i, (range, _, slot)) in fitted_items.iter().enumerate() {
                        if !placed[i] && range.end > ls && range.end <= le {
                            placed[i] = true;
                            push_slot(&mut rows, *slot, true);
                        }
                    }
                }
                for (i, (_, _, slot)) in fitted_items.iter().enumerate() {
                    if !placed[i] {
                        let after_text = !rows.is_empty();
                        push_slot(&mut rows, *slot, after_text);
                    }
                }
                let row_count = rows.len();
                self.extra
                    .extend((1..row_count + usize::from(pad)).map(|row| (id, row)));
                self.image_layouts
                    .insert(id, MessageImageLayout { slots, rows });
                if pad {
                    let sentinel = if *mark == '›' {
                        row_count + 1
                    } else {
                        usize::MAX
                    };
                    self.extra.push((id, sentinel));
                }
                continue;
            }
            let doc = self.documents.get(&id);
            let visible = doc.map_or(text.as_str(), |d| d.text.as_str());
            self.max_width = self.max_width.max(visible.len());
            if !pad && visible.len() <= width && visible.is_ascii() && !visible.contains('\n') {
                continue;
            }
            let len = visible.len();
            let line = |start| {
                if pad || start > 0 {
                    self.extra.push((id, start + usize::from(pad)));
                }
            };
            if let Some(doc) = self.documents.get_mut(&id) {
                doc.wrap(width, line);
            } else {
                wrap_message(*mark, text, width, line);
            }
            if pad {
                self.extra.push((id, len + 2));
            }
        }
        self.indexed = chat.messages.len();
        self.parsed = chat.messages.len();
        if let Some((id, offset)) = anchor {
            let offset = if let Some(row) = activity_anchor
                && let Some(layout) = self.activity.get(&id)
            {
                layout
                    .rows
                    .iter()
                    .position(|candidate| {
                        candidate == &row
                            || matches!(
                                (candidate, row),
                                (activity::Row::Earlier(_), activity::Row::Earlier(_))
                            )
                    })
                    .unwrap_or(0)
                    + usize::from(padded)
            } else {
                offset
            };
            self.top = Some(id + self.extra.partition_point(|&line| line <= (id, offset)));
        }
        let pending = if merged_id.is_some() {
            0
        } else {
            chat.pending_calls.len()
        };
        let mut pending_layout = activity::Rows::new(
            &crate::chat::Activity::default(),
            pending,
            pending > 0,
            self.activity_preferences
                .get(&chat.messages.len())
                .copied()
                .unwrap_or_default(),
            None,
        );
        pending_layout.focused = self.activity_focus == Some(chat.messages.len());
        if pending_layout.rows != self.pending_activity.rows
            || pending_layout.focused != self.pending_activity.focused
        {
            self.activity_epoch = self.activity_epoch.wrapping_add(1);
        }
        self.pending_activity = pending_layout;
    }

    fn virtual_tail_count(&self, chat: &Chat) -> (usize, usize) {
        if merges_pending_into_last_activity(chat) {
            return (0, 0);
        }
        let rows = if !chat.pending_calls.is_empty() {
            self.pending_activity.rows.len()
        } else if chat.is_waiting_row() || chat.is_streaming_text() || chat.compacting {
            // Compaction reports its own status even while a finished answer is
            // still the streaming row.
            1
        } else {
            return (0, 0);
        };
        let sep = usize::from(self.padded && !self.last_row_blank_on_base(chat));
        (sep, rows)
    }

    /// A padded block ends with a blank row. The virtual tail keeps the same
    /// trailing blank so it never touches the composer or a popup below it.
    fn virtual_tail_gap(&self, rows: usize) -> usize {
        usize::from(self.padded && rows > 0)
    }

    fn total_rows(&self, chat: &Chat) -> usize {
        let (sep, tail) = self.virtual_tail_count(chat);
        self.indexed + self.extra.len() + sep + tail + self.virtual_tail_gap(tail)
    }

    fn virtual_row(&self, chat: &Chat, i: usize) -> Option<VirtualRow> {
        let base = self.indexed + self.extra.len();
        let rel = i.checked_sub(base)?;
        let (sep, rows) = self.virtual_tail_count(chat);
        if rel < sep {
            return Some(VirtualRow::Separator);
        }
        let row = rel - sep;
        if row >= rows {
            return (row < rows + self.virtual_tail_gap(rows)).then_some(VirtualRow::Separator);
        }
        if !chat.pending_calls.is_empty() {
            Some(VirtualRow::Pending(row))
        } else {
            Some(VirtualRow::Waiting)
        }
    }

    fn position(
        &mut self,
        chat: &mut Chat,
        height: usize,
        draft_area: std::ops::Range<usize>,
        history_bar_col: usize,
    ) -> (usize, usize) {
        // The waiting ("Thinking...") row or transient pending_calls block sits
        // as a virtual tail after the last message. In padded mode it needs one
        // blank row above it unless the block above already ends in a
        // base-background blank row (a user bubble's tinted bottom padding does
        // not count).
        let total = self.total_rows(chat);
        let max = total.saturating_sub(height);
        let mut top = self.top.unwrap_or(max).min(max);
        let composer = &mut chat.composer;
        for action in chat.scroll.drain(..) {
            match action {
                Scroll::Wheel { row, delta, .. } if draft_area.contains(&row) => {
                    composer.top = composer
                        .top
                        .saturating_add_signed(delta)
                        .min(composer.max_top);
                    composer.manual = true;
                    continue;
                }
                Scroll::Press { col, row, .. } => {
                    self.grab = None;
                    let in_draft = draft_area.contains(&row);
                    let bar_col = if in_draft {
                        composer.width + TEXT_COL + composer.inset
                    } else {
                        history_bar_col
                    };
                    if col != bar_col {
                        continue;
                    }
                    let (pos, len, limit, y) = if in_draft {
                        (
                            composer.top,
                            draft_area.len(),
                            composer.max_top,
                            row - draft_area.start,
                        )
                    } else if row < height {
                        (top, height, max, row)
                    } else {
                        continue;
                    };
                    if limit == 0 {
                        continue;
                    }
                    let bar = thumb(pos, len + limit, len);
                    let inside = bar.contains(&y);
                    let offset = if inside { y - bar.start } else { bar.len() / 2 };
                    self.grab = Some((in_draft, offset));
                    if inside {
                        continue;
                    }
                }
                Scroll::Release { .. } => self.grab = None,
                _ => {}
            }
            top = match action {
                Scroll::Lines(n) | Scroll::Wheel { delta: n, .. } => top.saturating_add_signed(n),
                Scroll::Page(n) | Scroll::PanelPage(n) => {
                    top.saturating_add_signed(n * height.saturating_sub(1).max(1) as isize)
                }
                Scroll::Top => 0,
                Scroll::Bottom => max,
                Scroll::Release { .. } => continue,
                Scroll::Press { row, .. } | Scroll::Drag { row, .. } => {
                    let Some((in_draft, offset)) = self.grab else {
                        continue;
                    };
                    if in_draft {
                        let len = draft_area.len();
                        let size = thumb(0, composer.max_top + len, len).len();
                        composer.top = scroll_target(
                            row.saturating_sub(draft_area.start),
                            offset,
                            len,
                            size,
                            composer.max_top,
                        );
                        composer.manual = true;
                        continue;
                    }
                    scroll_target(row, offset, height, thumb(top, total, height).len(), max)
                }
            }
            .min(max);
        }

        self.top = (top < max).then_some(top);
        (top, total)
    }

    fn copy_row(&self, chat: &Chat, id: usize, start: usize, row: usize) -> bool {
        let Some((role, source)) = chat.messages.get(id) else {
            return false;
        };
        if !matches!(role, '›' | '●') && !(*role == '$' && !chat.is_shell_running(id)) {
            return false;
        }
        if let Some(layout) = self.image_layouts.get(&id) {
            if start == usize::MAX || (self.padded && start == 0) {
                return false;
            }
            let offset = start.saturating_sub(usize::from(self.padded));
            return offset == 0
                || (row == 0
                    && matches!(layout.rows.get(offset), Some(MessageImageRow::Text { .. })));
        }
        if self.padded {
            let len = self
                .documents
                .get(&id)
                .map_or(source.len(), |d| d.text.len());
            if start == 0 || start == len + 2 {
                return false;
            }
            return start == 1 || row == 0;
        }
        start == 0 || row == 0
    }

    // Whether the last virtual row already renders as a blank
    // separator on the base background (activity sentinel, or the
    // bottom padding of an assistant/notice block). A user bubble's
    // padding rows are painted on the surface background instead, so
    // they deliberately do not count here: sharing them would leave
    // the waiting row visually stuck to the grey bubble. This must not
    // consult the waiting separator itself, so it resolves the row
    // directly instead of going through `line`.
    fn last_row_blank_on_base(&self, chat: &Chat) -> bool {
        let last = self.indexed + self.extra.len();
        if last == 0 {
            return false;
        }
        let i = last - 1;
        let (id, start) = self.start(i);
        let Some((mark, _)) = chat.messages.get(id) else {
            return false;
        };
        if start == usize::MAX {
            return true;
        }
        if chat.activities.contains_key(&id) {
            return self.padded && start == 0;
        }
        if self.image_layouts.contains_key(&id) {
            return *mark != '›' && self.padded && start == 0;
        }
        if !self.padded || !matches!(mark, '●' | '!' | '·' | '$') {
            return false;
        }
        let text = self
            .documents
            .get(&id)
            .map_or(chat.messages[id].1.as_str(), |d| d.text.as_str());
        start == 0 || start == text.len() + 2
    }

    fn line<'a>(&'a self, chat: &'a Chat, i: usize) -> (char, &'a str) {
        if let Some(virtual_row) = self.virtual_row(chat, i) {
            return match virtual_row {
                VirtualRow::Separator => (' ', ""),
                VirtualRow::Waiting => ('…', ""),
                VirtualRow::Pending(_) => ('◆', ""),
            };
        }
        let (id, start) = self.start(i);
        let Some((mark, text)) = chat.messages.get(id) else {
            return ('…', "");
        };
        if start == usize::MAX {
            return (' ', "");
        }
        // Activity blocks are drawn from their group, not their text.
        // In padded mode their implicit row (offset 0) is the leading
        // blank row above the block.
        if chat.activities.contains_key(&id) {
            if self.padded && start == 0 {
                return (' ', "");
            }
            return ('◆', "");
        }
        if let Some(layout) = self.image_layouts.get(&id) {
            if self.padded && start == 0 {
                return (' ', "");
            }
            let offset = start.saturating_sub(usize::from(self.padded));
            let visible = self
                .documents
                .get(&id)
                .map_or(text.as_str(), |d| d.text.as_str());
            return match layout.rows.get(offset) {
                Some(MessageImageRow::Text { start: ts, end: te }) => (
                    if offset == 0 { *mark } else { ' ' },
                    visible[*ts..*te].trim_end_matches('\n'),
                ),
                Some(MessageImageRow::Spacer)
                | Some(MessageImageRow::CardPad { .. })
                | Some(MessageImageRow::CardHeader { .. })
                | Some(MessageImageRow::Image { .. }) => {
                    (if offset == 0 { *mark } else { ' ' }, "")
                }
                None => (' ', ""),
            };
        }
        let text = self
            .documents
            .get(&id)
            .map_or(text.as_str(), |d| d.text.as_str());
        let padded = self.padded && has_padding(*mark);
        let end = match self.extra.get(i - id) {
            Some(&(next, offset)) if next == id => offset,
            _ => text.len() + usize::from(padded),
        };
        if padded {
            if start == 0 || start == text.len() + 2 {
                return (' ', "");
            }
            let end = end.saturating_sub(1).min(text.len());
            return (
                if start == 1 { *mark } else { ' ' },
                text[start - 1..end].trim_end_matches('\n'),
            );
        }
        (
            if start == 0 { *mark } else { ' ' },
            text[start..end.min(text.len())].trim_end_matches('\n'),
        )
    }
}

fn scroll_target(row: usize, offset: usize, height: usize, size: usize, max: usize) -> usize {
    let travel = height.saturating_sub(size);
    if travel == 0 {
        return 0;
    }
    (row.saturating_sub(offset).min(travel) * max + travel / 2) / travel
}

fn thumb(top: usize, total: usize, height: usize) -> std::ops::Range<usize> {
    if height == 0 || total <= height {
        return 0..0;
    }
    let size = (height * height / total).max(1);
    let start = (height - size) * top / (total - height);
    start..start + size
}
// Rows are zero-based and columns one-based, like decoded mouse events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkTarget {
    Image(PathBuf),
    Url(Arc<str>),
}

struct LinkHit {
    row: usize,
    columns: Range<usize>,
    target: LinkTarget,
}

fn push_document_links(
    links: &mut Vec<LinkHit>,
    doc: &Document,
    row: usize,
    col: usize,
    text: &str,
    offset: usize,
) {
    for (range, url) in doc.links(text, offset) {
        let start = col + text[..range.start].width();
        let end = start + text[range.clone()].width();
        links.push(LinkHit {
            row,
            columns: start..end,
            target: LinkTarget::Url(url),
        });
    }
}

fn push_markdown_image_links(
    links: &mut Vec<LinkHit>,
    md_links: Option<&[(Range<usize>, PathBuf)]>,
    row: usize,
    col: usize,
    text: &str,
    offset: usize,
) {
    let Some(md_links) = md_links else {
        return;
    };
    let end_offset = offset + text.len();
    for (range, path) in md_links {
        if range.start >= end_offset || range.end <= offset {
            continue;
        }
        let start = range.start.saturating_sub(offset);
        let end = (range.end - offset).min(text.len());
        if start >= end {
            continue;
        }
        let col_start = col + text[..start].width();
        let col_end = col_start + text[start..end].width();
        links.push(LinkHit {
            row,
            columns: col_start..col_end,
            target: LinkTarget::Image(path.clone()),
        });
    }
}

fn linked_text<'a>(
    frame: &mut String,
    links: &mut Vec<LinkHit>,
    (row, col, base): (usize, usize, &str),
    text: &str,
    offset: usize,
    images: impl Iterator<Item = (&'a Range<usize>, &'a Path)>,
    document: Option<&Document>,
) {
    let mut written = 0;
    let draw = |frame: &mut String, links: &mut Vec<LinkHit>, range: Range<usize>| {
        if let Some(doc) = document {
            let start = col + text[..range.start].width();
            let segment = &text[range.clone()];
            doc.draw(frame, segment, offset + range.start, base);
            push_document_links(links, doc, row, start, segment, offset + range.start);
        } else {
            frame.push_str(&text[range]);
        }
    };
    for (index, (raw_range, path)) in images.enumerate() {
        let range = document.map_or(raw_range, |d| &d.images[index]);
        if range.start >= offset + text.len() {
            break;
        }
        if range.end <= offset {
            continue;
        }
        let start = range.start.saturating_sub(offset);
        let end = (range.end - offset).min(text.len());
        let Ok(url) = reqwest::Url::from_file_path(path) else {
            continue;
        };
        draw(frame, links, written..start);
        let label = &text[start..end];
        write!(
            frame,
            "{ACCENT}\x1b[4m\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\{RESET}{base}"
        )
        .unwrap();
        let column = col + text[..start].width();
        links.push(LinkHit {
            row,
            columns: column..column + label.width(),
            target: LinkTarget::Image(path.to_owned()),
        });
        written = end;
    }
    draw(frame, links, written..text.len());
}

fn draw_waiting_row(frame: &mut String, chat: &Chat, width: usize, shimmer: shimmer::ShimmerFrame) {
    let label = if chat.compacting {
        "Compacting context…"
    } else if let Some(message) = chat.retry.as_deref() {
        write_gutter(frame, ACCENT, "◦");
        write!(frame, "{MUTED}{}{RESET}", prefix(message, width)).unwrap();
        return;
    } else if chat.is_streaming_text() {
        "Responding…"
    } else {
        "Thinking…"
    };
    write_gutter(frame, ACCENT, spinner_glyph(shimmer));
    shimmer::write_shimmer(frame, prefix(label, width), shimmer);
    frame.push_str(RESET);
}

fn bar_glyph(active: bool) -> &'static str {
    if active {
        "\x1b[33m┃\x1b[0m"
    } else {
        "\x1b[2m│\x1b[0m"
    }
}

fn draw_bar_cell(frame: &mut String, cols: usize, active: bool) {
    write!(frame, "\x1b[{cols}G{BASE}{}", bar_glyph(active)).unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VirtualRow {
    Separator,
    Waiting,
    Pending(usize),
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Viewport {
    exec_epoch: u64,
    hovered_action_index: Option<usize>,
    activity_epoch: u64,
    images_epoch: u64,
    selection_epoch: u64,
    top: usize,
    total: usize,
    height: usize,
    gutter: usize,
    waiting: bool,
    compacting: bool,
    transcript_epoch: usize,
    stream: Option<(usize, usize, usize)>,
    feedback: Option<(usize, bool)>,
    shimmer_tick: u64,
    pending_epoch: u64,
}

fn chat_pointer(chat: &Chat) -> Option<(usize, usize)> {
    let (col, row) = chat.pointer?;
    let header = chat.workspace.as_ref().map_or(0, |pane| pane.layout.header);
    Some((col, row.checked_sub(header)?))
}

impl Viewport {
    fn activity_under_pointer(
        self,
        chat: &Chat,
        history: &History,
        cols: usize,
        pointer: Option<(usize, usize)>,
    ) -> Option<usize> {
        let (col, row) = pointer?;
        let first = self.height.saturating_sub(self.total);
        if !(first..self.height).contains(&row)
            || !(self.gutter + 1..cols.saturating_sub(self.gutter)).contains(&col)
        {
            return None;
        }
        let index = self.top + row - first;
        let (_, _, line) = history.activity_at(chat, index)?;
        matches!(line, activity::Row::Action(_)).then_some(index)
    }

    fn same_content(self, other: Self) -> bool {
        other.exec_epoch == self.exec_epoch
            && other.hovered_action_index == self.hovered_action_index
            && other.activity_epoch == self.activity_epoch
            && other.images_epoch == self.images_epoch
            && other.selection_epoch == self.selection_epoch
            && other.height == self.height
            && other.gutter == self.gutter
            && other.total == self.total
            && other.waiting == self.waiting
            && other.compacting == self.compacting
            && other.transcript_epoch == self.transcript_epoch
            && other.stream == self.stream
            && other.feedback == self.feedback
    }

    fn only_animated_changed(self, previous: Self) -> bool {
        self.same_content(previous)
            && previous.top == self.top
            && (previous.shimmer_tick != self.shimmer_tick
                || previous.pending_epoch != self.pending_epoch)
    }

    fn draw_animated_rows(
        self,
        cols: usize,
        history: &History,
        chat: &Chat,
        frame: &mut String,
        shimmer: shimmer::ShimmerFrame,
        pending_changed: bool,
    ) -> bool {
        let animate = shimmer.style.level.is_animated();
        if (!animate && !pending_changed) || !chat.has_animated_indicator() {
            return false;
        }
        let blank = self.height.saturating_sub(self.total);
        let bar = thumb(self.top, self.total, self.height);
        let left = self.gutter + 1;
        let scrollbar = history_scrollbar_column(cols, self.gutter);
        let merged_id = merged_pending_id(chat);
        let empty = crate::chat::Activity::default();
        let mut pending_buf = None;
        let mut painted = false;
        for row in blank..self.height {
            let index = self.top + row - blank;
            if let Some(virtual_row) = history.virtual_row(chat, index) {
                match virtual_row {
                    VirtualRow::Separator => continue,
                    VirtualRow::Waiting if chat.retry.is_none() && (animate || pending_changed) => {
                        write!(frame, "\x1b[{};{left}H{BASE}", row + 1).unwrap();
                        draw_waiting_row(frame, chat, history.width, shimmer);
                    }
                    VirtualRow::Pending(pending_row) => {
                        let layout = &history.pending_activity;
                        let (animated, pending) = layout.animation(
                            &empty,
                            layout.rows[pending_row],
                            chat.pending_calls.len(),
                        );
                        if !(animate && animated || pending_changed && pending) {
                            continue;
                        }
                        write!(frame, "\x1b[{};{left}H{BASE}", row + 1).unwrap();
                        let pending = pending_buf
                            .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                            .as_slice();
                        activity::draw(
                            frame,
                            &empty,
                            pending,
                            (layout, pending_row),
                            history.width,
                            None,
                            shimmer,
                        );
                    }
                    VirtualRow::Waiting => continue,
                }
            } else {
                let (id, start) = history.start(index);
                if chat.is_shell_running(id) && start == usize::from(history.padded) {
                    let (_, text) = history.line(chat, index);
                    write!(frame, "\x1b[{};{left}H{BASE}", row + 1).unwrap();
                    write_gutter(frame, ACCENT, spinner_glyph(shimmer));
                    write!(frame, "{STRONG}{}{RESET}", text.trim_end_matches(' ')).unwrap();
                    frame.push_str("\x1b[K");
                    if !bar.is_empty() {
                        draw_bar_cell(frame, scrollbar, bar.contains(&row));
                    }
                    painted = true;
                    continue;
                }
                let Some(group) = chat.activities.get(&id) else {
                    continue;
                };
                if start == usize::MAX || (history.padded && start == 0) {
                    continue;
                }
                let offset = start - usize::from(history.padded);
                let row_pending_len = if merged_id == Some(id) {
                    chat.pending_calls.len()
                } else {
                    0
                };
                let layout = &history.activity[&id];
                let (animated, is_pending) =
                    layout.animation(group, layout.rows[offset], row_pending_len);
                let should_paint = animate && animated || pending_changed && is_pending;
                if !should_paint {
                    continue;
                }
                let pending = if row_pending_len > 0 {
                    pending_buf
                        .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                        .as_slice()
                } else {
                    &[]
                };
                write!(frame, "\x1b[{};{left}H{BASE}", row + 1).unwrap();
                activity::draw(
                    frame,
                    group,
                    pending,
                    (layout, offset),
                    history.width,
                    None,
                    shimmer,
                );
                if self.hovered_action_index == Some(index)
                    && let activity::Row::Action(i) = layout.rows[offset]
                    && let Some(action) = group.actions.get(i)
                {
                    let col = copy_column(cols - 2 * self.gutter).map(|col| col + self.gutter);
                    history.inspector.icon(frame, (id, i), action, col);
                }
            }
            frame.push_str("\x1b[K");
            if !bar.is_empty() {
                draw_bar_cell(frame, scrollbar, bar.contains(&row));
            }
            painted = true;
        }
        painted
    }

    fn draw(
        self,
        previous: Self,
        (cols, allow_scroll): (usize, bool),
        history: &History,
        chat: &Chat,
        (frame, links, image_slices): (&mut String, &mut Vec<LinkHit>, &mut Vec<ImageSlice>),
        (shimmer, selection): (shimmer::ShimmerFrame, Option<&selection::Selection>),
    ) {
        let surface = history.surface.as_deref().unwrap_or(BASE);
        let Self {
            top,
            total,
            height,
            gutter,
            ..
        } = self;
        let scrollbar = history_scrollbar_column(cols, gutter);
        let copy_col = copy_column(cols - 2 * gutter).map(|col| col + gutter);
        let blank = height.saturating_sub(total);
        let bar = thumb(top, total, height);
        let old_bar = thumb(previous.top, previous.total, previous.height);
        // Terminal scroll regions span the full width, displacing an open
        // workspace sidebar beside the chat. Shift with scroll margins only
        // when the chat owns the full terminal width.
        // Repaint the old and new top rows so a clipped message keeps one copy icon.
        let delta = top as isize - previous.top as isize;
        let shift = allow_scroll
            && self.same_content(previous)
            && previous.shimmer_tick == self.shimmer_tick
            && previous.pending_epoch == self.pending_epoch
            && delta != 0
            && delta.unsigned_abs() < height;
        if shift {
            links.retain_mut(|link| {
                if link.row == 0 {
                    return false;
                }
                link.row = link.row.wrapping_add_signed(-delta);
                link.row > 0 && link.row < height
            });
            let op = if delta > 0 { 'S' } else { 'T' };
            write!(
                frame,
                "\x1b[1;{height}r\x1b[{}{op}\x1b[r",
                delta.unsigned_abs()
            )
            .unwrap();
        } else {
            links.clear();
        }
        let merged_id = merged_pending_id(chat);
        let empty = crate::chat::Activity::default();
        let mut pending_buf = None;
        for row in 0..height {
            let old = row.wrapping_add_signed(delta);
            if shift && old < height && old != 0 && row != 0 {
                if old_bar.contains(&old) == bar.contains(&row) {
                    continue;
                }
                write!(frame, "\x1b[{};{scrollbar}H", row + 1).unwrap();
            } else {
                if row < blank {
                    paint_inset_row(frame, row + 1, cols, gutter, BASE);
                    continue;
                }
                let index = top + row - blank;
                if let Some(virtual_row) = history.virtual_row(chat, index) {
                    paint_inset_row(frame, row + 1, cols, gutter, BASE);
                    match virtual_row {
                        VirtualRow::Separator => {}
                        VirtualRow::Waiting => {
                            draw_waiting_row(frame, chat, history.width, shimmer);
                        }
                        VirtualRow::Pending(pending_row) => {
                            let pending = pending_buf
                                .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                                .as_slice();
                            activity::draw(
                                frame,
                                &empty,
                                pending,
                                (&history.pending_activity, pending_row),
                                history.width,
                                None,
                                shimmer,
                            );
                        }
                    }
                    if !bar.is_empty() {
                        draw_bar_cell(frame, scrollbar, bar.contains(&row));
                    }
                    continue;
                }
                let (id, start) = history.start(index);
                let user = chat.messages[id].0 == '›' && start != usize::MAX;
                paint_inset_row(
                    frame,
                    row + 1,
                    cols,
                    gutter,
                    if user { surface } else { BASE },
                );
                let pending = if merged_id == Some(id) {
                    pending_buf
                        .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                        .as_slice()
                } else {
                    &[]
                };
                history.draw_entry(
                    chat,
                    index,
                    (frame, links, image_slices),
                    (
                        row,
                        gutter,
                        copy_col.filter(|_| self.hovered_action_index == Some(index)),
                    ),
                    (pending, shimmer),
                    (selection, false),
                );
                if let Some(col) = copy_col
                    && history.copy_row(chat, id, start, row)
                {
                    let base = if user { surface } else { BASE };
                    let (color, icon) = match self.feedback {
                        Some((target, true)) if target == id => ("\x1b[32m", '✓'),
                        Some((target, false)) if target == id => ("\x1b[31m", '×'),
                        _ => (MUTED, '⧉'),
                    };
                    write!(frame, "\x1b[{col}G{base}{color}{icon}{RESET}").unwrap();
                }
                if bar.is_empty() {
                    continue;
                }
                write!(frame, "\x1b[{scrollbar}G").unwrap();
            }
            frame.push_str(BASE);
            frame.push_str(bar_glyph(bar.contains(&row)));
        }
    }
}

fn draw_selected_doc(
    frame: &mut String,
    links: &mut Vec<LinkHit>,
    doc: Option<&Document>,
    (row, col, base): (usize, usize, &str),
    text: &str,
    offset: usize,
    sel: Option<(Range<usize>, &str)>,
) {
    if let Some((range, sel_style)) = sel {
        let start = selection::clamp_char_boundary(text, range.start);
        let end = selection::clamp_char_boundary(text, range.end);
        if start < end {
            if start > 0 {
                let before = &text[..start];
                if let Some(doc) = doc {
                    doc.draw(frame, before, offset, base);
                    push_document_links(links, doc, row, col, before, offset);
                } else {
                    frame.push_str(before);
                }
            }
            write!(frame, "{sel_style}{}{RESET}{base}", &text[start..end]).unwrap();
            if end < text.len() {
                let after = &text[end..];
                let after_col = col + text[..end].width();
                if let Some(doc) = doc {
                    doc.draw(frame, after, offset + end, base);
                    push_document_links(links, doc, row, after_col, after, offset + end);
                } else {
                    frame.push_str(after);
                }
            }
            return;
        }
    }
    if let Some(doc) = doc {
        doc.draw(frame, text, offset, base);
        push_document_links(links, doc, row, col, text, offset);
    } else {
        frame.push_str(text);
    }
}

fn draw_selected_linked_text<'a>(
    frame: &mut String,
    links: &mut Vec<LinkHit>,
    (row, col, base): (usize, usize, &str),
    (text, offset): (&str, usize),
    images: impl Iterator<Item = (&'a Range<usize>, &'a Path)>,
    document: Option<&Document>,
    sel: Option<(Range<usize>, &str)>,
) {
    if let Some((range, sel_style)) = sel {
        let start = selection::clamp_char_boundary(text, range.start);
        let end = selection::clamp_char_boundary(text, range.end);
        if start < end {
            let collected: Vec<(&'a Range<usize>, &'a Path)> = images.collect();
            if start > 0 {
                linked_text(
                    frame,
                    links,
                    (row, col, base),
                    &text[..start],
                    offset,
                    collected.iter().copied(),
                    document,
                );
            }
            write!(frame, "{sel_style}{}{RESET}{base}", &text[start..end]).unwrap();
            if end < text.len() {
                let after_col = col + text[..end].width();
                linked_text(
                    frame,
                    links,
                    (row, after_col, base),
                    &text[end..],
                    offset + end,
                    collected.into_iter(),
                    document,
                );
            }
            return;
        }
    }
    linked_text(
        frame,
        links,
        (row, col, base),
        text,
        offset,
        images,
        document,
    );
}

impl History {
    fn entry_selection_span(
        &self,
        chat: &Chat,
        index: usize,
        row: usize,
        gutter: usize,
        agent: bool,
    ) -> Option<selection::RowSpan> {
        let (id, start) = self.start(index);
        if start == usize::MAX {
            return None;
        }
        let mut offset = start.saturating_sub(usize::from(self.padded));
        if let Some(layout) = self.image_layouts.get(&id) {
            if self.padded && start == 0 {
                return None;
            }
            match layout.rows.get(offset)? {
                MessageImageRow::Spacer
                | MessageImageRow::CardPad { .. }
                | MessageImageRow::CardHeader { .. }
                | MessageImageRow::Image { .. } => return None,
                MessageImageRow::Text { start: ts, .. } => {
                    offset = *ts;
                }
            }
        }
        if chat.activities.contains_key(&id) {
            if self.padded && start == 0 {
                return None;
            }
            let layout = self.activity.get(&id)?;
            if let activity::Row::Panel(panel_row) = *layout.rows.get(offset)? {
                let (_, action_idx) = self.inspector.selected_key()?;
                let region = if agent {
                    selection::RegionId::AgentInspector(id, action_idx)
                } else {
                    selection::RegionId::Inspector(id, action_idx)
                };
                return self.inspector.row_span(region, panel_row, row, gutter);
            }
            return None;
        }
        let (mark, text) = self.line(chat, index);
        if self.padded && has_padding(chat.messages[id].0) && start == 0 {
            return None;
        }
        let text = text.trim_end_matches(' ');
        if text.is_empty() && !matches!(mark, '›' | '●' | '!' | '·' | '$') {
            return None;
        }
        let doc = self.documents.get(&id);
        let indent = doc
            .and_then(|d| d.indents.get(&offset))
            .copied()
            .unwrap_or(0);
        let region = if agent {
            selection::RegionId::AgentMessage(id)
        } else {
            selection::RegionId::Message(id)
        };
        let col_start = gutter + TEXT_COL + indent;
        Some(selection::RowSpan {
            region,
            screen_row: row,
            box_left: gutter + TEXT_COL,
            col_start,
            col_end: gutter + TEXT_COL + self.width,
            logical_line: 0,
            byte_start: offset,
            byte_end: offset + text.len(),
            text: text.to_owned(),
        })
    }

    /// Paint one transcript row, independent of the surrounding pane and its scroll region.
    fn draw_entry(
        &self,
        chat: &Chat,
        index: usize,
        (frame, links, image_slices): (&mut String, &mut Vec<LinkHit>, &mut Vec<ImageSlice>),
        (row, gutter, copy_col): (usize, usize, Option<usize>),
        (pending, shimmer): (&[crate::chat::Action], shimmer::ShimmerFrame),
        (selection, agent): (Option<&selection::Selection>, bool),
    ) {
        let history = self;
        let surface = self.surface.as_deref().unwrap_or(BASE);
        let (mark, text) = history.line(chat, index);
        let text = text.trim_end_matches(' ');
        let (id, start) = history.start(index);
        let doc = history.documents.get(&id);
        let mut offset = start.saturating_sub(usize::from(history.padded));
        if let Some(layout) = history.image_layouts.get(&id) {
            if (history.padded && start == 0) || start == usize::MAX {
                frame.push_str(RESET);
                return;
            }
            match layout.rows.get(offset) {
                Some(MessageImageRow::Spacer) => {
                    frame.push_str(RESET);
                    return;
                }
                Some(MessageImageRow::CardPad { slot }) => {
                    let slot_data = &layout.slots[*slot];
                    if let Some(card) = &slot_data.card {
                        let col_1based = gutter + TEXT_COL;
                        if surface != BASE {
                            write!(
                                frame,
                                "   {BASE}{:width$}{RESET}",
                                "",
                                width = card.card_width
                            )
                            .unwrap();
                            links.push(LinkHit {
                                row,
                                columns: col_1based..col_1based + card.card_width,
                                target: LinkTarget::Image(slot_data.path.clone()),
                            });
                        } else {
                            write!(frame, "   {MUTED}│{RESET}").unwrap();
                        }
                    }
                    return;
                }
                Some(MessageImageRow::CardHeader { slot }) => {
                    let slot_data = &layout.slots[*slot];
                    if let Some(card) = &slot_data.card {
                        let col_1based = gutter + TEXT_COL;
                        let inner_w = card.card_width.saturating_sub(2 * card.pad_x);
                        let show_icon = inner_w >= card.label.width() + 3;
                        let right_w = if show_icon { 1 } else { 0 };
                        let text_budget = inner_w.saturating_sub(right_w + usize::from(show_icon));
                        let fitted_label = crate::wizard::fit(&card.label, text_budget);
                        let rem = text_budget.saturating_sub(fitted_label.width());
                        let fitted_meta = card
                            .meta
                            .as_deref()
                            .filter(|_| rem >= 6)
                            .map(|m| crate::wizard::fit(&format!("  {m}"), rem));
                        let used = fitted_label.width()
                            + fitted_meta.as_ref().map_or(0, |m| m.width())
                            + right_w;
                        let gap = inner_w.saturating_sub(used);
                        if surface != BASE {
                            write!(
                                frame,
                                "   {BASE}{:pad$}{ACCENT}\x1b[1m{fitted_label}{BASE}",
                                "",
                                pad = card.pad_x
                            )
                            .unwrap();
                            if let Some(m) = &fitted_meta {
                                write!(frame, "{MUTED}{m}{BASE}").unwrap();
                            }
                            if show_icon {
                                write!(frame, "{:gap$}{MUTED}↗{BASE}", "").unwrap();
                            } else if gap > 0 {
                                write!(frame, "{:gap$}", "").unwrap();
                            }
                            write!(frame, "{:pad$}{RESET}", "", pad = card.pad_x).unwrap();
                        } else {
                            write!(
                                frame,
                                "   {MUTED}│{BASE} {ACCENT}\x1b[1m{fitted_label}{BASE}"
                            )
                            .unwrap();
                            if let Some(m) = &fitted_meta {
                                write!(frame, "{MUTED}{m}{BASE}").unwrap();
                            }
                            if show_icon {
                                write!(frame, "  {MUTED}↗{BASE}").unwrap();
                            }
                            frame.push_str(RESET);
                        }
                        links.push(LinkHit {
                            row,
                            columns: col_1based..col_1based + card.card_width,
                            target: LinkTarget::Image(slot_data.path.clone()),
                        });
                    }
                    return;
                }
                Some(MessageImageRow::Image { slot, image_row }) => {
                    let slot_data = &layout.slots[*slot];
                    let col_1based = gutter + TEXT_COL;
                    if let Some(card) = &slot_data.card {
                        let inner_w = card.card_width.saturating_sub(2 * card.pad_x);
                        let img_offset =
                            card.pad_x + inner_w.saturating_sub(usize::from(slot_data.columns)) / 2;
                        if surface != BASE {
                            write!(
                                frame,
                                "   {BASE}{:width$}{RESET}",
                                "",
                                width = card.card_width
                            )
                            .unwrap();
                        } else {
                            write!(frame, "   {MUTED}│{RESET}").unwrap();
                        }
                        links.push(LinkHit {
                            row,
                            columns: col_1based..col_1based + card.card_width,
                            target: LinkTarget::Image(slot_data.path.clone()),
                        });
                        image_slices.push(ImageSlice {
                            msg_id: id,
                            slot: *slot,
                            image_row: *image_row,
                            col: (col_1based + img_offset).saturating_sub(1),
                            row,
                        });
                        return;
                    }
                    let user = mark == '›' || (mark == ' ' && chat.messages[id].0 == '›');
                    if user {
                        if mark == '›' {
                            prompt(frame, surface);
                        } else {
                            frame.push_str("   ");
                        }
                    } else {
                        let commentary = chat.activities.contains_key(&(id + 1));
                        let (glyph, color) = match mark {
                            '!' => ('!', "\x1b[31m"),
                            '●' if commentary => ('◦', MUTED),
                            _ => (mark, ACCENT),
                        };
                        write!(frame, " {color}{glyph}{BASE} ").unwrap();
                    }
                    links.push(LinkHit {
                        row,
                        columns: col_1based..col_1based + usize::from(slot_data.columns),
                        target: LinkTarget::Image(slot_data.path.clone()),
                    });
                    image_slices.push(ImageSlice {
                        msg_id: id,
                        slot: *slot,
                        image_row: *image_row,
                        col: col_1based.saturating_sub(1),
                        row,
                    });
                    frame.push_str(RESET);
                    return;
                }
                Some(MessageImageRow::Text { start: ts, .. }) => {
                    offset = *ts;
                }
                None => {}
            }
        }
        let indent = doc
            .and_then(|d| d.indents.get(&offset))
            .copied()
            .unwrap_or(0);
        let user = mark == '›' || (mark == ' ' && chat.messages[id].0 == '›');
        let sel_style = selection::selection_style(shimmer.style);
        if let Some(group) = chat.activities.get(&id) {
            if mark == '◆' {
                let layout = &history.activity[&id];
                match layout.rows[offset] {
                    activity::Row::Panel(line) => {
                        let panel_sel = selection.and_then(|s| {
                            let (_, action_idx) = history.inspector.selected_key()?;
                            let region = if agent {
                                selection::RegionId::AgentInspector(id, action_idx)
                            } else {
                                selection::RegionId::Inspector(id, action_idx)
                            };
                            let span = history.inspector.row_span(region, line, row, gutter)?;
                            s.row_slice(region, span.logical_line, span.byte_start, span.byte_end)
                                .map(|range| (range, sel_style))
                        });
                        history.inspector.draw(
                            frame,
                            line,
                            shimmer.style,
                            layout.has_later_action(offset),
                            panel_sel,
                        );
                    }
                    activity::Row::Action(index) => {
                        let action = group.actions.get(index);
                        let key = (id, index);
                        let width = history.width;
                        let arrow =
                            action.and_then(|action| history.inspector.arrow(key, action, width));
                        let image_columns = activity::draw(
                            frame,
                            group,
                            pending,
                            (layout, offset),
                            width,
                            arrow,
                            shimmer,
                        );
                        if let Some(action) = action {
                            if let Some(columns) = image_columns
                                && let Ok(path) =
                                    crate::llm::tools::expand_tool_path(&chat.root, &action.target)
                                && path.is_absolute()
                            {
                                links.push(LinkHit {
                                    row,
                                    columns: gutter + columns.start..gutter + columns.end,
                                    target: LinkTarget::Image(path),
                                });
                            }
                            history.inspector.icon(frame, key, action, copy_col);
                        }
                    }
                    _ => {
                        activity::draw(
                            frame,
                            group,
                            pending,
                            (layout, offset),
                            history.width,
                            None,
                            shimmer,
                        );
                    }
                }
            }
        } else if user {
            if mark == '›' {
                prompt(frame, surface);
            } else {
                frame.push_str("   ");
            }
            let msg_region = if agent {
                selection::RegionId::AgentMessage(id)
            } else {
                selection::RegionId::Message(id)
            };
            let msg_sel = selection.and_then(|s| {
                s.row_slice(msg_region, 0, offset, offset + text.len())
                    .map(|r| (r, sel_style))
            });
            frame.extend(std::iter::repeat_n(' ', indent));
            draw_selected_linked_text(
                frame,
                links,
                (row, gutter + TEXT_COL + indent, surface),
                (text, offset),
                chat.images(Some(id)),
                doc,
                msg_sel,
            );
            frame.push_str(RESET);
        } else if chat.messages[id].0 == '$' {
            let body = &chat.messages[id].1;
            let header_end = body.find('\n').unwrap_or(body.len());
            let last_line_start = body.rfind('\n').map_or(0, |i| i + 1);
            let last_line = &body[last_line_start..];
            let running = chat.is_shell_running(id);
            let error_status = last_line.starts_with("Exited with status ")
                || last_line.starts_with("Terminated by signal ")
                || last_line.starts_with("Failed to start shell:");
            let failed = error_status || last_line == "Stopped" || last_line == "Interrupted";
            if mark == '$' {
                if running {
                    write_gutter(frame, ACCENT, spinner_glyph(shimmer));
                } else if failed {
                    write_gutter(frame, "\x1b[31m", "$");
                } else {
                    write_gutter(frame, ACCENT, "$");
                }
            } else {
                frame.push_str("   ");
            }
            let line_style = if offset < header_end {
                STRONG
            } else if error_status && offset >= last_line_start {
                "\x1b[31m"
            } else if (offset >= last_line_start
                && matches!(
                    last_line,
                    "(no output)" | "Running…" | "Stopped" | "Interrupted"
                ))
                || (offset == header_end + 1 && text == "[Output truncated; showing last 32 KB]")
            {
                MUTED
            } else {
                BASE
            };
            let msg_region = if agent {
                selection::RegionId::AgentMessage(id)
            } else {
                selection::RegionId::Message(id)
            };
            let msg_sel =
                selection.and_then(|s| s.row_slice(msg_region, 0, offset, offset + text.len()));
            selection::draw_selected_plain(frame, text, line_style, BASE, msg_sel, sel_style);
            frame.push_str(RESET);
        } else {
            let commentary = chat.activities.contains_key(&(id + 1));
            let (mark, color) = match mark {
                '!' => ('!', "\x1b[31m"),
                '●' if commentary => ('◦', MUTED),
                _ => (mark, ACCENT),
            };
            write!(frame, " {color}{mark}{BASE} ").unwrap();
            frame.extend(std::iter::repeat_n(' ', indent));
            let msg_region = if agent {
                selection::RegionId::AgentMessage(id)
            } else {
                selection::RegionId::Message(id)
            };
            let msg_sel = selection.and_then(|s| {
                s.row_slice(msg_region, 0, offset, offset + text.len())
                    .map(|r| (r, sel_style))
            });
            let start = gutter + TEXT_COL + indent;
            draw_selected_doc(frame, links, doc, (row, start, BASE), text, offset, msg_sel);
            push_markdown_image_links(
                links,
                history.markdown_links.get(&id).map(Vec::as_slice),
                row,
                start,
                text,
                offset,
            );
        }
    }
}

#[derive(Default)]
struct ChromeCache {
    draft: String,
    cursor: usize,
    composer_top: usize,
    steers: Vec<String>,
    suggestion: usize,
    suggestion_count: usize,
    empty_providers: bool,
    running_shell: bool,
    draft_images: Vec<(Range<usize>, PathBuf)>,
}

impl ChromeCache {
    fn matches(
        &self,
        chat: &Chat,
        composer_top: usize,
        suggestion: usize,
        suggestion_count: usize,
    ) -> bool {
        self.draft == chat.draft
            && self.cursor == chat.cursor
            && self.composer_top == composer_top
            && self.suggestion == suggestion
            && self.suggestion_count == suggestion_count
            && self.empty_providers == chat.config.providers.is_empty()
            && self.running_shell == chat.has_running_shell()
            && self
                .steers
                .iter()
                .map(String::as_str)
                .eq(chat.steers.iter().map(|steer| steer.draft.as_str()))
            && self
                .draft_images
                .iter()
                .map(|(range, path)| (range, path.as_path()))
                .eq(chat.images(None))
    }

    fn update(
        &mut self,
        chat: &Chat,
        composer_top: usize,
        suggestion: usize,
        suggestion_count: usize,
    ) {
        self.draft.clone_from(&chat.draft);
        self.cursor = chat.cursor;
        self.composer_top = composer_top;
        self.suggestion = suggestion;
        self.suggestion_count = suggestion_count;
        self.empty_providers = chat.config.providers.is_empty();
        self.running_shell = chat.has_running_shell();
        self.steers.clear();
        self.steers
            .extend(chat.steers.iter().map(|steer| steer.draft.clone()));
        self.draft_images.clear();
        self.draft_images
            .extend(chat.images(None).map(|(r, p)| (r.clone(), p.to_path_buf())));
    }
}

#[derive(Default)]
pub struct Renderer {
    workspace: workspace::Frame,
    history: History,
    links: Vec<LinkHit>,
    frame: String,
    welcome_tip: usize,
    agents_frame: Option<agents::PanelFrame>,
    agent_transcript: Option<Box<agents::Transcript>>,
    resume_frame: Option<String>,
    shimmer_style: shimmer::ShimmerStyle,
    shimmer_tick: u64,
    chrome: Option<ChromeCache>,
    draft: Vec<usize>,
    size: (usize, usize),
    viewport: Viewport,
    pub feedback: Option<(usize, bool)>,
    usage: crate::usage::Usage,
    estimate: crate::usage::Estimate,
    totals: crate::usage::SessionUsage,
    committed_requests: u64,
    footer_lines: usize,
    composer_surface: Option<String>,
    choices_open: bool,
    pending_steers: usize,
    steer_height: usize,
    menu_height: usize,
    mention_height: usize,
    hidden: (usize, usize),
    background_hint: &'static str,
    effort: Option<String>,
    /// Session label the last footer was built from. Part of the cache key: a
    /// runtime drop to local mode (status -> `None`) must repaint `local`.
    status: Option<String>,
    /// Context window the last footer was built from. A live reconfigure can
    /// change only this, and the `ctx %` item must not stay stale.
    context_window: Option<u64>,
    selection: Option<selection::Selection>,
    selection_epoch: u64,
    selection_map: selection::SelectionMap,
    consumed_presses: Vec<(usize, usize)>,
    pub selection_feedback: Option<bool>,
    rendered_selection_feedback: Option<bool>,
    footer_selection_epoch: u64,
    footer_rows: Vec<selection::RowSpan>,
    footer_lines_text: Vec<String>,
    agent_header_text: String,
    agent_input_text: String,
    bg_detail_cache: workspace::BackgroundSelectionCache,
    graphics: Option<images::TerminalGraphics>,
    cell_size: Option<(u32, u32)>,
    image_cache: images::decode::ImageCache,
    image_layer: images::ImageLayer,
    overlay_frame: Option<String>,
    overlay_refresh_pending: bool,
    output_frame: String,
    desired_images: Vec<images::ImagePlacement>,
    image_slices: Vec<ImageSlice>,
    image_force_redraw: bool,
    images_reconcile_needed: bool,
}

fn draw_steers(frame: &mut String, chat: &Chat, top: usize, height: usize, cols: usize) {
    let count = chat.steers.len();
    let header = usize::from(height >= 2);
    let items = height - header;
    if header > 0 {
        let label = if count == 1 {
            if cols >= 34 {
                " ─ Pending steer · Alt+↑ cancel "
            } else if cols >= 20 {
                " ─ Pending steer "
            } else if cols >= 12 {
                " ─ Steer "
            } else {
                " "
            }
            .to_owned()
        } else if cols >= 54 {
            format!(" ─ {count} pending steers (sent together) · Alt+↑ cancel ")
        } else if cols >= 38 {
            format!(" ─ {count} pending steers · Alt+↑ cancel ")
        } else if cols >= 22 {
            format!(" ─ {count} pending steers ")
        } else if cols >= 14 {
            format!(" ─ Steer ({count}) ")
        } else {
            " ".to_owned()
        };
        let label = crate::wizard::fit(&label, cols.saturating_sub(1));
        write!(frame, "\x1b[{top};1H{BASE}\x1b[K{MUTED}{label}").unwrap();
        let fill = cols.saturating_sub(label.width() + 1);
        frame.extend(std::iter::repeat_n('─', fill));
        frame.push_str(RESET);
    }
    let text_width = cols - TEXT_COL;
    let overflow = count > items && items > 1;
    let shown = items - usize::from(overflow);
    let skip = count - shown;
    let mut row = top + header;
    if overflow {
        let note = format!("+{skip} earlier (all sent together)");
        let note = if note.width() <= text_width {
            note
        } else {
            format!("+{skip} earlier")
        };
        write!(
            frame,
            "\x1b[{row};1H{BASE}\x1b[K   {MUTED}{}{RESET}",
            crate::wizard::fit(&note, text_width)
        )
        .unwrap();
        row += 1;
    }
    for steer in &chat.steers[skip..] {
        let single = clean(&steer.draft).replace('\n', " ↵ ");
        let body = if count > 1 && items == 1 {
            format!("+{skip} {}", single.trim())
        } else {
            single.trim().to_owned()
        };
        let line = crate::wizard::fit(&body, text_width);
        write!(
            frame,
            "\x1b[{row};1H{BASE}\x1b[K {ACCENT}↳{BASE} {MUTED}{line}{RESET}"
        )
        .unwrap();
        row += 1;
    }
}

fn draw_suggestions(
    frame: &mut String,
    chat: &Chat,
    top: usize,
    height: usize,
    cols: usize,
    count: usize,
) {
    let selected = chat.selected_suggestion();
    // Keep the command first on short screens, then shortcuts and the heading.
    let header = usize::from(height >= 3);
    let items = height.saturating_sub(1 + header).clamp(1, 6).min(count);
    let gaps = height.saturating_sub(header + items + 1);
    let start = top + header + usize::from(gaps >= 3);
    let footer = start + items + usize::from(gaps >= 1);
    for row in top..top + height {
        if !(start..start + items).contains(&row) {
            write!(frame, "\x1b[{row};1H{BASE}\x1b[K").unwrap();
        }
    }
    if header > 0 {
        let prefix = if cols >= 18 { " ─ Commands " } else { " " };
        write!(frame, "\x1b[{top};1H{MUTED}{prefix}").unwrap();
        frame.extend(std::iter::repeat_n('─', cols - prefix.width() - 1));
        frame.push_str(RESET);
    }
    let first = (selected + 1).saturating_sub(items);
    let rows = chat.suggestions().skip(first).take(items);
    for (i, (name, description)) in rows.enumerate() {
        let active = first + i == selected;
        let marker = if active { "›" } else { " " };
        let style = if active { "\x1b[1;33m" } else { BASE };
        let name = crate::wizard::fit(name, cols - TEXT_COL);
        write!(
            frame,
            "\x1b[{};1H{BASE}\x1b[K{style} {marker} {name}",
            start + i
        )
        .unwrap();
        let space = cols.saturating_sub(TEXT_COL + name.width() + 3);
        if space >= 8 {
            let desc = crate::wizard::fit(description, space);
            write!(frame, "{BASE}{MUTED}   {desc}").unwrap();
        }
        frame.push_str(RESET);
    }
    if height > items {
        write!(frame, "\x1b[{footer};4H{BASE}").unwrap();
        let position = if count > 1 {
            format!("{}/{count}", selected + 1)
        } else {
            String::new()
        };
        let width = cols - TEXT_COL;
        let budget = width.saturating_sub(if count > 1 { position.len() + 3 } else { 0 });
        let hints = [
            ("↑↓", "select"),
            ("Tab", "complete"),
            ("Enter", "run"),
            ("Esc", "close"),
        ];
        let hints = &hints[usize::from(count == 1)..];
        let full_width = hints
            .iter()
            .map(|(key, label)| key.width() + 1 + label.len())
            .sum::<usize>()
            + 3 * (hints.len() - 1);
        let mut used = 0;
        for &(key, label) in hints {
            let gap = if used == 0 {
                ""
            } else if full_width <= budget {
                "   "
            } else {
                " "
            };
            if used + gap.len() + key.width() > budget {
                break;
            }
            write!(frame, "{gap}{key}").unwrap();
            used += gap.len() + key.width();
            if full_width <= budget {
                write!(frame, "{MUTED} {label}{BASE}").unwrap();
                used += label.len() + 1;
            }
        }
        if count > 1 && position.len() <= width {
            let gap = if used > 0 { "   " } else { "" };
            write!(frame, "{gap}\x1b[1m{position}").unwrap();
        }
        frame.push_str(RESET);
    }
}

fn background_hint(width: usize, tmux: bool) -> &'static str {
    let hints = if tmux {
        ["(Alt+B) Run in background", "(Alt+B) Background", "Alt+B"]
    } else {
        [
            "(Ctrl+B) Run in background",
            "(Ctrl+B) Background",
            "Ctrl+B",
        ]
    };
    hints
        .into_iter()
        .find(|hint| hint.len() <= width)
        .unwrap_or("")
}

fn composer_limit(rows: usize) -> usize {
    match rows {
        0..=5 => 1,
        6..=11 => 2,
        12..=19 => 3,
        _ => rows * 2 / 5,
    }
}

fn resolve_image_placements(
    history: &History,
    slices: &[ImageSlice],
    graphics: Option<images::TerminalGraphics>,
    cell_size: Option<(u32, u32)>,
    cache: &mut images::decode::ImageCache,
) -> Vec<images::ImagePlacement> {
    let Some(graphics) =
        graphics.filter(|g| g.protocol != images::ImageProtocol::Sixel || cell_size.is_some())
    else {
        return Vec::new();
    };
    let mut placements: Vec<images::ImagePlacement> = Vec::new();
    let mut cur: Option<(usize, usize, usize, usize, usize, usize)> = None;
    let flush = |cur: Option<(usize, usize, usize, usize, usize, usize)>,
                 placements: &mut Vec<images::ImagePlacement>,
                 cache: &mut images::decode::ImageCache| {
        if let Some((msg_id, slot, first_row, last_row, col, y)) = cur
            && let Some(slot_data) = history
                .image_layouts
                .get(&msg_id)
                .and_then(|l| l.slots.get(slot))
        {
            cache.request_inline(
                &slot_data.path,
                slot_data.max_cols,
                graphics.protocol,
                cell_size,
            );
            if let Some(image) = cache.fitted_inline(
                &slot_data.path,
                slot_data.max_cols,
                graphics.protocol,
                cell_size,
            ) {
                let rows = (last_row - first_row + 1).min(u16::MAX as usize) as u16;
                placements.push(images::ImagePlacement {
                    image,
                    x: col,
                    y,
                    cols: slot_data.columns,
                    rows,
                    first_row,
                });
            }
        }
    };
    for &s in slices {
        match cur {
            Some((mid, sl, first, last, col, y))
                if mid == s.msg_id
                    && sl == s.slot
                    && s.image_row == last + 1
                    && s.row == y + (last - first + 1) =>
            {
                cur = Some((mid, sl, first, s.image_row, col, y));
            }
            _ => {
                flush(cur, &mut placements, cache);
                cur = Some((s.msg_id, s.slot, s.image_row, s.image_row, s.col, s.row));
            }
        }
    }
    flush(cur, &mut placements, cache);
    placements
}

fn combine_text_and_graphics(text: &str, graphics: &str, out: &mut String) {
    out.clear();
    if graphics.is_empty() {
        out.push_str(text);
        return;
    }
    if let Some(prefix) = text.strip_suffix("\x1b[?25h") {
        out.reserve(text.len() + graphics.len());
        out.push_str(prefix);
        out.push_str(graphics);
        out.push_str("\x1b[?25h");
    } else {
        out.reserve(text.len() + graphics.len());
        out.push_str(text);
        out.push_str(graphics);
    }
}

impl Renderer {
    pub fn reset_session(&mut self, new_session: bool) {
        let surface = self.history.surface.take();
        let composer_surface = self.composer_surface.take();
        let shimmer_style = self.shimmer_style;
        let background = self.workspace.background;
        let welcome_tip = (self.welcome_tip + usize::from(new_session)) % welcome::TIP_COUNT;
        let graphics = self.graphics;
        let cell_size = self.cell_size;
        let image_layer = std::mem::take(&mut self.image_layer);
        *self = Self::default();
        self.history.surface = surface;
        self.composer_surface = composer_surface;
        self.shimmer_style = shimmer_style;
        self.workspace.background = background;
        self.welcome_tip = welcome_tip;
        self.graphics = graphics;
        self.cell_size = cell_size;
        self.image_layer = image_layer;
        self.history.images_dirty = true;
        self.image_force_redraw = true;
    }

    pub fn set_graphics(&mut self, graphics: Option<images::TerminalGraphics>) {
        if self.graphics != graphics {
            self.graphics = graphics;
            self.history.images_dirty = true;
            self.image_force_redraw = true;
            self.size = (0, 0);
        }
    }

    pub fn set_cell_size(&mut self, cell_size: Option<(u32, u32)>) {
        if self.cell_size != cell_size {
            self.cell_size = cell_size;
            self.history.images_dirty = true;
            self.image_force_redraw = true;
            self.size = (0, 0);
        }
    }

    pub fn trim_oversized_buffers(&mut self) {
        const MAX_RETAINED: usize = 64 * 1024;
        const TARGET: usize = 16 * 1024;
        for buf in [
            &mut self.frame,
            &mut self.output_frame,
            &mut self.workspace.frame,
        ] {
            if buf.capacity() > MAX_RETAINED {
                buf.clear();
                buf.shrink_to(TARGET);
            }
        }
    }

    pub fn inline_images_supported(&self) -> bool {
        self.graphics
            .is_some_and(|g| g.protocol != images::ImageProtocol::Sixel || self.cell_size.is_some())
    }

    pub fn poll_images(&mut self) -> bool {
        let polled = self.image_cache.poll();
        if polled.meta_changed {
            self.history.images_dirty = true;
        }
        if polled.meta_changed || polled.pixels_ready {
            self.overlay_frame = None;
            self.images_reconcile_needed = true;
            true
        } else {
            self.overlay_refresh_pending
        }
    }

    pub fn images_busy(&self) -> bool {
        self.overlay_refresh_pending || self.image_cache.is_loading()
    }

    // Some VT hosts never answer OSC 11. Seed the same tint pipeline with
    // a neutral base until an actual background arrives.
    pub fn init_colors(&mut self, level: shimmer::ColorLevel, colorfgbg: Option<&str>) {
        self.set_color_level(level);
        if level.supports_tint() {
            let index = colorfgbg.and_then(|s| s.rsplit(';').next()?.parse::<u8>().ok());
            let light = matches!(index, Some(7 | 15 | 231 | 245..=255));
            self.set_background(if light { [245; 3] } else { [24; 3] });
        }
    }
    pub fn set_color_level(&mut self, level: shimmer::ColorLevel) {
        if self.shimmer_style.level != level {
            self.shimmer_style.level = level;
            self.size = (0, 0);
        }
    }

    pub fn should_tick_shimmer(&self, chat: &Chat) -> bool {
        if !self.shimmer_style.level.is_animated()
            || has_fullscreen_picker(chat)
            || chat.image_overlay.is_some()
        {
            return false;
        }
        if chat.panel.is_some() {
            return self
                .agents_frame
                .as_ref()
                .is_some_and(|panel| panel.animated);
        }
        chat.has_animated_indicator()
    }

    pub fn set_shimmer_tick(&mut self, tick: u64) {
        self.shimmer_tick = tick;
    }

    pub fn set_accent(&mut self, rgb: [u8; 3]) {
        if self.shimmer_style.accent != Some(rgb) {
            self.shimmer_style.accent = Some(rgb);
            self.size = (0, 0);
        }
    }

    // Derive both surfaces from the terminal background.
    pub fn set_background(&mut self, background: [u8; 3]) {
        self.workspace.background = Some(background);
        let light = shimmer::is_light_rgb(background);
        self.shimmer_style.light = light;
        let tint = |amount| tint_sgr(self.shimmer_style, background, amount, "0;48");
        self.history.surface = Some(tint(if light { 4 } else { 12 }));
        self.composer_surface = Some(tint(if light { 2 } else { 6 }));
        self.history.images_dirty = true;
        self.size = (0, 0); // Repaint when the reply arrives after the first frame.
    }

    pub fn action_hover_changed(&self, chat: &Chat) -> bool {
        if has_fullscreen_picker(chat) {
            return false;
        }
        if chat.panel.is_some() {
            return self.agent_transcript.as_ref().is_some_and(|t| {
                t.renderer.viewport.hovered_action_index != t.hovered_action(chat.pointer)
            });
        }
        self.viewport.hovered_action_index
            != self.viewport.activity_under_pointer(
                chat,
                &self.history,
                self.size.0,
                chat_pointer(chat),
            )
    }

    // Resolve clicks against the frame the user saw, before processing scroll.
    pub fn copy_target(&self, chat: &mut Chat) -> Option<usize> {
        let latest = std::mem::take(&mut chat.copy_latest);
        let view = self.viewport;
        let first = view.height.saturating_sub(view.total);
        let message = |row: usize| {
            if !(first..view.height).contains(&row) {
                return None;
            }
            let (id, start) = self.history.start(view.top + row - first);
            self.history.copy_row(chat, id, start, row).then_some(id)
        };
        if latest {
            return (first..view.height).rev().find_map(message);
        }
        let width = self.size.0.checked_sub(2 * view.gutter)?;
        let col = copy_column(width)? + view.gutter;
        chat.scroll.iter().rev().find_map(|action| match *action {
            Scroll::Press {
                col: x,
                row,
                ctrl: false,
            } if x.abs_diff(col) <= 1 => message(row),
            _ => None,
        })
    }

    pub fn selection_input(&mut self, chat: &mut Chat, external_consumed: bool) -> Option<String> {
        let consumed = std::mem::take(&mut self.consumed_presses);
        let events = std::mem::take(&mut chat.selection_events);
        if events.is_empty() {
            return None;
        }
        let mut copied = None;
        let bg_open = chat
            .workspace
            .as_ref()
            .is_some_and(|pane| pane.background.detail.is_some());
        let in_agents = chat.panel.is_some();
        for event in events {
            match event {
                crate::chat::SelectionEvent::Clear => {
                    if self.selection.take().is_some() {
                        self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    }
                }
                crate::chat::SelectionEvent::Press { col, row } => {
                    let prev_dragged = self.selection.is_some_and(|s| s.dragged);
                    if external_consumed || consumed.contains(&(col, row)) {
                        if self.selection.take().is_some() && prev_dragged {
                            self.selection_epoch = self.selection_epoch.wrapping_add(1);
                        }
                        continue;
                    }
                    if !bg_open && !in_agents {
                        let composer_area = &chat.composer.area;
                        let in_draft = composer_area.contains(&row);
                        let bar_col = if in_draft {
                            chat.composer.width + TEXT_COL + chat.composer.inset
                        } else {
                            history_scrollbar_column(self.size.0, self.viewport.gutter)
                        };
                        if col == bar_col
                            && (in_draft && chat.composer.max_top > 0
                                || row < self.viewport.height
                                    && self.viewport.total > self.viewport.height)
                        {
                            if self.selection.take().is_some() && prev_dragged {
                                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                            }
                            continue;
                        }
                        if self.link_at(col, row).is_some() {
                            if self.selection.take().is_some() && prev_dragged {
                                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                            }
                            continue;
                        }
                    }
                    if let Some((region, pos)) = self.selection_map.hit(col, row) {
                        self.selection = Some(selection::Selection::start(region, pos, (col, row)));
                        if prev_dragged {
                            self.selection_epoch = self.selection_epoch.wrapping_add(1);
                        }
                    } else if self.selection.take().is_some() && prev_dragged {
                        self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    }
                }
                crate::chat::SelectionEvent::Drag { col, row } => {
                    if self.history.grab.is_some() {
                        continue;
                    }
                    let Some(sel) = &mut self.selection else {
                        continue;
                    };
                    if !sel.active {
                        continue;
                    }
                    if sel.region == selection::RegionId::BackgroundOutput
                        && let Some(detail) = chat
                            .workspace
                            .as_mut()
                            .and_then(|pane| pane.background.detail.as_mut())
                    {
                        detail.follow = false;
                    }
                    let Some(clamped) = self.selection_map.clamp(sel.region, col, row) else {
                        continue;
                    };
                    if !sel.dragged && (col, row) != sel.press_cell {
                        sel.dragged = true;
                        sel.head = clamped;
                        self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    } else if sel.dragged && sel.head != clamped {
                        sel.head = clamped;
                        self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    }
                }
                crate::chat::SelectionEvent::Release { col, row } => {
                    let Some(mut sel) = self.selection else {
                        continue;
                    };
                    if !sel.active {
                        continue;
                    }
                    sel.active = false;
                    if !sel.dragged
                        && (col, row) != sel.press_cell
                        && let Some(clamped) = self.selection_map.clamp(sel.region, col, row)
                    {
                        sel.dragged = true;
                        sel.head = clamped;
                    } else if sel.dragged
                        && let Some(clamped) = self.selection_map.clamp(sel.region, col, row)
                    {
                        sel.head = clamped;
                    }
                    if sel.dragged {
                        let text = self.extract_selection_text(chat, sel);
                        if !text.is_empty() {
                            self.selection = Some(sel);
                            copied = Some(text);
                        } else {
                            self.selection = None;
                        }
                        self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    } else {
                        self.selection = None;
                    }
                }
            }
        }
        copied
    }

    fn extract_selection_text(&self, chat: &Chat, sel: selection::Selection) -> String {
        let (lo, hi) = sel.bounds();
        let slice_single = |text: &str| {
            let a = selection::clamp_char_boundary(text, lo.start);
            let b = selection::clamp_char_boundary(text, hi.end);
            if a < b {
                text[a..b].to_owned()
            } else {
                String::new()
            }
        };
        let slice_lines = |lines: &[String], skip_empty: bool| {
            if lines.is_empty() {
                return String::new();
            }
            let start = lo.line.min(lines.len() - 1);
            let end = hi.line.min(lines.len() - 1);
            let mut out = Vec::new();
            for (offset, line) in lines[start..=end].iter().enumerate() {
                let line_idx = start + offset;
                if skip_empty && line.is_empty() {
                    continue;
                }
                let a = if line_idx == lo.line {
                    selection::clamp_char_boundary(line, lo.start)
                } else {
                    0
                };
                let b = if line_idx == hi.line {
                    selection::clamp_char_boundary(line, hi.end)
                } else {
                    line.len()
                };
                if a <= b {
                    out.push(line[a..b].to_owned());
                }
            }
            out.join("\n")
        };
        match sel.region {
            selection::RegionId::Composer => chat.copy_draft_range(lo.start..hi.end),
            selection::RegionId::Message(id) => {
                let Some((_, raw)) = chat.messages.get(id) else {
                    return String::new();
                };
                let text = self
                    .history
                    .documents
                    .get(&id)
                    .map_or(raw.as_str(), |d| d.text.as_str());
                slice_single(text)
            }
            selection::RegionId::Inspector(id, idx) => {
                if self.history.inspector.selected_key() != Some((id, idx)) {
                    return String::new();
                }
                self.history.inspector.extract_text(lo, hi)
            }
            selection::RegionId::Footer => slice_lines(&self.footer_lines_text, false),
            selection::RegionId::AgentHeader => slice_single(&self.agent_header_text),
            selection::RegionId::AgentMessage(id) => {
                let Some(transcript) = &self.agent_transcript else {
                    return String::new();
                };
                let Some((_, raw)) = transcript.chat.messages.get(id) else {
                    return String::new();
                };
                let text = transcript
                    .renderer
                    .history
                    .documents
                    .get(&id)
                    .map_or(raw.as_str(), |d| d.text.as_str());
                slice_single(text)
            }
            selection::RegionId::AgentInspector(id, idx) => {
                let Some(transcript) = &self.agent_transcript else {
                    return String::new();
                };
                if transcript.renderer.history.inspector.selected_key() != Some((id, idx)) {
                    return String::new();
                }
                transcript.renderer.history.inspector.extract_text(lo, hi)
            }
            selection::RegionId::AgentInput => slice_single(&self.agent_input_text),
            selection::RegionId::BackgroundHeader => {
                slice_lines(&self.bg_detail_cache.header_lines, true)
            }
            selection::RegionId::BackgroundOutput => {
                let cache = &self.bg_detail_cache;
                let cache_end = cache.output_top + cache.output_lines.len();
                let lines = if lo.line >= cache.output_top && hi.line < cache_end {
                    let s = lo.line - cache.output_top;
                    let e = hi.line - cache.output_top;
                    cache.output_lines[s..=e].to_vec()
                } else if let Some(cmd_id) = &cache.command_id {
                    let count = hi.line.saturating_sub(lo.line) + 1;
                    match chat.command_registry.page(
                        crate::team::ROOT_NAME,
                        cmd_id,
                        Some(lo.line),
                        count,
                    ) {
                        Ok(page) => page
                            .lines
                            .into_iter()
                            .map(|l| clean(&crate::team::strip_ansi(&l)).replace('\n', " "))
                            .collect(),
                        Err(_) => return String::new(),
                    }
                } else {
                    return String::new();
                };
                if lines.is_empty() {
                    return String::new();
                }
                let mut out = Vec::new();
                let last_idx = lines.len() - 1;
                for (i, line) in lines.iter().enumerate() {
                    let a = if i == 0 {
                        selection::clamp_char_boundary(line, lo.start)
                    } else {
                        0
                    };
                    let b = if i == last_idx {
                        selection::clamp_char_boundary(line, hi.end)
                    } else {
                        line.len()
                    };
                    if a <= b {
                        out.push(line[a..b].to_owned());
                    }
                }
                out.join("\n")
            }
        }
    }

    pub fn link_at(&self, col: usize, row: usize) -> Option<&LinkTarget> {
        self.links
            .iter()
            .find(|link| link.row == row && link.columns.contains(&col))
            .map(|link| &link.target)
    }

    pub fn render(&mut self, chat: &mut Chat, size: (usize, usize)) -> &str {
        let refresh_overlay = std::mem::take(&mut self.overlay_refresh_pending);
        if chat.image_overlay.is_some() {
            self.images_reconcile_needed = false;
            self.image_slices.clear();
            self.agents_frame = None;
            self.resume_frame = None;
            self.chrome = None;
            self.links.clear();
            self.selection_map.clear();
            let overlay = image_overlay::draw(
                chat,
                size.0,
                size.1,
                self.shimmer_style,
                self.graphics,
                self.cell_size,
                &mut self.image_cache,
            );
            let changed = self.overlay_frame.as_deref() != Some(overlay.text.as_str());
            let mut text = String::new();
            if changed {
                text.push_str("\x1b[?25l");
                text.push_str(&overlay.text);
                self.overlay_frame = Some(overlay.text);
                self.image_force_redraw = true;
            }
            self.desired_images = overlay.placement.into_iter().collect();
            let force = std::mem::take(&mut self.image_force_redraw) || changed;
            // Kitty can defer displaying the upload until the next terminal update.
            // Refresh tmux placeholders or reassert the hidden cursor once on idle.
            self.overlay_refresh_pending = force
                && !self.desired_images.is_empty()
                && self
                    .graphics
                    .is_some_and(|g| g.protocol == images::ImageProtocol::Kitty);
            let refresh_placeholders = refresh_overlay
                && self
                    .graphics
                    .is_some_and(|g| g.virtual_image_base.is_some());
            if refresh_overlay && !refresh_placeholders && !changed {
                text.push_str("\x1b[?25l");
            }
            let res = self.image_layer.reconcile(
                self.graphics,
                &self.desired_images,
                force,
                refresh_placeholders,
            );
            self.frame = text;
            combine_text_and_graphics(&self.frame, &res.sequences, &mut self.output_frame);
            return &self.output_frame;
        }
        if self.overlay_frame.take().is_some() {
            self.image_cache.clear_overlays();
            self.size = (0, 0);
            self.workspace.layout = crate::chat::workspace::Layout::default();
            self.image_force_redraw = true;
        }
        let suppress = has_fullscreen_overlay(chat) || chat.has_composer_panel();
        let layout = chat
            .workspace
            .as_ref()
            .filter(|_| !suppress)
            .map_or_else(crate::chat::workspace::Layout::default, |pane| {
                pane.layout(size)
            });
        let previous_layout = self.workspace.layout;
        let changed = previous_layout != layout;
        self.workspace.layout = layout;
        if changed {
            self.size = (0, 0);
            self.image_force_redraw = true;
        }
        if let Some(pane) = &mut chat.workspace {
            pane.layout = layout;
            if layout.header == 0 && !suppress {
                pane.focused = false;
                pane.diff_open = false;
            }
        }
        let mut animated_only = false;
        let mut viewport_repainted = false;
        let reconcile_needed = std::mem::take(&mut self.images_reconcile_needed);
        if layout.header == 0 {
            self.render_chat_inner(chat, size, &mut animated_only, &mut viewport_repainted);
            if animated_only
                && self.graphics.is_some()
                && !reconcile_needed
                && !self.image_force_redraw
            {
                return &self.frame;
            }
            if reconcile_needed && !viewport_repainted {
                self.desired_images = resolve_image_placements(
                    &self.history,
                    &self.image_slices,
                    self.graphics,
                    self.cell_size,
                    &mut self.image_cache,
                );
            }
            let force = std::mem::take(&mut self.image_force_redraw);
            let res = self.image_layer.reconcile(
                self.graphics,
                &self.desired_images,
                force,
                viewport_repainted,
            );
            if res.sixel_cleared {
                self.size = (0, 0);
                let _ =
                    self.render_chat_inner(chat, size, &mut animated_only, &mut viewport_repainted);
                let res2 =
                    self.image_layer
                        .reconcile(self.graphics, &self.desired_images, true, true);
                combine_text_and_graphics(&self.frame, &res2.sequences, &mut self.output_frame);
                return &self.output_frame;
            }
            if res.sequences.is_empty() {
                return &self.frame;
            }
            combine_text_and_graphics(&self.frame, &res.sequences, &mut self.output_frame);
            return &self.output_frame;
        }
        if changed
            || chat
                .workspace
                .as_ref()
                .is_none_or(|pane| pane.background.detail.is_none())
        {
            self.workspace.backdrop = Vec::new();
        }
        if let Some(pane) = chat.workspace.as_mut()
            && pane.background.detail.is_some()
            && self.workspace.backdrop.is_empty()
            && workspace::has_margins(layout)
        {
            // Freeze the workspace once per dialog size, not on each log update.
            let detail = pane.background.detail.take();
            let base = pane.layout(size);
            pane.layout = base;
            self.size = (0, 0);
            if base.chat_cols > 0 {
                let mut ignored = false;
                let mut ignored_repainted = false;
                self.render_chat_inner(
                    chat,
                    base.chat_size(),
                    &mut ignored,
                    &mut ignored_repainted,
                );
            } else {
                self.frame.clear();
            }
            let mut pane = chat.workspace.take().unwrap();
            // Preserve the actual list position, timestamp and focus hints from
            // before the click. Only lay out a new sidebar after a resize.
            let rows = if previous_layout == base {
                None
            } else {
                let mut scratch_map = selection::SelectionMap::default();
                let mut scratch_cache = workspace::BackgroundSelectionCache::default();
                Some(workspace::rows(
                    chat,
                    &mut pane,
                    self.shimmer_style,
                    self.workspace.background,
                    &[],
                    workspace::BackgroundSelectionContext {
                        selection: None,
                        feedback: None,
                        map: &mut scratch_map,
                        cache: &mut scratch_cache,
                    },
                ))
            };
            self.workspace.capture(base, &self.frame, rows.as_deref());
            pane.layout = layout;
            pane.background.detail = detail;
            chat.workspace = Some(pane);
        }
        let bg_modal_open = chat
            .workspace
            .as_ref()
            .is_some_and(|pane| pane.background.detail.is_some());
        if layout.chat_cols > 0 {
            self.render_chat_inner(
                chat,
                layout.chat_size(),
                &mut animated_only,
                &mut viewport_repainted,
            );
        } else {
            self.frame.clear();
            self.links.clear();
            self.image_slices.clear();
            self.desired_images.clear();
            if !bg_modal_open {
                self.selection_map.clear();
            }
        }
        if reconcile_needed && !viewport_repainted && layout.chat_cols > 0 && !bg_modal_open {
            self.desired_images = resolve_image_placements(
                &self.history,
                &self.image_slices,
                self.graphics,
                self.cell_size,
                &mut self.image_cache,
            );
        }
        let shifted_images: Vec<images::ImagePlacement> = if bg_modal_open {
            Vec::new()
        } else {
            self.desired_images
                .iter()
                .map(|p| images::ImagePlacement {
                    y: p.y + layout.header,
                    ..p.clone()
                })
                .collect()
        };
        let mut pane = chat.workspace.take().unwrap();
        let rows = workspace::rows(
            chat,
            &mut pane,
            self.shimmer_style,
            self.workspace.background,
            &self.workspace.backdrop,
            workspace::BackgroundSelectionContext {
                selection: self.selection.as_ref(),
                feedback: self.selection_feedback,
                map: &mut self.selection_map,
                cache: &mut self.bg_detail_cache,
            },
        );
        if let Some(sel) = self.selection
            && !self.selection_map.contains_region(sel.region)
        {
            self.selection = None;
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
        }
        self.workspace
            .draw(&self.frame, rows, changed, pane.focused);
        chat.workspace = Some(pane);
        if animated_only && self.graphics.is_some() && !reconcile_needed && !self.image_force_redraw
        {
            return &self.workspace.frame;
        }
        let force = std::mem::take(&mut self.image_force_redraw);
        let res =
            self.image_layer
                .reconcile(self.graphics, &shifted_images, force, viewport_repainted);
        if res.sixel_cleared {
            self.size = (0, 0);
            let shifted_after = if layout.chat_cols > 0 && !bg_modal_open {
                let mut ignored = false;
                let mut ignored_repainted = false;
                self.render_chat_inner(
                    chat,
                    layout.chat_size(),
                    &mut ignored,
                    &mut ignored_repainted,
                );
                self.desired_images
                    .iter()
                    .map(|p| images::ImagePlacement {
                        y: p.y + layout.header,
                        ..p.clone()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut pane = chat.workspace.take().unwrap();
            let rows = workspace::rows(
                chat,
                &mut pane,
                self.shimmer_style,
                self.workspace.background,
                &self.workspace.backdrop,
                workspace::BackgroundSelectionContext {
                    selection: self.selection.as_ref(),
                    feedback: self.selection_feedback,
                    map: &mut self.selection_map,
                    cache: &mut self.bg_detail_cache,
                },
            );
            self.workspace.draw(&self.frame, rows, true, pane.focused);
            chat.workspace = Some(pane);
            let res2 = self
                .image_layer
                .reconcile(self.graphics, &shifted_after, true, true);
            combine_text_and_graphics(
                &self.workspace.frame,
                &res2.sequences,
                &mut self.output_frame,
            );
            return &self.output_frame;
        }
        if res.sequences.is_empty() {
            return &self.workspace.frame;
        }
        combine_text_and_graphics(
            &self.workspace.frame,
            &res.sequences,
            &mut self.output_frame,
        );
        &self.output_frame
    }

    fn render_chat_inner(
        &mut self,
        chat: &mut Chat,
        size: (usize, usize),
        animated_only: &mut bool,
        viewport_repainted: &mut bool,
    ) -> &str {
        *animated_only = false;
        *viewport_repainted = false;
        let (cols, rows) = size;
        let frame = &mut self.frame;
        frame.clear();
        let inline = chat.picker.as_ref().and_then(|p| p.inline_command());
        let choices_open = inline.is_some();
        let mut resized = self.size != size || self.choices_open != choices_open;
        self.choices_open = choices_open;
        self.size = size;
        let too_small = cols < 8 || rows < 3;
        let fullscreen_picker = chat.picker.is_some() && !choices_open;
        if !too_small && !fullscreen_picker && chat.panel.is_some() {
            self.resume_frame = None;
            self.chrome = None;
            self.links.clear();
            self.image_slices.clear();
            self.desired_images.clear();
            frame.push_str("\x1b[?25l");
            let transcript = self.agent_transcript.get_or_insert_with(Default::default);
            transcript
                .renderer
                .history
                .surface
                .clone_from(&self.history.surface);
            self.selection_map.clear();
            let next = agents::draw(
                chat,
                cols,
                rows,
                transcript,
                shimmer::ShimmerFrame {
                    tick: self.shimmer_tick,
                    style: self.shimmer_style,
                },
                agents::AgentSelectionContext {
                    selection: self.selection.as_ref(),
                    feedback: self.selection_feedback,
                    map: &mut self.selection_map,
                    header_text: &mut self.agent_header_text,
                    input_text: &mut self.agent_input_text,
                },
            );
            // Transcript columns already include the roster inset, but rows are local.
            for mut link in transcript.renderer.links.drain(..) {
                if matches!(link.target, LinkTarget::Image(_)) {
                    link.row += transcript.top;
                    self.links.push(link);
                }
            }
            if let Some(sel) = self.selection
                && !self.selection_map.contains_region(sel.region)
            {
                self.selection = None;
                self.selection_epoch = self.selection_epoch.wrapping_add(1);
            }
            next.paint(frame, self.agents_frame.as_ref().filter(|_| !resized));
            self.agents_frame = Some(next);
            return frame;
        }
        self.agent_transcript = None;
        if !too_small && fullscreen_picker {
            self.agents_frame = None;
            self.chrome = None;
            self.links.clear();
            self.image_slices.clear();
            self.desired_images.clear();
            self.selection = None;
            self.selection_map.clear();
            let mut next = String::new();
            resume::draw(&mut next, chat, cols, rows);
            if !resized && self.resume_frame.as_deref() == Some(next.as_str()) {
                return frame;
            }
            frame.push_str("\x1b[?25l");
            frame.push_str(&next);
            self.resume_frame = Some(next);
            return frame;
        }
        if self.agents_frame.take().is_some() || self.resume_frame.take().is_some() {
            resized = true; // Restore the underlying screen after leaving the overlay.
        }
        if resized {
            self.image_force_redraw = true;
            self.chrome = None;
            self.links.clear();
            frame.push_str("\x1b[?25l");
            frame.push_str(BASE);
            frame.push_str("\x1b[H\x1b[2J");
            frame.push_str(RESET);
        }
        if too_small {
            self.chrome = None;
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            return frame;
        }
        let width = cols - TEXT_COL;
        let editing = !choices_open && chat.composer_panel.is_none();
        let gutter = if editing { composer_gutter(cols) } else { 0 };
        let draft_width = width - 2 * gutter;
        let text_col = TEXT_COL + gutter;
        let geometry_changed = chat.composer.inset != gutter;
        let draft = &mut self.draft;
        chat.composer.width = draft_width;
        chat.composer.inset = gutter;
        draft_rows(&chat.draft, draft_width, draft);
        let line = draft.partition_point(|&start| start <= chat.cursor) - 1;
        let column = text_col + chat.draft[draft[line]..chat.cursor].width();
        let old_lines = self.footer_lines;
        let totals = chat.displayed_totals();
        let footer_dirty = resized
            || self.viewport.waiting != chat.waiting
            || self.pending_steers != chat.steers.len()
            || self.usage != chat.usage
            || self.estimate != chat.estimate
            || self.committed_requests != chat.totals.cache_requests
            || self.totals != totals
            || self.effort != chat.effort
            || self.status != chat.status
            || self.context_window != chat.context_window
            || self.footer_selection_epoch != self.selection_epoch;
        if let Some(picker) = &mut chat.picker {
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            self.footer_lines = choices::draw(frame, picker, cols, rows);
        } else if footer_dirty {
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            self.pending_steers = chat.steers.len();
            self.footer_lines = stats_height(totals, cols, rows);
            self.usage = chat.usage;
            self.estimate = chat.estimate;
            self.committed_requests = chat.totals.cache_requests;
            self.totals = totals;
            self.effort.clone_from(&chat.effort);
            self.status.clone_from(&chat.status);
            self.context_window = chat.context_window;
        }
        // The shortcut belongs to the composer, even when the running action is offscreen.
        let hint = if editing && chat.command_registry.foreground(crate::team::ROOT_NAME) {
            background_hint(cols - 2 * gutter - 1, std::env::var_os("TMUX").is_some())
        } else {
            ""
        };
        let pad = usize::from(
            rows >= 12 || (!choices_open && chat.waiting && rows >= 6) || !hint.is_empty(),
        );
        let field_pad = usize::from(rows >= 12 && cols >= 16 && !choices_open);
        let panel_cap = {
            // At most 60% of the terminal, with room for the context,
            // a composer spacer, a chat gap and one history row.
            let cap = (rows * 6 / 10).max(1);
            let available = rows.saturating_sub(
                self.footer_lines + (usize::from(self.footer_lines > 0) + 2 * field_pad) + pad + 1,
            );
            cap.min(available).max(1)
        };
        // The panel clamps an over-tall page to a scrollable window sized from
        // the exact remaining budget; report it before asking for the frame.
        let panel_height = chat.composer_panel.as_mut().map(|panel| {
            panel.set_rows(rows);
            panel.set_max_height(panel_cap);
            panel.desired_height_at(width)
        });
        let height = match panel_height {
            Some(desired) => desired.min(panel_cap).max(1),
            None => draft.len().min(composer_limit(rows)),
        };
        let spacer = usize::from(
            !choices_open
                && rows > height + pad + 1
                && (self.footer_lines > 0 || (panel_height.is_none() && draft.len() > height)),
        );
        let divider = rows - self.footer_lines - height - field_pad - spacer;
        let bottom_row = divider + height + 1;
        let stats_row = bottom_row + field_pad + spacer;
        let composer = &mut chat.composer;
        composer.area = divider..divider + height;
        composer.footer_area = if !choices_open && self.footer_lines > 0 {
            stats_row - 1..stats_row - 1 + self.footer_lines
        } else {
            0..0
        };
        composer.padding = pad;
        composer.max_top = match panel_height {
            Some(desired) => desired.saturating_sub(height),
            None => draft.len() - height,
        };
        composer.top = composer.top.min(composer.max_top);
        if resized {
            composer.manual = false;
        }
        if panel_height.is_some() {
            // The panel owns its own scroll offset; never follow the caret.
            composer.manual = false;
            composer.top = 0;
        } else if !composer.manual {
            composer.top = composer.top.clamp((line + 1).saturating_sub(height), line);
        }
        // Keep at least one history row above the draft and transient overlays.
        let available = divider - pad - field_pad;
        let mention_active = chat.mention.is_open() && panel_height.is_none() && !choices_open;
        let mention_height = if mention_active {
            mention::height(&chat.mention, available, rows)
        } else {
            0
        };
        let count = if mention_active {
            0
        } else {
            chat.suggestions().count()
        };
        let menu_height = if count == 0 {
            0
        } else {
            (count.min(6) + 5).min(available.saturating_sub(1))
        };
        let steer_height = if panel_height.is_none()
            && menu_height == 0
            && !mention_active
            && !chat.steers.is_empty()
        {
            let budget = available.saturating_sub(1);
            if budget == 0 {
                0
            } else if budget == 1 {
                1
            } else {
                (1 + chat.steers.len().min(4)).min(budget)
            }
        } else {
            0
        };
        let visible = available - menu_height - steer_height - mention_height;
        let layout_changed = resized
            || geometry_changed
            || old_lines != self.footer_lines
            || self.viewport.height != visible
            || self.menu_height != menu_height
            || self.steer_height != steer_height
            || self.mention_height != mention_height;
        self.menu_height = menu_height;
        self.steer_height = steer_height;
        self.mention_height = mention_height;
        let chat_gutter = composer_gutter(cols);
        let chat_cols = cols - 2 * chat_gutter;
        let chat_width = if copy_column(chat_cols).is_some() {
            chat_cols - TEXT_COL - COPY_GUTTER
        } else {
            chat_cols - TEXT_COL
        };
        // Replaced messages can invalidate cached row offsets even without a stream.
        if self.viewport.transcript_epoch != chat.transcript_epoch {
            self.history = History {
                surface: self.history.surface.take(),
                inspector: std::mem::take(&mut self.history.inspector),
                activity_preferences: std::mem::take(&mut self.history.activity_preferences),
                activity_focus: self.history.activity_focus,
                top: self.history.top,
                ..Default::default()
            };
        }
        if let Some(id) = chat.take_shell_dirty() {
            self.history.activity_dirty =
                Some(self.history.activity_dirty.map_or(id, |prev| prev.min(id)));
        }
        self.history
            .layout_exec(chat, chat_cols, visible, chat_width);
        self.history.update_with_images(
            chat,
            chat_width,
            rows >= 8 && cols >= 10 && visible > 1,
            self.graphics,
            self.cell_size,
            Some(&mut self.image_cache),
        );
        self.history.reveal_exec(chat, visible);
        self.history.reveal_activity(visible);
        let (top, total) = self.history.position(
            chat,
            visible,
            divider..divider + height,
            history_scrollbar_column(cols, chat_gutter),
        );
        let first = chat.composer.top;
        let bar = thumb(first, draft.len(), height);
        let mut viewport = Viewport {
            exec_epoch: self.history.inspector.epoch,
            hovered_action_index: None,
            activity_epoch: self.history.activity_epoch,
            images_epoch: self.history.images_epoch,
            selection_epoch: self.selection_epoch,
            top,
            total,
            height: visible,
            gutter: chat_gutter,
            waiting: chat.waiting,
            compacting: chat.compacting,
            transcript_epoch: chat.transcript_epoch,
            stream: self.history.stream,
            feedback: self.feedback,
            shimmer_tick: self.shimmer_tick,
            pending_epoch: chat.pending_epoch,
        };
        viewport.hovered_action_index =
            viewport.activity_under_pointer(chat, &self.history, cols, chat_pointer(chat));
        let sel_style = selection::selection_style(self.shimmer_style);
        let blank = viewport.height.saturating_sub(viewport.total);
        self.selection_map
            .retain_not(|s| s.region != selection::RegionId::Footer);
        for row in blank..viewport.height {
            let index = viewport.top + row - blank;
            if self.history.virtual_row(chat, index).is_some() {
                continue;
            }
            if let Some(span) =
                self.history
                    .entry_selection_span(chat, index, row, chat_gutter, false)
            {
                self.selection_map.push(span);
            }
        }
        if editing && !chat.draft.is_empty() {
            for i in first..first + height {
                let end = draft.get(i + 1).copied().unwrap_or(chat.draft.len());
                let drawn = chat.draft[draft[i]..end].trim_end_matches('\n');
                if !drawn.is_empty() {
                    self.selection_map.push(selection::RowSpan {
                        region: selection::RegionId::Composer,
                        screen_row: divider + i - first,
                        box_left: text_col,
                        col_start: text_col,
                        col_end: text_col + draft_width,
                        logical_line: 0,
                        byte_start: draft[i],
                        byte_end: draft[i] + drawn.len(),
                        text: drawn.to_owned(),
                    });
                }
            }
        }
        if let Some(sel) = self.selection
            && sel.region != selection::RegionId::Footer
            && !self.selection_map.contains_region(sel.region)
        {
            self.selection = None;
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            viewport.selection_epoch = self.selection_epoch;
        }
        let shimmer = shimmer::ShimmerFrame {
            tick: self.shimmer_tick,
            style: self.shimmer_style,
        };
        let hidden = if panel_height.is_some() {
            // The panel renders its own headers and hints: no draft markers.
            (0, 0)
        } else {
            (first, chat.composer.max_top - first)
        };
        let selected_suggestion = chat.selected_suggestion();
        if !footer_dirty
            && self.rendered_selection_feedback == self.selection_feedback
            && !choices_open
            && !mention_active
            && panel_height.is_none()
            && !layout_changed
            && self.background_hint == hint
            && self.hidden == hidden
            && viewport.only_animated_changed(self.viewport)
            && self
                .chrome
                .as_ref()
                .is_some_and(|cached| cached.matches(chat, first, selected_suggestion, count))
        {
            *animated_only = true;
            let pending_changed = self.viewport.pending_epoch != viewport.pending_epoch;
            self.viewport = viewport;
            frame.push_str("\x1b[?25l");
            if !viewport.draw_animated_rows(
                cols,
                &self.history,
                chat,
                frame,
                shimmer,
                pending_changed,
            ) {
                frame.clear();
                return frame;
            }
            if (first..first + height).contains(&line) {
                write!(
                    frame,
                    "\x1b[{};{column}H\x1b[?25h",
                    divider + 1 + line - first
                )
                .unwrap();
            }
            return frame;
        }
        if frame.is_empty() {
            frame.push_str("\x1b[?25l");
        }
        // Draft rows are always redrawn. History links move with retained scroll rows.
        self.links.retain(|link| link.row < self.viewport.height);
        // A footer or composer change can bypass the animation fast path above.
        // Repainting only animated rows leaves existing image placements intact.
        if !resized && viewport.only_animated_changed(self.viewport) {
            viewport.draw_animated_rows(
                cols,
                &self.history,
                chat,
                frame,
                shimmer,
                self.viewport.pending_epoch != viewport.pending_epoch,
            );
            self.viewport = viewport;
        } else if resized || self.viewport != viewport {
            *viewport_repainted = true;
            let previous = if resized {
                Viewport::default()
            } else {
                self.viewport
            };
            self.image_slices.clear();
            let allow_scroll = !self.workspace.layout.panel
                && !self.image_layer.has_retained()
                && self.history.image_layouts.is_empty();
            viewport.draw(
                previous,
                (cols, allow_scroll),
                &self.history,
                chat,
                (frame, &mut self.links, &mut self.image_slices),
                (shimmer, self.selection.as_ref()),
            );
            self.desired_images = resolve_image_placements(
                &self.history,
                &self.image_slices,
                self.graphics,
                self.cell_size,
                &mut self.image_cache,
            );
            if resized {
                self.image_force_redraw = true;
            }
            if viewport.total == 0 && chat.messages.is_empty() {
                let accent = match shimmer.style.level {
                    shimmer::ColorLevel::NoColor => "",
                    _ => ACCENT,
                };
                let reserved_top =
                    welcome::draw(frame, cols, visible, chat_gutter, self.welcome_tip, accent);
                draw_logo(
                    frame,
                    (chat_cols, visible),
                    chat_gutter,
                    reserved_top,
                    self.workspace.background,
                    shimmer.style,
                );
            }
            self.viewport = viewport;
        }
        let composer_surface = self.composer_surface.as_deref().unwrap_or(BASE);
        let surface = if choices_open { BASE } else { composer_surface };
        if layout_changed
            || self.hidden != hidden
            || self.background_hint != hint
            || self.rendered_selection_feedback != self.selection_feedback
        {
            self.hidden = hidden;
            self.background_hint = hint;
            self.rendered_selection_feedback = self.selection_feedback;
            if pad > 0 {
                let gap_row = divider - field_pad;
                write!(frame, "\x1b[{gap_row};1H{BASE}\x1b[K{RESET}").unwrap();
                if !hint.is_empty() {
                    let color = if self.shimmer_style.level == shimmer::ColorLevel::NoColor {
                        "\x1b[1m"
                    } else {
                        ACCENT
                    };
                    write!(frame, "\x1b[{}G{color}{hint}{RESET}", gutter + 2).unwrap();
                }
                if let Some(ok) = self.selection_feedback {
                    let (badge, badge_color) = if ok {
                        ("✓ Copied", "\x1b[32m")
                    } else {
                        ("× Copy failed", "\x1b[31m")
                    };
                    let used_left = if hint.is_empty() {
                        gutter + 1
                    } else {
                        gutter + 1 + hint.width() + 2
                    };
                    let badge_col = cols.saturating_sub(gutter + badge.width());
                    if badge_col > used_left {
                        write!(frame, "\x1b[{badge_col}G{badge_color}{badge}{RESET}").unwrap();
                    }
                }
            }
            if field_pad > 0 {
                paint_inset_row(frame, divider, cols, gutter, surface);
                paint_inset_row(frame, bottom_row, cols, gutter, surface);
            }
            if spacer > 0 {
                let spacer_row = bottom_row + field_pad;
                write!(frame, "\x1b[{spacer_row};1H{BASE}\x1b[K{RESET}").unwrap();
            }
            let hidden_label = |arrow: char, count| {
                if count == 0 {
                    String::new()
                } else if pad > 0 && cols >= 20 {
                    format!(
                        "{arrow} {count} {}",
                        if count == 1 { "line" } else { "lines" }
                    )
                } else {
                    format!("{arrow}{count}")
                }
            };
            let label = [hidden_label('↑', hidden.0), hidden_label('↓', hidden.1)];
            let label = label
                .iter()
                .filter(|label| !label.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("  ");
            if field_pad + spacer > 0 && !label.is_empty() && label.width() + 2 <= draft_width {
                let col = cols - gutter - 3 - label.width();
                let background = if field_pad > 0 { surface } else { BASE };
                write!(
                    frame,
                    "\x1b[{bottom_row};{col}H{background}{MUTED} {label} "
                )
                .unwrap();
            }
            frame.push_str(RESET);
        }
        if steer_height > 0 {
            draw_steers(frame, chat, visible + 1, steer_height, cols);
        }
        if menu_height > 0 {
            draw_suggestions(frame, chat, visible + 1, menu_height, cols, count);
        }
        if mention_height > 0 {
            let view = mention::draw(frame, &chat.mention, visible + 1, mention_height, cols);
            chat.mention.set_panel_view(Some(view));
        } else {
            chat.mention.set_panel_view(None);
        }
        if !choices_open && self.footer_lines > 0 && (footer_dirty || layout_changed) {
            self.footer_selection_epoch = self.selection_epoch;
            draw_stats(
                frame,
                chat,
                cols,
                (stats_row, self.footer_lines),
                self.selection.as_ref().map(|s| (s, sel_style)),
                (&mut self.footer_rows, &mut self.footer_lines_text),
            );
            self.selection_map
                .retain_not(|s| s.region == selection::RegionId::Footer);
            for span in &self.footer_rows {
                self.selection_map.push(span.clone());
            }
        } else if choices_open || self.footer_lines == 0 {
            self.footer_rows.clear();
            self.footer_lines_text.clear();
            self.selection_map
                .retain_not(|s| s.region == selection::RegionId::Footer);
        }
        if let Some(panel) = &mut chat.composer_panel {
            self.chrome = None;
            // The panel replaces the whole composer block: background and
            // erase-to-eol per row, no prompt gutter, no placeholder, no
            // caret. Its own lines already carry header/hints/status.
            let lines = panel.lines(width);
            // A page clamped to the window still has hidden lines: draw the
            // scrollbar strictly beside the panel's scrollable row range.
            let sb = panel.scrollbar(width, height);
            panel.set_bounds(divider, height, sb.top, width);
            let bar = thumb(sb.top, sb.total, sb.visible);
            for row in 0..height {
                write!(frame, "\x1b[{};1H{surface}\x1b[K", divider + 1 + row).unwrap();
                if let Some(text) = lines.get(row) {
                    frame.push_str(text);
                }
                if !bar.is_empty() && row >= sb.start_row && row < sb.start_row + sb.visible {
                    let glyph = if bar.contains(&(row - sb.start_row)) {
                        "┃"
                    } else {
                        "│"
                    };
                    write!(frame, "\x1b[{cols}G{MUTED}{glyph}").unwrap();
                }
                frame.push_str(RESET);
            }
            return frame;
        }
        let command = chat.command_range();
        let shell_prefix = chat.shell_prefix_range();
        let running_shell = chat.has_running_shell();
        let highlight = command
            .as_ref()
            .map(|token| (token, COMMAND))
            .or_else(|| shell_prefix.as_ref().map(|token| (token, SHELL)));
        // While the composer browses the global prompt history the hint shows
        // how far back the visible prompt is.
        let browsing = chat
            .history_position()
            .map(|(index, total)| format!("↑↓ history {index}/{total}"));
        let browsing_hint = [browsing.as_deref().unwrap_or_default()];
        let hints: &[&str] = if browsing.is_some() {
            &browsing_hint
        } else if shell_prefix.is_some() {
            match (running_shell, chat.waiting) {
                (true, _) => &[
                    "Enter run shell · Esc stop shell · Ctrl+J newline",
                    "Enter run shell · Esc stop shell",
                    "Enter run shell",
                ],
                (false, true) => &[
                    "Enter run shell · Esc stop · Ctrl+J newline",
                    "Enter run shell · Esc stop",
                    "Enter run shell",
                ],
                (false, false) => &["Enter run shell · Ctrl+J newline", "Enter run shell"],
            }
        } else {
            match (running_shell, chat.waiting, chat.steers.is_empty()) {
                (true, true, false) => &[
                    "Enter steer · Alt+↑ cancel · Esc stop shell · Ctrl+J newline",
                    "Enter steer · Esc stop shell",
                    "Esc stop shell",
                ],
                (true, true, true) => &[
                    "Enter steer · Esc stop shell · Ctrl+J newline",
                    "Enter steer · Esc stop shell",
                    "Esc stop shell",
                ],
                (true, false, _) => &[
                    "Enter send · Esc stop shell · Ctrl+J newline",
                    "Enter send · Esc stop shell",
                    "Esc stop shell",
                ],
                (false, true, false) => &[
                    "Enter steer · Alt+↑ cancel · Esc stop · Ctrl+J newline",
                    "Enter steer · Alt+↑ cancel · Esc stop",
                    "Enter steer · Esc stop",
                    "Esc stop",
                ],
                (false, true, true) => &[
                    "Enter steer · Esc stop · Ctrl+J newline",
                    "Enter steer · Esc stop",
                    "Esc stop",
                ],
                (false, false, _) if command.is_some() || count > 0 => &[],
                (false, false, _) => &[
                    "Enter send · Ctrl+J newline",
                    "Ctrl+J newline",
                    "Enter send",
                ],
            }
        };
        for i in first..first + height {
            let end = draft.get(i + 1).copied().unwrap_or(chat.draft.len());
            let text = chat.draft[draft[i]..end].trim_end_matches('\n');
            let mut occupied = text.width();
            paint_inset_row(frame, divider + 1 + i - first, cols, gutter, surface);
            if i == first {
                prompt(frame, surface);
            } else {
                frame.push_str("   ");
            }
            if let Some(command) = inline {
                write!(
                    frame,
                    "{COMMAND}{}{surface}",
                    crate::wizard::fit(command, width)
                )
                .unwrap();
                if width >= 20 {
                    let active = model_label(chat.status.as_deref().unwrap_or("local"), width - 10);
                    write!(frame, "{MUTED}   {active}").unwrap();
                }
            } else if chat.draft.is_empty() {
                // Local mode (a configuration exists but resolves to no model)
                // shows a one-line hint instead of the plain placeholder.
                let placeholder = placeholder(chat);
                if draft_width >= placeholder.width() + 2 {
                    write!(frame, "\x1b[2m{placeholder}").unwrap();
                    occupied = placeholder.width();
                }
            } else {
                // Only leading whitespace can precede a command or shell prefix.
                // Keep the rest of the row on the normal attachment/link path.
                let mut consumed = 0;
                if let Some((token, _)) = highlight
                    && token.start < draft[i] + text.len()
                    && token.end > draft[i]
                {
                    consumed = (token.end - draft[i]).min(text.len());
                }
                let composer_sel = self.selection.as_ref().and_then(|s| {
                    s.row_slice(
                        selection::RegionId::Composer,
                        0,
                        draft[i],
                        draft[i] + text.len(),
                    )
                });
                let images: Vec<(&Range<usize>, &Path)> = if composer_sel.is_some() {
                    chat.images(None).collect()
                } else {
                    Vec::new()
                };
                if let Some(sel_range) = composer_sel {
                    let s = selection::clamp_char_boundary(text, sel_range.start);
                    let e = selection::clamp_char_boundary(text, sel_range.end);
                    let cmd_start =
                        highlight.map_or(0, |(token, _)| token.start.saturating_sub(draft[i]));
                    let cmd_style = highlight.map_or(COMMAND, |(_, style)| style);
                    let draw_slice =
                        |frame: &mut String, links: &mut Vec<LinkHit>, slice: Range<usize>| {
                            if slice.is_empty() {
                                return;
                            }
                            let slice_col = text_col + text[..slice.start].width();
                            if slice.start < consumed {
                                let cmd_seg_end = consumed.min(slice.end);
                                if slice.start < cmd_start {
                                    let pre_end = cmd_start.min(cmd_seg_end);
                                    frame.push_str(&text[slice.start..pre_end]);
                                    if pre_end < cmd_seg_end {
                                        frame.push_str(cmd_style);
                                        frame.push_str(&text[pre_end..cmd_seg_end]);
                                        frame.push_str(surface);
                                    }
                                } else {
                                    frame.push_str(cmd_style);
                                    frame.push_str(&text[slice.start..cmd_seg_end]);
                                    frame.push_str(surface);
                                }
                                if cmd_seg_end < slice.end {
                                    let rest_col = text_col + text[..cmd_seg_end].width();
                                    linked_text(
                                        frame,
                                        links,
                                        (divider + i - first, rest_col, surface),
                                        &text[cmd_seg_end..slice.end],
                                        draft[i] + cmd_seg_end,
                                        images.iter().copied(),
                                        None,
                                    );
                                }
                            } else {
                                linked_text(
                                    frame,
                                    links,
                                    (divider + i - first, slice_col, surface),
                                    &text[slice.clone()],
                                    draft[i] + slice.start,
                                    images.iter().copied(),
                                    None,
                                );
                            }
                        };
                    draw_slice(frame, &mut self.links, 0..s);
                    if s < e {
                        write!(frame, "{sel_style}{}{RESET}{surface}", &text[s..e]).unwrap();
                    }
                    draw_slice(frame, &mut self.links, e..text.len());
                } else {
                    if let Some((token, style)) = highlight
                        && consumed > 0
                    {
                        let start = token.start.saturating_sub(draft[i]);
                        frame.push_str(&text[..start]);
                        frame.push_str(style);
                        frame.push_str(&text[start..consumed]);
                        frame.push_str(surface);
                    }
                    linked_text(
                        frame,
                        &mut self.links,
                        (
                            divider + i - first,
                            text_col + text[..consumed].width(),
                            surface,
                        ),
                        &text[consumed..],
                        draft[i] + consumed,
                        chat.images(None),
                        None,
                    );
                }
            }
            if inline.is_none() && draft.len() == 1 {
                let room = draft_width.saturating_sub(occupied + 3);
                if let Some(hint) = hints.iter().find(|s| s.width() <= room) {
                    let col = cols - gutter - 1 - hint.width();
                    write!(frame, "\x1b[{col}G{MUTED}{hint}").unwrap();
                }
            }
            if !bar.is_empty() {
                let glyph = if bar.contains(&(i - first)) {
                    "┃"
                } else {
                    "│"
                };
                let col = cols - gutter;
                write!(frame, "\x1b[{col}G{MUTED}{glyph}").unwrap();
            }
            frame.push_str(RESET);
        }
        if choices_open {
            self.chrome = None;
        } else {
            self.chrome.get_or_insert_with(ChromeCache::default).update(
                chat,
                first,
                selected_suggestion,
                count,
            );
        }
        if choices_open || !(first..first + height).contains(&line) {
            return frame;
        }
        write!(
            frame,
            "\x1b[{};{column}H\x1b[?25h",
            divider + 1 + line - first
        )
        .unwrap();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE: &str = "\x1b[0;48;2;30;30;30m";
    const COMPOSER_SURFACE: &str = "\x1b[0;48;2;15;15;15m";

    #[test]
    fn empty_welcome_keeps_its_tip_until_a_new_session() {
        const FIRST: &str =
            "Ask Nexi to explore your codebase, implement features, or review changes.";
        const SECOND: &str = "Use /resume to find and continue a session in this directory.";
        const THIRD: &str = "Send a follow-up while Nexi is working to steer the current turn.";

        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let size = (88, 30);
        let start = renderer.render(&mut chat, size);
        assert!(start.contains("Nexi Agent") && start.contains(FIRST));
        assert!(start.contains(&format!("{ACCENT}██▄ █")));
        chat.input(b"/");
        assert!(renderer.render(&mut chat, (87, 30)).contains(FIRST));
        chat.input(b"\x03");
        chat.input(b"start\r");
        let started = renderer.render(&mut chat, size);
        assert!(!started.contains(FIRST) && !started.contains("Nexi Agent"));
        assert!(started.contains(&format!("\x1b[5;1H{BASE}\x1b[K")));

        let dir = tempfile::tempdir().unwrap();
        for expected in [SECOND, THIRD] {
            chat.input(b"/new\r");
            assert!(matches!(
                chat.session_action.take(),
                Some(crate::chat::SessionAction::New)
            ));
            let session =
                crate::storage::SessionDir::pending(dir.path(), chrono::Local::now().date_naive());
            chat.switch_chat(session).unwrap();
            assert!(chat.messages.is_empty());
            renderer.reset_session(true);
            let empty = renderer.render(&mut chat, size);
            assert!(empty.contains(expected) && !empty.contains(FIRST));
        }
        renderer.reset_session(false);
        assert!(renderer.render(&mut chat, size).contains(THIRD));
    }

    #[test]
    fn empty_logo_stays_centered_reflows_and_clears_when_chat_starts() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_color_level(shimmer::ColorLevel::TrueColor);
        renderer.set_background([37, 42, 50]);
        let size = (80, 38);
        let large_logo = logo::rows(80, 30);
        let first_line = large_logo[0];
        let start = renderer.render(&mut chat, size).to_owned();
        let original_top = (renderer.viewport.height - large_logo.len()) / 2 + 1;
        assert!(start.contains(&format!(
            "\x1b[22;38;2;67;71;78m\x1b[{original_top};24H{first_line}"
        )));
        assert!(!renderer.render(&mut chat, size).contains(first_line));

        chat.input(b"/");
        let with_menu = renderer.render(&mut chat, (size.0, 35)).to_owned();
        assert!(renderer.menu_height > 0);
        let height = renderer.viewport.height;
        let menu_logo = logo::rows(size.0 - 4, height - 5);
        assert!(menu_logo.len() < large_logo.len());
        let top = ((height - menu_logo.len()) / 2 + 1).max(7);
        let col = (size.0 - menu_logo[0].len()) / 2 + 1;
        assert!(with_menu.contains(&format!("\x1b[{top};{col}H{}", menu_logo[0])));
        chat.input(b"\x03");
        renderer.render(&mut chat, size);

        chat.input(b"first\nsecond\nthird");
        let multiline = renderer.render(&mut chat, size).to_owned();
        let new_top = (renderer.viewport.height - large_logo.len()) / 2 + 1;
        assert_eq!(new_top, original_top - 1);
        assert!(multiline.contains(&format!("\x1b[{new_top};24H{first_line}")));

        chat.input(b"\r");
        let populated = renderer.render(&mut chat, size);
        assert!(!populated.contains(first_line));
        assert!(populated.contains(&format!("\x1b[{new_top};1H{BASE}\x1b[K")));
        assert!(populated.contains("first"));

        let dir = tempfile::tempdir().unwrap();
        let session =
            crate::storage::SessionDir::pending(dir.path(), chrono::Local::now().date_naive());
        chat.switch_chat(session).unwrap();
        renderer.reset_session(true);
        let start = renderer.render(&mut chat, size);
        assert!(start.contains(&format!("\x1b[{original_top};24H{first_line}")));
    }

    #[test]
    fn empty_logo_respects_compact_geometry_and_color_capabilities() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let size = (30, 25);
        let small_logo = logo::rows(26, 12);
        let first_line = small_logo[0];
        let compact = renderer.render(&mut chat, size).to_owned();
        let top = (renderer.viewport.height - small_logo.len()) / 2 + 1;
        assert!(compact.contains(&format!("{MUTED}\x1b[{top};7H{first_line}")));
        assert!(!compact.contains("38;2;"));

        renderer.set_color_level(shimmer::ColorLevel::TrueColor);
        renderer.set_background([250; 3]);
        let light = renderer.render(&mut chat, size);
        assert!(light.contains(&format!(
            "\x1b[22;38;2;215;215;215m\x1b[{top};7H{first_line}"
        )));
        assert!(!renderer.render(&mut chat, (30, 10)).contains(first_line));

        renderer.set_color_level(shimmer::ColorLevel::NoColor);
        assert!(!renderer.render(&mut chat, size).contains(first_line));
    }

    #[test]
    fn slash_suggestions_use_the_divider_and_restore_history() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "latest".into()));
        let mut renderer = Renderer::default();
        let size = (100, 20);
        renderer.render(&mut chat, size);
        let height = renderer.viewport.height;
        let footer_row = height - 1;
        chat.input(b"/");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("› /agents"));
        assert!(frame.contains("Compact the supervisor's context now"));
        assert!(frame.contains("Edit global configuration settings"));
        assert!(frame.contains("Adjust thinking effort for the active model"));
        assert!(frame.contains("Exit Nexi"));
        let heading = format!(" ─ Commands {}{RESET}", "─".repeat(87));
        assert!(frame.find(&heading).unwrap() < frame.find("› /agents").unwrap());
        assert!(frame.contains(&format!("Tab{MUTED} complete")));
        assert!(frame.contains("↑↓"));
        assert!(frame.contains(&format!("\x1b[{footer_row};4H{BASE}")));
        let total = chat.suggestions().count();
        assert_eq!(
            total, 14,
            "/fork and /mcp are part of the default command registry"
        );
        assert!(frame.contains(&format!("\x1b[1m1/{total}{RESET}")));
        assert!(!frame.contains(&format!("\x1b[1m1/1{RESET}")));
        assert!(!frame.contains(COMMAND));
        chat.input(b"\x1b[A");
        assert!(
            renderer
                .render(&mut chat, size)
                .contains("Manage providers and models")
        );
        chat.input(b"\x1b[B");
        for n in 0..9 {
            chat.commands
                .register(&format!("/ztest{n}"), "test", |_| {});
        }
        chat.input(b"\x1b[A");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("\x1b[1;33m › /ztest8"));
        let total = chat.suggestions().count();
        assert!(frame.contains(&format!("\x1b[1m{total}/{total}")));
        assert!(!frame.contains("/ztest2"));
        let footer = format!("\x1b[{footer_row};4H{BASE}↑↓{MUTED} select");
        assert!(frame.contains(&footer));
        assert_eq!(renderer.viewport.height, height - 11);
        chat.input(b"\x1b[B");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains(&footer));
        assert!(frame.contains(&format!("\x1b[1m1/{total}")));
        assert!(frame.contains("› /agents"));
        let narrow = renderer.render(&mut chat, (30, 12));
        assert!(narrow.contains("─ Commands ─"));
        assert!(narrow.contains("↑↓ Tab Enter Esc"));
        assert!(narrow.contains(&format!("\x1b[1m1/{total}")));
        renderer.render(&mut chat, size);
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("latest"));
        assert!(!frame.contains("─ Commands"));
        assert_eq!(renderer.viewport.height, height);
        for rows in 3..=20 {
            chat.input(b"\x03/");
            assert!(renderer.render(&mut chat, (8, rows)).contains("› /ag…"));
        }
    }

    #[test]
    fn slash_highlight_preserves_wrap_arguments_and_attachment_columns() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_background([0; 3]);
        chat.input(b"/prov\t");
        let frame = renderer.render(&mut chat, (9, 20));
        assert!(frame.contains(&format!("{COMMAND}/prov{COMPOSER_SURFACE}")));
        assert!(frame.contains(&format!("{COMMAND}ider{COMPOSER_SURFACE}")));
        assert!(!frame.contains("Manage providers"));
        chat.input(b" arg ");
        chat.attach_image(1, std::env::temp_dir().join("s.png"));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains(&format!("{COMMAND}/provider{COMPOSER_SURFACE} arg ")));
        assert_eq!(
            renderer.links[0].columns.start,
            TEXT_COL + chat.composer.inset + "/provider arg ".len()
        );
        assert_eq!(chat.draft, "/provider arg [#image 1]");
    }

    #[test]
    fn initial_surfaces_work_without_osc_and_follow_late_replies() {
        use shimmer::ColorLevel::*;
        let mut renderer = Renderer::default();
        renderer.init_colors(TrueColor, None);
        assert_eq!(
            renderer.composer_surface.as_deref(),
            Some("\x1b[0;48;2;37;37;37m")
        );
        renderer.set_background([40, 44, 52]);
        assert_eq!(
            renderer.composer_surface.as_deref(),
            Some("\x1b[0;48;2;52;56;64m")
        );
        assert_eq!(renderer.workspace.background, Some([40, 44, 52]));
        renderer.init_colors(Ansi256, Some("0;default;15"));
        assert!(renderer.shimmer_style.light);
        assert_eq!(
            renderer.composer_surface.as_deref(),
            Some("\x1b[0;48;5;255m")
        );
        renderer.set_background([0; 3]);
        assert_eq!(
            renderer.composer_surface.as_deref(),
            Some("\x1b[0;48;5;233m")
        );
        assert_eq!(
            renderer.history.surface.as_deref(),
            Some("\x1b[0;48;5;234m")
        );
        for level in [NoColor, Ansi16] {
            let mut plain = Renderer::default();
            plain.init_colors(level, None);
            assert!(plain.composer_surface.is_none());
            assert!(plain.history.surface.is_none());
        }
    }
    #[test]
    fn terminal_background_tints_user_messages_and_the_inset_composer_field() {
        let mut chat = Chat::default();
        chat.input(b"hello\r");
        chat.messages.push(('●', "`answer`".into()));
        let mut renderer = Renderer::default();
        let size = (60, 20);
        let plain = renderer.render(&mut chat, size);
        assert!(!plain.contains("48;") && !plain.contains("38;2;"));
        assert!(plain.contains(&format!("\x1b[15;1H{BASE}\x1b[K{RESET}")));
        assert!(plain.contains(&format!("\x1b[19;1H{BASE}\x1b[K{RESET}")));
        assert!(plain.contains(&format!("\x1b[20;1H{BASE}\x1b[K  {STRONG}local")));
        assert!(plain.contains(&format!("\x1b[17;1H{BASE}\x1b[K\x1b[3G {ACCENT}›")));
        assert!(!plain.contains('─'));

        for (color, user, composer) in [
            (
                [255; 3],
                "\x1b[0;48;2;244;244;244m",
                "\x1b[0;48;2;249;249;249m",
            ),
            (
                [10, 20, 30],
                "\x1b[0;48;2;39;48;57m",
                "\x1b[0;48;2;24;34;43m",
            ),
        ] {
            renderer.set_background(color);
            let frame = renderer.render(&mut chat, size);
            assert!(frame.contains(&format!("\x1b[3G {ACCENT}›{user} hello")));
            for row in 9..=11 {
                assert!(frame.contains(&inset_field(row, 60, user)), "{frame:?}");
            }
            assert!(frame.contains(&format!(" {ACCENT}●{BASE} \x1b[32manswer")));
            assert!(frame.contains(&format!("\x1b[15;1H{BASE}\x1b[K{RESET}")));
            for row in 16..=18 {
                assert!(frame.contains(&inset_field(row, 60, composer)), "{frame:?}");
            }
            assert!(frame.contains(&format!("\x1b[19;1H{BASE}\x1b[K{RESET}")));
            assert!(frame.contains(&format!("\x1b[20;1H{BASE}\x1b[K  {STRONG}local")));
            assert!(frame.contains(&format!("\x1b[3G {ACCENT}›{composer} ")));
        }

        chat.input(b"draft");
        let typed = renderer.render(&mut chat, size);
        assert!(typed.contains(&format!("\x1b[3G {ACCENT}›\x1b[0;48;2;24;34;43m draft")));
        assert!(typed.ends_with("\x1b[17;11H\x1b[?25h"));
        chat.input(b"\x1b[<0;7;17M\x1b[<0;7;17mX");
        assert_eq!(chat.draft, "dXraft");
    }

    fn inset_field(row: usize, cols: usize, tint: &str) -> String {
        format!(
            "\x1b[{row};1H{BASE}\x1b[K\x1b[3G{tint}{:width$}\x1b[3G",
            "",
            width = cols - 4
        )
    }

    #[test]
    fn copy_targets_only_message_icons_and_shows_feedback() {
        let mut chat = Chat::default();
        chat.input(b"**test**\r");
        chat.messages.push(('●', "hello\nworld".into()));
        chat.messages.push(('!', "error".into()));
        let mut r = Renderer::default();
        let size = (50, 20);
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
        let first = r.viewport.height - r.viewport.total;
        for (offset, col, expected) in [
            (1, 46, Some(0)),
            (2, 46, None),
            (3, 46, None),
            (4, 45, Some(1)),
            (4, 49, None),
            (5, 46, None),
            (6, 46, None),
            (7, 46, None),
        ] {
            chat.input(
                format!(
                    "\x1b[<0;{col};{}M\x1b[<0;{col};{}m",
                    first + offset + 1,
                    first + offset + 1
                )
                .as_bytes(),
            );
            assert_eq!(r.copy_target(&mut chat), expected);
            r.render(&mut chat, size);
        }
        assert_eq!(chat.copy_text(0), "**test**");
        assert_eq!(chat.copy_text(1), "hello\nworld");
        r.feedback = Some((1, true));
        let frame = r.render(&mut chat, size);
        assert_eq!(frame.matches('✓').count(), 1);
        assert_eq!(frame.matches('⧉').count(), 1);
        r.feedback = Some((0, false));
        assert!(r.render(&mut chat, size).contains('×'));
        r.feedback = None;
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
    }

    #[test]
    fn copy_scrolled_message_includes_full_paste_and_preserves_image_label() {
        let mut chat = Chat::default();
        let pasted = "a\n".repeat(40);
        chat.insert_paste(pasted.clone().into_bytes());
        chat.attach_image(1, "/tmp/a.png".into());
        chat.input(b"\r");
        chat.messages.push(('●', "test\n".repeat(40)));
        let mut r = Renderer::default();
        assert_eq!(r.render(&mut chat, (40, 15)).matches('⧉').count(), 1);
        chat.input(b"\x1b[<0;36;1M");
        assert_eq!(r.copy_target(&mut chat), Some(1));
        chat.scroll.push(Scroll::Top);
        r.render(&mut chat, (40, 15));
        chat.input(b"\x1b[<0;36;2M");
        assert_eq!(r.copy_target(&mut chat), Some(0));
        assert_eq!(chat.copy_text(0), format!("{pasted}[#image 1]"));
        r.render(&mut chat, (40, 15));
        for key in ["\x07", "\x1b[103;5u", "\x1b[27;5;103~"] {
            chat.input(key.as_bytes());
            assert_eq!(r.copy_target(&mut chat), Some(1));
        }
    }

    #[test]
    fn tables_resize_for_both_roles_with_bubble_padding() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        for role in ['›', '●'] {
            chat.messages.push((
                role,
                "Name | Result\n---|---\n`abcdefghijk` | **Done**".into(),
            ));
        }
        for cols in [60, 22, 14, 60] {
            renderer.render(&mut chat, (cols, 32));
            for id in 0..2 {
                let doc = &renderer.history.documents[&id];
                assert_eq!(doc.text.contains('┼'), cols != 14);
                if cols != 14 {
                    assert_eq!(
                        doc.text.lines().next().unwrap().width(),
                        22.min(cols - TEXT_COL - COPY_GUTTER)
                    );
                }
            }
        }
    }

    #[test]
    fn markdown_formats_both_roles_without_changing_the_prompt() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        chat.input(b"**hello**");
        assert!(r.render(&mut chat, (60, 24)).contains("**hello**"));
        chat.input(b"\r");
        assert_eq!(chat.submission.as_ref().unwrap().text, "**hello**");
        chat.waiting = false;
        chat.messages.push(('●', "*answer*".into()));
        let frame = r.render(&mut chat, (60, 24));
        assert!(frame.contains(&format!("\x1b[1;35mhello{RESET}{SURFACE}")));
        assert!(frame.contains(&format!("\x1b[3manswer{RESET}{BASE}")));
        assert_eq!(chat.messages[1].1, "*answer*");
    }

    #[test]
    fn image_scroll_keeps_the_click_target_on_the_label() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "line\n".repeat(30)));
        chat.attach_image(1, std::env::temp_dir().join("image.png"));
        chat.input(b"\r");
        r.render(&mut chat, (60, 24));
        let row = r.links[0].row;
        chat.scroll.push(Scroll::Lines(-1));
        r.render(&mut chat, (60, 24));
        assert!(r.link_at(4, row).is_none());
        assert_eq!(r.link_at(4, row + 1), None);
        assert_eq!(
            r.link_at(6, row + 1),
            Some(&LinkTarget::Image(std::env::temp_dir().join("image.png")))
        );
    }

    #[test]
    fn list_continuations_align_for_both_roles_and_preserve_copy_text() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let source = "- **alpha** beta gamma delta epsilon zeta";
        for mark in ['›', '●'] {
            chat.messages.push((mark, source.into()));
        }
        for cols in [24, 100, 24] {
            renderer.render(&mut chat, (cols, 24));
            for id in 0..2 {
                let doc = &renderer.history.documents[&id];
                assert_eq!(doc.indents.is_empty(), cols == 100);
                assert!(doc.indents.values().all(|&n| n == 2));
                assert_eq!(chat.copy_text(id), source);
            }
        }
    }

    #[test]
    fn list_image_hitbox_includes_the_hanging_indent() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"- see this image ");
        chat.attach_image(1, std::env::temp_dir().join("list.png"));
        chat.input(b"\r");
        r.render(&mut chat, (26, 24));
        assert_eq!(r.links[0].columns.start, TEXT_COL + 2);
        let row = r.links[0].row;
        assert_eq!(r.link_at(TEXT_COL, row), None);
        assert_eq!(
            r.link_at(TEXT_COL + 2, row),
            Some(&LinkTarget::Image(std::env::temp_dir().join("list.png")))
        );
    }

    #[test]
    fn image_hitboxes_follow_markdown_wrap_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        let file = std::env::temp_dir().join("a #b.png");
        let path = file.as_path();
        chat.input("**界** ".as_bytes());
        chat.attach_image(1, path.into());
        chat.input(b" [#image 1]");
        assert!(
            r.render(&mut chat, (60, 24))
                .contains(reqwest::Url::from_file_path(path).unwrap().as_str())
        );
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.frame.matches("\x1b[4m").count(), 1);
        assert!(
            r.frame
                .contains(&format!("{RESET}{COMPOSER_SURFACE} [#image 1]"))
        );
        assert_eq!(r.links[0].columns, 13..23);
        chat.input(b"\r");
        r.render(&mut chat, (60, 24));
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.frame.matches("\x1b[4m").count(), 1);
        assert!(r.frame.contains(&format!("{RESET}{SURFACE} [#image 1]")));
        assert_eq!(r.links[0].columns, 9..19);
        let row = r.links[0].row;
        assert_eq!(r.link_at(19, row), None);
        chat.input(format!("\x1b[<16;9;{}M", row + 1).as_bytes());
        let (col, row) = chat.link_click.unwrap();
        assert_eq!(r.link_at(col, row), Some(&LinkTarget::Image(path.into())));
        r.render(&mut chat, (13, 24));
        assert!(r.links.len() > 1);
        assert_eq!(r.links.iter().map(|l| l.columns.len()).sum::<usize>(), 10);
        r.render(&mut chat, (6, 2));
        assert!(r.links.is_empty());
    }
    #[test]
    fn markdown_links_resolve_from_ctrl_click_and_plain_click() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages
            .push(('●', "See [Google](https://google.com) now".into()));
        r.render(&mut chat, (60, 24));
        let target = LinkTarget::Url("https://google.com/".into());
        let hits: Vec<(usize, Range<usize>)> = r
            .links
            .iter()
            .filter(|link| link.target == target)
            .map(|link| (link.row, link.columns.clone()))
            .collect();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].1.len(), "Google".width());
        assert_eq!(hits[1].1.len(), "https://google.com".width());
        let (row, columns) = &hits[0];
        let col = columns.start;
        chat.input(format!("\x1b[<16;{col};{}M", row + 1).as_bytes());
        assert_eq!(chat.link_click, Some((col, *row)));
        assert_eq!(r.link_at(col, *row), Some(&target));
        chat.link_click = None;
        chat.input(format!("\x1b[<0;{col};{}M", row + 1).as_bytes());
        assert_eq!(chat.link_click, Some((col, *row)));
        assert_eq!(r.link_at(col, *row), Some(&target));
        assert_eq!(r.link_at(columns.end, *row), None);
        assert_eq!(r.link_at(0, *row), None);
        let (row, columns) = &hits[1];
        assert_eq!(r.link_at(columns.start, *row), Some(&target));
    }

    #[test]
    fn bare_urls_in_replies_render_click_targets_across_wraps() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push((
            '●',
            "Atau dalam bentuk URL mentah: https://google.com".into(),
        ));
        r.render(&mut chat, (20, 20));
        let target = LinkTarget::Url("https://google.com/".into());
        let hits: Vec<(usize, Range<usize>)> = r
            .links
            .iter()
            .filter(|link| link.target == target)
            .map(|link| (link.row, link.columns.clone()))
            .collect();
        assert!(hits.len() >= 2);
        assert_eq!(
            hits.iter().map(|(_, columns)| columns.len()).sum::<usize>(),
            "https://google.com".width()
        );
        for (row, columns) in &hits {
            assert_eq!(r.link_at(columns.start, *row), Some(&target));
            assert_eq!(r.link_at(columns.end, *row), None);
        }
    }

    #[test]
    fn user_markdown_links_are_click_targets() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"see https://example.org/u\r");
        r.render(&mut chat, (60, 24));
        let target = LinkTarget::Url("https://example.org/u".into());
        let hit = r
            .links
            .iter()
            .find(|link| link.target == target)
            .expect("user message link");
        assert_eq!(r.link_at(hit.columns.start, hit.row), Some(&target));
    }

    #[test]
    fn link_hitboxes_follow_history_scroll_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "line\n".repeat(20)));
        chat.messages
            .push(('●', "[Docs](https://example.org/docs)".into()));
        r.render(&mut chat, (60, 24));
        let target = LinkTarget::Url("https://example.org/docs".into());
        let hit = r
            .links
            .iter()
            .find(|link| link.target == target)
            .expect("link target");
        let (row, col) = (hit.row, hit.columns.start);
        chat.scroll.push(Scroll::Lines(-1));
        r.render(&mut chat, (60, 24));
        assert_eq!(r.link_at(col, row + 1), Some(&target));
        chat.scroll.push(Scroll::Bottom);
        r.render(&mut chat, (24, 24));
        let hits: Vec<&LinkHit> = r
            .links
            .iter()
            .filter(|link| link.target == target)
            .collect();
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits.iter().map(|link| link.columns.len()).sum::<usize>(),
            "Docs".width() + "https://example.org/docs".width()
        );
        for hit in &hits {
            assert_eq!(r.link_at(hit.columns.start, hit.row), Some(&target));
        }
        let _ = (col, row);
    }

    #[test]
    fn page_keys_move_in_overflowing_composer_and_leave_history_alone() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"aa\nbb\ncc\ndd\nee\nff");
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[5;129~");
        assert_eq!(chat.cursor, 11);
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[57354u");
        assert_eq!(chat.cursor, 5);
        chat.input(b"\x1b[6~\x1b[57355u");
        assert_eq!(chat.cursor, chat.draft.len());
        assert!(chat.scroll.is_empty());
        chat.input(b"\x1b[5;5~\x1b[6;5~");
        assert_eq!(chat.scroll, [Scroll::Page(-1), Scroll::Page(1)]);
    }
    #[test]
    fn composer_grows_with_terminal_height_before_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(format!("\x1b[200~{}last\x1b[201~", "line\n".repeat(19)).as_bytes());
        for (rows, height) in [(43, 17), (60, 20), (24, 9)] {
            r.render(&mut chat, (191, rows));
            assert_eq!(chat.composer.area.len(), height);
            assert_eq!(r.hidden, (20 - height, 0));
        }
    }

    #[test]
    fn composer_hidden_counts_and_click_after_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        let size = (60, 16);
        assert!(r.render(&mut chat, size).contains("↑ 5 lines"));
        let row = chat.composer.area.start + 2;
        chat.input(format!("\x1b[<64;5;{row}M").as_bytes());
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("↑ 2 lines") && frame.contains("↓ 3 lines"));
        let col = TEXT_COL + chat.composer.inset + 1;
        chat.input(format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}mX").as_bytes());
        assert!(chat.draft.contains("fXour"), "{:?}", chat.draft);
        assert!(
            r.render(&mut chat, size)
                .ends_with(&format!("\x1b[{row};{}H\x1b[?25h", col + 1))
        );
        chat.input(b"\x1b[1;129A\x1b[1;129C\x1b[1;129B\x1b[1;129D");
        assert_eq!(chat.cursor, "one\ntwo\nthree\nfX".len());
        chat.input(b"\r");
        let frame = r.render(&mut chat, size);
        assert!(!frame.contains("lines"));
        assert_eq!(r.hidden, (0, 0));
    }
    #[test]
    fn composer_arrow_variants() {
        for left in [
            "\x1b[D",
            "\x1bOD",
            "\x1b[1;129D",
            "\x1b[1;129:2D",
            "\x1b[57350;129u",
        ] {
            let mut chat = Chat::default();
            chat.input(b"abcd");
            chat.input(left.as_bytes());
            assert_eq!(chat.cursor, 3, "{left:?}");
        }
    }

    #[test]
    fn composer_click_scrolled_text_and_type() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input("a\nb\nc\nd\ne\n界ab".as_bytes());
        r.render(&mut chat, (80, 24));
        let row = chat.composer.area.end;
        let col = TEXT_COL + chat.composer.inset + 2;
        chat.input(format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}mX").as_bytes());
        r.render(&mut chat, (80, 24));
        assert!(chat.draft.ends_with("界Xab"), "{}", chat.draft);
    }
    #[test]
    fn multiline_input_and_submission_preserve_indentation() {
        for key in [
            "\n",
            "\x1b[13;2u",
            "\x1b[27;2;13~",
            "\x1b[106;5u",
            "\x1b[27;5;106~",
        ] {
            let mut chat = Chat::default();
            chat.status = Some("test".into());
            let mut r = Renderer::default();
            for byte in format!("  hello{key}{key}  世界").bytes() {
                assert!(chat.input(&[byte]));
            }
            assert!(chat.messages.is_empty());
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            chat.input(b"\r");
            assert_eq!(
                chat.submission.as_ref().map(|p| p.text.as_str()),
                Some("  hello\n\n  世界")
            );
            assert_eq!(chat.messages.len(), 1);
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            assert_eq!(r.history.line(&chat, 2).1, "");
            assert_eq!(r.history.line(&chat, 3).1, "  世界");
            assert!(chat.draft.is_empty());
        }
    }

    #[test]
    fn composer_scroll_follows_edits_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12");
        let size = (80, 24);
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        chat.input(b"\x1b[<64;3;20M");
        assert!(!r.render(&mut chat, size).contains("\x1b[?25h"));
        assert_eq!(chat.composer.top, 0);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"x");
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        let area = chat.composer.area.clone();
        let bar = thumb(chat.composer.top, 12, area.len());
        let row = area.start + bar.start + 1;
        let first = area.start + 1;
        chat.input(format!("\x1b[<0;78;{row}M\x1b[<32;80;{first}M\x1b[<0;80;{first}m").as_bytes());
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 0);
        r.render(&mut chat, (80, 40));
        assert_eq!(chat.composer.max_top, 0);
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 9);
        chat.input(b"\x1b[A\x1b[A\x1b[A");
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 8);
    }

    #[test]
    fn composer_hints_hide_for_explicit_lines_and_soft_wraps() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let size = (70, 24);
        chat.input(b"One short line");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter send · Ctrl+J newline"));
        chat.input(b"\nSecond line");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Second line"));
        assert!(!frame.contains("Ctrl+J newline"));
        chat.input(b"\x03");
        chat.input("a".repeat(65).as_bytes());
        let frame = renderer.render(&mut chat, size);
        assert!(!frame.contains("Ctrl+J newline"));
        assert_eq!(chat.composer.area.len(), 2);
        assert!(
            renderer
                .render(&mut chat, (120, 24))
                .contains("Ctrl+J newline")
        );
        assert_eq!(chat.composer.area.len(), 1);
    }

    #[test]
    fn composer_hint_shows_the_position_in_the_prompt_history() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let size = (70, 24);
        chat.input(b"older\rnewer\r");
        assert!(
            renderer
                .render(&mut chat, size)
                .contains("Enter send · Ctrl+J newline")
        );
        chat.input(b"\x1b[A");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("↑↓ history 1/2"));
        assert!(frame.contains("newer"));
        assert!(!frame.contains("Enter send"));
        chat.input(b"\x1b[A");
        assert!(renderer.render(&mut chat, size).contains("↑↓ history 2/2"));
        // Leaving the history restores the ordinary composer hints.
        chat.input(b"\x1b[B\x1b[B");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter send · Ctrl+J newline"));
        assert!(!frame.contains("history"));
    }

    #[test]
    fn moves_by_display_columns_and_handles_soft_wraps() {
        let mut r = Renderer::default();
        let mut chat = Chat::default();
        r.render(&mut chat, (10, 14));
        chat.input("界z\n\nabc\x1b[A\x1b[A".as_bytes());
        assert_eq!(chat.cursor, "界z".len());
        chat.input(b"\x1b[B\x1b[B");
        assert_eq!(chat.cursor, chat.draft.len());
        chat.input(b"\rabcdefgh\x1b[A");
        assert_eq!(chat.cursor, 2);
        chat.input(b"\x1b[B");
        assert_eq!(chat.cursor, 8);
    }
    #[test]
    fn agent_replies_share_one_spacer_and_keep_wrapped_markdown_aligned() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "first".into()));
        r.render(&mut chat, (12, 20));
        chat.messages.push(('●', "**abcdefghij**".into()));
        let frame = r.render(&mut chat, (12, 20));
        assert!(frame.contains("\x1b[1;35mabcdefgh\x1b[0m"));
        assert!(frame.contains("\x1b[1;35mij\x1b[0m"));
        let lines = (0..r.viewport.total)
            .map(|row| r.history.line(&chat, row))
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                (' ', ""),
                ('●', "first"),
                (' ', ""),
                ('●', "abcdefgh"),
                (' ', "ij"),
                (' ', ""),
            ]
        );
        assert_eq!(chat.copy_text(1), "**abcdefghij**");
        r.render(&mut chat, (12, 6));
        assert_eq!(r.viewport.total, 3);
        assert_eq!(r.history.line(&chat, 1), ('●', "abcdefgh"));
        r.render(&mut chat, (80, 24));
        assert_eq!(r.viewport.total, 5);
        assert_eq!(r.history.line(&chat, 3), ('●', "abcdefghij"));
    }

    #[test]
    fn adjacent_user_messages_share_one_padding_row() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for (mark, text) in [
            ('›', "abc界"),
            ('›', "b\nc"),
            ('›', "d"),
            ('●', "ok"),
            ('›', "e"),
        ] {
            chat.messages.push((mark, text.into()));
            history.update(&chat, 10, true);
        }
        for width in [10, 4, 10] {
            history.update(&chat, width, true);
            let lines: Vec<_> = (0..history.indexed + history.extra.len())
                .map(|row| history.line(&chat, row))
                .collect();
            let mut expected = vec![(' ', "")];
            if width == 4 {
                expected.extend([('›', "abc"), (' ', "界")]);
            } else {
                expected.push(('›', "abc界"));
            }
            expected.extend([
                (' ', ""),
                ('›', "b"),
                (' ', "c"),
                (' ', ""),
                ('›', "d"),
                (' ', ""),
                (' ', ""),
                ('●', "ok"),
                (' ', ""),
                (' ', ""),
                ('›', "e"),
                (' ', ""),
            ]);
            assert_eq!(lines, expected);
        }
    }

    #[test]
    fn bubble_padding_wraps_once_and_leaves_original_message_intact() {
        let mut chat = Chat::default();
        chat.input("abcde界d\r".as_bytes());
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        let frame = r.render(&mut chat, (10, 12));
        assert_eq!(frame.matches(&format!("{SURFACE}\x1b[K")).count(), 4);
        assert_eq!(
            frame.matches(&format!("{COMPOSER_SURFACE}\x1b[K")).count(),
            1
        );
        assert!(frame.contains(&format!("\x1b[11;1H{BASE}\x1b[K{RESET}")));
        assert!(frame.contains(&format!("\x1b[K {ACCENT}›{SURFACE} abcde")));
        assert!(frame.contains(&format!("\x1b[K {ACCENT}›{COMPOSER_SURFACE} ")));
        assert_eq!(r.history.line(&chat, 0), (' ', ""));
        assert_eq!(r.history.line(&chat, 2), (' ', "界d"));
        assert_eq!(r.history.line(&chat, 3), (' ', ""));
        r.render(&mut chat, (80, 12));
        assert_eq!(r.viewport.total, 3);
        assert_eq!(chat.messages[0].1, "abcde界d");
    }
    #[test]
    fn composer_places_usage_below_the_input_and_resets_for_new_session() {
        let mut chat = Chat::default();
        chat.status = Some("Review Model".into());
        chat.context_window = Some(2_000);
        let mut renderer = Renderer::default();
        renderer.set_background([0; 3]);
        let size = (80, 24);
        let assert_empty = |frame: &str| {
            assert!(frame.contains(&format!("\x1b[19;1H{BASE}\x1b[K{RESET}")));
            for row in 20..=22 {
                assert!(frame.contains(&inset_field(row, size.0, COMPOSER_SURFACE)));
            }
            assert!(frame.contains(&format!("\x1b[3G {ACCENT}›")));
            assert!(frame.contains(&format!("\x1b[23;1H{BASE}\x1b[K{RESET}")));
            assert!(frame.contains(&format!("\x1b[24;1H{BASE}\x1b[K  {STRONG}Review Model")));
            assert!(frame.ends_with("\x1b[21;6H\x1b[?25h"));
            assert!(frame.contains("ctx —"));
            assert!(!frame.contains(['─', '░']));
            assert!(!frame.contains("tokens"));
        };
        assert_empty(renderer.render(&mut chat, size));

        chat.commit_usage(
            crate::usage::Usage {
                input: Some(500),
                output: Some(20),
                cached: Some(300),
                ..Default::default()
            },
            Default::default(),
        );
        let populated = renderer.render(&mut chat, size);
        assert!(populated.contains(&format!("\x1b[18;1H{BASE}\x1b[K{RESET}")));
        for row in 19..=21 {
            assert!(populated.contains(&inset_field(row, size.0, COMPOSER_SURFACE)));
        }
        assert!(populated.contains(&format!("\x1b[3G {ACCENT}›")));
        assert!(populated.contains(&format!("\x1b[22;1H{BASE}\x1b[K{RESET}")));
        assert!(populated.contains(&format!("\x1b[23;1H{BASE}\x1b[K  {STRONG}Review Model")));
        assert!(populated.contains(&format!(
            "\x1b[24;1H{BASE}\x1b[K  {ACCENT}↑ {VALUE}500{SECONDARY} · {COMMAND}↓ {VALUE}20{SECONDARY} · {STRONG}520{SECONDARY} tokens"
        )));
        assert!(
            populated.contains(&format!(
                "\x1b[58Gctx {ACCENT}██{SECONDARY}░░░░░░ {VALUE}25%{SECONDARY} / 2K"
            )),
            "{populated:?}"
        );
        assert!(populated.contains(&format!(
            "\x1b[59G{SECONDARY}cache {VALUE}60%{SECONDARY} · {SECONDARY}hit {VALUE}100%"
        )));
        assert!(populated.ends_with("\x1b[20;6H\x1b[?25h"));
        assert!(!populated.contains('─'));

        let narrow = crate::team::strip_ansi(renderer.render(&mut chat, (40, 12)));
        assert!(narrow.contains("Review Model"));
        assert!(narrow.contains("ctx 25%"));
        assert!(narrow.contains("520 tokens"));
        // The pane is too narrow for the window size without dropping a count.
        assert!(!narrow.contains("2K"), "{narrow}");
        assert!(!narrow.contains('░'));

        chat.input(b"/new\r");
        assert!(matches!(
            chat.session_action,
            Some(crate::chat::SessionAction::New)
        ));
        let dir = tempfile::tempdir().unwrap();
        let session =
            crate::storage::SessionDir::pending(dir.path(), chrono::Local::now().date_naive());
        chat.switch_chat(session).unwrap();
        chat.status = Some("Review Model".into());
        chat.context_window = Some(2_000);
        renderer.reset_session(true);
        assert_empty(renderer.render(&mut chat, size));
    }

    #[test]
    fn thinking_and_streaming_leave_a_native_gap_above_the_composer() {
        let mut chat = Chat::default();
        chat.status = Some("Review Model".into());
        chat.input(b"work\r");
        let mut renderer = Renderer::default();
        renderer.set_background([0; 3]);
        for (cols, rows) in [(80, 20), (40, 8)] {
            let frame = renderer.render(&mut chat, (cols, rows));
            let top_pad = usize::from(rows >= 12);
            let gap = rows - 3 - 2 * top_pad;
            let input = gap + top_pad + 1;
            assert!(crate::team::strip_ansi(frame).contains("Thinking"));
            assert!(frame.contains(&format!("\x1b[{gap};1H{BASE}\x1b[K{RESET}")));
            assert!(frame.contains(&inset_field(input, cols, COMPOSER_SURFACE)));
            if top_pad > 0 {
                assert!(frame.contains(&inset_field(gap + 1, cols, COMPOSER_SURFACE)));
                assert!(frame.contains(&inset_field(input + 1, cols, COMPOSER_SURFACE)));
            }
            assert_eq!(renderer.viewport.height, gap - 1);
        }
        chat.append_delta("Streaming reply…");
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("Streaming reply"));
        assert!(!frame.contains("Thinking"));
        assert!(frame.contains(&format!("\x1b[15;1H{BASE}\x1b[K{RESET}")));
        assert_eq!(renderer.viewport.height, 14);
    }

    #[test]
    fn background_hint_fits_narrow_chat_panes() {
        for (tmux, key) in [(false, "Ctrl+B"), (true, "Alt+B")] {
            for width in 7..=32 {
                let hint = background_hint(width, tmux);
                assert!(hint.contains(key) && hint.width() <= width);
            }
            assert_eq!(background_hint(7, tmux), key);
            assert_eq!(background_hint(20, tmux), format!("({key}) Background"));
            assert_eq!(
                background_hint(32, tmux),
                format!("({key}) Run in background")
            );
        }
    }

    #[test]
    fn foreground_hint_tracks_the_composer_not_the_activity() {
        use crate::team::ROOT_NAME;
        use std::time::{Duration, Instant};

        let mut chat = Chat::default();
        chat.status = Some("model".into());
        chat.input(b"work\r");
        chat.progress(crate::llm::Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "sleep 30".into(),
        });
        let mut renderer = Renderer::default();
        let size = (80, 20);
        let key = if std::env::var_os("TMUX").is_some() {
            "Alt+B"
        } else {
            "Ctrl+B"
        };
        assert!(!renderer.render(&mut chat, size).contains(key));
        let commands = chat.command_registry.clone();
        let worker = std::thread::spawn(move || {
            commands.run(
                ROOT_NAME,
                "sleep 30",
                Path::new("."),
                false,
                Some(5000),
                Default::default(),
            )
        });
        let start = Instant::now();
        while !chat.command_registry.foreground(ROOT_NAME) {
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(5));
        }

        // A foreground change must bypass the shimmer-only fast path.
        renderer.set_shimmer_tick(1);
        let gap = format!("\x1b[15;1H{BASE}\x1b[K{RESET}");
        let hint = format!("{gap}\x1b[4G{ACCENT}({key}) Run in background{RESET}");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains(&hint));
        assert_eq!(frame.matches(key).count(), 1);
        renderer.set_shimmer_tick(2);
        assert!(!renderer.render(&mut chat, size).contains(&gap));

        chat.input(b"draft\nsecond line");
        let tiny = renderer.render(&mut chat, (8, 3));
        assert!(tiny.contains(&format!("\x1b[2;1H{BASE}\x1b[K{RESET}\x1b[2G{ACCENT}{key}")));
        assert_eq!(renderer.viewport.height, 1);
        chat.input(b"\x03");
        chat.append_delta(&"streaming\n".repeat(30));
        let frame = renderer.render(&mut chat, size);
        assert!(!frame.contains("sleep 30"));
        assert!(frame.contains(&hint));
        assert!(chat.command_registry.background(ROOT_NAME));
        worker.join().unwrap().unwrap();
        chat.command_registry.shutdown();
        renderer.set_shimmer_tick(3);
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains(&gap) && !frame.contains(key));
    }

    #[test]
    fn context_meter_fits_without_shortening_the_model_or_effort() {
        let mut chat = Chat::default();
        chat.status = Some("(Provider) claude-sonnet-4-profile".into());
        chat.context_window = Some(200);
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(100),
                output: Some(4),
                ..Default::default()
            },
            Default::default(),
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 58, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("(Provider) claude-sonnet-4-profile  default"));
        assert!(plain.contains("ctx 50%"));
        assert!(!plain.contains(['█', '░']));
        // The window size costs room the model label needs more.
        assert!(!plain.contains("/ 200"), "{plain}");
        frame.clear();
        footer(&mut frame, &chat, 72, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("(Provider) claude-sonnet-4-profile  default"));
        assert!(plain.contains("ctx ████░░░░ 50% / 200"), "{plain}");
    }

    #[test]
    fn context_window_size_rides_with_the_context_reading() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) deepseek-v4.1-flash".into());
        chat.context_window = Some(200_000);
        let mut frame = String::new();
        footer(&mut frame, &chat, 80, 24);
        let plain = crate::team::strip_ansi(&frame);
        // The window is shown before the provider reports any input.
        assert!(plain.contains("ctx — / 200K"), "{plain}");

        chat.commit_usage(
            crate::usage::Usage {
                input: Some(82_800),
                output: Some(400),
                total: Some(83_200),
                ..Default::default()
            },
            Default::default(),
        );
        frame.clear();
        footer(&mut frame, &chat, 100, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("ctx ███░░░░░ 41.4% / 200K"), "{plain}");

        // A model without a configured window has nothing to show.
        chat.context_window = None;
        frame.clear();
        footer(&mut frame, &chat, 100, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(!plain.contains("ctx"), "{plain}");
    }

    #[test]
    fn context_window_size_joins_the_narrow_ctx_stat_when_it_fits() {
        let mut chat = Chat::default();
        chat.context_window = Some(2_000);
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(500),
                output: Some(20),
                ..Default::default()
            },
            Default::default(),
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 50, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("ctx 25% / 2K"), "{plain}");
        frame.clear();
        footer(&mut frame, &chat, 40, 24);
        let plain = crate::team::strip_ansi(&frame);
        // Dropping the count would cost more than the window size is worth.
        assert!(
            plain.contains("ctx 25%") && !plain.contains("/ 2K"),
            "{plain}"
        );
    }

    #[test]
    fn usage_drops_separators_before_dropping_counts_in_a_narrow_pane() {
        let mut chat = Chat::default();
        chat.context_window = Some(2_000);
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(500),
                output: Some(20),
                ..Default::default()
            },
            Default::default(),
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 36, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("↑ 500  ↓ 20  520 tokensctx 25%"), "{plain}");
        assert!(!plain.contains('·'));
    }

    #[test]
    fn composer_drops_provider_before_shortening_model_names() {
        let mut chat = Chat::default();
        chat.status = Some("(Long Provider Display Name) claude-sonnet-4-20260601".into());
        let mut frame = String::new();
        footer(&mut frame, &chat, 100, 20);
        assert!(frame.contains(&format!(
            "{SECONDARY}(Long Provider Display Name) {STRONG}claude-sonnet-4-20260601"
        )));
        frame.clear();
        footer(&mut frame, &chat, 40, 20);
        assert!(frame.contains(&format!(
            "{STRONG}claude-sonnet-4-20260601{SECONDARY}  default"
        )));
        assert!(!frame.contains("Provider"));
        frame.clear();
        footer(&mut frame, &chat, 22, 20);
        assert!(frame.contains(&format!("{STRONG}claude…01{SECONDARY}  default")));
        assert_eq!(model_label("(Example) 界界界…🧑‍💻suffix", 7), "界界…ix");
    }

    #[test]
    fn footer_compacts_token_counts_and_keeps_usage_on_the_left() {
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1000), "1K");
        assert_eq!(tokens(125400), "125.4K");
        assert_eq!(tokens(999999), "1M");
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) flash".into());
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(31),
                output: Some(32),
                total: Some(63),
                cached: Some(0),
            },
            Default::default(),
        );
        chat.workdir = "~/project".into();
        let mut frame = String::new();
        assert_eq!(footer(&mut frame, &chat, 180, 20), 2);
        assert!(frame.contains(&format!(
            "{SECONDARY}(Riksa) {STRONG}flash{SECONDARY}  default"
        )));
        assert!(frame.contains(&format!("{ACCENT}↑ {VALUE}31{SECONDARY} · {COMMAND}↓ {VALUE}32{SECONDARY} · {STRONG}63{SECONDARY} tokens")));
        assert!(!frame.contains('─'));
        assert!(!frame.contains("cache"));
    }

    #[test]
    fn context_percentage_saturates_without_altering_token_counts() {
        let mut chat = Chat::default();
        chat.context_window = Some(100);
        chat.update_usage(
            Default::default(),
            crate::usage::Estimate {
                input: Some(110),
                output: Some(2),
                elapsed: Default::default(),
            },
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 160, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("ctx —"), "{plain}");
        assert!(plain.contains("~112 tokens"), "{plain}");

        let mut chat = Chat::default();
        chat.context_window = Some(100);
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(120),
                output: Some(3),
                total: Some(123),
                cached: None,
            },
            Default::default(),
        );
        frame.clear();
        footer(&mut frame, &chat, 160, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains(" 100%"), "{plain}");
        assert!(plain.contains("123 tokens"), "{plain}");
    }

    #[test]
    fn streaming_keeps_reported_context_until_provider_updates_input() {
        use crate::usage::{Estimate, Usage};
        let mut chat = Chat::default();
        chat.context_window = Some(1000);
        chat.commit_usage(
            Usage {
                input: Some(550),
                output: Some(0),
                total: Some(550),
                cached: Some(440),
            },
            Estimate::default(),
        );
        chat.input(b"again\r");
        chat.append_delta("Next");
        chat.update_usage(
            Usage::default(),
            Estimate::fallback(Usage::default(), Some(899), 4, Default::default()),
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 180, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains(" 55%"), "{plain}");
        assert!(plain.contains("cache 80% · hit 100%"), "{plain}");
        let next = Usage {
            input: Some(560),
            ..Default::default()
        };
        chat.update_usage(next, Estimate::fallback(next, None, 50, Default::default()));
        frame.clear();
        footer(&mut frame, &chat, 180, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains(" 56%"), "{plain}");
        assert!(plain.contains("cache 80% · hit 100%"), "{plain}");
        chat.commit_usage(next, Estimate::default());
        assert_eq!(chat.totals.hit_rate(), Some(50.0));
    }

    #[test]
    fn live_footer_keeps_last_snapshot_until_new_data_arrives() {
        let mut chat = Chat::default();
        chat.status = Some("model".into());
        chat.context_window = Some(1000);
        chat.input(b"hi\r");
        chat.append_delta("Hi!");
        let estimate = crate::usage::Estimate {
            input: Some(2),
            output: Some(5),
            elapsed: std::time::Duration::from_millis(500),
        };
        chat.update_usage(Default::default(), estimate);

        let render =
            |chat: &mut Chat| crate::team::strip_ansi(Renderer::default().render(chat, (140, 20)));
        let live = render(&mut chat);
        assert!(live.contains("ctx —"));
        assert!(live.contains("↑ ~2 · ↓ ~5 · ~7 tokens") && live.contains("~10 tok/s"));
        chat.update_usage(
            crate::usage::Usage {
                input: Some(31),
                ..Default::default()
            },
            estimate,
        );
        let partial = render(&mut chat);
        assert!(partial.contains("↑ 31 · ↓ ~5 · ~36 tokens") && partial.contains("~10 tok/s"));
        chat.finish(Ok(crate::usage::Reply {
            estimate,
            text: "Hi!".into(),
            usage: crate::usage::Usage {
                input: Some(31),
                output: Some(4),
                total: Some(35),
                cached: None,
            },
            effort: None,
        }));
        let snapshot = render(&mut chat);
        for field in [" 3.1%", "↑ 31 · ↓ 4 · 35 tokens", "8 tok/s"] {
            assert!(snapshot.contains(field), "{snapshot}");
        }
        chat.input(b"again\r");
        let snapshot = render(&mut chat);
        for field in [" 3.1%", "↑ 31 · ↓ 4 · 35 tokens", "8 tok/s"] {
            assert!(snapshot.contains(field), "{snapshot}");
        }
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: crate::usage::Usage {
                input: Some(42),
                ..Default::default()
            },
            effort: None,
        }));
        let fresh = render(&mut chat);
        assert!(fresh.contains("↑ 73 · ↓ 4 · 77 tokens"), "{fresh}");
        assert!(
            fresh.contains(" 4.2%") && !fresh.contains("tok/s"),
            "{fresh}"
        );

        // A first turn reporting only input hides output, total tokens, and tok/s.
        let mut first_only = Chat::default();
        first_only.status = Some("model".into());
        first_only.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: crate::usage::Usage {
                input: Some(42),
                ..Default::default()
            },
            effort: None,
        }));
        let only = render(&mut first_only);
        assert!(only.contains("↑ 42"), "{only}");
        assert!(!only.contains("↓ ") && !only.contains("tokens") && !only.contains("tok/s"));
    }

    #[test]
    fn footer_preserves_zero_counts_and_keeps_compact_totals() {
        let mut chat = Chat::default();
        chat.status = Some("(Cloud) model".into());
        chat.workdir = "~/project".into();
        let mut frame = String::new();
        assert_eq!(footer(&mut frame, &chat, 80, 24), 1);
        assert!(
            !frame.contains("ctx ")
                && !frame.contains("cache ")
                && !frame.contains("↑ ")
                && !frame.contains("↓ ")
                && !frame.contains("token")
        );
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(100),
                output: Some(0),
                total: None,
                cached: Some(0),
            },
            Default::default(),
        );
        frame.clear();
        assert_eq!(footer(&mut frame, &chat, 100, 24), 2);
        assert!(frame.contains(&format!("{ACCENT}↑ {VALUE}100{SECONDARY} · {COMMAND}↓ {VALUE}0{SECONDARY} · {STRONG}100{SECONDARY} tokens")));
        assert!(!frame.contains("cache"));
        assert!(!frame.contains("total "));
        frame.clear();
        chat.context_window = Some(2000);
        assert_eq!(footer(&mut frame, &chat, 24, 24), 2);
        assert!(frame.contains("default"));
        let frame = crate::team::strip_ansi(&frame);
        assert!(frame.contains("100 tokens"));
        assert!(frame.contains("ctx 5%"));
        assert!(!frame.contains("cache"));
    }

    #[test]
    fn grabs_thumb_and_releases_outside_track() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        for _ in 0..8 {
            chat.input(b"line\r");
        }
        let size = (80, 17);
        r.render(&mut chat, size);
        let height = r.viewport.height;
        let max = r.viewport.total - height;
        assert!(max > 0);
        assert_eq!(r.viewport.top, max);
        let start = thumb(max, r.viewport.total, height).start;
        for col in [78, 80] {
            chat.input(format!("\x1b[<0;{col};{}M\x1b[<32;73;1M", start + 1).as_bytes());
            r.render(&mut chat, size);
            assert_eq!(r.viewport.top, max);
        }
        chat.input(format!("\x1b[<0;79;{}M\x1b[<32;73;1M", start + 1).as_bytes());
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(format!("\x1b[<0;73;1m\x1b[<32;80;{height}M").as_bytes());
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(format!("\x1b[<0;79;{height}M").as_bytes());
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, max);
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn history_scrollbar_keeps_the_user_surface_and_wrapping_intact() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_background([0; 3]);
        let content = "a".repeat(49);
        chat.input(format!("{content}\r").as_bytes());

        let frame = renderer.render(&mut chat, (60, 24));
        assert!(frame.contains(&content));
        assert!(!frame.contains(&format!("\x1b[59G{BASE}{}", bar_glyph(true))));
        assert_eq!(renderer.history.width, 49);

        for _ in 0..30 {
            chat.messages.push(('●', "More history".into()));
        }
        chat.scroll.push(Scroll::Top);
        let frame = renderer.render(&mut chat, (60, 24));
        assert!(frame.contains(&inset_field(2, 60, SURFACE)));
        assert!(frame.contains(&content));
        assert!(frame.contains(&format!("\x1b[59G{BASE}{}", bar_glyph(true))));
        assert!(frame.contains(&format!("\x1b[56G{SURFACE}{MUTED}⧉")));
        assert_eq!(renderer.history.width, 49);

        let frame = renderer.render(&mut chat, (27, 24));
        assert!(!frame.contains(&content));
        assert!(frame.contains(&format!("\x1b[27G{BASE}{}", bar_glyph(true))));
        let height = renderer.viewport.height;
        chat.input(format!("\x1b[<0;27;{height}M").as_bytes());
        renderer.render(&mut chat, (27, 24));
        assert_eq!(renderer.viewport.top, renderer.viewport.total - height);
    }

    #[test]
    fn footer_reports_last_usage_and_escapes_terminal_controls() {
        let mut chat = Chat::default();
        chat.status = Some("(Cloud) model".into());
        chat.status = Some("(Cloud) mo\x1b[2Jdel".into());
        chat.context_window = Some(2000);
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        chat.input(b"user\r");
        let frame = r.render(&mut chat, (100, 20));
        assert!(frame.matches(SURFACE).count() >= 2);
        assert!(!frame.contains("cache") && frame.contains("ctx —"));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "hello".into(),
            effort: Some("high".into()),
            usage: crate::usage::Usage {
                input: Some(400),
                output: Some(100),
                total: Some(500),
                cached: Some(80),
            },
        }));
        let frame = r.render(&mut chat, (100, 20));
        let frame = crate::team::strip_ansi(frame);
        for part in [
            " 20%",
            "↑ 400",
            "↓ 100",
            "500 tokens",
            "cache 20%",
            "high",
            "(Cloud) model",
        ] {
            assert!(frame.contains(part), "{part}");
        }
        assert!(!frame.contains("\x1b[2J"));
    }

    #[test]
    fn footer_accumulates_multi_turn_totals_and_keeps_per_request_metrics() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.context_window = Some(200_000);
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: None,
                elapsed: std::time::Duration::from_secs(2),
            },
            text: "one".into(),
            usage: crate::usage::Usage {
                input: Some(52_000),
                output: Some(1_000),
                total: Some(53_000),
                cached: Some(26_000),
            },
            effort: None,
        }));
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: None,
                elapsed: std::time::Duration::from_secs(2),
            },
            text: "two".into(),
            usage: crate::usage::Usage {
                input: Some(52_000),
                output: Some(1_400),
                total: Some(53_400),
                cached: Some(5_200),
            },
            effort: None,
        }));
        let mut frame = String::new();
        footer(&mut frame, &chat, 180, 24);
        let plain = crate::team::strip_ansi(&frame);
        for field in [
            " 26%",
            "↑ 104K · ↓ 2.4K · 106.4K tokens",
            "700 tok/s · cache 30% · hit 100%",
        ] {
            assert!(plain.contains(field), "{plain}");
        }
    }

    #[test]
    fn footer_repaints_when_only_cumulative_cache_changes_and_formats_weighted_rate() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(2_200_000),
                output: Some(100),
                total: Some(2_200_100),
                cached: Some(2_090_000),
            },
            Default::default(),
        );
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(71_800),
                output: Some(20),
                total: Some(71_820),
                cached: Some(3_800),
            },
            Default::default(),
        );
        let mut renderer = Renderer::default();
        let plain = |frame: &str| crate::team::strip_ansi(frame);
        let first = plain(renderer.render(&mut chat, (180, 24)));
        assert!(first.contains("cache 92.2%"), "{first}");

        // Identical state does not repaint the footer.
        let unchanged = plain(renderer.render(&mut chat, (180, 24)));
        assert!(!unchanged.contains("cache "), "{unchanged}");

        // Changing only totals.cached triggers a footer repaint without changing usage or ↑/↓.
        chat.totals.cached = Some(2_271_800 / 2);
        let updated = plain(renderer.render(&mut chat, (180, 24)));
        assert!(updated.contains("cache 50%"), "{updated}");

        // Changing only totals.actual_input triggers a footer repaint too.
        chat.totals.actual_input = Some(2_271_800 * 2);
        let diluted = plain(renderer.render(&mut chat, (180, 24)));
        assert!(diluted.contains("cache 25%"), "{diluted}");

        // Resetting only cache counters repaints the footer and hides cache while keeping ↑/↓.
        chat.reset_cache();
        assert_eq!(chat.usage.cached, Some(3_800));
        let cleared = plain(renderer.render(&mut chat, (180, 24)));
        assert!(cleared.contains("↑ 2.3M · ↓ 120"), "{cleared}");
        assert!(!cleared.contains("cache "), "{cleared}");
    }

    #[test]
    fn footer_marks_only_estimated_cumulative_fields_and_repaints_on_totals_change() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.context_window = Some(100_000);
        let same_usage = crate::usage::Usage {
            input: Some(1_000),
            output: Some(200),
            total: Some(1_200),
            cached: None,
        };
        let mut renderer = Renderer::default();
        chat.commit_usage(same_usage, Default::default());
        let first = crate::team::strip_ansi(renderer.render(&mut chat, (160, 24)));
        assert!(first.contains("↑ 1K · ↓ 200 · 1.2K tokens"), "{first}");

        // Identical per-request usage on the next request must still repaint the footer.
        chat.commit_usage(same_usage, Default::default());
        let second = crate::team::strip_ansi(renderer.render(&mut chat, (160, 24)));
        assert!(second.contains("↑ 2K · ↓ 400 · 2.4K tokens"), "{second}");

        // Missing provider output marks ↓ and tokens with ~ while leaving ↑ exact.
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: Some(100),
                elapsed: std::time::Duration::from_secs(1),
            },
            text: "est".into(),
            usage: crate::usage::Usage {
                input: Some(500),
                output: None,
                total: None,
                cached: None,
            },
            effort: None,
        }));
        let third = crate::team::strip_ansi(renderer.render(&mut chat, (160, 24)));
        assert!(third.contains("↑ 2.5K · ↓ ~500 · ~3K tokens"), "{third}");
    }
    #[test]
    fn sparse_offsets_across_messages() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for msg in ["abc", "12345", "x", "y\n", "z"] {
            chat.messages.push(('›', msg.into()));
            history.update(&chat, 4, false);
        }
        assert_eq!(history.extra, [(1, 4), (3, 2)]);
        let expected = ["abc", "1234", "5", "x", "y", "", "z"];
        for (i, text) in expected.into_iter().enumerate() {
            assert_eq!(history.line(&chat, i).1, text);
        }
        history.top = Some(5);
        history.update(&chat, 10, false);
        assert_eq!(history.top, Some(4));
        assert_eq!(history.line(&chat, 5).1, "z");
    }

    #[test]
    fn wraps_by_cells_and_preserves_empty_lines() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "abc界d\n\n12345".into()));
        let mut history = History::default();
        history.update(&chat, 4, false);
        let lines: Vec<_> = (0..history.indexed + history.extra.len())
            .map(|i| history.line(&chat, i))
            .collect();
        assert_eq!(
            lines,
            [
                ('●', "abc"),
                (' ', "界d"),
                (' ', ""),
                (' ', "1234"),
                (' ', "5")
            ]
        );
    }

    #[test]
    fn cursor_wraps_and_moves_back() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.input(b"abcd");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[6;4H\x1b[?25h")
        );
        chat.input(b"\x1b[D");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[5;7H\x1b[?25h")
        );
    }

    #[test]
    fn scroll_with_keyboard_and_split_mouse_events() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\r2\r3\r4\r5\r6\r7\r8\r9\rdraft");
        let size = (30, 6);
        assert!(r.render(&mut chat, size).contains('┃'));
        assert_eq!(r.viewport.top, 4);
        chat.input(b"\x1b[<64;1");
        chat.input(b"2;3M");
        assert!(r.render(&mut chat, size).contains("\x1b[3T"));
        assert_eq!(r.viewport.top, 1);
        chat.input(b"\x1b[5~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[6~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 4);
        chat.input(b"\x1b[<65;12;3M");
        r.render(&mut chat, size);
        assert_eq!(r.history.top, None);
        assert_eq!(chat.draft, "draft");
    }

    #[test]
    fn anchors_on_reflow_and_reply_then_follows_on_submit() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"abcdefghi\rsecond\rthird\rlast\r\x1b[1;5H\x1b[B");
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "another".into(),
            usage: Default::default(),
            effort: None,
        }));
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        r.render(&mut chat, (10, 5));
        assert_eq!(r.viewport.top, 0);
        chat.input(b"new\r");
        r.render(&mut chat, (10, 5));
        assert_eq!(r.history.top, None);
    }

    #[test]
    fn rollback_rewraps_a_previously_rendered_checkpoint_notice() {
        use crate::llm::Progress;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        chat.progress(Progress::Compacted {
            before: 100_000,
            after: 5_605,
            post_turn: false,
            manual: false,
        });
        assert!(
            renderer
                .render(&mut chat, (80, 24))
                .contains("compacted automatically")
        );
        chat.progress(Progress::CompactionRolledBack);
        chat.finish(Err(anyhow::anyhow!("Request failed")));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("Context compaction rolled back"));
        assert!(!frame.contains("compacted automatically"));
    }

    #[test]
    fn retry_replaces_partial_stream_and_shows_last_error() {
        use crate::llm::Progress::Retrying;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        chat.append_delta("stale");
        renderer.render(&mut chat, (80, 24));
        chat.progress(Retrying("Retry 1/2 · busy\x1b[2J".into()));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("Retry 1/2") && !frame.contains("stale"));
        assert!(!frame.contains("busy\x1b"));
        chat.progress(Retrying("Retry 2/2".into()));
        assert!(renderer.render(&mut chat, (80, 24)).contains("Retry 2/2"));
        chat.append_delta("fresh");
        assert!(renderer.render(&mut chat, (38, 12)).contains("fresh"));
        chat.finish(Err(anyhow::anyhow!(
            "Request failed after 2 retries: overloaded"
        )));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("overloaded") && !frame.contains("Retry 2/2"));
        assert_eq!(chat.messages[1].1, "fresh");
    }

    #[test]
    fn tool_progress_survives_streaming_resize_and_copy() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        chat.append_delta("Checking");
        renderer.render(&mut chat, (80, 24));
        chat.progress(Commentary("Checking files".into()));
        chat.progress(Started {
            edit_ops: None,
            name: "read".into(),
            target: "src/main.rs".into(),
        });
        let frame = renderer.render(&mut chat, (80, 24));
        let plain = crate::team::strip_ansi(frame);
        assert!(plain.contains("Reading") && !plain.contains("Thinking"));
        assert_eq!(frame.matches("Checking files").count(), 1);
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        assert!(crate::team::strip_ansi(renderer.render(&mut chat, (80, 24))).contains("Thinking"));
        chat.progress(Started {
            edit_ops: None,
            name: "exec".into(),
            target: "git status\x1b[2J\nprivate".into(),
        });
        let frame = renderer.render(&mut chat, (80, 24));
        let plain = crate::team::strip_ansi(frame);
        assert!(plain.contains("Running") && frame.contains("git status"));
        assert!(!frame.contains("private") && !frame.contains("\x1b[2J"));
        chat.progress(Finished {
            error: Some("Command failed (exit code 7)".into()),
            name: None,
            target: None,
        });
        chat.append_delta("**Do");
        renderer.render(&mut chat, (12, 8));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "**Done**".into(),
            usage: Default::default(),
            effort: None,
        }));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(
            crate::team::strip_ansi(frame)
                .contains("1 read · 1 command ▸ · 1 failed · src/main.rs")
        );
        assert!(frame.contains("Command failed (exit code 7)"));
        assert_eq!(frame.matches("Done").count(), 1);
        assert_eq!(chat.copy_text(3), "**Done**");
        chat.copy_latest = true;
        assert_eq!(renderer.copy_target(&mut chat), Some(3));
        assert_eq!(chat.activities.len(), 1);
        assert_eq!(chat.messages.len(), 4);
    }

    #[test]
    fn replies_wrap_at_spaces_and_keep_grapheme_boundaries() {
        let text = "Checking the wider layout\n界界界界界界界";
        let mut offsets = vec![];
        wrap_message('●', text, 14, |offset| offsets.push(offset));
        offsets.push(text.len());
        let rows: Vec<_> = offsets
            .windows(2)
            .map(|pair| text[pair[0]..pair[1]].trim_end())
            .collect();
        assert_eq!(rows, ["Checking the", "wider layout", "界界界界界界界"]);
        assert_eq!(prefix("a🧑‍💻b", 2), "a");
    }

    #[test]
    fn waiting_hints_follow_turn_state_even_without_usage_updates() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        let size = (70, 20);
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter send · Ctrl+J newline"));
        assert!(!frame.contains("Esc stop"));
        chat.input(b"hello\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter steer · Esc stop · Ctrl+J newline"));
        assert!(!frame.contains("Alt+↑ cancel"));

        chat.input(b"first steer\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Pending steer"));
        assert!(frame.contains("Alt+↑ cancel"));
        assert!(frame.contains("first steer"));
        let narrow = renderer.render(&mut chat, (50, 20));
        assert!(narrow.contains("Enter steer · Esc stop"));

        chat.input(b"second\nline\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("2 pending steers (sent together)"));
        assert!(frame.contains("second ↵ line"));

        chat.input(b"\x1b[1;3A");
        assert_eq!(chat.draft, "second\nline");
        chat.input(b"\x03\x1b[1;3A\x03");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter steer · Esc stop"));
        assert!(!frame.contains("Alt+↑ cancel"));

        chat.finish(Err(anyhow::anyhow!("Stopped")));
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("default") && !frame.contains("Esc stop"));
    }

    #[test]
    fn pending_steer_strip_handles_overflow_unicode_menus_and_small_terminals() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"hello\r");
        for i in 1..=6 {
            chat.input(format!("steer {i} 界\r").as_bytes());
        }
        let mut renderer = Renderer::default();
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("6 pending steers"));
        assert!(frame.contains("+3 earlier"));
        assert!(frame.contains("steer 6 界"));

        for size in [(8, 3), (12, 5), (20, 6), (40, 12), (80, 20)] {
            let _ = renderer.render(&mut chat, size);
        }
        chat.input(b"/");
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("Commands"));
    }

    #[test]
    fn streaming_updates_one_message_through_wrap_resize_and_final_markdown() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        chat.input(b"hello\r");
        renderer.render(&mut chat, (60, 20));
        chat.append_delta("**Hel");
        assert!(renderer.render(&mut chat, (60, 20)).contains("Hel"));
        chat.input(b"next");
        assert_eq!(chat.draft, "next");
        chat.append_delta("lo** 🌎");
        let frame = renderer.render(&mut chat, (60, 20));
        assert!(frame.contains("\x1b[1;35mHello"));
        assert!(frame.contains("🌎"));
        chat.append_delta("\nmore text that wraps");
        renderer.render(&mut chat, (10, 8));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "**Hello** 🌎\nmore text that wraps".into(),
            usage: Default::default(),
            effort: None,
        }));
        let frame = renderer.render(&mut chat, (60, 20));
        assert_eq!(frame.matches("Hello").count(), 1);
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.copy_text(1), "**Hello** 🌎\nmore text that wraps");
        assert!(!chat.waiting);
        assert_eq!(chat.draft, "next");
    }

    #[test]
    fn interrupted_stream_preserves_safe_partial_text_and_allows_a_new_prompt() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"hello\r");
        chat.append_delta("partial\x1b[2J");
        chat.finish(Err(anyhow::anyhow!("Disconnected")));
        assert_eq!(chat.messages[1].1, "partial[2J");
        assert_eq!(chat.messages[2].0, '!');
        chat.input(b"retry\r");
        assert!(chat.waiting);
        assert_eq!(chat.submission.unwrap().text, "retry");
    }

    #[test]
    fn typing_skips_history_and_one_line_reply_replaces_wait_marker() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut r = Renderer::default();
        chat.input(b"hello\r");
        assert!(r.render(&mut chat, (30, 6)).contains('…'));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "reply".into(),
            usage: Default::default(),
            effort: None,
        }));
        assert!(r.render(&mut chat, (30, 6)).contains("reply"));
        chat.input(b"x");
        let frame = r.render(&mut chat, (30, 6));
        assert!(!frame.contains("reply") && !frame.contains("\x1b[2J"));
    }

    #[test]
    fn bar_tracks_edges_and_hides_when_content_fits() {
        assert!(thumb(0, 4, 4).is_empty());
        assert_eq!(thumb(0, 8, 4), 0..2);
        assert_eq!(thumb(4, 8, 4), 2..4);
        assert_eq!(thumb(999, 1000, 1), 0..1);
    }

    fn provider(name: &str) -> crate::config::Provider {
        crate::config::Provider {
            name: Some(name.to_owned()),
            api: crate::llm::Api::ChatCompletions,
            base_url: "https://example.com/v1".to_owned(),
            api_key: None,
            api_key_env: None,
            models: vec![],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn footer_repaints_local_after_a_runtime_drop_to_local_mode() {
        // A live session names the model in the footer.
        let mut chat = history_chat();
        chat.status = Some("openai/gpt-4.1".to_owned());
        let mut renderer = Renderer::default();
        let size = (80, 24);
        let first = renderer.render(&mut chat, size).to_owned();
        assert!(first.contains("gpt-4.1"), "{first:?}");

        // Deleting the last model/provider drops the session: `main` clears the
        // status. The footer cache must notice and repaint `local` on the very
        // next frame (same size, same usage, same effort).
        chat.status = None;
        let second = renderer.render(&mut chat, size).to_owned();
        assert!(
            second.contains("local"),
            "the footer must fall back to local: {second:?}"
        );
        assert!(
            !second.contains("gpt-4.1"),
            "the stale model must be gone: {second:?}"
        );

        // A new model repaints just as eagerly.
        chat.status = Some("(Acme) m2".to_owned());
        let third = renderer.render(&mut chat, size).to_owned();
        assert!(
            third.contains(&format!("{SECONDARY}(Acme) {STRONG}m2")),
            "{third:?}"
        );
        assert!(!third.contains("local"), "{third:?}");
    }

    fn history_chat() -> Chat {
        let mut chat = Chat::default();
        chat.messages.push(('›', "why is the sky blue?".into()));
        chat.messages
            .push(('●', "Rayleigh scattering explains it. ".repeat(6)));
        chat.messages.push(('›', "and at sunset?".into()));
        chat.messages
            .push(('●', "Longer optical paths scatter blue away. ".repeat(6)));
        chat
    }

    fn open_wizard(chat: &mut Chat) {
        chat.input(b"/provider\r");
        assert!(chat.composer_panel.is_some());
    }

    /// Byte prefix of `frame` before the composer's first row write.
    fn above_composer(frame: &str, divider: usize) -> &str {
        let marker = format!("\x1b[{};1H", divider + 1);
        let cut = frame.find(&marker).unwrap_or(frame.len());
        &frame[..cut]
    }

    #[test]
    fn wizard_replaces_only_the_composer_region() {
        let mut chat = history_chat();
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let size = (48, 40);
        let frame = r.render(&mut chat, size).to_owned();
        let area = chat.composer.area.clone();
        assert!(
            !frame.contains("Type a message…"),
            "no composer placeholder"
        );
        assert!(
            !frame.contains("\x1b[?25h"),
            "the caret stays hidden while the wizard is open"
        );
        assert!(frame.contains("Add provider"), "root menu label");
        assert!(frame.contains("↑↓ select"), "root hints");
        assert!(!frame.contains("lines"), "no hidden-line draft markers");
        assert_eq!(area.len(), 5, "root menu height follows the content");

        // Same history rendered without the wizard: everything above the
        // composer must be byte identical.
        let mut control = history_chat();
        // Five draft rows keep the composer at the wizard's height.
        control.input(b"1\n2\n3\n4\n5");
        let mut cr = Renderer::default();
        let cframe = cr.render(&mut control, size).to_owned();
        assert_eq!(control.composer.area, area, "same composer region");
        assert_eq!(
            above_composer(&frame, area.start - 1),
            above_composer(&cframe, area.start - 1),
            "chat history above the composer is untouched"
        );
    }

    #[test]
    fn wizard_height_is_capped_and_keeps_the_footer_consistent() {
        for rows in [9usize, 17, 40] {
            let mut chat = history_chat();
            for (index, name) in ["OpenAI", "OpenRouter", "Local"].iter().enumerate() {
                chat.config
                    .providers
                    .insert(format!("provider-{index}"), provider(name));
            }
            open_wizard(&mut chat);
            let mut r = Renderer::default();
            let frame = r.render(&mut chat, (60, rows)).to_owned();
            let area = chat.composer.area.clone();
            let cap = (rows * 6 / 10).max(1);
            assert!(!area.is_empty(), "rows {rows}: composer is never empty");
            assert!(
                area.len() <= cap,
                "rows {rows}: 60% cap, {} > {cap}",
                area.len()
            );
            assert_eq!(
                area.end + r.footer_lines + 1 + usize::from(rows >= 12),
                rows
            );
            assert!(frame.find("local").unwrap() < frame.find("Add provider").unwrap());
            assert!(
                area.start > 1 + chat.composer.padding,
                "rows {rows}: history keeps a row above the divider"
            );
            assert!(chat.composer.top <= chat.composer.max_top);
            assert!(!frame.contains("\x1b[?25h"), "rows {rows}: caret hidden");
            assert!(frame.contains("Add provider"), "rows {rows}: root visible");
        }
        // A tall menu is clamped at 60% of a short terminal.
        let mut chat = history_chat();
        for (index, name) in ["A", "B", "C"].iter().enumerate() {
            chat.config
                .providers
                .insert(format!("p{index}"), provider(name));
        }
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (40, 10)).to_owned();
        assert!(frame.contains("\x1b[22;33m"));
        assert_eq!(chat.composer.area.len(), 6, "clamped to 6/10 of 10 rows");
        assert!(
            frame.contains("\x1b[40G\x1b[39;2m┃"),
            "overflowing wizard content still draws the composer scrollbar"
        );
    }

    #[test]
    fn wizard_scrolls_tall_pages_on_short_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = history_chat();
        chat.config_path = dir.path().join("config.toml");
        chat.input(b"/provider\r");
        // Add flow to the review page with one manually added model.
        for bytes in [
            &b"\r"[..],
            b"\r",
            b"OpenRouter\r",
            b"https://openrouter.ai/api/v1\r",
            b"\r",
            b"sk-test-123\r",
            b"\x1b[B",
            b"\r",
            b"gpt-4.1\r",
            b"\r",
        ] {
            chat.input(bytes);
        }
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (60, 10)).to_owned();
        assert_eq!(chat.composer.area.len(), 6, "clamped to rows*3/5");
        assert!(frame.contains("› Save provider"), "selected row visible");
        let sb_before = chat.composer_panel.as_ref().unwrap().scrollbar(60, 6);
        assert_eq!((sb_before.start_row, sb_before.visible), (0, 6));
        let start_before = sb_before.top;
        chat.input(b"\x1b[B\x1b[B");
        let frame = r.render(&mut chat, (60, 10)).to_owned();
        assert!(
            frame.contains("› Discard"),
            "scrolling follows the selection: {frame:?}"
        );
        let start_after = chat.composer_panel.as_ref().unwrap().scrollbar(60, 6).top;
        assert!(
            start_after > start_before,
            "window scroll offset advances with selection ({start_before} -> {start_after})"
        );

        // On a tall terminal the whole review page is rendered again.
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        for needle in ["Save provider", "Edit configuration", "Discard"] {
            assert!(frame.contains(needle), "missing {needle}: {frame:?}");
        }
    }

    #[test]
    fn wizard_click_rows_offset_by_divider_and_clamp_to_available_height() {
        let mut chat = history_chat();
        for (index, name) in ["OpenAI", "OpenRouter", "Local"].iter().enumerate() {
            chat.config
                .providers
                .insert(format!("provider-{index}"), provider(name));
        }
        // Composer statistics and padding reserve rows above the panel.
        chat.workdir = "/very/long/project/path/that/wraps".into();
        chat.status = Some("(OpenRouter) long-model-name".into());
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (28, 12)).to_owned();
        let area = chat.composer.area.clone();
        let expected_available =
            12usize.saturating_sub(r.footer_lines + 2 * chat.composer.padding + 1);
        assert!(area.len() <= expected_available);
        assert!(frame.contains("Add provider"), "frame: {frame:?}");

        // On a taller screen the full root renders starting at `divider + 1`.
        let _ = r.render(&mut chat, (60, 24));
        let divider = chat.composer.area.start;
        assert!(divider > 5, "composer sits near the bottom: {divider}");
        // Click in chat history above the panel: ignored.
        chat.input(format!("\x1b[<0;3;{divider}M").as_bytes());
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Add provider"));
        // Click on the third item (title=+1, blank=+2, add=+3, manage=+4, delete=+5).
        let delete_row = divider + 5;
        chat.input(format!("\x1b[<0;3;{delete_row}M").as_bytes());
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Delete provider"), "frame: {frame:?}");
        // Click below the panel in its padding: ignored.
        chat.input(b"\x1b[<0;3;24M");
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Delete provider"));
    }

    #[test]
    fn config_panel_renders_responsively_and_handles_clicks_via_renderer() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = history_chat();
        chat.config_path = dir.path().join("config.toml");
        chat.workdir = "/very/long/project/path/that/wraps".into();
        chat.status = Some("(OpenRouter) long-model-name".into());
        chat.input(b"/config\r");
        assert!(chat.composer_panel.is_some());

        let mut r = Renderer::default();
        for (cols, rows) in [(120, 36), (80, 24), (50, 16), (32, 12), (28, 12), (8, 3)] {
            let _ = r.render(&mut chat, (cols, rows));
            let area = chat.composer.area.clone();
            let cap = (rows * 6 / 10).max(1);
            let available = rows.saturating_sub(r.footer_lines + 2 * chat.composer.padding + 1);
            assert!(
                area.len() <= cap.min(available).max(1),
                "{cols}x{rows}: area={} > cap={cap} avail={available}",
                area.len()
            );
        }

        // At 120x48 (no scroll), click section heading (ignored) and a setting row.
        let frame = r.render(&mut chat, (120, 48)).to_owned();
        assert!(frame.contains("why is the sky blue?"));
        let divider = chat.composer.area.start;
        // Row +1 = header, +2 = top gap, +3 = "Compaction" heading, +4 = row 0,
        // +5 = row 1 ("Auto-compact scope").
        chat.input(format!("\x1b[<0;5;{}M", divider + 3).as_bytes());
        assert!(
            r.render(&mut chat, (120, 48))
                .contains("› Compaction threshold")
        );
        chat.input(format!("\x1b[<0;5;{}M", divider + 5).as_bytes());
        assert!(
            r.render(&mut chat, (120, 48))
                .contains("› Auto-compact scope")
        );
        // Click above panel and in footer: ignored.
        chat.input(format!("\x1b[<0;5;{divider}M\x1b[<0;5;44M").as_bytes());
        assert!(
            r.render(&mut chat, (120, 44))
                .contains("› Auto-compact scope")
        );

        // Narrow stacked 32x12: verify clicking row 0's value line from row 1 moves back to 1/9.
        chat.status = Some("m".into());
        chat.workdir.clear();
        let _ = r.render(&mut chat, (32, 16));
        assert!(r.render(&mut chat, (32, 16)).contains("2/11"));
        let narrow_div = chat.composer.area.start;
        // Header (+1), "Compaction" (+2), row 0 label (+3), row 0 value (+4).
        chat.input(format!("\x1b[<0;4;{}M", narrow_div + 4).as_bytes());
        assert!(r.render(&mut chat, (32, 16)).contains("1/11"));
    }

    #[test]
    fn config_panel_scrollbar_stays_strictly_beside_body_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.config_path = dir.path().join("config.toml");
        chat.input(b"/config\r");
        let mut r = Renderer::default();
        let (cols, rows) = (80, 24);
        let width = cols - 4;

        let panel_row_has_bar = |frame: &str, divider: usize, row: usize| -> bool {
            let marker = format!("\x1b[{};1H", divider + 1 + row);
            let start = frame.find(&marker).expect("missing rendered panel row");
            let rest = &frame[start + marker.len()..];
            let next_row = format!("\x1b[{};1H", divider + 2 + row);
            let end = rest.find(&next_row).unwrap_or(rest.len());
            let slice = &rest[..end];
            let thumb_seq = format!("\x1b[{cols}G{MUTED}┃");
            let track_seq = format!("\x1b[{cols}G{MUTED}│");
            slice.contains(&thumb_seq) || slice.contains(&track_seq)
        };

        // Unfiltered 80x24: 13 body lines fit into 9 visible body rows (header at 0,
        // divider/desc/note/hints at 10..14).
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert_eq!(sb.start_row, 1);
        assert!(sb.total > sb.visible);
        assert!(
            !panel_row_has_bar(&frame, divider, 0),
            "header row must not have scrollbar"
        );
        for row in 0..height {
            let expected = row >= sb.start_row && row < sb.start_row + sb.visible;
            assert_eq!(
                panel_row_has_bar(&frame, divider, row),
                expected,
                "unfiltered row {row} (sb={sb:?})"
            );
        }

        // Entering search adds the sticky search row at index 1; scrollbar shifts to row 2.
        chat.input(b"/");
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert_eq!(sb.start_row, 2);
        assert!(sb.total > sb.visible);
        for row in 0..height {
            let expected = row >= sb.start_row && row < sb.start_row + sb.visible;
            assert_eq!(
                panel_row_has_bar(&frame, divider, row),
                expected,
                "search row {row} (sb={sb:?})"
            );
        }

        // Filtering to one match hides the scrollbar completely.
        chat.input(b"rto");
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert!(sb.total <= sb.visible);
        for row in 0..height {
            assert!(
                !panel_row_has_bar(&frame, divider, row),
                "row {row} should have no scrollbar"
            );
        }
    }

    #[test]
    fn user_bubble_keeps_a_base_row_between_activity_blocks() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_background([40, 44, 52]);
        for target in ["first", "second", "third"] {
            chat.progress(Started {
                edit_ops: None,
                name: "exec".into(),
                target: target.into(),
            });
            chat.progress(Finished {
                error: None,
                name: None,
                target: None,
            });
            renderer.render(&mut chat, (80, 24));
            if target == "second" {
                chat.messages.push(('›', "adjust".into()));
                renderer.render(&mut chat, (80, 24));
            }
        }
        for size in [(80, 24), (40, 6), (40, 24)] {
            let frame = renderer.render(&mut chat, size);
            if size == (40, 24) {
                assert_eq!(frame.matches("2 commands").count(), 1);
                assert_eq!(frame.matches("third").count(), 1);
            }
            let history = &renderer.history;
            let marks: String = (0..renderer.viewport.total)
                .map(|row| history.line(&chat, row).0)
                .collect();
            if size.1 == 6 {
                assert_eq!(marks, "◆›◆");
            } else {
                assert_eq!(marks, " ◆  ›  ◆ ");
                assert_eq!(history.start(2), (0, usize::MAX));
                assert_eq!(history.start(6), (2, 0));
            }
        }
    }

    #[test]
    fn bubble_after_activity_shares_its_trailing_blank_row() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        chat.input(b"check\r");
        renderer.render(&mut chat, (80, 24));
        // Commentary -> single-action activity -> commentary, twice, then
        // a final reply. Each transition gets exactly one blank row.
        for (commentary, command) in [("First", "git log"), ("Second", "git diff")] {
            chat.progress(Commentary(commentary.into()));
            renderer.render(&mut chat, (80, 24));
            chat.progress(Started {
                edit_ops: None,
                name: "exec".into(),
                target: command.into(),
            });
            renderer.render(&mut chat, (80, 24));
            chat.progress(Finished {
                error: None,
                name: None,
                target: None,
            });
            renderer.render(&mut chat, (80, 24));
        }
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: Default::default(),
            effort: None,
        }));
        renderer.render(&mut chat, (80, 24));
        let lines: Vec<_> = (0..renderer.history.indexed + renderer.history.extra.len())
            .map(|row| renderer.history.line(&chat, row))
            .collect();
        assert_eq!(
            lines,
            [
                (' ', ""),
                ('›', "check"),
                (' ', ""),
                (' ', ""),
                ('●', "First"),
                (' ', ""),
                ('◆', ""),
                (' ', ""),
                ('●', "Second"),
                (' ', ""),
                ('◆', ""),
                (' ', ""),
                ('●', "Done"),
                (' ', ""),
            ]
        );
    }

    #[test]
    fn repeated_streaming_deltas_after_activity_match_fresh_history() {
        use crate::llm::Progress::*;
        let size = (24, 12);
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, size);
        chat.progress(Started {
            edit_ops: None,
            name: "exec".into(),
            target: "first command".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        chat.progress(Started {
            edit_ops: None,
            name: "read".into(),
            target: "second file".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        renderer.render(&mut chat, size);

        let mut check = |chat: &mut Chat| {
            renderer.render(chat, size);
            let mut fresh = Renderer::default();
            fresh.render(chat, size);
            assert_eq!(renderer.history.extra, fresh.history.extra);
        };
        for delta in ["a", "b", "c", "d"] {
            chat.append_delta(delta);
            check(&mut chat);
        }
        chat.progress(Commentary("abcd".into()));
        check(&mut chat);
        for delta in ["Next", " reply"] {
            chat.append_delta(delta);
            check(&mut chat);
        }
    }

    fn expanded_activity_layout(group: &crate::chat::Activity, pending: usize) -> activity::Rows {
        let preferences = activity::Preference {
            expanded: Some(true),
            earlier: true,
        };
        activity::Rows::new(group, pending, false, preferences, None)
    }

    fn draw_activity(
        frame: &mut String,
        group: &crate::chat::Activity,
        pending: &[crate::chat::Action],
        row: usize,
        width: usize,
        shimmer: shimmer::ShimmerFrame,
    ) {
        let layout = expanded_activity_layout(group, pending.len());
        activity::draw(frame, group, pending, (&layout, row), width, None, shimmer);
    }

    fn activity_row_is_animated(group: &crate::chat::Activity, pending: usize, row: usize) -> bool {
        let layout = expanded_activity_layout(group, pending);
        layout
            .rows
            .get(row)
            .is_some_and(|&row| layout.animation(group, row, pending).0)
    }

    #[test]
    fn edit_operations_survive_session_round_trip_and_yield_to_narrow_paths() {
        use crate::chat::Activity;
        let legacy = r#"{"actions":[{"name":"edit","target":"src/chat.rs","state":"Succeeded"}],"failures":0}"#;
        let mut group: Activity = serde_json::from_str(legacy).unwrap();
        let row = |group: &Activity, width| {
            let mut buf = String::new();
            draw_activity(
                &mut buf,
                group,
                &[],
                0,
                width,
                shimmer::ShimmerFrame::default(),
            );
            crate::team::strip_ansi(&buf)
        };
        assert!(row(&group, 80).contains("Edited src/chat.rs"));
        group.actions[0].edit_ops = Some("compose, insert × 2".into());
        let saved = serde_json::to_string(&group).unwrap();
        let restored: Activity = serde_json::from_str(&saved).unwrap();
        assert!(row(&restored, 80).contains("Edited (compose, insert × 2) src/chat.rs"));
        assert!(row(&restored, 24).contains("Edited src/chat.rs"));
    }
    #[test]
    fn activity_renders_received_mail_alignment_truncation_and_round_trip() {
        use crate::{
            chat::{Action, ActionState, Activity},
            llm::Progress::*,
            storage::SessionDir,
        };

        let row_text = |group: &Activity, row: usize, width: usize| -> String {
            let mut buf = String::new();
            draw_activity(
                &mut buf,
                group,
                &[],
                row,
                width,
                shimmer::ShimmerFrame::default(),
            );
            crate::team::strip_ansi(&buf)
        };

        // Alignment: Received matches Messaged (both 8 chars, gap 1).
        let group = Activity {
            actions: vec![
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "send_message".into(),
                    target: "supervisor/rani".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "receive_mail".into(),
                    target: "supervisor/rani".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        let sent_row = row_text(&group, 1, 60);
        let recv_row = row_text(&group, 2, 60);
        assert!(
            sent_row.contains("Messaged supervisor/rani"),
            "{sent_row:?}"
        );
        assert!(
            recv_row.contains("Received supervisor/rani"),
            "{recv_row:?}"
        );
        assert_eq!(
            sent_row.find("supervisor/rani"),
            recv_row.find("supervisor/rani")
        );

        // Single-row empty wait_agent and legacy wait_agent/team rendering.
        let empty_group = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "wait_agent".into(),
                target: "team · no updates".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        assert!(
            row_text(&empty_group, 0, 60).contains("Checked team · no updates"),
            "{:?}",
            row_text(&empty_group, 0, 60)
        );

        let stop_group = Activity {
            actions: vec![
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "stop_agent".into(),
                    target: "supervisor/worker".into(),
                    state: ActionState::Running,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "stop_agent".into(),
                    target: "supervisor/worker".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        assert!(
            row_text(&stop_group, 1, 60).contains("Stopping supervisor/worker"),
            "{:?}",
            row_text(&stop_group, 1, 60)
        );
        assert!(
            row_text(&stop_group, 2, 60).contains("Stopped supervisor/worker"),
            "{:?}",
            row_text(&stop_group, 2, 60)
        );

        // Narrow widths preserve trailing (failed), +N, and no updates via compact().
        let failed_group = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "receive_mail".into(),
                target: "supervisor/long_worker_name (failed)".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        let narrow_failed = row_text(&failed_group, 0, 24);
        assert!(
            narrow_failed.contains('…') && narrow_failed.ends_with("(failed)"),
            "{narrow_failed:?}"
        );

        let overflow_group = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "receive_mail".into(),
                target: "supervisor/a, supervisor/b, supervisor/c +2".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        let narrow_overflow = row_text(&overflow_group, 0, 24);
        assert!(
            narrow_overflow.contains('…') && narrow_overflow.ends_with("+2"),
            "{narrow_overflow:?}"
        );

        let narrow_empty = row_text(&empty_group, 0, 20);
        assert!(
            narrow_empty.contains('…') && narrow_empty.ends_with("no updates"),
            "{narrow_empty:?}"
        );

        // Incremental Renderer repaint on wait_agent -> receive_mail and Commentary -> Received.
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"check\r");
        let mut renderer = Renderer::default();
        chat.progress(Started {
            edit_ops: None,
            name: "wait_agent".into(),
            target: "team".into(),
        });
        let waiting = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(waiting.contains("Waiting for team"), "{waiting}");

        chat.progress(Finished {
            error: None,
            name: Some("receive_mail"),
            target: Some("supervisor/rani".into()),
        });
        let updated = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(updated.contains("Received supervisor/rani"), "{updated}");
        assert!(!updated.contains("Waiting for"), "{updated}");

        chat.append_delta("intermediate");
        let _ = renderer.render(&mut chat, (80, 24));
        chat.progress(Commentary("intermediate".into()));
        chat.progress(Received("supervisor/rani (failed)".into()));
        let after = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(after.contains("◦ intermediate"), "{after}");
        assert!(
            after.contains("Received supervisor/rani (failed)"),
            "{after}"
        );
        let mut fresh = Renderer::default();
        assert_eq!(renderer.history.extra, {
            fresh.render(&mut chat, (80, 24));
            fresh.history.extra
        });

        // Retrying still removes a failed partial stream cleanly.
        chat.append_delta("partial-fail");
        let _ = renderer.render(&mut chat, (80, 24));
        chat.progress(Retrying("retry".into()));
        let retried = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(!retried.contains("partial-fail"), "{retried}");
        let mut fresh = Renderer::default();
        assert_eq!(renderer.history.extra, {
            fresh.render(&mut chat, (80, 24));
            fresh.history.extra
        });

        // Legacy wait_agent/team and persisted receive_mail round-trip via save_chat/restore_chat.
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut persisted = Chat::default();
        persisted.directory = Some(dir.clone());
        persisted.messages.push(('›', "hi".into()));
        persisted.messages.push(('◆', String::new()));
        persisted.activities.insert(
            1,
            Activity {
                actions: vec![
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "wait_agent".into(),
                        target: "team".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "receive_mail".into(),
                        target: "supervisor/rani (failed)".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "complete_agent".into(),
                        target: "supervisor/bima".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "receive_mail".into(),
                        target: "supervisor/rani, supervisor/bima (completed)".into(),
                        state: ActionState::Succeeded,
                    },
                ],
                failures: 0,
            },
        );
        persisted.save_chat().unwrap();

        let mut restored = Chat::default();
        restored.restore_chat(dir).unwrap();
        let restored_group = &restored.activities[&1];
        assert_eq!(restored_group.failures, 0);
        assert!(
            row_text(restored_group, 1, 60).contains("Checked team"),
            "{:?}",
            row_text(restored_group, 1, 60)
        );
        let legacy_single = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: restored_group.actions[0].name.clone(),
                target: restored_group.actions[0].target.clone(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        assert!(row_text(&legacy_single, 0, 60).contains("Checked team"));
        assert!(
            row_text(restored_group, 2, 60).contains("Received supervisor/rani (failed)"),
            "{:?}",
            row_text(restored_group, 2, 60)
        );
        assert!(
            row_text(restored_group, 3, 60).contains("Completed supervisor/bima"),
            "{:?}",
            row_text(restored_group, 3, 60)
        );
        assert!(
            row_text(restored_group, 4, 80)
                .contains("Received supervisor/rani, supervisor/bima (completed)"),
            "{:?}",
            row_text(restored_group, 4, 80)
        );
    }

    fn has_balanced_csi(text: &str) -> bool {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b {
                if bytes.get(i + 1) != Some(&b'[') {
                    return false;
                }
                i += 2;
                while i < bytes.len() && !(b'@'..=b'~').contains(&bytes[i]) {
                    i += 1;
                }
                if i >= bytes.len() {
                    return false;
                }
            }
            i += 1;
        }
        true
    }

    #[test]
    fn draw_activity_shimmers_only_running_labels_and_handles_truncation() {
        use crate::chat::{Action, ActionState, Activity};
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        let render_row = |group: &Activity, row: usize, width: usize, tick: u64, level| {
            let mut out = String::new();
            draw_activity(
                &mut out,
                group,
                &[],
                row,
                width,
                ShimmerFrame {
                    tick,
                    style: ShimmerStyle {
                        level,
                        light: false,
                        accent: Some([240, 198, 116]),
                    },
                },
            );
            out
        };

        // Single running action: only the label shifts across ticks; icon, gap, and target stay fixed.
        let single = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "exec".into(),
                target: "cargo test".into(),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        let s0 = render_row(&single, 0, 40, 0, ColorLevel::TrueColor);
        let s1 = render_row(&single, 0, 40, 1, ColorLevel::TrueColor);
        let s3 = render_row(&single, 0, 40, 3, ColorLevel::TrueColor);
        assert_ne!(s0, s1);
        assert_ne!(s0, s3);
        let expected_suffix = format!("\x1b[22;39m cargo test{RESET}");
        assert!(s0.starts_with(&format!(" {ACCENT}⠋{BASE} ")), "{s0:?}");
        assert!(s1.starts_with(&format!(" {ACCENT}⠙{BASE} ")), "{s1:?}");
        assert!(s3.starts_with(&format!(" {ACCENT}⠸{BASE} ")), "{s3:?}");
        assert!(s0.ends_with(&expected_suffix), "{s0:?}");
        assert!(s1.ends_with(&expected_suffix), "{s1:?}");
        assert!(s3.ends_with(&expected_suffix), "{s3:?}");
        assert_eq!(crate::team::strip_ansi(&s0), " ⠋ Running cargo test");

        // NoColor keeps the spinner at static ⠋ and emits plain label text without ANSI.
        let nc0 = render_row(&single, 0, 40, 0, ColorLevel::NoColor);
        let nc3 = render_row(&single, 0, 40, 3, ColorLevel::NoColor);
        assert_eq!(nc0, nc3);
        assert_eq!(nc0, format!(" {ACCENT}⠋{BASE} Running cargo test{RESET}"));

        // Empty target falls back to action.name in the target slot and stays unstyled.
        let fallback = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "context_recall".into(),
                target: String::new(),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        let fb = render_row(&fallback, 0, 40, 0, ColorLevel::TrueColor);
        assert!(
            fb.ends_with(&format!("\x1b[22;39m context_recall{RESET}")),
            "{fb:?}"
        );

        // Background shell follow-ups name their own verb and keep the command id.
        let shell = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "command_output".into(),
                target: "cmd-3".into(),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        let waiting = render_row(&shell, 0, 40, 0, ColorLevel::NoColor);
        assert_eq!(
            crate::team::strip_ansi(&waiting),
            " \u{280b} Reading output cmd-3"
        );

        // A resolved reference names the command and keeps the id in view when
        // the row runs out of room.
        let named = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "command_output".into(),
                target: crate::commands::reference(
                    "cmd-3",
                    Some("cargo test --all-targets --all-features"),
                ),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        assert_eq!(
            crate::team::strip_ansi(&render_row(&named, 0, 70, 0, ColorLevel::NoColor)),
            " \u{280b} Reading output cargo test --all-targets --all-features (cmd-3)"
        );
        let narrow = crate::team::strip_ansi(&render_row(&named, 0, 34, 0, ColorLevel::NoColor));
        assert!(
            narrow.contains('\u{2026}') && narrow.ends_with("(cmd-3)"),
            "{narrow}"
        );

        // Grouped activity with non-tail Running action: header and succeeded/failed siblings stay static.
        let grouped = Activity {
            actions: vec![
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "wait_agent".into(),
                    target: "team".into(),
                    state: ActionState::Running,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "edit".into(),
                    target: "b.rs".into(),
                    state: ActionState::Failed("Failed".into()),
                },
            ],
            failures: 1,
        };
        assert!(!grouped.running());
        assert!(grouped.has_running());
        assert_eq!(
            render_row(&grouped, 0, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 0, 50, 4, ColorLevel::TrueColor)
        );
        assert_eq!(
            render_row(&grouped, 1, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 1, 50, 4, ColorLevel::TrueColor)
        );
        let mid0 = render_row(&grouped, 2, 50, 0, ColorLevel::TrueColor);
        let mid4 = render_row(&grouped, 2, 50, 4, ColorLevel::TrueColor);
        assert_ne!(mid0, mid4);
        assert!(mid0.starts_with(&format!(" {MUTED}├{BASE} ")), "{mid0:?}");
        assert!(
            mid0.ends_with(&format!("\x1b[22;39m team{RESET}")),
            "{mid0:?}"
        );
        assert_eq!(
            render_row(&grouped, 3, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 3, 50, 4, ColorLevel::TrueColor)
        );
        assert!(!activity_row_is_animated(&grouped, 0, 0));

        // Grouped running activity: header spinner rotates in ACCENT while title stays static MUTED;
        // branch chars and completed/failed siblings stay untouched.
        let running_group = Activity {
            actions: vec![
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "exec".into(),
                    target: "exit 1".into(),
                    state: ActionState::Failed("Failed".into()),
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "edit".into(),
                    target: "b.rs".into(),
                    state: ActionState::Running,
                },
            ],
            failures: 1,
        };
        assert!(activity_row_is_animated(&running_group, 0, 0));
        assert!(!activity_row_is_animated(&running_group, 0, 1));
        assert!(!activity_row_is_animated(&running_group, 0, 2));
        assert!(activity_row_is_animated(&running_group, 0, 3));
        assert_eq!(
            render_row(&running_group, 0, 50, 0, ColorLevel::TrueColor),
            format!(
                " {ACCENT}⠋{BASE} {MUTED}3 actions{RESET} {ACCENT}▾{RESET}{MUTED} · 1 failed{RESET}"
            )
        );
        assert_eq!(
            render_row(&running_group, 0, 50, 1, ColorLevel::TrueColor),
            format!(
                " {ACCENT}⠙{BASE} {MUTED}3 actions{RESET} {ACCENT}▾{RESET}{MUTED} · 1 failed{RESET}"
            )
        );
        assert_eq!(
            render_row(&running_group, 1, 50, 0, ColorLevel::TrueColor),
            render_row(&running_group, 1, 50, 1, ColorLevel::TrueColor)
        );
        let tail0 = render_row(&running_group, 3, 50, 0, ColorLevel::TrueColor);
        let tail1 = render_row(&running_group, 3, 50, 1, ColorLevel::TrueColor);
        assert!(tail0.starts_with(&format!(" {MUTED}└{BASE} ")), "{tail0:?}");
        assert_ne!(tail0, tail1);

        // Completed/failed group headers switch to ✓/! and stop animating.
        let done_group = Activity {
            actions: vec![
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "read".into(),
                    target: "b.rs".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        assert!(!activity_row_is_animated(&done_group, 0, 0));
        assert_eq!(
            render_row(&done_group, 0, 50, 0, ColorLevel::TrueColor),
            format!(" \x1b[32m✓{BASE} {MUTED}2 reads{RESET} {ACCENT}▾{RESET}")
        );
        assert_eq!(
            render_row(&done_group, 0, 50, 0, ColorLevel::TrueColor),
            render_row(&done_group, 0, 50, 3, ColorLevel::TrueColor)
        );
        assert_eq!(
            render_row(&grouped, 0, 50, 0, ColorLevel::TrueColor),
            format!(
                " \x1b[31m!{BASE} {MUTED}1 read · 1 edit · 1 action{RESET} {ACCENT}▾{RESET}{MUTED} · 1 failed{RESET}"
            )
        );

        // Narrow truncation slices plain text before inserting ANSI escapes.
        for (width, expected) in [(0, " ⠙ "), (1, " ⠙ W"), (4, " ⠙ Wait"), (7, " ⠙ Waiting")]
        {
            let narrow = Activity {
                actions: vec![Action {
                    edit_ops: None,
                    at_ms: None,
                    exec: None,
                    mcp: None,
                    diff: None,
                    name: "wait_agent".into(),
                    target: "team".into(),
                    state: ActionState::Running,
                }],
                failures: 0,
            };
            let out = render_row(&narrow, 0, width, 1, ColorLevel::TrueColor);
            assert!(has_balanced_csi(&out), "width={width} {out:?}");
            assert_eq!(crate::team::strip_ansi(&out), expected, "width={width}");
        }

        // Non-ASCII failure reason uses display width rather than byte length.
        let wide_fail = Activity {
            actions: vec![Action {
                edit_ops: None,
                at_ms: None,
                exec: None,
                mcp: None,
                diff: None,
                name: "exec".into(),
                target: "ok".into(),
                state: ActionState::Failed("éé".into()),
            }],
            failures: 1,
        };
        let wf = crate::team::strip_ansi(&render_row(&wide_fail, 0, 5, 0, ColorLevel::Ansi16));
        assert_eq!(wf, " × éé ok");
    }

    #[test]
    fn shimmer_fast_path_repaints_only_visible_running_rows_and_respects_state() {
        use crate::chat::{Action, ActionState, Activity};
        use crate::llm::Progress::*;
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        chat.workdir = "/tmp/demo".into();
        chat.input(b"hello world\r");
        chat.progress(Commentary("Earlier note".into()));
        chat.progress(Started {
            edit_ops: None,
            name: "read".into(),
            target: "done.rs".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        chat.progress(Started {
            edit_ops: None,
            name: "exec".into(),
            target: "sleep 1".into(),
        });
        chat.input(b"queued draft");

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (80, 20);
        let initial = renderer.render(&mut chat, size).to_owned();
        assert!(initial.contains("Earlier note") && initial.contains("queued draft"));
        assert!(chat.has_running_tool());

        // Find the exact 1-based animated rows (running group header + running action).
        let blank = renderer
            .viewport
            .height
            .saturating_sub(renderer.viewport.total);
        let animated_rows: Vec<usize> = (blank..renderer.viewport.height)
            .filter(|&row| {
                let index = renderer.viewport.top + row - blank;
                let (id, start) = renderer.history.start(index);
                chat.activities.get(&id).is_some_and(|group| {
                    start != usize::MAX
                        && (!renderer.history.padded || start > 0)
                        && activity_row_is_animated(
                            group,
                            0,
                            start - usize::from(renderer.history.padded),
                        )
                })
            })
            .map(|row| row + 1)
            .collect();
        assert_eq!(animated_rows.len(), 2, "{animated_rows:?}");
        let (header_row, running_row) = (animated_rows[0], animated_rows[1]);

        // Tick-only update repaints only the running header + running row and restores the cursor.
        renderer.set_shimmer_tick(2);
        let tick_frame = renderer.render(&mut chat, size).to_owned();
        let tick_plain = crate::team::strip_ansi(&tick_frame);
        assert!(
            tick_frame.contains(&format!("\x1b[{header_row};3H")),
            "{tick_frame:?}"
        );
        assert!(
            tick_frame.contains(&format!(
                " {ACCENT}⠹{BASE} {MUTED}2 actions{RESET} {ACCENT}▾{RESET}"
            )),
            "{tick_frame:?}"
        );
        assert!(
            tick_frame.contains(&format!("\x1b[{running_row};3H")),
            "{tick_frame:?}"
        );
        assert!(tick_plain.contains("Running sleep 1"), "{tick_plain:?}");
        assert!(tick_frame.contains("sleep 1"), "{tick_frame:?}");
        assert!(tick_frame.contains("\x1b[?25h"), "{tick_frame:?}");
        assert!(!tick_frame.contains("\x1b[2J"), "{tick_frame:?}");
        assert!(!tick_frame.contains("Earlier note"), "{tick_frame:?}");
        assert!(!tick_frame.contains("done.rs"), "{tick_frame:?}");
        assert!(!tick_frame.contains("queued draft"), "{tick_frame:?}");
        assert!(!tick_frame.contains("model-x"), "{tick_frame:?}");
        assert!(!tick_frame.contains("/tmp/demo"), "{tick_frame:?}");

        // Simultaneous draft edit + shimmer tick still repaints the composer.
        chat.input(b"!");
        renderer.set_shimmer_tick(3);
        let both = renderer.render(&mut chat, size).to_owned();
        assert!(both.contains("queued draft!"), "{both:?}");
        assert!(both.contains(&format!("\x1b[{running_row};3H")), "{both:?}");

        // NoColor emits an empty frame on tick-only updates.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(4);
        assert_eq!(renderer.render(&mut chat, size), "");
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Finishing the tool stops tool shimmer; while chat.waiting is true,
        // Thinking… takes over and animates, then stops when retry/idle starts.
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        assert!(!chat.has_running_tool());
        assert!(chat.is_thinking());
        let finished = renderer.render(&mut chat, size).to_owned();
        assert!(crate::team::strip_ansi(&finished).contains("Ran sleep 1"));
        assert!(crate::team::strip_ansi(&finished).contains("Thinking…"));
        renderer.set_shimmer_tick(5);
        let thinking_tick = renderer.render(&mut chat, size).to_owned();
        let thinking_plain = crate::team::strip_ansi(&thinking_tick);
        assert!(thinking_plain.contains("⠴ Thinking…"), "{thinking_plain:?}");
        assert!(!thinking_tick.contains("sleep 1"), "{thinking_tick:?}");
        assert!(
            !thinking_tick.contains("queued draft!"),
            "{thinking_tick:?}"
        );

        // Same for Running -> Failed, then idle makes subsequent ticks empty.
        chat.progress(Started {
            edit_ops: None,
            name: "exec".into(),
            target: "false".into(),
        });
        let _ = renderer.render(&mut chat, size);
        chat.progress(Finished {
            error: Some("boom".into()),
            name: None,
            target: None,
        });
        let failed = renderer.render(&mut chat, size).to_owned();
        assert!(failed.contains("boom") && failed.contains("false"));
        chat.waiting = false;
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(6);
        assert_eq!(renderer.render(&mut chat, size), "");

        // Non-tail running row in a grouped block is also repainted while header/sibling stay untouched.
        let mut non_tail = Chat::default();
        non_tail.messages.push(('◆', String::new()));
        non_tail.activities.insert(
            0,
            Activity {
                actions: vec![
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "stop_agent".into(),
                        target: "worker-a".into(),
                        state: ActionState::Running,
                    },
                    Action {
                        edit_ops: None,
                        at_ms: None,
                        exec: None,
                        mcp: None,
                        diff: None,
                        name: "stop_agent".into(),
                        target: "worker-b".into(),
                        state: ActionState::Succeeded,
                    },
                ],
                failures: 0,
            },
        );
        let mut nt_renderer = Renderer::default();
        nt_renderer.set_color_level(ColorLevel::TrueColor);
        let _ = nt_renderer.render(&mut non_tail, (60, 12));
        nt_renderer.set_shimmer_tick(1);
        let nt_tick = nt_renderer.render(&mut non_tail, (60, 12));
        assert!(crate::team::strip_ansi(nt_tick).contains("Stopping worker-a"));
        assert!(!nt_tick.contains("worker-b") && !nt_tick.contains("2 actions"));
    }

    #[test]
    fn chat_rewraps_when_composer_gutters_appear_or_disappear() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let content = "abcdefghijklmnopqrs";
        chat.messages.push(('›', content.into()));
        chat.messages.push(('●', content.into()));
        chat.waiting = true;

        for (cols, gutter, text_width, wraps) in
            [(27, 0, 20, false), (28, 2, 17, true), (27, 0, 20, false)]
        {
            let frame = renderer.render(&mut chat, (cols, 20));
            assert_eq!(frame.matches(content).count(), if wraps { 0 } else { 2 });
            if wraps {
                assert_eq!(frame.matches(&content[..text_width]).count(), 2);
            }
            assert!(
                crate::team::strip_ansi(frame).contains("Thinking…"),
                "{frame:?}"
            );
            assert_eq!(renderer.history.width, text_width);
            assert_eq!(renderer.viewport.gutter, gutter);
        }
    }

    #[test]
    fn shimmer_fast_path_skips_offscreen_rows_and_keeps_scrollbar() {
        use crate::llm::Progress::Started;
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        for i in 0..30 {
            chat.messages.push(('●', format!("line {i}")));
        }
        chat.progress(Started {
            edit_ops: None,
            name: "read".into(),
            target: "tail.rs".into(),
        });
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (40, 10);
        let _ = renderer.render(&mut chat, size);

        // Visible at bottom with a scrollbar: tick repaints the running row and keeps the bar glyph.
        renderer.set_shimmer_tick(1);
        let visible_tick = renderer.render(&mut chat, size).to_owned();
        assert!(visible_tick.contains("tail.rs"), "{visible_tick:?}");
        assert!(
            visible_tick.contains(&format!("\x1b[39G{BASE}{}", bar_glyph(true)))
                || visible_tick.contains(&format!("\x1b[39G{BASE}{}", bar_glyph(false))),
            "scrollbar missing on repainted row: {visible_tick:?}"
        );

        // Scroll to the top so the running row is offscreen: tick emits an empty frame.
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
    }

    #[test]
    fn reset_session_preserves_color_level_accent_and_background_polarity() {
        use crate::llm::Progress::Started;
        use shimmer::ColorLevel;

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        renderer.set_background([250, 250, 250]);
        renderer.set_accent([240, 198, 116]);
        renderer.set_shimmer_tick(9);
        renderer.reset_session(false);
        assert_eq!(renderer.shimmer_style.level, ColorLevel::TrueColor);
        assert!(renderer.shimmer_style.light);
        assert_eq!(renderer.shimmer_style.accent, Some([240, 198, 116]));
        assert_eq!(renderer.shimmer_tick, 0);
        assert!(renderer.history.surface.is_some());

        let mut chat = Chat::default();
        chat.input(b"inspect\r");
        chat.progress(Started {
            edit_ops: None,
            name: "read".into(),
            target: "x.rs".into(),
        });
        let light_frame = renderer.render(&mut chat, (60, 20)).to_owned();
        assert!(light_frame.contains("\x1b[22;38;2;"), "{light_frame:?}");

        // Calling set_accent with the same RGB keeps the cached size intact.
        assert_eq!(renderer.size, (60, 20));
        renderer.set_accent([240, 198, 116]);
        assert_eq!(renderer.size, (60, 20));
        renderer.set_accent([200, 150, 80]);
        assert_eq!(renderer.size, (0, 0));

        let mut dark = Renderer::default();
        dark.set_color_level(ColorLevel::TrueColor);
        dark.set_background([20, 20, 20]);
        dark.set_accent([240, 198, 116]);
        let dark_frame = dark.render(&mut chat, (60, 20)).to_owned();
        assert_ne!(light_frame, dark_frame);
        assert!(!shimmer::is_light_rgb([20, 20, 20]));
        assert!(shimmer::is_light_rgb([250, 250, 250]));
    }
    #[test]
    fn streaming_indicator_animates_between_text_deltas() {
        let mut chat = Chat::default();
        chat.waiting = true;
        chat.messages.push(('›', "question".into()));
        let mut renderer = Renderer::default();
        renderer.set_color_level(shimmer::ColorLevel::TrueColor);
        let size = (80, 24);
        chat.append_delta("Partial answer");
        let first = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(
            first.contains("Partial answer") && first.contains("⠋ Responding…"),
            "{first}"
        );
        assert!(!first.contains("Thinking…"));

        // No provider event between frames: only the indicator should repaint.
        renderer.set_shimmer_tick(1);
        let tick = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(
            tick.contains("⠙ Responding…") && !tick.contains("Partial answer"),
            "{tick}"
        );
        renderer.set_color_level(shimmer::ColorLevel::NoColor);
        chat.append_delta(" continues");
        let next = crate::team::strip_ansi(renderer.render(&mut chat, (60, 18)));
        assert!(
            next.contains("Partial answer continues") && next.contains("Responding…"),
            "{next}"
        );
        chat.finish(Err(anyhow::anyhow!("Stopped by user")));
        assert!(!renderer.render(&mut chat, size).contains("Responding…"));
    }

    #[test]
    fn thinking_row_shimmers_with_spinner_while_retry_stays_static() {
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some([240, 198, 116]),
        };
        let mut chat = Chat::default();
        for (tick, glyph) in shimmer::SPINNER.into_iter().enumerate() {
            let mut row = String::new();
            draw_waiting_row(
                &mut row,
                &chat,
                40,
                ShimmerFrame {
                    tick: tick as u64,
                    style,
                },
            );
            assert!(
                row.starts_with(&format!(" {ACCENT}{glyph}{BASE} ")),
                "tick={tick} {row:?}"
            );
            assert_eq!(crate::team::strip_ansi(&row), format!(" {glyph} Thinking…"));
        }

        // Retry rows keep the steady ◦ glyph and MUTED text across ticks.
        let mut r0 = String::new();
        let mut r3 = String::new();
        chat.retry = Some("Retry 1/3".into());
        draw_waiting_row(&mut r0, &chat, 40, ShimmerFrame { tick: 0, style });
        draw_waiting_row(&mut r3, &chat, 40, ShimmerFrame { tick: 3, style });
        assert_eq!(r0, r3);
        assert_eq!(r0, format!(" {ACCENT}◦{BASE} {MUTED}Retry 1/3{RESET}"));

        // NoColor keeps Thinking… plain and unstyled.
        let mut plain = String::new();
        chat.retry = None;
        draw_waiting_row(
            &mut plain,
            &chat,
            40,
            ShimmerFrame {
                tick: 0,
                style: ShimmerStyle {
                    level: ColorLevel::NoColor,
                    ..Default::default()
                },
            },
        );
        assert_eq!(plain, format!(" {ACCENT}⠋{BASE} Thinking…{RESET}"));

        // Viewport tick-only fast path repaints only the Thinking… row (and "" when offscreen/retry).
        let mut chat = Chat::default();
        for i in 0..25 {
            chat.messages.push(('●', format!("msg {i}")));
        }
        chat.waiting = true;
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (40, 10);
        let _ = renderer.render(&mut chat, size);

        renderer.set_shimmer_tick(1);
        let tick1 = renderer.render(&mut chat, size).to_owned();
        assert!(
            crate::team::strip_ansi(&tick1).contains("⠙ Thinking…"),
            "{tick1:?}"
        );
        assert!(!tick1.contains("msg 24") && !tick1.contains("\x1b[2J"));
        assert!(tick1.contains('┃') || tick1.contains('│'));

        // Retry stops tick-only repaints.
        chat.progress(crate::llm::Progress::Retrying("Retry 1/3".into()));
        let retry_frame = renderer.render(&mut chat, size).to_owned();
        assert!(retry_frame.contains(&format!("{ACCENT}◦{BASE} {MUTED}Retry 1/3")));
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");

        // Clear retry, scroll offscreen: tick-only returns empty.
        chat.retry = None;
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(3);
        assert_eq!(renderer.render(&mut chat, size), "");
    }

    #[test]
    fn compacting_context_marks_the_estimate_and_replaces_the_retry_row() {
        use crate::llm::Progress;
        use crate::usage::{Estimate, Reply, Usage};
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some([240, 198, 116]),
        };
        // A pending retry never hides the compaction that is running, and the
        // row shimmers with the spinner like Thinking….
        let compacting = |tick| {
            let mut row = String::new();
            let mut chat = Chat::default();
            chat.retry = Some("Retry 1/3".into());
            chat.compacting = true;
            draw_waiting_row(&mut row, &chat, 40, ShimmerFrame { tick, style });
            row
        };
        let row0 = compacting(0);
        assert!(
            row0.starts_with(&format!(" {ACCENT}{}{BASE} ", shimmer::SPINNER[0])),
            "{row0:?}"
        );
        assert_eq!(
            crate::team::strip_ansi(&row0),
            format!(" {} Compacting context…", shimmer::SPINNER[0])
        );
        // Same spinner frame, different shimmer phase: the label itself moves.
        assert_ne!(compacting(1), compacting(11));

        let usage = Usage {
            input: Some(120_000),
            output: Some(500),
            total: Some(120_500),
            cached: None,
        };
        let mut chat = Chat::default();
        chat.status = Some("(Test) flash".into());
        chat.context_window = Some(200_000);
        chat.progress(Progress::AnswerReady {
            text: "answered".into(),
            usage,
            estimate: Estimate::default(),
        });
        assert!(
            usage_details(&chat).contains("\nContext       60% (120000 / 200000)"),
            "{}",
            usage_details(&chat)
        );

        // Compaction replaces the active context after the answer, so the
        // footer and the usage panel show the estimate until the next request.
        chat.progress(Progress::Compacted {
            before: 120_000,
            after: 24_000,
            post_turn: true,
            manual: false,
        });
        chat.finish(Ok(Reply {
            estimate: Estimate::default(),
            text: "answered".into(),
            usage,
            effort: None,
        }));
        assert!(
            usage_details(&chat).contains("\nContext       ~12% (24000 / 200000)"),
            "{}",
            usage_details(&chat)
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 100, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(
            plain.contains("ctx") && plain.contains("~12% / 200K"),
            "{plain}"
        );
    }

    #[test]
    fn waiting_row_ends_with_a_blank_row_so_it_never_touches_a_popup() {
        use crate::llm::Progress;

        let mut chat = Chat::default();
        chat.status = Some("(Test) flash".into());
        chat.waiting = true;
        chat.messages.push(('›', "first prompt".into()));
        chat.messages.push(('●', "answered".into()));
        chat.progress(Progress::Compacting);
        let mut renderer = Renderer::default();
        let size = (100, 24);
        let _ = renderer.render(&mut chat, size);
        let tail = |r: &Renderer, c: &Chat| -> Vec<char> {
            let seq: Vec<char> = (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect();
            seq[seq.len() - 2..].to_vec()
        };
        assert_eq!(tail(&renderer, &chat), ['…', ' ']);

        // The command menu shrinks the transcript above the popup; the waiting
        // row keeps its trailing blank row so the text never touches the menu.
        chat.input(b"/");
        let _ = renderer.render(&mut chat, size);
        assert_eq!(tail(&renderer, &chat), ['…', ' ']);
        assert!(renderer.viewport.height < 22);
    }

    #[test]
    fn compacted_notice_keeps_a_blank_row_from_the_bubble_and_the_answer() {
        use crate::llm::Progress;

        let mut chat = Chat::default();
        chat.status = Some("(Test) flash".into());
        chat.messages.push(('›', "first prompt".into()));
        chat.messages.push(('●', "first answer".into()));
        chat.messages.push(('›', "second prompt".into()));
        chat.progress(Progress::Compacted {
            before: 65_000,
            after: 5_611,
            post_turn: false,
            manual: false,
        });
        chat.messages.push(('●', "second answer".into()));
        let mut renderer = Renderer::default();
        let _ = renderer.render(&mut chat, (100, 30));
        let lines: Vec<(char, &str)> = (0..renderer.viewport.total)
            .map(|row| renderer.history.line(&chat, row))
            .collect();
        let notice = lines
            .iter()
            .position(|(_, text)| text.starts_with("Context compacted automatically"))
            .expect("compacted notice row");
        let prompt = lines
            .iter()
            .position(|(_, text)| *text == "second prompt")
            .expect("user bubble row");
        let answer = lines
            .iter()
            .position(|(_, text)| *text == "second answer")
            .expect("answer row");
        assert_eq!(lines[notice].0, '·');
        // The user's tinted bottom padding plus the notice's own leading pad
        // leave a base-background blank row between the bubble and the notice.
        assert!(notice >= prompt + 3, "{:?}", &lines[prompt..=notice]);
        assert!(lines[notice - 1] == (' ', "") && lines[notice - 2] == (' ', ""));
        assert_eq!(answer, notice + 2);
        assert_eq!(lines[notice + 1], (' ', ""));
    }

    #[test]
    fn fullscreen_overlays_do_not_flicker_on_shimmer_tick() {
        use crate::llm::Progress::Started;
        use crate::storage::SessionDir;
        use shimmer::ColorLevel;

        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut chat = Chat::default();
        chat.restore_chat(dir).unwrap();
        chat.messages.push(('●', "background".into()));
        chat.progress(Started {
            edit_ops: None,
            name: "exec".into(),
            target: "sleep 5".into(),
        });
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (60, 16);
        let _ = renderer.render(&mut chat, size);

        // /agents overlay returns empty on tick-only render and restores chat on close.
        chat.input(b"/agents\r");
        assert!(has_fullscreen_overlay(&chat));
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(1);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.panel = None;
        assert!(renderer.render(&mut chat, size).contains("background"));

        // /resume overlay returns empty on tick-only render and restores chat on close.
        chat.input(b"/resume\r");
        assert!(has_fullscreen_overlay(&chat));
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.picker = None;
        assert!(renderer.render(&mut chat, size).contains("background"));
    }

    #[test]
    fn format_bytes_and_pending_activity_rendering_rules() {
        use crate::llm::StreamingCall;
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(256), "256 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(2458), "2.4 KB");
        assert_eq!(format_bytes(1_048_576), "1 MB");
        assert_eq!(format_bytes(1_572_864), "1.5 MB");

        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some([240, 198, 116]),
        };
        let render_pending = |calls: &[StreamingCall], row: usize, width: usize, tick: u64| {
            let empty = crate::chat::Activity::default();
            let pending = pending_actions(calls);
            let mut out = String::new();
            draw_activity(
                &mut out,
                &empty,
                &pending,
                row,
                width,
                ShimmerFrame { tick, style },
            );
            out
        };
        let call = |index, name: &str, name_ready, target: &str, bytes| StreamingCall {
            index,
            name: name.into(),
            name_ready,
            target: target.into(),
            bytes,
        };

        // Split/unready name renders as Calling without leaking "wr"; size shown once >= 256 B.
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "wr", false, "", 12)], 0, 60, 0)),
            " ⠋ Calling"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "wr", false, "", 512)], 0, 60, 0)),
            " ⠋ Calling 512 B"
        );

        // Normal active labels without Preparing or "{name} · " prefix; write/edit and
        // empty-target tools show size >= 256 B while non-empty exec/read omit it.
        let write0 = render_pending(&[call(0, "write", true, "src/app.rs", 2458)], 0, 60, 0);
        let write1 = render_pending(&[call(0, "write", true, "src/app.rs", 2458)], 0, 60, 1);
        assert_ne!(write0, write1);
        assert_eq!(
            crate::team::strip_ansi(&write0),
            " ⠋ Writing src/app.rs · 2.4 KB"
        );
        assert!(!write0.contains("Preparing"));
        assert!(
            write0.ends_with(&format!("\x1b[22;39m src/app.rs · 2.4 KB{RESET}")),
            "{write0:?}"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "write", true, "", 2048)],
                0,
                60,
                0
            )),
            " ⠋ Writing 2 KB"
        );
        // Empty pending target suppresses the &action.name fallback (no "Writing write").
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "write", true, "", 12)], 0, 60, 0)),
            " ⠋ Writing"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "exec", true, "", 512)], 0, 60, 0)),
            " ⠋ Running 512 B"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "exec", true, "cargo test", 4096)],
                0,
                60,
                0
            )),
            " ⠋ Running cargo test"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "read", true, "src/main.rs", 300)],
                0,
                60,
                0
            )),
            " ⠋ Reading src/main.rs"
        );

        // exec tail-truncates while write head-truncates preserving the trailing size suffix.
        let narrow_exec = crate::team::strip_ansi(&render_pending(
            &[call(
                0,
                "exec",
                true,
                "very_long_command_that_must_truncate",
                4096,
            )],
            0,
            24,
            0,
        ));
        assert!(narrow_exec.ends_with('…'), "{narrow_exec:?}");
        let narrow_write = crate::team::strip_ansi(&render_pending(
            &[call(
                0,
                "write",
                true,
                "src/deeply/nested/layout_preview.rs",
                2458,
            )],
            0,
            28,
            0,
        ));
        assert!(narrow_write.ends_with("2.4 KB"), "{narrow_write:?}");

        // Parallel edit/write calls show small positive byte counts; single calls
        // and non-edit/write previews keep the 256 B threshold.
        let parallel = [
            call(0, "edit", true, "src/a.rs", 12),
            call(1, "write", true, "src/b.rs", 0),
            call(2, "read", true, "src/c.rs", 80),
        ];
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&parallel, 1, 60, 0)),
            " ├ Editing src/a.rs · 12 B"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&parallel, 2, 60, 0)),
            " ├ Writing src/b.rs"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&parallel, 3, 60, 0)),
            " └ Reading src/c.rs"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "edit", true, "src/a.rs", 12)],
                0,
                60,
                0
            )),
            " ⠋ Editing src/a.rs"
        );

        // Grouped pending batch uses standard "{count} actions" header with spinner + normal labels.
        let batch = [
            call(0, "write", true, "a.rs", 1024),
            call(1, "wait_agent", true, "team", 2),
        ];
        assert_eq!(
            render_pending(&batch, 0, 60, 2),
            format!(" {ACCENT}⠹{BASE} {MUTED}2 actions{RESET} {ACCENT}▾{RESET}")
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&batch, 1, 60, 2)),
            " ├ Writing a.rs · 1 KB"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&batch, 2, 60, 2)),
            " └ Waiting for team"
        );
    }

    #[test]
    fn parallel_pending_edit_previews_stay_visible_and_show_small_progress() {
        use crate::llm::{Progress, StreamingCall};
        use shimmer::ColorLevel;

        let edits: Vec<StreamingCall> = (0..6)
            .map(|i| StreamingCall {
                index: i,
                name: "edit".into(),
                name_ready: true,
                target: format!("src/file{i}.rs"),
                bytes: (i as usize + 1) * 8,
            })
            .collect();
        let mut chat = Chat::default();
        chat.waiting = true;
        chat.messages.push(('›', "edit every file".into()));
        chat.progress(Progress::Calling(edits));
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(frame.contains("6 actions"), "{frame:?}");
        assert!(!frame.contains("earlier action"), "{frame:?}");
        for i in 0..6 {
            let label = format!("Editing src/file{i}.rs · {} B", (i + 1) * 8);
            assert!(frame.contains(&label), "{label:?} missing in {frame:?}");
        }
    }

    #[test]
    fn pending_calls_render_below_streaming_text_fast_path_and_skip_copy() {
        use crate::llm::{Progress, StreamingCall};
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        for i in 0..20 {
            chat.messages.push(('●', format!("history {i}")));
        }
        chat.waiting = true;
        chat.append_delta("Applying layout update…");

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (60, 12);
        let _ = renderer.render(&mut chat, size);

        // Streaming text shows the assistant marker until the call is committed.
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 1024,
        }]));
        let frame = renderer.render(&mut chat, size).to_owned();
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("● Applying layout update…"), "{plain:?}");
        assert!(!plain.contains("◦ Applying layout update…"), "{plain:?}");
        assert!(plain.contains("⠋ Writing src/a.rs · 1 KB"), "{plain:?}");
        assert!(!plain.contains("Preparing"), "{plain:?}");
        assert!(!plain.contains("Thinking…"), "{plain:?}");

        // Virtual pending rows are ignored by copy_row and copy_target.
        let pending_index = renderer.viewport.total - 1;
        let (pid, pstart) = renderer.history.start(pending_index);
        assert!(!renderer.history.copy_row(&chat, pid, pstart, 0));
        chat.copy_latest = true;
        assert_eq!(
            renderer.copy_target(&mut chat),
            Some(chat.messages.len() - 1)
        );

        // pending_epoch-only update repaints only the virtual pending row with scrollbar intact.
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 2458,
        }]));
        let epoch_tick = renderer.render(&mut chat, size).to_owned();
        let epoch_plain = crate::team::strip_ansi(&epoch_tick);
        assert!(
            epoch_plain.contains("Writing src/a.rs · 2.4 KB"),
            "{epoch_plain:?}"
        );
        assert!(!epoch_tick.contains("Applying layout update…"));
        assert!(!epoch_tick.contains("history 19"));
        assert!(!epoch_tick.contains("model-x"));
        assert!(!epoch_tick.contains("\x1b[2J"));
        assert!(epoch_tick.contains('┃') || epoch_tick.contains('│'));

        // shimmer_tick-only update rotates spinner and skips other rows.
        renderer.set_shimmer_tick(1);
        let shimmer_tick = renderer.render(&mut chat, size).to_owned();
        assert!(crate::team::strip_ansi(&shimmer_tick).contains("⠙ Writing"));
        assert!(!shimmer_tick.contains("Applying layout update…"));

        // Under NoColor, pending_epoch updates still repaint the new text, while tick-only is empty.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 4096,
        }]));
        let nc_update = renderer.render(&mut chat, size).to_owned();
        assert!(nc_update.contains("Writing src/a.rs · 4 KB"));
        assert!(!nc_update.contains("Applying layout update…"));
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Scrolled offscreen: pending_epoch and shimmer_tick updates emit empty frames.
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(3);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 8192,
        }]));
        assert_eq!(renderer.render(&mut chat, size), "");

        // Commentary preserves pending calls, and Started switches to an active Writing row.
        chat.scroll.push(Scroll::Bottom);
        chat.progress(Progress::Commentary("Applying layout update…".into()));
        let comm = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(comm.contains("Writing src/a.rs · 8 KB"));
        assert!(!comm.contains("Thinking…"));
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "write".into(),
            target: "src/a.rs".into(),
        });
        let started = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(started.contains("◦ Applying layout update…"), "{started:?}");
        assert!(started.contains("Writing src/a.rs"), "{started:?}");
        assert!(!started.contains("8 KB"), "{started:?}");
        assert!(!started.contains("Preparing"));
    }

    #[test]
    fn pending_calls_merge_into_last_activity_and_transition_seamlessly() {
        use crate::llm::{Progress, StreamingCall};
        use shimmer::ColorLevel;

        let call = |index, name: &str, target: &str, bytes| StreamingCall {
            index,
            name: name.into(),
            name_ready: true,
            target: target.into(),
            bytes,
        };
        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        chat.waiting = true;
        chat.messages.push(('›', "update".into()));
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "a.rs".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (80, 24);
        let _ = renderer.render(&mut chat, size);
        let single_marks = |r: &Renderer, c: &Chat| -> String {
            (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect()
        };
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆ … ");

        // Single completed action + 1 pending expands cleanly from 1 row to 3 (header + 2 rows).
        chat.progress(Progress::Calling(vec![call(0, "exec", "cargo check", 32)]));
        assert!(merges_pending_into_last_activity(&chat));
        assert_eq!(renderer.history.virtual_tail_count(&chat), (0, 0));
        let grown = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆ ");
        assert!(grown.contains("⠋ 2 actions"), "{grown:?}");
        assert!(grown.contains("├ Read"), "{grown:?}");
        assert!(grown.contains("└ Running"), "{grown:?}");
        assert!(!grown.contains("Preparing"), "{grown:?}");

        // Transition into 2 completed actions, then merge 2 pending calls directly into the list.
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "cargo check".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let _ = renderer.render(&mut chat, size);
        let msg_count = chat.messages.len();
        let saved_actions = chat.activities[&1].actions.len();

        chat.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 2048),
            call(1, "exec", "cargo test", 64),
        ]));
        let merged = renderer.render(&mut chat, size).to_owned();
        let merged_plain = crate::team::strip_ansi(&merged);
        assert_eq!(chat.messages.len(), msg_count);
        assert_eq!(chat.activities[&1].actions.len(), saved_actions);
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆◆◆ ");
        assert!(merged_plain.contains("⠋ 4 actions"), "{merged_plain:?}");
        assert!(merged_plain.contains("├ Read"), "{merged_plain:?}");
        assert!(merged_plain.contains("├ Ran"), "{merged_plain:?}");
        assert!(
            merged_plain.contains("├ Writing src/x.rs · 2 KB"),
            "{merged_plain:?}"
        );
        assert!(
            merged_plain.contains("└ Running cargo test"),
            "{merged_plain:?}"
        );
        assert!(!merged_plain.contains("Preparing"), "{merged_plain:?}");

        // Merged pending rows are never copy targets.
        let last_merged = renderer.viewport.total - 2;
        let (mid, mstart) = renderer.history.start(last_merged);
        assert!(!renderer.history.copy_row(&chat, mid, mstart, 0));

        // shimmer_tick-only fast path repaints only header + pending rows, skipping completed ones.
        renderer.set_shimmer_tick(1);
        let tick = renderer.render(&mut chat, size).to_owned();
        let tick_plain = crate::team::strip_ansi(&tick);
        assert!(tick_plain.contains("⠙ 4 actions"), "{tick_plain:?}");
        assert!(tick_plain.contains("src/x.rs · 2 KB"), "{tick_plain:?}");
        assert!(tick_plain.contains("cargo test"), "{tick_plain:?}");
        assert!(!tick_plain.contains("a.rs"), "{tick_plain:?}");
        assert!(!tick_plain.contains("cargo check"), "{tick_plain:?}");
        assert!(!tick.contains("model-x"), "{tick:?}");

        // Under NoColor, pending_epoch update repaints merged pending rows while tick-only is empty.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 4096),
            call(1, "exec", "cargo test", 64),
        ]));
        let nc = renderer.render(&mut chat, size).to_owned();
        assert!(nc.contains("Writing src/x.rs · 4 KB"), "{nc:?}");
        assert!(!nc.contains("4 actions"), "{nc:?}");
        assert!(!nc.contains("a.rs"), "{nc:?}");
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Merged 2 completed + 2 pending stays at the same total row count through Started/Finished.
        let merged_total = renderer.viewport.total;
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "write".into(),
            target: "src/x.rs".into(),
        });
        let ms0 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆◆◆ ");
        assert!(ms0.contains("Writing src/x.rs") && !ms0.contains("4 KB"));
        assert!(ms0.contains("Running cargo test"));
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let mf0 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert!(mf0.contains("Wrote") && mf0.contains("Running cargo test"));
        assert!(!mf0.contains("Thinking…"));
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "cargo test".into(),
        });
        let ms1 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert!(ms1.contains("Wrote") && ms1.contains("Running cargo test"));

        // Seamless standalone 2 pending -> Started(0) -> Finished(0) -> Started(1) keeps
        // 3 rendered activity rows (header + 2 rows) throughout with no Thinking… flash.
        let mut solo = Chat::default();
        solo.status = Some("model-x".into());
        solo.waiting = true;
        solo.messages.push(('›', "run".into()));
        let mut solo_r = Renderer::default();
        solo_r.set_color_level(ColorLevel::TrueColor);
        solo.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 2048),
            call(1, "exec", "cargo test", 64),
        ]));
        let f0 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(
            single_marks(&solo_r, &solo)
                .chars()
                .filter(|&c| c == '◆')
                .count(),
            3
        );
        assert!(
            f0.contains("2 actions") && f0.contains("src/x.rs · 2 KB") && f0.contains("cargo test")
        );

        solo.progress(Progress::Started {
            edit_ops: None,
            name: "write".into(),
            target: "src/x.rs".into(),
        });
        let f1 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        let total_started = solo_r.viewport.total;
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f1.contains("2 actions") && f1.contains("Writing src/x.rs"));
        assert!(!f1.contains("2 KB"), "{f1:?}");
        assert!(f1.contains("cargo test"), "{f1:?}");

        solo.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let f2 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(solo_r.viewport.total, total_started);
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f2.contains("Wrote"), "{f2:?}");
        assert!(f2.contains("cargo test"), "{f2:?}");
        assert!(!f2.contains("Thinking…"), "{f2:?}");

        solo.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "cargo test".into(),
        });
        let f3 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(solo_r.viewport.total, total_started);
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f3.contains("Wrote") && f3.contains("Running cargo test"));
    }

    #[test]
    fn streaming_trailing_newlines_keep_single_blank_row_above_pending_calls() {
        use crate::llm::{Progress, StreamingCall};

        let sample_call = || StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 512,
        };
        let marks = |r: &Renderer, c: &Chat| -> String {
            (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect()
        };
        let gap_between = |r: &Renderer, c: &Chat, a: char, b: char| -> usize {
            let seq: Vec<char> = (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect();
            let start = seq.iter().position(|&ch| ch == a).expect("first mark");
            let end = seq.iter().position(|&ch| ch == b).expect("second mark");
            assert!(seq[start + 1..end].iter().all(|&ch| ch == ' '), "{seq:?}");
            end - start - 1
        };
        let size = (80, 24);

        // Both plain text and markdown ending in "\n\n" match Commentary + Started (1 blank row).
        for text in ["I'll inspect...\n\n", "**I'll inspect...**\n\n"] {
            let mut streaming = Chat::default();
            streaming.waiting = true;
            streaming.messages.push(('›', "hi".into()));
            streaming.append_delta(text);
            let mut sr = Renderer::default();
            let _ = sr.render(&mut streaming, size);
            streaming.progress(Progress::Calling(vec![sample_call()]));
            let _ = sr.render(&mut streaming, size);

            let mut commentary = Chat::default();
            commentary.waiting = true;
            commentary.messages.push(('›', "hi".into()));
            commentary.progress(Progress::Commentary(text.into()));
            commentary.progress(Progress::Started {
                edit_ops: None,
                name: "write".into(),
                target: "src/a.rs".into(),
            });
            let mut cr = Renderer::default();
            let _ = cr.render(&mut commentary, size);

            assert_eq!(gap_between(&sr, &streaming, '●', '◆'), 1, "{text:?}");
            assert_eq!(gap_between(&cr, &commentary, '●', '◆'), 1, "{text:?}");

            // Retrying after Calling drops the trimmed tail cleanly with no panic or stray rows.
            streaming.progress(Progress::Retrying("retry".into()));
            let _ = sr.render(&mut streaming, size);
            assert_eq!(marks(&sr, &streaming), " ›  … ");
        }

        // Whitespace-only streaming "\n\n" after a user bubble leaves no stray ● or double gap.
        let mut after_user = Chat::default();
        after_user.waiting = true;
        after_user.messages.push(('›', "hi".into()));
        after_user.append_delta("\n\n");
        let mut ur = Renderer::default();
        let _ = ur.render(&mut after_user, size);
        after_user.progress(Progress::Calling(vec![sample_call()]));
        let _ = ur.render(&mut after_user, size);
        assert_eq!(marks(&ur, &after_user), " ›  ◆ ");
        assert_eq!(after_user.messages.len(), 1);
        after_user.progress(Progress::Retrying("retry".into()));
        let _ = ur.render(&mut after_user, size);
        assert_eq!(marks(&ur, &after_user), " ›  … ");

        // Whitespace-only streaming "\n\n" after a prior activity rewinds to restore its
        // trailing sentinel and merges pending calls directly into it.
        let mut after_act = Chat::default();
        after_act.waiting = true;
        after_act.messages.push(('›', "hi".into()));
        after_act.progress(Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "a.rs".into(),
        });
        after_act.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        after_act.append_delta("\n\n");
        let mut ar = Renderer::default();
        let _ = ar.render(&mut after_act, size);
        after_act.progress(Progress::Calling(vec![sample_call()]));
        let _ = ar.render(&mut after_act, size);
        assert_eq!(marks(&ar, &after_act), " ›  ◆◆◆ ");
        let mut fresh = Renderer::default();
        let _ = fresh.render(&mut after_act, size);
        assert_eq!(ar.history.extra, fresh.history.extra);
    }

    fn drag_select(
        r: &mut Renderer,
        chat: &mut Chat,
        from: (usize, usize),
        to: (usize, usize),
    ) -> Option<String> {
        chat.input(
            format!(
                "\x1b[<0;{};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m",
                from.0,
                from.1 + 1,
                to.0,
                to.1 + 1,
                to.0,
                to.1 + 1
            )
            .as_bytes(),
        );
        let exec_copy = r.exec_input(chat);
        let message = r.copy_target(chat);
        let command = chat
            .workspace
            .as_mut()
            .and_then(|p| p.background.detail.as_mut())
            .and_then(|d| std::mem::take(&mut d.copy_requested).then(|| d.command.clone()));
        assert!(exec_copy.is_none() && message.is_none() && command.is_none());
        r.selection_input(chat, false)
    }

    #[test]
    fn composer_selection_is_bounded_and_click_still_moves_caret() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let size = (30, 20);
        chat.input(b"alpha beta gamma\nsecond");
        r.render(&mut chat, size);
        let top = chat.composer.area.start;
        let text_col = TEXT_COL + chat.composer.inset;

        // Click without drag moves caret and copies nothing.
        chat.input(
            format!(
                "\x1b[<0;{text_col};{}M\x1b[<0;{text_col};{}m",
                top + 1,
                top + 1
            )
            .as_bytes(),
        );
        assert!(r.selection_input(&mut chat, false).is_none());
        assert_eq!(chat.cursor, 0);

        // Dragging above composer clamps strictly to start of composer draft (cell-inclusive).
        let text = drag_select(&mut r, &mut chat, (text_col + 5, top + 1), (1, 0));
        assert_eq!(text.as_deref(), Some("alpha beta gamma\nsecond"));
        let sel_style = selection::selection_style(r.shimmer_style);
        let highlighted = r.render(&mut chat, size);
        assert!(highlighted.contains(sel_style));

        // Typing clears the active selection.
        chat.input(b"!");
        assert!(r.selection_input(&mut chat, false).is_none());
        assert!(r.selection.is_none());
    }

    #[test]
    fn message_selection_is_bounded_per_bubble_and_preserves_copy_icon() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let size = (44, 24);
        chat.messages.push(('›', "user prompt".into()));
        chat.messages.push((
            '●',
            "first answer sentence that wraps across lines cleanly".into(),
        ));
        chat.messages.push(('●', "second message".into()));
        r.render(&mut chat, size);

        // Find the first screen row of Message(1) and drag downward into Message(2).
        let msg1_span = r
            .selection_map
            .hit(TEXT_COL + r.viewport.gutter, {
                (0..r.viewport.height)
                    .find(|&row| {
                        matches!(
                            r.selection_map.hit(TEXT_COL + r.viewport.gutter, row),
                            Some((selection::RegionId::Message(1), _))
                        )
                    })
                    .unwrap()
            })
            .unwrap();
        assert_eq!(msg1_span.0, selection::RegionId::Message(1));
        let msg1_row = (0..r.viewport.height)
            .find(|&row| {
                matches!(
                    r.selection_map.hit(TEXT_COL + r.viewport.gutter, row),
                    Some((selection::RegionId::Message(1), _))
                )
            })
            .unwrap();
        let gutter = r.viewport.gutter;
        let height = r.viewport.height;
        let sel_style = selection::selection_style(r.shimmer_style);
        let text = drag_select(
            &mut r,
            &mut chat,
            (TEXT_COL + gutter, msg1_row),
            (40, height - 1),
        );
        assert_eq!(
            text.as_deref(),
            Some("first answer sentence that wraps across lines cleanly")
        );
        let frame = r.render(&mut chat, size);
        assert!(frame.contains(sel_style));

        // Copy icon click still resolves copy_target and skips selection.
        let col = copy_column(size.0 - 2 * r.viewport.gutter).unwrap() + r.viewport.gutter;
        chat.input(
            format!(
                "\x1b[<0;{col};{}M\x1b[<0;{col};{}m",
                msg1_row + 1,
                msg1_row + 1
            )
            .as_bytes(),
        );
        assert_eq!(r.copy_target(&mut chat), Some(1));
        assert!(r.selection_input(&mut chat, true).is_none());
    }

    #[test]
    fn footer_selection_covers_left_right_and_short_terminal() {
        let mut chat = Chat::default();
        chat.status = Some("(openai) gpt-5".into());
        chat.effort = Some("high".into());
        chat.context_window = Some(200_000);
        chat.totals.input = Some(1000);
        chat.totals.output = Some(200);
        chat.totals.last_input = Some(50_000);
        let mut r = Renderer::default();
        let size = (90, 20);
        r.render(&mut chat, size);
        let row0 = chat.composer.footer_area.start;
        let row1 = row0 + 1;
        assert!(r.selection_map.contains_region(selection::RegionId::Footer));

        // Dragging across both footer lines selects both groups and stays out of composer.
        let text = drag_select(&mut r, &mut chat, (3, row0), (88, row1));
        let copied = text.unwrap();
        assert!(copied.contains("(openai) gpt-5"), "{copied:?}");
        assert!(
            copied.contains("ctx ") && copied.contains("25% / 200K"),
            "{copied:?}"
        );
        assert!(copied.contains("1.2K tokens"), "{copied:?}");
        let sel_style = selection::selection_style(r.shimmer_style);
        assert!(r.render(&mut chat, size).contains(sel_style));

        // Short terminal where footer sits right beside composer.
        let short = (60, 8);
        r.render(&mut chat, short);
        let footer_row = chat.composer.footer_area.start;
        assert!(footer_row >= chat.composer.area.end);
        let short_text = drag_select(&mut r, &mut chat, (3, footer_row), (25, footer_row));
        assert!(
            short_text.as_deref().is_some_and(|t| t.contains("gpt-5")),
            "{short_text:?}"
        );
    }

    #[test]
    fn composer_highlights_shell_prefix_and_updates_hints_while_waiting_or_running() {
        let mut chat = Chat::default();
        chat.status = Some("model".into());
        chat.waiting = true;
        let mut r = Renderer::default();
        r.set_color_level(shimmer::ColorLevel::TrueColor);
        r.set_background([0; 3]);
        let size = (90, 20);
        chat.input(b"!git status");
        let frame = r.render(&mut chat, size);
        assert!(frame.contains(&format!("{SHELL}!{COMPOSER_SURFACE}git status")));
        assert!(!frame.contains(&format!("{COMMAND}!")));
        assert!(frame.contains("Enter run shell · Esc stop · Ctrl+J newline"));

        chat.draft.clear();
        chat.cursor = 0;
        chat.input(b"!sleep 5\r");
        let running_frame = r.render(&mut chat, size);
        assert!(running_frame.contains("Esc stop shell"));
        assert_eq!(running_frame.matches('⧉').count(), 0);
        assert!(running_frame.contains("Running…"));

        // Clear draft after shell stops; ChromeCache must refresh the hint.
        chat.input(b"\x1b");
        chat.expire_escape();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while chat.has_running_shell() {
            assert!(std::time::Instant::now() < deadline);
            chat.tick();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let stopped_frame = r.render(&mut chat, size);
        assert!(!stopped_frame.contains("Esc stop shell"));
        assert!(stopped_frame.contains("Stopped"));
        assert_eq!(stopped_frame.matches('⧉').count(), 1);
    }

    #[test]
    fn renders_shell_states_and_refreshes_dirty_entry_after_later_message() {
        let mut chat = Chat::default();
        chat.messages.push(('$', "true\n(no output)".into()));
        chat.messages
            .push(('$', "false\nExited with status 1".into()));
        chat.input(b"!sleep 0.05 && echo done-value && echo extra-line\r");
        chat.messages.push(('●', "later reply".into()));
        let mut r = Renderer::default();
        let size = (80, 24);
        let initial = crate::team::strip_ansi(r.render(&mut chat, size));
        assert!(initial.contains("true"));
        assert!(initial.contains("(no output)"));
        assert!(initial.contains("Exited with status 1"));
        assert!(initial.contains("Running…"));
        assert!(initial.contains("later reply"));

        // Wait for the shell job to complete after a later message was already appended.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while chat.has_running_shell() {
            assert!(std::time::Instant::now() < deadline);
            chat.tick();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let updated = crate::team::strip_ansi(r.render(&mut chat, size));
        assert!(updated.contains("done-value"), "{updated}");
        assert!(updated.contains("extra-line"), "{updated}");
        assert!(!updated.contains("Running…"), "{updated}");
        assert!(updated.contains("later reply"), "{updated}");
    }

    fn write_solid_png(path: &Path, width: u32, height: u32) {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 160, 220, 255]));
        image::DynamicImage::ImageRgba8(img)
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    fn decode_for_test(path: &Path) -> images::decode::DecodedImage {
        images::decode::ImageFile::at(path)
            .unwrap()
            .read_decoded()
            .unwrap()
    }

    #[test]
    fn relative_image_reads_remain_clickable_after_switching_chats() {
        use crate::llm::Progress;
        let dir = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.root = dir.path().to_owned();
        chat.workspace = Some(crate::chat::workspace::Workspace::new(chat.root.clone()));
        chat.switch_chat(crate::storage::SessionDir::pending(
            dir.path(),
            chrono::Local::now().date_naive(),
        ))
        .unwrap();
        assert_eq!(chat.root, dir.path());
        let paths = ["docs/screenshots/chat.png", "docs/screenshots/empty.png"];
        for path in paths {
            chat.progress(Progress::Started {
                name: "read".into(),
                target: path.into(),
                edit_ops: None,
            });
            chat.progress(Progress::Finished {
                error: None,
                name: Some("read_image"),
                target: None,
            });
        }
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, (192, 36));
        let header = chat.workspace.as_ref().unwrap().layout.header;
        // Expand the completed group, just as a user would after resuming.
        let first = renderer
            .viewport
            .height
            .saturating_sub(renderer.viewport.total);
        let group = (first..renderer.viewport.height)
            .find(|row| {
                matches!(
                    renderer.history.activity_at(&chat, row - first),
                    Some((_, _, activity::Row::Header))
                )
            })
            .unwrap();
        chat.input(format!("\x1b[<0;8;{}M", group + header + 1).as_bytes());
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, (192, 36));
        assert_eq!(renderer.links.len(), paths.len());
        for (hit, path) in renderer.links.iter().zip(paths) {
            let x = hit.columns.start;
            let y = hit.row + header + 1;
            chat.input(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
            let (col, row) = chat.link_click.take().unwrap();
            assert_eq!(
                renderer.link_at(col, row),
                Some(&LinkTarget::Image(dir.path().join(path)))
            );
        }
    }
    #[test]
    fn read_image_path_keeps_its_full_click_target_after_resize() {
        use crate::llm::Progress;
        let mut chat = Chat::default();
        chat.root = std::env::temp_dir().join("work/launch");
        chat.waiting = true;
        let path = "../images/a long directory/画 面 #2.png";
        let expected = LinkTarget::Image(
            std::env::temp_dir().join("work/images/a long directory/画 面 #2.png"),
        );
        let mut renderer = Renderer::default();
        for (target, name) in [("plain.png", None), (path, Some("read_image"))] {
            chat.progress(Progress::Started {
                name: "read".into(),
                target: target.into(),
                edit_ops: None,
            });
            renderer.render(&mut chat, (90, 24));
            assert!(renderer.links.is_empty());
            chat.progress(Progress::Finished {
                error: None,
                name,
                target: None,
            });
        }
        for cols in [90, 28, 96] {
            renderer.render(&mut chat, (cols, 24));
            assert_eq!(renderer.links.len(), 1);
            let hit = &renderer.links[0];
            let start = renderer.viewport.gutter + TEXT_COL + "Read ".width();
            let shown = compact(path, renderer.history.width - "Read ".width());
            assert!(renderer.frame.contains(&format!("\x1b[4m{shown}")));
            assert_eq!(hit.columns, start..start + shown.width());
            assert_eq!(renderer.link_at(start - 1, hit.row), None);
            assert_eq!(renderer.link_at(hit.columns.end, hit.row), None);
            for code in [0, 16] {
                chat.input(format!("\x1b[<{code};{start};{}M", hit.row + 1).as_bytes());
                let (col, row) = chat.link_click.take().unwrap();
                assert_eq!(renderer.link_at(col, row), Some(&expected));
            }
        }
    }

    #[test]
    fn markdown_image_is_clickable_without_graphics_and_emits_no_graphics_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        write_solid_png(&img_path, 64, 32);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.messages
            .push(('●', "Result:\n\n![Shot](shot.png)".into()));
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (80, 24));
        assert!(!frame.contains("\x1b_G"));
        assert!(!frame.contains("\x1bP9;1;0q"));
        let hit = r
            .links
            .iter()
            .find(|l| l.target == LinkTarget::Image(img_path.clone()))
            .expect("expected clickable image link");
        assert_eq!(
            r.link_at(hit.columns.start, hit.row),
            Some(&LinkTarget::Image(img_path))
        );
    }

    #[test]
    fn kitty_inline_image_renders_clips_opens_overlay_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("banner.png");
        write_solid_png(&img_path, 160, 96);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.messages.push(('●', "![Banner](banner.png)".into()));

        let mut r = Renderer::default();
        let kitty = images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        };
        r.set_graphics(Some(kitty));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let frame = r.render(&mut chat, (80, 24));
        assert!(frame.contains("\x1b_Ga=T,"), "expected Kitty upload");
        assert!(r.history.image_layouts.contains_key(&0));
        let hit = r
            .links
            .iter()
            .find(|l| l.target == LinkTarget::Image(img_path.clone()))
            .expect("expected clickable inline image region");
        assert_eq!(
            r.link_at(hit.columns.start, hit.row),
            Some(&LinkTarget::Image(img_path.clone()))
        );

        // Shimmer tick does not delete or re-upload the image.
        r.set_shimmer_tick(1);
        let tick_frame = r.render(&mut chat, (80, 24));
        assert!(!tick_frame.contains("a=d,d=I,"));

        // Opening the overlay replaces the inline placement with the overlay placement.
        chat.open_image_overlay(img_path);
        let overlay_frame = r.render(&mut chat, (80, 24));
        assert!(overlay_frame.contains("banner.png"));
        assert!(overlay_frame.contains("\x1b_Ga=T,"));
        assert!(r.poll_images());
        assert_eq!(r.render(&mut chat, (80, 24)), "\x1b[?25l");
        assert!(!r.poll_images());
        assert!(r.render(&mut chat, (80, 24)).is_empty());

        // Closing the overlay restores the transcript and its inline image.
        chat.close_image_overlay();
        let restored = r.render(&mut chat, (80, 24));
        assert!(restored.contains("\x1b_Ga=T,"));

        // Scrolling far down deletes offscreen Kitty image IDs.
        for i in 0..30 {
            chat.messages.push(('●', format!("line {i}")));
        }
        chat.scroll.push(Scroll::Bottom);
        let scrolled = r.render(&mut chat, (80, 12));
        assert!(
            scrolled.contains("a=d,d=I,"),
            "expected offscreen image delete"
        );
    }

    fn image_chat(dir: &Path, text: &str) -> Chat {
        let mut chat = Chat::default();
        chat.root = dir.to_path_buf();
        chat.messages.push(('›', "inspect this".into()));
        chat.messages.push(('●', text.into()));
        chat
    }

    #[test]
    fn streaming_deltas_restore_kitty_images_after_each_repaint() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        write_solid_png(&img_path, 160, 96);
        let mut chat = image_chat(dir.path(), "![Shot](shot.png)");

        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let first = r.render(&mut chat, (80, 24));
        assert!(first.contains("\x1b_Ga=T,"), "expected initial upload");

        // Each delta repaints the transcript, so the placement must be restored on
        // the repainted cells while the uploaded pixels stay in the terminal.
        for delta in ["Stream", "ing a", " reply\n", "with more text"] {
            chat.append_delta(delta);
            let frame = r.render(&mut chat, (80, 24));
            assert!(
                frame.contains("a=p,"),
                "expected in-place restore after {delta:?}: {frame:?}"
            );
            assert!(
                !frame.contains("\x1b_Ga=T,"),
                "unexpected re-upload after {delta:?}"
            );
        }
    }

    #[test]
    fn streaming_deltas_repaint_tmux_virtual_placeholders_without_reupload() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        write_solid_png(&img_path, 160, 96);
        let mut chat = image_chat(dir.path(), "![Shot](shot.png)");

        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: Some(0x80_0000),
            tmux_passthrough: true,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let first = r.render(&mut chat, (80, 24));
        assert!(
            first.contains("\x1bPtmux;\x1b\x1b_Ga=T,"),
            "expected passthrough upload"
        );
        assert!(first.contains('\u{10eeee}'), "expected placeholder cells");

        // Streamed text repaints the cells that carried the placeholders, so the
        // glyphs come back without resending the image through tmux passthrough.
        for delta in ["Stream", "ing a", " reply"] {
            chat.append_delta(delta);
            let frame = r.render(&mut chat, (80, 24));
            assert!(
                frame.contains('\u{10eeee}'),
                "expected placeholder repaint after {delta:?}"
            );
            assert!(
                !frame.contains("a=T,"),
                "unexpected image re-upload after {delta:?}"
            );
        }
    }

    #[test]
    fn sixel_requires_cell_size_and_clears_when_removed() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("sixel.png");
        write_solid_png(&img_path, 80, 40);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.messages.push(('●', "![Sixel](sixel.png)".into()));

        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Sixel,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: false,
        }));
        assert!(!r.inline_images_supported());
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));
        let no_size = r.render(&mut chat, (80, 24));
        assert!(!no_size.contains("\x1bP9;1;0q"));

        r.set_cell_size(Some((8, 16)));
        assert!(r.inline_images_supported());
        let with_size = r.render(&mut chat, (80, 24));
        assert!(with_size.contains("\x1bP9;1;0q"));

        chat.messages.clear();
        chat.transcript_epoch += 1;
        let cleared = r.render(&mut chat, (80, 24));
        assert!(!cleared.contains("\x1bP9;1;0q"));
    }

    #[test]
    fn workspace_header_keeps_inline_image_stable_and_repaints_after_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("ws.png");
        write_solid_png(&img_path, 160, 80);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.workspace = Some(crate::chat::workspace::Workspace::new(
            dir.path().to_path_buf(),
        ));
        chat.messages.push(('●', "![Workspace](ws.png)".into()));

        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let first = r.render(&mut chat, (80, 24));
        assert!(first.contains("NEXI"), "expected workspace header");
        assert!(
            first.contains("\x1b_Ga=T,"),
            "expected initial Kitty upload"
        );
        let base_y = r.desired_images[0].y;

        // Typing in the composer must not drift desired_images or emit move/re-upload sequences.
        for ch in [b"a", b"b", b"c"] {
            chat.input(ch);
            let typed = r.render(&mut chat, (80, 24));
            assert!(
                !typed.contains("\x1b_Ga=T,"),
                "unexpected re-upload: {typed:?}"
            );
            assert!(!typed.contains("a=p,"), "unexpected move: {typed:?}");
            assert_eq!(r.desired_images[0].y, base_y);
        }

        // Opening and closing the overlay must repaint the workspace header and restore the image.
        chat.open_image_overlay(img_path);
        let overlay = r.render(&mut chat, (80, 24));
        assert!(overlay.contains("ws.png"));

        chat.close_image_overlay();
        let restored = r.render(&mut chat, (80, 24));
        assert!(
            restored.contains("NEXI"),
            "expected workspace header repainted after closing overlay"
        );
        assert!(
            restored.contains("\x1b_Ga=T,"),
            "expected inline Kitty image restored after closing overlay"
        );
    }

    #[test]
    fn idle_tmux_overlay_refreshes_placeholders_once_without_reuploading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.png");
        write_solid_png(&path, 160, 80);
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: Some(0x80_0000),
            tmux_passthrough: true,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(path.clone(), decode_for_test(&path));
        chat.open_image_overlay(path);
        let size = (80, 24);
        assert!(r.render(&mut chat, size).contains("_Ga=T,"));
        assert!(r.images_busy());
        assert!(r.poll_images());
        let refresh = r.render(&mut chat, size);
        assert!(refresh.contains('\u{10eeee}'));
        assert!(!refresh.contains("_Ga=T,"));
        assert!(!r.images_busy());
        assert!(!r.poll_images());
        assert!(r.render(&mut chat, size).is_empty());
    }
    #[test]
    fn streaming_animation_with_composer_or_footer_updates_keeps_pasted_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        write_solid_png(&path, 160, 80);
        let mut chat = Chat::default();
        chat.workspace = Some(crate::chat::workspace::Workspace::new(
            dir.path().to_owned(),
        ));
        chat.attach_image(1, path.clone());
        chat.input(b"\r");
        chat.waiting = true;
        chat.progress(crate::llm::Progress::Started {
            name: "exec".into(),
            target: "pwd".into(),
            edit_ops: None,
        });
        let mut renderer = Renderer::default();
        renderer.set_color_level(shimmer::ColorLevel::TrueColor);
        renderer.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        renderer.set_cell_size(Some((8, 16)));
        renderer
            .image_cache
            .insert_for_test(path.clone(), decode_for_test(&path));
        let size = (150, 36);
        renderer.render(&mut chat, size);
        let initial = renderer.desired_images.clone();
        assert_eq!(initial.len(), 1);
        for tick in 1..=3 {
            renderer.set_shimmer_tick(tick);
            match tick {
                1 => chat.status = Some("updated model".into()),
                2 => {
                    chat.input(b"steer");
                }
                _ => {}
            }
            let frame = renderer.render(&mut chat, size);
            assert!(
                !frame.contains("\x1b_G"),
                "unexpected graphics update at tick {tick}"
            );
            assert!(renderer.desired_images == initial);
        }
    }

    #[test]
    fn pasted_user_image_renders_cohesive_card_with_bottom_bubble_padding() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("pasted.png");
        write_solid_png(&img_path, 1200, 800);

        let mut chat = Chat::default();
        chat.attach_image(1, img_path.clone());
        chat.input(b"\r");

        let mut r = Renderer::default();
        r.set_background([18, 20, 26]);
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let frame = r.render(&mut chat, (80, 44));
        assert!(
            frame.contains("[#image 1]"),
            "expected prompt attachment token"
        );
        assert!(frame.contains("#image 1"), "expected card header label");
        assert!(
            frame.contains("PNG · 1200 × 800"),
            "expected card metadata in frame"
        );

        let layout = r
            .history
            .image_layouts
            .get(&0)
            .expect("expected pasted image layout");
        assert!(matches!(layout.rows[0], MessageImageRow::Text { .. }));
        assert!(matches!(layout.rows[1], MessageImageRow::Spacer));
        assert!(matches!(
            layout.rows[2],
            MessageImageRow::CardPad { slot: 0 }
        ));
        assert!(matches!(
            layout.rows[3],
            MessageImageRow::CardHeader { slot: 0 }
        ));
        assert!(matches!(
            layout.rows[4],
            MessageImageRow::CardPad { slot: 0 }
        ));
        assert!(matches!(
            layout.rows[5],
            MessageImageRow::Image {
                slot: 0,
                image_row: 0
            }
        ));
        assert!(matches!(
            layout.rows.last(),
            Some(MessageImageRow::CardPad { slot: 0 })
        ));

        // User bubble must end on a surface-painted bottom padding row, not usize::MAX.
        let total = r.history.indexed + r.history.extra.len();
        let last_start = r.history.start(total - 1);
        assert_eq!(last_start, (0, layout.rows.len() + 1));
        assert!(!r.history.last_row_blank_on_base(&chat));

        // Card header and prompt token are both clickable Image links.
        let hits: Vec<_> = r
            .links
            .iter()
            .filter(|l| l.target == LinkTarget::Image(img_path.clone()))
            .collect();
        assert!(hits.len() >= 4, "expected prompt + card + image hitboxes");

        // Image placement is inset inside the dark card (pad_x = 2) and centered.
        let placement = &r.desired_images[0];
        let card = layout.slots[0].card.as_ref().unwrap();
        let inner_w = card.card_width.saturating_sub(2 * card.pad_x);
        let expected_offset =
            card.pad_x + inner_w.saturating_sub(usize::from(layout.slots[0].columns)) / 2;
        assert_eq!(
            placement.x,
            (r.viewport.gutter + TEXT_COL + expected_offset).saturating_sub(1)
        );
        assert!(
            placement.y > hits[0].row + 2,
            "expected image below prompt, spacer, card pad, and card header"
        );

        // Rail fallback without tinted background (Ansi16/NoColor mode).
        let mut fallback = Renderer::default();
        fallback.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        fallback.set_cell_size(Some((8, 16)));
        fallback
            .image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));
        let rail_frame = fallback.render(&mut chat, (80, 44));
        assert!(rail_frame.contains('│'), "expected left rail fallback");
        assert!(rail_frame.contains("#image 1"));
        let expected_target = LinkTarget::Image(img_path);
        assert!(fallback.links.iter().any(|l| l.target == expected_target));
    }

    #[test]
    fn multiline_pasted_images_separate_following_text_with_spacer() {
        let dir = tempfile::tempdir().unwrap();
        let img1 = dir.path().join("first.png");
        let img2 = dir.path().join("second.png");
        write_solid_png(&img1, 160, 80);
        write_solid_png(&img2, 160, 80);

        let setup_renderer = |p1: &Path, p2: &Path| {
            let mut r = Renderer::default();
            r.set_background([18, 20, 26]);
            r.set_graphics(Some(images::TerminalGraphics {
                protocol: images::ImageProtocol::Kitty,
                virtual_image_base: None,
                tmux_passthrough: false,
                retains_image_data: true,
            }));
            r.set_cell_size(Some((8, 16)));
            r.image_cache
                .insert_for_test(p1.to_path_buf(), decode_for_test(p1));
            r.image_cache
                .insert_for_test(p2.to_path_buf(), decode_for_test(p2));
            r
        };

        // Single newline: Spacer must separate first card's bottom CardPad from next Text line.
        let mut chat = Chat::default();
        chat.input(b"first: ");
        chat.attach_image(1, img1.clone());
        chat.input(b"\nsecond: ");
        chat.attach_image(2, img2.clone());
        chat.input(b"\r");
        let mut r = setup_renderer(&img1, &img2);
        r.render(&mut chat, (80, 40));

        let rows = &r.history.image_layouts.get(&0).unwrap().rows;
        let first_card_end = rows
            .iter()
            .rposition(|row| matches!(row, MessageImageRow::CardPad { slot: 0 }))
            .expect("expected first card closing pad");
        assert!(
            matches!(rows.get(first_card_end + 1), Some(MessageImageRow::Spacer)),
            "expected Spacer after first card, got {:?}",
            rows.get(first_card_end + 1)
        );
        assert!(
            matches!(
                rows.get(first_card_end + 2),
                Some(MessageImageRow::Text { .. })
            ),
            "expected second line Text after Spacer, got {:?}",
            rows.get(first_card_end + 2)
        );
        assert!(
            matches!(rows.get(first_card_end + 3), Some(MessageImageRow::Spacer)),
            "expected Spacer before second card, got {:?}",
            rows.get(first_card_end + 3)
        );
        assert!(matches!(
            rows.get(first_card_end + 4),
            Some(MessageImageRow::CardPad { slot: 1 })
        ));
        assert!(matches!(
            rows.get(first_card_end + 5),
            Some(MessageImageRow::CardHeader { slot: 1 })
        ));

        // Explicit blank line (\n\n): no duplicate consecutive Spacer rows.
        let mut chat_blank = Chat::default();
        chat_blank.input(b"first: ");
        chat_blank.attach_image(1, img1.clone());
        chat_blank.input(b"\n\nsecond: ");
        chat_blank.attach_image(2, img2.clone());
        chat_blank.input(b"\r");
        let mut r_blank = setup_renderer(&img1, &img2);
        r_blank.render(&mut chat_blank, (80, 40));
        let rows_blank = &r_blank.history.image_layouts.get(&0).unwrap().rows;
        assert!(
            !rows_blank
                .windows(2)
                .any(|w| matches!(w, [MessageImageRow::Spacer, MessageImageRow::Spacer])),
            "unexpected consecutive Spacer rows: {rows_blank:?}"
        );
        let first_end_blank = rows_blank
            .iter()
            .rposition(|row| matches!(row, MessageImageRow::CardPad { slot: 0 }))
            .expect("expected first card closing pad");
        assert!(
            matches!(
                rows_blank.get(first_end_blank + 1),
                Some(MessageImageRow::Text { .. })
            ),
            "expected blank Text row right after first card, got {:?}",
            rows_blank.get(first_end_blank + 1)
        );
    }

    fn drain_images(r: &mut Renderer, chat: &mut Chat, size: (usize, usize), max_iters: usize) {
        let _ = r.render(chat, size);
        let mut completed = false;
        for _ in 0..max_iters {
            if r.poll_images() {
                let _ = r.render(chat, size);
            }
            if !r.images_busy() {
                completed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            completed,
            "image cache failed to settle within {max_iters} iterations"
        );
    }

    #[test]
    fn more_than_32_images_stabilizes_without_eviction_thrash() {
        let dir = tempfile::tempdir().unwrap();
        let total = 40usize;
        let paths: Vec<PathBuf> = (0..total)
            .map(|i| {
                let path = dir.path().join(format!("shot_{i:02}.png"));
                write_solid_png(&path, 160, 80);
                path
            })
            .collect();

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.workspace = Some(crate::chat::workspace::Workspace::new(
            dir.path().to_path_buf(),
        ));
        for (i, path) in paths[..total - 2].iter().enumerate() {
            chat.attach_image(i + 1, path.clone());
            chat.input(b"\r");
        }
        // Final user message with two pasted images, mirroring the bug report.
        chat.input(b"alignmentnya masih jelek ");
        chat.attach_image(total - 1, paths[total - 2].clone());
        chat.attach_image(total, paths[total - 1].clone());
        chat.input(b"\r");
        chat.messages.push(('●', "Reply after screenshots.".into()));

        let mut r = Renderer::default();
        r.set_background([18, 20, 26]);
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        let size = (120, 36);

        drain_images(&mut r, &mut chat, size, 1000);
        assert_eq!(r.history.image_layouts.len(), total - 1);
        let pair_msg_id = total - 2;
        assert_eq!(
            r.history
                .image_layouts
                .get(&pair_msg_id)
                .unwrap()
                .slots
                .len(),
            2
        );
        let steady_desired = r.desired_images.clone();
        assert!(!steady_desired.is_empty());
        let steady_total = r.viewport.total;

        // Idle renders must stay settled and keep layout and placements intact.
        for _ in 0..5 {
            assert!(!r.poll_images());
            let frame = r.render(&mut chat, size);
            assert!(!frame.contains("\x1b[2J"));
            assert_eq!(r.history.image_layouts.len(), total - 1);
            assert_eq!(r.viewport.total, steady_total);
            assert!(r.desired_images == steady_desired);
        }

        // Scrolling up and back down keeps every layout entry and settles again.
        chat.scroll.push(Scroll::Top);
        drain_images(&mut r, &mut chat, size, 500);
        assert_eq!(r.history.image_layouts.len(), total - 1);
        assert_eq!(r.viewport.total, steady_total);
        assert!(!r.images_busy());

        chat.scroll.push(Scroll::Bottom);
        drain_images(&mut r, &mut chat, size, 500);
        assert_eq!(r.history.image_layouts.len(), total - 1);
        assert_eq!(r.viewport.total, steady_total);
        assert!(r.desired_images == steady_desired);
    }

    #[test]
    fn poll_images_does_not_clear_screen_or_reupload_existing_image() {
        let dir = tempfile::tempdir().unwrap();
        let img1 = dir.path().join("one.png");
        let img2 = dir.path().join("two.png");
        write_solid_png(&img1, 160, 80);
        write_solid_png(&img2, 160, 80);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.attach_image(1, img1.clone());
        chat.input(b"\r");

        let mut r = Renderer::default();
        r.set_background([18, 20, 26]);
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        let size = (100, 40);

        drain_images(&mut r, &mut chat, size, 500);
        assert_eq!(r.desired_images.len(), 1);
        let first_id = r.image_layer.has_retained();
        assert!(first_id);

        // Append a second image and observe every frame emitted while it loads.
        chat.attach_image(2, img2);
        chat.input(b"\r");
        let first_frame = r.render(&mut chat, size).to_owned();
        assert!(
            !first_frame.contains("\x1b[2J"),
            "appending a second image must not clear the screen"
        );
        let mut saw_second_upload = false;
        for _ in 0..500 {
            if r.poll_images() {
                let frame = r.render(&mut chat, size);
                assert!(
                    !frame.contains("\x1b[2J"),
                    "poll_images completion must not clear the screen"
                );
                let uploads = frame.matches("\x1b_Ga=T,").count();
                assert!(
                    uploads <= 1,
                    "must not re-upload existing image alongside new image (uploads={uploads})"
                );
                if uploads == 1 {
                    saw_second_upload = true;
                }
            }
            if !r.images_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            saw_second_upload,
            "expected new image to upload once decoded"
        );
        assert_eq!(r.desired_images.len(), 2);
    }

    #[test]
    fn standalone_markdown_image_in_padded_mode_has_single_placement() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("banner.png");
        write_solid_png(&img_path, 160, 96);

        let mut chat = Chat::default();
        chat.root = dir.path().to_path_buf();
        chat.messages.push(('●', "![Banner](banner.png)".into()));

        let mut r = Renderer::default();
        r.set_graphics(Some(images::TerminalGraphics {
            protocol: images::ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        }));
        r.set_cell_size(Some((8, 16)));
        r.image_cache
            .insert_for_test(img_path.clone(), decode_for_test(&img_path));

        let frame = r.render(&mut chat, (80, 24));
        let uploads = frame.matches("\x1b_Ga=T,").count();
        assert!(r.history.padded, "expected padded mode at 80x24");
        assert_eq!(
            r.desired_images.len(),
            1,
            "standalone markdown image must not duplicate row 0 onto padding row"
        );
        assert_eq!(uploads, 1, "expected exactly one Kitty upload");
    }
}
