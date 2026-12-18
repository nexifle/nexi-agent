use super::*;
use crate::chat::{Action, ActionState, Activity};

const RECENT_ACTIONS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Header,
    Earlier(usize),
    Action(usize),
    Panel(usize),
}

#[derive(Clone, Copy, Default)]
pub(super) struct Preference {
    pub expanded: Option<bool>,
    pub earlier: bool,
}

#[derive(Default)]
pub(super) struct Rows {
    pub rows: Vec<Row>,
    pub expanded: bool,
    pub tree: bool,
    pub earlier: bool,
    pub active: bool,
    pub focused: bool,
    pub foreground: bool,
}

impl Rows {
    pub fn new(
        group: &Activity,
        pending: usize,
        active: bool,
        pref: Preference,
        inspected: Option<(usize, usize)>,
    ) -> Self {
        let count = group.actions.len() + pending;
        let tree = count > 1;
        let expanded = inspected.is_some() || pref.expanded.unwrap_or(active || pref.earlier);
        let recent = count.saturating_sub(RECENT_ACTIONS);
        let hidden = recent
            - group
                .actions
                .iter()
                .take(recent)
                .filter(|action| action.state != ActionState::Succeeded)
                .count();
        let earlier = expanded && hidden > 0;
        let mut rows = Vec::new();
        if tree {
            rows.push(Row::Header);
        }
        if earlier {
            rows.push(Row::Earlier(hidden));
        }
        for index in 0..count {
            let requires_attention = group
                .actions
                .get(index)
                .map_or(!expanded && index + 1 == count, |action| {
                    action.state != ActionState::Succeeded
                });
            let inspected = inspected.filter(|&(action, _)| action == index);
            if !tree
                || requires_attention
                || inspected.is_some()
                || expanded && (pref.earlier || index >= recent)
            {
                rows.push(Row::Action(index));
                if let Some((_, lines)) = inspected {
                    rows.extend((0..lines).map(Row::Panel));
                }
            }
        }
        Self {
            rows,
            expanded,
            tree,
            earlier: pref.earlier,
            active,
            focused: false,
            foreground: false,
        }
    }

    pub fn has_later_action(&self, offset: usize) -> bool {
        self.rows[offset + 1..]
            .iter()
            .any(|row| matches!(row, Row::Action(_)))
    }

    pub fn animation(&self, group: &Activity, row: Row, pending: usize) -> (bool, bool) {
        match row {
            Row::Header => (group.running() || pending > 0, false),
            Row::Action(index) => {
                let pending = index >= group.actions.len();
                (
                    pending || group.actions[index].state == ActionState::Running,
                    pending,
                )
            }
            _ => (false, false),
        }
    }
}

pub(super) fn active_id(chat: &Chat) -> Option<usize> {
    if !chat.waiting {
        return None;
    }
    let (&id, _) = chat.activities.last_key_value()?;
    // Whitespace at the start of a streamed reply does not end the group.
    chat.messages[id + 1..]
        .iter()
        .all(|(role, text)| *role == '●' && text.trim().is_empty())
        .then_some(id)
}

fn background_hint(width: usize, tmux: bool) -> &'static str {
    match (width, tmux) {
        (32.., false) => " (Ctrl+B) Run in background",
        (32.., true) => " (Alt+B) Run in background",
        (22.., false) => " (Ctrl+B) Background",
        (22.., true) => " (Alt+B) Background",
        (9.., false) => " (Ctrl+B)",
        (8.., true) => " (Alt+B)",
        _ => "",
    }
}

pub(super) fn draw(
    frame: &mut String,
    group: &Activity,
    pending: &[Action],
    (layout, offset): (&Rows, usize),
    width: usize,
    arrow: Option<&str>,
    shimmer: shimmer::ShimmerFrame,
) {
    use ActionState::*;
    let count = group.actions.len() + pending.len();
    let running = group.running() || !pending.is_empty();
    let failed = "\x1b[31m";
    let success = "\x1b[32m";
    match layout.rows[offset] {
        Row::Header => {
            let stopped = group
                .actions
                .iter()
                .filter(|action| matches!(&action.state, Failed(reason) if reason == "Interrupted"))
                .count();
            let (icon, color) = if running {
                (spinner_glyph(shimmer), ACCENT)
            } else if group.failures > 0 {
                ("!", failed)
            } else if layout.active {
                ("●", ACCENT)
            } else {
                ("✓", success)
            };
            let mut title = format!("{count} actions");
            let mut note = String::new();
            if stopped > 0 {
                write!(note, " · {stopped} stopped").unwrap();
            }
            let failures = group.failures.saturating_sub(stopped);
            if failures > 0 {
                write!(note, " · {failures} failed").unwrap();
            }
            let arrow = if layout.expanded { "▾" } else { "▸" };
            if !layout.active && !running {
                let mut counts = [0usize; 5];
                for action in &group.actions {
                    let category = match action.name.as_str() {
                        "read" => 0,
                        "exec" => 1,
                        "write" => 2,
                        "edit" => 3,
                        _ => 4,
                    };
                    counts[category] += 1;
                }
                let summary = counts
                    .into_iter()
                    .zip(["read", "command", "write", "edit", "action"])
                    .filter(|(n, _)| *n > 0)
                    .map(|(n, label)| format!("{n} {label}{}", if n == 1 { "" } else { "s" }))
                    .collect::<Vec<_>>()
                    .join(" · ");
                if summary.width() + note.width() + 2 <= width {
                    title = summary;
                }
            }
            write_gutter(frame, color, icon);
            let title_width = width.saturating_sub(note.width() + 2).max(width.min(3));
            let title = prefix(&title, title_width);
            let title_style = if layout.focused { "\x1b[1m" } else { "" };
            write!(frame, "{MUTED}{title_style}{title}{RESET}").unwrap();
            let remaining = width.saturating_sub(title.width());
            if remaining >= 2 {
                write!(frame, " {ACCENT}{arrow}{RESET}").unwrap();
                let note = prefix(&note, remaining - 2);
                if !note.is_empty() {
                    write!(frame, "{MUTED}{note}{RESET}").unwrap();
                }
                if !layout.expanded && !running {
                    exec::draw_group_preview(frame, group, remaining - 2 - note.width());
                }
            }
        }
        Row::Earlier(hidden) => {
            let arrow = if layout.earlier { "▾" } else { "▸" };
            let label = format!(
                "{hidden} earlier action{}",
                if hidden == 1 { "" } else { "s" }
            );
            write_gutter(frame, MUTED, "├");
            let shown = prefix(&label, width.saturating_sub(2));
            write!(frame, "{MUTED}{shown}{RESET}").unwrap();
            if width > 2 {
                write!(frame, " {ACCENT}{arrow}{RESET}").unwrap();
            }
        }
        Row::Panel(_) => {}
        Row::Action(index) => {
            let (action, is_pending) = if let Some(action) = group.actions.get(index) {
                (action, false)
            } else {
                (&pending[index - group.actions.len()], true)
            };
            let (icon, color) = match &action.state {
                Running => (spinner_glyph(shimmer), ACCENT),
                Failed(_) => ("×", failed),
                Succeeded => ("✓", success),
            };
            if layout.tree {
                write_gutter(
                    frame,
                    MUTED,
                    if layout.has_later_action(offset) {
                        "├"
                    } else {
                        "└"
                    },
                );
            } else {
                write_gutter(frame, color, icon);
            }
            let label = action_label(action);
            let target = if action.target.is_empty() && !is_pending {
                &action.name
            } else {
                &action.target
            };
            let arrow = arrow.filter(|_| width >= label.width() + 2);
            let remaining =
                width.saturating_sub(label.width() + 1 + 2 * usize::from(arrow.is_some()));
            let hint = if layout.foreground
                && !is_pending
                && action.name == "exec"
                && action.state == Running
            {
                background_hint(remaining, std::env::var_os("TMUX").is_some())
            } else {
                ""
            };
            let remaining = remaining.saturating_sub(hint.width());
            let visible_label = prefix(label, width);
            match &action.state {
                Running => shimmer::write_shimmer(frame, visible_label, shimmer),
                Failed(_) => write!(frame, "{failed}{visible_label}{RESET}").unwrap(),
                Succeeded => write!(frame, "{MUTED}{visible_label}{RESET}").unwrap(),
            }
            if let Some(arrow) = arrow {
                write!(frame, " {MUTED}{arrow}{RESET}").unwrap();
            }
            if remaining > 0 && !target.is_empty() {
                frame.push(' ');
                if target.width() <= remaining {
                    frame.push_str(target)
                } else if action.name == "exec" {
                    frame.push_str(prefix(target, remaining - 1));
                    frame.push('…');
                } else {
                    frame.push_str(&compact(target, remaining));
                }
            }
            if !hint.is_empty() {
                write!(frame, "{ACCENT}{hint}").unwrap();
            }
            frame.push_str(RESET);
        }
    }
}

pub(super) fn action_label(action: &Action) -> &str {
    let (active, done) = match action.name.as_str() {
        "read" => ("Reading", "Read"),
        "exec" => ("Running", "Ran"),
        "write" => ("Writing", "Wrote"),
        "edit" => ("Editing", "Edited"),
        "spawn_agent" => ("Starting", "Started"),
        "send_message" => ("Messaging", "Messaged"),
        "stop_agent" => ("Stopping", "Stopped"),
        "list_agents" | "list_models" => ("Listing", "Listed"),
        "wait_agent" => ("Waiting for", "Checked"),
        "receive_mail" => ("Receiving", "Received"),
        "complete_agent" => ("Completing", "Completed"),
        _ => ("Calling", "Called"),
    };
    match &action.state {
        ActionState::Running => active,
        ActionState::Failed(reason) if reason == "Interrupted" => "Stopped",
        ActionState::Failed(reason) => reason,
        ActionState::Succeeded => done,
    }
}
