use super::*;
use crate::chat::{Action, ActionState, Activity};

const RECENT_ACTIONS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Header,
    Earlier(usize),
    Action(usize),
    Preview(usize, usize),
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
        let latest_edit = (!expanded && pref.expanded.is_none())
            .then(|| group.actions.iter().rposition(|a| a.diff.is_some()))
            .flatten();
        let visible = |index: usize| group.actions.get(index).is_none_or(stays_visible);
        let hidden = recent - (0..recent).filter(|&index| visible(index)).count();
        let earlier = expanded && hidden > 0;
        let mut rows = Vec::new();
        if tree {
            rows.push(Row::Header);
        }
        if earlier {
            rows.push(Row::Earlier(hidden));
        }
        for index in 0..count {
            let requires_attention = visible(index);
            let inspected = inspected.filter(|&(action, _)| action == index);
            if !tree
                || requires_attention
                || latest_edit == Some(index)
                || inspected.is_some()
                || expanded && (pref.earlier || index >= recent)
            {
                rows.push(Row::Action(index));
                if let Some((_, lines)) = inspected {
                    rows.extend((0..lines).map(Row::Panel));
                } else if let Some(diff) = group.actions.get(index).and_then(|a| a.diff.as_deref())
                {
                    rows.extend(
                        (0..diff::preview_height(diff)).map(|line| Row::Preview(index, line)),
                    );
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

pub(super) fn draw(
    frame: &mut String,
    group: &Activity,
    pending: &[Action],
    (layout, offset): (&Rows, usize),
    width: usize,
    arrow: Option<&str>,
    shimmer: shimmer::ShimmerFrame,
) -> Option<Range<usize>> {
    let mut image_columns = None;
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
                        "read" | "read_image" | "read_memory" => 0,
                        "exec" => 1,
                        "write" | "write_memory" => 2,
                        "edit" | "edit_memory" => 3,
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
        Row::Preview(index, line) => {
            write_gutter(
                frame,
                MUTED,
                if layout.has_later_action(offset) {
                    "│"
                } else {
                    " "
                },
            );
            if let Some(diff) = group.actions[index].diff.as_deref() {
                diff::preview(frame, diff, line, width, shimmer.style);
            }
        }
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
            // Drop the optional summary before sacrificing the filename on narrow screens.
            let detailed;
            let label = if let Some(ops) = &action.edit_ops
                && label.width() + ops.width() + 4 + target.width().min(16) <= width
            {
                detailed = format!("{label} ({ops})");
                &detailed
            } else {
                label
            };
            let arrow = arrow.filter(|_| width >= label.width() + 2);
            let remaining =
                width.saturating_sub(label.width() + 1 + 2 * usize::from(arrow.is_some()));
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
                if action.name == "read_image" && action.state == Succeeded {
                    let shown = compact(target, remaining);
                    let start = TEXT_COL + width - remaining;
                    image_columns = Some(start..start + shown.width());
                    write!(frame, "\x1b[4m{shown}").unwrap();
                } else if target.width() <= remaining {
                    frame.push_str(target)
                } else if action.name == "exec" {
                    frame.push_str(prefix(target, remaining - 1));
                    frame.push('…');
                } else {
                    frame.push_str(&compact(target, remaining));
                }
            }
            frame.push_str(RESET);
        }
    }
    image_columns
}

/// Successful rows that still carry a status the user needs to see while the
/// group is collapsed. Skill load results stay visible even when old.
fn stays_visible(action: &Action) -> bool {
    action.state != ActionState::Succeeded
        || matches!(action.name.as_str(), "load_skill" | "skill_cached")
}

pub(super) fn action_label(action: &Action) -> &str {
    let (active, done) = match action.name.as_str() {
        "read" | "read_image" => ("Reading", "Read"),
        "search" => ("Searching", "Searched"),
        "read_result" => ("Paging result", "Paged result"),
        "exec" => ("Running", "Ran"),
        "command_output" => ("Reading output", "Read output"),
        // Retained for rendering persisted legacy transcripts.
        "wait_command" => ("Waiting for", "Waited for"),
        "stop_command" => ("Stopping command", "Stopped command"),
        "write" => ("Writing", "Wrote"),
        "edit" => ("Editing", "Edited"),
        "list_memory" => ("Listing memory", "Listed memory"),
        "read_memory" => ("Reading memory", "Read memory"),
        "write_memory" => ("Writing memory", "Wrote memory"),
        "edit_memory" => ("Editing memory", "Edited memory"),
        "delete_memory" => ("Deleting memory", "Deleted memory"),
        "context_recall" => ("Recalling", "Recalled"),
        "context_record" => ("Recording", "Recorded"),
        "spawn_agent" => ("Starting", "Started"),
        "send_message" => ("Messaging", "Messaged"),
        "stop_agent" => ("Stopping", "Stopped"),
        "list_agents" | "list_models" | "list_commands" => ("Listing", "Listed"),
        // Retained for rendering persisted legacy transcripts.
        "wait_agent" => ("Waiting for", "Checked"),
        "receive_mail" => ("Receiving", "Received"),
        "complete_agent" => ("Completing", "Completed"),
        "load_skill" => ("Loading skill", "Loaded skill"),
        "skill_cached" => ("Skill already loaded", "Skill already loaded"),
        // MCP aliases and `toolbox` carry their own name as the target, so the
        // generic verb is all the label needs.
        _ => ("Calling", "Called"),
    };
    match &action.state {
        ActionState::Running => active,
        ActionState::Failed(reason) if reason == "Interrupted" => "Stopped",
        ActionState::Failed(reason) => reason,
        ActionState::Succeeded => done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Action, ActionState, Activity};

    fn action(name: &str, target: &str, state: ActionState) -> Action {
        Action {
            edit_ops: None,
            exec: None,
            mcp: None,
            diff: None,
            at_ms: None,
            name: name.into(),
            target: target.into(),
            state,
        }
    }

    #[test]
    fn skill_labels_cover_running_loaded_and_cached_states() {
        let mut load = action("load_skill", "demo", ActionState::Running);
        assert_eq!(action_label(&load), "Loading skill");
        load.state = ActionState::Succeeded;
        assert_eq!(action_label(&load), "Loaded skill");
        let cached = action("skill_cached", "demo", ActionState::Succeeded);
        assert_eq!(action_label(&cached), "Skill already loaded");
        let failed = action("load_skill", "demo", ActionState::Failed("Failed".into()));
        assert_eq!(action_label(&failed), "Failed");
    }

    #[test]
    fn search_labels_distinguish_running_and_completed_calls() {
        let mut search = action("search", "timeout in src", ActionState::Running);
        assert_eq!(action_label(&search), "Searching");
        search.state = ActionState::Succeeded;
        assert_eq!(action_label(&search), "Searched");
    }
    #[test]
    fn every_builtin_tool_reads_as_its_own_verb() {
        // Advertised built-ins must never fall back to the generic verb that
        // only MCP aliases and `toolbox` are supposed to use.
        let builtin = [
            "read",
            "search",
            "read_result",
            "exec",
            "list_commands",
            "command_output",
            "stop_command",
            "wait_command",
            "write",
            "edit",
            "list_memory",
            "read_memory",
            "write_memory",
            "edit_memory",
            "delete_memory",
            "context_recall",
            "context_record",
            "load_skill",
            "spawn_agent",
            "list_agents",
            "send_message",
            "wait_agent",
            "list_models",
            "stop_agent",
        ];
        for name in builtin {
            let running = action(name, "target", ActionState::Running);
            assert_ne!(action_label(&running), "Calling", "{name}");
            let done = action(name, "target", ActionState::Succeeded);
            assert_ne!(action_label(&done), "Called", "{name}");
        }
    }

    #[test]
    fn background_shell_followups_are_labelled() {
        let labels = |name: &str, target: &str| {
            (
                action_label(&action(name, target, ActionState::Running)).to_owned(),
                action_label(&action(name, target, ActionState::Succeeded)).to_owned(),
            )
        };
        assert_eq!(
            labels("list_commands", "commands"),
            ("Listing".to_owned(), "Listed".to_owned())
        );
        assert_eq!(
            labels("command_output", "cmd-3"),
            ("Reading output".to_owned(), "Read output".to_owned())
        );
        assert_eq!(
            labels("wait_command", "cmd-3"),
            ("Waiting for".to_owned(), "Waited for".to_owned())
        );
        assert_eq!(
            labels("stop_command", "cmd-3"),
            ("Stopping command".to_owned(), "Stopped command".to_owned())
        );
    }

    #[test]
    fn unknown_tools_keep_the_generic_verb() {
        for name in ["toolbox", "mcp__docs__search"] {
            let running = action(name, "target", ActionState::Running);
            assert_eq!(action_label(&running), "Calling", "{name}");
            let done = action(name, "target", ActionState::Succeeded);
            assert_eq!(action_label(&done), "Called", "{name}");
        }
    }

    #[test]
    fn loaded_skills_stay_visible_in_collapsed_groups() {
        let mut actions = vec![
            action("load_skill", "early", ActionState::Succeeded),
            action("exec", "hidden one", ActionState::Succeeded),
        ];
        for i in 0..6 {
            actions.push(action(
                "exec",
                &format!("later {i}"),
                ActionState::Succeeded,
            ));
        }
        actions.push(action("skill_cached", "cached", ActionState::Succeeded));
        let group = Activity {
            actions,
            failures: 0,
        };

        let collapsed = Rows::new(&group, 0, false, Preference::default(), None);
        assert!(!collapsed.expanded);
        assert!(
            collapsed.rows.contains(&Row::Action(0)),
            "{:?}",
            collapsed.rows
        );
        assert!(
            collapsed.rows.contains(&Row::Action(8)),
            "{:?}",
            collapsed.rows
        );
        assert!(
            !collapsed.rows.contains(&Row::Action(1)),
            "{:?}",
            collapsed.rows
        );

        // The earlier count excludes the skill rows that remain visible.
        let expanded = Rows::new(
            &group,
            0,
            false,
            Preference {
                expanded: Some(true),
                earlier: false,
            },
            None,
        );
        assert!(
            expanded.rows.contains(&Row::Earlier(3)),
            "{:?}",
            expanded.rows
        );
        assert!(expanded.rows.contains(&Row::Action(0)));
        assert!(!expanded.rows.contains(&Row::Action(1)));
    }

    #[test]
    fn cached_skill_row_renders_its_label() {
        let group = Activity {
            actions: vec![action("skill_cached", "demo", ActionState::Succeeded)],
            failures: 0,
        };
        let layout = Rows::new(&group, 0, false, Preference::default(), None);
        let mut frame = String::new();
        draw(
            &mut frame,
            &group,
            &[],
            (&layout, 0),
            80,
            None,
            shimmer::ShimmerFrame::default(),
        );
        let text = crate::team::strip_ansi(&frame);
        assert!(text.contains("Skill already loaded demo"), "{text}");
    }

    #[test]
    fn pending_rows_stay_visible_while_completed_actions_fold() {
        let group = |count: usize| Activity {
            actions: (0..count)
                .map(|i| action("read", &format!("old{i}.rs"), ActionState::Succeeded))
                .collect(),
            failures: 0,
        };
        let layout = |group: &Activity, pending, expanded| {
            Rows::new(
                group,
                pending,
                true,
                Preference {
                    expanded,
                    earlier: false,
                },
                None,
            )
        };
        let visible = |rows: &Rows| {
            rows.rows
                .iter()
                .filter_map(|row| match row {
                    Row::Action(index) => Some(*index),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let hidden = |rows: &Rows| {
            rows.rows.iter().find_map(|row| match row {
                Row::Earlier(hidden) => Some(*hidden),
                _ => None,
            })
        };

        // Six parallel streaming calls merged after three completed actions: the
        // first pending row sits before the recent window but is still live.
        let merged = group(3);
        for expanded in [Some(true), Some(false)] {
            let rows = layout(&merged, 6, expanded);
            assert_eq!(visible(&rows), (3..9).collect::<Vec<_>>());
            assert_eq!(hidden(&rows), (expanded == Some(true)).then_some(3));
        }

        // Live pending calls never fold, including a block without history.
        let empty = Activity::default();
        for expanded in [None, Some(true), Some(false)] {
            let rows = layout(&empty, 6, expanded);
            assert_eq!(hidden(&rows), None);
            assert_eq!(visible(&rows), (0..6).collect::<Vec<_>>());
        }

        // Completed actions keep folding in both layouts.
        let history = group(10);
        assert_eq!(
            layout(&history, 0, Some(true)).rows,
            std::iter::once(Row::Header)
                .chain(std::iter::once(Row::Earlier(5)))
                .chain((5..10).map(Row::Action))
                .collect::<Vec<_>>()
        );
        assert_eq!(layout(&history, 0, Some(false)).rows, [Row::Header]);
    }
}
