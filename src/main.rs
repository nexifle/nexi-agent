#[cfg(test)]
mod cases_b1;
#[cfg(test)]
mod cases_b2;
#[cfg(test)]
mod cases_b3;
mod chat;
mod config;
mod llm;
mod markdown;
mod session;
mod storage;
mod team;
mod usage;
mod view;
mod wizard;

use chat::{Chat, SessionAction};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::termios::{self, OptionalActions, SpecialCodeIndex, Termios};
use std::io::{self, IsTerminal, Write, stdin, stdout};

struct Terminal(Termios);

impl Terminal {
    fn enter() -> io::Result<Self> {
        if !stdin().is_terminal() || !stdout().is_terminal() {
            return Err(io::Error::other("Run nexi in an interactive terminal."));
        }
        let original = termios::tcgetattr(stdin())?;
        let mut raw = original.clone();
        raw.make_raw();
        // Wake periodically to detect resizes even without keyboard input.
        raw.special_codes[SpecialCodeIndex::VMIN] = 0;
        raw.special_codes[SpecialCodeIndex::VTIME] = 2;
        termios::tcsetattr(stdin(), OptionalActions::Now, &raw)?;
        let terminal = Self(original);
        // Request distinct modified Enter keys via xterm modifyOtherKeys and Kitty.
        stdout().write_all(b"\x1b[?1049h\x1b[?2004h\x1b[>4;1m\x1b[>1u\x1b[?1006h\x1b[?1002h")?;
        // Query only when we can render the returned RGB accurately. Never wait
        // for a response or change the terminal's configured palette.
        if matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        ) || std::env::var("TERM")
            .is_ok_and(|term| term.ends_with("-direct") || term == "xterm-kitty")
        {
            stdout().write_all(b"\x1b]11;?\x1b\\")?;
        }
        stdout().flush()?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(stdin(), OptionalActions::Now, &self.0);
        let _ = stdout().write_all(
            b"\x1b[0m\x1b[?1002l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[<u\x1b[>4m\x1b[?1049l",
        );
        let _ = stdout().flush();
    }
}

fn plain_text(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|b| matches!(b, b'\t' | b'\r' | b'\n' | 32..=126 | 128..))
}

// Older terminals can send an unmarked paste over multiple reads. Only
// coalesce plain-text bursts, never wait on ordinary single key presses.
fn read_input(input: &impl std::os::fd::AsFd, chat: &mut Chat, bytes: &[u8]) -> io::Result<bool> {
    // While the wizard owns the composer every byte is a key press: never
    // coalesce a burst into a composer paste.
    if chat.wizard.is_some() {
        return Ok(chat.input(bytes));
    }
    if bytes.len() < 2 || !chat.idle_input() || !plain_text(bytes) {
        return Ok(chat.input(bytes));
    }
    let mut burst = bytes.to_vec();
    let mut buffer = [0; 4096];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 8_000_000,
    };
    let mut fds = [PollFd::new(input, PollFlags::IN)];
    while poll(&mut fds, Some(&timeout))? != 0 {
        let count = rustix::io::read(input, &mut buffer[..])?;
        let next = &buffer[..count];
        if count == 0 || !plain_text(next) {
            chat.insert_paste(burst);
            return Ok(chat.input(next));
        }
        burst.extend_from_slice(next);
    }
    // A slow source can split a UTF-8 character across bursts.
    if let Err(err) = std::str::from_utf8(&burst)
        && err.error_len().is_none()
    {
        let partial = burst.split_off(err.valid_up_to());
        chat.insert_paste(burst);
        return Ok(chat.input(&partial));
    }
    chat.insert_paste(burst);
    Ok(true)
}

// While a response or wizard task is in flight the loop must not block on
// stdin: wait briefly, then return to the top so `chat.tick()` can drain the
// async reply and repaint. `None` means "nothing readable yet".
fn wait_input(input: &impl std::os::fd::AsFd, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    let mut fds = [PollFd::new(input, PollFlags::IN)];
    if poll(&mut fds, Some(&timeout))? == 0 {
        return Ok(None);
    }
    Ok(Some(rustix::io::read(input, buffer)?))
}

fn open_image(path: &std::path::Path) -> io::Result<()> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(opener)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn apply_selection(
    chat: &mut Chat,
    session: &mut Option<session::Session>,
    selection: chat::picker::Selection,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use chat::picker::Selection;
    let effort_model = match selection {
        Selection::Model(id) => {
            let mut config = chat.config.clone();
            config.default_model = id.clone();
            match session {
                Some(active) => active.switch_model(config, &id)?,
                None => {
                    *session = session::Session::start_in(
                        config,
                        chat.config_path.clone(),
                        Some(id.clone()),
                        Vec::new(),
                        chat.directory.as_ref(),
                    )?
                    .session
                }
            }
            chat.config.default_model = id.clone();
            chat.model_override = Some(id);
            None
        }
        Selection::Effort(level) => {
            let active = session.as_ref().context("Select a model first")?;
            let id = chat.active_model_id().context("Select a model first")?;
            let mut config = chat.config.clone();
            if let Some(level) = level {
                config.effort_overrides.insert(id.clone(), level);
            } else {
                config.effort_overrides.remove(&id);
            }
            active.reconfigure(config.clone())?;
            chat.config = config;
            Some(id)
        }
    };
    if let Err(error) = chat
        .config
        .save_choice(&chat.config_path, effort_model.as_deref())
    {
        chat.messages.push((
            '!',
            format!("Selection applied but could not save configuration: {error}"),
        ));
        chat.scroll.push(chat::Scroll::Bottom);
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let mut directory = storage::SessionDir::open()?;
    let start = session::Session::load(&mut directory)?;
    let mut session = start.session;
    let loaded_config = start.config;
    let loaded_path = start.path;
    let terminal = Terminal::enter()?;
    let mut chat = Chat::default();
    chat.restore_chat(directory)?;
    chat.model_override = start.pinned;
    chat.backspace_is_bs = terminal.0.special_codes[SpecialCodeIndex::VERASE] == 8;
    chat.status = session.as_ref().map(|s| s.status());
    let cwd = std::env::current_dir()?;
    chat.workdir = std::env::home_dir()
        .and_then(|home| cwd.strip_prefix(home).ok())
        .map(|relative| std::path::PathBuf::from("~").join(relative))
        .unwrap_or(cwd)
        .display()
        .to_string();
    // First run (no config yet): the wizard still knows where to save.
    chat.config_path = loaded_path
        .clone()
        .unwrap_or_else(|| config::Config::path().unwrap_or_default());
    if let Some(session) = &session {
        chat.config = session.config();
        chat.config_path = session.path.clone();
        chat.effort = session.effort();
        chat.context_window = session.context_window();
    } else if let Some(config) = loaded_config {
        chat.config = config;
    }
    let mut renderer = view::Renderer::default();
    // X11 owns clipboard data only while the handle stays alive.
    let mut clipboard = None;
    let mut feedback_until = None;
    let mut previous_size = None;
    let mut buffer = [0u8; 4096];
    loop {
        // Async wizard work (model fetch, connection test, a save) must
        // repaint without waiting for the next keystroke.
        if chat.tick() {
            previous_size = None;
        }
        // A wizard save applies to the running session without a restart: the
        // worker receives the new client and the footer updates immediately.
        if chat.take_config_change().is_some() {
            let config = chat.config.clone();
            previous_size = None;
            match &session {
                Some(active) => match active.reconfigure(config.clone()) {
                    Ok(()) => {
                        chat.status = Some(active.status());
                        chat.effort = active.effort();
                        chat.context_window = active.context_window();
                    }
                    // The old client keeps working: show why the save did not
                    // take effect instead of failing silently.
                    Err(error) => {
                        chat.messages.push(('!', error.to_string()));
                        chat.scroll.push(chat::Scroll::Bottom);
                    }
                },
                // First valid configuration while in local mode: start the
                // worker now so the very next prompt reaches the new endpoint.
                None => {
                    if config.select(None).is_ok() {
                        match session::Session::start_in(
                            config.clone(),
                            chat.config_path.clone(),
                            None,
                            Vec::new(),
                            chat.directory.as_ref(),
                        ) {
                            Ok(start) => {
                                if let Some(started) = start.session {
                                    chat.status = Some(started.status());
                                    chat.effort = started.effort();
                                    chat.context_window = started.context_window();
                                    session = Some(started);
                                }
                            }
                            Err(error) => {
                                chat.messages.push(('!', error.to_string()));
                                chat.scroll.push(chat::Scroll::Bottom);
                            }
                        }
                    }
                }
            }
        }
        // A wizard save can delete the provider/model the session points at.
        // Drop the client and continue in local mode instead of keeping a
        // session that can no longer build a request.
        if session.is_some() && chat.model_override.is_none() && chat.config.select(None).is_err() {
            session = None;
            chat.status = None;
            chat.effort = None;
            chat.context_window = None;
            previous_size = None;
        }
        chat.team = session.as_ref().map(|s| s.team.clone());
        if let Some(team) = &chat.team {
            team.save(false)?;
            if let Some(count) = team.running_count_if_changed() {
                if chat.panel.is_some() || count != chat.running_agents {
                    previous_size = None;
                }
                chat.running_agents = count;
            }
        } else {
            chat.running_agents = 0;
        }
        // Poll unconditionally: besides prompt replies the worker reports a
        // failed client rebuild here, which must reach the chat as an error.
        if let Some(session) = &session {
            // Batch queued deltas into one frame while keeping input responsive.
            for _ in 0..512 {
                let Some(event) = session.poll()? else { break };
                match event {
                    session::Event::Progress(progress) => {
                        let before = chat.messages.len();
                        chat.progress(progress);
                        if chat.messages.len() != before {
                            chat.save_chat()?;
                        }
                    }
                    session::Event::Delta(text, usage, estimate) => {
                        chat.update_usage(usage, estimate);
                        if !text.is_empty() {
                            chat.append_delta(&text);
                        }
                    }
                    session::Event::RequestUsage(usage, estimate) => {
                        chat.commit_usage(usage, estimate);
                    }
                    session::Event::Finished(reply) => {
                        chat.finish(reply);
                        if let Some(prompt) = chat.submission.take() {
                            session.send(prompt)?;
                        }
                        chat.save_chat()?;
                    }
                }
                previous_size = None;
            }
        }
        if feedback_until.is_some_and(|end| std::time::Instant::now() >= end) {
            feedback_until = None;
            renderer.feedback = None;
            previous_size = None;
        }
        let size = termios::tcgetwinsize(stdout())?;
        let dimensions = (size.ws_col as usize, size.ws_row as usize);
        if previous_size != Some(dimensions) {
            let frame = renderer.render(&mut chat, dimensions);
            stdout().write_all(frame.as_bytes())?;
            stdout().flush()?;
            previous_size = Some(dimensions);
        }
        let count = if chat.waiting
            || chat.picker_escape_pending()
            || chat.wizard.as_ref().is_some_and(|wizard| wizard.busy())
        {
            wait_input(&stdin(), &mut buffer[..])?.unwrap_or_default()
        } else {
            rustix::io::read(stdin(), &mut buffer[..])?
        };
        if count == 0 {
            if chat.expire_escape() {
                previous_size = None;
            }
        } else {
            let before = chat.messages.len();
            let keep_running = read_input(&stdin(), &mut chat, &buffer[..count])?;
            if chat.messages.len() != before
                || (chat.waiting
                    && (!keep_running || matches!(chat.session_action, Some(SessionAction::New))))
            {
                chat.save_chat()?;
            }
            if !keep_running {
                if let Some(team) = &chat.team {
                    team.save(chat.waiting || chat.running_agents > 0)?;
                }
                return Ok(());
            }
            if let Some(selection) = chat.selection.take() {
                match apply_selection(&mut chat, &mut session, selection) {
                    Ok(()) => {
                        chat.status = session.as_ref().map(|s| s.status());
                        chat.effort = session.as_ref().and_then(|s| s.effort());
                        chat.context_window = session.as_ref().and_then(|s| s.context_window());
                        chat.picker = None;
                    }
                    Err(error) => {
                        if let Some(picker) = &mut chat.picker {
                            picker.error = error.to_string();
                        }
                    }
                }
            }
            if let Some(action) = chat.session_action.take() {
                let switch = || -> anyhow::Result<()> {
                    let path = match action {
                        SessionAction::Compact => {
                            let message = match session.as_ref().map(session::Session::compact) {
                                None => ('!', "No active model context to compact.".into()),
                                Some(Ok(false)) => ('·', "Nothing to compact.".into()),
                                Some(Ok(true)) => {
                                    ('·', "Context compacted. Chat history preserved.".into())
                                }
                                Some(Err(e)) => {
                                    ('!', chat::clean(&format!("Could not compact context: {e}")))
                                }
                            };
                            chat.messages.push(message);
                            chat.scroll.push(chat::Scroll::Bottom);
                            return Ok(());
                        }
                        SessionAction::New => None,
                        SessionAction::Resume(path) => {
                            if chat.directory.as_ref().is_some_and(|d| d.path() == path) {
                                return Ok(());
                            }
                            Some(path)
                        }
                        SessionAction::Exit => unreachable!("Exit is handled by the input loop"),
                    };
                    if let Some(team) = &chat.team {
                        team.save(chat.waiting || chat.running_agents > 0)?;
                    }
                    let dir = match path {
                        None => storage::SessionDir::open()?,
                        Some(path) => storage::SessionDir::resume(path)?,
                    };
                    let next = session::Session::start_in(
                        chat.config.clone(),
                        chat.config_path.clone(),
                        chat.model_override.clone(),
                        Vec::new(),
                        Some(&dir),
                    )?;
                    chat.switch_chat(dir)?;
                    session = next.session;
                    chat.status = session.as_ref().map(|s| s.status());
                    chat.effort = session.as_ref().and_then(|s| s.effort());
                    chat.context_window = session.as_ref().and_then(|s| s.context_window());
                    renderer.reset_session();
                    feedback_until = None;
                    Ok(())
                };
                match switch() {
                    Ok(()) => chat.picker = None,
                    Err(e) => {
                        if let Some(p) = &mut chat.picker {
                            p.error = e.to_string();
                        } else {
                            chat.messages.push((
                                '!',
                                chat::clean(&format!("Could not start a new session: {e}")),
                            ));
                            chat.scroll.push(chat::Scroll::Bottom);
                        }
                    }
                }
            }
            if let Some(bg) = chat.background.take() {
                renderer.set_background(bg);
            }
            if let Some(id) = renderer.copy_target(&mut chat) {
                let handle = clipboard.get_or_insert_with(arboard::Clipboard::new);
                let success = handle
                    .as_mut()
                    .is_ok_and(|c| c.set_text(chat.copy_text(id)).is_ok());
                if !success {
                    clipboard = None;
                }
                renderer.feedback = Some((id, success));
                feedback_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(1500));
            }
            if let Some((col, row)) = chat.link_click.take()
                && let Some(path) = renderer.image_at(col, row)
                && let Err(error) = open_image(path)
            {
                chat.messages
                    .push(('!', format!("Failed to open image ({error})")));
                chat.scroll.push(chat::Scroll::Bottom);
            }
            if let Some(session) = &session {
                while chat.cancel_steer_requested > 0 {
                    chat.cancel_steer_requested -= 1;
                    let Some(id) = chat.last_dispatched_steer_id() else {
                        chat.cancel_steer_requested = 0;
                        break;
                    };
                    if session.cancel_steer(id) {
                        chat.restore_steer(id);
                    } else {
                        // The worker drains pending steers atomically, so none remain to cancel.
                        chat.cancel_steer_requested = 0;
                        break;
                    }
                }
                if let Some(prompt) = chat.submission.take() {
                    session.send(prompt)?;
                }
                if !chat.stop_requested {
                    for (id, prompt) in chat.pending_steer_dispatches() {
                        if session.steer(id, prompt) {
                            chat.mark_steer_dispatched(id);
                        }
                    }
                }
            }
            previous_size = None;
        }
        if std::mem::take(&mut chat.stop_requested)
            && let Some(session) = &session
        {
            session.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn unmarked_paste_across_reads_and_separate_enter() {
        let (input, mut writer) = UnixStream::pair().unwrap();
        let mut chat = Chat::default();
        writer.write_all(b"\nbeta\rgamma\r").unwrap();
        assert!(read_input(&input, &mut chat, b"alpha\r").unwrap());
        assert_eq!(chat.draft, "alpha\nbeta\ngamma\n");
        assert!(chat.messages.is_empty());
        assert!(read_input(&input, &mut chat, b"\r").unwrap());
        assert_eq!(chat.messages.len(), 1);
        writer.write_all(&b"more\r".repeat(2000)).unwrap();
        assert!(read_input(&input, &mut chat, b"first\r").unwrap());
        assert_eq!(chat.draft, "[#2001 lines]");
        assert!(read_input(&input, &mut chat, b"\x7f").unwrap());
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn fragmented_unicode_and_bracketed_input() {
        let (input, _writer) = UnixStream::pair().unwrap();
        let mut chat = Chat::default();
        for bytes in [
            b"X\xe7\x95".as_slice(),
            b"\x8c",
            b"\x1b[20",
            b"0~a\rb",
            b"c\rd",
            b"\x1b[201~",
        ] {
            assert!(read_input(&input, &mut chat, bytes).unwrap());
        }
        assert_eq!(chat.draft, "X界a\nbc\nd");
        assert!(chat.messages.is_empty());
    }
}
