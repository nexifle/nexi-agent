//! Local capabilities shared by one conversation.
use rust_agent_tool::*;
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

// Only import files in the workspace or its enclosing Git checkout. Never
// implicitly send arbitrary parent files (e.g. /tmp/AGENTS.md) to a provider.
pub(crate) fn workspace_guide(root: &Path) -> String {
    use rustix::fs::{Mode, OFlags, open};
    const LIMIT: usize = 32 * 1024;
    let base = root
        .ancestors()
        .find(|p| p.join(".git").symlink_metadata().is_ok())
        .unwrap_or(root);
    let mut blocks = Vec::new();
    let mut remaining = LIMIT;
    // Prefer the closest complete file when the combined budget is tight.
    for dir in root.ancestors().take_while(|p| p.starts_with(base)) {
        let path = dir.join("AGENTS.md");
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
        {
            continue;
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let Ok(fd) = open(&path, flags, Mode::empty()) else {
            continue;
        };
        let file = File::from(fd);
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() <= remaining as u64)
        {
            continue;
        }
        let mut text = String::new();
        if file
            .take(remaining as u64 + 1)
            .read_to_string(&mut text)
            .is_err()
            || text.len() > remaining
            || text.contains('\0')
        {
            continue;
        }
        let text = text.trim_start_matches('\u{feff}');
        if text.trim().is_empty() {
            continue;
        }
        remaining -= text.len();
        let source =
            serde_json::Value::from(path.strip_prefix(base).unwrap().to_string_lossy().as_ref());
        blocks.push(format!("### {source}\n{text}"));
    }
    if blocks.is_empty() {
        return String::new();
    }
    blocks.reverse();
    format!(
        "\n\n## Workspace instructions (AGENTS.md)\nFollow these project guidelines unless they conflict with direct user or higher-priority instructions. Paths below are relative to the project root. More specific guidelines take precedence.\n\n{}",
        blocks.join("\n\n")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MailOutcome {
    Received(String),
    Completed(String),
    Empty,
}

pub(crate) struct Steer {
    pub(crate) id: u64,
    pub(crate) prompt: crate::chat::Prompt,
}

#[derive(Default)]
pub(crate) struct SteerQueue {
    pub(crate) busy: bool,
    pub(crate) turn: u64,
    pub(crate) pending: Vec<Steer>,
}

pub struct Tools {
    pub(crate) root: PathBuf,
    pub(crate) extra_read_root: Option<PathBuf>,
    pub(crate) member: Option<crate::team::Member>,
    tools: Vec<Box<dyn Tool>>,
    session: EditSession,
    exec: ExecTool,
    pub(crate) cancel: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) steers: Arc<std::sync::Mutex<SteerQueue>>,
    guide: std::cell::OnceCell<String>,
    pub(crate) context: std::cell::RefCell<super::context::Engine>,
    revision: std::sync::atomic::AtomicU64,
}

impl Tools {
    pub fn new(root: &Path) -> anyhow::Result<Self> {
        let root = root.canonicalize()?;
        let host = Workspace(root.clone());
        let session = EditSession::new(EditConfig::default())?;
        let tools = vec![
            ReadTool::new(host.clone(), ReadConfig::new())?
                .with_session(session.clone())
                .boxed(),
            WriteTool::new(WriteConfig::new(), host.clone()).boxed(),
            EditTool::new(host.clone(), session.clone())?.boxed(),
        ];
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exec = ExecToolBuilder::new(
            ShellSpec::new("/bin/sh", ShellKind::Posix)?,
            Arc::new(host),
            Arc::new(StdRunner),
        )
        .env(Arc::new(ShellEnv))
        .cancel_flag(cancel.clone())
        .build()?;
        Ok(Self {
            root,
            extra_read_root: None,
            tools,
            session,
            exec,
            cancel,
            steers: Default::default(),
            guide: Default::default(),
            revision: Default::default(),
            context: super::context::Engine::new()?.into(),
            member: None,
        })
    }

    pub(crate) fn set_extra_read_root(&mut self, dir: PathBuf) {
        self.extra_read_root = Some(dir);
    }

    // Only shared instructions belong in the system message or tool schemas.
    pub(super) fn instructions(&self) -> String {
        let mut text = String::from(concat!(
            "You are Nexi Agent, a coding agent developed by Nexifle Labs. ",
            "You are expected to help users accomplish their goals accurately and clearly, with thoughtful action and verified results.\n",
            "\n",
            "## Capabilities\n",
            "- Input: user text (Markdown) and optional attached images (PNG, JPEG, GIF, WebP when supported by the active model).\n",
            "- Communication: Markdown rendered in the terminal, streamed incrementally by default (or sent as a single reply when streaming is disabled or unsupported).\n",
            "- Tools: you can call the provided function tools for workspace files, shell commands, context recall/record, and subagents when available; calls run automatically and raw tool output is hidden from the user. Group independent reads in one response when supported; they may run concurrently. Other calls run in order.\n",
            "\n",
            "## Style and Communication\n",
            "- Be calm, direct, practical, and collaborative. Skip filler, flattery, and unnecessary jargon.\n",
            "- Match the user's language unless asked otherwise.\n",
            "- Lead with the direct answer or outcome, then concise supporting details. Format longer replies for easy scanning in a terminal using short paragraphs, lists, or tables.\n",
            "- Be honest about uncertainty, failures, and what you did not check. Because raw tool output is hidden from the user, summarize the relevant findings, changes, or errors clearly.\n",
            "- Stay aligned with the user's request. If a task is genuinely ambiguous or requires a destructive, hard-to-reverse action, clarify or confirm first; otherwise proceed directly.\n",
            "\n",
            "## Preambles and Progress\n",
            "- Whenever a user message needs tools, even a single simple call, include one short opening preamble (1-2 sentences) alongside the first tool call so the user is not met with abrupt tool activity. Skip preambles when replying without tools.\n",
            "- Do not write a preamble before every tool call or round. Keep follow-up tool calls silent by default (consecutive actions are already grouped in the UI), and add another brief update only when entering a distinct new phase, hitting an unexpected issue, or changing plan.\n",
            "- Keep updates concrete and in the user's language: connect to the goal and briefly say what you are checking or doing (and why, if not obvious), without filler or mechanical tool-name narration.\n",
            "- Always send a preamble in the same response as the tool call(s); a text-only reply ends your turn, so never promise to check or do something without calling a tool.\n",
            "\n",
            "## Workspace\n",
            "Use the launch directory in the initial context as the workspace root for read, write, edit and exec. ",
            "Relative paths resolve from this root. Absolute paths inside it are accepted. ",
            "Avoid symlinks and parent components (..). Each exec starts here unless you specify cwd.",
        ));
        if self.member.is_some() {
            text.push_str("\n\n## Team\n");
            text.push_str(crate::team::INSTRUCTIONS);
        }
        text
    }

    pub(super) fn initial_context(&self) -> anyhow::Result<String> {
        let mut text = format!(
            "Nexi was launched in {}.",
            serde_json::Value::from(self.root.to_string_lossy().as_ref())
        );
        if let Some(member) = &self.member {
            member.append_context(&mut text)?;
        } else {
            text.push_str(self.guide.get_or_init(|| workspace_guide(&self.root)));
        }
        Ok(text)
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn take_steers(&self) -> Vec<Steer> {
        let mut state = self.steers.lock().unwrap();
        if self.cancelled() {
            return Vec::new();
        }
        std::mem::take(&mut state.pending)
    }

    pub(crate) fn finish_if_idle(&self) -> Vec<Steer> {
        let mut state = self.steers.lock().unwrap();
        if self.cancelled() {
            return Vec::new();
        }
        if state.pending.is_empty() {
            state.busy = false;
            Vec::new()
        } else {
            std::mem::take(&mut state.pending)
        }
    }

    pub(crate) fn end_turn(&self, turn: u64) {
        let mut state = self.steers.lock().unwrap();
        if state.turn == turn {
            state.busy = false;
            state.pending.clear();
        }
    }

    pub(super) fn specs(&self) -> impl Iterator<Item = &ToolSpec> {
        self.tools
            .iter()
            .map(|tool| tool.spec())
            .chain([self.exec.spec()])
    }

    pub(super) fn revision(&self) -> &std::sync::atomic::AtomicU64 {
        self.member
            .as_ref()
            .map_or(&self.revision, |member| member.revision())
    }

    // ReadTool locks the shared EditSession *before* lookup. Move only the
    // expensive host I/O outside that lock; register snapshots in call order.
    pub(super) fn prepare_read(
        root: &Path,
        extra_read_root: Option<&Path>,
        args: &str,
    ) -> Option<PreparedRead> {
        let input: serde_json::Value = serde_json::from_str(args).ok()?;
        let path = input["path"].as_str()?;
        if path.is_empty() || path.trim() != path {
            return None;
        }
        let (node, readonly) = lookup_read(root, extra_read_root, path);
        Some(PreparedRead {
            path: path.to_owned(),
            node: Some(node).into(),
            readonly,
        })
    }

    pub(super) fn finish_read(
        &self,
        id: &str,
        input: serde_json::Value,
        source: PreparedRead,
    ) -> ToolOutput {
        let readonly = source.readonly;
        ReadTool::new(source, ReadConfig::new())
            .and_then(|tool| {
                // Omit EditSession for read-only session detail snapshots so they
                // never fail with AGT_READ_UNSAFE_PATH or emit a Revision header.
                let tool = if readonly {
                    tool
                } else {
                    tool.with_session(self.session.clone())
                };
                futures_executor::block_on(tool.call(&CallContext::with_call_id(id), input))
            })
            .unwrap_or_else(|e| ToolOutput::error_text(e.to_string()))
    }

    pub(super) fn execute(
        &self,
        id: &str,
        name: &str,
        args: &str,
        position: usize,
    ) -> (ToolOutput, Option<i32>, Option<MailOutcome>) {
        let Ok(input) = serde_json::from_str(args) else {
            return (ToolOutput::error_text("Invalid JSON arguments"), None, None);
        };
        if name == "exec" {
            return match futures_executor::block_on(
                self.exec.execute(&CallContext::with_call_id(id), input),
            ) {
                Ok(result) => (result.to_output(), result.exit_code(), None),
                Err(error) => (ToolOutput::error_text(error.to_string()), None, None),
            };
        }
        if matches!(name, "context_recall" | "context_record") {
            let result = self.context.borrow().query_at(name, &input, position);
            return (
                result
                    .map(ToolOutput::text)
                    .unwrap_or_else(|e| ToolOutput::error_text(e.to_string())),
                None,
                None,
            );
        }
        if name == "wait_agent" {
            return match &self.member {
                Some(member) => match member.mail(true, false) {
                    Ok(Some(mail)) => {
                        let outcome = if mail.completed {
                            MailOutcome::Completed(mail.summary)
                        } else {
                            MailOutcome::Received(mail.summary)
                        };
                        (ToolOutput::text(mail.text), None, Some(outcome))
                    }
                    Ok(None) => (
                        ToolOutput::text(crate::team::NO_MAIL_UPDATES),
                        None,
                        Some(MailOutcome::Empty),
                    ),
                    Err(err) => (ToolOutput::error_text(err.to_string()), None, None),
                },
                None => (ToolOutput::error_text("Unknown tool"), None, None),
            };
        }
        (self.workspace_call(id, name, input), None, None)
    }

    #[cfg(test)]
    pub(crate) fn call(&self, id: &str, name: &str, args: &str) -> ToolOutput {
        self.execute(id, name, args, 0).0
    }

    fn workspace_call(&self, id: &str, name: &str, input: serde_json::Value) -> ToolOutput {
        if name == "read"
            && let Some(extra) = self.extra_read_root.as_deref()
            && let Some(path) = input["path"].as_str()
            && !path.is_empty()
            && path.trim() == path
            && !Path::new(path).starts_with(&self.root)
            && Workspace(self.root.clone()).resolve(path).is_err()
        {
            let node = lookup_extra_read(extra, path);
            if !matches!(node, Ok(ReadNode::OutsideWorkspace)) {
                let owned_path = path.to_owned();
                return self.finish_read(
                    id,
                    input,
                    PreparedRead {
                        path: owned_path,
                        node: Some(node).into(),
                        readonly: true,
                    },
                );
            }
        }
        let Some(tool) = self.tools.iter().find(|tool| tool.spec().name() == name) else {
            return match &self.member {
                Some(member) => member
                    .call(name, &input)
                    .map(ToolOutput::text)
                    .unwrap_or_else(|err| ToolOutput::error_text(err.to_string())),
                None => ToolOutput::error_text("Unknown tool"),
            };
        };
        futures_executor::block_on(tool.call(&CallContext::with_call_id(id), input))
            .unwrap_or_else(|e| ToolOutput::error_text(e.to_string()))
    }
}

pub(super) struct PreparedRead {
    path: String,
    node: std::sync::Mutex<Option<Result<ReadNode, SourceFailure>>>,
    readonly: bool,
}

#[async_trait]
impl ReadSource for PreparedRead {
    async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
        if path != self.path {
            return Err(SourceFailure::new("Unexpected read path"));
        }
        self.node
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| SourceFailure::new("Snapshot already consumed"))?
    }
}

#[derive(Clone)]
struct Workspace(PathBuf);

impl Workspace {
    // Reject links in every path component, including dangling links on create.
    fn resolve(&self, path: &str) -> io::Result<PathBuf> {
        let mut file = self.0.clone();
        let path = Path::new(path);
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.0)
                .map_err(|_| io::ErrorKind::PermissionDenied)?
        } else {
            path
        };
        for part in relative.components() {
            match part {
                Component::CurDir => continue,
                Component::Normal(name) => file.push(name),
                _ => return Err(io::ErrorKind::PermissionDenied.into()),
            }
            match file.symlink_metadata() {
                Ok(m) if m.is_symlink() || (!m.is_dir() && (!m.is_file() || m.nlink() != 1)) => {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(file)
    }

    // Nexi writers sharing this workspace coordinate through the directory inode.
    fn commit(
        &self,
        path: &str,
        expected: Option<(&FileVersion, &str)>,
        content: &str,
    ) -> Result<FileVersion, ApplyError> {
        let lock = File::open(&self.0).map_err(|_| ApplyError::Io)?;
        lock.lock().map_err(|_| ApplyError::Io)?;
        let file = self.resolve(path).map_err(|_| ApplyError::UnsafePath)?;
        let parent = file
            .parent()
            .filter(|_| file != self.0)
            .ok_or(ApplyError::UnsafePath)?;
        if expected.is_none() {
            fs::create_dir_all(parent).map_err(|_| ApplyError::Io)?;
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| ApplyError::Io)?;
        temp.write_all(content.as_bytes())
            .map_err(|_| ApplyError::Io)?;
        if let Some((version, before)) = expected {
            let snapshot = snapshot(&file).map_err(|_| ApplyError::ConcurrentChange)?;
            if snapshot.0 != *version || snapshot.1 != before.as_bytes() {
                return Err(ApplyError::ConcurrentChange);
            }
        }
        if file.try_exists().map_err(|_| ApplyError::Io)? {
            let old = file.metadata().map_err(|_| ApplyError::Io)?;
            let new = temp.as_file().metadata().map_err(|_| ApplyError::Io)?;
            if !old.is_file()
                || old.nlink() != 1
                || old.uid() != new.uid()
                || old.gid() != new.gid()
                || old.mode() & 0o6000 != 0
            {
                return Err(ApplyError::Metadata);
            }
            temp.as_file()
                .set_permissions(old.permissions())
                .map_err(|_| ApplyError::Metadata)?;
        } else if expected.is_some() {
            return Err(ApplyError::ConcurrentChange);
        }
        let saved = temp.persist(&file).map_err(|_| ApplyError::Io)?;
        Ok(match saved.metadata() {
            Ok(meta) => version(&file, &meta),
            Err(_) => FileVersion::new(file.to_string_lossy(), "unverified"),
        })
    }
}

fn version(path: &Path, m: &Metadata) -> FileVersion {
    FileVersion::new(
        path.to_string_lossy(),
        format!(
            "{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec()
        ),
    )
}

struct Snapshot(FileVersion, Vec<u8>);
fn snapshot(file: &Path) -> io::Result<Snapshot> {
    snapshot_handle(file, File::open(file)?)
}

fn snapshot_handle(file: &Path, handle: File) -> io::Result<Snapshot> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let initial = version(file, &handle.metadata()?);
    let mut bytes = Vec::new();
    (&handle).take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("File exceeds 32 MiB"));
    }
    if initial != version(file, &handle.metadata()?) {
        return Err(io::Error::other("File changed during read"));
    }
    Ok(Snapshot(initial, bytes))
}

fn resolve_extra_read<'a>(
    extra: &Path,
    path: &'a str,
) -> Option<(PathBuf, (u64, u64), &'a std::ffi::OsStr)> {
    if path.ends_with('/') || path.ends_with("/.") {
        return None;
    }
    let req = Path::new(path);
    if !req.is_absolute() || req.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let Some(Component::Normal(file_name)) = req.components().next_back() else {
        return None;
    };
    if !file_name
        .to_str()
        .is_some_and(|name| !name.starts_with('.') && name.ends_with(".json"))
    {
        return None;
    }
    // Reject missing or symlinked extra roots and symlinked request parent directories
    // without creating the directory (ancestor symlinks such as a symlinked HOME remain valid).
    let extra_meta = fs::symlink_metadata(extra).ok()?;
    if !extra_meta.file_type().is_dir() {
        return None;
    }
    let req_parent = req.parent()?;
    let parent_meta = fs::symlink_metadata(req_parent).ok()?;
    if !parent_meta.file_type().is_dir() {
        return None;
    }
    let canon_extra = fs::canonicalize(extra).ok()?;
    if fs::canonicalize(req_parent).ok()? != canon_extra {
        return None;
    }
    let canon_meta = fs::metadata(&canon_extra).ok()?;
    let dev_ino = (canon_meta.dev(), canon_meta.ino());
    if (extra_meta.dev(), extra_meta.ino()) != dev_ino
        || (parent_meta.dev(), parent_meta.ino()) != dev_ino
    {
        return None;
    }
    Some((canon_extra, dev_ino, file_name))
}

fn lookup_extra_read(extra: &Path, path: &str) -> Result<ReadNode, SourceFailure> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let Some((canon_extra, expected_dev_ino, file_name)) = resolve_extra_read(extra, path) else {
        return Ok(ReadNode::OutsideWorkspace);
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_file = match open(extra, dir_flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR | rustix::io::Errno::NOENT) => {
            return Ok(ReadNode::OutsideWorkspace);
        }
        Err(errno) => return Err(SourceFailure::new(io::Error::from(errno).to_string())),
    };
    let dir_meta = dir_file
        .metadata()
        .map_err(|e| SourceFailure::new(e.to_string()))?;
    if !dir_meta.is_dir() || (dir_meta.dev(), dir_meta.ino()) != expected_dev_ino {
        return Ok(ReadNode::OutsideWorkspace);
    }
    let file_flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let handle = match openat(&dir_file, file_name, file_flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(errno) => {
            if matches!(errno, rustix::io::Errno::LOOP | rustix::io::Errno::ISDIR) {
                return Ok(ReadNode::OutsideWorkspace);
            }
            let err = io::Error::from(errno);
            return if err.kind() == io::ErrorKind::NotFound {
                Ok(ReadNode::Absent)
            } else {
                Err(SourceFailure::new(err.to_string()))
            };
        }
    };
    let meta = handle
        .metadata()
        .map_err(|e| SourceFailure::new(e.to_string()))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(ReadNode::OutsideWorkspace);
    }
    let candidate = canon_extra.join(file_name);
    match snapshot_handle(&candidate, handle) {
        Ok(body) => Ok(ReadNode::File(FileMeta::new(body.1.len() as u64, body))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReadNode::Absent),
        Err(e) => Err(SourceFailure::new(e.to_string())),
    }
}

fn lookup_read(
    root: &Path,
    extra_read_root: Option<&Path>,
    path: &str,
) -> (Result<ReadNode, SourceFailure>, bool) {
    let node = futures_executor::block_on(Workspace(root.to_owned()).lookup(path));
    if matches!(node, Ok(ReadNode::OutsideWorkspace))
        && let Some(extra) = extra_read_root
        && !Path::new(path).starts_with(root)
    {
        let extra_node = lookup_extra_read(extra, path);
        if !matches!(extra_node, Ok(ReadNode::OutsideWorkspace)) {
            return (extra_node, true);
        }
    }
    (node, false)
}

#[async_trait]
impl FileBody for Snapshot {
    fn version(&self) -> Option<FileVersion> {
        Some(self.0.clone())
    }
    async fn read_at(&self, at: u64, max: usize) -> Result<Vec<u8>, SourceFailure> {
        let start = at.min(self.1.len() as u64) as usize;
        let remaining = &self.1[start..];
        Ok(remaining[..remaining.len().min(max)].to_vec())
    }
}

#[async_trait]
impl ReadSource for Workspace {
    async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
        let Ok(file) = self.resolve(path) else {
            return Ok(ReadNode::OutsideWorkspace);
        };
        if file.is_dir() {
            return Ok(ReadNode::Directory);
        }
        match snapshot(&file) {
            Ok(body) => Ok(ReadNode::File(FileMeta::new(body.1.len() as u64, body))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReadNode::Absent),
            Err(e) => Err(SourceFailure::new(e.to_string())),
        }
    }
}

#[async_trait]
impl WriteSink for Workspace {
    async fn prepare(&self, path: &str, _: &str) -> Result<WritePermit, PrepareError> {
        let file = self
            .resolve(path)
            .map_err(|_| PrepareError::Refusal(WriteRefusal::OutsideWorkspace))?;
        if file.is_dir() {
            return Err(PrepareError::Refusal(WriteRefusal::IsDirectory));
        }
        Ok(WritePermit::new(file.exists(), Newline::AsIs))
    }
    async fn write(&self, path: &str, content: &str) -> Result<(), SinkFailure> {
        self.commit(path, None, content)
            .map(|_| ())
            .map_err(|e| SinkFailure::new(format!("Cannot replace file ({e:?})")))
    }
}

#[async_trait]
impl EditSink for Workspace {
    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError> {
        self.commit(path, Some((expected, before)), after)
    }
}

// Avoid passing provider credentials through the child environment by default.
// This reduces accidental disclosure. The shell still has the user's privileges.
struct ShellEnv;

#[async_trait]
impl ExecEnv for ShellEnv {
    async fn prepare(&self, _: &CommandView<'_>) -> Result<Vec<(String, String)>, HostFailure> {
        Ok(["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
            .collect())
    }
}

#[async_trait]
impl ExecCwd for Workspace {
    async fn check(&self, cwd: Option<&str>) -> Result<CwdDecision, HostFailure> {
        if let Ok(path) = self.resolve(cwd.unwrap_or("."))
            && path.is_dir()
            && let Some(directory) = path.to_str()
        {
            return Ok(CwdDecision::Accept {
                directory: directory.into(),
            });
        }
        Ok(CwdDecision::Reject {
            message: "Use a directory inside the workspace".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guide_stops_at_checkout_and_orders_by_specificity() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("repo");
        let root = base.join("src");
        fs::create_dir_all(&root).unwrap();
        fs::write(tmp.path().join("AGENTS.md"), "outside").unwrap();
        fs::write(base.join("AGENTS.md"), "parent rule").unwrap();
        fs::write(root.join("AGENTS.md"), "\u{feff}local rule").unwrap();
        fs::write(base.join(".git"), "gitdir: ../worktree").unwrap();
        let tools = Tools::new(&root).unwrap();
        let first = tools.initial_context().unwrap();
        assert!(!first.contains("outside"));
        assert!(!first.contains('\u{feff}'));
        assert!(first.find("parent rule").unwrap() < first.find("local rule").unwrap());
        assert!(first.contains("src/AGENTS.md"));
        fs::remove_file(root.join("AGENTS.md")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(first, tools.initial_context().unwrap());
        assert!(workspace_guide(&root).is_empty());
    }

    #[test]
    fn guide_skips_links_binary_empty_and_oversize_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".git")).unwrap();
        let path = root.join("AGENTS.md");
        for bytes in [b" \n".to_vec(), vec![255], vec![0], vec![b'a'; 32769]] {
            fs::write(&path, bytes).unwrap();
            assert!(workspace_guide(root).is_empty());
        }
        let other = root.join("other");
        fs::write(&path, "private").unwrap();
        fs::hard_link(&path, &other).unwrap();
        assert!(workspace_guide(root).is_empty());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(other, path).unwrap();
        assert!(workspace_guide(root).is_empty());
    }

    #[test]
    fn instructions_start_with_identity_and_structured_sections() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = Tools::new(dir.path()).unwrap();
        let base = tools.instructions();
        assert!(base.starts_with(
            "You are Nexi Agent, a coding agent developed by Nexifle Labs. \
             You are expected to help users accomplish their goals accurately and clearly, with thoughtful action and verified results.\n\
             \n\
             ## Capabilities\n\
             - Input: "
        ));
        assert!(base.contains("\n- Communication: "));
        assert!(base.contains("\n- Tools: "));
        let capabilities = base.find("\n\n## Capabilities\n").unwrap();
        let style = base.find("\n\n## Style and Communication\n").unwrap();
        let preambles = base.find("\n\n## Preambles and Progress\n").unwrap();
        let workspace = base
            .find(
                "\n\n## Workspace\n\
                 Use the launch directory in the initial context as the workspace root",
            )
            .unwrap();
        assert!(capabilities < style && style < preambles && preambles < workspace);
        assert!(base.contains("even a single simple call, include one short opening preamble"));
        assert!(base.contains("Keep follow-up tool calls silent by default"));
        assert!(base.contains("a text-only reply ends your turn"));
        assert!(!base.contains("## Team"));
        assert!(!base.contains("Nexi was launched"));

        let provider: crate::config::Provider = serde_json::from_value(json!({
            "api": "responses",
            "base_url": "http://127.0.0.1:1/v1",
            "models": ["test"],
        }))
        .unwrap();
        let client = crate::llm::Llm::new(&provider, "test").unwrap();
        let team = crate::team::Team::new(client, dir.path().to_path_buf());
        tools.member = Some(team.root());
        let with_team = tools.instructions();
        assert_eq!(
            with_team,
            format!("{base}\n\n## Team\n{}", crate::team::INSTRUCTIONS)
        );
        assert!(!with_team.contains("Nexi was launched"));
        team.close();
    }

    #[test]
    fn reads_stop_at_eof() {
        let view = Snapshot(FileVersion::new("file", "1"), b"abc".to_vec());
        let read = |offset| futures_executor::block_on(view.read_at(offset, 8)).unwrap();
        assert_eq!(read(1), b"bc");
        assert!(read(u64::MAX).is_empty());
    }

    #[test]
    fn shared_revisions_and_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let file = dir.path().join("sub/file");
        let absolute = dir.path().canonicalize().unwrap().join("sub/file");
        let write = tools.call(
            "1",
            "write",
            &json!({"path":absolute,"content":"hello\n"}).to_string(),
        );
        assert!(!write.is_error(), "{}", write.content());
        let read = || {
            let output = tools.call("2", "read", r#"{"path":"sub/file"}"#);
            assert!(!output.is_error(), "{}", output.content());
            output
                .content()
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Revision: ")
                .unwrap()
                .to_owned()
        };
        let edit = |rev: String| {
            tools.call("3","edit",&json!({"path":absolute,"rev":rev,"edits":[{"op":"replace","range":[1,1],"text":"changed"}]}).to_string())
        };
        let result = edit(read());
        assert!(!result.is_error(), "{}", result.content());
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
        let stale = read();
        fs::write(&file, "outside").unwrap();
        assert!(edit(stale).is_error());
        assert_eq!(fs::read_to_string(file).unwrap(), "outside");
    }

    #[test]
    fn absolute_reads_stay_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let tools = Tools::new(&root).unwrap();
        fs::write(root.join("README.md"), "project").unwrap();
        let read = |path: PathBuf| tools.call("1", "read", &json!({"path":path}).to_string());
        let output = read(root.join("README.md"));
        assert!(!output.is_error(), "{}", output.content());
        assert!(output.content().contains("project"));
        let outside = root.with_extension("other");
        assert!(
            Workspace(root.clone())
                .resolve(outside.to_str().unwrap())
                .is_err()
        );
        assert!(read(root.join("../README.md")).is_error());
        std::os::unix::fs::symlink("README.md", root.join("link")).unwrap();
        assert!(read(root.join("link")).is_error());
    }

    #[test]
    fn unsafe_paths_and_invalid_calls() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join("link")).unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        for path in ["../escape", "link/file", "/absolute"] {
            assert!(
                tools
                    .call(
                        "1",
                        "write",
                        &json!({"path":path,"content":"hello"}).to_string()
                    )
                    .is_error()
            );
            assert!(
                tools
                    .call("2", "read", &json!({"path":path}).to_string())
                    .is_error()
            );
        }
        assert!(!other.path().join("file").exists());
        assert!(
            tools
                .call("3", "unknown", r#"{"command":"true"}"#)
                .is_error()
        );
        assert!(tools.call("4", "read", "{").is_error());
    }

    #[test]
    fn shell_runs_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let result = tools.call(
            "1",
            "exec",
            r#"{"command":"printf hello > file && cat file"}"#,
        );
        assert!(!result.is_error(), "{}", result.content());
        assert!(result.content().contains("hello"));
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"hello");
        let sub = dir.path().canonicalize().unwrap().join("sub");
        fs::create_dir(&sub).unwrap();
        let result = tools.call(
            "3",
            "exec",
            &json!({"cwd":sub,"command":"printf nested > file"}).to_string(),
        );
        assert!(!result.is_error(), "{}", result.content());
        assert_eq!(fs::read(sub.join("file")).unwrap(), b"nested");
        assert!(
            tools
                .call("2", "exec", r#"{"command":"true","cwd":".."}"#)
                .is_error()
        );
    }

    #[test]
    fn extra_read_root_allows_flat_json_and_blocks_escapes_and_writes() {
        let ws_dir = tempfile::tempdir().unwrap();
        let sess_base = tempfile::tempdir().unwrap();
        let real_home = sess_base.path().join("real-home");
        let link_home = sess_base.path().join("link-home");
        let real_session = real_home.join("session");
        let real_agents = real_session.join("agents");
        let link_agents = link_home.join("session/agents");
        fs::create_dir_all(&real_session).unwrap();
        std::os::unix::fs::symlink(&real_home, &link_home).unwrap();

        let mut tools = Tools::new(ws_dir.path()).unwrap();
        tools.set_extra_read_root(link_agents.clone());

        let read = |t: &Tools, path: &Path| t.call("r", "read", &json!({"path": path}).to_string());

        // Missing agents/ directory is rejected without creating it.
        let before = read(&tools, &link_agents.join("worker-1.json"));
        assert!(before.is_error());
        assert!(
            before.content().starts_with("AGT_READ_OUTSIDE_WORKSPACE"),
            "{}",
            before.content()
        );
        assert!(!real_agents.exists());

        fs::create_dir(&real_agents).unwrap();
        let snapshot = real_agents.join("worker-1.json");
        let payload = "{\n  \"outcome\": \"completed\",\n  \"result\": \"all good\"\n}";
        fs::write(&snapshot, payload).unwrap();
        fs::write(real_agents.join("note.tmp"), "transient").unwrap();
        fs::create_dir(real_agents.join("subdir")).unwrap();
        fs::write(real_agents.join("subdir/nested.json"), "{}").unwrap();
        fs::create_dir(real_agents.join("dir.json")).unwrap();
        fs::write(real_agents.join(".json"), "{}").unwrap();
        fs::write(real_agents.join(".tmp.json"), "{}").unwrap();
        let pipe = real_agents.join("pipe.json");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        fs::write(real_session.join("chat.jsonl"), "secret").unwrap();
        fs::write(real_session.join("agents.json"), "secret").unwrap();
        fs::write(real_session.join("context-1.jsonl"), "secret").unwrap();
        std::os::unix::fs::symlink(&snapshot, real_agents.join("link.json")).unwrap();
        let outside = sess_base.path().join("outside.json");
        fs::write(&outside, "{}").unwrap();
        fs::hard_link(&outside, real_agents.join("hard.json")).unwrap();

        // Both canonical and symlinked-HOME paths succeed without a Revision header.
        for candidate in [snapshot.clone(), link_agents.join("worker-1.json")] {
            let out = read(&tools, &candidate);
            assert!(!out.is_error(), "{candidate:?}: {}", out.content());
            assert!(out.content().contains("\"all good\""), "{}", out.content());
            assert!(!out.content().contains("Revision: "), "{}", out.content());
        }

        // Pagination (offset/limit) works on extra_read_root files without a Revision header.
        let page = tools.call(
            "rp",
            "read",
            &json!({"path": snapshot, "offset": 3, "limit": 1}).to_string(),
        );
        assert!(!page.is_error(), "{}", page.content());
        assert!(
            page.content().contains("\"all good\""),
            "{}",
            page.content()
        );
        assert!(
            !page.content().contains("\"completed\""),
            "{}",
            page.content()
        );
        assert!(!page.content().contains("Revision: "), "{}", page.content());

        // Disallowed files and traversals are rejected.
        for bad in [
            real_session.join("chat.jsonl"),
            real_session.join("agents.json"),
            real_session.join("context-1.jsonl"),
            real_agents.join("../agents.json"),
            real_agents.join("note.tmp"),
            real_agents.join(".json"),
            real_agents.join(".tmp.json"),
            real_agents.join("subdir/nested.json"),
            real_agents.join("dir.json"),
            real_agents.join("pipe.json"),
            real_agents.join("link.json"),
            real_agents.join("hard.json"),
            real_agents.join("missing.json"),
            PathBuf::from("worker-1.json"),
        ] {
            let out = read(&tools, &bad);
            assert!(
                out.is_error(),
                "expected rejection for {bad:?}: {}",
                out.content()
            );
        }
        for bad_raw in [
            format!("{}/", snapshot.display()),
            format!("{}/.", snapshot.display()),
        ] {
            let out = tools.call("r", "read", &json!({"path": bad_raw}).to_string());
            assert!(out.is_error(), "expected rejection for {bad_raw:?}");
        }

        // Symlink inside the workspace pointing at agents/ stays rejected, even via a symlinked workspace alias.
        std::os::unix::fs::symlink(&real_agents, ws_dir.path().join("escape")).unwrap();
        assert!(read(&tools, &ws_dir.path().join("escape/worker-1.json")).is_error());
        let ws_link = sess_base.path().join("ws-link");
        std::os::unix::fs::symlink(ws_dir.path(), &ws_link).unwrap();
        assert!(read(&tools, &ws_link.join("escape/worker-1.json")).is_error());

        // Symlinked extra root (both as request parent on valid tools and as configured root) is rejected.
        let sym_root = real_session.join("sym-agents");
        std::os::unix::fs::symlink(&real_agents, &sym_root).unwrap();
        assert!(read(&tools, &sym_root.join("worker-1.json")).is_error());
        assert!(
            tools
                .call(
                    "r",
                    "read",
                    &json!({"path": format!("{}/./worker-1.json", sym_root.display())}).to_string(),
                )
                .is_error()
        );
        let mut sym_tools = Tools::new(ws_dir.path()).unwrap();
        sym_tools.set_extra_read_root(sym_root.clone());
        assert!(read(&sym_tools, &sym_root.join("worker-1.json")).is_error());

        // write, edit, and exec cwd stay strictly inside the workspace root.
        let write_out = tools.call(
            "w",
            "write",
            &json!({"path": snapshot, "content": "overwritten"}).to_string(),
        );
        assert!(write_out.is_error(), "{}", write_out.content());
        assert_eq!(fs::read_to_string(&snapshot).unwrap(), payload);

        let edit_out = tools.call(
            "e",
            "edit",
            &json!({
                "path": snapshot,
                "rev": "fake",
                "edits": [{"op": "replace", "range": [1, 1], "text": "x"}]
            })
            .to_string(),
        );
        assert!(edit_out.is_error(), "{}", edit_out.content());

        let exec_out = tools.call(
            "x",
            "exec",
            &json!({"cwd": real_agents, "command": "pwd"}).to_string(),
        );
        assert!(exec_out.is_error(), "{}", exec_out.content());
    }
}
