//! Adapt agent log records to the main chat's message, activity and inspector layout.
use super::*;
use crate::chat::{Action, ActionState, agents::Panel};

#[derive(Default)]
pub(in crate::view) struct Transcript {
    pub(in crate::view) renderer: Renderer,
    pub(in crate::view) chat: Chat,
    pub(in crate::view) selected: usize,
    pub(in crate::view) x: usize,
    pub(in crate::view) top: usize,
}

// Keep delivery metadata outside Markdown: a leading heading, list or code fence
// in the body must still start at the beginning of its own block.
pub(super) fn message<'a>(path: &str, entry: &'a str) -> (Option<(char, String)>, char, &'a str) {
    let Some((label, body)) = entry.split_once(" · ") else {
        // A completion notice carries the command it names after the log path,
        // so the reader sees what finished instead of the bare command id.
        if entry.starts_with("Background command ")
            && let Some((head, tail)) = entry.split_once(". Log: ")
        {
            let (status, code) = head.split_once(". Exit code: ").unwrap_or((head, ""));
            let (log, command) = tail.split_once(". Command: ").unwrap_or((tail, ""));
            let mut title = status.to_owned();
            if !code.is_empty() {
                write!(title, " (exit {code})").unwrap();
            }
            if !command.is_empty() {
                title.push_str(" · ");
                title.push_str(command);
            }
            let icon = if status.ends_with(" completed") {
                '✓'
            } else {
                '!'
            };
            return (Some((icon, title)), '·', log);
        }
        return (None, '●', entry);
    };
    let (icon, role) = match label {
        "Result" => ('✓', '●'),
        "Task" => ('←', '›'),
        "Failed" | "Error" | "Compaction failed" => ('!', '!'),
        _ if label.starts_with("To ") => ('→', '●'),
        _ if label.starts_with("From ") => {
            let sender = &label[5..];
            if is_direct_child(path, sender) {
                if let Some(result) = body.strip_prefix("Result · ") {
                    return (Some(('✓', format!("Completed {sender}"))), '●', result);
                }
                if let Some(error) = body.strip_prefix("Failed · ") {
                    return (Some(('!', format!("Failed {sender}"))), '!', error);
                }
                if crate::team::is_stopped_body(body) {
                    let (reason, detail) = body.split_once('\n').unwrap_or((body, ""));
                    let mut title = format!("Stopped {sender}");
                    if reason != "Stopped by user" {
                        write!(title, " · {reason}").unwrap();
                    }
                    return (Some(('×', title)), '·', detail.trim());
                }
            }
            ('←', '›')
        }
        _ => return (None, '●', entry),
    };
    (Some((icon, label.into())), role, body)
}

fn project(agent: &AgentView, mut actions: BTreeMap<usize, Action>) -> Chat {
    let mut chat = Chat::default();
    for (index, raw) in agent.log.iter().enumerate() {
        if let Some(tool) = raw.strip_prefix("Tool · ") {
            // Older sessions only have the tool name and target in the persisted log.
            let action = actions.remove(&index).unwrap_or_else(|| {
                let (name, target) = tool.split_once(' ').unwrap_or((tool, ""));
                let mut action = Action::started(name.into(), target.into(), None);
                action.at_ms = None;
                action.state = agent
                    .log
                    .get(index + 1)
                    .and_then(|s| s.strip_prefix("Error · "))
                    .map_or(ActionState::Succeeded, |e| ActionState::Failed(e.into()));
                action
            });
            if chat.last_activity().is_none() {
                chat.messages.push(('◆', String::new()));
            }
            let group = chat.activities.entry(chat.messages.len() - 1).or_default();
            group.failures += usize::from(matches!(action.state, ActionState::Failed(_)));
            group.actions.push(action);
            continue;
        }
        let safe = clean(&crate::team::strip_ansi(raw));
        let (label, role, body) = message(&agent.path, &safe);
        if !chat.messages.is_empty() {
            chat.messages.push((' ', String::new()));
        }
        if let Some((icon, title)) = label {
            chat.messages.push((icon, title));
        }
        if !body.is_empty() {
            chat.messages.push((role, body.into()));
        }
    }
    chat
}

impl Transcript {
    pub(super) fn update(
        &mut self,
        agent: &AgentView,
        actions: BTreeMap<usize, Action>,
        panel: &mut Panel,
        (x, top, cols): (usize, usize, usize),
    ) {
        self.x = x;
        self.top = top;
        let r = &mut self.renderer;
        if self.selected != panel.selected {
            self.selected = panel.selected;
            let surface = r.history.surface.take();
            r.history = History {
                surface,
                ..Default::default()
            };
        }
        let next = project(agent, actions);
        let h = &mut r.history;
        // A streaming draft may be replaced, not appended. Invalidate only the
        // changed suffix so opening a tool doesn't reparse previous messages.
        let common = self
            .chat
            .messages
            .iter()
            .zip(&next.messages)
            .enumerate()
            .take_while(|(id, (old, new))| {
                old == new
                    && self.chat.activities.get(id).map(|g| &g.actions)
                        == next.activities.get(id).map(|g| &g.actions)
            })
            .count();
        if common < self.chat.messages.len() {
            h.activity_dirty = Some(h.activity_dirty.map_or(common, |id| id.min(common)));
        }
        self.chat = next;
        let page = panel.page;
        let width = cols.saturating_sub(TEXT_COL + COPY_GUTTER).max(1);
        r.size = (cols, page);
        h.top = None;
        h.layout_exec(&self.chat, cols, page, width);
        h.update(&self.chat, width, false);
        let total = h.total_rows(&self.chat);
        let max_top = total.saturating_sub(page);
        h.top = Some(max_top.saturating_sub(panel.offset));
        h.reveal_exec(&self.chat, page);
        h.reveal_activity(page);
        let start = h.top.unwrap_or(max_top).min(max_top);
        panel.offset = max_top - start;
        r.viewport = Viewport {
            top: start,
            total,
            height: page.min(total),
            ..Default::default()
        };
    }

    pub(in crate::view) fn hovered_action(&self, pointer: Option<(usize, usize)>) -> Option<usize> {
        let (col, row) = pointer?;
        let local = (col.checked_sub(self.x)? + 1, row.checked_sub(self.top)?);
        let r = &self.renderer;
        r.viewport
            .activity_under_pointer(&self.chat, &r.history, r.size.0, Some(local))
    }

    /// Return whether any visible row needs another animation frame.
    pub(super) fn draw(&mut self, rows: &mut Vec<String>, shimmer: shimmer::ShimmerFrame) -> bool {
        let mut animated = false;
        let r = &mut self.renderer;
        let history = &r.history;
        let cols = r.size.0;
        r.links.clear();
        for row in 0..r.viewport.height {
            let index = r.viewport.top + row;
            let (id, offset) = history.start(index);
            // Agent history is unpadded, so the offset indexes the activity directly.
            if let Some(group) = self.chat.activities.get(&id) {
                let layout = &history.activity[&id];
                animated |= layout.animation(group, layout.rows[offset], 0).0;
            }
            let x = self.x;
            let mut line = format!("\x1b[{};{x}H{RESET}\x1b[K", self.top + row + 1);
            let role = self.chat.messages[id].0;
            if matches!(role, '←' | '→' | '✓' | '×' | '!') {
                let (mark, text) = history.line(&self.chat, index);
                let color = match role {
                    '✓' => "\x1b[32m",
                    '×' => status_style(Status::Stopped),
                    '!' => "\x1b[31m",
                    _ => ACCENT,
                };
                write!(line, " {color}{mark} {text}").unwrap();
            } else {
                if role == '›'
                    && let Some(surface) = &history.surface
                {
                    write!(line, "{surface}{:cols$}\x1b[{x}G", "").unwrap();
                }
                history.draw_entry(
                    &self.chat,
                    index,
                    (&mut line, &mut r.links),
                    (
                        row,
                        x - 1,
                        copy_column(cols)
                            .filter(|_| r.viewport.hovered_action_index == Some(index))
                            .map(|col| col + x - 1),
                    ),
                    &[],
                    shimmer,
                );
            }
            line.push_str(RESET);
            rows.push(line);
        }
        animated
    }
}
