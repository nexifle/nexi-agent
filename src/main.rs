#[macro_use]
mod platform;
#[cfg(windows)]
mod console;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use console::{SignalWatcher, wait_input, window_size};
#[cfg(unix)]
fn window_size() -> io::Result<termios::Winsize> {
    retry_intr(|| termios::tcgetwinsize(stdout()))
}
mod ask;
mod chat;
mod cli;
mod commands;
mod config;
mod llm;
mod markdown;
mod mcp;
mod memory;
mod session;
mod skills;
mod storage;
mod tab;
mod team;
mod tool_display;
mod usage;
mod view;
mod wizard;

use chat::{Chat, SessionAction};
#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_setfl};
#[cfg(unix)]
use rustix::termios::{self, OptionalActions, SpecialCodeIndex, Termios};
use std::io::{self, IsTerminal, Write, stdin, stdout};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::process::ExitCode;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn configure_allocator() {
    // Limit glibc malloc arenas so short-lived background threads do not bloat
    // RSS across many concurrent nexi instances.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn configure_allocator() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_heap() {
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_heap() {}

#[cfg(unix)]
fn retry_intr<T>(mut op: impl FnMut() -> rustix::io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

fn signal_exit_code(sig: i32) -> ExitCode {
    ExitCode::from(u8::try_from(128 + sig).unwrap_or(1))
}

#[cfg(unix)]
static SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
static TERMINAL_RESTORED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static RESIZED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
const WATCHED_SIGNALS: [libc::c_int; 4] =
    [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGWINCH];

#[cfg(unix)]
extern "C" fn handle_signal(sig: libc::c_int) {
    if sig == libc::SIGWINCH {
        RESIZED.store(true, Ordering::Release);
        let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte = b'W';
            unsafe {
                let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
            }
        }
        return;
    }
    if SHUTDOWN_SIGNAL
        .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte = b'S';
            unsafe {
                let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
            }
        }
    } else if TERMINAL_RESTORED.load(Ordering::Acquire) {
        // Allow a second termination signal to abort hung post-restore teardown.
        unsafe {
            libc::_exit(128 + sig);
        }
    }
}

#[cfg(unix)]
struct SignalWatcher {
    wake: std::io::PipeReader,
    _wake_write: std::io::PipeWriter,
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
impl SignalWatcher {
    fn install() -> io::Result<Self> {
        let (wake_read, wake_write) = io::pipe()?;
        fcntl_setfl(&wake_read, OFlags::NONBLOCK)?;
        fcntl_setfl(&wake_write, OFlags::NONBLOCK)?;
        SHUTDOWN_SIGNAL.store(0, Ordering::SeqCst);
        TERMINAL_RESTORED.store(false, Ordering::Release);
        RESIZED.store(false, Ordering::Release);
        WAKE_WRITE_FD.store(wake_write.as_raw_fd(), Ordering::Release);

        let mut previous = Vec::with_capacity(WATCHED_SIGNALS.len());
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_signal as *const () as usize;
        action.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        for sig in WATCHED_SIGNALS {
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::sigaction(sig, &action, &mut old) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                for (prev_sig, prev_action) in previous.into_iter().rev() {
                    unsafe {
                        libc::sigaction(prev_sig, &prev_action, std::ptr::null_mut());
                    }
                }
                WAKE_WRITE_FD.store(-1, Ordering::Release);
                return Err(err);
            }
            previous.push((sig, old));
        }

        Ok(Self {
            wake: wake_read,
            _wake_write: wake_write,
            previous,
        })
    }

    fn signal(&self) -> Option<i32> {
        let sig = SHUTDOWN_SIGNAL.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    fn take_resized(&self) -> bool {
        RESIZED.swap(false, Ordering::AcqRel)
    }

    fn wake_fd(&self) -> &std::io::PipeReader {
        &self.wake
    }
}

#[cfg(unix)]
impl Drop for SignalWatcher {
    fn drop(&mut self) {
        WAKE_WRITE_FD.store(-1, Ordering::Release);
        for (sig, old) in self.previous.drain(..).rev() {
            unsafe {
                libc::sigaction(sig, &old, std::ptr::null_mut());
            }
        }
    }
}

struct Terminal {
    #[cfg(unix)]
    original: Termios,
    #[cfg(windows)]
    original: console::Modes,
    graphics: Option<view::images::TerminalGraphics>,
    restored: bool,
}

impl Terminal {
    fn enter(
        color_level: view::shimmer::ColorLevel,
        graphics: Option<view::images::TerminalGraphics>,
    ) -> io::Result<Self> {
        if !stdin().is_terminal() || !stdout().is_terminal() {
            return Err(io::Error::other("Run nexi in an interactive terminal."));
        }
        #[cfg(unix)]
        let original = {
            let original = retry_intr(|| termios::tcgetattr(stdin()))?;
            let mut raw = original.clone();
            raw.make_raw();
            // Wake periodically to detect resizes even without keyboard input.
            raw.special_codes[SpecialCodeIndex::VMIN] = 0;
            raw.special_codes[SpecialCodeIndex::VTIME] = 2;
            retry_intr(|| termios::tcsetattr(stdin(), OptionalActions::Now, &raw))?;
            original
        };
        #[cfg(windows)]
        let original = console::Modes::enter()?;
        let terminal = Self {
            original,
            graphics,
            restored: false,
        };
        stdout().write_all(tab::ENTER)?;
        // Request distinct modified Enter keys via xterm modifyOtherKeys and Kitty.
        stdout().write_all(b"\x1b[?1049h\x1b[?2004h\x1b[>4;1m\x1b[>1u\x1b[?1006h\x1b[?1002h")?;
        // Probe asynchronously; indexed terminals can also report their background.
        if color_level.supports_tint() {
            stdout().write_all(b"\x1b]11;?\x1b\\")?;
        }
        if color_level == view::shimmer::ColorLevel::TrueColor {
            stdout().write_all(b"\x1b]4;3;?\x1b\\")?;
        }
        // Query cell pixel size (XTWINOPS CSI 16t) when graphics are supported
        // so Sixel and Kitty previews can fit cells accurately even when the PTY
        // leaves ws_xpixel/ws_ypixel at zero.
        if graphics.is_some() {
            stdout().write_all(b"\x1b[16t")?;
        }
        stdout().flush()?;
        Ok(terminal)
    }

    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        #[cfg(unix)]
        let _ = retry_intr(|| termios::tcsetattr(stdin(), OptionalActions::Now, &self.original));
        if let Some(graphics) = self.graphics
            && matches!(
                graphics.protocol,
                view::images::ImageProtocol::Kitty | view::images::ImageProtocol::KittyLocalFile
            )
        {
            let clear = view::images::protocol::kitty_delete_all(graphics.tmux_passthrough);
            let _ = stdout().write_all(clear.as_bytes());
        }
        let _ = stdout().write_all(
            b"\x1b[0m\x1b[?2026l\x1b[?1003l\x1b[?1002l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[<u\x1b[>4m\x1b[?1049l",
        );
        let _ = stdout().write_all(tab::LEAVE);
        let _ = stdout().flush();
        #[cfg(windows)]
        self.original.restore();
        #[cfg(unix)]
        TERMINAL_RESTORED.store(true, Ordering::Release);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.restore();
    }
}

fn shutdown_gracefully(chat: &mut Chat, terminal: &mut Terminal, chat_save_pending: bool) {
    if chat.waiting || chat_save_pending {
        let _ = chat.save_chat();
    }
    if let Some(team) = &chat.team {
        let _ = team.save(chat.waiting || chat.running_agents > 0);
    }
    terminal.restore();
}

// DEC mode 2026 synchronized output lets supporting terminals present each
// frame atomically without tearing; terminals without it silently ignore it.
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
const OSC52_MAX_BYTES: usize = 74_994;

fn osc52_sequence(text: &str) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if text.len() > OSC52_MAX_BYTES {
        return None;
    }
    Some(format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(text)))
}

fn copy_to_clipboard(
    clipboard: &mut Option<Result<arboard::Clipboard, arboard::Error>>,
    text: &str,
    out: &mut impl Write,
) -> bool {
    let handle = clipboard.get_or_insert_with(arboard::Clipboard::new);
    if handle.as_mut().is_ok_and(|c| c.set_text(text).is_ok()) {
        return true;
    }
    *clipboard = None;
    if let Some(seq) = osc52_sequence(text) {
        return out.write_all(seq.as_bytes()).is_ok() && out.flush().is_ok();
    }
    false
}

fn write_frame(out: &mut impl Write, packet: &mut Vec<u8>, frame: &str) -> io::Result<()> {
    if frame.is_empty() {
        return Ok(());
    }
    packet.clear();
    packet.reserve(SYNC_BEGIN.len() + frame.len() + SYNC_END.len());
    packet.extend_from_slice(SYNC_BEGIN);
    packet.extend_from_slice(frame.as_bytes());
    packet.extend_from_slice(SYNC_END);
    out.write_all(packet)
}

fn plain_text(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|b| matches!(b, b'\t' | b'\r' | b'\n' | 32..=126 | 128..))
}

// Older terminals can send an unmarked paste over multiple reads. Only
// coalesce plain-text bursts, never wait on ordinary single key presses.
fn read_input(
    #[cfg(unix)] input: &impl std::os::fd::AsFd,
    #[cfg(windows)] input: &std::io::Stdin,
    chat: &mut Chat,
    bytes: &[u8],
) -> io::Result<bool> {
    // While a panel owns the composer every byte is a key press: never
    // coalesce a burst into a composer paste.
    if chat.has_composer_panel() || chat.workspace_focused() {
        return Ok(chat.input(bytes));
    }
    if bytes.len() < 2 || !chat.idle_input() || !plain_text(bytes) {
        return Ok(chat.input(bytes));
    }
    let mut burst = bytes.to_vec();
    let mut buffer = [0; 4096];
    #[cfg(unix)]
    {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 8_000_000,
        };
        let mut fds = [PollFd::new(input, PollFlags::IN)];
        loop {
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => break,
                Ok(_) => {}
                Err(err) => return Err(err.into()),
            }
            let count = match rustix::io::read(input, &mut buffer[..]) {
                Ok(count) => count,
                Err(rustix::io::Errno::INTR) => break,
                Err(err) => return Err(err.into()),
            };
            let next = &buffer[..count];
            if count == 0 || !plain_text(next) {
                chat.insert_paste(burst);
                return Ok(chat.input(next));
            }
            burst.extend_from_slice(next);
        }
        // A slow source can split a UTF-8 character across bursts.
    }
    #[cfg(windows)]
    while let InputWait::Read(count) =
        wait_input(input, &(), &mut buffer, std::time::Duration::from_millis(8))?
    {
        let next = &buffer[..count];
        if !plain_text(next) {
            chat.insert_paste(burst);
            return Ok(chat.input(next));
        }
        burst.extend_from_slice(next);
    }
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

#[derive(Debug, PartialEq, Eq)]
enum InputWait {
    Read(usize),
    Timeout,
    Shutdown,
    Eof,
}

// Wait for terminal input or a shutdown signal without blocking indefinitely,
// so `chat.tick()`, resizes, and termination signals are all handled promptly.
#[cfg(unix)]
fn wait_input(
    input: &impl std::os::fd::AsFd,
    wake: &impl std::os::fd::AsFd,
    buffer: &mut [u8],
    timeout: std::time::Duration,
) -> io::Result<InputWait> {
    let timeout = Timespec {
        tv_sec: timeout.as_secs().min(i64::MAX as u64) as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let mut fds = [
        PollFd::new(input, PollFlags::IN),
        PollFd::new(wake, PollFlags::IN),
    ];
    match poll(&mut fds, Some(&timeout)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(InputWait::Timeout),
        Ok(_) => {}
        Err(err) => return Err(err.into()),
    }
    if !fds[1].revents().is_empty() {
        let mut drain = [0u8; 64];
        let mut saw_shutdown = false;
        loop {
            match rustix::io::read(wake, &mut drain) {
                Ok(0) => break,
                Ok(n) => {
                    if drain[..n].iter().any(|&b| b != b'W') {
                        saw_shutdown = true;
                    }
                }
                Err(rustix::io::Errno::AGAIN) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
        }
        if saw_shutdown || SHUTDOWN_SIGNAL.load(Ordering::SeqCst) != 0 {
            return Ok(InputWait::Shutdown);
        }
        return Ok(InputWait::Timeout);
    }
    let input_events = fds[0].revents();
    if input_events.intersects(PollFlags::HUP | PollFlags::ERR)
        && !input_events.contains(PollFlags::IN)
    {
        return Ok(InputWait::Eof);
    }
    if !input_events.contains(PollFlags::IN) {
        return Ok(InputWait::Timeout);
    }
    match rustix::io::read(input, buffer) {
        Ok(0) => {
            if input_events.contains(PollFlags::HUP) {
                Ok(InputWait::Eof)
            } else {
                Ok(InputWait::Timeout)
            }
        }
        Ok(count) => Ok(InputWait::Read(count)),
        Err(rustix::io::Errno::INTR) => Ok(InputWait::Timeout),
        Err(rustix::io::Errno::IO) => Ok(InputWait::Eof),
        Err(err) => Err(err.into()),
    }
}

fn handle_link_target(
    chat: &mut Chat,
    target: &view::LinkTarget,
    inline_images_supported: bool,
    open: impl FnOnce(&std::ffi::OsStr) -> io::Result<()>,
) {
    match target {
        view::LinkTarget::Image(path) => {
            if inline_images_supported {
                chat.open_image_overlay(path.clone());
            } else if let Err(error) = open(path.as_os_str()) {
                chat.messages
                    .push(('!', format!("Failed to open image ({error})")));
                chat.scroll.push(chat::Scroll::Bottom);
            }
        }
        view::LinkTarget::Url(url) => {
            if let Err(error) = open(std::ffi::OsStr::new(url.as_ref())) {
                chat.messages
                    .push(('!', format!("Failed to open link ({error})")));
                chat.scroll.push(chat::Scroll::Bottom);
            }
        }
    }
}

fn open_target(target: &std::ffi::OsStr) -> io::Result<()> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(opener)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn sync_session_state(chat: &mut Chat, session: Option<&session::Session>) -> anyhow::Result<()> {
    chat.status = session.map(|s| s.status());
    chat.effort = session.and_then(|s| s.effort());
    chat.context_window = session.and_then(|s| s.context_window());
    if let Some(active) = session {
        active.set_memory_enabled(chat.effective_memory_enabled());
        active.set_inline_images(chat.inline_images_supported);
    }
    chat.team = session.map(|s| s.team.clone());
    chat.command_registry = session
        .map(|s| s.team.background().clone())
        .unwrap_or_default();
    if session.is_none()
        && let Some(directory) = &chat.directory
    {
        // History is still inspectable after a model is removed or disabled.
        chat.command_registry.attach(directory)?;
    }
    if chat.sync_cache_target(session.map(|s| s.cache_target())) {
        chat.save_chat()?;
    }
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
            let config = chat.config.clone();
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
            chat.model_override = Some(id);
            return Ok(());
        }
        // `/config` selector and `/fork` results never reach this point: they
        // are handled inside `Chat` / `SessionAction::Fork`.
        Selection::Setting(_) | Selection::Fork(_) => return Ok(()),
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

fn fork_session(
    chat: &mut Chat,
    session: &mut Option<session::Session>,
    target: chat::ForkTarget,
) -> anyhow::Result<()> {
    if let Some(team) = &chat.team {
        team.save(chat.waiting || chat.running_agents > 0)?;
    }
    let forked = chat.prepare_fork(target)?;
    let next_config = config::Config::load(&chat.config_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| chat.config.clone());
    let requested = forked
        .model_override
        .clone()
        .filter(|id| session::can_build_client(&next_config, id));
    let next = match session::Session::start_in(
        next_config.clone(),
        chat.config_path.clone(),
        requested,
        Vec::new(),
        Some(&forked.dir),
    ) {
        Ok(next) => next,
        Err(error) => {
            if forked.dir.path().exists() {
                let _ = std::fs::remove_dir_all(forked.dir.path());
            }
            return Err(error);
        }
    };
    chat.apply_fork(forked)?;
    chat.config = next_config;
    chat.model_override = next.pinned;
    *session = next.session;
    sync_session_state(chat, session.as_ref())?;
    Ok(())
}

/// Local-mode MCP manager. Shut down on drop, including error exits, so no
/// owner thread or child process outlives the chat.
struct LocalMcp(Option<mcp::manager::Handle>);

impl LocalMcp {
    fn handle(&self) -> Option<mcp::manager::Handle> {
        self.0.clone()
    }

    fn install(&mut self, handle: mcp::manager::Handle) {
        if let Some(previous) = self.0.replace(handle) {
            previous.shutdown();
        }
    }

    fn clear(&mut self) {
        if let Some(previous) = self.0.take() {
            previous.shutdown();
        }
    }
}

impl Drop for LocalMcp {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Attach a fresh MCP manager to the chat: the live session's handle when
/// there is one, otherwise a new local-mode handle so `/mcp` management works
/// before any provider is configured. A superseded local manager is shut down;
/// live sessions auto-connect enabled servers in the background while local
/// mode stays passive.
fn attach_fresh_mcp(chat: &mut Chat, session: Option<&session::Session>, local: &mut LocalMcp) {
    let handle = match session.and_then(session::Session::mcp) {
        Some(handle) => {
            local.clear();
            handle.enable_auto_connect();
            handle
        }
        None => {
            let handle = mcp::manager::start();
            local.install(handle.clone());
            handle
        }
    };
    chat.attach_mcp(handle);
}

fn current_mcp(
    session: Option<&session::Session>,
    local: &LocalMcp,
) -> Option<mcp::manager::Handle> {
    session
        .and_then(session::Session::mcp)
        .or_else(|| local.handle())
}

fn show(text: &str) -> anyhow::Result<ExitCode> {
    writeln!(stdout().lock(), "{text}")?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    configure_allocator();
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}

fn submit_initial_prompt(
    chat: &mut Chat,
    session: Option<&session::Session>,
    text: String,
) -> anyhow::Result<()> {
    chat.submit_prompt(text);
    chat.save_chat()?;
    if let (Some(session), Some(prompt)) = (session, chat.submission.take()) {
        session.send(prompt)?;
    }
    Ok(())
}

fn run() -> anyhow::Result<ExitCode> {
    use cli::Invocation;
    let cli::Launch {
        mut options,
        mut prompt,
        picker,
    } = match cli::parse(std::env::args_os().skip(1))? {
        Invocation::Help => return show(cli::HELP),
        Invocation::ResumeHelp => return show(cli::RESUME_HELP),
        Invocation::Version => return show(concat!("nexi ", env!("CARGO_PKG_VERSION"))),
        Invocation::Mcp(args) => return Ok(ExitCode::from(mcp::cli::run(&args) as u8)),
        Invocation::Ask(args) => return ask::run(&args),
        Invocation::Sessions(command, args) => {
            storage::cli::run(&command, args)?;
            return Ok(ExitCode::SUCCESS);
        }
        Invocation::Models(args) => return show(&config::cli::models(&args)?),
        Invocation::Config(args) => return show(&config::cli::preferences(&args)?),
        Invocation::Session(launch) => launch,
    };
    // A picker target may supply its own model. Apply launch overrides only
    // after the user selects a session, never to an interim conversation.
    let mut picker_options = picker.then(|| std::mem::take(&mut options));
    let shutdown = SignalWatcher::install()?;
    let mut directory = storage::SessionDir::open()?;
    let start = session::Session::load(&mut directory, options)?;
    let mut session = start.session;
    let loaded_config = start.config;
    let loaded_path = start.path;
    if let Some(sig) = shutdown.signal() {
        return Ok(signal_exit_code(sig));
    }
    let color_level = view::shimmer::ColorLevel::from_env();
    let graphics = view::images::TerminalGraphics::detect();
    let mut terminal = Terminal::enter(color_level, graphics)?;
    let mut chat = Chat::default();
    chat.restore_chat(directory)?;
    // Prompt history is global: every session of this user shares it.
    chat.history = chat::history::PromptHistory::open();
    if start.pinned.is_some() {
        chat.model_override = start.pinned;
    }
    #[cfg(unix)]
    {
        chat.backspace_is_bs = terminal.original.special_codes[SpecialCodeIndex::VERASE] == 8;
    }
    #[cfg(windows)]
    {
        chat.backspace_is_bs = true;
    }
    let cwd = std::env::current_dir()?;
    chat.root = cwd.clone();
    chat.attach_skill_root(&cwd);
    chat.attach_shell_cwd(&cwd);
    let mention_cache =
        std::env::home_dir().map(|home| home.join(storage::ROOT).join("file-index"));
    chat.attach_mention_workspace(&cwd, mention_cache.as_deref());
    chat.workspace = Some(chat::workspace::Workspace::new(cwd.clone()));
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
    } else if let Some(config) = loaded_config {
        chat.config = config;
    }
    sync_session_state(&mut chat, session.as_ref())?;
    let mut local_mcp = LocalMcp(None);
    attach_fresh_mcp(&mut chat, session.as_ref(), &mut local_mcp);
    let mut renderer = view::Renderer::default();
    renderer.init_colors(color_level, std::env::var("COLORFGBG").ok().as_deref());
    renderer.set_graphics(graphics);
    if let Ok(initial_size) = window_size() {
        let cell = view::images::protocol::checked_cell_size(
            initial_size.ws_col,
            initial_size.ws_row,
            initial_size.ws_xpixel,
            initial_size.ws_ypixel,
        );
        renderer.set_cell_size(cell);
    }
    chat.inline_images_supported = renderer.inline_images_supported();
    if let Some(active) = &session {
        active.set_inline_images(chat.inline_images_supported);
    }
    if picker {
        chat.open_resume();
    } else if let Some(text) = prompt.take() {
        submit_initial_prompt(&mut chat, session.as_ref(), text)?;
    }
    let mut shimmer_clock = view::shimmer::ShimmerClock::default();
    // X11 owns clipboard data only while the handle stays alive.
    let mut clipboard = None;
    let mut feedback_until = None;
    let mut previous_size = None;
    let mut motion = false;
    let mut command_revision = 0;
    let mut buffer = [0u8; 4096];
    let mut frame_packet = Vec::new();
    let mut tab = tab::Tab::default();
    let mut was_busy = false;
    let mut was_overlay_open = false;
    let mut was_unfocused = false;
    const ACTIVE_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
    let mut last_trim: Option<std::time::Instant> = None;
    let mut last_team_save: Option<std::time::Instant> = None;
    let mut last_chat_save: Option<std::time::Instant> = None;
    let mut chat_save_pending = false;
    let maybe_trim = |last_trim: &mut Option<std::time::Instant>, force: bool| {
        let now = std::time::Instant::now();
        if force
            || last_trim
                .is_none_or(|prev| now.duration_since(prev) >= std::time::Duration::from_secs(30))
        {
            trim_heap();
            *last_trim = Some(now);
        }
    };
    loop {
        if let Some(sig) = shutdown.signal() {
            shutdown_gracefully(&mut chat, &mut terminal, chat_save_pending);
            return Ok(signal_exit_code(sig));
        }
        if shutdown.take_resized() {
            previous_size = None;
        }
        let unfocused_now = chat.is_unfocused();
        if let Some(pane) = &mut chat.workspace {
            pane.set_unfocused(unfocused_now);
            if pane.tick(std::time::Instant::now(), chat.waiting) {
                previous_size = None;
            }
        }
        // Async wizard work (model fetch, connection test, a save) must
        // repaint without waiting for the next keystroke.
        if chat.tick() {
            previous_size = None;
        }
        if chat.take_shell_save_needed() {
            chat.save_chat()?;
            chat_save_pending = false;
            last_chat_save = Some(std::time::Instant::now());
        }
        // `/mcp` saves and reloads reconcile the store without granting trust.
        if chat.take_mcp_change().is_some() {
            if let Some(handle) = current_mcp(session.as_ref(), &local_mcp) {
                handle.reconcile();
            }
            previous_size = None;
        }
        if chat.take_memory_change() {
            if let Some(active) = &session {
                active.set_memory_enabled(chat.effective_memory_enabled());
            }
            chat.save_chat()?;
            chat_save_pending = false;
            last_chat_save = Some(std::time::Instant::now());
            previous_size = None;
        }
        // A wizard save applies to the running session without a restart: the
        // worker receives the new client and the footer updates immediately.
        if chat.take_config_change().is_some() {
            let config = chat.config.clone();
            previous_size = None;
            let mut dropped_to_local = false;
            match &mut session {
                Some(active) => {
                    let missing = chat
                        .model_override
                        .as_deref()
                        .is_some_and(|sel| config.select(Some(sel)).is_err());
                    if missing {
                        if config.select(None).is_ok() {
                            let fallback = config.default_model.clone();
                            match active.switch_model(config.clone(), &fallback) {
                                Ok(()) => {
                                    chat.model_override = Some(fallback);
                                    sync_session_state(&mut chat, Some(active))?;
                                    chat.save_chat()?;
                                    chat_save_pending = false;
                                    last_chat_save = Some(std::time::Instant::now());
                                }
                                Err(error) => {
                                    chat.messages.push(('!', error.to_string()));
                                    chat.scroll.push(chat::Scroll::Bottom);
                                }
                            }
                        } else {
                            dropped_to_local = true;
                        }
                    } else {
                        match active.reconfigure(config.clone()) {
                            Ok(()) => sync_session_state(&mut chat, Some(active))?,
                            // The old client keeps working: show why the save did not
                            // take effect instead of failing silently.
                            Err(error) => {
                                chat.messages.push(('!', error.to_string()));
                                chat.scroll.push(chat::Scroll::Bottom);
                            }
                        }
                    }
                }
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
                                    chat.model_override = start.pinned;
                                    sync_session_state(&mut chat, Some(&started))?;
                                    session = Some(started);
                                    attach_fresh_mcp(&mut chat, session.as_ref(), &mut local_mcp);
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
            if dropped_to_local {
                session = None;
                chat.model_override = None;
                sync_session_state(&mut chat, None)?;
                attach_fresh_mcp(&mut chat, None, &mut local_mcp);
            }
        }
        // A wizard save can delete the provider/model the session points at.
        // Drop the client and continue in local mode instead of keeping a
        // session that can no longer build a request.
        if session.is_some() && chat.model_override.is_none() && chat.config.select(None).is_err() {
            session = None;
            sync_session_state(&mut chat, None)?;
            attach_fresh_mcp(&mut chat, None, &mut local_mcp);
            previous_size = None;
        }
        let revision = chat.command_registry.revision();
        if command_revision != revision {
            command_revision = revision;
            previous_size = None;
        }
        if let Some(team) = &chat.team {
            for (owner, message) in chat.command_registry.drain_completions() {
                team.background_completed(&owner, message);
            }
            let team_idle = !chat.waiting && chat.running_agents == 0;
            if team_idle || last_team_save.is_none_or(|t| t.elapsed() >= ACTIVE_SAVE_INTERVAL) {
                team.save(false)?;
                last_team_save = Some(std::time::Instant::now());
            }
            if let Some(count) = team.running_count_if_changed() {
                if chat.panel.is_some()
                    || chat.workspace.as_ref().is_some_and(|pane| {
                        pane.layout.panel && pane.tab == chat::workspace::Tab::Agents
                    })
                    || count != chat.running_agents
                {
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
            let mut save_immediate = false;
            let mut save_progress = false;
            let mut notification = None;
            for _ in 0..512 {
                let Some(event) = session.poll()? else { break };
                match event {
                    session::Event::Progress(progress) => {
                        let before = chat.messages.len();
                        save_progress |= matches!(
                            progress,
                            llm::Progress::AnswerReady { .. }
                                | llm::Progress::Commentary(_)
                                | llm::Progress::CompactionRolledBack
                        );
                        chat.progress(progress);
                        if chat.messages.len() != before {
                            save_progress = true;
                        }
                    }
                    session::Event::Delta(text, usage, estimate) => {
                        chat.update_usage(usage, estimate);
                        if !text.is_empty() {
                            chat.append_delta(&text);
                        }
                    }
                    session::Event::RequestUsage(kind, usage, estimate) => {
                        chat.commit_request_usage(kind, usage, estimate);
                    }
                    session::Event::Finished(reply) => {
                        notification = chat.should_notify().then_some(reply.is_ok());
                        chat.finish(reply);
                        if chat.effort.is_none() {
                            chat.effort = session.effort();
                        }
                        if let Some(prompt) = chat.submission.take() {
                            chat.cancel_compaction();
                            session.send(prompt)?;
                        }
                        save_immediate = true;
                    }
                    session::Event::CompactionFinished { manual, result } => {
                        chat.finish_compaction(manual, result);
                        if let Some(prompt) = chat.submission.take() {
                            session.send(prompt)?;
                        }
                        maybe_trim(&mut last_trim, false);
                        save_immediate = true;
                    }
                }
                previous_size = None;
            }
            // The worker consumes mail at protocol boundaries while busy. When
            // idle, start one turn for any pending subagent updates or
            // background command completions without interrupting the draft.
            if !chat.waiting && !chat.compacting && session.team.pending_mail() {
                session.wake_for_mail()?;
                chat.waiting = true;
                previous_size = None;
            }
            if !chat.waiting
                && let Some(success) = notification
            {
                tab::notify(success)?;
            }
            if save_immediate
                || ((save_progress || chat_save_pending)
                    && (!chat.waiting
                        || last_chat_save.is_none_or(|t| t.elapsed() >= ACTIVE_SAVE_INTERVAL)))
            {
                chat.save_chat()?;
                chat_save_pending = false;
                last_chat_save = Some(std::time::Instant::now());
            } else if save_progress {
                chat_save_pending = true;
            }
        }
        let (skill_chat_changed, skill_notices) = chat.drain_skill_notices();
        if skill_chat_changed {
            chat.save_chat()?;
            chat_save_pending = false;
            last_chat_save = Some(std::time::Instant::now());
            previous_size = None;
        }
        for notice in skill_notices {
            if let Some(active) = &session {
                active.notify_skills(notice)?;
            }
        }
        if feedback_until.is_some_and(|end| std::time::Instant::now() >= end) {
            feedback_until = None;
            renderer.feedback = None;
            renderer.selection_feedback = None;
            renderer.exec_feedback(None);
            if let Some(detail) = chat
                .workspace
                .as_mut()
                .and_then(|p| p.background.detail.as_mut())
            {
                detail.copy_feedback = None;
            }
            previous_size = None;
        }
        if renderer.poll_images() {
            previous_size = None;
        }
        let animate_shimmer = renderer.should_tick_shimmer(&chat);
        if animate_shimmer {
            if let Some(tick) = shimmer_clock.advance(std::time::Instant::now()) {
                renderer.set_shimmer_tick(tick);
                previous_size = None;
            }
        } else {
            shimmer_clock.reset();
            renderer.set_shimmer_tick(0);
        }
        let size = window_size()?;
        let dimensions = (size.ws_col as usize, size.ws_row as usize);
        if let Some(cell) = view::images::protocol::checked_cell_size(
            size.ws_col,
            size.ws_row,
            size.ws_xpixel,
            size.ws_ypixel,
        ) {
            renderer.set_cell_size(Some(cell));
        }
        let supported = renderer.inline_images_supported();
        if chat.inline_images_supported != supported {
            chat.inline_images_supported = supported;
            if let Some(active) = &session {
                active.set_inline_images(supported);
            }
            previous_size = None;
        }
        if chat.waiting || previous_size != Some(dimensions) {
            tab.update(&chat, std::time::Instant::now(), &mut stdout())?;
        }
        if previous_size != Some(dimensions) {
            let frame = renderer.render(&mut chat, dimensions);
            let track = (!chat.activities.is_empty() && !view::has_fullscreen_overlay(&chat))
                || chat.panel.is_some()
                || chat.image_overlay.is_some()
                || chat
                    .workspace
                    .as_ref()
                    .is_some_and(chat::workspace::Workspace::tracks_motion);
            let mut out = stdout().lock();
            if track != motion {
                // Any-event tracking supersedes button tracking in xterm and tmux.
                out.write_all(if track {
                    b"\x1b[?1003h"
                } else {
                    b"\x1b[?1003l\x1b[?1002h"
                })?;
            }
            if track != motion || !frame.is_empty() {
                motion = track;
                write_frame(&mut out, &mut frame_packet, frame)?;
                out.flush()?;
            }
            if frame_packet.capacity() > 64 * 1024 {
                frame_packet.clear();
                frame_packet.shrink_to(16 * 1024);
            }
            renderer.trim_oversized_buffers();
            previous_size = Some(dimensions);
        }
        let overlay_open = chat.image_overlay.is_some();
        let closed_overlay = was_overlay_open && !overlay_open;
        was_overlay_open = overlay_open;
        let unfocused = chat.is_unfocused();
        let newly_unfocused = !was_unfocused && unfocused;
        was_unfocused = unfocused;
        let busy = feedback_until.is_some()
            || chat.waiting
            || chat.compacting
            || chat.running_agents > 0
            || chat.has_running_shell()
            || chat.command_registry.has_running()
            || chat.escape_pending()
            || chat.composer_panel_busy()
            || chat.mcp_busy()
            || chat.mention_busy()
            || chat
                .workspace
                .as_ref()
                .is_some_and(chat::workspace::Workspace::is_busy)
            || renderer.images_busy()
            || animate_shimmer;
        let became_idle = was_busy && !busy;
        was_busy = busy;
        if became_idle || closed_overlay || (newly_unfocused && !busy) {
            maybe_trim(&mut last_trim, false);
        }
        let wait_timeout = if busy {
            std::time::Duration::from_millis(50)
        } else {
            let now = std::time::Instant::now();
            let mut wait = std::time::Duration::from_secs(60);
            if let Some(skill_wait) = chat.skill_refresh_wait() {
                wait = wait.min(skill_wait);
            }
            if let Some(pane) = &chat.workspace
                && let Some(git_wait) = pane.next_refresh_wait(now, chat.waiting)
            {
                wait = wait.min(git_wait);
            }
            wait.max(std::time::Duration::from_millis(1))
        };
        let count = match wait_input(&stdin(), shutdown.wake_fd(), &mut buffer[..], wait_timeout)? {
            InputWait::Shutdown | InputWait::Eof => {
                shutdown_gracefully(&mut chat, &mut terminal, chat_save_pending);
                return Ok(shutdown
                    .signal()
                    .map(signal_exit_code)
                    .unwrap_or(ExitCode::SUCCESS));
            }
            InputWait::Timeout => {
                if let Some(sig) = shutdown.signal() {
                    shutdown_gracefully(&mut chat, &mut terminal, chat_save_pending);
                    return Ok(signal_exit_code(sig));
                }
                0
            }
            InputWait::Read(count) => count,
        };
        if count == 0 {
            if chat.expire_escape() {
                if chat.picker.is_none() {
                    picker_options = None;
                }
                previous_size = None;
            }
        } else {
            if motion
                && chat.idle_input()
                && let Some(changed) = chat.motion(&buffer[..count])
            {
                if changed || renderer.action_hover_changed(&chat) {
                    previous_size = None;
                }
                continue;
            }
            let before = chat.messages.len();
            let keep_running = read_input(&stdin(), &mut chat, &buffer[..count])?;
            if chat.messages.len() != before
                || (chat.waiting
                    && (!keep_running || matches!(chat.session_action, Some(SessionAction::New))))
            {
                chat.save_chat()?;
                chat_save_pending = false;
                last_chat_save = Some(std::time::Instant::now());
            }
            if !keep_running {
                if let Some(team) = &chat.team {
                    team.save(chat.waiting || chat.running_agents > 0)?;
                }
                terminal.restore();
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(id) = chat
                .workspace
                .as_mut()
                .and_then(|pane| pane.background.stop_requested.take())
                && let Err(error) = chat.command_registry.stop(team::ROOT_NAME, &id)
            {
                chat.messages.push((
                    '!',
                    chat::clean(&format!("Could not stop command: {error}")),
                ));
            }
            if let Some(selection) = chat.selection.take() {
                let had_session = session.is_some();
                match apply_selection(&mut chat, &mut session, selection) {
                    Ok(()) => {
                        sync_session_state(&mut chat, session.as_ref())?;
                        chat.save_chat()?;
                        chat_save_pending = false;
                        last_chat_save = Some(std::time::Instant::now());
                        if !had_session && session.is_some() {
                            attach_fresh_mcp(&mut chat, session.as_ref(), &mut local_mcp);
                        }
                        chat.close_picker();
                    }
                    Err(error) => {
                        if let Some(picker) = &mut chat.picker {
                            picker.error = error.to_string();
                        }
                    }
                }
            }
            if let Some(action) = chat.session_action.take() {
                let new_session = matches!(action, SessionAction::New);
                let mut replaced = false;
                let switch = || -> anyhow::Result<()> {
                    let path = match action {
                        SessionAction::Compact => {
                            match session.as_ref().map(session::Session::compact) {
                                None => {
                                    chat.messages
                                        .push(('!', "No active model context to compact.".into()));
                                    chat.scroll.push(chat::Scroll::Bottom);
                                }
                                Some(Ok(())) => chat.start_compaction(),
                                Some(Err(e)) => {
                                    chat.messages.push((
                                        '!',
                                        chat::clean(&format!("Could not compact context: {e}")),
                                    ));
                                    chat.scroll.push(chat::Scroll::Bottom);
                                }
                            }
                            return Ok(());
                        }
                        SessionAction::New => None,
                        SessionAction::Resume(path) => {
                            if chat.directory.as_ref().is_some_and(|d| d.path() == path) {
                                return Ok(());
                            }
                            Some(path)
                        }
                        SessionAction::Fork(target) => {
                            fork_session(&mut chat, &mut session, target)?;
                            replaced = true;
                            renderer.reset_session(false);
                            shimmer_clock.reset();
                            feedback_until = None;
                            return Ok(());
                        }
                        SessionAction::Exit => unreachable!("Exit is handled by the input loop"),
                    };
                    if let Some(team) = &chat.team {
                        team.save(chat.waiting || chat.running_agents > 0)?;
                    }
                    let mut dir = match path {
                        None => storage::SessionDir::open()?,
                        Some(path) => storage::SessionDir::resume(path)?,
                    };
                    let (next, next_config) = if let Some(options) = &picker_options {
                        let next = session::Session::load(&mut dir, options.clone())?;
                        let config = next
                            .session
                            .as_ref()
                            .map(session::Session::config)
                            .or_else(|| next.config.clone())
                            .unwrap_or_default();
                        (next, config)
                    } else {
                        let next_config = config::Config::load(&chat.config_path)
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| chat.config.clone());
                        let requested = if new_session {
                            None
                        } else {
                            dir.saved_model()
                                .filter(|id| session::can_build_client(&next_config, id))
                        };
                        let next = session::Session::start_in(
                            next_config.clone(),
                            chat.config_path.clone(),
                            requested,
                            Vec::new(),
                            Some(&dir),
                        )?;
                        (next, next_config)
                    };
                    chat.switch_chat(dir)?;
                    chat.config = next_config;
                    chat.model_override = next.pinned;
                    session = next.session;
                    replaced = true;
                    sync_session_state(&mut chat, session.as_ref())?;
                    renderer.reset_session(new_session);
                    shimmer_clock.reset();
                    feedback_until = None;
                    Ok(())
                };
                match switch() {
                    Ok(()) => chat.close_picker(),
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
                if replaced {
                    attach_fresh_mcp(&mut chat, session.as_ref(), &mut local_mcp);
                    if picker_options.take().is_some()
                        && let Some(text) = prompt.take()
                    {
                        submit_initial_prompt(&mut chat, session.as_ref(), text)?;
                    }
                    maybe_trim(&mut last_trim, false);
                }
            }
            if chat.picker.is_none() {
                picker_options = None;
            }
            if let Some(bg) = chat.background.take()
                && color_level.supports_tint()
            {
                renderer.set_background(bg);
            }
            if let Some(accent) = chat.accent.take() {
                renderer.set_accent(accent);
            }
            let exec_copy = renderer.exec_input(&mut chat);
            let message = renderer.copy_target(&mut chat);
            let command = chat
                .workspace
                .as_mut()
                .and_then(|p| p.background.detail.as_mut())
                .and_then(|d| std::mem::take(&mut d.copy_requested).then(|| d.command.clone()));
            let copying_command = command.is_some();
            let selection_copy =
                renderer.selection_input(&mut chat, message.is_some() || copying_command);
            let copying_selection = selection_copy.is_some();
            if let Some(text) = command
                .or_else(|| exec_copy.as_ref().map(|request| request.text.clone()))
                .or_else(|| message.map(|id| chat.copy_text(id)))
                .or(selection_copy)
            {
                let mut out = stdout().lock();
                let success = copy_to_clipboard(&mut clipboard, &text, &mut out);
                drop(out);
                if copying_command
                    && let Some(detail) = chat
                        .workspace
                        .as_mut()
                        .and_then(|p| p.background.detail.as_mut())
                {
                    detail.copy_feedback = Some(success);
                }
                renderer.feedback = message.map(|id| (id, success));
                renderer.selection_feedback = copying_selection.then_some(success);
                renderer.exec_feedback(exec_copy.as_ref().map(|request| (request, success)));
                feedback_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(1500));
            }
            if let Some(cell) = chat.cell_size.take() {
                renderer.set_cell_size(Some(cell));
                let supported = renderer.inline_images_supported();
                if chat.inline_images_supported != supported {
                    chat.inline_images_supported = supported;
                    if let Some(active) = &session {
                        active.set_inline_images(supported);
                    }
                }
            }
            if let Some((col, row)) = chat.link_click.take()
                && let Some(target) = renderer.link_at(col, row)
            {
                handle_link_target(
                    &mut chat,
                    target,
                    renderer.inline_images_supported(),
                    open_target,
                );
            }
            if let Some(path) = chat.take_open_external_image() {
                match open_target(path.as_os_str()) {
                    Ok(()) => chat.set_image_overlay_status("Opened externally".into(), true),
                    Err(error) => {
                        chat.set_image_overlay_status(format!("Failed to open ({error})"), false)
                    }
                }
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
                    chat.cancel_compaction();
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
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    #[cfg(unix)]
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
        let payload = b"more\r".repeat(2000);
        writer.write_all(&payload[..1000]).unwrap();
        let rest = payload[1000..].to_vec();
        let pump = std::thread::spawn(move || {
            writer.write_all(&rest).unwrap();
            writer
        });
        assert!(read_input(&input, &mut chat, b"first\r").unwrap());
        let _writer = pump.join().unwrap();
        assert_eq!(chat.draft, "[#2001 lines]");
        assert!(read_input(&input, &mut chat, b"\x7f").unwrap());
        assert!(chat.draft.is_empty());
    }

    #[cfg(unix)]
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

    #[test]
    fn target_changes_reset_and_persist_cache_while_effort_and_same_model_preserve_it() {
        use chat::picker::Selection;
        use config::{Config, Effort, Provider};
        use llm::Api;
        use std::collections::BTreeMap;
        use usage::{Estimate, Usage};

        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let sessions_root = temp.path().join("sessions");
        // `Session::drop` closes the worker channel without joining, so the
        // worker thread can briefly hold the `Team` -> `SessionDir` flock.
        let resume_unlocked = |path: &std::path::Path| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match storage::SessionDir::resume(path.to_owned()) {
                    Ok(dir) => return dir,
                    Err(err) if std::time::Instant::now() < deadline => {
                        let _ = err;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(err) => panic!("failed to reopen session lock: {err:#}"),
                }
            }
        };
        let make_provider = |base_url: &str, api: Api, models: &[&str]| Provider {
            name: None,
            api,
            base_url: base_url.to_owned(),
            api_key: Some("sk-test".to_owned()),
            api_key_env: None,
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        };
        let cfg = Config {
            default_model: "acme/m1".into(),
            providers: BTreeMap::from([
                (
                    "acme".into(),
                    make_provider("https://a.example/v1", Api::ChatCompletions, &["m1", "m2"]),
                ),
                (
                    "beta".into(),
                    make_provider("https://b.example/v1", Api::Responses, &["m1"]),
                ),
            ]),
            ..Config::default()
        };
        cfg.save(&config_path).unwrap();

        let dir = storage::SessionDir::pending(&sessions_root, chrono::Local::now().date_naive());
        let mut session =
            session::Session::start_in(cfg.clone(), config_path.clone(), None, vec![], Some(&dir))
                .unwrap()
                .session;
        let mut chat = Chat::default();
        chat.config = cfg;
        chat.config_path = config_path.clone();
        chat.restore_chat(dir).unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();
        chat.input(b"hello\r");
        chat.waiting = false;
        chat.submission = None;
        chat.commit_usage(
            Usage {
                input: Some(1_000),
                output: Some(200),
                total: Some(1_200),
                cached: Some(800),
            },
            Estimate::default(),
        );
        chat.save_chat().unwrap();

        // Changing /effort preserves cumulative cache counters.
        apply_selection(
            &mut chat,
            &mut session,
            Selection::Effort(Some(Effort::High)),
        )
        .unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();
        assert_eq!(chat.totals.cached, Some(800));
        assert_eq!(chat.totals.actual_input, Some(1_000));

        // Re-selecting the exact same model preserves cumulative cache counters.
        apply_selection(&mut chat, &mut session, Selection::Model("acme/m1".into())).unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();
        assert_eq!(chat.totals.cached, Some(800));

        // Switching to a different model resets only cache counters and persists to chat.jsonl.
        apply_selection(&mut chat, &mut session, Selection::Model("acme/m2".into())).unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();
        assert_eq!(chat.totals.cached, None);
        assert_eq!(chat.totals.actual_input, None);
        assert_eq!(chat.totals.input, Some(1_000));
        assert_eq!(chat.totals.output, Some(200));
        let session_path = chat.directory.as_ref().unwrap().path().to_owned();
        let saved_target = chat.cache_target().cloned();
        drop(session);
        drop(chat);

        // Resuming immediately after Ctrl+D does not restore the stale cache rate.
        let mut reopened = Chat::default();
        reopened
            .restore_chat(resume_unlocked(&session_path))
            .unwrap();
        assert_eq!(reopened.totals.cached, None);
        assert_eq!(reopened.totals.actual_input, None);
        assert_eq!(reopened.totals.input, Some(1_000));
        assert_eq!(reopened.cache_target(), saved_target.as_ref());

        // Dropping to local mode and reconnecting to beta/m1 resets cache and persists.
        reopened.commit_usage(
            Usage {
                input: Some(500),
                output: Some(50),
                total: Some(550),
                cached: Some(400),
            },
            Estimate::default(),
        );
        sync_session_state(&mut reopened, None).unwrap();
        assert_eq!(reopened.cache_target(), saved_target.as_ref());
        assert_eq!(reopened.totals.cached, Some(400));
        let reloaded_cfg = Config::load(&config_path).unwrap().unwrap();
        let beta = session::Session::start_in(
            reloaded_cfg,
            config_path.clone(),
            Some("beta/m1".into()),
            vec![],
            reopened.directory.as_ref(),
        )
        .unwrap()
        .session;
        sync_session_state(&mut reopened, beta.as_ref()).unwrap();
        assert_eq!(reopened.totals.cached, None);
        assert_eq!(reopened.totals.actual_input, None);
        assert_eq!(reopened.totals.input, Some(1_500));
        assert_eq!(reopened.cache_target().unwrap().provider_key, "beta");
        drop(beta);
        drop(reopened);

        let mut after_beta = Chat::default();
        after_beta
            .restore_chat(resume_unlocked(&session_path))
            .unwrap();
        assert_eq!(after_beta.totals.cached, None);
        assert_eq!(after_beta.cache_target().unwrap().provider_key, "beta");

        // Reconfigure changing endpoint/api resets and persists cache (wizard save path).
        let mut reloaded_cfg = Config::load(&config_path).unwrap().unwrap();
        let beta_session = session::Session::start_in(
            reloaded_cfg.clone(),
            config_path.clone(),
            Some("beta/m1".into()),
            vec![],
            after_beta.directory.as_ref(),
        )
        .unwrap()
        .session
        .unwrap();
        sync_session_state(&mut after_beta, Some(&beta_session)).unwrap();
        after_beta.commit_usage(
            Usage {
                input: Some(400),
                output: Some(40),
                total: Some(440),
                cached: Some(300),
            },
            Estimate::default(),
        );
        after_beta.save_chat().unwrap();
        reloaded_cfg.providers.get_mut("beta").unwrap().api = Api::ChatCompletions;
        beta_session.reconfigure(reloaded_cfg.clone()).unwrap();
        sync_session_state(&mut after_beta, Some(&beta_session)).unwrap();
        assert_eq!(after_beta.totals.cached, None);
        assert_eq!(after_beta.totals.actual_input, None);
        assert_eq!(after_beta.totals.input, Some(1_900));
        assert_eq!(after_beta.cache_target().unwrap().api, Api::ChatCompletions);

        // Resuming a session with a mismatched persisted target resets cache and persists it.
        after_beta.commit_usage(
            Usage {
                input: Some(1_000),
                output: Some(100),
                total: Some(1_100),
                cached: Some(900),
            },
            Estimate::default(),
        );
        after_beta.save_chat().unwrap();
        drop(beta_session);
        drop(after_beta);

        let mut resumed_mismatch = Chat::default();
        let dir = resume_unlocked(&session_path);
        let acme_session = session::Session::start_in(
            reloaded_cfg.clone(),
            config_path.clone(),
            Some("acme/m1".into()),
            vec![],
            Some(&dir),
        )
        .unwrap()
        .session;
        resumed_mismatch.restore_chat(dir).unwrap();
        sync_session_state(&mut resumed_mismatch, acme_session.as_ref()).unwrap();
        assert_eq!(resumed_mismatch.totals.cached, None);
        assert_eq!(resumed_mismatch.totals.actual_input, None);
        assert_eq!(resumed_mismatch.totals.input, Some(2_900));
        assert_eq!(
            resumed_mismatch.cache_target().unwrap().provider_key,
            "acme"
        );
        drop(acme_session);
        drop(resumed_mismatch);

        // Verify the mismatch reset was persisted on disk before rewriting as legacy.
        let dir = resume_unlocked(&session_path);
        let mut persisted = Chat::default();
        persisted.restore_chat(dir).unwrap();
        assert_eq!(persisted.totals.cached, None);
        assert_eq!(persisted.totals.actual_input, None);
        assert_eq!(persisted.cache_target().unwrap().provider_key, "acme");
        drop(persisted);

        // Resuming a legacy/3a1778a session with cache_target: None adopts without wiping cache.
        std::fs::remove_file(session_path.join("metadata.json")).unwrap();
        let file = session_path.join("chat.jsonl");
        let lines: Vec<String> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let legacy = serde_json::to_string(&(
            Usage {
                input: Some(1_000),
                output: Some(50),
                total: Some(1_050),
                cached: Some(750),
            },
            Estimate::default(),
        ))
        .unwrap();
        std::fs::write(&file, format!("{}\n{legacy}\n{}\n", lines[0], lines[2])).unwrap();
        let dir = resume_unlocked(&session_path);
        let acme_session = session::Session::start_in(
            reloaded_cfg,
            config_path,
            Some("acme/m1".into()),
            vec![],
            Some(&dir),
        )
        .unwrap()
        .session;
        let mut adopted = Chat::default();
        adopted.restore_chat(dir).unwrap();
        assert_eq!(adopted.cache_target(), None);
        sync_session_state(&mut adopted, acme_session.as_ref()).unwrap();
        assert_eq!(adopted.totals.cached, Some(750));
        assert_eq!(adopted.totals.actual_input, Some(1_000));
        assert_eq!(adopted.cache_target().unwrap().provider_key, "acme");
    }

    #[test]
    fn shimmer_tick_helper_respects_state_color_and_overlays() {
        use view::shimmer::ColorLevel;
        let should_tick_shimmer = |chat: &Chat, level| {
            let mut renderer = view::Renderer::default();
            renderer.set_color_level(level);
            renderer.should_tick_shimmer(chat)
        };

        let temp = tempfile::tempdir().unwrap();
        let dir = storage::SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut chat = Chat::default();
        chat.restore_chat(dir).unwrap();

        assert!(!should_tick_shimmer(&chat, ColorLevel::TrueColor));

        // Thinking… (waiting with no streaming, retry, or running tool) animates.
        chat.waiting = true;
        assert!(should_tick_shimmer(&chat, ColorLevel::TrueColor));
        assert!(!should_tick_shimmer(&chat, ColorLevel::NoColor));
        // Retry pauses animation; idle pauses animation.
        chat.retry = Some("Retrying (1/3)".into());
        assert!(!should_tick_shimmer(&chat, ColorLevel::TrueColor));
        chat.retry = None;
        // Streaming assistant text keeps the indicator animating.
        chat.append_delta("partial");
        assert!(chat.is_streaming_text());
        assert!(should_tick_shimmer(&chat, ColorLevel::TrueColor));
        assert!(!should_tick_shimmer(&chat, ColorLevel::NoColor));
        chat.streaming = None;
        chat.waiting = false;
        assert!(!should_tick_shimmer(&chat, ColorLevel::TrueColor));

        chat.progress(llm::Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "src/main.rs".into(),
        });
        assert!(!should_tick_shimmer(&chat, ColorLevel::NoColor));
        assert!(should_tick_shimmer(&chat, ColorLevel::Ansi16));
        assert!(should_tick_shimmer(&chat, ColorLevel::Ansi256));
        assert!(should_tick_shimmer(&chat, ColorLevel::TrueColor));

        // Inline /models picker keeps chat history visible, so shimmer continues ticking.
        chat.input(b"/models\r");
        assert!(
            chat.picker
                .as_ref()
                .and_then(|picker| picker.inline_command())
                .is_some()
        );
        assert!(should_tick_shimmer(&chat, ColorLevel::TrueColor));
        chat.picker = None;

        // Fullscreen pickers and an empty /agents panel hide chat animations.
        chat.input(b"/resume\r");
        assert!(chat.picker.is_some());
        assert!(!should_tick_shimmer(&chat, ColorLevel::TrueColor));
        chat.picker = None;
        chat.input(b"/agents\r");
        assert!(chat.panel.is_some());
        assert!(!should_tick_shimmer(&chat, ColorLevel::TrueColor));
    }

    #[test]
    fn write_frame_brackets_non_empty_frames_in_synchronized_output() {
        let mut out = Vec::new();
        let mut packet = Vec::new();
        write_frame(&mut out, &mut packet, "").unwrap();
        assert!(out.is_empty());

        write_frame(&mut out, &mut packet, "\x1b[?25lhello\x1b[?25h").unwrap();
        assert_eq!(out, b"\x1b[?2026h\x1b[?25lhello\x1b[?25h\x1b[?2026l");
    }

    #[test]
    fn model_selection_is_session_local_while_effort_saves_globally() {
        use chat::picker::Selection;
        use config::{Config, Effort, Provider};
        use llm::Api;
        use std::collections::BTreeMap;

        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let sessions_root = temp.path().join("sessions");
        let cfg = Config {
            default_model: "acme/m1".into(),
            providers: BTreeMap::from([(
                "acme".into(),
                Provider {
                    name: Some("Acme".into()),
                    api: Api::ChatCompletions,
                    base_url: "https://a.example/v1".into(),
                    api_key: Some("sk-test".into()),
                    api_key_env: None,
                    models: vec!["m1".into(), "m2".into()],
                    headers: BTreeMap::new(),
                    settings: BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        cfg.save(&config_path).unwrap();

        let dir = storage::SessionDir::pending(&sessions_root, chrono::Local::now().date_naive());
        let mut session =
            session::Session::start_in(cfg.clone(), config_path.clone(), None, vec![], Some(&dir))
                .unwrap()
                .session;
        let mut chat = Chat::default();
        chat.config = cfg;
        chat.config_path = config_path.clone();
        chat.restore_chat(dir).unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();

        apply_selection(&mut chat, &mut session, Selection::Model("acme/m2".into())).unwrap();
        assert_eq!(chat.model_override.as_deref(), Some("acme/m2"));
        assert_eq!(chat.config.default_model, "acme/m1");
        assert_eq!(
            Config::load(&config_path).unwrap().unwrap().default_model,
            "acme/m1"
        );

        apply_selection(
            &mut chat,
            &mut session,
            Selection::Effort(Some(Effort::High)),
        )
        .unwrap();
        assert_eq!(
            Config::load(&config_path)
                .unwrap()
                .unwrap()
                .effort_overrides
                .get("acme/m2")
                .copied(),
            Some(Effort::High)
        );
    }

    #[test]
    fn osc52_sequence_encodes_utf8_and_respects_size_cap() {
        let seq = osc52_sequence("hello 界").unwrap();
        assert!(seq.starts_with("\x1b]52;c;"));
        assert!(seq.ends_with("\x1b\\"));
        assert_eq!(seq, "\x1b]52;c;aGVsbG8g55WM\x1b\\");
        assert!(osc52_sequence(&"a".repeat(OSC52_MAX_BYTES)).is_some());
        assert!(osc52_sequence(&"a".repeat(OSC52_MAX_BYTES + 1)).is_none());
    }

    #[test]
    fn fork_end_to_end_sends_only_history_before_chosen_prompt() {
        use config::{Config, Provider};
        use llm::Api;
        use std::collections::BTreeMap;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_server = captured.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for reply_text in ["reply A", "reply B", "reply C", "reply C v2"] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break 0;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len])
                    .into_owned();
                captured_server.lock().unwrap().push(body);
                let payload = serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": reply_text},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let sessions_root = temp.path().join("sessions");
        let cfg = Config {
            default_model: "mock/m1".into(),
            providers: BTreeMap::from([(
                "mock".into(),
                Provider {
                    name: Some("Mock".into()),
                    api: Api::ChatCompletions,
                    base_url: format!("http://{addr}/v1"),
                    api_key: Some("sk-test".into()),
                    api_key_env: None,
                    models: vec!["m1".into()],
                    headers: BTreeMap::new(),
                    settings: BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        cfg.save(&config_path).unwrap();

        let dir = storage::SessionDir::pending(&sessions_root, chrono::Local::now().date_naive());
        let mut session =
            session::Session::start_in(cfg.clone(), config_path.clone(), None, vec![], Some(&dir))
                .unwrap()
                .session;
        let mut chat = Chat::default();
        chat.config = cfg;
        chat.config_path = config_path;
        chat.restore_chat(dir).unwrap();
        sync_session_state(&mut chat, session.as_ref()).unwrap();

        let run_turn = |chat: &mut Chat, session: &Option<session::Session>, prompt: &[u8]| {
            chat.input(prompt);
            let submitted = chat.submission.take().unwrap();
            session.as_ref().unwrap().send(submitted).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while chat.waiting && std::time::Instant::now() < deadline {
                if let Some(event) = session.as_ref().unwrap().poll().unwrap() {
                    match event {
                        session::Event::Progress(p) => chat.progress(p),
                        session::Event::Delta(t, u, e) => {
                            chat.update_usage(u, e);
                            if !t.is_empty() {
                                chat.append_delta(&t);
                            }
                        }
                        session::Event::RequestUsage(k, u, e) => chat.commit_request_usage(k, u, e),
                        session::Event::Finished(r) => chat.finish(r),
                        session::Event::CompactionFinished { manual, result } => {
                            chat.finish_compaction(manual, result);
                        }
                    }
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            assert!(!chat.waiting, "turn timed out");
            chat.save_chat().unwrap();
        };

        run_turn(&mut chat, &session, b"prompt A\r");
        run_turn(&mut chat, &session, b"prompt B\r");
        run_turn(&mut chat, &session, b"prompt C\r");
        let orig_path = chat.directory.as_ref().unwrap().path().to_owned();

        // Fork before prompt C (index 2, message_index 4).
        fork_session(
            &mut chat,
            &mut session,
            chat::ForkTarget::BeforePrompt {
                prompt_index: 2,
                message_index: 4,
            },
        )
        .unwrap();
        assert_eq!(chat.draft, "prompt C");
        assert_eq!(chat.messages.len(), 5);

        // Edit the forked composer draft and send it.
        run_turn(&mut chat, &session, b" v2\r");
        server.join().unwrap();

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let fork_body = &requests[3];
        assert!(fork_body.contains("prompt A"), "{fork_body}");
        assert!(fork_body.contains("reply A"), "{fork_body}");
        assert!(fork_body.contains("prompt B"), "{fork_body}");
        assert!(fork_body.contains("reply B"), "{fork_body}");
        assert!(fork_body.contains("prompt C v2"), "{fork_body}");
        assert!(!fork_body.contains("\"prompt C\""), "{fork_body}");
        assert!(!fork_body.contains("reply C"), "{fork_body}");

        // Original session on disk still contains A, B, and C unchanged.
        drop(session);
        drop(chat);
        let mut reopened = Chat::default();
        reopened
            .restore_chat(storage::SessionDir::resume(orig_path).unwrap())
            .unwrap();
        assert_eq!(reopened.messages.len(), 6);
        assert_eq!(reopened.messages[4].1, "prompt C");
        assert_eq!(reopened.messages[5].1, "reply C");
    }

    #[test]
    fn image_link_click_opens_overlay_only_when_inline_images_supported() {
        let path = std::path::PathBuf::from("/tmp/example-image.png");
        let target = view::LinkTarget::Image(path.clone());

        // Supported terminal: opens in-TUI overlay without invoking external opener.
        let mut chat = Chat::default();
        let mut opened = Vec::new();
        handle_link_target(&mut chat, &target, true, |os| {
            opened.push(os.to_owned());
            Ok(())
        });
        assert_eq!(
            chat.image_overlay.as_ref().map(|o| o.path.as_path()),
            Some(path.as_path())
        );
        assert!(opened.is_empty());

        // Unsupported terminal: skips overlay and opens the image externally.
        let mut chat = Chat::default();
        let mut opened = Vec::new();
        handle_link_target(&mut chat, &target, false, |os| {
            opened.push(os.to_owned());
            Ok(())
        });
        assert!(chat.image_overlay.is_none());
        assert_eq!(opened, vec![path.as_os_str().to_owned()]);

        // Unsupported terminal opener failure: reports error without opening overlay.
        let mut chat = Chat::default();
        handle_link_target(&mut chat, &target, false, |_| Err(io::Error::other("boom")));
        assert!(chat.image_overlay.is_none());
        assert_eq!(
            chat.messages.last(),
            Some(&('!', "Failed to open image (boom)".to_owned()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_input_wakes_immediately_on_shutdown_pipe() {
        let (input, _writer) = UnixStream::pair().unwrap();
        let (wake_read, mut wake_write) = io::pipe().unwrap();
        rustix::fs::fcntl_setfl(&wake_read, OFlags::NONBLOCK).unwrap();
        rustix::fs::fcntl_setfl(&wake_write, OFlags::NONBLOCK).unwrap();
        let mut buf = [0u8; 64];

        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            let _ = wake_write.write_all(&[1]);
        });
        let start = std::time::Instant::now();
        let outcome = wait_input(
            &input,
            &wake_read,
            &mut buf,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        handle.join().unwrap();

        assert_eq!(outcome, InputWait::Shutdown);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "expected immediate wake, took {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_input_reads_input_and_detects_eof() {
        let (input, mut writer) = UnixStream::pair().unwrap();
        let (wake_read, _wake_write) = io::pipe().unwrap();
        rustix::fs::fcntl_setfl(&wake_read, OFlags::NONBLOCK).unwrap();
        let mut buf = [0u8; 64];

        let timeout = wait_input(
            &input,
            &wake_read,
            &mut buf,
            std::time::Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(timeout, InputWait::Timeout);

        writer.write_all(b"hi").unwrap();
        let read = wait_input(
            &input,
            &wake_read,
            &mut buf,
            std::time::Duration::from_millis(200),
        )
        .unwrap();
        assert_eq!(read, InputWait::Read(2));
        assert_eq!(&buf[..2], b"hi");

        drop(writer);
        let eof = wait_input(
            &input,
            &wake_read,
            &mut buf,
            std::time::Duration::from_millis(200),
        )
        .unwrap();
        assert_eq!(eof, InputWait::Eof);
    }

    #[cfg(unix)]
    #[test]
    fn signal_exit_code_maps_unix_signals() {
        use tokio::signal::unix::SignalKind;
        let term = SignalKind::terminate().as_raw_value();
        let int = SignalKind::interrupt().as_raw_value();
        let hup = SignalKind::hangup().as_raw_value();
        assert_eq!(signal_exit_code(term), ExitCode::from((128 + term) as u8));
        assert_eq!(signal_exit_code(int), ExitCode::from((128 + int) as u8));
        assert_eq!(signal_exit_code(hup), ExitCode::from((128 + hup) as u8));
    }
}
