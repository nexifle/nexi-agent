//! Terminal chrome is independent of the chat viewport and its frame cache.
use crate::{Chat, view::shimmer, wizard::fit};
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub const ENTER: &[u8] = b"\x1b[22;2t\x1b[?1004h";
// Clear the session name even when the terminal ignores the title stack.
pub const LEAVE: &[u8] = b"\x1b[?1004l\x1b]2;\x1b\\\x1b[23;2t";

#[derive(Default)]
pub struct Tab {
    title: String,
    tick: u64,
    next: Option<Instant>,
}

impl Tab {
    pub fn update(&mut self, chat: &Chat, now: Instant, out: &mut impl Write) -> io::Result<()> {
        if chat.waiting && self.next.is_some_and(|next| now < next) {
            return Ok(());
        }
        let project = chat.workspace.as_ref().map_or("Nexi", |w| &w.project);
        let mut title = String::new();
        if chat.waiting {
            title.push_str(shimmer::spinner(self.tick));
            title.push(' ');
            self.tick = self.tick.wrapping_add(1);
            self.next = Some(now + Duration::from_millis(120));
        } else {
            self.next = None;
            self.tick = 0;
        }
        title.push_str(&fit(&chat.workspace_title(), 60));
        title.push_str(" | ");
        title.push_str(&fit(project, 40));
        // Both the session name and the directory can contain terminal controls.
        title.retain(|c| !c.is_control());
        if title != self.title {
            write!(out, "\x1b]2;{title}\x1b\\")?;
            out.flush()?;
            self.title = title;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
enum Protocol {
    Kitty,
    Osc9,
    Osc777,
    Bell,
}

impl Protocol {
    fn detect(term: &str, program: &str, multiplexed: bool, vte: bool) -> Self {
        if multiplexed || term.starts_with("screen") || term.starts_with("tmux") {
            Self::Bell
        } else if term == "xterm-kitty" || program == "kitty" {
            Self::Kitty
        } else if matches!(program, "iTerm.app" | "ghostty") || term == "xterm-ghostty" {
            Self::Osc9
        } else if vte || program == "WezTerm" {
            Self::Osc777
        } else {
            Self::Bell
        }
    }

    fn message(&self, success: bool) -> String {
        // Never send the prompt, response or provider errors to the desktop.
        let status = if success {
            "Reply ready"
        } else {
            "Request failed"
        };
        match self {
            Self::Kitty => format!("\x1b]99;;Nexi - {status}\x1b\\"),
            Self::Osc9 => format!("\x1b]9;Nexi - {status}\x1b\\"),
            Self::Osc777 => format!("\x1b]777;notify;Nexi;{status}\x1b\\"),
            Self::Bell => "\x07".into(),
        }
    }
}

pub fn notify(success: bool) -> io::Result<()> {
    use std::env;
    let protocol = Protocol::detect(
        &env::var("TERM").unwrap_or_default(),
        &env::var("TERM_PROGRAM").unwrap_or_default(),
        env::var_os("TMUX").is_some(),
        env::var_os("VTE_VERSION").is_some(),
    );
    let mut out = io::stdout().lock();
    out.write_all(protocol.message(success).as_bytes())?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_animates_only_while_busy_and_restores_on_completion() {
        let mut tab = Tab::default();
        let mut chat = Chat::default();
        chat.messages.push(('›', "Review changes".into()));
        let now = Instant::now();
        let mut out = Vec::new();
        tab.update(&chat, now, &mut out).unwrap();
        let idle = out.clone();
        assert_eq!(idle, b"\x1b]2;Review changes | Nexi\x1b\\");
        out.clear();
        tab.update(&chat, now, &mut out).unwrap();
        assert!(out.is_empty());
        chat.waiting = true;
        tab.update(&chat, now, &mut out).unwrap();
        assert!(out.starts_with("\x1b]2;⠋ ".as_bytes()));
        out.clear();
        tab.update(&chat, now, &mut out).unwrap();
        assert!(out.is_empty());
        let later = now + Duration::from_millis(150);
        tab.update(&chat, later, &mut out).unwrap();
        assert!(out.starts_with("\x1b]2;⠙ ".as_bytes()));
        out.clear();
        chat.waiting = false;
        tab.update(&chat, later, &mut out).unwrap();
        assert_eq!(out, idle);
    }

    #[test]
    fn title_is_a_single_osc_even_with_control_characters() {
        let mut chat = Chat::default();
        chat.messages.push(('›', "界\x07\x1b]2;other\u{9c}".into()));
        chat.workspace = Some(crate::chat::workspace::Workspace::new(
            "project\x07\x1b\n".into(),
        ));
        let mut out = Vec::new();
        Tab::default()
            .update(&chat, Instant::now(), &mut out)
            .unwrap();
        let title = std::str::from_utf8(&out)
            .unwrap()
            .strip_prefix("\x1b]2;")
            .unwrap()
            .strip_suffix("\x1b\\")
            .unwrap();
        assert!(title.ends_with(" | project"));
        assert!(!title.chars().any(char::is_control));
    }

    #[test]
    fn notification_protocol_respects_the_inner_terminal() {
        assert_eq!(
            Protocol::detect("xterm-kitty", "", false, false).message(true),
            "\x1b]99;;Nexi - Reply ready\x1b\\"
        );
        assert_eq!(
            Protocol::detect("xterm-ghostty", "", false, false).message(false),
            "\x1b]9;Nexi - Request failed\x1b\\"
        );
        assert_eq!(
            Protocol::detect("xterm-256color", "", false, true).message(true),
            "\x1b]777;notify;Nexi;Reply ready\x1b\\"
        );
        assert_eq!(
            Protocol::detect("tmux-256color", "ghostty", true, true).message(true),
            "\x07"
        );
        assert_eq!(Protocol::detect("xterm", "", false, false), Protocol::Bell);
    }
}
