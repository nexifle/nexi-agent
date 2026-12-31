//! Immediate, non-blocking `!`-prefixed shell execution from the composer.
//!
//! Commands run independently of the active LLM turn: they never steer, queue,
//! interrupt, or wake the model, and their transcript entries use the dedicated
//! `'$'` role so prompt indexing and tool activity stay untouched.

use super::{Body, Chat, History, Scroll, slash};
#[cfg(unix)]
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_setfl},
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, setsid, waitid},
};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::{
    io::{self, PipeReader, Read},
    ops::Range,
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const POLL: Duration = Duration::from_millis(15);
const TRUNCATION_NOTICE: &str = "[Output truncated; showing last 32 KB]";

#[derive(Clone, Debug, PartialEq, Eq)]
enum ShellOutcome {
    Exited(i32),
    #[cfg(unix)]
    Signaled(i32),
    Stopped,
    SpawnFailed(String),
}

struct JobState {
    raw: Vec<u8>,
    truncated: bool,
    done: Option<ShellOutcome>,
    dirty: bool,
}

impl JobState {
    fn new() -> Self {
        Self {
            raw: Vec::new(),
            truncated: false,
            done: None,
            dirty: false,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= MAX_OUTPUT_BYTES {
            self.raw.clear();
            self.raw
                .extend_from_slice(&bytes[bytes.len() - MAX_OUTPUT_BYTES..]);
            self.truncated = true;
        } else {
            let overflow = (self.raw.len() + bytes.len()).saturating_sub(MAX_OUTPUT_BYTES);
            if overflow > 0 {
                self.raw.drain(..overflow);
                self.truncated = true;
            }
            self.raw.extend_from_slice(bytes);
        }
        self.dirty = true;
    }

    fn finish(&mut self, outcome: ShellOutcome) {
        self.done = Some(outcome);
        self.dirty = true;
    }
}

struct ActiveJob {
    message_id: usize,
    header: String,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<JobState>>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct Runner {
    cwd: Option<PathBuf>,
    jobs: Vec<ActiveJob>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        for job in &self.jobs {
            job.cancel.store(true, Ordering::Release);
        }
        for job in &mut self.jobs {
            if let Some(handle) = job.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Runner {
    pub(super) fn set_cwd(&mut self, cwd: Option<PathBuf>) {
        self.cwd = cwd;
    }

    pub(super) fn cwd(&self) -> Option<&PathBuf> {
        self.cwd.as_ref()
    }

    pub(super) fn has_running(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(super) fn is_running(&self, message_id: usize) -> bool {
        self.jobs.iter().any(|job| job.message_id == message_id)
    }

    pub(super) fn stop_running(&mut self) -> bool {
        if self.jobs.is_empty() {
            return false;
        }
        for job in &self.jobs {
            job.cancel.store(true, Ordering::Release);
        }
        true
    }

    pub(super) fn spawn(&mut self, message_id: usize, command: String) -> String {
        let header = super::first_line_clean(&command);
        let cwd = match self
            .cwd
            .clone()
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)
        {
            Ok(cwd) => cwd,
            Err(err) => {
                let outcome = ShellOutcome::SpawnFailed(err.to_string());
                return format_message(&header, "", false, Some(&outcome));
            }
        };
        let process = match Process::spawn(&command, &cwd) {
            Ok(process) => process,
            Err(err) => {
                let outcome = ShellOutcome::SpawnFailed(err.to_string());
                return format_message(&header, "", false, Some(&outcome));
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(JobState::new()));
        let worker_cancel = cancel.clone();
        let worker_state = state.clone();
        let spawned = thread::Builder::new()
            .name("nexi-shell".into())
            .spawn(move || supervise(process, worker_cancel, worker_state));
        match spawned {
            Ok(handle) => {
                self.jobs.push(ActiveJob {
                    message_id,
                    header: header.clone(),
                    cancel,
                    state,
                    handle: Some(handle),
                });
                format_message(&header, "", false, None)
            }
            Err(err) => {
                let outcome = ShellOutcome::SpawnFailed(err.to_string());
                format_message(&header, "", false, Some(&outcome))
            }
        }
    }

    pub(super) fn poll(&mut self) -> Vec<(usize, String, bool)> {
        let mut updates = Vec::new();
        let mut finished = Vec::new();
        for (index, job) in self.jobs.iter().enumerate() {
            let mut state = job.state.lock().unwrap();
            let done = state.done.clone();
            if state.dirty || done.is_some() {
                let dirty = std::mem::take(&mut state.dirty);
                if dirty {
                    let body = decode_output(&state.raw, state.truncated);
                    let text = format_message(&job.header, &body, state.truncated, done.as_ref());
                    updates.push((job.message_id, text, done.is_some()));
                }
                if done.is_some() {
                    finished.push(index);
                }
            }
        }
        for index in finished.into_iter().rev() {
            let mut job = self.jobs.remove(index);
            if let Some(handle) = job.handle.take() {
                let _ = handle.join();
            }
        }
        updates
    }
}

struct Process {
    #[cfg(windows)]
    job: crate::windows::Job,
    child: Child,
    pipe: PipeReader,
    eof: bool,
    reaped: bool,
}

impl Process {
    fn spawn(command: &str, cwd: &Path) -> io::Result<Self> {
        let (pipe, writer) = io::pipe()?;
        #[cfg(unix)]
        fcntl_setfl(&pipe, OFlags::NONBLOCK)?;
        #[cfg(unix)]
        let mut cmd = std::process::Command::new("/bin/sh");
        #[cfg(windows)]
        let mut cmd = crate::windows::shell(command);
        #[cfg(unix)]
        cmd.arg("-c").arg(command);
        cmd.current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        // SAFETY: setsid() is async-signal-safe, allocates nothing, and touches
        // no parent state; it starts a new session/process group (pgid == pid)
        // and detaches the child from the host's controlling terminal (/dev/tty)
        // so interactive subshells cannot steal the TTY and trigger SIGTTIN.
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| setsid().map(|_| ()).map_err(io::Error::from));
        }
        #[cfg(unix)]
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let mut child = cmd.spawn()?;
        #[cfg(windows)]
        let job = crate::windows::Job::attach(&mut child)?;
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
            pipe,
            eof: false,
            reaped: false,
        })
    }

    fn exited(&self) -> io::Result<bool> {
        // Keep the leader waitable until its process group has been signalled.
        #[cfg(unix)]
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        #[cfg(unix)]
        {
            Ok(waitid(WaitId::Pid(Pid::from_child(&self.child)), flags)?.is_some())
        }
        #[cfg(windows)]
        {
            crate::windows::exited(&self.child)
        }
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        #[cfg(windows)]
        self.job.kill();
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }

    #[cfg(windows)]
    fn wait_for_output(&self, delay: Duration) {
        std::thread::sleep(delay)
    }
    #[cfg(unix)]
    fn wait_for_output(&self, delay: Duration) {
        if self.eof {
            thread::sleep(delay);
        } else {
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: delay.subsec_nanos() as _,
            };
            let mut fds = [PollFd::new(&self.pipe, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&timeout));
        }
    }

    fn drain(&mut self, state: &Mutex<JobState>) -> io::Result<bool> {
        let mut buf = [0u8; 16 * 1024];
        let mut progress = false;
        for _ in 0..32 {
            #[cfg(windows)]
            if !crate::windows::pipe_ready(&self.pipe)? {
                return Ok(false);
            }
            match self.pipe.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    progress = true;
                    state.lock().unwrap().append(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(progress)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.reap();
        }
    }
}

fn supervise(mut process: Process, cancel: Arc<AtomicBool>, state: Arc<Mutex<JobState>>) {
    let mut cancelled = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            cancelled = true;
            break;
        }
        match process.exited() {
            Ok(true) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(false) => {}
        }
        let Ok(progress) = process.drain(&state) else {
            break;
        };
        if !progress {
            process.wait_for_output(POLL);
        }
    }
    let exit = process.reap().ok();
    let _ = process.drain(&state);
    let outcome = if cancelled {
        ShellOutcome::Stopped
    } else if let Some(status) = exit {
        if let Some(code) = status.code() {
            ShellOutcome::Exited(code)
        } else {
            #[cfg(unix)]
            if let Some(sig) = status.signal() {
                ShellOutcome::Signaled(sig)
            } else {
                ShellOutcome::Exited(1)
            }
            #[cfg(windows)]
            {
                ShellOutcome::Exited(1)
            }
        }
    } else {
        ShellOutcome::Exited(1)
    };
    state.lock().unwrap().finish(outcome);
}

fn decode_output(raw: &[u8], truncated: bool) -> String {
    let mut start = 0;
    if truncated {
        while start < raw.len() && start < 3 && (raw[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
    }
    let lossy = String::from_utf8_lossy(&raw[start..]);
    let normalized = lossy.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = crate::team::strip_ansi(&normalized);
    let cleaned = super::clean(&stripped);
    cleaned.trim_end_matches('\n').to_owned()
}

fn format_message(
    header: &str,
    body: &str,
    truncated: bool,
    outcome: Option<&ShellOutcome>,
) -> String {
    let mut out = String::from(header);
    if truncated {
        out.push('\n');
        out.push_str(TRUNCATION_NOTICE);
    }
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
    }
    match outcome {
        None => out.push_str("\nRunning…"),
        Some(ShellOutcome::Exited(0)) => {
            if body.is_empty() && !truncated {
                out.push_str("\n(no output)");
            }
        }
        Some(ShellOutcome::Exited(code)) => {
            out.push_str(&format!("\nExited with status {code}"));
        }
        #[cfg(unix)]
        Some(ShellOutcome::Signaled(sig)) => {
            out.push_str(&format!("\nTerminated by signal {sig}"));
        }
        Some(ShellOutcome::Stopped) => {
            out.push_str("\nStopped");
        }
        Some(ShellOutcome::SpawnFailed(err)) => {
            out.push_str(&format!(
                "\nFailed to start shell: {}",
                super::clean(err).replace('\n', " ")
            ));
        }
    }
    out
}

impl Chat {
    /// Sets the working directory used by `!`-prefixed composer shell commands.
    pub fn attach_shell_cwd(&mut self, cwd: &Path) {
        self.shell.set_cwd(Some(cwd.to_path_buf()));
    }

    /// Byte range of the leading `!` prefix when the composer holds a shell command.
    pub fn shell_prefix_range(&self) -> Option<Range<usize>> {
        let trimmed = self.draft.trim_start();
        trimmed.starts_with('!').then(|| {
            let start = self.draft.len() - trimmed.len();
            start..start + 1
        })
    }

    /// Whether any composer shell command is still running.
    pub fn has_running_shell(&self) -> bool {
        self.shell.has_running()
    }

    /// Whether the shell command stored at `message_id` is still running.
    pub fn is_shell_running(&self, message_id: usize) -> bool {
        self.shell.is_running(message_id)
    }

    /// Lowest message index updated by a shell command since the last render.
    pub(crate) fn take_shell_dirty(&mut self) -> Option<usize> {
        self.shell_dirty.take()
    }

    /// Whether a shell command finished (or failed to start) and should be persisted.
    pub fn take_shell_save_needed(&mut self) -> bool {
        std::mem::take(&mut self.shell_save_needed)
    }

    pub(super) fn stop_running_shells(&mut self) -> bool {
        self.shell.stop_running()
    }

    fn mark_shell_dirty(&mut self, id: usize) {
        self.shell_dirty = Some(self.shell_dirty.map_or(id, |prev| prev.min(id)));
    }

    pub(super) fn run_shell(&mut self) {
        if self
            .attachments
            .iter()
            .any(|a| matches!(a.body, Body::Image(_)))
        {
            self.messages.push((
                '!',
                "Remove image attachments before running a shell command.".into(),
            ));
            self.scroll.push(Scroll::Bottom);
            return;
        }
        let prompt = self.prompt();
        let command = prompt
            .text
            .trim_start()
            .strip_prefix('!')
            .unwrap_or_default()
            .trim();
        let empty = command.is_empty();
        let command = command.to_owned();
        self.undo = History::default();
        self.redo = History::default();
        self.typing = false;
        self.browse = None;
        self.menu = slash::Menu::default();
        self.attachments.clear();
        self.draft.clear();
        self.cursor = 0;
        if empty {
            self.messages.push(('!', "Usage: !<command>".into()));
            self.scroll.push(Scroll::Bottom);
            return;
        }
        self.history.record(&prompt.text);
        let id = self.messages.len();
        let initial = self.shell.spawn(id, command);
        self.messages.push(('$', initial));
        self.scroll.push(Scroll::Bottom);
        self.mark_shell_dirty(id);
        if !self.shell.is_running(id) {
            self.shell_save_needed = true;
        }
    }

    pub(super) fn tick_shell(&mut self) -> bool {
        let mut redraw = false;
        for (id, text, finished) in self.shell.poll() {
            if let Some(slot) = self.messages.get_mut(id)
                && slot.0 == '$'
            {
                slot.1 = text;
                self.journal.changed(id);
                self.mark_shell_dirty(id);
            }
            if finished {
                self.shell_save_needed = true;
            }
            redraw = true;
        }
        redraw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::clean;
    use crate::storage::SessionDir;
    use std::time::Instant;

    fn wait_until(chat: &mut Chat, condition: impl Fn(&Chat) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition(chat) {
            assert!(Instant::now() < deadline, "timed out waiting for shell");
            chat.tick();
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn executes_immediately_in_local_waiting_compacting_and_stopping_states() {
        for (status, waiting, compacting, stopping) in [
            (None, false, false, false),
            (Some("model".into()), false, false, false),
            (Some("model".into()), true, false, false),
            (Some("model".into()), false, true, false),
            (Some("model".into()), true, false, true),
        ] {
            let mut chat = Chat {
                status,
                waiting,
                compacting,
                stopping,
                ..Default::default()
            };
            chat.input(b"!echo immediate-ok\r");
            assert!(chat.draft.is_empty());
            assert!(chat.submission.is_none());
            assert!(chat.steers.is_empty());
            assert_eq!(chat.waiting, waiting);
            assert_eq!(chat.compacting, compacting);
            assert_eq!(chat.stopping, stopping);
            assert_eq!(chat.history.entry(0), Some("!echo immediate-ok"));
            assert_eq!(chat.messages[0].0, '$');
            wait_until(&mut chat, |c| !c.has_running_shell());
            assert_eq!(chat.messages[0].1, "echo immediate-ok\nimmediate-ok");
            assert!(chat.take_shell_save_needed());
        }
    }

    #[test]
    fn concurrent_shell_does_not_disturb_active_llm_streaming_message() {
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        chat.append_delta("First ");
        let stream_id = chat.streaming.unwrap();
        assert_eq!(stream_id, 0);
        chat.input(b"!sleep 0.05 && echo from-shell\r");
        let shell_id = 1;
        assert_eq!(chat.messages[shell_id].0, '$');
        assert_eq!(chat.streaming, Some(stream_id));
        chat.append_delta("part");
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert_eq!(chat.messages[stream_id], ('●', "First part".into()));
        assert_eq!(
            chat.messages[shell_id],
            ('$', "sleep 0.05 && echo from-shell\nfrom-shell".into())
        );
        assert_eq!(chat.take_shell_dirty(), Some(shell_id));
        assert!(chat.waiting);
        assert!(chat.steers.is_empty());
    }

    #[test]
    fn multiple_concurrent_shell_commands_run_independently() {
        let mut chat = Chat::default();
        chat.input(b"!sleep 0.08 && echo slow\r");
        chat.input(b"!echo fast\r");
        assert_eq!(chat.messages.len(), 2);
        assert!(chat.is_shell_running(0));
        wait_until(&mut chat, |c| !c.is_shell_running(1));
        assert_eq!(chat.messages[1].1, "echo fast\nfast");
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert_eq!(chat.messages[0].1, "sleep 0.08 && echo slow\nslow");
    }

    #[test]
    fn validates_empty_command_image_attachment_and_expands_text_paste() {
        let mut chat = Chat::default();
        chat.input(b"!\r");
        assert!(chat.draft.is_empty());
        assert_eq!(chat.messages[0], ('!', "Usage: !<command>".into()));

        chat.input(b"   !   \r");
        assert!(chat.draft.is_empty());
        assert_eq!(chat.messages[1], ('!', "Usage: !<command>".into()));

        // Image attachment refuses execution and leaves draft & attachment untouched.
        chat.input(b"!echo nope ");
        chat.attach_image(1, PathBuf::from("/tmp/image-1.png"));
        let saved_draft = chat.draft.clone();
        chat.input(b"\r");
        assert_eq!(chat.draft, saved_draft);
        assert_eq!(
            chat.messages[2],
            (
                '!',
                "Remove image attachments before running a shell command.".into()
            )
        );
        chat.attachments.clear();
        chat.draft.clear();
        chat.cursor = 0;

        // Text paste attachment expands into the shell command.
        chat.input(b"!printf '%s\\n' ");
        let long_paste = (0..35)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        chat.insert_paste(long_paste.into_bytes());
        assert!(chat.draft.contains("[#35 lines]"));
        chat.input(b"\r");
        assert!(chat.draft.is_empty());
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert!(chat.messages[3].1.contains("line0"));
        assert!(chat.messages[3].1.contains("line34"));
    }

    #[test]
    fn captures_stdout_stderr_empty_exit_code_sanitization_and_truncation() {
        let mut chat = Chat::default();

        // stdout + stderr
        chat.input(b"!echo out; echo err >&2\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert!(chat.messages[0].1.contains("out"));
        assert!(chat.messages[0].1.contains("err"));

        // empty output
        chat.input(b"!true\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert_eq!(chat.messages[1].1, "true\n(no output)");

        // non-zero exit code
        chat.input(b"!echo boom; exit 7\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert_eq!(
            chat.messages[2].1,
            "echo boom; exit 7\nboom\nExited with status 7"
        );

        // ANSI and control characters are sanitized so clean(&text) == text.
        chat.input(b"!printf '\\033[31mred\\033[0m\\x07\\rprogress\\n'\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        let sanitized = &chat.messages[3].1;
        assert!(!sanitized.contains('\x1b'));
        assert!(!sanitized.contains('\x07'));
        assert!(sanitized.contains("red"));
        assert!(sanitized.contains("progress"));
        assert_eq!(clean(sanitized), *sanitized);

        // Large output truncates to last 32 KB with notice and valid UTF-8.
        chat.input(b"!python3 -c \"import sys; sys.stdout.write('a'*40000 + 'TAIL')\" 2>/dev/null || { printf '%040000d' 0; printf TAIL; }\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        let truncated = &chat.messages[4].1;
        assert!(truncated.contains(TRUNCATION_NOTICE), "{truncated}");
        assert!(truncated.ends_with("TAIL"));
        assert!(truncated.len() < 34 * 1024, "{}", truncated.len());
        assert_eq!(clean(truncated), *truncated);
    }

    #[test]
    fn escape_cancels_running_shell_before_llm_turn_and_drop_kills_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let leaked = dir.path().join("leaked");
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        chat.attach_shell_cwd(dir.path());
        chat.input(b"!(trap '' TERM; sleep 0.35; touch leaked) & wait\r");
        assert!(chat.has_running_shell());
        chat.input(b"\x1b");
        chat.expire_escape();
        assert!(!chat.stop_requested);
        assert!(chat.waiting);
        wait_until(&mut chat, |c| !c.has_running_shell());
        assert!(chat.messages[0].1.ends_with("\nStopped"));
        thread::sleep(Duration::from_millis(400));
        assert!(!leaked.exists());

        // Second Esc stops the LLM turn once no shell command is running.
        chat.input(b"\x1b");
        chat.expire_escape();
        assert!(chat.stop_requested);

        // Dropping Runner kills any running process group.
        let mut runner = Runner::default();
        runner.set_cwd(Some(dir.path().to_path_buf()));
        let leaked_drop = dir.path().join("leaked-drop");
        runner.spawn(
            0,
            "(trap '' TERM; sleep 0.35; touch leaked-drop) & wait".into(),
        );
        assert!(runner.has_running());
        drop(runner);
        thread::sleep(Duration::from_millis(400));
        assert!(!leaked_drop.exists());
    }

    #[test]
    fn supports_modified_terminal_encodings_for_submit_newline_and_cancel() {
        for (enter, escape) in [
            ("\r", "\x1b"),
            ("\x1b[13u", "\x1b[27u"),
            ("\x1b[27;1;13~", "\x1b[27;1;27~"),
        ] {
            let mut chat = Chat::default();
            chat.input(format!("!echo one\necho two{enter}").as_bytes());
            wait_until(&mut chat, |c| !c.has_running_shell());
            assert_eq!(chat.messages[0].1, "echo one …\none\ntwo");

            chat.input(format!("!sleep 10{enter}").as_bytes());
            assert!(chat.has_running_shell());
            chat.input(escape.as_bytes());
            chat.expire_escape();
            wait_until(&mut chat, |c| !c.has_running_shell());
            assert!(chat.messages[1].1.ends_with("\nStopped"));
        }
    }

    #[test]
    fn persists_restores_interrupted_and_keeps_fork_prompt_indices() {
        let root = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        let mut chat = Chat::default();
        chat.restore_chat(dir).unwrap();
        chat.input(b"first prompt\r");
        chat.input(b"!echo shell-saved\r");
        wait_until(&mut chat, |c| !c.has_running_shell());
        chat.messages.push(('●', "assistant reply".into()));
        chat.messages.push(('$', "sleep 30\nRunning…".into()));
        chat.save_chat().unwrap();

        // /fork ignores '$' rows when locating prompts.
        let forked = chat
            .prepare_fork(crate::chat::ForkTarget::BeforePrompt {
                prompt_index: 0,
                message_index: 0,
            })
            .unwrap();
        assert!(forked.empty_history);

        let path = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);

        let mut restored = Chat::default();
        restored
            .restore_chat(SessionDir::resume(path).unwrap())
            .unwrap();
        assert_eq!(
            restored.messages[1],
            ('$', "echo shell-saved\nshell-saved".into())
        );
        assert_eq!(restored.messages[3], ('$', "sleep 30\nInterrupted".into()));
    }

    #[cfg(windows)]
    #[test]
    fn shell_process_runs_in_its_own_job() {
        let mut process = Process::spawn("sleep 30", &std::env::current_dir().unwrap()).unwrap();
        assert!(process.job.contains(&process.child));
        process.job.kill();
        assert!(!process.child.wait().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn shell_process_is_session_leader_without_controlling_tty() {
        let cwd = std::env::current_dir().unwrap();
        let command = if cfg!(target_os = "macos") {
            "python3 -c 'import os, sys; p = int(sys.argv[1]); print(os.getsid(p), os.getpgid(p), p)' $$; if ( : < /dev/tty ) 2>/dev/null; then echo TTY_OPEN; else echo TTY_CLOSED; fi"
        } else {
            "ps -o sid=,pgid=,pid= -p $$; if ( : < /dev/tty ) 2>/dev/null; then echo TTY_OPEN; else echo TTY_CLOSED; fi"
        };
        let process = Process::spawn(command, &cwd).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(JobState::new()));
        supervise(process, cancel, state.clone());
        let guard = state.lock().unwrap();
        let output = decode_output(&guard.raw, guard.truncated);
        let mut lines = output.lines().map(str::trim).filter(|l| !l.is_empty());
        let ids: Vec<i32> = lines
            .next()
            .expect("ps output")
            .split_whitespace()
            .map(|n| n.parse().expect("numeric id"))
            .collect();
        assert_eq!(ids.len(), 3, "unexpected ps line: {output:?}");
        assert_eq!(ids[0], ids[2], "child must be session leader (sid == pid)");
        assert_eq!(
            ids[1], ids[2],
            "child must be process group leader (pgid == pid)"
        );
        assert_eq!(lines.next(), Some("TTY_CLOSED"), "{output:?}");
    }
}
