//! Modal overlay viewer for clicked inline images.

use super::{
    images::{ImagePlacement, ImageProtocol, TerminalGraphics, decode::ImageCache},
    shimmer,
};
use crate::chat::{Chat, OverlayButtonState, OverlayTarget, clean};
use crate::wizard::fit;
use std::fmt::Write as _;
use std::path::Path;
use unicode_width::UnicodeWidthStr;

const BRAND_BADGE: &str = " NEXI ";
const CLOSE_LABEL: &str = " × ";
const OPEN_LABEL: &str = " Open ";

pub(super) struct OverlayOutput {
    pub text: String,
    pub placement: Option<ImagePlacement>,
}

struct Palette {
    filled: bool,
    backdrop: &'static str,
    surface: &'static str,
    canvas: &'static str,
    brand: &'static str,
    title: &'static str,
    meta: &'static str,
    accent: &'static str,
    ok: &'static str,
    err: &'static str,
    open_idle: &'static str,
    open_hover: &'static str,
    open_pressed: &'static str,
    close_idle: &'static str,
    close_hover: &'static str,
    close_pressed: &'static str,
}

impl Palette {
    fn for_level(level: shimmer::ColorLevel) -> Self {
        match level {
            shimmer::ColorLevel::TrueColor => Self {
                filled: true,
                backdrop: "\x1b[0;38;2;85;90;101;48;2;11;12;16m",
                surface: "\x1b[0;38;2;220;223;230;48;2;27;30;36m",
                canvas: "\x1b[0;38;2;213;219;228;48;2;18;20;26m",
                brand: "\x1b[0;1;38;2;20;22;26;48;2;234;184;84m",
                title: "\x1b[0;1;38;2;240;242;247;48;2;27;30;36m",
                meta: "\x1b[0;38;2;151;164;183;48;2;27;30;36m",
                accent: "\x1b[0;1;38;2;234;184;84m",
                ok: "\x1b[0;1;38;2;87;201;130;48;2;27;30;36m",
                err: "\x1b[0;1;38;2;235;105;105;48;2;27;30;36m",
                open_idle: "\x1b[0;1;38;2;234;184;84;48;2;40;45;55m",
                open_hover: "\x1b[0;1;38;2;20;22;26;48;2;234;184;84m",
                open_pressed: "\x1b[0;1;38;2;14;16;20;48;2;184;136;46m",
                close_idle: "\x1b[0;1;38;2;230;233;239;48;2;40;45;55m",
                close_hover: "\x1b[0;1;38;2;255;255;255;48;2;201;74;74m",
                close_pressed: "\x1b[0;1;38;2;255;255;255;48;2;143;45;45m",
            },
            shimmer::ColorLevel::Ansi256 => Self {
                filled: true,
                backdrop: "\x1b[0;38;5;240;48;5;232m",
                surface: "\x1b[0;38;5;253;48;5;235m",
                canvas: "\x1b[0;38;5;252;48;5;233m",
                brand: "\x1b[0;1;38;5;232;48;5;221m",
                title: "\x1b[0;1;38;5;255;48;5;235m",
                meta: "\x1b[0;38;5;247;48;5;235m",
                accent: "\x1b[0;1;38;5;221m",
                ok: "\x1b[0;1;38;5;78;48;5;235m",
                err: "\x1b[0;1;38;5;203;48;5;235m",
                open_idle: "\x1b[0;1;38;5;221;48;5;237m",
                open_hover: "\x1b[0;1;38;5;232;48;5;221m",
                open_pressed: "\x1b[0;1;38;5;232;48;5;178m",
                close_idle: "\x1b[0;1;38;5;255;48;5;237m",
                close_hover: "\x1b[0;1;38;5;231;48;5;160m",
                close_pressed: "\x1b[0;1;38;5;231;48;5;88m",
            },
            shimmer::ColorLevel::Ansi16 => Self {
                filled: false,
                backdrop: "\x1b[0;2m",
                surface: "\x1b[0m",
                canvas: "\x1b[0m",
                brand: "\x1b[0;1;30;43m",
                title: "\x1b[0;1m",
                meta: "\x1b[0;2m",
                accent: "\x1b[0;1;33m",
                ok: "\x1b[0;1;32m",
                err: "\x1b[0;1;31m",
                open_idle: "\x1b[0;1;33m",
                open_hover: "\x1b[0;1;30;43m",
                open_pressed: "\x1b[0;30;43m",
                close_idle: "\x1b[0;1;37m",
                close_hover: "\x1b[0;1;97;41m",
                close_pressed: "\x1b[0;37;41m",
            },
            shimmer::ColorLevel::NoColor => Self {
                filled: false,
                backdrop: "\x1b[0;2m",
                surface: "\x1b[0m",
                canvas: "\x1b[0m",
                brand: "\x1b[0;1;7m",
                title: "\x1b[0;1m",
                meta: "\x1b[0;2m",
                accent: "\x1b[0;1m",
                ok: "\x1b[0;1m",
                err: "\x1b[0;1m",
                open_idle: "\x1b[0;1m",
                open_hover: "\x1b[0;1;7m",
                open_pressed: "\x1b[0;4;7m",
                close_idle: "\x1b[0;1m",
                close_hover: "\x1b[0;1;7m",
                close_pressed: "\x1b[0;4;7m",
            },
        }
    }

    fn open_style(&self, state: OverlayButtonState) -> &'static str {
        match state {
            OverlayButtonState::Idle => self.open_idle,
            OverlayButtonState::Hovered => self.open_hover,
            OverlayButtonState::Pressed => self.open_pressed,
        }
    }

    fn close_style(&self, state: OverlayButtonState) -> &'static str {
        match state {
            OverlayButtonState::Idle => self.close_idle,
            OverlayButtonState::Hovered => self.close_hover,
            OverlayButtonState::Pressed => self.close_pressed,
        }
    }

    fn canvas_bg(&self) -> &'static str {
        if !self.filled {
            return "";
        }
        if let Some((_, bg)) = self.canvas.split_once(";48;") {
            match bg {
                "2;18;20;26m" => ";48;2;18;20;26",
                "5;233m" => ";48;5;233",
                _ => "",
            }
        } else {
            ""
        }
    }

    fn surface_bg(&self) -> &'static str {
        if !self.filled {
            return "";
        }
        if let Some((_, bg)) = self.surface.split_once(";48;") {
            match bg {
                "2;27;30;36m" => ";48;2;27;30;36",
                "5;235m" => ";48;5;235",
                _ => "",
            }
        } else {
            ""
        }
    }
}

pub(super) fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let v = bytes as f64;
    if v < KB {
        format!("{bytes} B")
    } else if v < MB {
        format!("{:.1} KB", v / KB).replace(".0 KB", " KB")
    } else {
        format!("{:.1} MB", v / MB).replace(".0 MB", " MB")
    }
}

fn display_path(path: &Path, root: &Path) -> String {
    if !root.as_os_str().is_empty()
        && let Ok(rel) = path.strip_prefix(root)
    {
        return clean(&rel.display().to_string());
    }
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return clean(&format!("~/{}", rel.display()));
    }
    clean(&path.display().to_string())
}

fn centered(row: usize, left: usize, width: usize, style: &str, well: &str, text: &str) -> String {
    let text = fit(text, width);
    let pad = width.saturating_sub(text.width()) / 2;
    format!("\x1b[{};{}H{style}{text}{well}", row + 1, left + pad + 1)
}

fn compose_on_bg(style: &str, bg_suffix: &str) -> String {
    if bg_suffix.is_empty() {
        style.to_owned()
    } else {
        let base = style.strip_suffix('m').unwrap_or(style);
        format!("{base}{bg_suffix}m")
    }
}

fn hint_parts(inner_width: usize) -> Option<Vec<(&'static str, bool)>> {
    let variants: &[(&[(&str, bool)], usize)] = &[
        (
            &[
                ("o", true),
                (" open externally · ", false),
                ("Esc", true),
                (" / ", false),
                ("q", true),
                (" close", false),
            ],
            33,
        ),
        (
            &[
                ("o", true),
                (" open · ", false),
                ("Esc", true),
                (" close", false),
            ],
            18,
        ),
        (&[("Esc", true), (" close", false)], 9),
        (&[("Esc", true)], 3),
    ];
    variants
        .iter()
        .find(|(_, w)| *w <= inner_width)
        .map(|(parts, _)| parts.to_vec())
}

pub(super) fn cols_per_row(cell_size: Option<(u32, u32)>) -> usize {
    match cell_size {
        Some((cw, ch)) if cw > 0 && ch > 0 => ((ch + cw / 2) / cw).clamp(1, 3) as usize,
        _ => 2,
    }
}

pub(super) fn draw(
    chat: &mut Chat,
    cols: usize,
    rows: usize,
    style: shimmer::ShimmerStyle,
    graphics: Option<TerminalGraphics>,
    cell_size: Option<(u32, u32)>,
    cache: &mut ImageCache,
) -> OverlayOutput {
    let Some(overlay) = chat.image_overlay.as_mut() else {
        return OverlayOutput {
            text: String::new(),
            placement: None,
        };
    };
    let path = overlay.path.clone();

    let p = Palette::for_level(style.level);
    let unit_x = cols_per_row(cell_size);
    let inset = cols >= 50 && rows >= 14;
    let (left, top, width, height) = if inset {
        let mx = unit_x;
        let my = 1usize;
        (mx, my, cols - 2 * mx, rows - 2 * my)
    } else {
        (0, 0, cols, rows)
    };
    overlay.frame_rect = Some((left, top, width, height));
    overlay.close_button = None;
    overlay.open_button = None;

    let pad_x = if p.filled { unit_x } else { 2 }.min(width.saturating_sub(2) / 2);
    let inner_left = left + pad_x;
    let inner_width = width.saturating_sub(2 * pad_x);
    let spacious_y = height >= 12;
    let canvas_top = top + if spacious_y { 3 } else { 2 };
    let canvas_bottom = (top + height).saturating_sub(if spacious_y { 3 } else { 2 });
    let mut out = String::new();

    // Paint layered solid fills in TrueColor/Ansi256 (zero box-drawing overflow),
    // or crisp outlines on the native background in Ansi16/NoColor.
    for r in 0..rows {
        let _ = write!(out, "\x1b[{};1H", r + 1);
        if !(top..top + height).contains(&r) {
            let _ = write!(out, "{}{:cols$}", p.backdrop, "");
            continue;
        }
        if left > 0 {
            let _ = write!(out, "{}{:left$}", p.backdrop, "");
        }
        if p.filled {
            if (canvas_top..canvas_bottom).contains(&r) && inner_width > 0 {
                let _ = write!(
                    out,
                    "{}{:pad_x$}{}{:inner_width$}{}{:pad_x$}",
                    p.surface, "", p.canvas, "", p.surface, ""
                );
            } else {
                let _ = write!(out, "{}{:width$}", p.surface, "");
            }
        } else if r == top {
            let inner = width.saturating_sub(2);
            let _ = write!(out, "{}╭{}╮", p.surface, "─".repeat(inner));
        } else if r + 1 == top + height {
            let inner = width.saturating_sub(2);
            let _ = write!(out, "{}╰{}╯", p.surface, "─".repeat(inner));
        } else {
            let inner = width.saturating_sub(2);
            let _ = write!(out, "{}│{:inner$}│", p.surface, "");
        }
        let right_pad = cols.saturating_sub(left + width);
        if right_pad > 0 {
            let _ = write!(out, "{}{:right_pad$}", p.backdrop, "");
        }
    }

    // Header row with Nexi brand badge, filename, metadata, and high-contrast buttons.
    if height >= 3 && inner_width > 0 {
        let header_row = top + 1;
        let mut right_used = 0usize;
        let close_start = left + width - pad_x - CLOSE_LABEL.width();
        if inner_width >= CLOSE_LABEL.width() {
            let close_style = p.close_style(overlay.button_state(OverlayTarget::Close));
            let _ = write!(
                out,
                "\x1b[{};{}H{close_style}{CLOSE_LABEL}{}",
                header_row + 1,
                close_start + 1,
                p.surface
            );
            overlay.close_button = Some((
                header_row,
                close_start + 1..close_start + 1 + CLOSE_LABEL.width(),
            ));
            right_used += CLOSE_LABEL.width();
        }
        let button_gap = if inner_width >= CLOSE_LABEL.width() + OPEN_LABEL.width() + 8 {
            2
        } else {
            1
        };
        if inner_width >= CLOSE_LABEL.width() + OPEN_LABEL.width() + button_gap + 3 {
            let open_start = close_start - button_gap - OPEN_LABEL.width();
            let open_style = p.open_style(overlay.button_state(OverlayTarget::Open));
            let _ = write!(
                out,
                "\x1b[{};{}H{open_style}{OPEN_LABEL}{}",
                header_row + 1,
                open_start + 1,
                p.surface
            );
            overlay.open_button = Some((
                header_row,
                open_start + 1..open_start + 1 + OPEN_LABEL.width(),
            ));
            right_used += button_gap + OPEN_LABEL.width();
        }

        let title_budget = inner_width.saturating_sub(right_used + usize::from(right_used > 0));
        let mut cursor_col = inner_left;
        let mut rem = title_budget;
        let accent_surface = compose_on_bg(p.accent, p.surface_bg());
        if rem >= BRAND_BADGE.width() + 6 {
            let _ = write!(
                out,
                "\x1b[{};{}H{}{BRAND_BADGE}{}  ",
                header_row + 1,
                cursor_col + 1,
                p.brand,
                p.surface
            );
            cursor_col += BRAND_BADGE.width() + 2;
            rem = rem.saturating_sub(BRAND_BADGE.width() + 2);
        } else if rem >= 4 {
            let _ = write!(
                out,
                "\x1b[{};{}H{accent_surface}› {}",
                header_row + 1,
                cursor_col + 1,
                p.surface
            );
            cursor_col += 2;
            rem = rem.saturating_sub(2);
        }

        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(clean)
            .unwrap_or_else(|| display_path(&path, &chat.root));
        let fitted_name = fit(&name, rem);
        let _ = write!(
            out,
            "\x1b[{};{}H{}{fitted_name}{}",
            header_row + 1,
            cursor_col + 1,
            p.title,
            p.surface
        );
        rem = rem.saturating_sub(fitted_name.width());
        if let Some(Ok(meta)) = cache.metadata(&path) {
            let meta_str = format!(
                "  {} · {} × {} · {}",
                meta.format_label,
                meta.source_size.0,
                meta.source_size.1,
                format_size(meta.file_bytes)
            );
            if rem >= 8 {
                let _ = write!(out, "{}{}", p.meta, fit(&meta_str, rem));
            }
        }
    }

    // Canvas area inside the deeper inset well.
    let canvas_height = canvas_bottom.saturating_sub(canvas_top);
    let mut placement = None;
    let canvas_bg = p.canvas_bg();
    let canvas_accent = compose_on_bg(p.accent, canvas_bg);
    let canvas_meta = compose_on_bg(
        p.meta.strip_prefix("\x1b[0;").map_or(p.meta, |_| {
            if p.filled {
                match style.level {
                    shimmer::ColorLevel::TrueColor => "\x1b[0;38;2;151;164;183m",
                    shimmer::ColorLevel::Ansi256 => "\x1b[0;38;5;247m",
                    _ => p.meta,
                }
            } else {
                p.meta
            }
        }),
        canvas_bg,
    );
    let canvas_err = compose_on_bg(
        match style.level {
            shimmer::ColorLevel::TrueColor => "\x1b[0;1;38;2;235;105;105m",
            shimmer::ColorLevel::Ansi256 => "\x1b[0;1;38;5;203m",
            _ => p.err,
        },
        canvas_bg,
    );

    if canvas_height > 0 && inner_width > 0 {
        let supported =
            graphics.filter(|g| g.protocol != ImageProtocol::Sixel || cell_size.is_some());
        if let Some(g) = supported {
            let img_pad_y = usize::from(canvas_height >= 6);
            let img_pad_x = if inner_width >= 20 {
                unit_x
            } else if inner_width >= 10 {
                1
            } else {
                0
            };
            let fit_width = inner_width.saturating_sub(2 * img_pad_x);
            let fit_height = canvas_height.saturating_sub(2 * img_pad_y);
            let fit_cols = fit_width.min(u16::MAX as usize) as u16;
            let fit_rows = fit_height.min(u16::MAX as usize) as u16;
            cache.request_overlay(&path, fit_cols, fit_rows, g.protocol, cell_size);
            if let Some(img) =
                cache.fitted_overlay(&path, fit_cols, fit_rows, g.protocol, cell_size)
            {
                let x = inner_left + inner_width.saturating_sub(usize::from(img.columns)) / 2;
                let y = canvas_top + canvas_height.saturating_sub(usize::from(img.rows)) / 2;
                placement = Some(ImagePlacement {
                    cols: img.columns,
                    rows: img.rows,
                    image: img,
                    x,
                    y,
                    first_row: 0,
                });
            } else if let Some(Err(err)) = cache.metadata(&path) {
                let mid = canvas_top + canvas_height / 2;
                out.push_str(&centered(
                    mid,
                    inner_left,
                    inner_width,
                    &canvas_err,
                    p.canvas,
                    "Could not load image",
                ));
                if mid + 1 < canvas_bottom {
                    out.push_str(&centered(
                        mid + 1,
                        inner_left,
                        inner_width,
                        &canvas_meta,
                        p.canvas,
                        &clean(err),
                    ));
                }
            } else {
                let mid = canvas_top + canvas_height / 2;
                out.push_str(&centered(
                    mid,
                    inner_left,
                    inner_width,
                    &canvas_meta,
                    p.canvas,
                    "Loading image…",
                ));
            }
        } else {
            let mut lines: Vec<(&str, String)> = Vec::new();
            lines.push((
                &canvas_accent,
                "Image preview unavailable in this terminal".into(),
            ));
            match cache.metadata(&path) {
                Some(Ok(meta)) => {
                    lines.push((
                        &canvas_meta,
                        format!(
                            "{} · {} × {} · {}",
                            meta.format_label,
                            meta.source_size.0,
                            meta.source_size.1,
                            format_size(meta.file_bytes)
                        ),
                    ));
                }
                Some(Err(err)) => {
                    lines.push((&canvas_err, clean(err)));
                }
                None => {}
            }
            lines.push((&canvas_meta, display_path(&path, &chat.root)));
            lines.push((&canvas_meta, "Press o to open externally".into()));
            let start = canvas_top + canvas_height.saturating_sub(lines.len()) / 2;
            for (i, (fg, text)) in lines.iter().enumerate() {
                if start + i < canvas_bottom {
                    out.push_str(&centered(
                        start + i,
                        inner_left,
                        inner_width,
                        fg,
                        p.canvas,
                        text,
                    ));
                }
            }
        }
    }

    // Footer row with status feedback (or path) and amber-accented shortcut hints.
    if height >= 4 && inner_width > 0 {
        let footer_row = top + height - 2;
        let parts = hint_parts(inner_width);
        let hint_width: usize = parts
            .as_ref()
            .map_or(0, |items| items.iter().map(|(s, _)| s.width()).sum());
        let left_budget = inner_width.saturating_sub(hint_width + usize::from(hint_width > 0) * 2);
        let (left_fg, left_text) = match &overlay.status {
            Some((msg, true)) => (p.ok, clean(msg)),
            Some((msg, false)) => (p.err, clean(msg)),
            None => (p.meta, display_path(&path, &chat.root)),
        };
        if left_budget > 0 {
            let _ = write!(
                out,
                "\x1b[{};{}H{left_fg}{}",
                footer_row + 1,
                inner_left + 1,
                fit(&left_text, left_budget)
            );
        }
        if let Some(items) = parts {
            let accent_surface = compose_on_bg(p.accent, p.surface_bg());
            let hint_col = left + width - pad_x - hint_width;
            let _ = write!(out, "\x1b[{};{}H", footer_row + 1, hint_col + 1);
            for (segment, is_key) in items {
                let seg_style = if is_key {
                    accent_surface.as_str()
                } else {
                    p.meta
                };
                let _ = write!(out, "{seg_style}{segment}");
            }
            out.push_str(p.surface);
        }
    }

    out.push_str("\x1b[0m");
    OverlayOutput {
        text: out,
        placement,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::images::decode::DecodedImage;
    use image::{DynamicImage, Rgba, RgbaImage};
    use std::path::PathBuf;

    fn sample_decoded() -> DecodedImage {
        let img = RgbaImage::from_pixel(160, 80, Rgba([10, 120, 220, 255]));
        DecodedImage {
            image: DynamicImage::ImageRgba8(img),
            source_size: (160, 80),
            format_label: "PNG",
            file_bytes: 2048,
        }
    }

    #[test]
    fn renders_truecolor_overlay_with_nexi_brand_and_no_border_overflow() {
        let mut chat = Chat::default();
        let path = PathBuf::from("/tmp/demo.png");
        chat.open_image_overlay(path.clone());
        let mut cache = ImageCache::default();
        cache.insert_for_test(path, sample_decoded());
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        };
        let out = draw(
            &mut chat,
            80,
            24,
            shimmer::ShimmerStyle {
                level: shimmer::ColorLevel::TrueColor,
                ..Default::default()
            },
            Some(graphics),
            Some((8, 16)),
            &mut cache,
        );
        assert!(out.placement.is_some());
        assert!(out.text.contains("NEXI"));
        assert!(out.text.contains("demo.png"));
        assert!(out.text.contains("PNG · 160 × 80 · 2 KB"));
        assert!(!out.text.contains('╭'));
        assert!(!out.text.contains('╮'));
        assert!(!out.text.contains('╰'));
        assert!(!out.text.contains('╯'));
        let overlay = chat.image_overlay.as_ref().unwrap();
        assert_eq!(overlay.frame_rect, Some((2, 1, 76, 22)));
        assert!(overlay.close_button.is_some());
        assert!(overlay.open_button.is_some());
    }

    #[test]
    fn button_states_produce_distinct_high_contrast_styles() {
        for level in [
            shimmer::ColorLevel::TrueColor,
            shimmer::ColorLevel::Ansi256,
            shimmer::ColorLevel::Ansi16,
            shimmer::ColorLevel::NoColor,
        ] {
            let p = Palette::for_level(level);
            let oi = p.open_style(OverlayButtonState::Idle);
            let oh = p.open_style(OverlayButtonState::Hovered);
            let op = p.open_style(OverlayButtonState::Pressed);
            assert_ne!(oi, oh);
            assert_ne!(oh, op);
            assert_ne!(oi, op);

            let ci = p.close_style(OverlayButtonState::Idle);
            let ch = p.close_style(OverlayButtonState::Hovered);
            let cp = p.close_style(OverlayButtonState::Pressed);
            assert_ne!(ci, ch);
            assert_ne!(ch, cp);
            assert_ne!(ci, cp);
        }

        let mut chat = Chat::default();
        let path = PathBuf::from("/tmp/fallback.png");
        chat.open_image_overlay(path.clone());
        let mut cache = ImageCache::default();
        cache.insert_for_test(path, sample_decoded());
        let style = shimmer::ShimmerStyle {
            level: shimmer::ColorLevel::TrueColor,
            ..Default::default()
        };

        let idle = draw(&mut chat, 80, 24, style, None, None, &mut cache);
        assert!(idle.placement.is_none());
        assert!(
            idle.text
                .contains("Image preview unavailable in this terminal")
        );
        assert!(idle.text.contains("Press o to open externally"));
        assert!(
            idle.text
                .contains("\x1b[0;1;38;2;230;233;239;48;2;40;45;55m × ")
        );

        let (close_row, close_cols) = chat
            .image_overlay
            .as_ref()
            .unwrap()
            .close_button
            .clone()
            .unwrap();
        assert!(
            chat.image_overlay
                .as_mut()
                .unwrap()
                .update_hover(close_cols.start, close_row)
        );
        let hovered = draw(&mut chat, 80, 24, style, None, None, &mut cache);
        assert!(
            hovered
                .text
                .contains("\x1b[0;1;38;2;255;255;255;48;2;201;74;74m × ")
        );

        chat.image_overlay.as_mut().unwrap().pressed = Some(OverlayTarget::Close);
        let pressed = draw(&mut chat, 80, 24, style, None, None, &mut cache);
        assert!(
            pressed
                .text
                .contains("\x1b[0;1;38;2;255;255;255;48;2;143;45;45m × ")
        );
    }

    #[test]
    fn ansi16_and_tiny_terminal_use_outline_without_fill_overflow() {
        let mut chat = Chat::default();
        chat.open_image_overlay(PathBuf::from("/tmp/tiny.png"));
        let mut cache = ImageCache::default();
        let out = draw(
            &mut chat,
            40,
            10,
            shimmer::ShimmerStyle {
                level: shimmer::ColorLevel::Ansi16,
                ..Default::default()
            },
            None,
            None,
            &mut cache,
        );
        assert!(out.placement.is_none());
        assert!(out.text.contains('╭'));
        assert!(out.text.contains('╯'));
        assert_eq!(
            chat.image_overlay.as_ref().unwrap().frame_rect,
            Some((0, 0, 40, 10))
        );
    }

    #[test]
    fn large_photo_keeps_balanced_margins_and_bar_breathing_room() {
        assert_eq!(cols_per_row(Some((8, 16))), 2);
        assert_eq!(cols_per_row(Some((10, 22))), 2);
        assert_eq!(cols_per_row(Some((8, 20))), 3);
        assert_eq!(cols_per_row(None), 2);

        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        };
        let style = shimmer::ShimmerStyle {
            level: shimmer::ColorLevel::TrueColor,
            ..Default::default()
        };
        for (cols, rows) in [(80usize, 24usize), (160usize, 40usize)] {
            let mut chat = Chat::default();
            let path = PathBuf::from("/tmp/smoke-test-image-2.jpg");
            chat.open_image_overlay(path.clone());
            let mut cache = ImageCache::default();
            let img = RgbaImage::from_pixel(2070, 1380, Rgba([40, 90, 160, 255]));
            cache.insert_for_test(
                path,
                DecodedImage {
                    image: DynamicImage::ImageRgba8(img),
                    source_size: (2070, 1380),
                    format_label: "JPEG",
                    file_bytes: 538_624,
                },
            );
            let out = draw(
                &mut chat,
                cols,
                rows,
                style,
                Some(graphics),
                Some((8, 16)),
                &mut cache,
            );
            let placement = out.placement.expect("expected placement");
            let overlay = chat.image_overlay.as_ref().unwrap();
            let (left, top, width, height) = overlay.frame_rect.unwrap();
            let pad_x = 2usize;
            let inner_left = left + pad_x;
            let inner_width = width - 2 * pad_x;
            let (close_row, close_cols) = overlay.close_button.clone().unwrap();
            let (open_row, open_cols) = overlay.open_button.clone().unwrap();
            let header_row = top + 1;
            let footer_row = top + height - 2;

            assert_eq!(close_row, header_row);
            assert_eq!(open_row, header_row);
            assert_eq!(close_cols.end, left + width - pad_x + 1);
            assert_eq!(open_cols.end + 2, close_cols.start);
            assert!(
                out.text
                    .contains(&format!("\x1b[{};{}H", header_row + 1, left + pad_x + 1))
            );
            assert!(
                placement.y >= header_row + 3,
                "cols={cols} rows={rows}: placement.y={} header_row={header_row}",
                placement.y
            );
            assert!(
                placement.y + usize::from(placement.rows) <= footer_row - 2,
                "cols={cols} rows={rows}: bottom={} footer_row={footer_row}",
                placement.y + usize::from(placement.rows)
            );
            assert!(placement.x >= inner_left + 2);
            assert!(placement.x + usize::from(placement.cols) <= inner_left + inner_width - 2);
        }
    }
}
