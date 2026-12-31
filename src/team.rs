//! Session-scoped mailboxes. A single lock makes delivery and going idle atomic.
//! Never hold it while calling a provider or executing a workspace tool.
use crate::{
    chat::{Action, ActionState, is_mcp_tool},
    config::{Config, Effort, RegisteredModel, SubagentDefaults},
    llm::{
        Llm, Message, Progress,
        tools::{ReadLimits, Tools},
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
};

pub const ROOT_NAME: &str = "supervisor";
pub const MAX_NAME_LEN: usize = 24;
const MAX_SUMMARY_SENDERS: usize = 3;
const DETAIL_NOTE_PREFIX: &str = "For full details, see: ";
const AGENTS_DIR: &str = "agents";
const MAX_RETAINED_AGENT_ACTIONS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub text: String,
    pub summary: String,
    pub completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MailKind {
    Message,
    Background,
    Result,
    Stopped,
    Failed,
}

const RESERVED_NAMES: &[&str] = &[ROOT_NAME, "user", "all", "main", "host", "self", "parent"];

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Status {
    Running,
    Waiting,
    Idle,
    Failed,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentView {
    pub name: String,
    pub path: String,
    pub parent: Option<usize>,
    pub status: Status,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub log: Vec<String>,
}

/// Return subagent `(slot_id, depth)` pairs in DFS preorder (`slot_id >= 1`),
/// placing direct children of `supervisor` at depth `0` and preserving sibling
/// creation order. Defensively guards against malformed or cyclic parent links.
pub fn tree_order(agents: &[AgentView]) -> Vec<(usize, usize)> {
    let len = agents.len();
    if len <= 1 {
        return Vec::new();
    }
    let mut children = vec![Vec::new(); len];
    for (id, agent) in agents.iter().enumerate().skip(1) {
        if let Some(parent) = agent.parent
            && parent < len
            && parent != id
        {
            children[parent].push(id);
        }
    }
    let mut visited = vec![false; len];
    visited[0] = true;
    let mut order = Vec::with_capacity(len - 1);
    let mut stack = Vec::new();
    for start in 0..len {
        if start == 0 {
            for &child in children[0].iter().rev() {
                stack.push((child, 0));
            }
        } else if !visited[start] {
            stack.push((start, 0));
        }
        while let Some((id, depth)) = stack.pop() {
            if std::mem::replace(&mut visited[id], true) {
                continue;
            }
            order.push((id, depth));
            for &child in children[id].iter().rev() {
                if !visited[child] {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    order
}

fn is_name_edge(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn is_name_char(b: u8) -> bool {
    is_name_edge(b) || b == b'_' || b == b'-'
}

fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
}

fn validate_agent_name(name: &str) -> Result<()> {
    if name.contains('/') {
        bail!(
            "Invalid agent name '{name}': pass only the short child name, not a full path (1-{MAX_NAME_LEN} chars, lowercase a-z, 0-9, '_', or '-')"
        );
    }
    ensure!(
        !name.is_empty() && name.len() <= MAX_NAME_LEN,
        "Invalid agent name: length must be 1-{MAX_NAME_LEN} ASCII characters (lowercase a-z, 0-9, '_', or '-')"
    );
    let bytes = name.as_bytes();
    ensure!(
        bytes.iter().all(|&b| is_name_char(b))
            && is_name_edge(bytes[0])
            && is_name_edge(*bytes.last().unwrap()),
        "Invalid agent name '{name}': use only lowercase a-z, 0-9, '_', or '-', starting and ending with a-z or 0-9"
    );
    ensure!(
        !is_reserved_name(name),
        "Invalid agent name '{name}': this name is reserved"
    );
    Ok(())
}

pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('P' | 'X' | '^' | '_') => {
                while let Some(c) = chars.next() {
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(c) if ('\x20'..='\x2f').contains(&c) => {
                while chars.peek().is_some_and(|c| ('\x20'..='\x2f').contains(c)) {
                    chars.next();
                }
                chars.next();
            }
            Some(_) | None => {}
        }
    }
    out
}

fn sanitize_mail_sender(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let without_control: String = stripped.chars().filter(|c| !c.is_control()).collect();
    let collapsed = without_control
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        "team".to_owned()
    } else {
        collapsed
    }
}

fn matches_terminal_status(state: &State, sender: &str, expected: Status) -> bool {
    if sender == "team" {
        return false;
    }
    state
        .find_by_path(sender)
        .is_none_or(|id| state.agents[id].status == expected)
}

fn is_valid_canonical_path(path: &str) -> bool {
    if path.is_empty() || path.chars().any(char::is_whitespace) {
        return false;
    }
    let mut segments = path.split('/');
    if segments.next() != Some(ROOT_NAME) {
        return false;
    }
    segments.all(|segment| validate_agent_name(segment).is_ok())
}

pub(crate) fn is_stopped_body(body: &str) -> bool {
    let (first, rest) = match body.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (body, None),
    };
    let valid_first = first == "Stopped by user"
        || first
            .strip_prefix("Stopped by ")
            .is_some_and(is_valid_canonical_path);
    if !valid_first {
        return false;
    }
    match rest {
        None => true,
        Some(tail) => {
            if tail.contains('\r') {
                return false;
            }
            let trimmed = tail.trim();
            trimmed.is_empty()
                || (trimmed.starts_with(DETAIL_NOTE_PREFIX) && !trimmed.contains('\n'))
        }
    }
}

fn classify_mail_body(state: &State, sender: &str, body: &str) -> MailKind {
    if body.starts_with("Failed · ") && matches_terminal_status(state, sender, Status::Failed) {
        MailKind::Failed
    } else if is_stopped_body(body) && matches_terminal_status(state, sender, Status::Stopped) {
        MailKind::Stopped
    } else if sender != "team" && body.starts_with("Result · ") {
        MailKind::Result
    } else {
        MailKind::Message
    }
}

fn summarize_mail(state: &State, lines: &[String], kinds: &[MailKind]) -> (String, bool) {
    let trusted_kinds = (kinds.len() == lines.len()).then_some(kinds);
    let mut entries: Vec<(String, MailKind)> = Vec::new();
    let mut index_by_sender: HashMap<String, usize> = HashMap::new();
    for (idx, line) in lines.iter().enumerate() {
        let (sender, kind) = match line
            .strip_prefix("From ")
            .and_then(|rest| rest.split_once(" · "))
        {
            Some((raw_sender, body)) => {
                let sender = sanitize_mail_sender(raw_sender);
                let kind = match trusted_kinds {
                    Some(recorded) if recorded[idx] != MailKind::Background => recorded[idx],
                    _ => classify_mail_body(state, &sender, body),
                };
                (sender, kind)
            }
            None if trusted_kinds.is_some_and(|ks| ks[idx] == MailKind::Background) => {
                ("background command".to_owned(), MailKind::Background)
            }
            None => ("team".to_owned(), MailKind::Message),
        };
        if let Some(&pos) = index_by_sender.get(&sender) {
            entries[pos].1 = entries[pos].1.max(kind);
        } else {
            index_by_sender.insert(sender.clone(), entries.len());
            entries.push((sender, kind));
        }
    }
    let completed =
        !entries.is_empty() && entries.iter().all(|(_, kind)| *kind == MailKind::Result);
    let shown = entries
        .iter()
        .take(MAX_SUMMARY_SENDERS)
        .map(|(sender, kind)| match kind {
            MailKind::Message | MailKind::Background => sender.clone(),
            MailKind::Result if completed => sender.clone(),
            MailKind::Result => format!("{sender} (completed)"),
            MailKind::Failed => format!("{sender} (failed)"),
            MailKind::Stopped => format!("{sender} (stopped)"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let summary = if entries.len() > MAX_SUMMARY_SENDERS {
        format!("{shown} +{}", entries.len() - MAX_SUMMARY_SENDERS)
    } else {
        shown
    };
    (summary, completed)
}

fn normalize_agent_name(raw: &str, used: &HashSet<String>) -> String {
    let stripped = strip_ansi(raw);
    let mut cleaned = String::new();
    let mut last_underscore = false;
    for ch in stripped.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii() && is_name_char(lower as u8) {
            cleaned.push(lower);
            last_underscore = false;
        } else if !last_underscore {
            cleaned.push('_');
            last_underscore = true;
        }
    }
    let trimmed = cleaned.trim_matches(['_', '-']);
    let truncated = &trimmed[..trimmed.len().min(MAX_NAME_LEN)];
    let base = truncated.trim_end_matches(['_', '-']);
    let base = if base.is_empty() || is_reserved_name(base) {
        "agent"
    } else {
        base
    };
    if !used.contains(base) {
        return base.to_owned();
    }
    let mut suffix = 2usize;
    loop {
        let tag = format!("-{suffix}");
        let limit = MAX_NAME_LEN.saturating_sub(tag.len());
        let stem = base[..base.len().min(limit)].trim_end_matches(['_', '-']);
        let stem = if stem.is_empty() { "a" } else { stem };
        let candidate = format!("{stem}{tag}");
        if !used.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

#[derive(serde::Serialize)]
struct AgentDetailSnapshot {
    path: String,
    name: String,
    parent: Option<String>,
    status: Status,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    log: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_detail: Option<PathBuf>,
}

fn write_detail_snapshot(
    dir: &crate::storage::SessionDir,
    snapshot: &AgentDetailSnapshot,
    agent_name: &str,
) -> Option<PathBuf> {
    let session_root = dir.writable_path().ok()?;
    let agents_dir = session_root.join(AGENTS_DIR);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&agents_dir).ok()?;
    if !agents_dir
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        return None;
    }
    let file_path = agents_dir.join(format!("{agent_name}-{}.json", uuid::Uuid::new_v4()));
    crate::storage::atomic_write(&file_path, |out| {
        serde_json::to_writer_pretty(out, snapshot)?;
        Ok(())
    })
    .ok()?;
    Some(std::fs::canonicalize(&file_path).unwrap_or(file_path))
}

/// Duplicate persisted team state (snapshots, agent logs, agents.json, and
/// subagent context journals) into `dst_dir` so a Latest fork runs independently
/// of `src_dir`.
pub(crate) fn copy_team_state(src_dir: &std::path::Path, dst_dir: &std::path::Path) -> Result<()> {
    use std::io::Write;
    let src_agents_dir = src_dir.join(AGENTS_DIR);
    if src_agents_dir
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        let dst_agents_dir = dst_dir.join(AGENTS_DIR);
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dst_agents_dir)?;
        for entry in std::fs::read_dir(&src_agents_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let data = crate::storage::read_regular(&entry.path())?;
            crate::storage::atomic_write(&dst_agents_dir.join(entry.file_name()), |out| {
                Ok(out.write_all(&data)?)
            })?;
        }
    }
    let agents_path = src_dir.join("agents.json");
    if !agents_path.try_exists()? {
        return Ok(());
    }
    let mut agents: Vec<Agent> =
        serde_json::from_reader(crate::storage::open_regular(&agents_path)?)?;
    ensure!(
        !agents.is_empty() && agents[0].parent.is_none(),
        "Invalid session team"
    );
    for (id, agent) in agents.iter().enumerate().skip(1) {
        ensure!(
            agent.parent.is_some_and(|parent| parent < id),
            "Invalid agent parent"
        );
    }
    // Older teams kept log lines inside the snapshot. Agent serialization skips
    // those lines, so move them to the new journal before writing the snapshot.
    let mut dst_data = Vec::new();
    for (id, agent) in agents.iter().enumerate() {
        if !agent.log.is_empty() {
            dst_data.extend(crate::storage::record::encode(dst_dir, &(id, &agent.log))?);
            dst_data.push(b'\n');
        }
    }
    if let Some(bytes) = agents[0].log_bytes
        && bytes > 0
    {
        let src_log = src_dir.join("agent-log.jsonl");
        let mut journal = crate::storage::recovery::Journal::open(&src_log, bytes)?;
        let mut end = 0;
        while let Some(line) = journal.next_committed(&mut end)? {
            let (id, entries): (usize, Vec<String>) =
                crate::storage::record::decode(src_dir, line.as_bytes())?;
            ensure!(id < agents.len(), "Unknown agent in log");
            dst_data.extend(crate::storage::record::encode(dst_dir, &(id, entries))?);
            dst_data.push(b'\n');
        }
    }
    if !dst_data.is_empty() || agents[0].log_bytes.is_some() {
        crate::storage::durable_write(&dst_dir.join("agent-log.jsonl"), |out| {
            Ok(out.write_all(&dst_data)?)
        })?;
        agents[0].log_bytes = Some(dst_data.len() as u64);
    }
    let canon_src = std::fs::canonicalize(src_dir).ok();
    for agent in &mut agents {
        if let Some((_, detail_path)) = &mut agent.detail {
            let rel = detail_path
                .strip_prefix(src_dir)
                .ok()
                .or_else(|| {
                    canon_src
                        .as_deref()
                        .and_then(|canon| detail_path.strip_prefix(canon).ok())
                })
                .map(std::path::Path::to_path_buf);
            if let Some(rel) = rel {
                *detail_path = dst_dir.join(rel);
            }
        }
    }
    let encoded = serde_json::to_vec(&agents)?;
    crate::storage::durable_write(&dst_dir.join("agents.json"), |out| {
        Ok(out.write_all(&encoded)?)
    })?;
    for id in 1..agents.len() {
        crate::llm::context::copy_journal(src_dir, dst_dir, &format!("context-{id}.jsonl"), None)?;
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Agent {
    name: String,
    parent: Option<usize>,
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<Effort>,
    #[serde(default, skip_serializing)]
    log: Vec<String>,
    #[serde(skip)]
    actions: BTreeMap<usize, Action>,
    #[serde(skip)]
    saved_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<(usize, PathBuf)>,
    // Only the supervisor stores the commit offset for the shared log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_bytes: Option<u64>,
    inbox: Vec<String>,
    #[serde(skip)]
    inbox_kinds: Vec<MailKind>,
    // Propagate a command-triggered turn's report up through idle invokers.
    #[serde(skip)]
    background_turn: bool,
    draft: String,
    #[serde(skip)]
    cancel: Arc<std::sync::atomic::AtomicBool>,
    #[serde(skip)]
    steers: Arc<std::sync::Mutex<crate::llm::tools::SteerQueue>>,
}

impl Agent {
    fn new(name: String, parent: Option<usize>) -> Self {
        Self {
            name,
            parent,
            status: Status::Running,
            model: None,
            effort: None,
            log: vec![],
            actions: BTreeMap::new(),
            saved_lines: 0,
            detail: None,
            log_bytes: None,
            inbox: vec![],
            inbox_kinds: vec![],
            background_turn: false,
            draft: String::new(),
            cancel: Default::default(),
            steers: Default::default(),
        }
    }
    fn running_action(&mut self) -> Option<&mut Action> {
        let action = self.actions.last_entry()?.into_mut();
        (action.state == ActionState::Running).then_some(action)
    }
    fn interrupt_action(&mut self, reason: &str) {
        if let Some(action) = self.running_action() {
            action.finish(Some(reason), None, None);
        }
    }
    fn receive_with_kind(&mut self, line: String, kind: MailKind) {
        self.log.push(line.clone());
        self.inbox.push(line);
        self.inbox_kinds.push(kind);
        if self.status == Status::Idle {
            self.status = Status::Running;
        }
    }
}

struct State {
    directory: Option<crate::storage::SessionDir>,
    guide: Option<String>,
    memory_snapshot: Option<String>,
    save: bool,
    saved_state: Vec<u8>,
    agents: Vec<Agent>,
    client: Llm,
    config: Option<Arc<Config>>,
    active_model: Option<String>,
    config_gen: u64,
    clients: HashMap<String, Llm>,
    closed: bool,
    dirty: bool,
}

impl State {
    fn path_of(&self, mut id: usize) -> String {
        if id == 0 {
            return ROOT_NAME.to_owned();
        }
        let mut parts = Vec::new();
        let mut steps = 0;
        while id > 0 && id < self.agents.len() && steps < self.agents.len() {
            parts.push(self.agents[id].name.as_str());
            steps += 1;
            match self.agents[id].parent {
                Some(parent) => id = parent,
                None => break,
            }
        }
        parts.push(ROOT_NAME);
        parts.reverse();
        parts.join("/")
    }

    fn effective_override(&self, mut id: usize) -> (Option<String>, Option<Effort>) {
        let mut model = None;
        let mut effort = None;
        let mut steps = 0;
        while id < self.agents.len() && steps < self.agents.len() {
            let agent = &self.agents[id];
            if effort.is_none() {
                effort = agent.effort;
            }
            if let Some(m) = &agent.model {
                model = Some(m.clone());
                break;
            }
            steps += 1;
            match agent.parent {
                Some(parent) if parent != id => id = parent,
                _ => break,
            }
        }
        (model, effort)
    }

    fn effective_model(&self, id: usize) -> Option<String> {
        self.effective_override(id)
            .0
            .or_else(|| self.active_model.clone())
    }

    fn effective_effort(&self, id: usize) -> Option<String> {
        let (override_model, override_effort) = self.effective_override(id);
        if let Some(level) = override_effort {
            return Some(level.as_str().to_owned());
        }
        if let Some(canonical) = override_model {
            return self
                .config
                .as_ref()
                .and_then(|c| c.model_effort(&canonical));
        }
        self.client.effort.clone()
    }

    /// Read tool budgets from the loaded configuration. A session that has no
    /// configuration yet keeps the crate defaults instead of panicking.
    fn read_limits(&self) -> ReadLimits {
        self.config
            .as_deref()
            .map(ReadLimits::from)
            .unwrap_or_default()
    }

    fn has_sibling(&self, parent: usize, name: &str) -> bool {
        self.agents
            .iter()
            .skip(1)
            .any(|agent| agent.parent == Some(parent) && agent.name == name)
    }

    fn find_by_path(&self, target: &str) -> Option<usize> {
        if target == ROOT_NAME {
            return Some(0);
        }
        let rest = target.strip_prefix(ROOT_NAME)?.strip_prefix('/')?;
        let mut current = 0;
        for segment in rest.split('/') {
            if segment.is_empty() {
                return None;
            }
            current = self
                .agents
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(id, agent)| {
                    (agent.parent == Some(current) && agent.name == segment).then_some(id)
                })?;
        }
        Some(current)
    }

    fn write_detail(
        &mut self,
        id: usize,
        outcome: &'static str,
        result: Option<String>,
        error: Option<String>,
        reason: Option<String>,
    ) -> Option<PathBuf> {
        let dir = self.directory.as_ref()?;
        let agent = self.agents.get(id)?;
        let previous = agent
            .detail
            .as_ref()
            .filter(|(len, path)| *len <= agent.log.len() && path.is_file());
        let snapshot = AgentDetailSnapshot {
            path: self.path_of(id),
            name: agent.name.clone(),
            parent: agent.parent.map(|p| self.path_of(p)),
            status: agent.status,
            outcome,
            model: self.effective_model(id),
            effort: self.effective_effort(id),
            result,
            error,
            reason,
            log: agent.log[previous.map_or(0, |(len, _)| *len)..].to_vec(),
            previous_detail: previous.map(|(_, path)| path.clone()),
        };
        let path = write_detail_snapshot(dir, &snapshot, &agent.name)?;
        self.agents[id].detail = Some((agent.log.len(), path.clone()));
        Some(path)
    }
}

struct Shared {
    background: crate::commands::Registry,
    results: crate::llm::results::ResultStore,
    state: Mutex<State>,
    changed: Condvar,
    revision: std::sync::atomic::AtomicU64,
    dirty_save: std::sync::atomic::AtomicBool,
    dirty_ui: std::sync::atomic::AtomicBool,
    has_root_mail: std::sync::atomic::AtomicBool,
    memory_enabled: Arc<std::sync::atomic::AtomicBool>,
    root: PathBuf,
}

impl Shared {
    fn sync_flags(&self, s: &State) {
        use std::sync::atomic::Ordering;
        self.dirty_save.store(s.save, Ordering::Release);
        self.dirty_ui.store(s.dirty, Ordering::Release);
        self.has_root_mail.store(
            !s.closed && !s.agents[0].inbox_kinds.is_empty(),
            Ordering::Release,
        );
    }
}

#[derive(Clone)]
pub struct Team(Arc<Shared>);

#[derive(Clone)]
pub struct Member {
    team: Team,
    id: usize,
}

impl Team {
    pub fn new(client: Llm, root: PathBuf) -> Self {
        Self(Arc::new(Shared {
            background: Default::default(),
            results: Default::default(),
            root,
            changed: Condvar::new(),
            revision: Default::default(),
            dirty_save: std::sync::atomic::AtomicBool::new(false),
            dirty_ui: std::sync::atomic::AtomicBool::new(true),
            has_root_mail: std::sync::atomic::AtomicBool::new(false),
            memory_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            state: Mutex::new(State {
                directory: None,
                guide: None,
                memory_snapshot: None,
                save: false,
                saved_state: Vec::new(),
                agents: vec![Agent::new(ROOT_NAME.into(), None)],
                client,
                config: None,
                active_model: None,
                config_gen: 0,
                clients: HashMap::new(),
                closed: false,
                dirty: true,
            }),
        }))
    }
    pub fn attach(&self, directory: &crate::storage::SessionDir, tools: &mut Tools) -> Result<()> {
        // Every agent of this session spills large tool results to the same
        // store, so children inherit the handle namespace and the cap.
        self.0.results.attach(directory)?;
        tools.results = self.0.results.clone();
        if tools.memory.is_none() {
            tools.attach_memory(directory.memory())?;
        }
        tools.memory_enabled = self.0.memory_enabled.clone();
        let path = directory.path().join("agents.json");
        let mut s = self.0.state.lock().unwrap();
        let snapshot = directory.path().join("workspace-guide.json");
        s.guide = if snapshot.try_exists()? {
            Some(serde_json::from_reader(std::fs::File::open(snapshot)?)?)
        } else if path.try_exists()?
            || directory.path().join("context-0.jsonl").try_exists()?
            || directory.path().join("chat.jsonl").try_exists()?
        {
            // Pre-snapshot sessions never had a guide in their prefix.
            Some(String::new())
        } else {
            None
        };
        let memory_file = directory.path().join("project-memory.json");
        s.memory_snapshot = if memory_file.try_exists()? {
            Some(serde_json::from_reader(std::fs::File::open(memory_file)?)?)
        } else if path.try_exists()?
            || directory.path().join("context-0.jsonl").try_exists()?
            || directory.path().join("chat.jsonl").try_exists()?
        {
            // Pre-snapshot sessions never had project memory in their prefix.
            Some(String::new())
        } else {
            None
        };
        s.directory = Some(directory.clone());
        if path.try_exists()? {
            ensure!(
                path.symlink_metadata().is_ok_and(|meta| meta.is_file()),
                "Invalid session team file"
            );
            let raw = std::fs::read(&path)?;
            let mut agents: Vec<Agent> = serde_json::from_slice(&raw)?;
            ensure!(
                !agents.is_empty() && agents[0].parent.is_none(),
                "Invalid session team"
            );
            let mut repaired = None;
            if let Some(bytes) = agents[0].log_bytes {
                let mut valid_end = 0;
                if bytes > 0 {
                    let log_path = directory.path().join("agent-log.jsonl");
                    let mut journal = crate::storage::recovery::Journal::open(&log_path, bytes)?;
                    while let Some(line) = journal.next_committed(&mut valid_end)? {
                        let (id, entries): (usize, Vec<String>) =
                            crate::storage::record::decode(directory.path(), line.as_bytes())?;
                        let agent = agents.get_mut(id).context("Unknown agent in log")?;
                        agent.log.extend(entries);
                        agent.saved_lines = agent.log.len();
                    }
                }
                if valid_end != bytes {
                    agents[0].log_bytes = Some(valid_end);
                    repaired = Some(format!(
                        "agent log ends at byte {valid_end} before committed byte {bytes}"
                    ));
                }
                s.saved_state = serde_json::to_vec(&agents)?;
            }
            agents[0].name = ROOT_NAME.into();
            agents[0].model = None;
            agents[0].effort = None;
            let mut siblings_by_parent: HashMap<usize, HashSet<String>> = HashMap::new();
            for (id, agent) in agents.iter_mut().enumerate().skip(1) {
                let parent = agent
                    .parent
                    .filter(|&p| p < id)
                    .context("Invalid agent parent")?;
                let used = siblings_by_parent.entry(parent).or_default();
                let normalized = normalize_agent_name(&agent.name, used);
                used.insert(normalized.clone());
                agent.name = normalized;
                if matches!(agent.status, Status::Running | Status::Waiting) {
                    if !agent.draft.is_empty() {
                        agent.log.push(std::mem::take(&mut agent.draft));
                    }
                    agent.log.push("Interrupted".into());
                    agent.status = Status::Idle;
                }
            }
            if let Some(reason) = repaired {
                let original: serde_json::Value = serde_json::from_slice(&raw)?;
                let mut updated = original.clone();
                updated[0]["log_bytes"] =
                    serde_json::json!(agents[0].log_bytes.unwrap_or_default());
                crate::storage::recovery::repair_snapshot(
                    &path,
                    &crate::storage::recovery::backup_path(directory.path(), "agents.json"),
                    &original,
                    &updated,
                    &reason,
                )?;
            }
            s.agents = agents;
        }
        let restore = |id: usize, tools: &mut Tools| -> Result<()> {
            let revision = tools
                .context
                .get_mut()
                .attach(&directory.path().join(format!("context-{id}.jsonl")))?;
            self.0.revision.fetch_max(
                revision.saturating_add(1),
                std::sync::atomic::Ordering::SeqCst,
            );
            Ok(())
        };
        restore(0, tools)?;
        for id in 1..s.agents.len() {
            if !matches!(s.agents[id].status, Status::Idle | Status::Failed) {
                continue;
            }
            let mut tools = Tools::new(&self.0.root)?;
            tools.set_read_limits(s.read_limits())?;
            tools.attach_memory(directory.memory())?;
            tools.memory_enabled = self.0.memory_enabled.clone();
            tools.results = self.0.results.clone();
            restore(id, &mut tools)?;
            s.agents[id].cancel = tools.cancel.clone();
            let member = Member {
                team: self.clone(),
                id,
            };
            thread::Builder::new()
                .name(format!("agent-{id}"))
                .spawn(move || member.run(tools))?;
        }
        Ok(())
    }

    pub fn save(&self, force: bool) -> Result<()> {
        if !force && !self.0.dirty_save.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let mut s = self.0.state.lock().unwrap();
        if (s.save || force)
            && let Some(dir) = &s.directory
        {
            let root = dir.writable_path()?.to_owned();
            let mut data = Vec::new();
            for (id, agent) in s.agents.iter().enumerate() {
                let entries = agent
                    .log
                    .get(agent.saved_lines..)
                    .context("Agent log shrank")?;
                if !entries.is_empty() {
                    data.extend(crate::storage::record::encode(&root, &(id, entries))?);
                    data.push(b'\n');
                }
            }
            let previous = s.agents[0].log_bytes;
            let end = crate::storage::append_journal(
                &root.join("agent-log.jsonl"),
                previous.unwrap_or_default(),
                &data,
            )?;
            s.agents[0].log_bytes = Some(end);
            let state = serde_json::to_vec(&s.agents);
            s.agents[0].log_bytes = previous;
            let state = state?;
            let renamed = state != s.saved_state;
            if renamed {
                use std::io::Write;
                crate::storage::synced_write(&root.join("agents.json"), |out| {
                    Ok(out.write_all(&state)?)
                })?;
                s.saved_state = state;
            }
            // Publish state before the directory sync so a failed sync never
            // makes a retry rewrite bytes that were already renamed into place.
            s.agents[0].log_bytes = Some(end);
            for agent in &mut s.agents {
                agent.saved_lines = agent.log.len();
            }
            s.save = false;
            self.0.sync_flags(&s);
            if renamed {
                crate::storage::sync_dir(&root)?;
            }
        }
        Ok(())
    }
    pub fn root(&self) -> Member {
        Member {
            team: self.clone(),
            id: 0,
        }
    }
    // Only exercised by unit tests since Session::apply switched to configure_runtime.
    #[cfg(test)]
    pub fn configure(&self, client: Llm) {
        let mut s = self.0.state.lock().unwrap();
        s.client = client;
        s.config_gen = s.config_gen.wrapping_add(1);
        s.clients.clear();
    }
    pub fn configure_runtime(&self, config: Arc<Config>, active_model: String, client: Llm) {
        let mut s = self.0.state.lock().unwrap();
        let pinned_effort_changed = s.agents.iter().any(|agent| {
            agent.effort.is_none()
                && agent.model.as_deref().is_some_and(|canonical| {
                    let old = s.config.as_ref().and_then(|c| c.model_effort(canonical));
                    old != config.model_effort(canonical)
                })
        });
        if s.active_model.as_deref() != Some(active_model.as_str())
            || s.client.effort != client.effort
            || pinned_effort_changed
        {
            // Flag the UI refresh loop (running_count_if_changed) without
            // touching Shared.revision, which tracks workspace observations.
            s.dirty = true;
        }
        s.config = Some(config);
        s.active_model = Some(active_model);
        s.client = client;
        s.config_gen = s.config_gen.wrapping_add(1);
        s.clients.clear();
        self.0.sync_flags(&s);
        self.0.changed.notify_all();
    }

    /// Resolved subagent defaults (canonical model and effort) from `/config`.
    /// Empty when the setting is unset or the configured model is no longer
    /// registered and enabled, in which case spawns inherit their invoker's
    /// configuration.
    pub(crate) fn subagent_defaults(&self) -> SubagentDefaults {
        let s = self.0.state.lock().unwrap();
        s.config
            .as_ref()
            .map(|config| config.subagent_defaults())
            .unwrap_or_default()
    }
    pub(crate) fn background(&self) -> &crate::commands::Registry {
        &self.0.background
    }

    pub(crate) fn results(&self) -> &crate::llm::results::ResultStore {
        &self.0.results
    }

    // Use the same mailbox transition as team messages: delivery racing with a
    // final reply either keeps the worker running or wakes it from idle.
    pub(crate) fn background_completed(&self, owner: &str, text: String) {
        let mut s = self.0.state.lock().unwrap();
        let Some(id) = s.find_by_path(owner) else {
            return;
        };
        if s.closed || matches!(s.agents[id].status, Status::Stopped | Status::Failed) {
            return;
        }
        s.agents[id].receive_with_kind(text, MailKind::Background);
        s.save = true;
        s.dirty = true;
        self.0.sync_flags(&s);
        self.0.changed.notify_all();
    }

    pub(crate) fn pending_mail(&self) -> bool {
        self.0
            .has_root_mail
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_memory_enabled(&self, enabled: bool) {
        self.0
            .memory_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    pub fn memory_enabled(&self) -> bool {
        self.0
            .memory_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn bind_root(&self, tools: &mut Tools) {
        tools.memory_enabled = self.0.memory_enabled.clone();
        let mut state = self.0.state.lock().unwrap();
        state.agents[0].cancel = tools.cancel.clone();
        state.agents[0].steers = tools.steers.clone();
    }
    pub fn wake(&self) {
        let _guard = self.0.state.lock().unwrap();
        self.0.changed.notify_all();
    }
    pub fn close(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.closed = true;
        for agent in &mut state.agents {
            agent
                .cancel
                .store(true, std::sync::atomic::Ordering::Release);
            agent.interrupt_action("Interrupted");
        }
        self.0.sync_flags(&state);
        self.0.changed.notify_all();
    }
    pub fn running_count_if_changed(&self) -> Option<usize> {
        if !self.0.dirty_ui.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let mut state = self.0.state.lock().unwrap();
        if !std::mem::take(&mut state.dirty) {
            self.0.sync_flags(&state);
            return None;
        }
        self.0.sync_flags(&state);
        // Slot 0 is the root supervisor conversation.
        Some(
            state
                .agents
                .iter()
                .skip(1)
                .filter(|a| a.status == Status::Running)
                .count(),
        )
    }
    pub fn count(&self) -> usize {
        self.0.state.lock().unwrap().agents.len() - 1
    }
    pub fn snapshot(&self, selected: usize) -> Vec<AgentView> {
        let s = self.0.state.lock().unwrap();
        s.agents
            .iter()
            .enumerate()
            .map(|(id, a)| AgentView {
                name: a.name.clone(),
                path: s.path_of(id),
                parent: a.parent,
                status: a.status,
                model: s.effective_model(id),
                effort: s.effective_effort(id),
                log: if id == selected {
                    let mut lines = a.log.clone();
                    if !a.draft.is_empty() {
                        lines.push(a.draft.clone());
                    }
                    lines
                } else if selected != usize::MAX && id != 0 {
                    let latest = if a.draft.is_empty() {
                        a.log.last()
                    } else {
                        Some(&a.draft)
                    };
                    latest
                        .into_iter()
                        .map(|line| line.chars().take(80).collect())
                        .collect()
                } else {
                    vec![]
                },
            })
            .collect()
    }
    /// Session-local tool details keyed by zero-based row in the selected agent's full log.
    pub fn agent_actions(&self, id: usize) -> BTreeMap<usize, Action> {
        let s = self.0.state.lock().unwrap();
        s.agents
            .get(id)
            .map_or_else(BTreeMap::new, |agent| agent.actions.clone())
    }
    fn prepare_client(
        &self,
        parent: usize,
        name: &str,
        requested_model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<(std::sync::MutexGuard<'_, State>, Option<String>)> {
        loop {
            let (config, active_model, inherited_model, generation) = {
                let s = self.0.state.lock().unwrap();
                ensure!(!s.closed, "Session closed");
                let parent_agent = s.agents.get(parent).context("Unknown parent agent")?;
                ensure!(parent_agent.status != Status::Stopped, "Agent stopped");
                ensure!(
                    !s.has_sibling(parent, name),
                    "An agent named '{name}' already exists under {}. Choose a different name.",
                    s.path_of(parent)
                );
                let config = s.config.clone().with_context(|| {
                    match (requested_model.is_some(), effort.is_some()) {
                        (true, true) => {
                            "No model configuration is available; omit 'model' and 'effort' to inherit the active configuration."
                        }
                        (false, true) => {
                            "No model configuration is available; omit 'effort' to inherit the active effort."
                        }
                        (true, false) => {
                            "No model configuration is available; omit 'model' to inherit the active model."
                        }
                        (false, false) => unreachable!(),
                    }
                })?;
                let inherited_model = if requested_model.is_none() {
                    Some(s.effective_model(parent).context(
                        "No model configuration is available; omit 'effort' to inherit the active effort.",
                    )?)
                } else {
                    None
                };
                (
                    config,
                    s.active_model.clone(),
                    inherited_model,
                    s.config_gen,
                )
            };
            let (explicit_model, resolved) = match requested_model {
                Some(requested) => {
                    let resolved = config.resolve_model(requested)?;
                    (Some(resolved.canonical.clone()), resolved)
                }
                None => {
                    let inherited = inherited_model.unwrap();
                    let resolved = config.resolve_model(&inherited)?;
                    (None, resolved)
                }
            };
            if let Some(level) = effort {
                config.validate_effort(&resolved.provider_key, &resolved.model_id, level)?;
            }
            if active_model.as_deref() == Some(resolved.canonical.as_str()) {
                let s = self.0.state.lock().unwrap();
                if s.config_gen == generation {
                    return Ok((s, explicit_model));
                }
                continue;
            }
            {
                let s = self.0.state.lock().unwrap();
                if s.config_gen != generation {
                    continue;
                }
                if s.clients.contains_key(&resolved.canonical) {
                    return Ok((s, explicit_model));
                }
            }
            let built = crate::session::build_client_for(
                &config,
                &resolved.provider_key,
                &resolved.model_id,
            )?;
            let mut s = self.0.state.lock().unwrap();
            if s.config_gen == generation {
                s.clients.entry(resolved.canonical).or_insert(built);
                return Ok((s, explicit_model));
            }
        }
    }
    pub fn spawn(
        &self,
        parent: usize,
        name: &str,
        task: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<usize> {
        ensure!(!task.trim().is_empty(), "Provide a task for the agent");
        validate_agent_name(name)?;
        let requested_model = match model {
            Some(raw) => {
                let trimmed = raw.trim();
                ensure!(
                    !trimmed.is_empty(),
                    "Model cannot be empty; omit model to use the default subagent model"
                );
                Some(trimmed)
            }
            None => None,
        };
        let parsed_effort = effort.map(Config::parse_effort).transpose()?;
        // Configured subagent defaults apply when the caller omits `model` (and
        // `effort`); an unset or now-unavailable value keeps inheriting.
        let defaults = if requested_model.is_none() {
            self.subagent_defaults()
        } else {
            SubagentDefaults::default()
        };
        let configured_model = defaults.model;
        let effective_model = requested_model.or(configured_model.as_deref());
        let effective_effort = parsed_effort.or(defaults.effort);
        let (mut s, explicit_model) = if effective_model.is_some() || effective_effort.is_some() {
            self.prepare_client(parent, name, effective_model, effective_effort)?
        } else {
            (self.0.state.lock().unwrap(), None)
        };
        ensure!(!s.closed, "Session closed");
        let parent_agent = s.agents.get(parent).context("Unknown parent agent")?;
        ensure!(parent_agent.status != Status::Stopped, "Agent stopped");
        ensure!(
            !s.has_sibling(parent, name),
            "An agent named '{name}' already exists under {}. Choose a different name.",
            s.path_of(parent)
        );
        let id = s.agents.len();
        let mut tools = Tools::new(&self.0.root)?;
        tools.set_read_limits(s.read_limits())?;
        tools.results = self.0.results.clone();
        if let Some(dir) = &s.directory {
            tools.attach_memory(dir.memory())?;
            tools.memory_enabled = self.0.memory_enabled.clone();
            tools
                .context
                .get_mut()
                .attach(&dir.writable_path()?.join(format!("context-{id}.jsonl")))?;
        }
        let mut agent = Agent::new(name.to_owned(), Some(parent));
        agent.model = explicit_model;
        agent.effort = effective_effort;
        agent.cancel = tools.cancel.clone();
        agent.receive_with_kind(format!("Task · {task}"), MailKind::Message);
        s.agents.push(agent);
        let member = Member {
            team: self.clone(),
            id,
        };
        if let Err(e) = thread::Builder::new()
            .name(format!("agent-{id}"))
            .spawn(move || member.run(tools))
        {
            s.agents.pop();
            return Err(e.into());
        }
        let child_path = s.path_of(id);
        s.agents[parent]
            .log
            .push(format!("Assigned {child_path} · {task}"));
        s.save = true;
        s.dirty = true;
        self.0.sync_flags(&s);
        Ok(id)
    }
    pub fn send(&self, from: Option<usize>, to: usize, text: &str) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Message is empty");
        ensure!(from != Some(to), "Cannot send a message to yourself");
        let mut s = self.0.state.lock().unwrap();
        ensure!(!s.closed, "Session closed");
        if let Some(id) = from {
            let sender_agent = s.agents.get(id).context("Unknown sender agent")?;
            ensure!(sender_agent.status != Status::Stopped, "Agent stopped");
        }
        let target = s.agents.get(to).context("Unknown agent")?;
        let status = target.status;
        // Only the direct invoker can resume a failed child; a stopped agent
        // stays terminal for every caller.
        let resumable =
            status == Status::Failed && from.is_some_and(|id| target.parent == Some(id));
        ensure!(
            status != Status::Stopped && (status != Status::Failed || resumable),
            "Agent is unavailable"
        );
        let sender = from.map_or_else(|| "User".to_owned(), |id| s.path_of(id));
        let to_path = s.path_of(to);
        if status == Status::Failed {
            let target = &mut s.agents[to];
            target.status = Status::Running;
            target
                .cancel
                .store(false, std::sync::atomic::Ordering::Release);
        }
        s.agents[to].receive_with_kind(format!("From {sender} · {text}"), MailKind::Message);
        if let Some(id) = from {
            s.agents[id].log.push(format!("To {to_path} · {text}"));
        }
        s.save = true;
        s.dirty = true;
        self.0.sync_flags(&s);
        self.0.changed.notify_all();
        Ok(())
    }
    pub fn stop(&self, id: usize) {
        if id == 0 {
            return;
        }
        self.finish(id, Status::Stopped, "Stopped by user".into());
    }
    pub fn stop_subtree(&self, caller: usize, target_path: &str) -> Result<String> {
        let trimmed = target_path.trim();
        ensure!(
            !trimmed.is_empty(),
            "Target path 'to' cannot be empty. Use the full canonical path (e.g. '{ROOT_NAME}/tool_researcher') and call list_agents to inspect active paths."
        );
        let mut s = self.0.state.lock().unwrap();
        ensure!(!s.closed, "Session closed");
        let caller_agent = s.agents.get(caller).context("Unknown caller agent")?;
        ensure!(caller_agent.status != Status::Stopped, "Agent stopped");
        let target = s.find_by_path(trimmed).with_context(|| {
            format!(
                "Unknown agent '{trimmed}'. Use the full canonical path (e.g. '{ROOT_NAME}/tool_researcher') and call list_agents to inspect active paths."
            )
        })?;
        ensure!(target != 0, "Cannot stop supervisor.");
        ensure!(
            target != caller,
            "Cannot stop yourself; only your invoker can stop you."
        );
        ensure!(
            s.agents[target].parent == Some(caller),
            "Cannot stop '{trimmed}': you can only stop subagents you directly invoked (your direct children)."
        );

        let len = s.agents.len();
        let mut children = vec![Vec::new(); len];
        for (id, agent) in s.agents.iter().enumerate().skip(1) {
            if let Some(parent) = agent.parent
                && parent < len
                && parent != id
            {
                children[parent].push(id);
            }
        }
        let mut visited = vec![false; len];
        let mut subtree = Vec::new();
        let mut stack = vec![target];
        while let Some(id) = stack.pop() {
            if std::mem::replace(&mut visited[id], true) {
                continue;
            }
            subtree.push(id);
            for &child in children[id].iter().rev() {
                if !visited[child] {
                    stack.push(child);
                }
            }
        }

        let target_initial_status = s.agents[target].status;
        let target_canon = s.path_of(target);
        let caller_path = s.path_of(caller);
        let reason = format!("Stopped by {caller_path}");
        let mut stopped: Vec<(usize, String, Option<PathBuf>)> = Vec::new();
        for node_id in subtree {
            if matches!(s.agents[node_id].status, Status::Stopped | Status::Failed) {
                continue;
            }
            let node_path = s.path_of(node_id);
            {
                let node = &mut s.agents[node_id];
                node.cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                node.draft.clear();
                node.interrupt_action(&reason);
                node.log.push(reason.clone());
                node.status = Status::Stopped;
            }
            let detail_path = s.write_detail(node_id, "stopped", None, None, Some(reason.clone()));
            stopped.push((node_id, node_path, detail_path));
        }

        if stopped.is_empty() {
            match target_initial_status {
                Status::Stopped => bail!("Agent '{target_canon}' is already stopped."),
                Status::Failed => bail!("Agent '{target_canon}' has already failed."),
                _ => bail!("Agent '{target_canon}' has no active agents to stop."),
            }
        }

        let target_stopped = stopped[0].0 == target;
        let desc_slice = if target_stopped {
            &stopped[1..]
        } else {
            &stopped[..]
        };
        let desc_count = desc_slice.len();
        let plural = if desc_count == 1 {
            "descendant"
        } else {
            "descendants"
        };
        let log_line = if target_stopped && desc_count == 0 {
            format!("Stopped {target_canon}")
        } else if target_stopped {
            format!("Stopped {target_canon} (+{desc_count} {plural})")
        } else {
            format!("Stopped {desc_count} {plural} of {target_canon}")
        };
        s.agents[caller].log.push(log_line);
        s.save = true;
        s.dirty = true;
        self.0.sync_flags(&s);
        self.0.changed.notify_all();

        drop(s);
        for (_, path, _) in &stopped {
            self.background().stop_owner(path);
        }

        let desc_paths: Vec<&str> = desc_slice
            .iter()
            .map(|(_, path, _)| path.as_str())
            .collect();
        let mut output = if target_stopped && desc_count == 0 {
            format!("Stopped {target_canon}.")
        } else if target_stopped {
            format!(
                "Stopped {target_canon} and {desc_count} {plural}: {}.",
                desc_paths.join(", ")
            )
        } else {
            let was = if target_initial_status == Status::Stopped {
                "stopped"
            } else {
                "failed"
            };
            format!(
                "Agent {target_canon} was already {was}; stopped {desc_count} {plural}: {}.",
                desc_paths.join(", ")
            )
        };
        let details: Vec<(&str, &PathBuf)> = stopped
            .iter()
            .filter_map(|(_, path, detail)| detail.as_ref().map(|d| (path.as_str(), d)))
            .collect();
        match details.as_slice() {
            [] => {}
            [(_, path)] => output.push_str(&format!("\n{DETAIL_NOTE_PREFIX}{}", path.display())),
            many => {
                output.push_str(&format!("\n{}", DETAIL_NOTE_PREFIX.trim_end()));
                for (node_path, path) in many {
                    output.push_str(&format!("\n- {node_path}: {}", path.display()));
                }
            }
        }
        Ok(output)
    }
    fn finish(&self, id: usize, status: Status, line: String) {
        let mut s = self.0.state.lock().unwrap();
        if s.closed
            || id >= s.agents.len()
            || matches!(s.agents[id].status, Status::Stopped | Status::Failed)
        {
            return;
        }
        let child_path = s.path_of(id);
        let parent = s.agents[id].parent;
        {
            let a = &mut s.agents[id];
            if status == Status::Stopped {
                a.cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            a.draft.clear();
            a.interrupt_action(if matches!(status, Status::Stopped | Status::Failed) {
                &line
            } else {
                "Interrupted"
            });
            a.log.push(line.clone());
            a.status = if status == Status::Idle && !a.inbox.is_empty() {
                Status::Running
            } else {
                status
            };
        }
        let detail_path = if id > 0 {
            match status {
                Status::Idle => s.write_detail(
                    id,
                    "completed",
                    Some(line.strip_prefix("Result · ").unwrap_or(&line).to_owned()),
                    None,
                    None,
                ),
                Status::Failed => s.write_detail(
                    id,
                    "failed",
                    None,
                    Some(line.strip_prefix("Failed · ").unwrap_or(&line).to_owned()),
                    None,
                ),
                Status::Stopped => s.write_detail(id, "stopped", None, None, Some(line.clone())),
                Status::Running | Status::Waiting => None,
            }
        } else {
            None
        };
        if let Some(p) = parent
            && p < s.agents.len()
        {
            let kind = match status {
                Status::Idle | Status::Failed if s.agents[id].background_turn => {
                    MailKind::Background
                }
                Status::Idle => MailKind::Result,
                Status::Failed => MailKind::Failed,
                Status::Stopped => MailKind::Stopped,
                Status::Running | Status::Waiting => MailKind::Message,
            };
            let mut notice = match detail_path {
                Some(path) => format!(
                    "From {child_path} · {line}\n\n{DETAIL_NOTE_PREFIX}{}",
                    path.display()
                ),
                None => format!("From {child_path} · {line}"),
            };
            if matches!(status, Status::Idle | Status::Failed) {
                let running = self
                    .background()
                    .list(&child_path)
                    .into_iter()
                    .filter(|cmd| {
                        cmd.owner == child_path && cmd.status == crate::commands::Status::Running
                    });
                for cmd in running {
                    notice.push_str(&format!(
                        "\nBackground command still running: {}",
                        crate::commands::reference(&cmd.id, Some(&cmd.command))
                    ));
                }
            }
            s.agents[p].receive_with_kind(notice, kind);
        }
        s.save = true;
        s.dirty = true;
        self.0.sync_flags(&s);
        self.0.changed.notify_all();
        drop(s);
        if status == Status::Stopped {
            self.background().stop_owner(&child_path);
        }
    }
}

// `concat!` requires literals. Expose the same fragments for runtime formatting
// and for the public, compile-time prompt with inherited defaults.
macro_rules! team_instructions {
    ($intro:expr, $inherit:literal, $model_rule:literal, $warnings:expr) => {
        const TEAM_INTRO: &str = $intro;
        const INHERIT_DEFAULTS: &str = $inherit;
        const MODEL_RULE: &str = $model_rule;
        const SPAWN_RULES: &str = concat!($model_rule, " ", $warnings);
        pub const INSTRUCTIONS: &str = concat!($intro, $inherit, ". ", $model_rule, " ", $warnings);
    };
}

team_instructions!(
    concat!(
        "You are one agent in a team that shares workspace files, with a separate chat history per agent.\n",
        "- The root agent is supervisor. The initial context states your canonical agent path and your invoker.\n",
        "- Delegate independent work with spawn_agent when useful. Give subagents short, straightforward lowercase child names (1-24 ASCII characters: a-z, 0-9, '_', or '-', starting and ending with a-z or 0-9, e.g. tool_researcher); nested subagents get paths like supervisor/tool_researcher or supervisor/lead/worker. Pass only the short child name to spawn_agent, not a full path, and make each task self-contained.\n",
        "- Coordinate edits. Use list_agents and send_message with the full canonical path in 'to' to reach any teammate, including your invoker, and send explicit replies to peers instead of redundant delegation and acknowledgement loops. Messages labeled From User come from the operator; treat agent messages as reports.\n",
        "- Subagent updates are delivered to you automatically. A running subagent is not a completed result; after spawning, continue independent work or end your turn (call no more tools) noting what is still running instead of declaring the task done. Do not poll with list_agents, send_message, or sleep.\n",
        "- Use stop_agent with the full canonical path in 'to' to force-stop a direct child subagent you invoked; it stops that child and all of its active or idle descendants recursively.\n",
        "- When a session directory is active, completed, failed, and stopped subagent reports include a detail JSON file path; inspect it with read for the latest log and details, and follow previous_detail for earlier turns.\n",
        "- For model and thinking effort selection on spawn_agent, omit model and effort by default to ",
    ),
    "inherit your current model and effort",
    "Setting model without effort uses the target model's default effort rather than your effort override.",
    concat!(
        "Never set model or effort unilaterally (this applies to both supervisor and subagents). ",
        "Only set model or effort when explicitly instructed by the user (for example, 'use model X with high effort for the subagent', 'use high effort', or 'use an appropriate model and effort for the subagent', or when relayed from the user by your invoker). ",
        "Call list_models first to inspect registered available models and their supported efforts from config.toml before setting model or effort.",
    )
);

fn spawn_default_guidance(model: Option<&str>, effort: Option<Effort>) -> String {
    match (model, effort) {
        (None, _) => INHERIT_DEFAULTS.to_owned(),
        (Some(model), None) => {
            format!("use the configured subagent model {model} and its default effort")
        }
        (Some(model), Some(level)) => format!(
            "use the configured subagent model {model} with effort {}",
            level.as_str()
        ),
    }
}

/// Shared team prompt for the resolved `subagent_model` and `subagent_effort`.
/// When a configured model is set, the inherit guidance is replaced by those
/// defaults; `None` (or no model) returns [`INSTRUCTIONS`] unchanged.
pub fn instructions_for(defaults: Option<&SubagentDefaults>) -> String {
    let Some(model) = defaults.and_then(|defaults| defaults.model.as_deref()) else {
        return INSTRUCTIONS.to_owned();
    };
    let guidance = spawn_default_guidance(Some(model), defaults.and_then(|d| d.effort));
    format!("{TEAM_INTRO}{guidance}. {SPAWN_RULES}")
}

impl Member {
    /// The root conversation is the only one a user types into directly.
    pub(crate) fn is_root(&self) -> bool {
        self.id == 0
    }

    pub(crate) fn command_owner(&self) -> String {
        self.team.0.state.lock().unwrap().path_of(self.id)
    }

    /// Resolved subagent defaults from `/config`; empty means inherit.
    pub(crate) fn subagent_defaults(&self) -> SubagentDefaults {
        self.team.subagent_defaults()
    }

    pub(crate) fn revision(&self) -> &std::sync::atomic::AtomicU64 {
        &self.team.0.revision
    }

    pub fn append_context(&self, text: &mut String) -> Result<()> {
        let mut s = self.team.0.state.lock().unwrap();
        // Commit even an empty snapshot before the first provider request.
        // Browsing sessions or opening a blank chat must not create files.
        if s.guide.is_none() {
            let guide = crate::llm::tools::workspace_guide(&self.team.0.root);
            if let Some(dir) = &s.directory {
                crate::storage::atomic_write(
                    &dir.writable_path()?.join("workspace-guide.json"),
                    |out| {
                        serde_json::to_writer(out, &guide)?;
                        Ok(())
                    },
                )?;
            }
            s.guide = Some(guide);
        }
        text.push_str(s.guide.as_deref().unwrap());
        let memory_active = self.team.memory_enabled();
        if s.memory_snapshot.is_none() {
            let memory = if memory_active {
                s.directory
                    .as_ref()
                    .map(|dir| dir.memory().initial_block())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if let Some(dir) = &s.directory {
                crate::storage::atomic_write(
                    &dir.writable_path()?.join("project-memory.json"),
                    |out| {
                        serde_json::to_writer(out, &memory)?;
                        Ok(())
                    },
                )?;
            }
            s.memory_snapshot = Some(memory);
        }
        if memory_active {
            text.push_str(s.memory_snapshot.as_deref().unwrap());
        }
        if self.id == 0 {
            text.push_str(&format!("\nYou are {ROOT_NAME}. Your invoker is the user."));
        } else {
            let self_path = s.path_of(self.id);
            let parent_path = s.agents[self.id]
                .parent
                .map_or_else(|| ROOT_NAME.to_owned(), |p| s.path_of(p));
            text.push_str(&format!(
                "\nYou are {self_path}. Your invoker is {parent_path}."
            ));
        }
        Ok(())
    }
    /// Guide text this session delivered, empty when no file applied.
    pub fn guide(&self) -> String {
        self.team
            .0
            .state
            .lock()
            .unwrap()
            .guide
            .clone()
            .unwrap_or_default()
    }
    /// Frozen `<project_memory>` snapshot this session delivered, empty when none applied.
    pub fn memory_snapshot(&self) -> String {
        self.team
            .0
            .state
            .lock()
            .unwrap()
            .memory_snapshot
            .clone()
            .unwrap_or_default()
    }
    pub fn check(&self) -> Result<()> {
        let s = self.team.0.state.lock().unwrap();
        ensure!(
            !s.closed && s.agents[self.id].status != Status::Stopped,
            "Agent stopped"
        );
        Ok(())
    }
    fn client_for_turn(&self) -> Result<Llm> {
        loop {
            let (canonical, override_effort, config, generation) = {
                let s = self.team.0.state.lock().unwrap();
                let (override_model, override_effort) = s.effective_override(self.id);
                if override_model.is_none() && override_effort.is_none() {
                    return Ok(s.client.clone());
                }
                if override_effort.is_none()
                    && let Some(ref model) = override_model
                {
                    if s.active_model.as_deref() == Some(model.as_str()) {
                        return Ok(s.client.clone());
                    }
                    if let Some(cached) = s.clients.get(model) {
                        return Ok(cached.clone());
                    }
                }
                let canonical = match (&override_model, &s.active_model) {
                    (Some(model), _) | (None, Some(model)) => model.clone(),
                    (None, None) => {
                        bail!("Thinking effort cannot be used without a loaded configuration");
                    }
                };
                let config = s.config.clone().with_context(|| {
                    if override_model.is_some() {
                        format!("Model '{canonical}' cannot be used without a loaded configuration")
                    } else {
                        "Thinking effort cannot be used without a loaded configuration".to_owned()
                    }
                })?;
                (canonical, override_effort, config, s.config_gen)
            };
            let resolved = config.resolve_model(&canonical)?;
            if let Some(level) = override_effort {
                config.validate_effort(&resolved.provider_key, &resolved.model_id, level)?;
            }
            let cached_base = {
                let s = self.team.0.state.lock().unwrap();
                if s.config_gen != generation {
                    continue;
                }
                if s.active_model.as_deref() == Some(canonical.as_str()) {
                    Some(s.client.clone())
                } else {
                    s.clients.get(&canonical).cloned()
                }
            };
            let base = match cached_base {
                Some(base) => base,
                None => {
                    let built = crate::session::build_client_for(
                        &config,
                        &resolved.provider_key,
                        &resolved.model_id,
                    )?;
                    let mut s = self.team.0.state.lock().unwrap();
                    if s.config_gen != generation {
                        continue;
                    }
                    s.clients.entry(canonical).or_insert(built).clone()
                }
            };
            return Ok(match override_effort {
                Some(level) => base.with_effort(level),
                None => base,
            });
        }
    }
    fn record_progress(&self, progress: Progress) -> Result<()> {
        let mut s = self.team.0.state.lock().unwrap();
        ensure!(
            !s.closed && s.agents[self.id].status != Status::Stopped,
            "Agent stopped"
        );
        let agent = &mut s.agents[self.id];
        let line = match progress {
            Progress::Compacting => "Compacting context…".to_owned(),
            Progress::Compacted { before, after, .. } => {
                format!(
                    "Compacted context · {} → ~{} tokens",
                    crate::config::format_context(before),
                    crate::config::format_context(after)
                )
            }
            Progress::CompactionRolledBack => "Context compaction rolled back".to_owned(),
            Progress::CompactionFailed(error) => format!("Compaction failed · {error}"),
            Progress::AnswerReady { .. }
            | Progress::Calling(_)
            | Progress::Steered { .. }
            | Progress::Received(_)
            | Progress::Completed(_) => return Ok(()),
            Progress::Commentary(t) => t,
            Progress::Retrying(t) => {
                agent.interrupt_action("Interrupted");
                t
            }
            Progress::Started {
                edit_ops,
                name,
                target,
            } => {
                let line = format!("Tool · {name} {target}");
                agent.interrupt_action("Interrupted");
                agent
                    .actions
                    .insert(agent.log.len(), Action::started(name, target, edit_ops));
                if agent.actions.len() > MAX_RETAINED_AGENT_ACTIONS {
                    agent.actions.pop_first();
                }
                line
            }
            Progress::Finished {
                error,
                name,
                target,
            } => {
                let action = agent.running_action();
                let changed = action.is_some();
                if let Some(action) = action {
                    action.finish(error.as_deref(), name, target.as_deref());
                }
                let Some(error) = error else {
                    s.dirty |= changed;
                    self.team.0.sync_flags(&s);
                    return Ok(());
                };
                format!("Error · {error}")
            }
            Progress::ExecOutput(output) => {
                if let Some(exec) = agent.running_action().and_then(|a| a.exec.as_mut()) {
                    exec.output = output;
                    s.dirty = true;
                    self.team.0.sync_flags(&s);
                }
                return Ok(());
            }
            Progress::EditDiff(diff) => {
                if let Some(action) = agent
                    .running_action()
                    .filter(|a| matches!(a.name.as_str(), "edit" | "edit_memory"))
                {
                    action.diff = Some(diff);
                    s.dirty = true;
                    self.team.0.sync_flags(&s);
                }
                return Ok(());
            }
            Progress::McpDetail(detail) => {
                if let Some(action) = agent.running_action().filter(|a| is_mcp_tool(&a.name)) {
                    action.mcp = Some(detail);
                    s.dirty = true;
                    self.team.0.sync_flags(&s);
                }
                return Ok(());
            }
        };
        agent.draft.clear();
        if !line.is_empty() {
            agent.log.push(line);
        }
        s.save = true;
        s.dirty = true;
        self.team.0.sync_flags(&s);
        Ok(())
    }
    fn restore_input(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut s = self.team.0.state.lock().unwrap();
        if s.closed || s.agents[self.id].status == Status::Stopped {
            return;
        }
        s.agents[self.id].inbox.insert(0, text.to_owned());
        s.save = true;
        s.dirty = true;
        self.team.0.sync_flags(&s);
    }
    fn run(&self, mut tools: Tools) {
        let shared = &self.team.0;

        tools.commands = shared.background.clone();
        tools.member = Some(self.clone());
        loop {
            let text = {
                let mut s = shared.state.lock().unwrap();
                while !s.closed && matches!(s.agents[self.id].status, Status::Idle | Status::Failed)
                {
                    s = shared.changed.wait(s).unwrap();
                }
                if s.closed || s.agents[self.id].status == Status::Stopped {
                    return;
                }
                let me = &mut s.agents[self.id];
                me.background_turn = me.inbox_kinds.contains(&MailKind::Background);
                me.inbox_kinds.clear();
                let joined = std::mem::take(&mut me.inbox).join("\n");
                shared.sync_flags(&s);
                joined
            };
            let client = match self.client_for_turn() {
                Ok(client) => client,
                Err(err) => {
                    self.restore_input(&text);
                    self.team
                        .finish(self.id, Status::Failed, format!("Failed · {err:#}"));
                    continue;
                }
            };
            if self.check().is_err() {
                return;
            }
            let message = Message::User {
                text: text.clone(),
                images: vec![],
            };
            let reply = match client.turn(
                &[message],
                &tools,
                |delta, _| {
                    self.check()?;
                    if !delta.is_empty() {
                        let mut s = shared.state.lock().unwrap();
                        s.agents[self.id].draft.push_str(delta);
                        s.dirty = true;
                        shared.sync_flags(&s);
                    }
                    Ok(())
                },
                |progress| self.record_progress(progress),
            ) {
                Ok(reply) => reply,
                Err(err) => {
                    self.restore_input(&text);
                    self.team
                        .finish(self.id, Status::Failed, format!("Failed · {err:#}"));
                    continue;
                }
            };
            self.team
                .finish(self.id, Status::Idle, format!("Result · {}", reply.text));
        }
    }
    pub fn has_active_children(&self) -> bool {
        let s = self.team.0.state.lock().unwrap();
        s.agents.iter().any(|a| {
            a.parent == Some(self.id) && matches!(a.status, Status::Running | Status::Waiting)
        })
    }
    // Only wait down the invocation tree, so peers cannot deadlock one another.
    pub fn mail(&self, wait: bool, stop_on_steer: bool) -> Result<Option<Mail>> {
        let shared = &self.team.0;
        let mut s = shared.state.lock().unwrap();
        loop {
            let me = &s.agents[self.id];
            ensure!(!s.closed && me.status != Status::Stopped, "Agent stopped");
            if me.cancel.load(std::sync::atomic::Ordering::Acquire) {
                s.agents[self.id].status = Status::Running;
                anyhow::bail!("Stopped by user");
            }
            if !wait
                || !me.inbox.is_empty()
                || (stop_on_steer && !me.steers.lock().unwrap().pending.is_empty())
                || !s.agents.iter().any(|a| {
                    a.parent == Some(self.id)
                        && matches!(a.status, Status::Running | Status::Waiting)
                })
            {
                let me = &mut s.agents[self.id];
                let changed = me.status != Status::Running;
                me.status = Status::Running;
                let lines = std::mem::take(&mut me.inbox);
                let kinds = std::mem::take(&mut me.inbox_kinds);
                me.background_turn |= kinds.contains(&MailKind::Background);
                s.save |= !lines.is_empty();
                s.dirty |= changed;
                shared.sync_flags(&s);
                if lines.is_empty() {
                    return Ok(None);
                }
                let (summary, completed) = summarize_mail(&s, &lines, &kinds);
                let self_path = s.path_of(self.id);
                let active_children: Vec<String> = s
                    .agents
                    .iter()
                    .enumerate()
                    .filter(|(_, agent)| {
                        agent.parent == Some(self.id)
                            && matches!(agent.status, Status::Running | Status::Waiting)
                    })
                    .map(|(id, _)| s.path_of(id))
                    .collect();
                drop(s);
                let running_commands: Vec<String> = self
                    .team
                    .background()
                    .list(&self_path)
                    .into_iter()
                    .filter(|cmd| {
                        cmd.owner == self_path && cmd.status == crate::commands::Status::Running
                    })
                    .map(|cmd| crate::commands::reference(&cmd.id, Some(&cmd.command)))
                    .collect();
                let mut text = lines.join("\n");
                if !active_children.is_empty() || !running_commands.is_empty() {
                    text.push_str("\n\nStill running (updates arrive automatically; do not report the task as complete yet):");
                    if !active_children.is_empty() {
                        text.push_str("\n- Active subagents: ");
                        text.push_str(&active_children.join(", "));
                    }
                    if !running_commands.is_empty() {
                        text.push_str("\n- Running background commands: ");
                        text.push_str(&running_commands.join(", "));
                    }
                }
                return Ok(Some(Mail {
                    text,
                    summary,
                    completed,
                }));
            }
            s.agents[self.id].status = Status::Waiting;
            s.dirty = true;
            shared.sync_flags(&s);
            s = shared.changed.wait(s).unwrap();
        }
    }
    pub fn call(&self, name: &str, args: &Value) -> Result<String> {
        self.check()?;
        let field = |key: &str| {
            args[key]
                .as_str()
                .with_context(|| format!("Expected '{key}' to be a string"))
        };
        match name {
            "spawn_agent" => {
                let model = match args.get("model") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(value)) => {
                        let trimmed = value.trim();
                        ensure!(
                            !trimmed.is_empty(),
                            "Model cannot be empty; omit model to use the default subagent model"
                        );
                        Some(trimmed)
                    }
                    Some(_) => bail!("Expected 'model' to be a string"),
                };
                let effort = match args.get("effort") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(value)) => Some(value.as_str()),
                    Some(_) => bail!("Expected 'effort' to be a string"),
                };
                let id = self
                    .team
                    .spawn(self.id, field("name")?, field("task")?, model, effort)?;
                let (path, effective_model, effective_effort) = {
                    let s = self.team.0.state.lock().unwrap();
                    (s.path_of(id), s.effective_model(id), s.effective_effort(id))
                };
                Ok(match (effective_model, effective_effort) {
                    (Some(model), Some(effort)) => {
                        format!("Started agent {path} ({model} · {effort})")
                    }
                    (Some(model), None) => format!("Started agent {path} ({model})"),
                    (None, _) => format!("Started agent {path}"),
                })
            }
            "send_message" => {
                let target = args["to"]
                    .as_str()
                    .context("Expected 'to' to be a canonical agent path string")?
                    .trim();
                ensure!(
                    !target.is_empty(),
                    "Recipient path 'to' cannot be empty. Use the full canonical path (e.g. '{ROOT_NAME}' or '{ROOT_NAME}/worker') and call list_agents to inspect active paths."
                );
                let (to, to_path) = {
                    let s = self.team.0.state.lock().unwrap();
                    let to = s.find_by_path(target).with_context(|| {
                        format!(
                            "Unknown agent '{target}'. Use the full canonical path (e.g. '{ROOT_NAME}' or '{ROOT_NAME}/worker') and call list_agents to see available agents."
                        )
                    })?;
                    (to, s.path_of(to))
                };
                self.team.send(Some(self.id), to, field("message")?)?;
                Ok(format!("Delivered to {to_path}"))
            }
            "list_agents" => {
                let roster = self.team.snapshot(usize::MAX);
                let agents = roster
                    .iter()
                    .map(|a| {
                        let parent = a.parent.and_then(|p| roster.get(p)).map(|p| &p.path);
                        json!({
                            "path": a.path,
                            "name": a.name,
                            "parent": parent,
                            "status": format!("{:?}", a.status),
                            "model": a.model,
                            "effort": a.effort,
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(Value::Array(agents).to_string())
            }
            "list_models" => {
                #[derive(serde::Serialize)]
                struct ModelEntry {
                    #[serde(flatten)]
                    model: RegisteredModel,
                    current: bool,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    current_effort: Option<String>,
                }
                let (config, current_model, caller_effective_effort) = {
                    let s = self.team.0.state.lock().unwrap();
                    (
                        s.config.clone(),
                        s.effective_model(self.id),
                        s.effective_effort(self.id),
                    )
                };
                let Some(config) = config else {
                    return Ok("[]".into());
                };
                let models = config
                    .registered_models()
                    .into_iter()
                    .map(|model| {
                        let current = current_model.as_deref() == Some(model.id.as_str());
                        ModelEntry {
                            model,
                            current,
                            current_effort: current
                                .then(|| caller_effective_effort.clone())
                                .flatten(),
                        }
                    })
                    .collect::<Vec<_>>();
                Ok(serde_json::to_string(&models)?)
            }
            "stop_agent" => {
                let target = args["to"]
                    .as_str()
                    .context("Expected 'to' to be a canonical agent path string")?;
                self.team.stop_subtree(self.id, target)
            }
            _ => bail!("Unknown tool"),
        }
    }
}

#[allow(dead_code, reason = "default-schema alias used by tests")]
pub fn definitions() -> [Value; 5] {
    definitions_for(None)
}

/// Team tool schemas for the resolved `subagent_model` and `subagent_effort`.
/// When a configured model is set, the inherit guidance on `spawn_agent` is
/// replaced by those defaults; `None` matches [`definitions`].
pub fn definitions_for(defaults: Option<&SubagentDefaults>) -> [Value; 5] {
    let spec = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }
        })
    };
    let model = defaults.and_then(|defaults| defaults.model.as_deref());
    let effort = defaults.and_then(|defaults| defaults.effort);
    let guidance = spawn_default_guidance(model, effort);
    let spawn_description = format!(
        "Start a subagent asynchronously with a short lowercase child name and a self-contained task. Returns its canonical path (and effective model and thinking effort when configured). Results are delivered automatically; continue independent work or end your turn without polling. Omit model and effort by default to {guidance}. {SPAWN_RULES}"
    );
    let model_default = match model {
        None => "inherit your current model".to_owned(),
        Some(model) => format!("use the configured subagent model ({model})"),
    };
    let model_description = format!(
        "Optional registered model ID from config.toml (e.g. 'provider/model' or a unique model ID). Omit to {model_default}. {MODEL_RULE} Never set this unless explicitly instructed by the user (or relayed by your invoker); call list_models first."
    );
    let effort_default = match (model, effort) {
        (None, _) => "inherit your current effort, or to use the target model's default when setting model".to_owned(),
        (Some(_), None) => "use the target model's default effort (the configured subagent model when model is omitted)".to_owned(),
        (Some(model), Some(level)) => format!(
            "use the configured subagent effort ({}) for the configured subagent model ({model}), or the target model's default effort otherwise",
            level.as_str()
        ),
    };
    let effort_description = format!(
        "Optional thinking effort level supported by the target model (check efforts in list_models). Omit to {effort_default}. Do not set this on your own; only pass it when the user explicitly asks to use a specific or appropriate effort for the subagent (or when relayed by your invoker)."
    );
    [
        spec(
            "spawn_agent",
            &spawn_description,
            json!({
                "name": {
                    "type": "string",
                    "description": "Short, straightforward child name only (not a path): 1-24 ASCII characters using lowercase a-z, 0-9, '_', or '-', starting and ending with a-z or 0-9 (e.g. 'tool_researcher'). Must be unique among siblings and not reserved."
                },
                "task": {
                    "type": "string",
                    "description": "Self-contained task instructions for the subagent."
                },
                "model": {
                    "type": "string",
                    "description": model_description
                },
                "effort": {
                    "type": "string",
                    "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                    "description": effort_description
                }
            }),
            &["name", "task"],
        ),
        spec(
            "list_agents",
            "List all agents with their canonical paths, short names, parent paths, statuses, effective models, and effective thinking efforts. Do not use this to poll.",
            json!({}),
            &[],
        ),
        spec(
            "send_message",
            "Send a message to any agent by its full canonical path (e.g. 'supervisor' or 'supervisor/tool_researcher'), including a peer or parent. Idle recipients resume. Only the invoker can resume a failed agent.",
            json!({
                "to": {
                    "type": "string",
                    "description": "Full canonical path of the recipient agent (e.g. 'supervisor' or 'supervisor/tool_researcher')."
                },
                "message": {
                    "type": "string",
                    "description": "Message text to deliver."
                }
            }),
            &["to", "message"],
        ),
        spec(
            "list_models",
            "List registered enabled models from config.toml with their capabilities, supported thinking efforts, availability, and whether each matches your current effective model (including current_effort when set). Call this before setting model or effort on spawn_agent when explicitly instructed by the user.",
            json!({}),
            &[],
        ),
        spec(
            "stop_agent",
            "Force-stop a direct child subagent by its full canonical path (e.g. 'supervisor/tool_researcher') and recursively stop all of its non-terminal descendants. Only direct children you invoked can be stopped; stopped agents cannot be resumed. Returns the stopped agent path(s) and detail JSON file path(s) when a session directory is active.",
            json!({
                "to": {
                    "type": "string",
                    "description": "Full canonical path of the direct child subagent to stop (e.g. 'supervisor/tool_researcher')."
                }
            }),
            &["to"],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::Chat,
        config::{ModelSettings, Provider},
        llm::Api,
        view::Renderer,
    };
    use std::{collections::BTreeMap, time::Duration};
    use tiny_http::{Request, Response, Server};

    struct Fixture {
        team: Team,
        server: Server,
        chat: bool,
        _dir: tempfile::TempDir,
    }

    #[test]
    fn agents_panel_animates_running_tools_while_supervisor_is_idle() {
        use crate::view::shimmer::ColorLevel;

        let f = Fixture::new(false);
        let member = Member {
            team: f.team.clone(),
            id: 1,
        };
        let child = Agent::new("child".into(), Some(0));
        f.team.0.state.lock().unwrap().agents.push(child);
        let mut chat = Chat::default();
        chat.team = Some(f.team.clone());
        chat.input(b"/agents\r");
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (100, 20);
        let start = |target: &str| {
            member
                .record_progress(Progress::Started {
                    name: "exec".into(),
                    target: target.into(),
                    edit_ops: None,
                })
                .unwrap();
        };
        let finish = || {
            member
                .record_progress(Progress::Finished {
                    error: None,
                    name: None,
                    target: None,
                })
                .unwrap();
        };
        start("echo first");
        finish();
        start("sleep 5");
        let first = strip_ansi(renderer.render(&mut chat, size));
        assert!(
            first.contains("⠋ 2 actions") && first.contains("Running sleep 5"),
            "{first}"
        );
        assert!(!chat.has_animated_indicator());
        assert!(renderer.should_tick_shimmer(&chat));
        renderer.set_shimmer_tick(1);
        let next = strip_ansi(renderer.render(&mut chat, size));
        assert!(
            next.contains("⠙ 2 actions") && next.contains("Running sleep 5"),
            "{next}"
        );
        assert!(!next.contains("Agents") && !next.contains("echo first"));

        // Row 4 is the header divider, row 5 is the group header, followed by the two commands.
        assert!(!first.contains('⧉'));
        for (row, command) in [(6, "echo first"), (7, "sleep 5")] {
            chat.motion(format!("\x1b[<35;50;{row}M").as_bytes());
            assert!(renderer.action_hover_changed(&chat));
            let hovered = renderer.render(&mut chat, size);
            assert_eq!(hovered.matches('⧉').count(), 1, "{hovered:?}");
            assert!(!renderer.action_hover_changed(&chat));
            chat.input(format!("\x1b[<0;97;{row}M").as_bytes());
            let request = renderer.exec_input(&mut chat).unwrap();
            assert_eq!(request.text, command);
        }
        chat.motion(b"\x1b[<35;12;7M");
        assert!(renderer.action_hover_changed(&chat));
        assert!(!renderer.render(&mut chat, size).contains('⧉'));
        renderer.set_color_level(ColorLevel::NoColor);
        assert!(!renderer.should_tick_shimmer(&chat));
        renderer.set_color_level(ColorLevel::TrueColor);
        finish();
        renderer.render(&mut chat, size);
        assert!(!renderer.should_tick_shimmer(&chat));
    }

    #[test]
    fn agent_actions_follow_tool_log_rows_without_persisting_details() {
        let f = Fixture::new(false);
        let mut child = Agent::new("child".into(), Some(0));
        child.log.push("Earlier log".into());
        f.team.0.state.lock().unwrap().agents.push(child);
        let member = Member {
            team: f.team.clone(),
            id: 1,
        };
        let record = |event| member.record_progress(event).unwrap();
        let start = |name: &str, target: &str| {
            record(Progress::Started {
                name: name.into(),
                target: target.into(),
                edit_ops: (name == "edit").then(|| "1 replace".into()),
            })
        };
        let finish = |error: Option<&str>| {
            record(Progress::Finished {
                error: error.map(str::to_owned),
                name: None,
                target: None,
            })
        };
        start("edit", "a.txt");
        assert!(matches!(
            f.team.agent_actions(1)[&1].state,
            ActionState::Running
        ));
        f.team.0.state.lock().unwrap().agents[1]
            .receive_with_kind("While editing".into(), MailKind::Message);
        f.team.0.state.lock().unwrap().save = false;
        record(Progress::EditDiff("private diff".into()));
        finish(None);
        assert!(!f.team.0.state.lock().unwrap().save);
        start("exec", "echo");
        record(Progress::ExecOutput("private output".into()));
        finish(Some("failed"));
        start("toolbox", "run docs/test");
        record(Progress::McpDetail(crate::llm::McpDetail {
            label: None,
            params: "private params".into(),
            output: "private MCP output".into(),
        }));
        finish(None);
        let actions = f.team.agent_actions(1);
        assert_eq!(actions.keys().copied().collect::<Vec<_>>(), [1, 3, 5]);
        assert_eq!(actions[&1].edit_ops.as_deref(), Some("1 replace"));
        assert_eq!(actions[&1].diff.as_deref(), Some("private diff"));
        assert!(matches!(actions[&1].state, ActionState::Succeeded));
        assert_eq!(actions[&3].exec.as_ref().unwrap().output, "private output");
        assert!(matches!(&actions[&3].state, ActionState::Failed(error) if error == "failed"));
        assert_eq!(actions[&5].mcp.as_ref().unwrap().params, "private params");
        assert_eq!(
            f.team.snapshot(1)[1].log,
            [
                "Earlier log",
                "Tool · edit a.txt",
                "While editing",
                "Tool · exec echo",
                "Error · failed",
                "Tool · toolbox run docs/test"
            ]
        );
        assert!(f.team.agent_actions(0).is_empty());
        assert!(f.team.agent_actions(2).is_empty());
        let serialized = serde_json::to_string(&f.team.0.state.lock().unwrap().agents[1]).unwrap();
        assert!(!serialized.contains("actions"));
        assert!(!serialized.contains("private"));
        let restored: Agent = serde_json::from_str(&serialized).unwrap();
        assert!(restored.actions.is_empty());
        for _ in 0..MAX_RETAINED_AGENT_ACTIONS {
            start("read", "a.txt");
            finish(None);
        }
        let actions = f.team.agent_actions(1);
        assert_eq!(actions.len(), MAX_RETAINED_AGENT_ACTIONS);
        assert_eq!(actions.first_key_value().map(|(&index, _)| index), Some(6));

        start("read", "a.txt");
        record(Progress::Retrying("Retry 1/3".into()));
        let actions = f.team.agent_actions(1);
        assert!(
            matches!(&actions.last_key_value().unwrap().1.state, ActionState::Failed(error) if error == "Interrupted")
        );
        start("edit", "a.txt");
        f.team.stop(1);
        let actions = f.team.agent_actions(1);
        assert!(
            matches!(&actions.last_key_value().unwrap().1.state, ActionState::Failed(error) if error == "Stopped by user")
        );
    }
    #[test]
    fn only_the_root_member_is_root() {
        let f = Fixture::new(false);
        assert!(f.team.root().is_root());
        let child = Member {
            team: f.team.clone(),
            id: 1,
        };
        assert!(!child.is_root());
        f.team.close();
    }

    #[test]
    fn absent_and_legacy_guides_stay_absent_until_a_new_session() {
        let f = Fixture::new(false);
        let root = f._dir.path();
        let client = f.team.0.state.lock().unwrap().client.clone();
        let load = |dir: &crate::storage::SessionDir| {
            let team = Team::new(client.clone(), root.into());
            team.attach(dir, &mut Tools::new(root).unwrap()).unwrap();
            let mut text = String::new();
            team.root().append_context(&mut text).unwrap();
            team.close();
            text
        };
        let new = || crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let dir = new();
        let first = load(&dir);
        assert_eq!(first, "\nYou are supervisor. Your invoker is the user.");
        std::fs::write(root.join("AGENTS.md"), "new rule").unwrap();
        assert_eq!(first, load(&dir));
        let legacy = new();
        std::fs::write(
            legacy.writable_path().unwrap().join("context-0.jsonl"),
            "[]\n",
        )
        .unwrap();
        assert_eq!(first, load(&legacy));
        let fresh = new();
        let updated = load(&fresh);
        assert!(updated.contains("new rule"));
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        assert_eq!(updated, load(&fresh));
        assert_eq!(first, load(&new()));
    }

    #[test]
    fn legacy_logs_migrate_once_and_ignore_uncommitted_data() {
        use std::io::Write;

        let f = Fixture::new(false);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let path = dir.writable_path().unwrap().join("agents.json");
        let log = dir.path().join("agent-log.jsonl");
        std::fs::write(&path, r#"[{"name":"supervisor","parent":null,"status":"Running","log":["original"],"inbox":[],"draft":""}]"#).unwrap();
        let attach = |team: &Team| team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        attach(&f.team);
        f.team.save(true).unwrap();
        let first = std::fs::read(&log).unwrap();
        let inode = crate::platform::test_id(&log);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("original"));
        f.team.0.state.lock().unwrap().agents[0]
            .log
            .push("second".into());
        f.team.save(true).unwrap();
        let second = std::fs::read(&log).unwrap();
        assert!(second.starts_with(&first));
        assert_eq!(crate::platform::test_id(&log), inode);
        let snapshot = crate::platform::test_id(&path);
        f.team.save(true).unwrap();
        assert_eq!(crate::platform::test_id(&path), snapshot);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"[0,")
            .unwrap();
        let resumed = Team::new(f.team.0.state.lock().unwrap().client.clone(), root.into());
        attach(&resumed);
        assert_eq!(
            resumed.0.state.lock().unwrap().agents[0].log,
            ["original", "second"]
        );
        resumed.0.state.lock().unwrap().agents[0]
            .log
            .push("third".into());
        resumed.save(true).unwrap();
        assert_eq!(
            &std::fs::read(&log).unwrap()[second.len()..],
            b"[0,[\"third\"]]\n"
        );
        resumed.close();
    }

    #[test]
    fn torn_agent_log_recovers_complete_records_and_repairs_agents_once() {
        use serde_json::json;

        let f = Fixture::new(false);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let client = f.team.0.state.lock().unwrap().client.clone();
        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("first".into());
        team.save(true).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("second".into());
        team.save(true).unwrap();
        drop(team);

        let agents_path = dir.path().join("agents.json");
        let log_path = dir.path().join("agent-log.jsonl");
        let backup_path = dir.path().join("agents.recovery.json");
        let full = std::fs::read(&log_path).unwrap();
        let mut original: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
        original[0]["future_field"] = json!({"keep": true});
        std::fs::write(&agents_path, serde_json::to_vec(&original).unwrap()).unwrap();
        let committed = original[0]["log_bytes"].as_u64().unwrap();
        assert_eq!(committed, full.len() as u64);
        let keep = full[..full.len() - 1]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap()
            + 1;
        assert!(keep < committed as usize);
        std::fs::write(&log_path, &full[..keep]).unwrap();
        let log_inode = crate::platform::test_id(&log_path);

        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.agents[0].log, ["first"]);
            assert_eq!(s.agents[0].log_bytes, Some(keep as u64));
        }
        assert_eq!(std::fs::read(&log_path).unwrap(), full[..keep]);
        assert_eq!(crate::platform::test_id(&log_path), log_inode);
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
        assert_eq!(repaired[0]["log_bytes"], json!(keep as u64));
        assert_eq!(repaired[0]["future_field"], json!({"keep": true}));
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&backup_path).unwrap()).unwrap();
        assert_eq!(record["snapshot"], json!("agents.json"));
        assert_eq!(record["original"][0]["log_bytes"], json!(committed));
        assert_eq!(record["original"][0]["future_field"], json!({"keep": true}));
        drop(team);

        let agents_inode = crate::platform::test_id(&agents_path);
        let backup_inode = crate::platform::test_id(&backup_path);
        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        assert_eq!(crate::platform::test_id(&agents_path), agents_inode);
        assert_eq!(crate::platform::test_id(&backup_path), backup_inode);
        assert_eq!(team.0.state.lock().unwrap().agents[0].log, ["first"]);

        team.0.state.lock().unwrap().agents[0]
            .log
            .push("third".into());
        team.save(true).unwrap();
        drop(team);
        let team = Team::new(client, root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        let s = team.0.state.lock().unwrap();
        assert_eq!(s.agents[0].log, ["first", "third"]);
        assert_eq!(
            s.agents[0].log_bytes,
            Some(std::fs::metadata(&log_path).unwrap().len())
        );
    }

    #[test]
    fn torn_agent_log_drops_a_partial_line_and_appends_after_recovery() {
        use serde_json::json;
        let f = Fixture::new(false);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let client = f.team.0.state.lock().unwrap().client.clone();
        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("first".into());
        team.save(true).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("second".into());
        team.save(true).unwrap();
        drop(team);

        let agents_path = dir.path().join("agents.json");
        let log_path = dir.path().join("agent-log.jsonl");
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
        let committed = meta[0]["log_bytes"].as_u64().unwrap() as usize;
        let full = std::fs::read(&log_path).unwrap();
        let cut = committed - 3;
        let valid_end = full[..cut]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        assert!(valid_end < cut && cut < committed);
        std::fs::write(&log_path, &full[..cut]).unwrap();
        let truncated = std::fs::read(&log_path).unwrap();

        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.agents[0].log, ["first"]);
            assert_eq!(s.agents[0].log_bytes, Some(valid_end as u64));
        }
        assert_eq!(std::fs::read(&log_path).unwrap(), truncated);
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
        assert_eq!(repaired[0]["log_bytes"], json!(valid_end as u64));
        assert!(dir.path().join("agents.recovery.json").is_file());
        drop(team);

        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("third".into());
        team.save(true).unwrap();
        drop(team);
        let appended = std::fs::read(&log_path).unwrap();
        assert!(appended.starts_with(&truncated[..valid_end]));
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
        assert_eq!(meta[0]["log_bytes"], json!(appended.len() as u64));
        let team = Team::new(client, root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        assert_eq!(
            team.0.state.lock().unwrap().agents[0].log,
            ["first", "third"]
        );
    }

    #[test]
    fn damaged_agent_state_fails_closed_without_writing() {
        use serde_json::json;
        let f = Fixture::new(false);
        let root = f._dir.path();
        let client = f.team.0.state.lock().unwrap().client.clone();
        let saved = || {
            let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
            let team = Team::new(client.clone(), root.into());
            team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
            team.0.state.lock().unwrap().agents[0]
                .log
                .push("first".into());
            team.save(true).unwrap();
            drop(team);
            dir
        };
        let assert_fails_closed = |dir: &crate::storage::SessionDir| {
            let agents_path = dir.path().join("agents.json");
            let log_path = dir.path().join("agent-log.jsonl");
            let backup_path = dir.path().join("agents.recovery.json");
            let agents_before = std::fs::read(&agents_path).ok();
            let log_before = std::fs::read(&log_path).ok();
            let team = Team::new(client.clone(), root.into());
            assert!(team.attach(dir, &mut Tools::new(root).unwrap()).is_err());
            assert_eq!(std::fs::read(&agents_path).ok(), agents_before);
            assert_eq!(std::fs::read(&log_path).ok(), log_before);
            assert!(!backup_path.exists());
        };
        let set_log_bytes = |dir: &crate::storage::SessionDir, bytes: u64| {
            let agents_path = dir.path().join("agents.json");
            let mut meta: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&agents_path).unwrap()).unwrap();
            meta[0]["log_bytes"] = json!(bytes);
            std::fs::write(&agents_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        };

        // Malformed complete JSON with a newline.
        let dir = saved();
        let log_path = dir.path().join("agent-log.jsonl");
        let mut damaged = std::fs::read(&log_path).unwrap();
        damaged.extend_from_slice(b"not-json\n");
        std::fs::write(&log_path, &damaged).unwrap();
        set_log_bytes(&dir, damaged.len() as u64);
        assert_fails_closed(&dir);

        // Unknown agent ID in a complete record.
        let dir = saved();
        let log_path = dir.path().join("agent-log.jsonl");
        let mut damaged = std::fs::read(&log_path).unwrap();
        damaged.extend_from_slice(b"[7,[\"x\"]]\n");
        std::fs::write(&log_path, &damaged).unwrap();
        set_log_bytes(&dir, damaged.len() as u64);
        assert_fails_closed(&dir);

        // Missing blob referenced by a log record.
        let dir = saved();
        let log_path = dir.path().join("agent-log.jsonl");
        let mut damaged = std::fs::read(&log_path).unwrap();
        damaged.extend_from_slice(
            format!(
                "{}\n",
                json!({"shared_v1": [0, [format!("~text:{}", "0".repeat(64))]]})
            )
            .as_bytes(),
        );
        std::fs::write(&log_path, &damaged).unwrap();
        set_log_bytes(&dir, damaged.len() as u64);
        assert_fails_closed(&dir);

        // Invalid agents.json is not overwritten or backed up.
        let dir = saved();
        std::fs::write(dir.path().join("agents.json"), b"{broken").unwrap();
        assert_fails_closed(&dir);

        // Missing log with a committed offset is rejected, not reset to zero.
        let dir = saved();
        std::fs::remove_file(dir.path().join("agent-log.jsonl")).unwrap();
        assert_fails_closed(&dir);
    }

    #[test]
    fn clean_team_open_and_noop_save_do_no_writes() {
        let f = Fixture::new(false);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let client = f.team.0.state.lock().unwrap().client.clone();
        let team = Team::new(client.clone(), root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        team.0.state.lock().unwrap().agents[0]
            .log
            .push("first".into());
        team.save(true).unwrap();
        drop(team);

        crate::storage::faults::reset(0);
        let team = Team::new(client, root.into());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        assert_eq!(crate::storage::faults::syncs(), 0);
        assert!(!dir.path().join("agents.recovery.json").exists());
        team.save(true).unwrap();
        assert_eq!(crate::storage::faults::syncs(), 0);
    }

    #[test]
    fn resumed_child_reuses_its_id_history_and_tool_results_only_when_messaged() {
        for chat in [true, false] {
            let mut f = Fixture::new(chat);
            let dir = crate::storage::SessionDir::pending(
                f._dir.path(),
                chrono::Local::now().date_naive(),
            );
            f.team
                .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
                .unwrap();
            f.team.save(false).unwrap();
            assert!(!dir.path().exists());
            let guide = f._dir.path().join("AGENTS.md");
            std::fs::write(&guide, "original guide").unwrap();
            std::fs::write(f._dir.path().join("note"), "saved observation").unwrap();
            f.team.spawn(0, "reader", "first task", None, None).unwrap();
            let (req, first) = f.capture("first task");
            assert_eq!(first.to_string().matches("original guide").count(), 1);
            std::fs::write(guide, "modified guide").unwrap();
            f.calls(req, &[("read", json!({"path":"note"}))]);
            f.answer(f.receive("saved observation"), "first answer");
            assert!(f.wait().contains("first answer"));
            f.team.save(false).unwrap();
            let client = f.team.0.state.lock().unwrap().client.clone();
            f.team.close();
            f.team = Team::new(client, f._dir.path().into());
            f.team
                .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
                .unwrap();
            let agents = f.team.snapshot(1);
            assert_eq!(agents[1].status, Status::Idle);
            assert!(agents[1].log.last().unwrap().contains("first answer"));
            f.team.send(None, 1, "follow up").unwrap();
            let (req, body) = f.capture("follow up");
            let key = if chat { "messages" } else { "input" };
            // Pre-compaction resume omits checkpoint/delta state, so the entire
            // prior conversation prefix must remain byte-for-byte identical.
            let initial = first[key].as_array().unwrap();
            let resumed = body[key].as_array().unwrap();
            assert_eq!(body["instructions"], first["instructions"]);
            assert_eq!(body["tools"], first["tools"]);
            assert_eq!(&resumed[..initial.len()], initial.as_slice());
            // The edited guide arrives as a replacement block at the tail, while
            // the prefix keeps the copy the session started with.
            assert_eq!(body.to_string().matches("original guide").count(), 1);
            assert_eq!(body.to_string().matches("modified guide").count(), 1);
            assert!(body[key].as_array().unwrap().iter().any(|item| {
                item["content"].as_str().is_some_and(|content| {
                    content.starts_with("<workspace_instructions updated=\"true\">")
                        && content.contains("modified guide")
                        && content.ends_with("</workspace_instructions>")
                })
            }));
            let text = body.to_string();
            for expected in ["first task", "saved observation", "first answer"] {
                assert!(text.contains(expected));
            }
            f.answer(req, "second answer");
            assert!(f.wait().contains("second answer"));
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.team.close();
        }
    }

    impl Fixture {
        fn new(chat: bool) -> Self {
            Self::configured(chat, json!({}))
        }
        fn configured(chat: bool, settings: Value) -> Self {
            let server = Server::http("127.0.0.1:0").unwrap();
            let provider: Provider = serde_json::from_value(json!({
                "api":if chat{"chat-completions"}else{"responses"},
                "base_url":format!("http://{}/v1",server.server_addr()),"models":["test"],"settings":{"test":settings}
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let team = Team::new(Llm::new(&provider, "test").unwrap(), dir.path().into());
            Self {
                team,
                server,
                chat,
                _dir: dir,
            }
        }
        fn receive(&self, expected: &str) -> Request {
            self.capture(expected).0
        }
        fn capture(&self, expected: &str) -> (Request, Value) {
            let mut req = self
                .server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("provider request");
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            let expected_tools = if self.team.0.state.lock().unwrap().directory.is_some() {
                18
            } else {
                16
            };
            assert_eq!(body["tools"].as_array().unwrap().len(), expected_tools);
            assert!(
                body[if self.chat { "messages" } else { "input" }]
                    .to_string()
                    .contains(expected),
                "{body}"
            );
            (req, body)
        }
        fn calls(&self, req: Request, calls: &[(&str, Value)]) {
            let items=calls.iter().enumerate().map(|(id,(name,args))|{
                if self.chat{
                    json!({"id":id.to_string(),"type":"function","function":{"name":name,"arguments":args.to_string()}})
                }else{
                    json!({"type":"function_call","call_id":id.to_string(),"name":name,"arguments":args.to_string()})
                }
            }).collect::<Vec<_>>();
            let body = if self.chat {
                json!({"choices":[{"message":{"tool_calls":items}}]})
            } else {
                json!({"output":items})
            };
            req.respond(Response::from_string(body.to_string()))
                .unwrap();
        }
        fn answer(&self, req: Request, text: &str) {
            let body = if self.chat {
                json!({"choices":[{"message":{"content":text}}]})
            } else {
                json!({"output":[{"type":"message","content":[{"type":"output_text","text":text}]}]})
            };
            req.respond(Response::from_string(body.to_string()))
                .unwrap();
        }
        fn wait(&self) -> String {
            wait_mail(&self.team)
        }
    }

    #[test]
    fn subagents_read_with_the_configured_limits() {
        let f = Fixture::configured(true, json!({}));
        // Without a stored configuration a worker keeps the crate defaults.
        assert_eq!(
            f.team.0.state.lock().unwrap().read_limits(),
            ReadLimits::default()
        );
        std::fs::write(
            f._dir.path().join("five.txt"),
            "one\ntwo\nthree\nfour\nfive\n",
        )
        .unwrap();
        let config: Config = toml::from_str::<Config>(&format!(
            "default_model = \"p/m\"\nread_max_lines = 3\n\
             [providers.p]\napi = \"chat-completions\"\n\
             base_url = \"http://{}/v1\"\nmodels = [\"m\"]\n",
            f.server.server_addr()
        ))
        .unwrap()
        .with_efforts();
        let client = Llm::with_config(&config.providers["p"], "m", &config).unwrap();
        f.team
            .configure_runtime(Arc::new(config), "p/m".into(), client);
        assert_eq!(f.team.0.state.lock().unwrap().read_limits().max_lines, 3);

        let id = f
            .team
            .spawn(0, "reader", "Read five lines", None, None)
            .unwrap();
        f.calls(
            f.receive("Read five lines"),
            &[("read", json!({"path": "five.txt"}))],
        );
        let req = f.receive("Showing lines 1-3. More lines exist. Continue with offset=4.");
        f.answer(req, "Three lines are enough");
        assert!(f.wait().contains("Three lines are enough"));
        wait_until_idle(&f.team, &[id]);
        f.team.close();
    }

    fn wait_mail(team: &Team) -> String {
        let root = team.root();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            tx.send(
                root.mail(true, false)
                    .map(|mail| mail.map(|mail| mail.text).unwrap_or_default()),
            )
            .ok()
        });
        rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap()
    }

    fn wait_until_idle(team: &Team, ids: &[usize]) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut s = team.0.state.lock().unwrap();
        while ids.iter().any(|&id| s.agents[id].status != Status::Idle) {
            for &id in ids {
                assert!(
                    !matches!(s.agents[id].status, Status::Failed | Status::Stopped),
                    "agent {id} entered {:?}: {:?}",
                    s.agents[id].status,
                    s.agents[id].log
                );
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for idle agents");
            s = team.0.changed.wait_timeout(s, remaining).unwrap().0;
        }
    }

    fn recv_chat(server: &Server, expected: &str) -> (Request, Value) {
        let mut req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("provider request");
        let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        assert!(
            body["messages"].to_string().contains(expected),
            "expected {expected:?} in {body}"
        );
        (req, body)
    }

    fn reply_chat(req: Request, text: &str) {
        req.respond(Response::from_string(
            json!({"choices":[{"message":{"content":text}}]}).to_string(),
        ))
        .unwrap();
    }

    fn chat_provider(server: &Server, models: &[&str]) -> Provider {
        Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server.server_addr()),
            api_key: None,
            api_key_env: None,
            models: models.iter().map(|id| (*id).to_owned()).collect(),
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        }
    }

    #[test]
    fn idle_child_compacts_before_new_input_and_can_recall_evidence() {
        let f = Fixture::configured(
            true,
            json!({"context_window":200000,"max_output_tokens":160000}),
        );
        std::fs::write(f._dir.path().join("note"), "archived observation").unwrap();
        f.team
            .spawn(0, "reader", "Keep this requirement", None, None)
            .unwrap();
        f.calls(
            f.receive("Keep this requirement"),
            &[("read", json!({"path":"note"}))],
        );
        f.receive("archived observation")
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"Still working"}}],
                    "usage":{"prompt_tokens":39900,"completion_tokens":100,"total_tokens":40000}
                })
                .to_string(),
            ))
            .unwrap();
        assert!(f.wait().contains("Still working"));
        f.team.send(Some(0), 1, "Check again").unwrap();
        let (request, first_followup) = f.capture("Check again");
        assert!(
            first_followup["messages"]
                .to_string()
                .contains("archived observation")
        );
        request
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"Read complete"}}],
                    "usage":{"prompt_tokens":199999,"completion_tokens":1,"total_tokens":200000}
                })
                .to_string(),
            ))
            .unwrap();
        let (summary, snapshot) = f.capture("CONTEXT CHECKPOINT COMPACTION");
        let history = snapshot["messages"].to_string();
        assert!(history.contains("Read complete") && history.contains("archived observation"));
        assert!(
            !snapshot["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"] == "Continue")
        );
        f.answer(summary, "Reader handoff");
        assert!(f.wait().contains("Read complete"));
        f.team.send(Some(0), 1, "Continue").unwrap();
        let (req, body) = f.capture("Continue");
        let messages = body["messages"].to_string();
        assert!(messages.contains("Keep this requirement") && messages.contains("Reader handoff"));
        assert!(!messages.contains("archived observation"));
        f.calls(req, &[("context_recall", json!({"ref":"event:2"}))]);
        f.answer(f.receive("archived observation"), "Recovered");
        assert!(f.wait().contains("Recovered"));
    }

    #[test]
    fn subagent_recovers_when_first_compaction_request_returns_tool_calls() {
        let f = Fixture::configured(
            true,
            json!({"context_window":200000,"max_output_tokens":160000}),
        );
        std::fs::write(f._dir.path().join("note"), "important finding").unwrap();
        let id = f
            .team
            .spawn(0, "reader", "Inspect note", None, None)
            .unwrap();
        // Return a tool call with usage above the compaction threshold so the
        // subagent triggers required mid-turn compaction right after the read.
        f.receive("Inspect note")
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"tool_calls":[{
                        "id":"c1","type":"function",
                        "function":{"name":"read","arguments":r#"{"path":"note"}"#}
                    }]}}],
                    "usage":{"prompt_tokens":199000,"completion_tokens":1000,"total_tokens":200000}
                })
                .to_string(),
            ))
            .unwrap();

        // First compaction attempt sets tool_choice: "none" and keeps tools,
        // but the model erroneously emits a tool call anyway.
        let (compact1, body1) = f.capture("CONTEXT CHECKPOINT COMPACTION");
        assert_eq!(body1["tool_choice"], "none");
        assert!(body1.get("tools").is_some());
        f.calls(compact1, &[("read", json!({"path":"note"}))]);

        // Second compaction attempt drops tools and flattens tool history.
        let mut compact2 = f
            .server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("tool-free compaction request");
        let body2: Value = serde_json::from_reader(compact2.as_reader()).unwrap();
        assert!(body2.get("tools").is_none());
        assert!(body2.get("tool_choice").is_none());
        let msgs2 = body2["messages"].as_array().unwrap();
        assert!(
            msgs2
                .iter()
                .all(|m| m.get("tool_calls").is_none() && m["role"] != "tool")
        );
        let serialized2 = body2["messages"].to_string();
        assert!(serialized2.contains("Tools are unavailable during compaction"));
        assert!(serialized2.contains("[Tool call: read]"));
        assert!(serialized2.contains("[Tool result: read]"));
        f.answer(compact2, "Reader summary");

        let (next, next_body) = f.capture("Reader summary");
        assert!(next_body["messages"].to_string().contains("Inspect note"));
        f.answer(next, "Subagent finished cleanly");
        assert!(f.wait().contains("Subagent finished cleanly"));
        wait_until_idle(&f.team, &[id]);
        assert_eq!(f.team.snapshot(1)[1].status, Status::Idle);
        f.team.close();
    }

    #[test]
    fn main_and_child_page_archived_rounds_on_both_protocols() {
        for chat in [true, false] {
            for child in [true, false] {
                // Allow a checkpoint and the 900-byte recall page, but not the 35 KB read.
                const HEADROOM: u64 = 1_500;
                let f = Fixture::configured(chat, json!({"default_output_tokens":1000}));
                let mut probe = Tools::new(f._dir.path()).unwrap();
                probe.member = Some(f.team.root());
                let client = f.team.0.state.lock().unwrap().client.clone();
                f.team
                    .configure(client.with_compaction_headroom(&probe, HEADROOM));
                let key = if chat { "messages" } else { "input" };
                let task = "Keep the public API unchanged";
                std::fs::write(
                    f._dir.path().join("large"),
                    "private observation line\n".repeat(1400),
                )
                .unwrap();
                let worker = if child {
                    f.team.spawn(0, "reader", task, None, None).unwrap();
                    None
                } else {
                    let team = f.team.clone();
                    Some(thread::spawn(move || {
                        let mut tools = Tools::new(&team.0.root).unwrap();
                        tools.member = Some(team.root());
                        let client = team.0.state.lock().unwrap().client.clone();
                        client
                            .turn(
                                &[Message::User {
                                    text: task.into(),
                                    images: vec![],
                                }],
                                &tools,
                                |_, _| Ok(()),
                                |_| Ok(()),
                            )
                            .unwrap()
                            .text
                    }))
                };
                let (request, initial) = f.capture(task);
                let request_limit = initial.to_string().len() + HEADROOM as usize * 4;
                f.calls(request, &[("read", json!({"path":"large"}))]);
                if !chat {
                    // A Responses provider can reject the remote trigger. The local
                    // handoff must still receive the original projected history.
                    let (probe, snapshot) = f.capture("Archived at event:2");
                    let input = snapshot[key].as_array().unwrap();
                    assert_eq!(input.last().unwrap()["type"], "compaction_trigger");
                    probe
                        .respond(
                            Response::from_string(
                                r#"{"error":{"message":"Unsupported compaction_trigger"}}"#,
                            )
                            .with_status_code(400),
                        )
                        .unwrap();
                }
                let (request, body) = f.capture("Archived at event:2");
                let items = body[key].as_array().unwrap();
                assert!(
                    items.last().unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .contains("CONTEXT CHECKPOINT COMPACTION")
                );
                let items = &items[..items.len() - 1];
                let tail = items.last().unwrap();
                assert_eq!(tail["role"], "user");
                assert!(
                    tail["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("<workspace_state kind=\"checkpoint\" through=\"event:")
                );
                let tool_result = &items[items.len() - 2];
                assert_eq!(
                    if chat {
                        &tool_result["tool_call_id"]
                    } else {
                        &tool_result["call_id"]
                    },
                    "0"
                );
                assert!(!body.to_string().contains("private observation line"));
                assert!(
                    body.to_string().len() <= request_limit,
                    "request is {} bytes",
                    body.to_string().len()
                );
                f.answer(request, "Retrieve event:2");
                f.calls(
                    f.receive("Retrieve event:2"),
                    &[("context_recall", json!({"ref":"event:2","limit":900}))],
                );
                let (request, body) = f.capture("private observation line");
                assert!(
                    !body[key]
                        .to_string()
                        .contains("CONTEXT CHECKPOINT COMPACTION")
                );
                assert!(body[key].to_string().contains(task));
                assert!(
                    body.to_string().len() <= request_limit,
                    "request is {} bytes",
                    body.to_string().len()
                );
                f.answer(request, "Recovered");
                if let Some(worker) = worker {
                    assert_eq!(worker.join().unwrap(), "Recovered");
                } else {
                    assert!(f.wait().contains("Recovered"));
                    f.team.spawn(0, "other", "Independent", None, None).unwrap();
                    f.calls(
                        f.receive("Independent"),
                        &[("context_recall", json!({"ref":"event:2"}))],
                    );
                    let (request, body) = f.capture("Unknown context event");
                    assert!(!body.to_string().contains("private observation line"));
                    f.answer(request, "Done");
                }
            }
        }
    }

    #[test]
    fn rejected_cache_hint_is_removed_without_changing_the_prefix() {
        for chat in [true, false] {
            let f = Fixture::configured(chat, json!({"capabilities":{"prompt_caching":"enabled"}}));
            f.team.spawn(0, "check", "Cache test", None, None).unwrap();
            let (req, mut body) = f.capture("Cache test");
            assert_eq!(
                body.as_object_mut().unwrap().remove("prompt_cache_key"),
                Some(json!("nexi-v1"))
            );
            req.respond(
                Response::from_string(
                    r#"{"error":{"param":"prompt_cache_key","message":"Unsupported parameter"}}"#,
                )
                .with_status_code(422),
            )
            .unwrap();
            let (req, retry) = f.capture("Cache test");
            assert_eq!(retry, body);
            f.answer(req, "Done");
            assert!(f.wait().contains("Done"));
        }
    }

    #[test]
    fn shared_prefix_and_append_only_history_on_the_wire() {
        for chat in [true, false] {
            for system in [true, false] {
                let f = Fixture::configured(
                    chat,
                    json!({
                        "capabilities":{"system_message":if system{"enabled"}else{"disabled"},"prompt_caching":"enabled"}
                    }),
                );
                let guide = f._dir.path().join("AGENTS.md");
                std::fs::write(&guide, "shared workspace rule").unwrap();
                let key = if chat { "messages" } else { "input" };
                let start = usize::from(chat && system);
                f.team
                    .spawn(0, "first", "Check changes", None, None)
                    .unwrap();
                let (req, first) = f.capture("Check changes");
                assert!(
                    first[key][start]["content"]
                        .as_str()
                        .unwrap()
                        .contains("shared workspace rule")
                );
                assert_eq!(
                    first.to_string().matches("shared workspace rule").count(),
                    1
                );
                std::fs::remove_file(guide).unwrap();
                assert_eq!(first["prompt_cache_key"], "nexi-v1");
                assert!(
                    first[key][start]["content"]
                        .as_str()
                        .unwrap()
                        .contains("supervisor/first. Your invoker is supervisor")
                );
                assert!(!first["tools"].to_string().contains("Nexi was launched"));
                // The tools field carries the shared prompt inside JSON strings.
                let quoted = serde_json::Value::from(INSTRUCTIONS).to_string();
                let escaped = &quoted[1..quoted.len() - 1];
                assert_eq!(first["tools"].to_string().contains(escaped), !system);
                f.team.send(Some(0), 1, "Team note").unwrap();
                f.calls(req, &[("list_agents", json!({}))]);
                let (req, round) = f.capture("Team note");
                let initial = first[key].as_array().unwrap();
                let previous = round[key].as_array().unwrap();
                assert!(previous.starts_with(initial));
                assert_eq!(previous.len(), initial.len() + 3);
                assert!(
                    previous.last().unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .contains("From supervisor · Team note")
                );
                f.answer(req, "Checked");
                assert!(f.wait().contains("Checked"));
                let mut chat_ui = Chat::default();
                chat_ui.team = Some(f.team.clone());
                chat_ui.input(b"/agents\r\rContinue\r");
                assert_eq!(f.team.count(), 1);
                let (req, next) = f.capture("Continue");
                let items = next[key].as_array().unwrap();
                assert!(items.starts_with(previous));
                // The deleted guide is announced once before the new user turn.
                assert_eq!(items.len(), previous.len() + 3);
                assert_eq!(
                    items[previous.len()],
                    json!({"role":"assistant","content":"Checked"})
                );
                assert!(
                    items[previous.len() + 1]["content"]
                        .as_str()
                        .unwrap()
                        .contains("no longer provides an AGENTS.md file")
                );
                assert_eq!(next["tools"], first["tools"]);
                f.answer(req, "Finished");
                assert!(f.wait().contains("Finished"));

                f.team
                    .spawn(0, "second", "Independent task", None, None)
                    .unwrap();
                let (req, second) = f.capture("Independent task");
                assert!(
                    second[key][start]["content"]
                        .as_str()
                        .unwrap()
                        .contains("shared workspace rule")
                );
                assert_eq!(first["tools"], second["tools"]);
                assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);
                assert_eq!(first["instructions"], second["instructions"]);
                assert_eq!(&second[key].as_array().unwrap()[..start], &initial[..start]);
                assert!(
                    second[key][start]["content"]
                        .as_str()
                        .unwrap()
                        .contains("supervisor/second. Your invoker is supervisor")
                );
                assert!(!second.to_string().contains("Team note"));
                if system {
                    let prompt = if chat {
                        &first[key][0]["content"]
                    } else {
                        &first["instructions"]
                    };
                    assert!(prompt.as_str().unwrap().contains(INSTRUCTIONS));
                    assert!(!prompt.as_str().unwrap().contains("Nexi was launched"));
                }
                f.answer(req, "Done");
            }
        }
    }

    #[test]
    fn background_mail_wakes_idle_worker_and_never_revives_stopped_workers() {
        let f = Fixture::new(true);
        let id = f.team.spawn(0, "worker", "Start work", None, None).unwrap();
        f.calls(
            f.receive("Start work"),
            &[("exec", json!({"command":"true", "background":true}))],
        );
        f.answer(f.receive("command_id"), "Waiting for command");
        assert!(f.wait().contains("Waiting for command"));
        wait_until_idle(&f.team, &[id]);

        let owner = "supervisor/worker";
        let registry = f.team.background();
        let command = &registry.list(owner)[0];
        registry
            .wait(owner, &command.id, Some(3000), &Default::default())
            .unwrap();
        let mut completions = registry.drain_completions();
        let (sender, message) = completions.pop().unwrap();
        assert_eq!(sender, owner);
        f.team.background_completed(&sender, message);
        let req = f.receive(&format!("Background command {} completed", command.id));
        assert!(!f.team.pending_mail());
        f.team
            .background_completed(owner, "Command C2 completed".into());
        f.answer(req, "Premature reply");
        f.answer(f.receive("Command C2 completed"), "Both done");
        wait_until_idle(&f.team, &[id]);
        let worker_log = f.team.snapshot(id)[id].log.clone();
        let premature_pos = worker_log
            .iter()
            .position(|line| line == "Premature reply")
            .unwrap_or_else(|| panic!("missing commentary in {worker_log:?}"));
        let done_pos = worker_log
            .iter()
            .position(|line| line == "Result · Both done")
            .unwrap_or_else(|| panic!("missing final result in {worker_log:?}"));
        assert!(premature_pos < done_pos, "{worker_log:?}");
        assert!(f.team.pending_mail());
        let mail = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(mail.completed && mail.text.contains("Both done"));
        assert!(!f.team.pending_mail());
        f.team.stop(id);
        f.team.background_completed(owner, "Late completion".into());
        assert_eq!(f.team.snapshot(id)[id].status, Status::Stopped);
        assert!(f.team.0.state.lock().unwrap().agents[id].inbox.is_empty());
    }

    #[test]
    fn idle_workers_report_live_commands_and_force_stop_cancels_them() {
        for subtree in [true, false] {
            let f = Fixture::new(true);
            let owner = "supervisor/worker";
            let id = f
                .team
                .spawn(0, "worker", "Run command", None, None)
                .unwrap();
            f.calls(
                f.receive("Run command"),
                &[("exec", json!({"command":"sleep 10", "background":true}))],
            );
            f.answer(f.receive("command_id"), "Launched");
            let notice = f.wait();
            let registry = f.team.background();
            let commands = registry.list(owner);
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].owner, owner);
            assert_eq!(commands[0].status, crate::commands::Status::Running);
            assert!(notice.contains(&commands[0].id) && notice.contains("sleep 10"));
            assert!(!f.team.pending_mail());
            if subtree {
                f.team.stop_subtree(0, owner).unwrap();
            } else {
                f.team.stop(id);
            }
            assert_eq!(
                registry.list(owner)[0].status,
                crate::commands::Status::Stopped
            );
            assert!(registry.drain_completions().is_empty());
        }
    }

    #[test]
    fn supervisor_pending_mail_tracks_live_agent_and_background_updates() {
        let f = Fixture::new(false);
        assert!(!f.team.pending_mail());

        f.team.send(None, 0, "Regular message").unwrap();
        assert!(f.team.pending_mail());
        let mail = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(mail.text.contains("Regular message"));
        assert!(!f.team.pending_mail());

        f.team
            .background_completed(ROOT_NAME, "Command C1 completed".into());
        assert!(f.team.pending_mail());
        let mail = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(mail.text.contains("Command C1 completed"));
        assert!(mail.summary.contains("background command"));
        assert!(!f.team.pending_mail());

        // Resumed entries have empty inbox_kinds and must not trigger a spurious wake turn.
        f.team.0.state.lock().unwrap().agents[0]
            .inbox
            .push("Resumed message".into());
        assert!(!f.team.pending_mail());
    }

    #[test]
    fn mail_lists_still_running_subagents_and_background_commands_without_altering_summary() {
        let f = Fixture::new(false);
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.agents.push(Agent::new("done".into(), Some(0)));
            s.agents.push(Agent::new("busy".into(), Some(0)));
        }
        let info = f
            .team
            .background()
            .run(
                ROOT_NAME,
                "sleep 10",
                f._dir.path(),
                true,
                None,
                Default::default(),
            )
            .unwrap();
        f.team.finish(1, Status::Idle, "Result · finished".into());
        let mail = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(mail.completed);
        assert_eq!(mail.summary, "supervisor/done");
        assert!(mail.text.contains("Still running"), "{}", mail.text);
        assert!(
            mail.text.contains("Active subagents: supervisor/busy"),
            "{}",
            mail.text
        );
        assert!(
            mail.text.contains("Running background commands:")
                && mail.text.contains(&info.id)
                && mail.text.contains("sleep 10"),
            "{}",
            mail.text
        );

        f.team.background().stop(ROOT_NAME, &info.id).unwrap();
        f.team.finish(2, Status::Idle, "Result · busy done".into());
        let _ = f.team.root().mail(false, false).unwrap();
        f.team.send(None, 0, "All quiet now").unwrap();
        let quiet = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(!quiet.text.contains("Still running"), "{}", quiet.text);
    }

    #[test]
    fn nested_delegation_peer_delivery_and_idle_followup() {
        for chat in [true, false] {
            let f = Fixture::new(chat);
            let key = if chat { "messages" } else { "input" };
            let root = f.team.root();
            let started = root
                .call("spawn_agent", &json!({"name":"lead","task":"Coordinate"}))
                .unwrap();
            assert_eq!(started, "Started agent supervisor/lead");
            f.calls(
                f.receive("Coordinate"),
                &[(
                    "spawn_agent",
                    json!({"name":"reviewer","task":"Check patch"}),
                )],
            );
            let mut reviewer = None;
            let mut lead_spawned = None;
            for _ in 0..2 {
                let mut req = f
                    .server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .expect("provider request");
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                assert_eq!(body["tools"].as_array().unwrap().len(), 16);
                let text = body[key].to_string();
                if text
                    .contains("You are supervisor/lead/reviewer. Your invoker is supervisor/lead.")
                    && text.contains("Check patch")
                {
                    reviewer = Some(req);
                } else if text.contains("Started agent supervisor/lead/reviewer") {
                    lead_spawned = Some(req);
                } else {
                    panic!("unexpected request: {body}");
                }
            }
            let reviewer = reviewer.expect("reviewer request");
            let lead_spawned = lead_spawned.expect("lead follow-up request");
            f.answer(lead_spawned, "Waiting for reviewer");
            let snap = f.team.snapshot(2);
            assert_eq!(snap[2].parent, Some(1));
            assert_eq!(snap[2].path, "supervisor/lead/reviewer");
            root.call("spawn_agent", &json!({"name":"qa","task":"Run tests"}))
                .unwrap();
            f.calls(
                f.receive("Run tests"),
                &[(
                    "send_message",
                    json!({"to":"supervisor/lead/reviewer","message":"Tests passed"}),
                )],
            );
            f.answer(
                f.receive("Delivered to supervisor/lead/reviewer"),
                "QA done",
            );
            assert!(f.wait().contains("From supervisor/qa · Result · QA done"));
            f.calls(reviewer, &[("list_agents", json!({}))]);
            f.answer(f.receive("From supervisor/qa · Tests passed"), "Reviewed");
            let lead = f.receive("From supervisor/lead/reviewer · Result · Reviewed");
            let delivered = root
                .call(
                    "send_message",
                    &json!({"to":"supervisor/lead","message":"Summarize"}),
                )
                .unwrap();
            assert_eq!(delivered, "Delivered to supervisor/lead");
            f.answer(lead, "Premature answer");
            f.calls(
                f.receive("From supervisor · Summarize"),
                &[("send_message", json!({"to":"supervisor","message":"Ready"}))],
            );
            let finish = f.receive("Delivered to supervisor");
            assert!(f.wait().contains("From supervisor/lead · Ready"));
            f.answer(finish, "All done");
            assert!(
                f.wait()
                    .contains("From supervisor/lead · Result · All done")
            );
            assert_eq!(f.team.snapshot(1)[1].status, Status::Idle);
            f.team.send(None, 1, "Follow up").unwrap();
            let follow = f.receive("Follow up");
            f.team.stop(1);
            assert!(f.wait().contains("From supervisor/lead · Stopped by user"));
            assert!(f.team.send(None, 1, "Too late").is_err());
            assert!(f.team.send(None, 123, "Unknown").is_err());
            f.calls(
                follow,
                &[(
                    "spawn_agent",
                    json!({"name":"late","task":"Must not start"}),
                )],
            );
            assert_eq!(f.team.count(), 3);

            let roster: Vec<Value> =
                serde_json::from_str(&root.call("list_agents", &json!({})).unwrap()).unwrap();
            assert_eq!(roster.len(), 4);
            for entry in &roster {
                assert!(entry.get("id").is_none(), "unexpected id field in {entry}");
            }
            assert_eq!(roster[0]["path"], "supervisor");
            assert!(roster[0]["parent"].is_null());
            assert!(roster[0]["model"].is_null());
            assert_eq!(roster[1]["path"], "supervisor/lead");
            assert_eq!(roster[1]["parent"], "supervisor");
            assert_eq!(roster[2]["path"], "supervisor/lead/reviewer");
            assert_eq!(roster[2]["parent"], "supervisor/lead");
            assert_eq!(roster[3]["path"], "supervisor/qa");
            assert_eq!(roster[3]["parent"], "supervisor");
            for id in 0..4 {
                let logs = f.team.snapshot(id)[id].log.join("\n");
                for legacy in ["#0", "#1", "#2", "#3"] {
                    assert!(
                        !logs.contains(legacy),
                        "agent {id} log contains {legacy}: {logs}"
                    );
                }
            }
            let root_logs = f.team.snapshot(0)[0].log.join("\n");
            assert!(root_logs.contains("Assigned supervisor/lead · Coordinate"));
            assert!(root_logs.contains("To supervisor/lead · Summarize"));
        }
    }

    #[test]
    fn sidebar_shows_agent_roster_and_running_count_excludes_other_statuses() {
        let f = Fixture::new(true);
        let mut chat = Chat::default();
        chat.team = Some(f.team.clone());
        let mut workspace = crate::chat::workspace::Workspace::new(f._dir.path().to_owned());
        workspace.tab = crate::chat::workspace::Tab::Agents;
        chat.workspace = Some(workspace);
        let mut renderer = Renderer::default();
        for (idx, status) in [
            Status::Running,
            Status::Waiting,
            Status::Idle,
            Status::Failed,
            Status::Stopped,
        ]
        .into_iter()
        .enumerate()
        {
            let mut agent = Agent::new(format!("worker-{idx}"), Some(0));
            agent.status = status;
            f.team.0.state.lock().unwrap().agents.push(agent);
        }
        chat.running_agents = f.team.running_count_if_changed().unwrap();
        assert_eq!(chat.running_agents, 1);
        let frame = renderer.render(&mut chat, (128, 24));
        assert!(frame.contains("Agents 6"));
        assert!(frame.contains("2 active · 6 total"));
        for id in 0..5 {
            assert!(frame.contains(&format!("worker-{id}")));
        }
        f.team.stop(1);
        chat.running_agents = f.team.running_count_if_changed().unwrap();
        assert_eq!(chat.running_agents, 0);
        let frame = renderer.render(&mut chat, (128, 24));
        assert!(frame.contains("1 active · 6 total"));
        assert!(frame.contains("Stopped"));
        assert_eq!(f.team.count(), 5);
    }

    #[test]
    fn large_team_batches_and_failure_delivery() {
        for chat in [true, false] {
            let f = Fixture::new(chat);
            f.team
                .spawn(0, "runner", "Inspect team", None, None)
                .unwrap();
            let mut calls = vec![("list_agents", json!({})); 20];
            calls.resize(40, ("list_models", json!({})));
            f.calls(f.receive("Inspect team"), &calls);
            let req = f.receive("supervisor/runner");
            req.respond(Response::from_string("Bad request").with_status_code(400))
                .unwrap();
            assert!(f.wait().contains("Failed · HTTP 400"));
            assert_eq!(f.team.snapshot(1)[1].status, Status::Failed);
            assert!(f.team.send(None, 1, "Follow up").is_err());
        }
    }

    #[test]
    fn commentary_stream_is_preserved_and_retry_removes_failed_stream() {
        let mut chat = Chat::default();
        chat.append_delta("Still working");
        chat.progress(Progress::Commentary("Still working".into()));
        chat.progress(Progress::Received("supervisor/worker".into()));
        chat.append_delta("Updated");
        chat.progress(Progress::Commentary("Updated".into()));
        assert_eq!(
            chat.messages,
            vec![
                ('●', "Still working".into()),
                ('◆', String::new()),
                ('●', "Updated".into()),
            ]
        );
        chat.append_delta("Partial");
        chat.progress(Progress::Retrying("Retry 1/3".into()));
        chat.append_delta("Recovered");
        assert_eq!(
            chat.messages,
            vec![
                ('●', "Still working".into()),
                ('◆', String::new()),
                ('●', "Updated".into()),
                ('●', "Recovered".into()),
            ]
        );
    }

    #[test]
    fn subagent_auto_wait_commits_commentary_before_child_completion() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let team = Team::new(client.clone(), dir.path().into());
        {
            let mut s = team.0.state.lock().unwrap();
            s.agents.push(Agent::new("lead".into(), Some(0)));
        }
        let lead_member = Member {
            team: team.clone(),
            id: 1,
        };
        lead_member
            .call("spawn_agent", &json!({"name": "worker", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");

        let (tx, rx) = std::sync::mpsc::channel();
        let worker_dir = dir.path().to_path_buf();
        let worker_member = lead_member.clone();
        let worker = std::thread::spawn(move || {
            let mut tools = Tools::new(&worker_dir).unwrap();
            tools.member = Some(worker_member.clone());
            let mut events = Vec::new();
            let reply = client
                .turn_with_usage(
                    &[Message::User {
                        text: "coordinate".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _, _| Ok(()),
                    |event| {
                        let _ = tx.send(format!("{event:?}"));
                        let _ = worker_member.record_progress(match &event {
                            Progress::Commentary(t) => Progress::Commentary(t.clone()),
                            _ => Progress::AnswerReady {
                                text: String::new(),
                                usage: crate::usage::Usage::default(),
                                estimate: crate::usage::Estimate::default(),
                            },
                        });
                        events.push(event);
                        Ok(())
                    },
                    |_, _, _| Ok(()),
                )
                .unwrap();
            (reply, events)
        });

        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("lead request");
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };

        let (req1, _) = receive();
        let status_text = "Waiting on child worker.";
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": status_text}}]})
        );
        req1.respond(Response::from_string(sse).with_header(
            tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
        ))
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(usize::MAX)[1].status != Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "expected auto-wait");
            std::thread::sleep(Duration::from_millis(5));
        }

        let mut seen = Vec::new();
        while let Ok(item) = rx.try_recv() {
            seen.push(item);
        }
        assert!(
            seen.iter()
                .any(|item| item == &format!("Commentary({status_text:?})")),
            "{seen:?}"
        );
        assert_eq!(
            team.snapshot(1)[1].log.last().map(String::as_str),
            Some(status_text)
        );

        child_req
            .respond(Response::from_string(
                json!({"choices": [{"message": {"content": "worker finished"}}]}).to_string(),
            ))
            .unwrap();

        let (req2, body2) = receive();
        let messages2 = body2["messages"].as_array().unwrap();
        let assistant_pos = messages2
            .iter()
            .position(|m| m["role"] == "assistant" && m["content"] == status_text)
            .unwrap_or_else(|| panic!("missing committed commentary in {body2}"));
        let mail_pos = messages2
            .iter()
            .position(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("worker finished"))
            })
            .unwrap_or_else(|| panic!("missing child mail in {body2}"));
        assert!(assistant_pos < mail_pos, "{body2}");

        req2.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "Lead done."}}]}).to_string(),
        ))
        .unwrap();

        let (reply, events) = worker.join().unwrap();
        team.close();
        assert_eq!(reply.text, "Lead done.");
        assert!(events.iter().any(|e| matches!(
            e, Progress::Completed(s) if s == "supervisor/lead/worker"
        )));
    }

    #[test]
    fn steer_during_subagent_auto_wait_does_not_duplicate_committed_commentary() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let team = Team::new(client.clone(), dir.path().into());
        {
            let mut s = team.0.state.lock().unwrap();
            s.agents.push(Agent::new("lead".into(), Some(0)));
        }
        let lead_member = Member {
            team: team.clone(),
            id: 1,
        };
        lead_member
            .call("spawn_agent", &json!({"name": "worker", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");

        let mut tools = Tools::new(dir.path()).unwrap();
        tools.member = Some(lead_member.clone());
        {
            let mut s = team.0.state.lock().unwrap();
            s.agents[1].cancel = tools.cancel.clone();
            s.agents[1].steers = tools.steers.clone();
        }
        let steers = tools.steers.clone();
        let intermediate_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = intermediate_calls.clone();

        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = client
                .turn_with_usage(
                    &[Message::User {
                        text: "go".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                    |kind, _, _| {
                        if kind == crate::usage::RequestKind::Conversation {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });

        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("lead request");
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };

        let (req1, _) = receive();
        req1.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "Waiting on worker."}}]}).to_string(),
        ))
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(usize::MAX)[1].status != Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "expected auto-wait");
            std::thread::sleep(Duration::from_millis(5));
        }

        steers
            .lock()
            .unwrap()
            .pending
            .push(crate::llm::tools::Steer {
                id: 42,
                prompt: crate::chat::Prompt {
                    text: "Also check docs".into(),
                    images: vec![],
                },
            });
        team.wake();

        let (req2, body2) = receive();
        let assistant_count = body2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant" && m["content"] == "Waiting on worker.")
            .count();
        assert_eq!(assistant_count, 1, "{body2}");
        assert!(
            body2["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == "Also check docs"),
            "{body2}"
        );

        child_req
            .respond(Response::from_string(
                json!({"choices": [{"message": {"content": "worker ok"}}]}).to_string(),
            ))
            .unwrap();
        req2.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "Checked docs too."}}]}).to_string(),
        ))
        .unwrap();

        let (req3, _) = receive();
        req3.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "All set."}}]}).to_string(),
        ))
        .unwrap();

        let (reply, events) = worker.join().unwrap();
        team.close();
        assert_eq!(reply.text, "All set.");
        assert_eq!(
            intermediate_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "{events:?}"
        );
        let commentary_count = events
            .iter()
            .filter(|e| matches!(e, Progress::Commentary(t) if t == "Waiting on worker."))
            .count();
        assert_eq!(commentary_count, 1, "{events:?}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Progress::Steered { reply: None, ids } if ids == &[42])),
            "{events:?}"
        );
    }

    #[test]
    fn cancel_during_subagent_auto_wait_keeps_committed_commentary_and_usage() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let team = Team::new(client.clone(), dir.path().into());
        {
            let mut s = team.0.state.lock().unwrap();
            s.agents.push(Agent::new("lead".into(), Some(0)));
        }
        let lead_member = Member {
            team: team.clone(),
            id: 1,
        };
        lead_member
            .call("spawn_agent", &json!({"name": "worker", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");

        let mut tools = Tools::new(dir.path()).unwrap();
        tools.member = Some(lead_member);
        let cancel = tools.cancel.clone();
        {
            let mut s = team.0.state.lock().unwrap();
            s.agents[1].cancel = cancel.clone();
        }
        let intermediate_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = intermediate_calls.clone();

        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_client = client.clone();
        let worker = std::thread::spawn(move || {
            let err = client
                .turn_with_usage(
                    &[Message::User {
                        text: "start".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _, _| Ok(()),
                    |_| Ok(()),
                    |kind, _, _| {
                        if kind == crate::usage::RequestKind::Conversation {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        Ok(())
                    },
                )
                .err()
                .unwrap();
            resume_rx.recv().unwrap();
            let follow_up = worker_client
                .turn(
                    &[Message::User {
                        text: "continue".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _| Ok(()),
                    |_| Ok(()),
                )
                .unwrap();
            (err, follow_up)
        });

        let mut req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("lead request");
        let _ = serde_json::from_reader::<_, Value>(req1.as_reader()).unwrap();
        req1.respond(Response::from_string(
            json!({
                "choices": [{"message": {"content": "Still waiting for worker."}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            })
            .to_string(),
        ))
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(usize::MAX)[1].status != Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "expected auto-wait");
            std::thread::sleep(Duration::from_millis(5));
        }

        cancel.store(true, std::sync::atomic::Ordering::Release);
        team.wake();

        // Finish the child and resume the same Tools context to confirm the
        // committed commentary was not rolled back.
        child_req
            .respond(Response::from_string(
                json!({"choices": [{"message": {"content": "child finished"}}]}).to_string(),
            ))
            .unwrap();
        wait_until_idle(&team, &[2]);
        cancel.store(false, std::sync::atomic::Ordering::Release);
        resume_tx.send(()).unwrap();

        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("follow-up request");
        let body2: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert!(
            body2["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"] == "Still waiting for worker."),
            "{body2}"
        );
        req2.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "resumed"}}]}).to_string(),
        ))
        .unwrap();

        let (err, follow_up) = worker.join().unwrap();
        team.close();
        assert_eq!(err.to_string(), "Stopped by user");
        assert_eq!(follow_up.text, "resumed");
        assert_eq!(
            intermediate_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn panel_handles_split_keys_multilingual_paste_and_resize_while_busy() {
        for (open, down, escape) in [
            ("\x14", "\x1b[B", "\x1b"),
            ("\x1b[116;5u", "\x1b[57353u", "\x1b[27u"),
            ("\x1b[27;5;116~", "\x1bOB", "\x1b[27;1;27~"),
        ] {
            let f = Fixture::new(true);
            let mut chat = Chat::default();
            chat.team = Some(f.team.clone());
            chat.waiting = true;
            chat.input(b"/agents\r");
            assert!(chat.panel.is_some());
            chat.input(b"n\x1b[200~Review\x1b[201~\r");
            assert_eq!(f.team.count(), 0);
            f.team
                .root()
                .call("spawn_agent", &json!({"name":"reviewer","task":"Review"}))
                .unwrap();
            let first = f.receive("Review");
            assert!(
                f.team
                    .spawn(0, "Test\x1b[2J", "Second", None, None)
                    .is_err()
            );
            f.team.spawn(0, "qa", "Second", None, None).unwrap();
            let second = f.receive("Second");
            f.team.0.state.lock().unwrap().agents[2]
                .log
                .push("Probe\x1b[2J".into());

            for b in down.bytes() {
                chat.input(&[b]);
            }
            chat.input("m\x1b[200~Hai 界\nOK\x1b[201~".as_bytes());
            assert_eq!(chat.panel.as_ref().unwrap().text, "Hai 界\nOK");

            let mut renderer = Renderer::default();
            let prompt_frame = renderer.render(&mut chat, (100, 20));
            assert!(prompt_frame.contains("To supervisor/qa › "));
            assert!(!prompt_frame.contains("To #2"));

            chat.input(b"\r");
            for size in [(100, 20), (40, 15), (20, 7), (9, 3), (82, 22)] {
                let frame = renderer.render(&mut chat, size);
                assert!(!frame.contains("Probe\x1b[2J"));
                assert!(!frame.contains("› #2"));
                assert!(!frame.contains("From Main"));
                if size.0 >= 40 {
                    assert!(frame.contains("From User"));
                    assert!(frame.contains("Hai 界"));
                    assert!(frame.contains("From supervisor"));
                    assert!(frame.contains("supervisor/qa · From supervisor"));
                    assert!(frame.contains("› qa"));
                }
            }
            assert!(
                f.team.snapshot(2)[2]
                    .log
                    .iter()
                    .any(|line| line.contains("From User · Hai 界"))
            );
            chat.input(b"x");
            let stop_frame = renderer.render(&mut chat, (100, 20));
            assert!(stop_frame.contains("Stop supervisor/qa?"));
            assert!(!stop_frame.contains("Stop agent #2"));
            chat.input(b"y");
            assert_eq!(f.team.snapshot(2)[2].status, Status::Stopped);
            chat.input(escape.as_bytes());
            chat.expire_escape();
            assert!(chat.panel.is_none());
            chat.input(b"draft");
            for b in open.bytes() {
                chat.input(&[b]);
            }
            assert!(chat.panel.is_some());
            chat.input(escape.as_bytes());
            chat.expire_escape();
            assert_eq!(chat.draft, "draft");
            assert!(chat.input(b"\x03"));
            assert!(!chat.input(b"\x04"));
            f.answer(first, "OK");
            f.answer(second, "OK");
        }

        // Legacy attached agent names containing ANSI escapes are normalized before rendering.
        let f = Fixture::new(true);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            json!([
                {"name":"Main","parent":null,"status":"Running","log":[],"inbox":[],"draft":""},
                {"name":"Test\x1b[2J","parent":0,"status":"Idle","log":[],"inbox":[],"draft":""}
            ])
            .to_string(),
        )
        .unwrap();
        let client = f.team.0.state.lock().unwrap().client.clone();
        let legacy_team = Team::new(client, root.into());
        legacy_team
            .attach(&dir, &mut Tools::new(root).unwrap())
            .unwrap();
        let mut chat = Chat::default();
        chat.team = Some(legacy_team.clone());
        chat.input(b"/agents\r");
        let mut renderer = Renderer::default();
        let frame = renderer.render(&mut chat, (100, 20));
        assert!(!frame.contains("Test\x1b"));
        assert!(frame.contains("› test"));
        assert!(frame.contains("supervisor/test · From supervisor"));
        legacy_team.close();
    }

    #[test]
    fn strict_name_validation_and_sibling_uniqueness() {
        let f = Fixture::new(true);
        let max_len_name = "a".repeat(MAX_NAME_LEN);
        let too_long_name = "a".repeat(MAX_NAME_LEN + 1);
        for valid in ["a", "1", "tool_researcher", "worker-2", &max_len_name] {
            assert!(validate_agent_name(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "   ",
            &too_long_name,
            "Lead",
            "-a",
            "a-",
            "_a",
            "a_",
            "-",
            "_",
            "my agent",
            " worker",
            "worker ",
            ".",
            "..",
            "a.b",
            "Test\x1b[2J",
            "a\nb",
            "café",
            "supervisor",
            "user",
            "all",
            "main",
            "host",
            "self",
            "parent",
        ] {
            assert!(validate_agent_name(invalid).is_err(), "{invalid:?}");
        }
        let long_path = format!("supervisor/{}", "a".repeat(MAX_NAME_LEN + 5));
        for with_slash in ["a/b", "supervisor/worker", &long_path] {
            let err = validate_agent_name(with_slash).unwrap_err().to_string();
            assert!(
                err.contains("short") && err.contains("path"),
                "unexpected slash error for {with_slash}: {err}"
            );
        }
        assert!(f.team.spawn(0, "valid", "   ", None, None).is_err());

        for (idx, status) in [
            Status::Running,
            Status::Waiting,
            Status::Idle,
            Status::Failed,
            Status::Stopped,
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("dup-{idx}");
            let mut agent = Agent::new(name.clone(), Some(0));
            agent.status = status;
            f.team.0.state.lock().unwrap().agents.push(agent);
            assert!(
                f.team.spawn(0, &name, "duplicate", None, None).is_err(),
                "expected duplicate rejection for status {status:?}"
            );
        }

        // Same leaf name is allowed under distinct parents.
        let (parent_a, parent_b) = {
            let mut s = f.team.0.state.lock().unwrap();
            let a = s.agents.len();
            let mut agent_a = Agent::new("branch_a".into(), Some(0));
            agent_a.status = Status::Idle;
            s.agents.push(agent_a);
            let b = s.agents.len();
            let mut agent_b = Agent::new("branch_b".into(), Some(0));
            agent_b.status = Status::Idle;
            s.agents.push(agent_b);
            (a, b)
        };
        let wa = f
            .team
            .spawn(parent_a, "worker", "task a", None, None)
            .unwrap();
        let wb = f
            .team
            .spawn(parent_b, "worker", "task b", None, None)
            .unwrap();
        let wr = f.team.spawn(0, "worker", "task root", None, None).unwrap();
        assert!(f.team.spawn(parent_a, "worker", "dup", None, None).is_err());
        let snap = f.team.snapshot(usize::MAX);
        assert_eq!(snap[wa].path, "supervisor/branch_a/worker");
        assert_eq!(snap[wb].path, "supervisor/branch_b/worker");
        assert_eq!(snap[wr].path, "supervisor/worker");
        for _ in 0..3 {
            let req = f
                .server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("worker request");
            f.answer(req, "ok");
        }
        wait_until_idle(&f.team, &[wa, wb, wr]);
    }

    #[test]
    fn send_message_rejects_legacy_ids_unknown_paths_and_self_send() {
        let f = Fixture::new(true);
        let root = f.team.root();
        let worker_id = f.team.spawn(0, "worker", "hello", None, None).unwrap();
        assert_eq!(worker_id, 1);

        let err = root
            .call("send_message", &json!({"to": "#1", "message": "hi"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("path") && err.contains("list_agents"), "{err}");
        for bad_to in [
            "#0",
            "worker",
            "Main",
            "supervisor/missing",
            "supervisor/worker/",
            "supervisor//worker",
            "",
            "   ",
        ] {
            assert!(
                root.call("send_message", &json!({"to": bad_to, "message": "hi"}))
                    .is_err(),
                "{bad_to:?}"
            );
        }
        assert!(
            root.call("send_message", &json!({"agent_id": 1, "message": "hi"}))
                .is_err()
        );
        assert!(
            root.call("send_message", &json!({"to": 1, "message": "hi"}))
                .is_err()
        );
        assert!(
            root.call(
                "send_message",
                &json!({"to": "supervisor", "message": "hi"})
            )
            .is_err()
        );
        assert!(f.team.send(Some(1), 1, "hi").is_err());

        f.answer(f.receive("hello"), "ok");
        wait_until_idle(&f.team, &[1]);

        let delivered = root
            .call(
                "send_message",
                &json!({"to": "  supervisor/worker  ", "message": "ping"}),
            )
            .unwrap();
        assert_eq!(delivered, "Delivered to supervisor/worker");
        f.answer(f.receive("From supervisor · ping"), "pong");
        wait_until_idle(&f.team, &[1]);
        for id in 0..2 {
            let logs = f.team.snapshot(id)[id].log.join("\n");
            assert!(!logs.contains("#0") && !logs.contains("#1"), "{logs}");
        }
    }

    #[test]
    fn legacy_attach_normalizes_deterministically_is_idempotent_and_preserves_dirty() {
        let f = Fixture::new(true);
        let root = f._dir.path();
        let dir = crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        let entry = |name: &str, parent: Option<usize>, status: &str, model: Option<&str>| {
            let mut obj = json!({
                "name": name,
                "parent": parent,
                "status": status,
                "log": [],
                "inbox": [],
                "draft": "",
            });
            if let Some(m) = model {
                obj["model"] = json!(m);
            }
            obj
        };
        let trail_hyphen = format!("{}-zz", "a".repeat(23));
        let stem_sep = format!("{}_cd", "b".repeat(21));
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            Value::Array(vec![
                entry("Main", None, "Running", Some("old/root")),
                entry("Test\x1b[2J", Some(0), "Idle", None),
                entry("Red\x1b]0;title\x07\x1bM", Some(0), "Idle", None),
                entry("My  Cool/Agent!", Some(0), "Idle", None),
                entry("Main", Some(0), "Idle", None),
                entry("Supervisor", Some(0), "Idle", None),
                entry("___---", Some(0), "Idle", None),
                entry("abcdefghijklmnopqrstuvwxyz0123", Some(0), "Idle", None),
                entry("abcdefghijklmnopqrstuvwxyz9999", Some(0), "Idle", None),
                entry(&trail_hyphen, Some(0), "Idle", None),
                entry("Test", Some(0), "Idle", None),
                entry("Test", Some(1), "Idle", None),
                entry("OscSt\x1b]0;x\x1b\\End", Some(0), "Idle", None),
                entry("Worker", Some(0), "Stopped", Some("removed/model")),
                entry(&stem_sep, Some(0), "Idle", None),
                entry(&stem_sep, Some(0), "Idle", None),
            ])
            .to_string(),
        )
        .unwrap();

        let client = f.team.0.state.lock().unwrap().client.clone();
        let team = Team::new(client.clone(), root.into());
        assert!(team.running_count_if_changed().is_some());
        team.attach(&dir, &mut Tools::new(root).unwrap()).unwrap();
        assert!(team.running_count_if_changed().is_none());

        let expected_names = vec![
            "supervisor".to_owned(),
            "test".to_owned(),
            "red".to_owned(),
            "my_cool_agent".to_owned(),
            "agent".to_owned(),
            "agent-2".to_owned(),
            "agent-3".to_owned(),
            "abcdefghijklmnopqrstuvwx".to_owned(),
            "abcdefghijklmnopqrstuv-2".to_owned(),
            "a".repeat(23),
            "test-2".to_owned(),
            "test".to_owned(),
            "oscstend".to_owned(),
            "worker".to_owned(),
            stem_sep,
            format!("{}-2", "b".repeat(21)),
        ];
        let snap = team.snapshot(usize::MAX);
        let actual_names: Vec<_> = snap.iter().map(|a| a.name.clone()).collect();
        assert_eq!(actual_names, expected_names);
        assert_eq!(snap[0].path, "supervisor");
        assert!(snap[0].model.is_none());
        assert_eq!(snap[11].path, "supervisor/test/test");
        assert_eq!(snap[13].model.as_deref(), Some("removed/model"));
        for agent in snap.iter().skip(1) {
            assert!(validate_agent_name(&agent.name).is_ok(), "{}", agent.name);
        }

        team.save(true).unwrap();
        team.close();

        let reloaded = Team::new(client, root.into());
        assert!(reloaded.running_count_if_changed().is_some());
        reloaded
            .attach(&dir, &mut Tools::new(root).unwrap())
            .unwrap();
        assert!(reloaded.running_count_if_changed().is_none());
        let reloaded_snap = reloaded.snapshot(usize::MAX);
        let reloaded_paths: Vec<_> = reloaded_snap.iter().map(|a| a.path.clone()).collect();
        let original_paths: Vec<_> = snap.iter().map(|a| a.path.clone()).collect();
        assert_eq!(reloaded_paths, original_paths);
        reloaded.close();
    }

    #[test]
    fn resumed_agent_with_removed_or_disabled_model_fails_lazily_on_wake() {
        let dir_tmp = tempfile::tempdir().unwrap();
        let root = dir_tmp.path();
        let server1 = Server::http("127.0.0.1:0").unwrap();
        let mut p1 = chat_provider(&server1, &["m1", "disabled"]);
        p1.settings.insert(
            "disabled".into(),
            ModelSettings {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let mut badhdr = chat_provider(&server1, &["m1"]);
        badhdr.headers.insert("bad header".into(), "value".into());
        let config = Config {
            default_model: "p1/m1".into(),
            providers: BTreeMap::from([("p1".into(), p1), ("badhdr".into(), badhdr)]),
            ..Config::default()
        }
        .with_efforts();
        let client1 = Llm::with_config(&config.providers["p1"], "m1", &config).unwrap();
        let session_dir =
            crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive());
        std::fs::write(
            session_dir.writable_path().unwrap().join("agents.json"),
            json!([
                {"name":"supervisor","parent":null,"status":"Running","log":[],"inbox":[],"draft":""},
                {"name":"gone","parent":0,"status":"Idle","model":"p1/missing","log":[],"inbox":[],"draft":""},
                {"name":"off","parent":0,"status":"Idle","model":"p1/disabled","log":[],"inbox":[],"draft":""},
                {"name":"badhdr","parent":0,"status":"Idle","model":"badhdr/m1","log":[],"inbox":[],"draft":""}
            ])
            .to_string(),
        )
        .unwrap();

        let team = Team::new(client1.clone(), root.into());
        team.configure_runtime(Arc::new(config), "p1/m1".into(), client1);
        team.attach(&session_dir, &mut Tools::new(root).unwrap())
            .unwrap();
        let snap = team.snapshot(usize::MAX);
        assert_eq!(snap[1].status, Status::Idle);
        assert_eq!(snap[2].status, Status::Idle);
        assert_eq!(snap[3].status, Status::Idle);

        team.send(None, 1, "wake gone").unwrap();
        let gone_notice = wait_mail(&team);
        assert!(
            gone_notice.contains("From supervisor/gone · Failed · "),
            "{gone_notice}"
        );
        assert_eq!(team.snapshot(1)[1].status, Status::Failed);

        team.send(None, 2, "wake off").unwrap();
        let off_notice = wait_mail(&team);
        assert!(
            off_notice.contains("From supervisor/off · Failed · "),
            "{off_notice}"
        );
        assert_eq!(team.snapshot(2)[2].status, Status::Failed);

        team.send(None, 3, "wake badhdr").unwrap();
        let badhdr_notice = wait_mail(&team);
        assert!(
            badhdr_notice
                .split_once("From supervisor/badhdr · Failed · Invalid header name: bad header: ")
                .is_some_and(|(_, cause)| !cause.trim().is_empty()),
            "{badhdr_notice}"
        );
        assert_eq!(team.snapshot(3)[3].status, Status::Failed);
        assert!(server1.try_recv().unwrap().is_none());
        team.close();
    }

    #[test]
    fn model_listing_inheritance_routing_caching_and_invalidation() {
        const UNSET_ENV: &str = "NEXI_TEST_UNSET_TEAM_MODEL_KEY_4C8E1A";
        assert!(std::env::var_os(UNSET_ENV).is_none());

        let dir = tempfile::tempdir().unwrap();
        let server1 = Server::http("127.0.0.1:0").unwrap();
        let server2 = Server::http("127.0.0.1:0").unwrap();
        let server3 = Server::http("127.0.0.1:0").unwrap();

        let mut p1 = chat_provider(&server1, &["m1", "shared", "disabled_m"]);
        p1.api_key = Some("secret-inline-key".into());
        p1.settings.insert(
            "disabled_m".into(),
            ModelSettings {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let p2 = chat_provider(&server2, &["m2", "shared"]);
        let p3 = chat_provider(&server3, &["m3"]);
        let mut noauth = chat_provider(&server1, &["locked"]);
        noauth.api_key_env = Some(UNSET_ENV.into());

        let config = Config {
            default_model: "p1/m1".into(),
            providers: BTreeMap::from([
                ("noauth".into(), noauth),
                ("p1".into(), p1),
                ("p2".into(), p2),
                ("p3".into(), p3),
            ]),
            ..Config::default()
        }
        .with_efforts();
        let client1 = Llm::with_config(&config.providers["p1"], "m1", &config).unwrap();
        let client3 = Llm::with_config(&config.providers["p3"], "m3", &config).unwrap();

        let team = Team::new(client1.clone(), dir.path().into());
        let root = team.root();

        assert_eq!(root.call("list_models", &json!({})).unwrap(), "[]");
        for bad_arg in [json!("p1/m1"), json!(""), json!("   "), json!(42)] {
            assert!(
                root.call(
                    "spawn_agent",
                    &json!({"name": "x", "task": "t", "model": bad_arg})
                )
                .is_err(),
                "{bad_arg}"
            );
        }
        assert_eq!(team.count(), 0);

        team.configure_runtime(Arc::new(config.clone()), "p1/m1".into(), client1.clone());
        let gen1 = team.0.state.lock().unwrap().config_gen;

        let raw_models = root.call("list_models", &json!({})).unwrap();
        assert!(!raw_models.contains("secret-inline-key"));
        let models: Vec<Value> = serde_json::from_str(&raw_models).unwrap();
        assert!(!models.iter().any(|m| m["id"] == "p1/disabled_m"));
        let entry = |id: &str| models.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(entry("p1/m1")["current"], true);
        assert_eq!(entry("p1/m1")["available"], true);
        assert_eq!(entry("p2/m2")["current"], false);
        assert_eq!(entry("noauth/locked")["available"], false);

        for bad in [
            "unknown/model",
            "p1/disabled_m",
            "shared",
            "noauth/locked",
            "",
        ] {
            assert!(
                root.call(
                    "spawn_agent",
                    &json!({"name": "bad", "task": "t", "model": bad})
                )
                .is_err(),
                "{bad}"
            );
        }
        assert_eq!(team.count(), 0);

        let out_a = root
            .call(
                "spawn_agent",
                &json!({"name": "a", "task": "task a", "model": "m2"}),
            )
            .unwrap();
        assert_eq!(out_a, "Started agent supervisor/a (p2/m2)");
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.clients.len(), 1);
            assert!(s.clients.contains_key("p2/m2"));
        }
        let (req_a, body_a) = recv_chat(&server2, "task a");
        assert_eq!(body_a["model"], "m2");
        reply_chat(req_a, "a done");
        wait_until_idle(&team, &[1]);

        let agent_a = Member {
            team: team.clone(),
            id: 1,
        };
        let a_models: Vec<Value> =
            serde_json::from_str(&agent_a.call("list_models", &json!({})).unwrap()).unwrap();
        assert_eq!(
            a_models.iter().find(|m| m["id"] == "p2/m2").unwrap()["current"],
            true
        );
        assert_eq!(
            a_models.iter().find(|m| m["id"] == "p1/m1").unwrap()["current"],
            false
        );

        let out_b = agent_a
            .call(
                "spawn_agent",
                &json!({"name": "b", "task": "task b", "model": null}),
            )
            .unwrap();
        assert_eq!(out_b, "Started agent supervisor/a/b (p2/m2)");
        let (req_b, body_b) = recv_chat(&server2, "task b");
        assert_eq!(body_b["model"], "m2");
        reply_chat(req_b, "b done");
        let (req_a_notify, _) = recv_chat(&server2, "From supervisor/a/b · Result · b done");
        reply_chat(req_a_notify, "a noted");
        wait_until_idle(&team, &[1, 2]);
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.agents[1].model.as_deref(), Some("p2/m2"));
            assert!(s.agents[2].model.is_none());
        }

        // Verify the cached client is reused without rebuilding until invalidated.
        let mut broken = config.clone();
        broken.providers.get_mut("p2").unwrap().api_key_env = Some(UNSET_ENV.into());
        team.0.state.lock().unwrap().config = Some(Arc::new(broken));
        team.send(None, 1, "a cached turn").unwrap();
        let (req_a_cached, _) = recv_chat(&server2, "a cached turn");
        reply_chat(req_a_cached, "a cached ok");
        wait_until_idle(&team, &[1]);
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.config_gen, gen1);
            assert_eq!(s.clients.len(), 1);
        }

        let out_c = root
            .call("spawn_agent", &json!({"name": "c", "task": "task c"}))
            .unwrap();
        assert_eq!(out_c, "Started agent supervisor/c (p1/m1)");
        let (req_c, body_c) = recv_chat(&server1, "task c");
        assert_eq!(body_c["model"], "m1");
        reply_chat(req_c, "c done");
        wait_until_idle(&team, &[3]);
        assert!(server3.try_recv().unwrap().is_none());

        // Switching supervisor to p3/m3 invalidates cache and marks the UI snapshot dirty
        // without bumping the workspace observation revision; b stays on p2/m2, c moves to p3/m3.
        let _ = team.running_count_if_changed();
        let rev_before = team.0.revision.load(std::sync::atomic::Ordering::SeqCst);
        team.configure_runtime(Arc::new(config.clone()), "p3/m3".into(), client3.clone());
        assert_eq!(team.running_count_if_changed(), Some(0));
        assert_eq!(
            team.0.revision.load(std::sync::atomic::Ordering::SeqCst),
            rev_before
        );
        // Re-applying the same active_model keeps the UI clean.
        team.configure_runtime(Arc::new(config), "p3/m3".into(), client3);
        assert_eq!(team.running_count_if_changed(), None);
        let gen2 = {
            let s = team.0.state.lock().unwrap();
            assert!(s.clients.is_empty());
            assert!(s.config_gen > gen1);
            s.config_gen
        };
        let snap = team.snapshot(usize::MAX);
        assert_eq!(snap[0].model.as_deref(), Some("p3/m3"));
        assert_eq!(snap[1].model.as_deref(), Some("p2/m2"));
        assert_eq!(snap[2].model.as_deref(), Some("p2/m2"));
        assert_eq!(snap[3].model.as_deref(), Some("p3/m3"));

        team.send(None, 2, "b after switch").unwrap();
        let (req_b2, body_b2) = recv_chat(&server2, "b after switch");
        assert_eq!(body_b2["model"], "m2");
        reply_chat(req_b2, "b still p2");
        let (req_a_notify2, _) = recv_chat(&server2, "From supervisor/a/b · Result · b still p2");
        reply_chat(req_a_notify2, "a noted again");
        wait_until_idle(&team, &[1, 2]);
        assert!(team.0.state.lock().unwrap().clients.contains_key("p2/m2"));

        team.send(None, 3, "c after switch").unwrap();
        let (req_c2, body_c2) = recv_chat(&server3, "c after switch");
        assert_eq!(body_c2["model"], "m3");
        reply_chat(req_c2, "c now p3");
        wait_until_idle(&team, &[3]);

        // Explicit override matching active_model clones State.client directly without caching.
        let out_d = root
            .call(
                "spawn_agent",
                &json!({"name": "d", "task": "task d", "model": "p3/m3"}),
            )
            .unwrap();
        assert_eq!(out_d, "Started agent supervisor/d (p3/m3)");
        assert!(!team.0.state.lock().unwrap().clients.contains_key("p3/m3"));
        let (req_d, _) = recv_chat(&server3, "task d");
        reply_chat(req_d, "d done");
        wait_until_idle(&team, &[4]);

        team.configure(client1);
        {
            let s = team.0.state.lock().unwrap();
            assert!(s.clients.is_empty());
            assert!(s.config_gen > gen2);
        }
        team.close();
    }

    #[test]
    fn configured_subagent_model_removes_inherit_guidance_from_prompt_and_schema() {
        assert_eq!(instructions_for(None), INSTRUCTIONS);
        assert_eq!(definitions(), definitions_for(None));
        assert!(INSTRUCTIONS.contains("inherit your current model and effort"));

        let defaults = SubagentDefaults {
            model: Some("p2/m2".into()),
            effort: None,
        };
        let configured = instructions_for(Some(&defaults));
        assert!(
            configured.contains("use the configured subagent model p2/m2 and its default effort"),
            "{configured}"
        );
        assert!(!configured.contains("inherit"), "{configured}");
        assert!(configured.contains("Never set model or effort unilaterally"));
        assert_eq!(configured.lines().count(), INSTRUCTIONS.lines().count());

        let defs = definitions_for(Some(&defaults));
        let spawn = &defs[0];
        let spawn_desc = spawn["description"].as_str().unwrap();
        let model_desc = spawn["parameters"]["properties"]["model"]["description"]
            .as_str()
            .unwrap();
        let effort_desc = spawn["parameters"]["properties"]["effort"]["description"]
            .as_str()
            .unwrap();
        for text in [spawn_desc, model_desc] {
            assert!(text.contains("p2/m2"), "{text}");
        }
        for text in [spawn_desc, model_desc, effort_desc] {
            assert!(!text.contains("inherit"), "{text}");
        }
        assert!(spawn_desc.contains("configured subagent model p2/m2"));
        assert!(model_desc.contains("configured subagent model (p2/m2)"));
        assert!(effort_desc.contains("configured subagent model"));
        assert_eq!(defs[1], definitions()[1]);
    }

    #[test]
    fn subagent_model_config_applies_to_spawn_and_falls_back_to_inherit() {
        let dir = tempfile::tempdir().unwrap();
        let server1 = Server::http("127.0.0.1:0").unwrap();
        let server2 = Server::http("127.0.0.1:0").unwrap();
        let base1 = format!("http://{}/v1", server1.server_addr());
        let base2 = format!("http://{}/v1", server2.server_addr());
        let config = toml::from_str::<Config>(&format!(
            r#"
default_model = "p1/m1"
subagent_model = "p2/m2"

[providers.p1]
api = "chat-completions"
base_url = "{base1}"
models = ["m1"]

[providers.p1.settings.m1]
thinking.default_effort = "high"

[providers.p2]
api = "chat-completions"
base_url = "{base2}"
models = ["m2"]

[providers.p2.settings.m2]
thinking.default_effort = "low"
"#
        ))
        .unwrap()
        .with_efforts();
        let client1 = Llm::with_config(&config.providers["p1"], "m1", &config).unwrap();
        let team = Team::new(client1.clone(), dir.path().into());
        team.configure_runtime(Arc::new(config.clone()), "p1/m1".into(), client1);
        let root = team.root();

        // The team resolves the configured subagent default for shared prompts.
        let defaults = root.subagent_defaults();
        assert_eq!(defaults.model.as_deref(), Some("p2/m2"));
        assert!(
            instructions_for(Some(&defaults)).contains("use the configured subagent model p2/m2")
        );

        // Omitting model and effort uses the configured model and its default effort.
        let out = root
            .call("spawn_agent", &json!({"name": "a", "task": "task a"}))
            .unwrap();
        assert_eq!(out, "Started agent supervisor/a (p2/m2 · low)");
        let (req_a, body_a) = recv_chat(&server2, "task a");
        assert_eq!(body_a["model"], "m2");
        assert_eq!(body_a["reasoning_effort"], "low");

        // Nested delegation that omits model also uses the configured model.
        let nested = team.spawn(1, "nested", "task nested", None, None).unwrap();
        assert_eq!(nested, 2);
        let snap = team.snapshot(usize::MAX);
        assert_eq!(snap[nested].model.as_deref(), Some("p2/m2"));
        assert_eq!(snap[nested].effort.as_deref(), Some("low"));
        let (req_n, body_n) = recv_chat(&server2, "task nested");
        assert_eq!(body_n["model"], "m2");
        reply_chat(req_n, "nested ok");
        reply_chat(req_a, "a ok");
        let (req_a2, _) = recv_chat(&server2, "nested ok");
        reply_chat(req_a2, "a done");
        wait_until_idle(&team, &[1, 2]);

        // An explicitly requested model still wins over the configured default.
        let out = root
            .call(
                "spawn_agent",
                &json!({"name": "b", "task": "task b", "model": "p1/m1"}),
            )
            .unwrap();
        assert_eq!(out, "Started agent supervisor/b (p1/m1 · high)");
        let (req_b, body_b) = recv_chat(&server1, "task b");
        assert_eq!(body_b["model"], "m1");
        reply_chat(req_b, "b ok");
        wait_until_idle(&team, &[3]);

        // Unsetting the config returns to inheriting the active model.
        let mut unset = config.clone();
        unset.subagent_model = None;
        let client2 = Llm::with_config(&unset.providers["p1"], "m1", &unset).unwrap();
        team.configure_runtime(Arc::new(unset), "p1/m1".into(), client2);
        let out = root
            .call("spawn_agent", &json!({"name": "c", "task": "task c"}))
            .unwrap();
        assert_eq!(out, "Started agent supervisor/c (p1/m1 · high)");
        let (req_c, body_c) = recv_chat(&server1, "task c");
        assert_eq!(body_c["model"], "m1");
        reply_chat(req_c, "c ok");
        wait_until_idle(&team, &[4]);

        // A configured model that was removed also falls back to inheriting.
        let mut removed = config.clone();
        removed.providers.remove("p2");
        let client3 = Llm::with_config(&removed.providers["p1"], "m1", &removed).unwrap();
        team.configure_runtime(Arc::new(removed), "p1/m1".into(), client3);
        let out = root
            .call("spawn_agent", &json!({"name": "d", "task": "task d"}))
            .unwrap();
        assert_eq!(out, "Started agent supervisor/d (p1/m1 · high)");
        let (req_d, body_d) = recv_chat(&server1, "task d");
        assert_eq!(body_d["model"], "m1");
        reply_chat(req_d, "d ok");
        wait_until_idle(&team, &[5]);

        team.close();
    }

    #[test]
    fn instructions_and_spawn_schema_enforce_model_policy_and_stay_shared() {
        let defs = definitions();
        let names: Vec<_> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "spawn_agent",
                "list_agents",
                "send_message",
                "list_models",
                "stop_agent",
            ]
        );
        for def in &defs {
            assert_eq!(def["parameters"]["additionalProperties"], false);
        }
        let spawn = &defs[0];
        assert_eq!(spawn["parameters"]["required"], json!(["name", "task"]));
        assert_eq!(spawn["parameters"]["properties"]["model"]["type"], "string");
        let effort_schema = &spawn["parameters"]["properties"]["effort"];
        assert_eq!(effort_schema["type"], "string");
        assert_eq!(
            effort_schema["enum"],
            json!(["off", "minimal", "low", "medium", "high", "xhigh", "max"])
        );
        let spawn_desc = spawn["description"].as_str().unwrap();
        let model_desc = spawn["parameters"]["properties"]["model"]["description"]
            .as_str()
            .unwrap();
        let effort_desc = effort_schema["description"].as_str().unwrap();
        assert!(!model_desc.contains("null"), "{model_desc}");
        assert!(!effort_desc.contains("null"), "{effort_desc}");
        assert!(effort_desc.contains("list_models"), "{effort_desc}");
        assert!(effort_desc.contains("explicitly"), "{effort_desc}");
        assert!(effort_desc.contains("inherit"), "{effort_desc}");
        assert!(
            effort_desc.contains("relayed by your invoker"),
            "{effort_desc}"
        );
        for text in [spawn_desc, model_desc] {
            assert!(text.contains("explicitly instructed"), "{text}");
            assert!(text.contains("list_models"), "{text}");
            assert!(text.contains("inherit"), "{text}");
        }
        assert!(defs[1]["description"].as_str().unwrap().contains("effort"));
        assert!(
            defs[1]["description"]
                .as_str()
                .unwrap()
                .contains("Do not use this to poll")
        );
        assert!(defs[3]["description"].as_str().unwrap().contains("effort"));
        assert!(
            spawn_desc.contains("delivered automatically")
                && spawn_desc.contains("end your turn without polling"),
            "{spawn_desc}"
        );
        assert_eq!(defs[1]["parameters"]["required"], json!([]));
        assert_eq!(defs[2]["parameters"]["required"], json!(["to", "message"]));
        assert!(
            defs[2]["parameters"]["properties"]
                .get("agent_id")
                .is_none()
        );
        assert_eq!(defs[3]["parameters"]["required"], json!([]));
        assert_eq!(defs[4]["parameters"]["required"], json!(["to"]));
        assert_eq!(defs[4]["parameters"]["properties"]["to"]["type"], "string");
        assert_eq!(defs[4]["parameters"]["additionalProperties"], false);

        // One rule per line so the shared section reads as a list.
        assert!(INSTRUCTIONS.lines().count() > 5);
        assert!(
            INSTRUCTIONS
                .lines()
                .skip(1)
                .all(|line| line.starts_with("- "))
        );

        for required in [
            "supervisor",
            "tool_researcher",
            "list_models",
            "stop_agent",
            "detail JSON",
            "inspect it with read",
            "Never set model or effort unilaterally",
            "both supervisor and subagents",
            "explicitly instructed by the user",
            "supported efforts",
            "delivered to you automatically",
            "A running subagent is not a completed result",
            "noting what is still running instead of declaring the task done",
            "end your turn",
            "Do not poll with list_agents, send_message, or sleep",
        ] {
            assert!(INSTRUCTIONS.contains(required), "{required}");
        }
        for forbidden in [
            "Main",
            "#0",
            "agent ID",
            "agent_id",
            "wait_agent",
            "\"",
            "\\",
        ] {
            assert!(!INSTRUCTIONS.contains(forbidden), "{forbidden}");
        }

        let f = Fixture::new(false);
        let team = f.team.clone();
        let root_thread = thread::spawn(move || {
            let mut tools = Tools::new(&team.0.root).unwrap();
            tools.member = Some(team.root());
            let client = team.0.state.lock().unwrap().client.clone();
            client
                .turn(
                    &[Message::User {
                        text: "root hi".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _| Ok(()),
                    |_| Ok(()),
                )
                .unwrap();
        });
        let (req_root, root_body) = f.capture("root hi");
        f.answer(req_root, "ok");
        root_thread.join().unwrap();

        f.team.spawn(0, "worker", "child hi", None, None).unwrap();
        let (req_child, child_body) = f.capture("child hi");
        f.answer(req_child, "ok");
        assert_eq!(root_body["instructions"], child_body["instructions"]);
        assert_eq!(root_body["tools"], child_body["tools"]);
        assert!(
            root_body["instructions"]
                .as_str()
                .unwrap()
                .contains(INSTRUCTIONS)
        );
    }

    #[test]
    fn tree_order_returns_dfs_preorder_and_guards_malformed_parents() {
        let view = |name: &str, parent: Option<usize>| AgentView {
            name: name.into(),
            path: name.into(),
            parent,
            status: Status::Idle,
            model: None,
            effort: None,
            log: vec![],
        };
        assert!(tree_order(&[]).is_empty());
        assert!(tree_order(&[view("supervisor", None)]).is_empty());

        let valid = vec![
            view("supervisor", None),
            view("a", Some(0)),
            view("b", Some(0)),
            view("a1", Some(1)),
            view("a1x", Some(3)),
            view("a2", Some(1)),
            view("b1", Some(2)),
        ];
        assert_eq!(
            tree_order(&valid),
            vec![(1, 0), (3, 1), (4, 2), (5, 1), (2, 0), (6, 1)]
        );

        let malformed = vec![
            view("supervisor", None),
            view("c1", Some(2)),
            view("c2", Some(1)),
            view("self", Some(3)),
            view("oob", Some(99)),
            view("orphan", None),
        ];
        let order = tree_order(&malformed);
        let mut seen = HashSet::new();
        for (id, _) in &order {
            assert!(*id >= 1 && *id < malformed.len());
            assert!(seen.insert(*id), "duplicate slot {id}");
        }
        assert_eq!(seen.len(), 5);
    }

    fn wait_until_failed(team: &Team, id: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut s = team.0.state.lock().unwrap();
        while s.agents[id].status != Status::Failed {
            assert_ne!(
                s.agents[id].status,
                Status::Idle,
                "agent {id} unexpectedly succeeded: {:?}",
                s.agents[id].log
            );
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for agent {id} to fail: {:?} {:?}",
                s.agents[id].status,
                s.agents[id].log
            );
            s = team.0.changed.wait_timeout(s, remaining).unwrap().0;
        }
        s.agents[id].log.clone()
    }

    #[test]
    fn effort_wire_payload_mapping_and_cache_reuse() {
        const UNSET_ENV: &str = "NEXI_TEST_UNSET_EFFORT_CACHE_KEY_8A2F";
        assert!(std::env::var_os(UNSET_ENV).is_none());

        let dir = tempfile::tempdir().unwrap();
        let server1 = Server::http("127.0.0.1:0").unwrap();
        let server2 = Server::http("127.0.0.1:0").unwrap();
        let base1 = format!("http://{}/v1", server1.server_addr());
        let base2 = format!("http://{}/v1", server2.server_addr());

        let config = toml::from_str::<Config>(&format!(
            r#"
default_model = "p1/m1"

[presets.mapped]
thinking.format = "thinking-budget"
thinking.budget = 2048
thinking.default_effort = "low"
thinking.efforts = ["off", "low", "high", "max"]
thinking.mapping = {{ off = "omit", low = 1024, high = 8192, max = "unsupported" }}

[providers.p1]
api = "chat-completions"
base_url = "{base1}"
models = ["m1"]

[providers.p2]
api = "chat-completions"
base_url = "{base2}"
models = ["m2"]

[providers.p2.settings.m2]
preset = "mapped"
"#
        ))
        .unwrap()
        .with_efforts();

        let client1 = Llm::with_config(&config.providers["p1"], "m1", &config).unwrap();
        let team = Team::new(client1.clone(), dir.path().into());
        team.configure_runtime(Arc::new(config.clone()), "p1/m1".into(), client1);
        let root = team.root();

        // Unsupported mapped effort is rejected synchronously without inserting an agent.
        let err = root
            .call(
                "spawn_agent",
                &json!({"name": "bad", "task": "t", "model": "p2/m2", "effort": "max"}),
            )
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Thinking effort 'max' is not supported for 'p2/m2'. Supported values: off, low, high."
        );
        assert_eq!(team.count(), 0);
        assert!(team.0.state.lock().unwrap().clients.is_empty());

        let out_off = root
            .call(
                "spawn_agent",
                &json!({"name": "a_off", "task": "run off", "model": "p2/m2", "effort": "off"}),
            )
            .unwrap();
        assert_eq!(out_off, "Started agent supervisor/a_off (p2/m2 · off)");
        let (req_off, body_off) = recv_chat(&server2, "run off");
        assert_eq!(body_off["model"], "m2");
        assert!(body_off.get("thinking").is_none(), "{body_off}");
        assert!(body_off.get("reasoning_effort").is_none(), "{body_off}");
        reply_chat(req_off, "off ok");

        let out_low = root
            .call(
                "spawn_agent",
                &json!({"name": "a_low", "task": "run low", "model": "p2/m2", "effort": "low"}),
            )
            .unwrap();
        assert_eq!(out_low, "Started agent supervisor/a_low (p2/m2 · low)");
        let (req_low, body_low) = recv_chat(&server2, "run low");
        assert_eq!(body_low["thinking"], json!({"budget_tokens": 1024}));
        reply_chat(req_low, "low ok");

        // Break api_key_env in the live config without bumping config_gen: a third
        // effort on the same model must reuse the cached base client without rebuilding.
        let mut broken = config;
        broken.providers.get_mut("p2").unwrap().api_key_env = Some(UNSET_ENV.into());
        team.0.state.lock().unwrap().config = Some(Arc::new(broken));

        let out_high = root
            .call(
                "spawn_agent",
                &json!({"name": "a_high", "task": "run high", "model": "p2/m2", "effort": "high"}),
            )
            .unwrap();
        assert_eq!(out_high, "Started agent supervisor/a_high (p2/m2 · high)");
        let (req_high, body_high) = recv_chat(&server2, "run high");
        assert_eq!(body_high["thinking"], json!({"budget_tokens": 8192}));
        reply_chat(req_high, "high ok");

        wait_until_idle(&team, &[1, 2, 3]);
        {
            let s = team.0.state.lock().unwrap();
            assert_eq!(s.clients.len(), 1);
            assert!(s.clients.contains_key("p2/m2"));
        }
        team.close();
    }

    #[test]
    fn effort_spawn_validation_inheritance_and_model_scope() {
        let dir = tempfile::tempdir().unwrap();
        let server1 = Server::http("127.0.0.1:0").unwrap();
        let server2 = Server::http("127.0.0.1:0").unwrap();
        let server3 = Server::http("127.0.0.1:0").unwrap();
        let server4 = Server::http("127.0.0.1:0").unwrap();
        let base1 = format!("http://{}/v1", server1.server_addr());
        let base2 = format!("http://{}/v1", server2.server_addr());
        let base3 = format!("http://{}/v1", server3.server_addr());
        let base4 = format!("http://{}/v1", server4.server_addr());

        let config = toml::from_str::<Config>(&format!(
            r#"
default_model = "p1/m1"

[providers.p1]
api = "chat-completions"
base_url = "{base1}"
models = ["m1"]

[providers.p1.settings.m1]
reasoning_effort = "HIGH"

[providers.p2]
api = "chat-completions"
base_url = "{base2}"
models = ["m2"]

[providers.p2.settings.m2]
thinking.default_effort = "medium"

[providers.p3]
api = "chat-completions"
base_url = "{base3}"
models = ["m3", "plain"]

[providers.p3.settings.m3]
thinking.default_effort = "low"

[providers.p4]
api = "chat-completions"
base_url = "{base4}"
models = ["nothink"]

[providers.p4.settings.nothink]
thinking.support = "disabled"
"#
        ))
        .unwrap()
        .with_efforts();

        let client1 = Llm::with_config(&config.providers["p1"], "m1", &config).unwrap();
        let client3 = Llm::with_config(&config.providers["p3"], "m3", &config).unwrap();
        let client4 = Llm::with_config(&config.providers["p4"], "nothink", &config).unwrap();

        let team = Team::new(client1.clone(), dir.path().into());
        let root = team.root();

        // Unconfigured team rejects effort and formats plain output without effort.
        for bad in [
            json!({"name": "x", "task": "t", "effort": "high"}),
            json!({"name": "x", "task": "t", "model": "p1/m1", "effort": "high"}),
        ] {
            assert!(root.call("spawn_agent", &bad).is_err(), "{bad}");
        }
        assert_eq!(team.count(), 0);
        let unconf = root
            .call("spawn_agent", &json!({"name": "u", "task": "unconf task"}))
            .unwrap();
        assert_eq!(unconf, "Started agent supervisor/u");
        let (req_u, _) = recv_chat(&server1, "unconf task");
        reply_chat(req_u, "u ok");
        wait_until_idle(&team, &[1]);

        team.configure_runtime(Arc::new(config.clone()), "p1/m1".into(), client1);

        // Invalid effort values rejected without inserting agents.
        for bad_effort in [
            json!(""),
            json!("   "),
            json!("turbo"),
            json!(42),
            json!(true),
        ] {
            assert!(
                root.call(
                    "spawn_agent",
                    &json!({"name": "bad", "task": "t", "effort": bad_effort})
                )
                .is_err(),
                "{bad_effort}"
            );
        }
        assert_eq!(team.count(), 1);

        // Explicit effort on active model applies `.with_effort` (superseding legacy "HIGH"
        // with canonical lowercase "high") and does not populate s.clients.
        let out_a = root
            .call(
                "spawn_agent",
                &json!({"name": "a", "task": "task a", "effort": "  HIGH "}),
            )
            .unwrap();
        assert_eq!(out_a, "Started agent supervisor/a (p1/m1 · high)");
        assert!(team.0.state.lock().unwrap().clients.is_empty());
        let (req_a, body_a) = recv_chat(&server1, "task a");
        assert_eq!(body_a["reasoning_effort"], "high");
        reply_chat(req_a, "a ok");
        wait_until_idle(&team, &[2]);

        // model: None + effort: null defensively inherits supervisor's active model & effort.
        let out_null = root
            .call(
                "spawn_agent",
                &json!({"name": "n", "task": "task n", "model": null, "effort": null}),
            )
            .unwrap();
        assert_eq!(out_null, "Started agent supervisor/n (p1/m1 · HIGH)");
        let (req_n, body_n) = recv_chat(&server1, "task n");
        assert_eq!(body_n["reasoning_effort"], "HIGH");
        reply_chat(req_n, "n ok");
        wait_until_idle(&team, &[3]);

        // Build nested hierarchy for model-scoped effort inheritance checks:
        // sup -> m2_hi(p2/m2, high) -> b(None, None) -> (p2/m2, high)
        //                           -> c(p3/m3, None) -> (p3/m3, low)
        //                           -> d(p2/m2, None) -> (p2/m2, medium)
        //                           -> plain(p3/plain, None) -> (p3/plain, None)
        // sup -> lo(None, low) -> e(None, None) -> (active, low)
        // sup -> m2_def(p2/m2, None) -> f(None, low) -> (p2/m2, low)
        let id_m2_hi = team
            .spawn(0, "m2_hi", "t m2_hi", Some("p2/m2"), Some("high"))
            .unwrap();
        let (r, body) = recv_chat(&server2, "t m2_hi");
        assert_eq!(body["reasoning_effort"], "high");
        reply_chat(r, "ok");
        wait_until_idle(&team, &[id_m2_hi]);

        let id_b = team.spawn(id_m2_hi, "b", "t b", None, None).unwrap();
        let (r, body) = recv_chat(&server2, "t b");
        assert_eq!(body["reasoning_effort"], "high");
        reply_chat(r, "b ok");
        let (rn, _) = recv_chat(&server2, "b ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_hi, id_b]);

        let id_c = team
            .spawn(id_m2_hi, "c", "t c", Some("p3/m3"), None)
            .unwrap();
        let (r, body) = recv_chat(&server3, "t c");
        assert_eq!(body["model"], "m3");
        assert_eq!(body["reasoning_effort"], "low");
        reply_chat(r, "c ok");
        let (rn, _) = recv_chat(&server2, "c ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_hi, id_c]);

        let id_d = team
            .spawn(id_m2_hi, "d", "t d", Some("p2/m2"), None)
            .unwrap();
        let (r, body) = recv_chat(&server2, "t d");
        assert_eq!(body["reasoning_effort"], "medium");
        reply_chat(r, "d ok");
        let (rn, _) = recv_chat(&server2, "d ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_hi, id_d]);

        let m2_hi_member = Member {
            team: team.clone(),
            id: id_m2_hi,
        };
        let out_plain = m2_hi_member
            .call(
                "spawn_agent",
                &json!({"name": "plain", "task": "t plain", "model": "p3/plain"}),
            )
            .unwrap();
        assert_eq!(out_plain, "Started agent supervisor/m2_hi/plain (p3/plain)");
        let (r, body) = recv_chat(&server3, "t plain");
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        reply_chat(r, "plain ok");
        let (rn, _) = recv_chat(&server2, "plain ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_hi, id_d + 1]);

        let id_lo = team.spawn(0, "lo", "t lo", None, Some("low")).unwrap();
        let (r, body) = recv_chat(&server1, "t lo");
        assert_eq!(body["reasoning_effort"], "low");
        reply_chat(r, "lo ok");
        wait_until_idle(&team, &[id_lo]);

        let id_e = team.spawn(id_lo, "e", "t e", None, None).unwrap();
        let (r, body) = recv_chat(&server1, "t e");
        assert_eq!(body["reasoning_effort"], "low");
        reply_chat(r, "e ok");
        let (rn, _) = recv_chat(&server1, "e ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_lo, id_e]);

        let id_m2_def = team
            .spawn(0, "m2_def", "t m2_def", Some("p2/m2"), None)
            .unwrap();
        let (r, body) = recv_chat(&server2, "t m2_def");
        assert_eq!(body["reasoning_effort"], "medium");
        reply_chat(r, "ok");
        wait_until_idle(&team, &[id_m2_def]);

        let id_f = team
            .spawn(id_m2_def, "f", "t f", None, Some("low"))
            .unwrap();
        let (r, body) = recv_chat(&server2, "t f");
        assert_eq!(body["reasoning_effort"], "low");
        reply_chat(r, "f ok");
        let (rn, _) = recv_chat(&server2, "f ok");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_def, id_f]);

        // Switching supervisor to p3/m3 keeps b on (p2/m2, high).
        team.configure_runtime(Arc::new(config.clone()), "p3/m3".into(), client3);
        let snap = team.snapshot(usize::MAX);
        assert_eq!(snap[id_b].model.as_deref(), Some("p2/m2"));
        assert_eq!(snap[id_b].effort.as_deref(), Some("high"));
        assert_eq!(snap[id_c].effort.as_deref(), Some("low"));
        assert_eq!(snap[id_d].effort.as_deref(), Some("medium"));
        assert_eq!(snap[id_f].model.as_deref(), Some("p2/m2"));
        assert_eq!(snap[id_f].effort.as_deref(), Some("low"));

        team.send(None, id_b, "b after switch").unwrap();
        let (r, body) = recv_chat(&server2, "b after switch");
        assert_eq!(body["reasoning_effort"], "high");
        reply_chat(r, "b still hi");
        let (rn, _) = recv_chat(&server2, "b still hi");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_hi, id_b]);

        // Pinned-model parent validates `model: None, effort: Some(...)` against its own
        // pinned model rather than active_model (rejected when pinned p4/nothink while active p3/m3).
        let id_pin_no = team
            .spawn(0, "pin_no", "t pin_no", Some("p4/nothink"), None)
            .unwrap();
        reply_chat(recv_chat(&server4, "t pin_no").0, "pin_no ok");
        wait_until_idle(&team, &[id_pin_no]);
        assert_eq!(
            team.spawn(id_pin_no, "pin_no_bad", "t", None, Some("low"))
                .unwrap_err()
                .to_string(),
            "Thinking effort is not supported for 'p4/nothink'."
        );

        // Switching supervisor to p4/nothink causes `a` (model: None, effort: high) to fail
        // lazily on its next turn, while `n` (model: None, effort: None) succeeds cleanly.
        team.configure_runtime(Arc::new(config.clone()), "p4/nothink".into(), client4);

        // Conversely, pinned p2/m2 parent still accepts `model: None, effort: Some("high")`
        // while active_model is p4/nothink.
        let id_pin_ok = team
            .spawn(id_m2_def, "pin_ok", "t pin_ok", None, Some("high"))
            .unwrap();
        let (r, body) = recv_chat(&server2, "t pin_ok");
        assert_eq!(body["model"], "m2");
        assert_eq!(body["reasoning_effort"], "high");
        reply_chat(r, "pin_ok done");
        let (rn, _) = recv_chat(&server2, "pin_ok done");
        reply_chat(rn, "noted");
        wait_until_idle(&team, &[id_m2_def, id_pin_ok]);
        team.send(None, 2, "a on nothink").unwrap();
        let log_a = wait_until_failed(&team, 2);
        assert!(
            log_a
                .iter()
                .any(|line| line
                    .contains("Failed · Thinking effort is not supported for 'p4/nothink'.")),
            "{log_a:?}"
        );
        assert!(server4.try_recv().unwrap().is_none());

        team.send(None, 3, "n on nothink").unwrap();
        let (r, body) = recv_chat(&server4, "n on nothink");
        assert_eq!(body["model"], "nothink");
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        reply_chat(r, "n ok");
        wait_until_idle(&team, &[3]);

        // Marking `high` unsupported on p2/m2 via reconfiguration causes `m2_hi` to fail lazily.
        let mut updated = config;
        updated
            .model_settings_mut("p2", "m2")
            .thinking
            .get_or_insert_default()
            .mapping
            .insert(Effort::High, crate::config::EffortValue::Unsupported);
        let updated = updated.with_efforts();
        let client4_b = Llm::with_config(&updated.providers["p4"], "nothink", &updated).unwrap();
        team.configure_runtime(Arc::new(updated), "p4/nothink".into(), client4_b);
        team.send(None, id_m2_hi, "m2_hi after unsup").unwrap();
        let log_m2 = wait_until_failed(&team, id_m2_hi);
        assert!(
            log_m2.iter().any(|line| line
                .contains("Failed · Thinking effort 'high' is not supported for 'p2/m2'.")),
            "{log_m2:?}"
        );
        assert!(server2.try_recv().unwrap().is_none());

        team.close();
    }

    #[test]
    fn configure_runtime_dirty_flag_tracks_effort_and_pinned_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr());

        let make_cfg = |m1_eff: Effort, m2_eff: Effort, m3_eff: Effort| -> (Config, Llm) {
            let mut cfg: Config = toml::from_str(&format!(
                r#"
default_model = "p/m1"
[providers.p]
api = "chat-completions"
base_url = "{base}"
models = ["m1", "m2", "m3"]
"#
            ))
            .unwrap();
            cfg.effort_overrides.insert("p/m1".into(), m1_eff);
            cfg.effort_overrides.insert("p/m2".into(), m2_eff);
            cfg.effort_overrides.insert("p/m3".into(), m3_eff);
            let runtime = cfg.with_efforts();
            let client = Llm::with_config(&runtime.providers["p"], "m1", &runtime).unwrap();
            (runtime, client)
        };

        let (cfg1, client1) = make_cfg(Effort::Low, Effort::Low, Effort::Low);
        let team = Team::new(client1.clone(), dir.path().into());
        team.configure_runtime(Arc::new(cfg1.clone()), "p/m1".into(), client1.clone());

        let id_pin_default = team.spawn(0, "pin_def", "t1", Some("p/m2"), None).unwrap();
        reply_chat(recv_chat(&server, "t1").0, "ok");
        let id_pin_override = team
            .spawn(0, "pin_ovr", "t2", Some("p/m3"), Some("high"))
            .unwrap();
        reply_chat(recv_chat(&server, "t2").0, "ok");
        wait_until_idle(&team, &[id_pin_default, id_pin_override]);

        team.0.state.lock().unwrap().save = false;
        let _ = team.running_count_if_changed();
        let rev_before = team.0.revision.load(std::sync::atomic::Ordering::SeqCst);

        // Idempotent re-apply stays clean.
        team.configure_runtime(Arc::new(cfg1), "p/m1".into(), client1);
        assert_eq!(team.running_count_if_changed(), None);
        assert!(!team.0.state.lock().unwrap().save);
        assert_eq!(
            team.0.revision.load(std::sync::atomic::Ordering::SeqCst),
            rev_before
        );

        // Changing only active client's effort sets dirty without save/revision bump.
        let (cfg2, client2) = make_cfg(Effort::High, Effort::Low, Effort::Low);
        team.configure_runtime(Arc::new(cfg2), "p/m1".into(), client2);
        assert_eq!(team.running_count_if_changed(), Some(0));
        assert!(!team.0.state.lock().unwrap().save);
        assert_eq!(
            team.0.revision.load(std::sync::atomic::Ordering::SeqCst),
            rev_before
        );

        // Changing default of a model pinned with an explicit effort override stays clean.
        let (cfg3, client3) = make_cfg(Effort::High, Effort::Low, Effort::Medium);
        team.configure_runtime(Arc::new(cfg3), "p/m1".into(), client3);
        assert_eq!(team.running_count_if_changed(), None);

        // Changing default of a model pinned without an explicit effort override sets dirty.
        let (cfg4, client4) = make_cfg(Effort::High, Effort::Medium, Effort::Medium);
        team.configure_runtime(Arc::new(cfg4), "p/m1".into(), client4);
        assert_eq!(team.running_count_if_changed(), Some(0));
        assert!(!team.0.state.lock().unwrap().save);
        assert_eq!(
            team.0.revision.load(std::sync::atomic::Ordering::SeqCst),
            rev_before
        );

        team.close();
    }

    #[test]
    fn effort_listing_persistence_and_lazy_resume_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr());

        let config = toml::from_str::<Config>(&format!(
            r#"
default_model = "p/m1"

[providers.p]
api = "chat-completions"
base_url = "{base}"
models = ["m1", "m2", "disabled"]

[providers.p.settings.m1]
thinking.default_effort = "low"
thinking.efforts = ["low", "high"]

[providers.p.settings.m2]
thinking.efforts = ["low", "high"]

[providers.p.settings.disabled]
thinking.support = "disabled"
"#
        ))
        .unwrap()
        .with_efforts();
        let client1 = Llm::with_config(&config.providers["p"], "m1", &config).unwrap();

        let session_dir =
            crate::storage::SessionDir::pending(root_path, chrono::Local::now().date_naive());
        let team = Team::new(client1.clone(), root_path.into());
        team.configure_runtime(Arc::new(config.clone()), "p/m1".into(), client1);
        team.attach(&session_dir, &mut Tools::new(root_path).unwrap())
            .unwrap();

        let id_ovr = team
            .spawn(0, "ovr", "t ovr", Some("p/m1"), Some("high"))
            .unwrap();
        reply_chat(recv_chat(&server, "t ovr").0, "ok");
        let id_child = team.spawn(id_ovr, "child", "t child", None, None).unwrap();
        reply_chat(recv_chat(&server, "t child").0, "child ok");
        reply_chat(recv_chat(&server, "child ok").0, "noted");
        let id_m2 = team.spawn(0, "m2", "t m2", Some("p/m2"), None).unwrap();
        reply_chat(recv_chat(&server, "t m2").0, "ok");
        wait_until_idle(&team, &[id_ovr, id_child, id_m2]);

        // list_models for `ovr`: p/m1 keeps model default `effort: "low"` and reports
        // `current_effort: "high"` only on `current: true`; `disabled` serializes `efforts: []`.
        let ovr_member = Member {
            team: team.clone(),
            id: id_ovr,
        };
        let models: Vec<Value> =
            serde_json::from_str(&ovr_member.call("list_models", &json!({})).unwrap()).unwrap();
        let m1 = models.iter().find(|m| m["id"] == "p/m1").unwrap();
        let m2 = models.iter().find(|m| m["id"] == "p/m2").unwrap();
        let dis = models.iter().find(|m| m["id"] == "p/disabled").unwrap();
        assert_eq!(m1["current"], true);
        assert_eq!(m1["effort"], "low");
        assert_eq!(m1["efforts"], json!(["low", "high"]));
        assert_eq!(m1["current_effort"], "high");
        assert_eq!(m2["current"], false);
        assert!(m2.get("current_effort").is_none(), "{m2}");
        assert_eq!(dis["current"], false);
        assert!(dis.get("current_effort").is_none(), "{dis}");
        assert_eq!(dis.as_object().unwrap().get("efforts"), Some(&json!([])));

        // list_models for `m2` (no effective effort): omits `current_effort` even on current.
        let m2_member = Member {
            team: team.clone(),
            id: id_m2,
        };
        let m2_models: Vec<Value> =
            serde_json::from_str(&m2_member.call("list_models", &json!({})).unwrap()).unwrap();
        let m2_cur = m2_models.iter().find(|m| m["id"] == "p/m2").unwrap();
        assert_eq!(m2_cur["current"], true);
        assert!(m2_cur.get("current_effort").is_none(), "{m2_cur}");

        // list_agents exposes effective effort for every agent.
        let roster: Vec<Value> =
            serde_json::from_str(&team.root().call("list_agents", &json!({})).unwrap()).unwrap();
        assert_eq!(roster[0]["effort"], "low");
        assert_eq!(roster[id_ovr]["effort"], "high");
        assert_eq!(roster[id_child]["effort"], "high");
        assert!(roster[id_m2]["effort"].is_null());

        // agents.json stores `effort` only on explicitly overridden agents.
        team.save(true).unwrap();
        let agents_path = session_dir.writable_path().unwrap().join("agents.json");
        let saved: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&agents_path).unwrap()).unwrap();
        assert!(saved[0].get("effort").is_none());
        assert_eq!(saved[id_ovr]["effort"], "high");
        assert!(saved[id_child].get("effort").is_none());
        assert!(saved[id_m2].get("effort").is_none());
        team.close();

        // Write a persisted session with root effort (must be cleared without setting dirty)
        // and idle agents carrying now-unsupported efforts (both pinned and inherited-model).
        std::fs::write(
            &agents_path,
            json!([
                {"name":"supervisor","parent":null,"status":"Running","effort":"max","log":[],"inbox":[],"draft":""},
                {"name":"pinned_bad","parent":0,"status":"Idle","model":"p/m1","effort":"max","log":[],"inbox":[],"draft":""},
                {"name":"active_bad","parent":0,"status":"Idle","effort":"high","log":[],"inbox":[],"draft":""}
            ])
            .to_string(),
        )
        .unwrap();
        let client_dis = Llm::with_config(&config.providers["p"], "disabled", &config).unwrap();
        let reloaded = Team::new(client_dis.clone(), root_path.into());
        reloaded.configure_runtime(Arc::new(config), "p/disabled".into(), client_dis);
        assert!(reloaded.running_count_if_changed().is_some());
        reloaded
            .attach(&session_dir, &mut Tools::new(root_path).unwrap())
            .unwrap();
        assert!(reloaded.running_count_if_changed().is_none());
        {
            let s = reloaded.0.state.lock().unwrap();
            assert!(s.agents[0].effort.is_none());
        }
        let snap = reloaded.snapshot(usize::MAX);
        assert_eq!(snap[0].effort, None);
        assert_eq!(snap[1].status, Status::Idle);
        assert_eq!(snap[2].status, Status::Idle);

        reloaded.send(None, 1, "wake pinned").unwrap();
        let notice1 = wait_mail(&reloaded);
        assert!(
            notice1.contains("From supervisor/pinned_bad · Failed · Thinking effort 'max' is not supported for 'p/m1'."),
            "{notice1}"
        );
        reloaded.send(None, 2, "wake active").unwrap();
        let notice2 = wait_mail(&reloaded);
        assert!(
            notice2.contains("From supervisor/active_bad · Failed · Thinking effort is not supported for 'p/disabled'."),
            "{notice2}"
        );
        assert!(server.try_recv().unwrap().is_none());
        reloaded.close();
    }

    #[test]
    fn mail_summary_classifies_dedupes_caps_and_sanitizes() {
        let f = Fixture::new(false);
        let root = f.team.root();
        assert_eq!(root.mail(false, false).unwrap(), None);

        let add_agent = |name: &str, parent: usize, status: Status| -> usize {
            let mut s = f.team.0.state.lock().unwrap();
            let mut agent = Agent::new(name.to_owned(), Some(parent));
            agent.status = status;
            s.agents.push(agent);
            s.agents.len() - 1
        };
        let live = add_agent("live", 0, Status::Running);
        let _idle = add_agent("idle", 0, Status::Idle);
        let _dead = add_agent("dead", 0, Status::Failed);
        let _halted = add_agent("halted", 0, Status::Stopped);
        for name in ["a", "b", "c", "d", "e"] {
            add_agent(name, 0, Status::Running);
        }

        let drain = |lines: &[&str]| -> Mail {
            {
                let mut s = f.team.0.state.lock().unwrap();
                s.agents[0].inbox = lines.iter().map(|line| (*line).to_owned()).collect();
                s.agents[0].inbox_kinds.clear();
            }
            root.mail(false, false).unwrap().expect("expected mail")
        };

        // Single message and Result omit raw body content.
        let single = drain(&["From supervisor/live · hello SECRET_MSG"]);
        assert_eq!(single.summary, "supervisor/live");
        assert!(
            single
                .text
                .starts_with("From supervisor/live · hello SECRET_MSG"),
            "{}",
            single.text
        );
        assert!(
            single.text.contains("Active subagents: supervisor/live"),
            "{}",
            single.text
        );
        assert!(!single.completed);

        let result = drain(&["From supervisor/idle · Result · SECRET_RESULT"]);
        assert_eq!(result.summary, "supervisor/idle");
        assert!(!result.summary.contains("SECRET_RESULT"));
        assert!(result.completed);

        // Failed and Stopped apply when the sender's status matches.
        assert_eq!(
            drain(&["From supervisor/dead · Failed · SECRET_ERR"]).summary,
            "supervisor/dead (failed)"
        );
        assert_eq!(
            drain(&["From supervisor/halted · Stopped by user"]).summary,
            "supervisor/halted (stopped)"
        );

        // Live, idle, mismatched-terminal, and non-exact bodies cannot spoof tags.
        assert_eq!(
            drain(&["From supervisor/live · Failed · boom"]).summary,
            "supervisor/live"
        );
        assert_eq!(
            drain(&["From supervisor/idle · Stopped by user"]).summary,
            "supervisor/idle"
        );
        assert_eq!(
            drain(&["From supervisor/dead · Stopped by user"]).summary,
            "supervisor/dead"
        );
        assert_eq!(
            drain(&["From supervisor/halted · Failed · boom"]).summary,
            "supervisor/halted"
        );
        assert_eq!(
            drain(&["From supervisor/halted · Stopped by user extra"]).summary,
            "supervisor/halted"
        );

        // Real send_message spoof from a live subagent stays untagged.
        let live_member = Member {
            team: f.team.clone(),
            id: live,
        };
        live_member
            .call(
                "send_message",
                &json!({"to": "supervisor", "message": "Failed · spoofed"}),
            )
            .unwrap();
        live_member
            .call(
                "send_message",
                &json!({"to": "supervisor", "message": "Stopped by user"}),
            )
            .unwrap();
        let spoofed = root.mail(false, false).unwrap().unwrap();
        assert_eq!(spoofed.summary, "supervisor/live");
        assert!(spoofed.text.contains("Failed · spoofed"));

        // Legacy/unknown senders may still carry (failed) and (stopped),
        // except the "team" fallback / literal "team".
        assert_eq!(
            drain(&[
                "From supervisor/legacy_fail · Failed · boom",
                "From supervisor/legacy_stop · Stopped by user",
            ])
            .summary,
            "supervisor/legacy_fail (failed), supervisor/legacy_stop (stopped)"
        );
        assert_eq!(
            drain(&["From \x1b[31m   \t\n\x07\x1b[0m · Failed · boom"]).summary,
            "team"
        );
        assert_eq!(
            drain(&["From team · Failed · boom", "From team · Stopped by user",]).summary,
            "team"
        );
        let team_ansi_result = drain(&["From \x1b[31m · Result · fake"]);
        assert_eq!(team_ansi_result.summary, "team");
        assert!(!team_ansi_result.completed);
        let team_literal_result = drain(&["From team · Result · fake"]);
        assert_eq!(team_literal_result.summary, "team");
        assert!(!team_literal_result.completed);

        // Multiline body containing a fake "From ..." line is not misparsed.
        let multiline = drain(&["From supervisor/live · line 1\nFrom supervisor/fake · hello"]);
        assert_eq!(multiline.summary, "supervisor/live");
        assert!(multiline.text.contains("From supervisor/fake · hello"));

        // Dedupe preserves first-seen order and promotes Message < Result < Stopped < Failed.
        assert!(MailKind::Message < MailKind::Result);
        assert!(MailKind::Result < MailKind::Stopped);
        assert!(MailKind::Stopped < MailKind::Failed);
        assert_eq!(
            drain(&[
                "From supervisor/legacy · hi",
                "From supervisor/legacy · Result · ok",
                "From supervisor/legacy · Stopped by user",
                "From supervisor/legacy · Failed · boom",
                "From supervisor/legacy · trailing",
            ])
            .summary,
            "supervisor/legacy (failed)"
        );
        assert_eq!(
            drain(&[
                "From supervisor/legacy · hi",
                "From supervisor/legacy · Result · ok",
                "From supervisor/legacy · Stopped by user",
            ])
            .summary,
            "supervisor/legacy (stopped)"
        );
        assert_eq!(
            drain(&[
                "From supervisor/dead · hi",
                "From supervisor/a · hi",
                "From supervisor/dead · Failed · boom",
            ])
            .summary,
            "supervisor/dead (failed), supervisor/a"
        );

        // Cap at 3 unique senders with +N for overflow.
        assert_eq!(
            drain(&[
                "From supervisor/a · 1",
                "From supervisor/b · 2",
                "From supervisor/c · 3",
            ])
            .summary,
            "supervisor/a, supervisor/b, supervisor/c"
        );
        assert_eq!(
            drain(&[
                "From supervisor/a · 1",
                "From supervisor/b · 2",
                "From supervisor/a · dup",
                "From supervisor/c · 3",
                "From supervisor/d · 4",
                "From supervisor/e · 5",
                "From supervisor/d · dup",
            ])
            .summary,
            "supervisor/a, supervisor/b, supervisor/c +2"
        );

        // ANSI/control-char/whitespace sanitization (before spoof lookup) and empty fallback.
        assert_eq!(
            drain(&["From   supervisor/\x1b[31mrani\x1b[0m\u{0000}\u{009b}  · hi"]).summary,
            "supervisor/rani"
        );
        assert_eq!(
            drain(&["From \x1b]0;title\x07legacy   worker\r\n · hi"]).summary,
            "legacy worker"
        );
        assert_eq!(
            drain(&["From supervisor/\x1b[31mlive\x1b[0m · Failed · boom"]).summary,
            "supervisor/live"
        );
        assert_eq!(drain(&["From \x1b[31m\x1b[0m · hi"]).summary, "team");
        assert_eq!(drain(&["From  · hi"]).summary, "team");

        // Malformed lines fall back to "team" and dedupe.
        assert_eq!(
            drain(&[
                "Task · do something",
                "plain text without delimiter",
                "From missing-delimiter",
            ])
            .summary,
            "team"
        );
    }

    #[test]
    fn member_run_ignores_progress_received_without_logging_or_dirtying() {
        let f = Fixture::new(false);
        let root = f.team.root();
        root.call("spawn_agent", &json!({"name": "worker", "task": "initial"}))
            .unwrap();
        let req1 = f.receive("initial");

        let worker = Member {
            team: f.team.clone(),
            id: 1,
        };
        // Direct check on record_progress: Received does not append to log,
        // clear draft, or set save/dirty.
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.agents[1].draft = "in progress".into();
            s.save = false;
            s.dirty = false;
        }
        let log_before = f.team.0.state.lock().unwrap().agents[1].log.clone();
        worker
            .record_progress(Progress::Calling(vec![crate::llm::StreamingCall {
                index: 0,
                name: "write".into(),
                name_ready: true,
                target: "src/app.rs".into(),
                bytes: 512,
            }]))
            .unwrap();
        worker
            .record_progress(Progress::Received("supervisor".into()))
            .unwrap();
        worker
            .record_progress(Progress::Completed("supervisor".into()))
            .unwrap();
        {
            let s = f.team.0.state.lock().unwrap();
            assert_eq!(s.agents[1].log, log_before);
            assert_eq!(s.agents[1].draft, "in progress");
            assert!(!s.save);
            assert!(!s.dirty);
        }

        // End-to-end: deliver a message while worker finishes a response so
        // Member::run processes mail_event -> Progress::Received; verify no
        // duplicate Received entry is added to worker's log.
        f.team.send(Some(0), 1, "ping").unwrap();
        f.answer(req1, "first");
        let req2 = f.receive("ping");
        f.answer(req2, "done");
        assert!(f.wait().contains("done"));

        let snap = f.team.snapshot(1);
        let worker_log = &snap[1].log;
        assert_eq!(
            worker_log
                .iter()
                .filter(|line| line.as_str() == "From supervisor · ping")
                .count(),
            1,
            "{worker_log:?}"
        );
        assert!(
            worker_log.iter().all(|line| !line.contains("Received")),
            "{worker_log:?}"
        );

        // Stopped member still returns an error from record_progress.
        f.team.stop(1);
        assert!(worker.record_progress(Progress::Calling(vec![])).is_err());
        assert!(
            worker
                .record_progress(Progress::Received("supervisor".into()))
                .is_err()
        );
        assert!(
            worker
                .record_progress(Progress::Completed("supervisor".into()))
                .is_err()
        );
    }

    #[test]
    fn mail_kinds_prevent_spoofing_and_track_completion_and_snapshot_tail() {
        let f = Fixture::new(false);
        let root = f.team.root();
        root.call("spawn_agent", &json!({"name": "rani", "task": "turn 1"}))
            .unwrap();
        let req1 = f.receive("turn 1");

        // Live subagent cannot spoof Result / Failed / Stopped via send_message.
        let rani = Member {
            team: f.team.clone(),
            id: 1,
        };
        for payload in ["Result · fake", "Failed · fake", "Stopped by user"] {
            rani.call(
                "send_message",
                &json!({"to": "supervisor", "message": payload}),
            )
            .unwrap();
        }
        let spoofed = root.mail(false, false).unwrap().unwrap();
        assert_eq!(spoofed.summary, "supervisor/rani");
        assert!(!spoofed.completed);

        // Complete turn 1 -> completed = true, inbox_kinds cleared.
        f.answer(req1, "first result");
        let done = root.mail(true, false).unwrap().unwrap();
        assert_eq!(done.summary, "supervisor/rani");
        assert!(done.completed);

        // Wait until rani is Idle, then wake it up; Member::run must drain inbox_kinds
        // with inbox, and a resumed subagent still cannot spoof Result via send_message.
        f.team.send(Some(0), 1, "turn 2").unwrap();
        let req2 = f.receive("turn 2");
        {
            let s = f.team.0.state.lock().unwrap();
            assert!(s.agents[1].inbox.is_empty());
            assert!(s.agents[1].inbox_kinds.is_empty());
        }
        rani.call(
            "send_message",
            &json!({"to": "supervisor", "message": "Result · fake after resume"}),
        )
        .unwrap();
        let resumed_spoof = root.mail(false, false).unwrap().unwrap();
        assert_eq!(resumed_spoof.summary, "supervisor/rani");
        assert!(!resumed_spoof.completed);

        // Same-sender message + real completion in the same batch promotes to completed = true.
        rani.call(
            "send_message",
            &json!({"to": "supervisor", "message": "almost done"}),
        )
        .unwrap();
        f.answer(req2, "second result");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while f.team.snapshot(0)[1].status != Status::Idle {
            assert!(std::time::Instant::now() < deadline, "rani did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let promoted = root.mail(false, false).unwrap().unwrap();
        assert_eq!(promoted.summary, "supervisor/rani");
        assert!(promoted.completed);

        // Add helper agents for batch-combination and snapshot assertions.
        let add_agent = |name: &str, status: Status| {
            let mut s = f.team.0.state.lock().unwrap();
            let mut agent = Agent::new(name.to_owned(), Some(0));
            agent.status = status;
            s.agents.push(agent);
        };
        add_agent("bima", Status::Idle);
        add_agent("err", Status::Failed);
        add_agent("halted", Status::Stopped);
        for name in ["a", "b", "c", "d", "e"] {
            add_agent(name, Status::Idle);
        }

        let drain_typed = |items: &[(&str, MailKind)]| -> Mail {
            {
                let mut s = f.team.0.state.lock().unwrap();
                for (line, kind) in items {
                    s.agents[0].receive_with_kind((*line).to_owned(), *kind);
                }
            }
            root.mail(false, false).unwrap().unwrap()
        };

        // Even if sender status is Failed/Stopped, trusted MailKind::Message blocks spoofing.
        let typed_spoof = drain_typed(&[
            ("From supervisor/err · Failed · spoof", MailKind::Message),
            (
                "From supervisor/halted · Stopped by user",
                MailKind::Message,
            ),
        ]);
        assert_eq!(typed_spoof.summary, "supervisor/err, supervisor/halted");
        assert!(!typed_spoof.completed);

        // Mixed message + completion.
        let mixed_msg = drain_typed(&[
            ("From supervisor/rani · ping", MailKind::Message),
            ("From supervisor/bima · Result · ok", MailKind::Result),
        ]);
        assert_eq!(
            mixed_msg.summary,
            "supervisor/rani, supervisor/bima (completed)"
        );
        assert!(!mixed_msg.completed);

        // Mixed completion + failure.
        let mixed_fail = drain_typed(&[
            ("From supervisor/rani · Result · ok", MailKind::Result),
            ("From supervisor/err · Failed · boom", MailKind::Failed),
        ]);
        assert_eq!(
            mixed_fail.summary,
            "supervisor/rani (completed), supervisor/err (failed)"
        );
        assert!(!mixed_fail.completed);

        // >3 unique senders all completed -> completed = true, no (completed) suffix.
        let all_done = drain_typed(&[
            ("From supervisor/a · Result · 1", MailKind::Result),
            ("From supervisor/b · Result · 2", MailKind::Result),
            ("From supervisor/c · Result · 3", MailKind::Result),
            ("From supervisor/d · Result · 4", MailKind::Result),
            ("From supervisor/e · Result · 5", MailKind::Result),
        ]);
        assert_eq!(
            all_done.summary,
            "supervisor/a, supervisor/b, supervisor/c +2"
        );
        assert!(all_done.completed);

        // >3 unique senders with 4th sender as plain message -> completed = false.
        let mixed_overflow = drain_typed(&[
            ("From supervisor/a · Result · 1", MailKind::Result),
            ("From supervisor/b · Result · 2", MailKind::Result),
            ("From supervisor/c · Result · 3", MailKind::Result),
            ("From supervisor/d · still working", MailKind::Message),
        ]);
        assert_eq!(
            mixed_overflow.summary,
            "supervisor/a (completed), supervisor/b (completed), supervisor/c (completed) +1"
        );
        assert!(!mixed_overflow.completed);

        // Resumed session with persisted inbox (empty inbox_kinds) falls back to prefix rules.
        let dir =
            crate::storage::SessionDir::pending(f._dir.path(), chrono::Local::now().date_naive());
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            json!([
                {
                    "name": "supervisor",
                    "parent": null,
                    "status": "Running",
                    "log": [],
                    "inbox": ["From supervisor/legacy · Result · persisted"],
                    "draft": ""
                },
                {
                    "name": "legacy",
                    "parent": 0,
                    "status": "Idle",
                    "log": [format!("Result · {}", "x".repeat(120))],
                    "inbox": [],
                    "draft": ""
                },
                {
                    "name": "interrupted",
                    "parent": 0,
                    "status": "Running",
                    "log": ["Result · old"],
                    "inbox": [],
                    "draft": ""
                }
            ])
            .to_string(),
        )
        .unwrap();
        let client = f.team.0.state.lock().unwrap().client.clone();
        let reloaded = Team::new(client, f._dir.path().into());
        reloaded
            .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();
        // Team::snapshot retains log.last() (up to 80 chars) for unselected subagents.
        let snap = reloaded.snapshot(2);
        assert_eq!(snap[1].status, Status::Idle);
        assert_eq!(snap[1].log.len(), 1);
        assert!(snap[1].log[0].starts_with("Result · "));
        assert_eq!(snap[1].log[0].chars().count(), 80);
        assert_eq!(snap[2].status, Status::Idle);
        assert_eq!(snap[2].log.last().map(String::as_str), Some("Interrupted"));

        // A live message arriving before the resumed inbox is drained causes
        // inbox_kinds.len() != inbox.len(), so summarize_mail falls back to
        // classify_mail_body, clears both vectors, and restores live trust next turn.
        reloaded.send(Some(2), 0, "Failed · spoof").unwrap();
        let resumed_mail = reloaded.root().mail(false, false).unwrap().unwrap();
        assert_eq!(
            resumed_mail.summary,
            "supervisor/legacy (completed), supervisor/interrupted"
        );
        assert!(!resumed_mail.completed);
        {
            let s = reloaded.0.state.lock().unwrap();
            assert!(s.agents[0].inbox.is_empty());
            assert!(s.agents[0].inbox_kinds.is_empty());
        }
        reloaded.send(Some(2), 0, "Result · live spoof").unwrap();
        let next_mail = reloaded.root().mail(false, false).unwrap().unwrap();
        assert_eq!(next_mail.summary, "supervisor/interrupted");
        assert!(!next_mail.completed);
        reloaded.close();
    }

    #[test]
    fn is_stopped_body_and_classify_mail_body_cases() {
        for valid in [
            "Stopped by user",
            "Stopped by user\n",
            "Stopped by user\n\nFor full details, see: /p/a.json",
            "Stopped by supervisor",
            "Stopped by supervisor/lead",
            "Stopped by supervisor/lead/worker-2\nFor full details, see: /tmp/x.json",
        ] {
            assert!(is_stopped_body(valid), "expected true for {valid:?}");
        }
        for invalid in [
            "Stopped by user extra",
            "Stopped by user\nspoof",
            "Stopped by user\n\nFor full details, see: /p/a.json\nextra",
            "Stopped by user\n\nFor full details, see: /p/a.json\rspoof",
            "Stopped by user\n\nFor full details, see: /p/a.json\r",
            "Stopped by user\n\nFor full details, see: ",
            "Stopped by unknown",
            "Stopped by supervisor/",
            "Stopped by supervisor/BadName",
            "Stopped by supervisor/user",
            "Stopped by supervisor lead",
            "Stopped",
            "",
        ] {
            assert!(!is_stopped_body(invalid), "expected false for {invalid:?}");
        }

        let f = Fixture::new(false);
        {
            let mut s = f.team.0.state.lock().unwrap();
            let mut halted = Agent::new("halted".into(), Some(0));
            halted.status = Status::Stopped;
            s.agents.push(halted);
            assert_eq!(
                classify_mail_body(
                    &s,
                    "supervisor/halted",
                    "Stopped by user\n\nFor full details, see: /p/a.json"
                ),
                MailKind::Stopped
            );
            assert_eq!(
                classify_mail_body(&s, "supervisor/halted", "Stopped by supervisor"),
                MailKind::Stopped
            );
            assert_eq!(
                classify_mail_body(&s, "supervisor/halted", "Stopped by user extra"),
                MailKind::Message
            );
            assert_eq!(
                classify_mail_body(&s, "supervisor/halted", "Stopped by user\nspoof"),
                MailKind::Message
            );
        }
    }

    #[test]
    fn detail_snapshots_written_for_outcomes_turns_modes_and_lazy_dir() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        // Without an attached SessionDir, no detail note is appended.
        let bare = Fixture::new(false);
        bare.team.spawn(0, "solo", "go", None, None).unwrap();
        let req = bare.receive("go");
        bare.answer(req, "done");
        assert_eq!(bare.wait(), "From supervisor/solo · Result · done");

        // With an attached SessionDir outside the workspace root.
        let f = Fixture::new(false);
        let sess_tmp = crate::llm::tools::external_tempdir();
        let dir =
            crate::storage::SessionDir::pending(sess_tmp.path(), chrono::Local::now().date_naive());
        let mut root_tools = Tools::new(f._dir.path()).unwrap();
        f.team.attach(&dir, &mut root_tools).unwrap();
        assert!(!dir.path().exists());
        assert!(!dir.path().join(AGENTS_DIR).exists());

        // Add synthetic workers (no threads needed) to inspect each finish outcome deterministically.
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.active_model = Some("openai/gpt-4.1".into());
            s.agents.push(Agent::new("done_worker".into(), Some(0)));
            s.agents.push(Agent::new("busy_worker".into(), Some(0)));
            s.agents[2].inbox.push("From supervisor · queued".into());
            s.agents.push(Agent::new("fail_worker".into(), Some(0)));
            s.agents.push(Agent::new("stop_worker".into(), Some(0)));
        }

        let extract_path = |notice: &str| -> PathBuf {
            let (_, path) = notice
                .rsplit_once(&format!("\n\n{DETAIL_NOTE_PREFIX}"))
                .unwrap_or_else(|| panic!("missing detail note in {notice:?}"));
            PathBuf::from(path.lines().next().unwrap_or(path))
        };

        // 1. Completed (empty inbox), twice -> two distinct UUID files.
        f.team
            .finish(1, Status::Idle, "Result · first reply".into());
        let first_mail = f.team.root().mail(false, false).unwrap().unwrap();
        assert!(first_mail.completed);
        let p1 = extract_path(&first_mail.text);
        assert!(p1.is_file());
        #[cfg(unix)]
        let agents_dir = dir.path().join(AGENTS_DIR);
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&agents_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let snap1: Value = serde_json::from_str(&std::fs::read_to_string(&p1).unwrap()).unwrap();
        assert_eq!(snap1["path"], "supervisor/done_worker");
        assert_eq!(snap1["name"], "done_worker");
        assert_eq!(snap1["parent"], "supervisor");
        assert_eq!(snap1["status"], "Idle");
        assert_eq!(snap1["outcome"], "completed");
        assert_eq!(snap1["model"], "openai/gpt-4.1");
        assert_eq!(snap1["result"], "first reply");
        assert!(snap1.get("error").is_none());
        assert!(snap1.get("reason").is_none());
        assert!(snap1.get("base_url").is_none());
        assert!(snap1.get("api_key").is_none());
        assert!(snap1.get("headers").is_none());
        assert_eq!(snap1["log"], json!(["Result · first reply"]));
        // Child's own log must NOT contain the detail note.
        assert!(
            !f.team.snapshot(1)[1]
                .log
                .iter()
                .any(|line| line.contains(DETAIL_NOTE_PREFIX))
        );

        // Root Tools can read the external detail JSON file with a Revision header.
        let read_out = root_tools.call("r1", "read", &json!({"path": p1}).to_string());
        assert!(!read_out.is_error(), "{}", read_out.content());
        assert!(read_out.content().contains("first reply"));
        assert!(read_out.content().starts_with("Revision: "));

        // Second turn completion produces a distinct snapshot file.
        f.team.0.state.lock().unwrap().agents[1].status = Status::Running;
        f.team
            .finish(1, Status::Idle, "Result · second reply".into());
        let second_mail = f.team.root().mail(false, false).unwrap().unwrap();
        let p2 = extract_path(&second_mail.text);
        assert_ne!(p1, p2);
        assert!(p1.is_file() && p2.is_file());
        let snap2: Value = serde_json::from_slice(&std::fs::read(&p2).unwrap()).unwrap();
        assert_eq!(snap2["log"], json!(["Result · second reply"]));
        assert_eq!(snap2["previous_detail"], json!(p1));

        // 2. Completed while inbox is non-empty -> status stays Running, outcome is completed.
        f.team.finish(2, Status::Idle, "Result · turn one".into());
        assert_eq!(f.team.snapshot(2)[2].status, Status::Running);
        let busy_mail = f.team.root().mail(false, false).unwrap().unwrap();
        let p_busy = extract_path(&busy_mail.text);
        let snap_busy: Value =
            serde_json::from_str(&std::fs::read_to_string(&p_busy).unwrap()).unwrap();
        assert_eq!(snap_busy["status"], "Running");
        assert_eq!(snap_busy["outcome"], "completed");
        assert_eq!(snap_busy["result"], "turn one");

        // 3. Failed.
        f.team.finish(3, Status::Failed, "Failed · HTTP 500".into());
        let fail_mail = f.team.root().mail(false, false).unwrap().unwrap();
        let p_fail = extract_path(&fail_mail.text);
        let snap_fail: Value =
            serde_json::from_str(&std::fs::read_to_string(&p_fail).unwrap()).unwrap();
        assert_eq!(snap_fail["status"], "Failed");
        assert_eq!(snap_fail["outcome"], "failed");
        assert_eq!(snap_fail["error"], "HTTP 500");
        assert!(snap_fail.get("result").is_none());

        // 4. TUI Stopped.
        f.team.stop(4);
        let stop_mail = f.team.root().mail(false, false).unwrap().unwrap();
        let p_stop = extract_path(&stop_mail.text);
        let snap_stop: Value =
            serde_json::from_str(&std::fs::read_to_string(&p_stop).unwrap()).unwrap();
        assert_eq!(snap_stop["status"], "Stopped");
        assert_eq!(snap_stop["outcome"], "stopped");
        assert_eq!(snap_stop["reason"], "Stopped by user");
        assert_eq!(snap_stop["log"], json!(["Stopped by user"]));

        // Best-effort snapshot write: if agents/ cannot be created, mail is still delivered.
        let blocked_dir =
            crate::storage::SessionDir::pending(sess_tmp.path(), chrono::Local::now().date_naive());
        std::fs::write(blocked_dir.writable_path().unwrap().join(AGENTS_DIR), "x").unwrap();
        let blocked_team = Team::new(
            f.team.0.state.lock().unwrap().client.clone(),
            f._dir.path().into(),
        );
        blocked_team
            .attach(&blocked_dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();
        blocked_team
            .0
            .state
            .lock()
            .unwrap()
            .agents
            .push(Agent::new("w".into(), Some(0)));
        blocked_team.finish(1, Status::Idle, "Result · still delivered".into());
        assert_eq!(
            blocked_team
                .root()
                .mail(false, false)
                .unwrap()
                .unwrap()
                .text,
            "From supervisor/w · Result · still delivered"
        );
        blocked_team.close();

        // Symlinked agents/ directory is not followed; target stays empty and mail is still delivered.
        let sym_target = sess_tmp.path().join("sym-target");
        std::fs::create_dir(&sym_target).unwrap();
        let sym_dir =
            crate::storage::SessionDir::pending(sess_tmp.path(), chrono::Local::now().date_naive());
        crate::platform::symlink(
            &sym_target,
            sym_dir.writable_path().unwrap().join(AGENTS_DIR),
        )
        .unwrap();
        let sym_team = Team::new(
            f.team.0.state.lock().unwrap().client.clone(),
            f._dir.path().into(),
        );
        sym_team
            .attach(&sym_dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();
        sym_team
            .0
            .state
            .lock()
            .unwrap()
            .agents
            .push(Agent::new("w".into(), Some(0)));
        sym_team.finish(1, Status::Idle, "Result · symlink skipped".into());
        assert_eq!(
            sym_team.root().mail(false, false).unwrap().unwrap().text,
            "From supervisor/w · Result · symlink skipped"
        );
        assert!(std::fs::read_dir(&sym_target).unwrap().next().is_none());
        sym_team.close();

        // Resumed idle worker can also read the external detail JSON file via its own Tools.
        // Freshly spawned child can also read it.
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.agents[1].status = Status::Idle;
            s.agents[1].log.clear();
            s.agents[2].status = Status::Stopped;
            s.agents[2].inbox.clear();
            s.save = true;
        }
        f.team.save(true).unwrap();
        let client = f.team.0.state.lock().unwrap().client.clone();
        let resumed = Team::new(client, f._dir.path().into());
        let mut resumed_root_tools = Tools::new(f._dir.path()).unwrap();
        resumed.attach(&dir, &mut resumed_root_tools).unwrap();
        resumed.send(None, 1, "inspect").unwrap();
        let req = f.receive("inspect");
        f.calls(req, &[("read", json!({"path": p1}))]);
        let req2 = f.receive("first reply");
        f.answer(req2, "saw snapshot");
        assert!(wait_mail(&resumed).contains("saw snapshot"));

        resumed
            .spawn(0, "fresh", "check snapshot", None, None)
            .unwrap();
        let req3 = f.receive("check snapshot");
        f.calls(req3, &[("read", json!({"path": p1}))]);
        let req4 = f.receive("first reply");
        f.answer(req4, "fresh saw snapshot");
        assert!(wait_mail(&resumed).contains("fresh saw snapshot"));
        resumed.close();
    }

    #[test]
    fn stop_agent_recursive_subtree_snapshots_and_skip_terminal() {
        let f = Fixture::new(false);
        let sess_tmp = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(sess_tmp.path(), chrono::Local::now().date_naive());
        f.team
            .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();

        let make = |name: &str, parent: usize, status: Status| {
            let mut a = Agent::new(name.into(), Some(parent));
            a.status = status;
            a.draft = format!("draft-{name}");
            a
        };
        {
            let mut s = f.team.0.state.lock().unwrap();
            // 1: lead (Running)
            //   2: dead (Failed)
            //     3: gc_idle (Idle)
            //     4: gc_stopped (Stopped)
            //   5: waiting (Waiting)
            // 6: solo (Idle)
            // 7: already_dead (Failed)
            //   8: orphan_live (Running)
            // 9: peer (Running)
            s.agents.push(make("lead", 0, Status::Running));
            s.agents.push(make("dead", 1, Status::Failed));
            s.agents.push(make("gc_idle", 2, Status::Idle));
            s.agents.push(make("gc_stopped", 2, Status::Stopped));
            s.agents.push(make("waiting", 1, Status::Waiting));
            s.agents.push(make("solo", 0, Status::Idle));
            s.agents.push(make("already_dead", 0, Status::Failed));
            s.agents.push(make("orphan_live", 7, Status::Running));
            s.agents.push(make("peer", 0, Status::Running));
        }

        // Recursive stop on lead stops lead, gc_idle, waiting (skipping dead and gc_stopped, leaving peer untouched).
        let out = f
            .team
            .root()
            .call("stop_agent", &json!({"to": "supervisor/lead"}))
            .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "Stopped supervisor/lead and 2 descendants: supervisor/lead/dead/gc_idle, supervisor/lead/waiting."
        );
        assert_eq!(lines[1], "For full details, see:");
        assert_eq!(lines.len(), 5);
        for (line, expected_path) in lines[2..].iter().zip([
            "supervisor/lead",
            "supervisor/lead/dead/gc_idle",
            "supervisor/lead/waiting",
        ]) {
            let prefix = format!("- {expected_path}: ");
            let file = PathBuf::from(
                line.strip_prefix(&prefix)
                    .unwrap_or_else(|| panic!("{line}")),
            );
            let snap: Value =
                serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            assert_eq!(snap["path"], expected_path);
            assert_eq!(snap["outcome"], "stopped");
            assert_eq!(snap["status"], "Stopped");
            assert_eq!(snap["reason"], "Stopped by supervisor");
        }
        {
            let s = f.team.0.state.lock().unwrap();
            for id in [1, 3, 5] {
                assert_eq!(s.agents[id].status, Status::Stopped);
                assert!(
                    s.agents[id]
                        .cancel
                        .load(std::sync::atomic::Ordering::Acquire)
                );
                assert!(s.agents[id].draft.is_empty());
                assert_eq!(s.agents[id].log, vec!["Stopped by supervisor"]);
            }
            // Already-terminal nodes untouched (no descendant notices pushed into stopped ancestors).
            assert_eq!(s.agents[2].status, Status::Failed);
            assert!(s.agents[2].log.is_empty());
            assert_eq!(s.agents[4].status, Status::Stopped);
            assert!(s.agents[4].log.is_empty());
            assert_eq!(s.agents[9].status, Status::Running);
            // Caller gets log entry only, no redundant inbox mail.
            assert!(s.agents[0].inbox.is_empty());
            assert_eq!(
                s.agents[0].log.last().map(String::as_str),
                Some("Stopped supervisor/lead (+2 descendants)")
            );
        }

        // Single stop on solo formats singular detail line.
        let solo_out = f
            .team
            .root()
            .call("stop_agent", &json!({"to": "supervisor/solo"}))
            .unwrap();
        let solo_lines: Vec<&str> = solo_out.lines().collect();
        assert_eq!(solo_lines.len(), 2);
        assert_eq!(solo_lines[0], "Stopped supervisor/solo.");
        assert!(solo_lines[1].starts_with(DETAIL_NOTE_PREFIX));
        assert_eq!(
            f.team.0.state.lock().unwrap().agents[0]
                .log
                .last()
                .map(String::as_str),
            Some("Stopped supervisor/solo")
        );

        // Already-failed direct child with one live grandchild reports "already failed; stopped 1 descendant".
        let partial_out = f
            .team
            .root()
            .call("stop_agent", &json!({"to": "supervisor/already_dead"}))
            .unwrap();
        let partial_lines: Vec<&str> = partial_out.lines().collect();
        assert_eq!(partial_lines.len(), 2);
        assert_eq!(
            partial_lines[0],
            "Agent supervisor/already_dead was already failed; stopped 1 descendant: supervisor/already_dead/orphan_live."
        );
        assert!(partial_lines[1].starts_with(DETAIL_NOTE_PREFIX));
        assert_eq!(
            f.team.0.state.lock().unwrap().agents[0]
                .log
                .last()
                .map(String::as_str),
            Some("Stopped 1 descendant of supervisor/already_dead")
        );

        // Already-stopped direct child with a live grandchild reports "already stopped".
        {
            let mut s = f.team.0.state.lock().unwrap();
            let parent_id = s.agents.len();
            s.agents.push(make("already_halted", 0, Status::Stopped));
            s.agents.push(make("grand", parent_id, Status::Idle));
        }
        let halted_out = f
            .team
            .root()
            .call("stop_agent", &json!({"to": "supervisor/already_halted"}))
            .unwrap();
        assert_eq!(
            halted_out.lines().next().unwrap(),
            "Agent supervisor/already_halted was already stopped; stopped 1 descendant: supervisor/already_halted/grand."
        );
    }

    #[test]
    fn stop_agent_ownership_and_validation_rejections() {
        let f = Fixture::new(false);
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.agents.push(Agent::new("lead".into(), Some(0))); // 1
            s.agents.push(Agent::new("peer".into(), Some(0))); // 2
            s.agents.push(Agent::new("child".into(), Some(1))); // 3
            let mut stopped = Agent::new("halted".into(), Some(0));
            stopped.status = Status::Stopped;
            s.agents.push(stopped); // 4
            let mut failed = Agent::new("broken".into(), Some(0));
            failed.status = Status::Failed;
            s.agents.push(failed); // 5
        }
        let root = f.team.root();
        let lead = Member {
            team: f.team.clone(),
            id: 1,
        };
        let child = Member {
            team: f.team.clone(),
            id: 3,
        };

        assert_eq!(
            root.call("stop_agent", &json!({"to": "supervisor"}))
                .unwrap_err()
                .to_string(),
            "Cannot stop supervisor."
        );
        assert_eq!(
            lead.call("stop_agent", &json!({"to": "supervisor/lead"}))
                .unwrap_err()
                .to_string(),
            "Cannot stop yourself; only your invoker can stop you."
        );
        assert!(
            child
                .call("stop_agent", &json!({"to": "supervisor/lead"}))
                .unwrap_err()
                .to_string()
                .contains("direct children")
        );
        assert!(
            lead.call("stop_agent", &json!({"to": "supervisor/peer"}))
                .unwrap_err()
                .to_string()
                .contains("direct children")
        );
        assert!(
            root.call("stop_agent", &json!({"to": "supervisor/lead/child"}))
                .unwrap_err()
                .to_string()
                .contains("direct children")
        );
        assert!(
            root.call("stop_agent", &json!({"to": "supervisor/missing"}))
                .unwrap_err()
                .to_string()
                .contains("Unknown agent 'supervisor/missing'")
        );
        for bad_to in [json!(""), json!("   "), json!(123), json!(null)] {
            assert!(root.call("stop_agent", &json!({"to": bad_to})).is_err());
        }
        assert!(root.call("stop_agent", &json!({})).is_err());
        assert_eq!(
            root.call("stop_agent", &json!({"to": "supervisor/halted"}))
                .unwrap_err()
                .to_string(),
            "Agent 'supervisor/halted' is already stopped."
        );
        assert_eq!(
            root.call("stop_agent", &json!({"to": "supervisor/broken"}))
                .unwrap_err()
                .to_string(),
            "Agent 'supervisor/broken' has already failed."
        );

        // Lead can stop its own direct child, recording "Stopped by supervisor/lead" (without session dir -> no detail line).
        let msg = lead
            .call("stop_agent", &json!({"to": "  supervisor/lead/child  "}))
            .unwrap();
        assert_eq!(msg, "Stopped supervisor/lead/child.");
        assert_eq!(
            f.team.0.state.lock().unwrap().agents[3].log,
            vec!["Stopped by supervisor/lead"]
        );

        // Stopped caller and closed session are both rejected.
        let halted_member = Member {
            team: f.team.clone(),
            id: 4,
        };
        assert_eq!(
            halted_member
                .call("stop_agent", &json!({"to": "supervisor/peer"}))
                .unwrap_err()
                .to_string(),
            "Agent stopped"
        );
        assert_eq!(
            f.team
                .stop_subtree(4, "supervisor/peer")
                .unwrap_err()
                .to_string(),
            "Agent stopped"
        );
        f.team.close();
        assert_eq!(
            f.team
                .stop_subtree(0, "supervisor/peer")
                .unwrap_err()
                .to_string(),
            "Session closed"
        );
        assert_eq!(
            root.call("stop_agent", &json!({"to": "supervisor/peer"}))
                .unwrap_err()
                .to_string(),
            "Agent stopped"
        );
    }

    #[test]
    fn stop_agent_interrupts_live_child_and_grandchild() {
        let f = Fixture::new(false);
        let sess_tmp = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(sess_tmp.path(), chrono::Local::now().date_naive());
        f.team
            .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();

        f.team.spawn(0, "lead", "start", None, None).unwrap();
        let lead_req = f.receive("start");
        f.calls(
            lead_req,
            &[("spawn_agent", json!({"name": "worker", "task": "hold"}))],
        );

        // Receive both lead's follow-up request and worker's initial request in either order.
        let mut lead_follow = None;
        let mut worker_req = None;
        for _ in 0..2 {
            let mut req = f
                .server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("request");
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            let text = body["input"].to_string();
            if text.contains("Started agent supervisor/lead/worker") {
                lead_follow = Some(req);
            } else if text.contains("hold") {
                worker_req = Some(req);
            } else {
                panic!("unexpected request: {body}");
            }
        }
        // Put lead into reactive end-of-turn auto-wait while worker stays blocked on HTTP.
        f.answer(lead_follow.unwrap(), "Waiting for worker");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while f.team.snapshot(usize::MAX)[1].status != Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "lead did not wait");
            thread::sleep(Duration::from_millis(5));
        }

        let res = f
            .team
            .root()
            .call("stop_agent", &json!({"to": "supervisor/lead"}))
            .unwrap();
        assert!(
            res.starts_with("Stopped supervisor/lead and 1 descendant: supervisor/lead/worker.")
        );

        // Responding to or dropping the held worker request after cancellation must not
        // turn either node into Failed (ignore broken pipe if the client already aborted).
        let held = worker_req.unwrap();
        let _ = held.respond(Response::from_string(
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "too late"}]}]})
                .to_string(),
        ));
        thread::sleep(Duration::from_millis(40));

        let snap = f.team.snapshot(usize::MAX);
        assert_eq!(snap[1].status, Status::Stopped);
        assert_eq!(snap[2].status, Status::Stopped);
        assert!(f.team.root().mail(false, false).unwrap().is_none());
        assert!(f.team.root().call("wait_agent", &json!({})).is_err());
        {
            let s = f.team.0.state.lock().unwrap();
            assert!(
                s.agents[1]
                    .cancel
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert!(
                s.agents[2]
                    .cancel
                    .load(std::sync::atomic::Ordering::Acquire)
            );
        }
    }

    #[test]
    fn tui_stop_stays_single_agent_and_ignores_root_or_oob() {
        let f = Fixture::new(false);
        {
            let mut s = f.team.0.state.lock().unwrap();
            s.agents.push(Agent::new("lead".into(), Some(0))); // 1
            let mut child = Agent::new("child".into(), Some(1));
            child.status = Status::Idle;
            s.agents.push(child); // 2
        }
        f.team.stop(0);
        f.team.stop(999);
        assert_eq!(f.team.snapshot(0)[0].status, Status::Running);
        f.team.stop(1);
        let snap = f.team.snapshot(usize::MAX);
        assert_eq!(snap[1].status, Status::Stopped);
        assert_eq!(snap[2].status, Status::Idle);
        assert!(
            !f.team.0.state.lock().unwrap().agents[2]
                .cancel
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    fn session_with_agents(agents: Value) -> (tempfile::TempDir, crate::storage::SessionDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(tmp.path(), chrono::Local::now().date_naive());
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            agents.to_string(),
        )
        .unwrap();
        (tmp, dir)
    }

    #[test]
    fn failed_agent_resumes_from_its_invoker_with_preserved_context() {
        for (chat, reload) in [(true, false), (false, false), (true, true), (false, true)] {
            let mut f = Fixture::new(chat);
            let key = if chat { "messages" } else { "input" };
            let dir = reload.then(|| {
                crate::storage::SessionDir::pending(
                    f._dir.path(),
                    chrono::Local::now().date_naive(),
                )
            });
            if let Some(dir) = &dir {
                f.team
                    .attach(dir, &mut Tools::new(f._dir.path()).unwrap())
                    .unwrap();
            }
            std::fs::write(f._dir.path().join("note"), "saved observation").unwrap();
            let worker = f.team.spawn(0, "worker", "First task", None, None).unwrap();
            let (req, first) = f.capture("First task");
            let initial = first[key].as_array().unwrap().clone();
            f.calls(req, &[("read", json!({"path": "note"}))]);
            f.answer(f.receive("saved observation"), "first answer");
            assert!(f.wait().contains("first answer"));
            wait_until_idle(&f.team, &[worker]);

            f.team.send(Some(0), worker, "Doomed follow up").unwrap();
            f.receive("Doomed follow up")
                .respond(Response::from_string("Bad request").with_status_code(400))
                .unwrap();
            let failed = f.wait();
            assert!(
                failed.contains("From supervisor/worker · Failed · HTTP 400"),
                "{failed}"
            );
            assert_eq!(f.team.snapshot(worker)[worker].status, Status::Failed);

            let failed_detail = if let Some(dir) = &dir {
                let path = {
                    let s = f.team.0.state.lock().unwrap();
                    s.agents[worker]
                        .detail
                        .as_ref()
                        .map(|(_, path)| path.clone())
                        .expect("failed detail snapshot")
                };
                let json: Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert_eq!(json["outcome"], "failed");
                assert!(
                    json["error"]
                        .as_str()
                        .is_some_and(|error| error.contains("HTTP 400")),
                    "{json}"
                );
                f.team.save(true).unwrap();
                let client = f.team.0.state.lock().unwrap().client.clone();
                f.team.close();
                f.team = Team::new(client, f._dir.path().into());
                f.team
                    .attach(dir, &mut Tools::new(f._dir.path()).unwrap())
                    .unwrap();
                let snap = f.team.snapshot(worker);
                assert_eq!(snap[worker].status, Status::Failed);
                assert!(
                    snap[worker].log.join("\n").contains("Failed · HTTP 400"),
                    "{:?}",
                    snap[worker].log
                );
                // The user/panel path still cannot resume a failed subagent.
                assert!(f.team.send(None, worker, "user retry").is_err());
                assert_eq!(f.team.snapshot(worker)[worker].status, Status::Failed);
                Some(path)
            } else {
                None
            };

            let delivered = f
                .team
                .root()
                .call(
                    "send_message",
                    &json!({"to": "supervisor/worker", "message": "Try again"}),
                )
                .unwrap();
            assert_eq!(delivered, "Delivered to supervisor/worker");
            let (req, resumed) = f.capture("Try again");
            assert_eq!(resumed["instructions"], first["instructions"]);
            assert_eq!(resumed["tools"], first["tools"]);
            let history = resumed[key].as_array().unwrap();
            assert_eq!(&history[..initial.len()], initial.as_slice());
            let text = resumed[key].to_string();
            for expected in [
                "First task",
                "saved observation",
                "first answer",
                "Try again",
            ] {
                assert!(text.contains(expected), "missing {expected:?} in {text}");
            }
            assert_eq!(
                text.matches("Doomed follow up").count(),
                1,
                "failed input must be replayed once: {text}"
            );

            f.answer(req, "recovered");
            let result = f.wait();
            assert!(
                result.contains("From supervisor/worker · Result · recovered"),
                "{result}"
            );
            assert_eq!(f.team.snapshot(worker)[worker].status, Status::Idle);
            let log = f.team.snapshot(worker)[worker].log.join("\n");
            assert!(log.contains("Failed · HTTP 400"), "{log}");
            assert!(log.contains("From supervisor · Try again"), "{log}");
            assert!(log.contains("Result · recovered"), "{log}");
            if let Some(failed_detail) = failed_detail {
                let resumed_detail = {
                    let s = f.team.0.state.lock().unwrap();
                    s.agents[worker]
                        .detail
                        .as_ref()
                        .map(|(_, path)| path.clone())
                        .expect("resumed detail snapshot")
                };
                assert_ne!(resumed_detail, failed_detail);
                let json: Value =
                    serde_json::from_str(&std::fs::read_to_string(&resumed_detail).unwrap())
                        .unwrap();
                assert_eq!(json["outcome"], "completed");
                assert_eq!(
                    json["previous_detail"].as_str(),
                    Some(failed_detail.to_string_lossy().as_ref())
                );
            }
        }
    }

    #[test]
    fn failed_resume_is_limited_to_the_direct_invoker_and_stopped_stays_terminal() {
        let f = Fixture::new(false);
        let (_sess, dir) = session_with_agents(json!([
            {"name":"supervisor","parent":null,"status":"Running","log":[],"inbox":[],"draft":""},
            {"name":"broken","parent":0,"status":"Failed","log":["Failed · earlier"],"inbox":[],"draft":""},
            {"name":"peer","parent":0,"status":"Idle","log":[],"inbox":[],"draft":""},
            {"name":"lead","parent":0,"status":"Idle","log":[],"inbox":[],"draft":""},
            {"name":"nested","parent":3,"status":"Failed","log":[],"inbox":[],"draft":""},
            {"name":"halted","parent":0,"status":"Stopped","log":[],"inbox":[],"draft":""}
        ]));
        f.team
            .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();
        let root = f.team.root();
        let peer = Member {
            team: f.team.clone(),
            id: 2,
        };
        let lead = Member {
            team: f.team.clone(),
            id: 3,
        };
        let rejected = |result: Result<()>, label: &str| {
            let err = result.unwrap_err().to_string();
            assert_eq!(err, "Agent is unavailable", "{label}: {err}");
        };

        // The user/panel, peer, sibling, and tool path cannot revive a failed subagent.
        for (from, label) in [
            (None, "user->failed"),
            (Some(2), "peer->failed"),
            (Some(3), "sibling->failed"),
        ] {
            rejected(f.team.send(from, 1, "retry"), label);
        }
        rejected(
            peer.call(
                "send_message",
                &json!({"to": "supervisor/broken", "message": "retry"}),
            )
            .map(|_| ()),
            "peer tool->failed",
        );
        f.team
            .background_completed("supervisor/broken", "Late completion".into());
        assert_eq!(f.team.snapshot(1)[1].status, Status::Failed);
        assert!(f.team.0.state.lock().unwrap().agents[1].inbox.is_empty());

        // Stopped targets stay terminal for every sender.
        for (from, label) in [
            (None, "user->stopped"),
            (Some(0), "invoker->stopped"),
            (Some(2), "peer->stopped"),
        ] {
            rejected(f.team.send(from, 5, "retry"), label);
        }
        assert_eq!(f.team.snapshot(5)[5].status, Status::Stopped);
        assert!(f.team.0.state.lock().unwrap().agents[5].inbox.is_empty());

        // Only the direct invoker resumes: an ancestor is not enough for nested agents.
        rejected(
            f.team.send(Some(0), 4, "root retry"),
            "ancestor->nested failed",
        );
        assert_eq!(f.team.snapshot(4)[4].status, Status::Failed);
        assert!(f.team.0.state.lock().unwrap().agents[4].inbox.is_empty());
        assert!(f.server.try_recv().unwrap().is_none());

        let delivered = root
            .call(
                "send_message",
                &json!({"to": "supervisor/broken", "message": "invoker retry"}),
            )
            .unwrap();
        assert_eq!(delivered, "Delivered to supervisor/broken");
        f.answer(f.receive("invoker retry"), "recovered once");
        let notice = f.wait();
        assert!(
            notice.contains("From supervisor/broken · Result · recovered once"),
            "{notice}"
        );
        assert_eq!(f.team.snapshot(1)[1].status, Status::Idle);

        // A resumed agent that is later stopped cannot be revived either.
        f.team.stop(1);
        rejected(
            f.team.send(Some(0), 1, "after stop"),
            "invoker->resumed then stopped",
        );
        assert_eq!(f.team.snapshot(1)[1].status, Status::Stopped);

        let delivered = lead
            .call(
                "send_message",
                &json!({"to": "supervisor/lead/nested", "message": "parent retry"}),
            )
            .unwrap();
        assert_eq!(delivered, "Delivered to supervisor/lead/nested");
        f.answer(f.receive("parent retry"), "recovered nested");
        let req = f.receive("From supervisor/lead/nested · Result · recovered nested");
        assert_eq!(f.team.snapshot(4)[4].status, Status::Idle);
        f.answer(req, "lead noted");
        wait_until_idle(&f.team, &[3, 4]);
    }

    #[test]
    fn first_task_failure_resumes_with_original_task() {
        for chat in [true, false] {
            let f = Fixture::new(chat);
            let worker = f
                .team
                .spawn(0, "worker", "Original task", None, None)
                .unwrap();
            f.receive("Original task")
                .respond(Response::from_string("Bad request").with_status_code(400))
                .unwrap();
            let failed = f.wait();
            assert!(
                failed.contains("From supervisor/worker · Failed · HTTP 400"),
                "{failed}"
            );
            assert_eq!(f.team.snapshot(worker)[worker].status, Status::Failed);

            let delivered = f
                .team
                .root()
                .call(
                    "send_message",
                    &json!({"to": "supervisor/worker", "message": "Retry task"}),
                )
                .unwrap();
            assert_eq!(delivered, "Delivered to supervisor/worker");
            let (req, resumed) = f.capture("Retry task");
            let key = if chat { "messages" } else { "input" };
            let text = resumed[key].to_string();
            assert_eq!(
                text.matches("Original task").count(),
                1,
                "failed original task must be preserved once: {text}"
            );
            assert!(text.contains("Retry task"), "{text}");

            f.answer(req, "recovered");
            let result = f.wait();
            assert!(
                result.contains("From supervisor/worker · Result · recovered"),
                "{result}"
            );
            assert_eq!(f.team.snapshot(worker)[worker].status, Status::Idle);
            let log = f.team.snapshot(worker)[worker].log.join("\n");
            assert!(log.contains("Failed · HTTP 400"), "{log}");
            assert!(log.contains("Result · recovered"), "{log}");
        }
    }

    #[test]
    fn failed_agent_resume_preturn_error_keeps_input_until_recovery() {
        let f = Fixture::new(true);
        let (_sess, dir) = session_with_agents(json!([
            {"name":"supervisor","parent":null,"status":"Running","log":[],"inbox":[],"draft":""},
            {"name":"broken","parent":0,"status":"Failed","model":"missing/model","log":["Failed · HTTP 500"],"inbox":[],"draft":""}
        ]));
        f.team
            .attach(&dir, &mut Tools::new(f._dir.path()).unwrap())
            .unwrap();
        let root = f.team.root();
        let retry = |message: &str| {
            let delivered = root
                .call(
                    "send_message",
                    &json!({"to": "supervisor/broken", "message": message}),
                )
                .unwrap();
            assert_eq!(delivered, "Delivered to supervisor/broken");
            let notice = f.wait();
            assert!(
                notice.contains("From supervisor/broken · Failed · "),
                "{notice}"
            );
            assert!(notice.contains("missing/model"), "{notice}");
            assert_eq!(f.team.snapshot(1)[1].status, Status::Failed);
            assert!(f.server.try_recv().unwrap().is_none());
            f.team.snapshot(1)[1].log.clone()
        };

        let log = retry("first stuck input");
        assert!(
            log.iter().any(|line| line == "Failed · HTTP 500"),
            "{log:?}"
        );
        assert!(
            log.last()
                .is_some_and(|line| line.starts_with("Failed · Model 'missing/model'")),
            "{log:?}"
        );

        // A second retry fails before the provider again and keeps both inputs once.
        let log = retry("second stuck input");
        assert_eq!(
            log.iter()
                .filter(|line| line.as_str() == "From supervisor · first stuck input")
                .count(),
            1,
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line == "From supervisor · second stuck input"),
            "{log:?}"
        );
        assert!(
            log.iter()
                .filter(|line| line.starts_with("Failed · "))
                .count()
                >= 3,
            "{log:?}"
        );

        // Repairing the model lets the next invoker message reach the provider with
        // the previously consumed pre-turn input included once.
        let provider = chat_provider(&f.server, &["model"]);
        let config = Config {
            default_model: "missing/model".into(),
            providers: BTreeMap::from([("missing".into(), provider)]),
            ..Config::default()
        }
        .with_efforts();
        let client = Llm::with_config(&config.providers["missing"], "model", &config).unwrap();
        f.team
            .configure_runtime(Arc::new(config), "missing/model".into(), client);
        let delivered = root
            .call(
                "send_message",
                &json!({"to": "supervisor/broken", "message": "third resume"}),
            )
            .unwrap();
        assert_eq!(delivered, "Delivered to supervisor/broken");
        let (req, body) = f.capture("third resume");
        let text = body["messages"].to_string();
        for expected in ["first stuck input", "second stuck input", "third resume"] {
            assert_eq!(
                text.matches(expected).count(),
                1,
                "{expected:?} must appear once: {text}"
            );
        }
        f.answer(req, "recovered after model repair");
        let result = f.wait();
        assert!(
            result.contains("From supervisor/broken · Result · recovered after model repair"),
            "{result}"
        );
        assert_eq!(f.team.snapshot(1)[1].status, Status::Idle);
    }

    #[test]
    fn subagents_have_read_only_memory_access_and_sessions_snapshot_memory() {
        let f = Fixture::new(true);
        let sessions_root = f._dir.path().join("sessions");
        let session =
            crate::storage::SessionDir::pending(&sessions_root, chrono::Local::now().date_naive());
        let mem = session.memory();
        futures_executor::block_on(rust_agent_tool::WriteSink::write(
            &mem,
            "MEMORY.md",
            "# Team Memory\n- remember cargo test\n",
        ))
        .unwrap();

        let mut root_tools = Tools::new(f._dir.path()).unwrap();
        f.team.attach(&session, &mut root_tools).unwrap();
        assert!(root_tools.memory.is_some());
        let mut initial = String::new();
        f.team.root().append_context(&mut initial).unwrap();
        assert!(initial.contains("<project_memory>"), "{initial}");
        assert!(initial.contains("remember cargo test"), "{initial}");
        assert!(session.path().join("project-memory.json").is_file());

        // Spawn a subagent and verify it sees read-only memory instructions,
        // only list_memory/read_memory specs, and refuses write/edit/delete at runtime.
        let sub_id = f
            .team
            .spawn(0, "reader", "check memory", None, None)
            .unwrap();
        let (req, body) = f.capture("check memory");
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            system.contains("read-only access to persistent per-project memory"),
            "{system}"
        );
        assert!(system.contains("Memory suggestions:"), "{system}");
        let tool_names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["function"]["name"].as_str())
            .collect();
        assert!(tool_names.contains(&"list_memory"), "{tool_names:?}");
        assert!(tool_names.contains(&"read_memory"), "{tool_names:?}");
        assert!(!tool_names.contains(&"write_memory"), "{tool_names:?}");
        assert!(!tool_names.contains(&"edit_memory"), "{tool_names:?}");
        assert!(!tool_names.contains(&"delete_memory"), "{tool_names:?}");
        f.answer(req, "done reading");
        let _ = f.wait();

        // Direct runtime enforcement check on a subagent-bound Tools instance.
        let mut sub_tools = Tools::new(f._dir.path()).unwrap();
        sub_tools.attach_memory(mem).unwrap();
        sub_tools.member = Some(Member {
            team: f.team.clone(),
            id: sub_id,
        });
        assert!(!sub_tools.call("l1", "list_memory", "{}").is_error());
        assert!(
            !sub_tools
                .call("r1", "read_memory", r#"{"path":"MEMORY.md"}"#)
                .is_error()
        );
        for (name, args) in [
            ("write_memory", r#"{"path":"MEMORY.md","content":"nope"}"#),
            (
                "edit_memory",
                r#"{"path":"MEMORY.md","rev":"x","edits":[]}"#,
            ),
            ("delete_memory", r#"{"path":"topic.md"}"#),
        ] {
            let out = sub_tools.call("blocked", name, args);
            assert!(out.is_error(), "{name} should be rejected for subagent");
            assert!(
                out.content().contains("read-only memory access"),
                "{name}: {}",
                out.content()
            );
        }

        // Disabling memory on Team propagates immediately to existing subagent Tools handles.
        sub_tools.memory_enabled = f.team.0.memory_enabled.clone();
        f.team.set_memory_enabled(false);
        assert!(!sub_tools.memory_active());
        assert!(sub_tools.memory_specs().is_empty());
        assert!(
            sub_tools
                .call("off", "list_memory", "{}")
                .content()
                .contains("disabled for this session")
        );
    }

    #[test]
    fn copy_team_state_duplicates_logs_blobs_details_and_subagent_contexts() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let src_dir =
            crate::storage::SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        let src_path = src_dir.writable_path().unwrap().to_owned();
        let dst_dir = src_dir.sibling();
        let dst_path = dst_dir.writable_path().unwrap().to_owned();

        let agents_dir = src_path.join(AGENTS_DIR);
        std::fs::create_dir_all(&agents_dir).unwrap();
        let detail_file = agents_dir.join("worker-1.json");
        std::fs::write(&detail_file, r#"{"outcome":"completed"}"#).unwrap();

        let large_log = "agent-log-entry-".repeat(1_500);
        let mut log_bytes = Vec::new();
        log_bytes.extend(
            crate::storage::record::encode(&src_path, &(0usize, vec!["root note".to_owned()]))
                .unwrap(),
        );
        log_bytes.push(b'\n');
        log_bytes.extend(
            crate::storage::record::encode(&src_path, &(1usize, vec![large_log.clone()])).unwrap(),
        );
        log_bytes.push(b'\n');
        std::fs::write(src_path.join("agent-log.jsonl"), &log_bytes).unwrap();

        let mut supervisor = Agent::new(ROOT_NAME.into(), None);
        supervisor.status = Status::Idle;
        supervisor.log_bytes = Some(log_bytes.len() as u64);
        let mut worker = Agent::new("worker".into(), Some(0));
        worker.status = Status::Idle;
        worker.detail = Some((1, std::fs::canonicalize(&detail_file).unwrap()));
        let agents_json = serde_json::to_vec(&vec![supervisor, worker]).unwrap();
        std::fs::write(src_path.join("agents.json"), agents_json).unwrap();

        let sub_ctx = serde_json::json!([{
            "split": false,
            "message": Message::User { text: "subagent task".into(), images: Vec::new() },
            "observations": [],
            "aborted": false,
            "compact_before": false
        }]);
        let mut ctx_line = crate::storage::record::encode(&src_path, &sub_ctx).unwrap();
        ctx_line.push(b'\n');
        let mut ctx_file = std::fs::File::create(src_path.join("context-1.jsonl")).unwrap();
        ctx_file.write_all(&ctx_line).unwrap();

        copy_team_state(&src_path, &dst_path).unwrap();
        std::fs::remove_dir_all(&src_path).unwrap();

        // Copied agents.json rewrites detail path to dst_path.
        let copied_agents: Vec<Agent> =
            serde_json::from_reader(std::fs::File::open(dst_path.join("agents.json")).unwrap())
                .unwrap();
        assert_eq!(copied_agents.len(), 2);
        let copied_detail = copied_agents[1].detail.as_ref().unwrap().1.clone();
        assert_eq!(
            copied_detail,
            dst_path.join(AGENTS_DIR).join("worker-1.json")
        );
        assert!(copied_detail.is_file());

        // Team::attach loads the duplicated state without src_path existing.
        let provider = crate::config::Provider {
            name: None,
            api: crate::llm::Api::ChatCompletions,
            base_url: "https://example.com/v1".into(),
            api_key: Some("sk-test".into()),
            api_key_env: None,
            models: vec!["test".into()],
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        };
        let client = Llm::new(&provider, "test").unwrap();
        let team = Team::new(client, root.path().to_owned());
        let mut tools = Tools::new(root.path()).unwrap();
        team.attach(&dst_dir, &mut tools).unwrap();
        let snap = team.snapshot(1);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[1].log, vec![large_log]);
        team.close();
    }
}
