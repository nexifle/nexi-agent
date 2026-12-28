//! Terminal graphics protocol detection, escape encoding, and cell-size parsing.

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::env;
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ESC: &str = "\x1b";
const ST: &str = "\x1b\\";
const KITTY_CHUNK_SIZE: usize = 4096;
const ITERM2_KITTY_MIN_VERSION: (u64, u64, u64) = (3, 6, 0);
const TMUX_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// First 128 official Kitty Unicode placeholder row diacritics.
/// Source: kitty `rowcolumn-diacritics.txt` (Unicode 6.0.0 Mn class 230).
const ROW_DIACRITICS: [char; 128] = [
    '\u{0305}', '\u{030d}', '\u{030e}', '\u{0310}', '\u{0312}', '\u{033d}', '\u{033e}', '\u{033f}',
    '\u{0346}', '\u{034a}', '\u{034b}', '\u{034c}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035b}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036a}', '\u{036b}', '\u{036c}', '\u{036d}', '\u{036e}', '\u{036f}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059c}', '\u{059d}', '\u{059e}', '\u{059f}', '\u{05a0}', '\u{05a1}',
    '\u{05a8}', '\u{05a9}', '\u{05ab}', '\u{05ac}', '\u{05af}', '\u{05c4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065a}', '\u{065b}', '\u{065d}', '\u{065e}', '\u{06d6}', '\u{06d7}', '\u{06d8}',
    '\u{06d9}', '\u{06da}', '\u{06db}', '\u{06dc}', '\u{06df}', '\u{06e0}', '\u{06e1}', '\u{06e2}',
    '\u{06e4}', '\u{06e7}', '\u{06e8}', '\u{06eb}', '\u{06ec}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073a}', '\u{073d}', '\u{073f}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074a}', '\u{07eb}', '\u{07ec}', '\u{07ed}', '\u{07ee}',
    '\u{07ef}', '\u{07f0}', '\u{07f1}', '\u{07f3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081b}', '\u{081c}', '\u{081d}', '\u{081e}', '\u{081f}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082a}', '\u{082b}', '\u{082c}',
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageProtocol {
    Kitty,
    KittyLocalFile,
    Sixel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalGraphics {
    pub protocol: ImageProtocol,
    pub virtual_image_base: Option<u32>,
    pub tmux_passthrough: bool,
    pub retains_image_data: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TerminalEnv {
    pub override_protocol: Option<String>,
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub term_program_version: Option<String>,
    pub kitty_window_id: bool,
    pub ghostty_resources_dir: bool,
    pub wezterm: bool,
    pub wt_session: bool,
    pub vte_version: bool,
    pub zellij: bool,
    pub sty: bool,
    pub tmux: bool,
    pub tmux_pane: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TmuxInfo {
    pub allow_passthrough: String,
    pub client_termname: String,
    pub client_termtype: String,
    pub client_termfeatures: String,
}

impl TerminalEnv {
    pub fn from_process() -> Self {
        Self {
            override_protocol: env::var("NEXI_IMAGE_PROTOCOL").ok(),
            term: env::var("TERM").ok(),
            term_program: env::var("TERM_PROGRAM").ok(),
            term_program_version: env::var("TERM_PROGRAM_VERSION").ok(),
            kitty_window_id: env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty()),
            ghostty_resources_dir: env::var_os("GHOSTTY_RESOURCES_DIR")
                .is_some_and(|v| !v.is_empty()),
            wezterm: env::var_os("WEZTERM_EXECUTABLE").is_some_and(|v| !v.is_empty())
                || env::var_os("WEZTERM_VERSION").is_some_and(|v| !v.is_empty()),
            wt_session: env::var_os("WT_SESSION").is_some_and(|v| !v.is_empty()),
            vte_version: env::var_os("VTE_VERSION").is_some_and(|v| !v.is_empty()),
            zellij: env::var_os("ZELLIJ").is_some_and(|v| !v.is_empty())
                || env::var_os("ZELLIJ_SESSION_NAME").is_some_and(|v| !v.is_empty()),
            sty: env::var_os("STY").is_some_and(|v| !v.is_empty()),
            tmux: env::var_os("TMUX").is_some_and(|v| !v.is_empty()),
            tmux_pane: env::var("TMUX_PANE").ok().filter(|p| !p.is_empty()),
        }
    }
}

impl TerminalGraphics {
    /// Detect inline image graphics support for the current terminal session.
    pub fn detect() -> Option<Self> {
        let env = TerminalEnv::from_process();
        let tmux_info = if env.tmux || env.tmux_pane.is_some() {
            probe_tmux(env.tmux_pane.as_deref())
        } else {
            None
        };
        detect_from_env(&env, tmux_info.as_ref())
    }
}

pub fn detect_from_env(env: &TerminalEnv, tmux: Option<&TmuxInfo>) -> Option<TerminalGraphics> {
    if let Some(raw) = env.override_protocol.as_deref() {
        let value = raw.trim().to_ascii_lowercase();
        let in_tmux = env.tmux || env.tmux_pane.is_some();
        match value.as_str() {
            "" | "auto" => {}
            "off" | "none" | "0" | "false" => return None,
            "kitty" => {
                return Some(TerminalGraphics {
                    protocol: ImageProtocol::Kitty,
                    virtual_image_base: in_tmux.then(|| tmux_image_base(env.tmux_pane.as_deref())),
                    tmux_passthrough: in_tmux,
                    retains_image_data: true,
                });
            }
            "sixel" => {
                return Some(TerminalGraphics {
                    protocol: ImageProtocol::Sixel,
                    virtual_image_base: None,
                    tmux_passthrough: in_tmux,
                    retains_image_data: false,
                });
            }
            _ => {}
        }
    }

    if env.term.as_deref() == Some("dumb") {
        return None;
    }

    if env.zellij || env.sty || env.term.as_deref().is_some_and(|t| t.starts_with("screen")) {
        return None;
    }

    if env.tmux || env.tmux_pane.is_some() {
        let info = tmux?;
        if !matches!(info.allow_passthrough.as_str(), "all" | "on") {
            return None;
        }
        let kitty_client = matches!(
            info.client_termname.as_str(),
            "xterm-ghostty" | "xterm-kitty"
        ) || info.client_termtype.starts_with("ghostty ")
            || info.client_termtype.starts_with("kitty(");
        let has_rgb = info
            .client_termfeatures
            .split(',')
            .any(|feature| feature == "RGB");
        if kitty_client && has_rgb {
            return Some(TerminalGraphics {
                protocol: ImageProtocol::Kitty,
                virtual_image_base: Some(tmux_image_base(env.tmux_pane.as_deref())),
                tmux_passthrough: true,
                retains_image_data: true,
            });
        }
        return None;
    }

    // VTE-based terminals (GNOME Terminal, xfce4-terminal, etc.) do not support
    // Kitty/Sixel graphics and may inherit TERM_PROGRAM / KITTY_WINDOW_ID /
    // GHOSTTY_RESOURCES_DIR when launched from another emulator.
    if env.vte_version
        && !contains_ci(env.term.as_deref(), "kitty")
        && !contains_ci(env.term.as_deref(), "ghostty")
        && !contains_ci(env.term.as_deref(), "wezterm")
        && !contains_ci(env.term.as_deref(), "sixel")
        && !contains_ci(env.term.as_deref(), "mlterm")
        && !contains_ci(env.term.as_deref(), "foot")
    {
        return None;
    }

    if contains_ci(env.term_program.as_deref(), "iterm") {
        return version_at_least(
            env.term_program_version.as_deref(),
            ITERM2_KITTY_MIN_VERSION,
        )
        .then_some(TerminalGraphics {
            protocol: ImageProtocol::KittyLocalFile,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: false,
        });
    }

    if env.kitty_window_id
        || env.ghostty_resources_dir
        || env.wezterm
        || contains_ci(env.term.as_deref(), "kitty")
        || contains_ci(env.term.as_deref(), "ghostty")
        || contains_ci(env.term.as_deref(), "wezterm")
        || contains_ci(env.term_program.as_deref(), "kitty")
        || contains_ci(env.term_program.as_deref(), "ghostty")
        || contains_ci(env.term_program.as_deref(), "wezterm")
    {
        return Some(TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        });
    }

    if env.wt_session
        || contains_ci(env.term.as_deref(), "sixel")
        || contains_ci(env.term.as_deref(), "mlterm")
        || contains_ci(env.term.as_deref(), "foot")
    {
        return Some(TerminalGraphics {
            protocol: ImageProtocol::Sixel,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: false,
        });
    }

    None
}

fn tmux_image_base(pane: Option<&str>) -> u32 {
    pane.and_then(|p| p.strip_prefix('%'))
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|id| *id < 0x8000)
        .map(|id| 0x80_0000 + (id << 8))
        .unwrap_or(0x80_0000)
}

fn contains_ci(value: Option<&str>, needle: &str) -> bool {
    value.is_some_and(|v| v.to_ascii_lowercase().contains(needle))
}

fn version_at_least(version: Option<&str>, minimum: (u64, u64, u64)) -> bool {
    parse_dotted_version(version).is_some_and(|v| v >= minimum)
}

fn parse_dotted_version(version: Option<&str>) -> Option<(u64, u64, u64)> {
    let version = version?.trim();
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch_raw = parts.next().unwrap_or("0");
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = if patch_digits.is_empty() {
        return None;
    } else {
        patch_digits.parse().ok()?
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn probe_tmux(pane: Option<&str>) -> Option<TmuxInfo> {
    let pane_target = pane.map(str::to_owned).or_else(|| {
        let tmux = env::var("TMUX").ok()?;
        let (session, _pid, _socket) = tmux.rsplit_once(',').and_then(|(rest, sid)| {
            rest.rsplit_once(',')
                .map(|(socket, pid)| (sid, pid, socket))
        })?;
        let id = session.parse::<u32>().ok()?;
        Some(format!("${id}:"))
    });
    let deadline = Instant::now() + TMUX_PROBE_TIMEOUT;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("tmux-graphics-probe".into())
        .spawn(move || {
            let info = run_tmux_probe(pane_target.as_deref(), deadline);
            let _ = tx.send(info);
        })
        .ok()?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

fn run_tmux_probe(pane: Option<&str>, deadline: Instant) -> Option<TmuxInfo> {
    let mut cmd = Command::new("tmux");
    cmd.args(["display-message", "-p"]);
    if let Some(target) = pane {
        cmd.args(["-t", target]);
    }
    cmd.arg("#{allow-passthrough}\t#{client_termname}\t#{client_termtype}\t#{client_termfeatures}")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(4096).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let output = loop {
        if let Ok(buf) = rx.try_recv() {
            let _ = child.wait();
            break buf;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = String::from_utf8(output).ok()?;
    parse_tmux_info(&text)
}

fn parse_tmux_info(output: &str) -> Option<TmuxInfo> {
    let line = output.trim_end_matches(['\r', '\n']);
    let mut fields = line.split('\t');
    Some(TmuxInfo {
        allow_passthrough: fields.next()?.trim().to_owned(),
        client_termname: fields.next().unwrap_or_default().trim().to_owned(),
        client_termtype: fields.next().unwrap_or_default().trim().to_owned(),
        client_termfeatures: fields.next().unwrap_or_default().trim().to_owned(),
    })
}

/// Wrap a terminal graphics control sequence in tmux DCS passthrough when needed.
pub fn wrap_graphics_command(command: &str, tmux_passthrough: bool) -> String {
    if !tmux_passthrough {
        return command.to_owned();
    }
    let mut out = String::with_capacity(command.len() + 16);
    out.push_str("\x1bPtmux;");
    for ch in command.chars() {
        if ch == '\x1b' {
            out.push('\x1b');
        }
        out.push(ch);
    }
    out.push_str(ST);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyPlacement {
    Cursor(u32),
    Virtual(u32),
}

fn kitty_id_arg(placement: KittyPlacement) -> String {
    match placement {
        KittyPlacement::Cursor(id) => format!(",i={id}"),
        KittyPlacement::Virtual(id) => format!(",i={id},U=1"),
    }
}

pub fn kitty_transmit_png_bytes(
    png: &[u8],
    cols: u16,
    rows: u16,
    placement: KittyPlacement,
    tmux_passthrough: bool,
) -> String {
    let payload = STANDARD.encode(png);
    let chunks: Vec<&[u8]> = payload.as_bytes().chunks(KITTY_CHUNK_SIZE).collect();
    let mut command = String::new();
    let id_arg = kitty_id_arg(placement);
    for (index, chunk) in chunks.iter().enumerate() {
        let chunk = std::str::from_utf8(chunk).expect("base64 is valid ASCII/UTF-8");
        let more = u8::from(index + 1 < chunks.len());
        if index == 0 {
            let _ = write!(
                command,
                "{ESC}_Ga=T,t=d,f=100,c={cols},r={rows},q=2{id_arg},m={more},C=1;{chunk}{ST}"
            );
        } else {
            let _ = write!(command, "{ESC}_Gm={more},q=2;{chunk}{ST}");
        }
    }
    wrap_graphics_command(&command, tmux_passthrough)
}

pub fn kitty_transmit_png_file(
    path: &Path,
    cols: u16,
    rows: u16,
    placement: KittyPlacement,
    tmux_passthrough: bool,
) -> Result<String> {
    let path = path
        .canonicalize()
        .with_context(|| format!("canonicalize {}", path.display()))?;
    let payload = STANDARD.encode(path.to_string_lossy().as_bytes());
    let id_arg = kitty_id_arg(placement);
    let command = format!("{ESC}_Ga=T,t=f,f=100,c={cols},r={rows},q=2{id_arg},C=1;{payload}{ST}");
    Ok(wrap_graphics_command(&command, tmux_passthrough))
}

pub fn kitty_move_image(id: u32, cols: u16, rows: u16, tmux_passthrough: bool) -> String {
    wrap_graphics_command(
        &format!("{ESC}_Ga=d,d=i,i={id},q=2;{ST}{ESC}_Ga=p,i={id},c={cols},r={rows},C=1,q=2;{ST}"),
        tmux_passthrough,
    )
}

pub fn kitty_delete_image(id: u32, tmux_passthrough: bool) -> String {
    wrap_graphics_command(&format!("{ESC}_Ga=d,d=I,i={id},q=2;{ST}"), tmux_passthrough)
}

pub fn kitty_delete_all(tmux_passthrough: bool) -> String {
    wrap_graphics_command(&format!("{ESC}_Ga=d,d=A,q=2;{ST}"), tmux_passthrough)
}

/// Emit Kitty Unicode placeholder cells so tmux tracks the image with its pane.
pub fn write_virtual_placeholders(
    out: &mut String,
    id: u32,
    col_1based: usize,
    row_1based: usize,
    cols: u16,
    rows: u16,
) {
    let [_, r, g, b] = id.to_be_bytes();
    let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
    let remaining = "\u{10eeee}".repeat(usize::from(cols.saturating_sub(1)));
    let max_rows = usize::from(rows).min(ROW_DIACRITICS.len());
    for (offset, &mark) in ROW_DIACRITICS.iter().take(max_rows).enumerate() {
        let _ = write!(
            out,
            "\x1b[{};{}H\u{10eeee}{mark}{remaining}",
            row_1based + offset,
            col_1based
        );
    }
    out.push_str("\x1b[39m");
}

/// Convert terminal pixel and cell counts into per-cell pixel dimensions.
pub fn checked_cell_size(cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> Option<(u32, u32)> {
    let cw = u32::from(xpixel.checked_div(cols)?);
    let ch = u32::from(ypixel.checked_div(rows)?);
    (cw > 0 && ch > 0 && cw.saturating_mul(ch) <= 65_536).then_some((cw, ch))
}

/// Parse an XTWINOPS CSI 16t reply (`\x1b[6;<height>;<width>t`) into `(width, height)`.
pub fn parse_csi_cell_size(seq: &[u8]) -> Option<(u32, u32)> {
    let body = seq.strip_prefix(b"\x1b[6;")?.strip_suffix(b"t")?;
    let text = std::str::from_utf8(body).ok()?;
    let (height_str, width_str) = text.split_once(';')?;
    let height: u32 = height_str.parse().ok()?;
    let width: u32 = width_str.parse().ok()?;
    (width > 0 && height > 0 && width.saturating_mul(height) <= 65_536).then_some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_kitty_ghostty_wezterm_iterm_sixel_and_unsupported() {
        let kitty = TerminalEnv {
            kitty_window_id: true,
            ..Default::default()
        };
        assert_eq!(
            detect_from_env(&kitty, None).unwrap().protocol,
            ImageProtocol::Kitty
        );

        let ghostty = TerminalEnv {
            ghostty_resources_dir: true,
            ..Default::default()
        };
        assert_eq!(
            detect_from_env(&ghostty, None).unwrap().protocol,
            ImageProtocol::Kitty
        );

        let wezterm = TerminalEnv {
            term_program: Some("WezTerm".into()),
            ..Default::default()
        };
        assert_eq!(
            detect_from_env(&wezterm, None).unwrap().protocol,
            ImageProtocol::Kitty
        );

        let iterm_old = TerminalEnv {
            term_program: Some("iTerm.app".into()),
            term_program_version: Some("3.5.11".into()),
            ..Default::default()
        };
        assert!(detect_from_env(&iterm_old, None).is_none());

        let iterm_new = TerminalEnv {
            term_program: Some("iTerm.app".into()),
            term_program_version: Some("3.6.0".into()),
            ..Default::default()
        };
        let g = detect_from_env(&iterm_new, None).unwrap();
        assert_eq!(g.protocol, ImageProtocol::KittyLocalFile);
        assert!(!g.retains_image_data);

        let foot = TerminalEnv {
            term: Some("foot".into()),
            ..Default::default()
        };
        assert_eq!(
            detect_from_env(&foot, None).unwrap().protocol,
            ImageProtocol::Sixel
        );

        let plain = TerminalEnv {
            term: Some("xterm-256color".into()),
            ..Default::default()
        };
        assert!(detect_from_env(&plain, None).is_none());

        let dumb = TerminalEnv {
            term: Some("dumb".into()),
            kitty_window_id: true,
            ..Default::default()
        };
        assert!(detect_from_env(&dumb, None).is_none());
    }

    #[test]
    fn tmux_requires_passthrough_and_capable_outer_client() {
        let env = TerminalEnv {
            tmux: true,
            tmux_pane: Some("%12".into()),
            term: Some("tmux-256color".into()),
            ..Default::default()
        };
        assert!(detect_from_env(&env, None).is_none());

        let off = TmuxInfo {
            allow_passthrough: "off".into(),
            client_termname: "xterm-kitty".into(),
            client_termtype: "kitty(0.39.0)".into(),
            client_termfeatures: "RGB,clipboard".into(),
        };
        assert!(detect_from_env(&env, Some(&off)).is_none());

        let on = TmuxInfo {
            allow_passthrough: "all".into(),
            client_termname: "xterm-ghostty".into(),
            client_termtype: "ghostty 1.1.0".into(),
            client_termfeatures: "RGB,clipboard".into(),
        };
        let g = detect_from_env(&env, Some(&on)).unwrap();
        assert_eq!(g.protocol, ImageProtocol::Kitty);
        assert!(g.tmux_passthrough);
        assert_eq!(g.virtual_image_base, Some(0x80_0000 + (12 << 8)));

        let no_rgb = TmuxInfo {
            client_termfeatures: "clipboard".into(),
            ..on.clone()
        };
        assert!(detect_from_env(&env, Some(&no_rgb)).is_none());
    }

    #[test]
    fn override_and_multiplexer_guards() {
        let zellij = TerminalEnv {
            zellij: true,
            kitty_window_id: true,
            ..Default::default()
        };
        assert!(detect_from_env(&zellij, None).is_none());

        let off = TerminalEnv {
            override_protocol: Some("off".into()),
            kitty_window_id: true,
            ..Default::default()
        };
        assert!(detect_from_env(&off, None).is_none());

        let force_kitty = TerminalEnv {
            override_protocol: Some("kitty".into()),
            term: Some("xterm-256color".into()),
            ..Default::default()
        };
        let g = detect_from_env(&force_kitty, None).unwrap();
        assert_eq!(g.protocol, ImageProtocol::Kitty);
        assert!(!g.tmux_passthrough);

        let force_sixel = TerminalEnv {
            override_protocol: Some("sixel".into()),
            tmux: true,
            ..Default::default()
        };
        let g = detect_from_env(&force_sixel, None).unwrap();
        assert_eq!(g.protocol, ImageProtocol::Sixel);
        assert!(g.tmux_passthrough);
    }

    #[test]
    fn kitty_chunks_and_tmux_passthrough_wrapping() {
        let cmd = kitty_transmit_png_bytes(b"png", 4, 3, KittyPlacement::Cursor(7), false);
        assert!(cmd.starts_with("\x1b_Ga=T,t=d,f=100,c=4,r=3,q=2,i=7,m=0,C=1;"));
        assert!(cmd.contains("cG5n"));
        assert!(cmd.ends_with("\x1b\\"));

        let big = vec![0u8; 2 * KITTY_CHUNK_SIZE];
        let cmd = kitty_transmit_png_bytes(&big, 4, 3, KittyPlacement::Virtual(9), false);
        let headers: Vec<&str> = cmd
            .split("\x1b_G")
            .skip(1)
            .map(|chunk| chunk.split_once(';').unwrap().0)
            .collect();
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0], "a=T,t=d,f=100,c=4,r=3,q=2,i=9,U=1,m=1,C=1");
        assert_eq!(headers[1], "m=1,q=2");
        assert_eq!(headers[2], "m=0,q=2");

        let wrapped = wrap_graphics_command("\x1b_Gx;\x1b\\", true);
        assert_eq!(wrapped, "\x1bPtmux;\x1b\x1b_Gx;\x1b\x1b\\\x1b\\");
    }

    #[test]
    fn virtual_placeholders_use_id_rgb_and_row_diacritics() {
        let mut out = String::new();
        write_virtual_placeholders(&mut out, 0x00_12_34_56, 5, 3, 3, 2);
        assert!(out.starts_with("\x1b[38;2;18;52;86m"));
        assert!(out.contains("\x1b[3;5H\u{10eeee}\u{0305}\u{10eeee}\u{10eeee}"));
        assert!(out.contains("\x1b[4;5H\u{10eeee}\u{030d}\u{10eeee}\u{10eeee}"));
        assert!(out.ends_with("\x1b[39m"));
    }

    #[test]
    fn parses_window_and_csi_16t_cell_sizes() {
        assert_eq!(checked_cell_size(80, 24, 800, 480), Some((10, 20)));
        assert_eq!(checked_cell_size(80, 24, 0, 0), None);
        assert_eq!(checked_cell_size(0, 24, 800, 480), None);
        assert_eq!(parse_csi_cell_size(b"\x1b[6;20;10t"), Some((10, 20)));
        assert_eq!(parse_csi_cell_size(b"\x1b[6;0;10t"), None);
        assert_eq!(parse_csi_cell_size(b"\x1b[6;300;300t"), None);
        assert_eq!(parse_csi_cell_size(b"\x1b[8;24;80t"), None);
    }

    #[test]
    fn vte_does_not_inherit_parent_kitty_or_ghostty_graphics() {
        let vte_in_ghostty = TerminalEnv {
            vte_version: true,
            term: Some("xterm-256color".into()),
            term_program: Some("ghostty".into()),
            ghostty_resources_dir: true,
            kitty_window_id: true,
            ..Default::default()
        };
        assert!(detect_from_env(&vte_in_ghostty, None).is_none());

        let ghostty_from_vte = TerminalEnv {
            vte_version: true,
            term: Some("xterm-ghostty".into()),
            term_program: Some("ghostty".into()),
            ghostty_resources_dir: true,
            ..Default::default()
        };
        assert_eq!(
            detect_from_env(&ghostty_from_vte, None).unwrap().protocol,
            ImageProtocol::Kitty
        );
    }

    #[test]
    fn parses_tmux_info_line() {
        let info = parse_tmux_info("all\txterm-ghostty\tghostty 1.1.0\tRGB,clipboard\n").unwrap();
        assert_eq!(info.allow_passthrough, "all");
        assert_eq!(info.client_termname, "xterm-ghostty");
        assert_eq!(info.client_termtype, "ghostty 1.1.0");
        assert_eq!(info.client_termfeatures, "RGB,clipboard");
    }
}
