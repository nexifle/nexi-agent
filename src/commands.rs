//! One command registry per session. Only the worker that spawned a process
//! group may signal it; persisted PIDs are never used for process control.
#[path = "commands/log.rs"]
pub(crate) mod log;

use crate::platform::PrivateMode;
use crate::storage::{SessionDir, atomic_write};
use anyhow::{Context, Result, ensure};
use log::{CommandLog, InlineRead, LogPage, LogRead, LogSearch};
#[cfg(unix)]
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_setfl},
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, setsid, waitid},
};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs,
    io::{self, PipeReader, Read},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_BACKGROUND: usize = 16;
const POLL: Duration = Duration::from_millis(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Completed,
    Failed,
    Stopped,
    TimedOut,
    Cancelled,
    Interrupted,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::TimedOut => "timed out",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Info {
    pub id: String,
    pub owner: String,
    pub command: String,
    pub cwd: PathBuf,
    pub pid: Option<u32>,
    pub started_ms: i64,
    pub elapsed_ms: u64,
    pub timeout_ms: Option<u64>,
    pub background: bool,
    pub user_backgrounded: bool,
    pub status: Status,
    pub exit_code: Option<i32>,
    #[serde(skip)]
    pub preview: String,
    #[serde(default)]
    discarded_bytes: u64,
}

impl Info {
    fn visible(&self, owner: &str) -> bool {
        self.owner == owner
            || self
                .owner
                .strip_prefix(owner)
                .is_some_and(|s| s.starts_with('/'))
    }
}

const LABEL_CHARS: usize = 48;

/// Skips a working-directory prefix only when it has a simple operand.
pub(crate) fn command_preview(command: &str) -> &str {
    let command = command.trim();
    let Some((directory, remainder)) = command
        .strip_prefix("cd ")
        .and_then(|s| s.split_once(" && "))
    else {
        return command;
    };
    let directory = directory
        .trim()
        .strip_prefix("-- ")
        .unwrap_or(directory.trim());
    let quoted = ['\'', '"'].into_iter().any(|quote| {
        directory
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
            .is_some_and(|s| !s.is_empty() && !s.contains(quote))
    });
    let bare = !directory.is_empty()
        && directory
            .chars()
            .all(|c| !c.is_whitespace() && !";&|<>()`\\'\"".contains(c));
    if (quoted || bare) && !remainder.trim().is_empty() {
        remainder.trim_start()
    } else {
        command
    }
}

/// One sanitized line naming a command, bounded so a transcript row stays
/// readable. The text is host data about the command, never command output.
fn command_label(command: &str) -> String {
    let line = crate::mcp::protocol::sanitize_line(command_preview(command), usize::MAX);
    if line.chars().count() <= LABEL_CHARS {
        return line;
    }
    let mut short: String = line.chars().take(LABEL_CHARS - 1).collect();
    short.push('\u{2026}');
    short
}

/// Transcript label for a command reference: the command preview followed by
/// the id tool calls still use, so a row never shows an opaque `cmd-N` alone.
/// An unknown command keeps just its id.
pub fn reference(id: &str, command: Option<&str>) -> String {
    let label = command.map(command_label).unwrap_or_default();
    if label.is_empty() {
        id.to_owned()
    } else {
        format!("{label} ({id})")
    }
}

struct Active {
    started: Instant,
    stop: bool,
}

struct Job {
    info: Info,
    path: PathBuf,
    active: Option<Active>,
    log: Option<Arc<Mutex<CommandLog>>>,
}

impl Job {
    fn snapshot(&self) -> Info {
        let mut info = self.info.clone();
        if let Some(active) = &self.active {
            info.elapsed_ms = active.started.elapsed().as_millis() as u64;
        }
        info
    }

    fn persist(&self) -> Result<()> {
        atomic_write(&self.path.with_extension("json"), |writer| {
            serde_json::to_writer(writer, &self.info)?;
            Ok(())
        })
    }
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<u64, Job>,
    stopped: HashSet<String>,
    closed: bool,
    directory: Option<SessionDir>,
    temporary: Option<tempfile::TempDir>,
    completions: Vec<(String, String)>,
}

impl State {
    fn directory(&mut self) -> Result<PathBuf> {
        if let Some(session) = &self.directory {
            let path = session.writable_path()?.join("commands");
            if !path.try_exists()? {
                fs::DirBuilder::new().private_mode(0o700).create(&path)?;
            }
            ensure!(
                path.symlink_metadata()?.is_dir(),
                "Invalid commands directory"
            );
            return Ok(path);
        }
        if self.temporary.is_none() {
            self.temporary = Some(tempfile::tempdir()?);
        }
        Ok(self.temporary.as_ref().unwrap().path().to_owned())
    }

    fn permits_background(&self) -> bool {
        self.jobs
            .values()
            .filter(|j| j.active.is_some() && j.info.background)
            .count()
            < MAX_BACKGROUND
    }

    fn foreground(&self, owner: &str) -> Option<u64> {
        self.jobs.iter().rev().find_map(|(&n, job)| {
            (job.info.owner == owner
                && !job.info.background
                && job.active.as_ref().is_some_and(|a| !a.stop))
            .then_some(n)
        })
    }

    fn lookup(&self, owner: &str, id: &str) -> Result<u64> {
        id.strip_prefix("cmd-")
            .and_then(|n| n.parse().ok())
            .filter(|n| {
                self.jobs
                    .get(n)
                    .is_some_and(|j| j.info.id == id && j.info.visible(owner))
            })
            .context("Unknown command or permission denied")
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    revision: AtomicU64,
    running_count: AtomicUsize,
    // One cap for every agent of the session, children included: they all
    // share this registry.
    limit: AtomicUsize,
    timeout_limit_ms: AtomicU64,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            revision: AtomicU64::new(0),
            running_count: AtomicUsize::new(0),
            limit: AtomicUsize::new(log::READ_LIMIT),
            timeout_limit_ms: AtomicU64::new(0),
        }
    }
}

impl Shared {
    fn notify(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_all();
    }

    fn shutdown(&self, owner: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if let Some(owner) = owner {
            state.stopped.insert(owner.to_owned());
            state.completions.retain(|(sender, _)| sender != owner);
        } else {
            state.closed = true;
            state.completions.clear();
        }
        let matches = |job: &Job| owner.is_none_or(|o| job.info.owner == o);
        for job in state.jobs.values_mut().filter(|j| matches(j)) {
            if let Some(active) = &mut job.active {
                active.stop = true;
            }
        }
        while state
            .jobs
            .values()
            .any(|job| matches(job) && job.active.is_some())
        {
            state = self.changed.wait(state).unwrap();
        }
    }
}

// Workers retain Shared, but not the session lease. Dropping the last registry
// therefore stops even unbounded jobs before the session lock can be released.
#[derive(Default)]
struct Lease {
    shared: Arc<Shared>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.shared.shutdown(None);
    }
}

#[derive(Clone, Default)]
pub struct Registry(Arc<Lease>);

impl Registry {
    pub fn has_running(&self) -> bool {
        self.0.shared.running_count.load(Ordering::Acquire) > 0
    }

    /// Transcript label for one command id. Ids are unique per session, so a
    /// label never depends on which owner is asking.
    pub fn label(&self, id: &str) -> String {
        let command = {
            let state = self.0.shared.state.lock().unwrap();
            state
                .jobs
                .values()
                .find(|job| job.info.id == id)
                .map(|job| job.info.command.clone())
        };
        reference(id, command.as_deref())
    }

    /// Byte cap for one model-facing command result.
    pub fn output_limit(&self) -> usize {
        self.0
            .shared
            .limit
            .load(Ordering::Relaxed)
            .clamp(log::MIN_OUTPUT_LIMIT, log::MAX_OUTPUT_LIMIT)
    }

    /// CLI ceiling shared by foreground and background jobs of every agent.
    pub fn set_timeout_limit(&self, ms: u64) {
        self.0.shared.timeout_limit_ms.store(ms, Ordering::Relaxed);
    }

    /// Sets the cap for one model-facing command result. Every agent of this
    /// session reads the same registry, so children inherit it.
    pub fn set_output_limit(&self, bytes: usize) {
        self.0.shared.limit.store(
            bytes.clamp(log::MIN_OUTPUT_LIMIT, log::MAX_OUTPUT_LIMIT),
            Ordering::Relaxed,
        );
    }

    pub fn attach(&self, directory: &SessionDir) -> Result<()> {
        let mut state = self.0.shared.state.lock().unwrap();
        if state
            .directory
            .as_ref()
            .is_some_and(|d| d.path() == directory.path())
        {
            return Ok(());
        }
        ensure!(
            state.jobs.is_empty() && !state.closed,
            "Command registry is already in use"
        );
        let dir = directory.path().join("commands");
        let mut jobs = BTreeMap::new();
        if dir.try_exists()? {
            ensure!(
                dir.symlink_metadata()?.is_dir(),
                "Invalid commands directory"
            );
            for item in fs::read_dir(dir)? {
                let item = item?;
                let name = item.file_name();
                let Some(num) = name
                    .to_str()
                    .and_then(|s| s.strip_prefix("cmd-"))
                    .and_then(|s| s.strip_suffix(".json"))
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                ensure!(item.file_type()?.is_file(), "Invalid command metadata");
                let mut info: Info = serde_json::from_reader(fs::File::open(item.path())?)?;
                ensure!(info.id == format!("cmd-{num}"), "Invalid command ID");
                let interrupted = info.status == Status::Running;
                if interrupted {
                    info.status = Status::Interrupted;
                }
                let job = Job {
                    info,
                    path: item.path().with_extension("log"),
                    active: None,
                    log: None,
                };
                if interrupted {
                    job.persist()?;
                }
                jobs.insert(num, job);
            }
        }
        state.jobs = jobs;
        state.directory = Some(directory.clone());
        self.0.shared.notify();
        Ok(())
    }

    pub fn shutdown(&self) {
        self.0.shared.shutdown(None);
    }

    pub fn stop_owner(&self, owner: &str) {
        self.0.shared.shutdown(Some(owner));
    }

    pub fn revision(&self) -> u64 {
        self.0.shared.revision.load(Ordering::Relaxed)
    }

    pub fn drain_completions(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.0.shared.state.lock().unwrap().completions)
    }

    pub fn foreground(&self, owner: &str) -> bool {
        self.0
            .shared
            .state
            .lock()
            .unwrap()
            .foreground(owner)
            .is_some()
    }

    pub fn background(&self, owner: &str) -> bool {
        let mut state = self.0.shared.state.lock().unwrap();
        let Some(num) = state.foreground(owner) else {
            return false;
        };
        if !state.permits_background() {
            return false;
        }
        let job = state.jobs.get_mut(&num).unwrap();
        job.info.background = true;
        job.info.user_backgrounded = true;
        if job.persist().is_err() {
            job.info.background = false;
            job.info.user_backgrounded = false;
            return false;
        }
        self.0.shared.notify();
        true
    }

    pub fn list(&self, owner: &str) -> Vec<Info> {
        self.0
            .shared
            .state
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|job| job.info.background && job.info.visible(owner))
            .map(Job::snapshot)
            .collect()
    }

    pub fn run(
        &self,
        owner: &str,
        command: &str,
        cwd: &Path,
        background: bool,
        timeout_ms: Option<u64>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Info> {
        let shared = &self.0.shared;
        let mut state = shared.state.lock().unwrap();
        ensure!(
            !state.closed && !state.stopped.contains(owner),
            "Session or agent has stopped"
        );
        ensure!(!cancel.load(Ordering::Acquire), "Command cancelled");
        ensure!(
            !background || state.permits_background(),
            "Session limit of {MAX_BACKGROUND} running background commands reached"
        );
        let directory = state.directory()?;
        let mut num = state.jobs.keys().next_back().copied().unwrap_or_default();
        let (id, path, log) = loop {
            num = num.checked_add(1).context("No command IDs available")?;
            let id = format!("cmd-{num}");
            let path = directory.join(format!("{id}.log"));
            match CommandLog::new(path.clone()) {
                Ok(log) => break (id, path, Arc::new(Mutex::new(log))),
                // A crash between log creation and metadata commit can leave a
                // log with no corresponding job. Never overwrite or reuse it.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let limit = shared.timeout_limit_ms.load(Ordering::Relaxed);
        let timeout_ms = if limit == 0 {
            timeout_ms
                .or((!background).then_some(30_000))
                .filter(|&n| n != 0)
        } else {
            Some(timeout_ms.filter(|&n| n != 0).unwrap_or(limit).min(limit))
        };
        let started = Instant::now();
        let process = Process::spawn(command, cwd).inspect_err(|_| {
            let _ = fs::remove_file(&path);
        })?;
        let info = Info {
            id,
            owner: owner.to_owned(),
            command: command.to_owned(),
            cwd: cwd.to_owned(),
            pid: Some(process.child.id()),
            started_ms: chrono::Utc::now().timestamp_millis(),
            elapsed_ms: 0,
            timeout_ms,
            background,
            user_backgrounded: false,
            status: Status::Running,
            exit_code: None,
            preview: String::new(),
            discarded_bytes: 0,
        };
        let job = Job {
            info,
            path,
            active: Some(Active {
                started,
                stop: false,
            }),
            log: Some(log.clone()),
        };
        job.persist()?;
        let worker = shared.clone();
        shared.running_count.fetch_add(1, Ordering::AcqRel);
        let spawned = thread::Builder::new()
            .name(job.info.id.clone())
            .spawn(move || {
                worker.supervise(
                    num,
                    process,
                    log,
                    cancel,
                    started,
                    timeout_ms.map(Duration::from_millis),
                );
            });
        if let Err(err) = spawned {
            shared.running_count.fetch_sub(1, Ordering::AcqRel);
            return Err(err.into());
        }
        state.jobs.insert(num, job);
        shared.notify();
        loop {
            let job = state.jobs.get_mut(&num).unwrap();
            if job.info.background || job.active.is_none() {
                // Only this first caller needs a fallback preview; subsequent
                // requests page the bounded log rather than retaining output.
                let preview = std::mem::take(&mut job.info.preview);
                let mut info = job.snapshot();
                info.preview = preview;
                return Ok(info);
            }
            state = shared.changed.wait(state).unwrap();
        }
    }

    pub fn stop(&self, owner: &str, id: &str) -> Result<Info> {
        let shared = &self.0.shared;
        let mut state = shared.state.lock().unwrap();
        let num = state.lookup(owner, id)?;
        if let Some(active) = &mut state.jobs.get_mut(&num).unwrap().active {
            active.stop = true;
        }
        while state.jobs[&num].active.is_some() {
            state = shared.changed.wait(state).unwrap();
        }
        Ok(state.jobs[&num].snapshot())
    }

    #[cfg(test)]
    pub fn wait(
        &self,
        owner: &str,
        id: &str,
        timeout_ms: Option<u64>,
        cancel: &AtomicBool,
    ) -> Result<Info> {
        let shared = &self.0.shared;
        let mut state = shared.state.lock().unwrap();
        let num = state.lookup(owner, id)?;
        let started = Instant::now();
        let timeout = timeout_ms.filter(|&n| n != 0).map(Duration::from_millis);
        while state.jobs[&num].active.is_some() {
            ensure!(!cancel.load(Ordering::Acquire), "Wait cancelled");
            let delay = timeout.map_or(POLL, |t| POLL.min(t.saturating_sub(started.elapsed())));
            if delay.is_zero() {
                break;
            }
            state = shared.changed.wait_timeout(state, delay).unwrap().0;
        }
        Ok(state.jobs[&num].snapshot())
    }

    fn with_log<T>(
        &self,
        owner: &str,
        id: &str,
        f: impl FnOnce(&CommandLog) -> io::Result<T>,
    ) -> Result<(Info, T)> {
        let mut state = self.0.shared.state.lock().unwrap();
        let num = state.lookup(owner, id)?;
        let job = state.jobs.get_mut(&num).unwrap();
        let info = job.snapshot();
        // Cache the sparse newline index, including for resumed commands.
        if job.log.is_none() {
            let mut log = CommandLog::open(job.path.clone())?;
            log.discarded = info.discarded_bytes;
            job.log = Some(Arc::new(Mutex::new(log)));
        }
        let log = job.log.clone().unwrap();
        drop(state);
        let result = f(&log.lock().unwrap())?;
        Ok((info, result))
    }

    pub fn read(
        &self,
        owner: &str,
        id: &str,
        offset: usize,
        limit: usize,
        tail: bool,
    ) -> Result<(Info, LogRead)> {
        self.with_log(owner, id, |log| log.read(offset, limit, tail))
    }

    pub fn page(
        &self,
        owner: &str,
        id: &str,
        top: Option<usize>,
        visible: usize,
    ) -> Result<LogPage> {
        Ok(self.with_log(owner, id, |log| log.page(top, visible))?.1)
    }

    /// Renders the oldest and the newest bytes of a command's output in one
    /// result. `budget` bounds the joined head and tail, not the metadata.
    pub fn inline(&self, owner: &str, id: &str, budget: usize) -> Result<(Info, InlineRead)> {
        self.with_log(owner, id, |log| log.inline(budget))
    }

    /// Finds the lines of a command's retained output that contain `query`.
    pub fn search(
        &self,
        owner: &str,
        id: &str,
        query: &str,
        max_matches: usize,
    ) -> Result<(Info, LogSearch)> {
        self.with_log(owner, id, |log| log.search(query, max_matches))
    }
}

/// A combined stdout/stderr pipe preserves the ordering of writes without
/// buffering an unbounded channel. Never wait for EOF from an escaped writer.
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
            .env_clear()
            .envs(
                ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"]
                    .into_iter()
                    .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
            )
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
            reaped: false,
            eof: false,
        })
    }

    fn exited(&self) -> io::Result<bool> {
        // Keep the leader waitable until its process group has been signalled.
        // With try_wait the PID could already have been reused at that point.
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
        // Do not throttle a producer to one pipeful per cancellation interval.
        // A command may also close its output long before exiting; polling a
        // hung-up pipe would spin in that case.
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

    fn drain(&mut self, log: &Mutex<CommandLog>) -> io::Result<bool> {
        let mut buf = [0u8; 16 * 1024];
        let mut progress = false;
        // Recheck cancellation and deadlines even with a continuously full pipe.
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
                    log.lock().unwrap().append(&buf[..n])?;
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

impl Shared {
    fn supervise(
        &self,
        num: u64,
        mut process: Process,
        log: Arc<Mutex<CommandLog>>,
        cancel: Arc<AtomicBool>,
        started: Instant,
        timeout: Option<Duration>,
    ) {
        let mut tick = 0;
        let mut status = loop {
            let state = self.state.lock().unwrap();
            let job = &state.jobs[&num];
            if job.active.as_ref().unwrap().stop {
                break Status::Stopped;
            }
            if !job.info.background && cancel.load(Ordering::Acquire) {
                break Status::Cancelled;
            }
            drop(state);
            match process.exited() {
                Ok(true) => break Status::Completed,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break Status::Failed,
                Ok(false) => {}
            }
            let elapsed = started.elapsed();
            if timeout.is_some_and(|limit| elapsed >= limit) {
                break Status::TimedOut;
            }
            let Ok(progress) = process.drain(&log) else {
                break Status::Failed;
            };
            if progress || elapsed.as_secs() != tick {
                tick = elapsed.as_secs();
                self.revision.fetch_add(1, Ordering::Relaxed);
            }
            if !progress {
                process
                    .wait_for_output(timeout.map_or(POLL, |t| POLL.min(t.saturating_sub(elapsed))));
            }
        };
        let exit = process.reap().ok();
        if status == Status::Completed && !exit.is_some_and(|s| s.success()) {
            status = Status::Failed;
        }
        let drained = process.drain(&log);
        let mut log = log.lock().unwrap();
        if log.finish().is_err() || drained.is_err() {
            status = Status::Failed;
        }
        let discarded = log.discarded;
        let preview = log.preview();
        drop(log);
        let mut state = self.state.lock().unwrap();
        let job = state.jobs.get_mut(&num).unwrap();
        job.active = None;
        self.running_count.fetch_sub(1, Ordering::AcqRel);
        job.info.status = status;
        job.info.discarded_bytes = discarded;
        job.info.exit_code = exit.and_then(|s| s.code());
        job.info.elapsed_ms = started.elapsed().as_millis() as u64;
        let persisted = job.persist();
        let owner = job.info.owner.clone();
        if job.info.background {
            let exit = job
                .info
                .exit_code
                .map_or_else(|| "none".to_owned(), |code| code.to_string());
            let mut message = format!(
                "Background command {} {}. Exit code: {exit}. Log: {}",
                job.info.id,
                status,
                job.path.display()
            );
            if let Err(error) = persisted {
                message.push_str(&format!(". Failed to save command metadata: {error}"));
            }
            // Name the command after the machine-readable prefix, so existing
            // readers keep the id, status, exit code and log path in place.
            let command = command_label(&job.info.command);
            if !command.is_empty() {
                message.push_str(&format!(". Command: {command}"));
            }
            if !state.closed && !state.stopped.contains(&owner) {
                state.completions.push((owner, message));
            }
        } else {
            job.info.preview = preview;
        }
        self.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "supervisor";
    const OWNER: &str = "supervisor/worker";

    fn until(condition: impl Fn() -> bool) {
        let started = Instant::now();
        while !condition() {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn start(registry: &Registry, owner: &str) -> Result<Info> {
        registry.run(
            owner,
            "exec sleep 30",
            Path::new("."),
            true,
            None,
            Default::default(),
        )
    }

    #[test]
    fn promote_preserves_timeout_and_cancellation_only_interrupts_the_wait() {
        let registry = Registry::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run = {
            let registry = registry.clone();
            let cancel = cancel.clone();
            thread::spawn(move || {
                registry
                    .run(OWNER, "sleep 30", Path::new("."), false, Some(350), cancel)
                    .unwrap()
            })
        };
        until(|| registry.foreground(OWNER));
        assert!(!registry.background(ROOT));
        assert!(registry.background(OWNER));
        let info = run.join().unwrap();
        assert!(info.background && info.user_backgrounded);
        assert_eq!(info.timeout_ms, Some(350));
        cancel.store(true, Ordering::Release);
        assert!(registry.wait(OWNER, &info.id, None, &cancel).is_err());
        let done = registry
            .wait(OWNER, &info.id, Some(5000), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(done.status, Status::TimedOut);
        let messages = registry.drain_completions();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, OWNER);
        assert!(messages[0].1.contains("timed out"));
        assert!(registry.drain_completions().is_empty());
    }

    #[test]
    fn foreground_cancel_terminates_shell_and_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run = {
            let registry = registry.clone();
            let cancel = cancel.clone();
            let path = dir.path().to_owned();
            thread::spawn(move || {
                registry
                    .run(
                        ROOT,
                        "(trap '' TERM; touch ready; sleep 0.25; touch leaked) & wait",
                        &path,
                        false,
                        None,
                        cancel,
                    )
                    .unwrap()
            })
        };
        until(|| dir.path().join("ready").exists());
        cancel.store(true, Ordering::Release);
        let info = run.join().unwrap();
        assert_eq!(info.timeout_ms, Some(30_000));
        assert_eq!(info.status, Status::Cancelled);
        thread::sleep(Duration::from_millis(300));
        assert!(!dir.path().join("leaked").exists());
        assert!(registry.drain_completions().is_empty());
    }

    #[test]
    fn background_limit_is_shared_and_freed_on_stop() {
        let registry = Registry::default();
        for _ in 0..MAX_BACKGROUND {
            assert_eq!(start(&registry, OWNER).unwrap().timeout_ms, None);
        }
        assert!(start(&registry, ROOT).is_err());
        let id = &registry.list(ROOT)[0].id;
        assert_eq!(registry.stop(ROOT, id).unwrap().status, Status::Stopped);
        start(&registry, ROOT).unwrap();
        registry.shutdown();
        assert!(
            registry
                .list(ROOT)
                .iter()
                .all(|j| j.status == Status::Stopped)
        );
        assert!(registry.drain_completions().is_empty());
        assert!(start(&registry, OWNER).is_err());
    }

    #[test]
    fn only_owner_and_ancestors_can_read_wait_or_stop() {
        let registry = Registry::default();
        let id = start(&registry, OWNER).unwrap().id;
        let cancel = AtomicBool::new(false);
        for other in [
            "supervisor/work",
            "supervisor/worker/child",
            "supervisor/sibling",
        ] {
            assert!(registry.list(other).is_empty());
            assert!(registry.read(other, &id, 0, 10, false).is_err());
            assert!(registry.wait(other, &id, Some(1), &cancel).is_err());
            assert!(registry.stop(other, &id).is_err());
        }
        assert_eq!(
            registry.wait(ROOT, &id, Some(1), &cancel).unwrap().status,
            Status::Running
        );
        registry.stop_owner(OWNER);
        assert!(start(&registry, OWNER).is_err());
        assert_eq!(registry.list(ROOT)[0].status, Status::Stopped);
        assert!(registry.drain_completions().is_empty());
        start(&registry, ROOT).unwrap();
    }

    #[test]
    fn resume_restores_history_but_never_reuses_an_old_pid() {
        let root = tempfile::tempdir().unwrap();
        let session = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        let registry = Registry::default();
        registry.attach(&session).unwrap();
        assert!(!session.path().exists());
        let dir = session.writable_path().unwrap().join("commands");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cmd-1.log"), b"orphan").unwrap();
        assert!(
            registry
                .run(
                    ROOT,
                    "true",
                    &root.path().join("missing"),
                    false,
                    None,
                    Default::default()
                )
                .is_err()
        );
        // The command prints its output from a file, so the notice can name the
        // command without carrying what it printed.
        fs::write(root.path().join("leak"), b"secret").unwrap();
        let task = registry
            .run(
                OWNER,
                "cat leak; exit 7",
                root.path(),
                true,
                Some(0),
                Default::default(),
            )
            .unwrap();
        let mut info = registry
            .wait(ROOT, &task.id, Some(5000), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(info.status, Status::Failed);
        assert_eq!(info.exit_code, Some(7));
        assert_eq!(fs::read(dir.join("cmd-1.log")).unwrap(), b"orphan");
        let notice = registry.drain_completions().pop().unwrap().1;
        assert!(
            notice.contains("Exit code: 7")
                && notice.contains(".log")
                && notice.contains("Command: cat leak")
                && !notice.contains("secret")
        );
        drop(registry);
        // Simulate a previous host exiting before persisting the final state.
        info.status = Status::Running;
        info.exit_code = None;
        fs::write(
            dir.join(format!("{}.json", task.id)),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        let restored = Registry::default();
        restored.attach(&session).unwrap();
        assert_eq!(restored.list(OWNER)[0].status, Status::Interrupted);
        assert_eq!(
            restored
                .read(ROOT, &task.id, 0, 20, false)
                .unwrap()
                .1
                .output,
            "secret"
        );
        assert_eq!(
            restored.stop(OWNER, &task.id).unwrap().status,
            Status::Interrupted
        );
        assert!(restored.drain_completions().is_empty());
        assert_ne!(start(&restored, OWNER).unwrap().id, task.id);
    }

    #[test]
    fn command_previews_skip_a_simple_directory_prefix() {
        assert_eq!(command_preview("cd /tmp && rg Cargo"), "rg Cargo");
        assert_eq!(
            command_preview("cd '/tmp/a && b' && rg Cargo"),
            "cd '/tmp/a && b' && rg Cargo"
        );
        assert_eq!(
            command_preview("cd /tmp; echo done && rg Cargo"),
            "cd /tmp; echo done && rg Cargo"
        );
    }

    #[test]
    fn references_name_the_command_before_the_id_they_keep() {
        assert_eq!(
            reference("cmd-21", Some("cd /tmp && cargo test --all-targets")),
            "cargo test --all-targets (cmd-21)"
        );
        // Unknown commands keep the id alone, and no label spans lines.
        assert_eq!(reference("cmd-21", None), "cmd-21");
        assert_eq!(reference("cmd-21", Some("  \n")), "cmd-21");
        assert_eq!(
            reference("cmd-21", Some("echo a\necho b")),
            "echo a echo b (cmd-21)"
        );
        assert_eq!(
            reference("cmd-21", Some("printf '\x1b[31mred")),
            "printf 'red (cmd-21)"
        );
        // Long commands are cut, and the id stays visible after the ellipsis.
        let long = reference("cmd-21", Some(&"a".repeat(200)));
        assert!(long.ends_with(" (cmd-21)"), "{long}");
        assert!(long.contains('\u{2026}'), "{long}");
        assert!(long.chars().count() < 70, "{long}");
    }

    #[test]
    fn labels_resolve_known_ids_and_keep_unknown_ones() {
        let registry = Registry::default();
        let task = start(&registry, OWNER).unwrap();
        let label = registry.label(&task.id);
        assert_eq!(label, format!("exec sleep 30 ({})", task.id));
        // Ids are per session, so the label never depends on the owner asking.
        assert_eq!(registry.label(&task.id), label);
        assert_eq!(registry.label("cmd-999"), "cmd-999");
        assert_eq!(registry.label(""), "");
        // A finished command still names itself while its output is readable.
        registry.stop(ROOT, &task.id).unwrap();
        assert_eq!(registry.label(&task.id), label);
        registry.shutdown();
    }

    #[cfg(windows)]
    #[test]
    fn spawned_command_runs_in_its_own_job() {
        let mut process =
            super::Process::spawn("sleep 30", &std::env::current_dir().unwrap()).unwrap();
        assert!(process.job.contains(&process.child));
        process.job.kill();
        assert!(!process.child.wait().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn spawned_command_is_session_leader_without_controlling_tty() {
        let registry = Registry::default();
        let cwd = std::env::current_dir().unwrap();
        let command = if cfg!(target_os = "macos") {
            "python3 -c 'import os, sys; p = int(sys.argv[1]); print(os.getsid(p), os.getpgid(p), p)' $$; if ( : < /dev/tty ) 2>/dev/null; then echo TTY_OPEN; else echo TTY_CLOSED; fi"
        } else {
            "ps -o sid=,pgid=,pid= -p $$; if ( : < /dev/tty ) 2>/dev/null; then echo TTY_OPEN; else echo TTY_CLOSED; fi"
        };
        let info = registry
            .run(
                ROOT,
                command,
                &cwd,
                false,
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        let (_, read) = registry.read(ROOT, &info.id, 0, 4096, false).unwrap();
        let mut lines = read.output.lines().map(str::trim).filter(|l| !l.is_empty());
        let ids: Vec<i32> = lines
            .next()
            .expect("ps output")
            .split_whitespace()
            .map(|n| n.parse().expect("numeric id"))
            .collect();
        assert_eq!(ids.len(), 3, "unexpected ps line: {:?}", read.output);
        assert_eq!(ids[0], ids[2], "child must be session leader (sid == pid)");
        assert_eq!(
            ids[1], ids[2],
            "child must be process group leader (pgid == pid)"
        );
        assert_eq!(lines.next(), Some("TTY_CLOSED"), "{}", read.output);
        registry.shutdown();
    }
}
