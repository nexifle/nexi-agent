//! Session-scoped mailboxes. A single lock makes delivery and going idle atomic.
//! Never hold it while calling a provider or executing a workspace tool.
use crate::{
    config::Config,
    llm::{Llm, Message, Progress, tools::Tools},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
};

pub const ROOT_NAME: &str = "supervisor";
pub const MAX_NAME_LEN: usize = 24;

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

fn strip_ansi(text: &str) -> String {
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

#[derive(serde::Serialize, serde::Deserialize)]
struct Agent {
    name: String,
    parent: Option<usize>,
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    log: Vec<String>,
    inbox: Vec<String>,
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
            log: vec![],
            inbox: vec![],
            draft: String::new(),
            cancel: Default::default(),
            steers: Default::default(),
        }
    }
    fn receive(&mut self, line: String) {
        self.log.push(line.clone());
        self.inbox.push(line);
        if self.status == Status::Idle {
            self.status = Status::Running;
        }
    }
}

struct State {
    directory: Option<crate::storage::SessionDir>,
    guide: Option<String>,
    save: bool,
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

    fn effective_override(&self, mut id: usize) -> Option<String> {
        let mut steps = 0;
        while id < self.agents.len() && steps < self.agents.len() {
            if let Some(model) = &self.agents[id].model {
                return Some(model.clone());
            }
            steps += 1;
            match self.agents[id].parent {
                Some(parent) if parent != id => id = parent,
                _ => break,
            }
        }
        None
    }

    fn effective_model(&self, id: usize) -> Option<String> {
        self.effective_override(id)
            .or_else(|| self.active_model.clone())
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
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    revision: std::sync::atomic::AtomicU64,
    root: PathBuf,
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
            root,
            changed: Condvar::new(),
            revision: Default::default(),
            state: Mutex::new(State {
                directory: None,
                guide: None,
                save: false,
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
        s.directory = Some(directory.clone());
        if path.try_exists()? {
            let mut agents: Vec<Agent> = serde_json::from_reader(std::fs::File::open(path)?)?;
            ensure!(
                !agents.is_empty() && agents[0].parent.is_none(),
                "Invalid session team"
            );
            agents[0].name = ROOT_NAME.into();
            agents[0].model = None;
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
            if s.agents[id].status != Status::Idle {
                continue;
            }
            let mut tools = Tools::new(&self.0.root)?;
            restore(id, &mut tools)?;
            s.agents[id].cancel = tools.cancel.clone();
            let member = Member {
                team: self.clone(),
                id,
            };
            thread::Builder::new()
                .name(format!("agent-{id}"))
                .spawn(move || member.work(tools))?;
        }
        Ok(())
    }

    pub fn save(&self, force: bool) -> Result<()> {
        let mut s = self.0.state.lock().unwrap();
        if (s.save || force)
            && let Some(dir) = &s.directory
        {
            crate::storage::atomic_write(&dir.writable_path()?.join("agents.json"), |out| {
                serde_json::to_writer(out, &s.agents)?;
                Ok(())
            })?;
            s.save = false;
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
        if s.active_model.as_deref() != Some(active_model.as_str()) {
            // Flag the UI refresh loop (running_count_if_changed) without
            // touching Shared.revision, which tracks workspace observations.
            s.dirty = true;
        }
        s.config = Some(config);
        s.active_model = Some(active_model);
        s.client = client;
        s.config_gen = s.config_gen.wrapping_add(1);
        s.clients.clear();
        self.0.changed.notify_all();
    }
    pub fn bind_root(&self, tools: &Tools) {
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
        for agent in &state.agents {
            agent
                .cancel
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.0.changed.notify_all();
    }
    pub fn running_count_if_changed(&self) -> Option<usize> {
        let mut state = self.0.state.lock().unwrap();
        if !std::mem::take(&mut state.dirty) {
            return None;
        }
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
    fn prepare_model(&self, parent: usize, name: &str, requested: &str) -> Result<String> {
        loop {
            let (config, active_model, generation) = {
                let s = self.0.state.lock().unwrap();
                ensure!(!s.closed, "Session closed");
                let parent_agent = s.agents.get(parent).context("Unknown parent agent")?;
                ensure!(parent_agent.status != Status::Stopped, "Agent stopped");
                ensure!(
                    !s.has_sibling(parent, name),
                    "An agent named '{name}' already exists under {}. Choose a different name.",
                    s.path_of(parent)
                );
                let config = s.config.clone().context(
                    "No model configuration is loaded; omit model to inherit the current model",
                )?;
                (config, s.active_model.clone(), s.config_gen)
            };
            let resolved = config.resolve_model(requested)?;
            if active_model.as_deref() == Some(resolved.canonical.as_str()) {
                return Ok(resolved.canonical);
            }
            {
                let s = self.0.state.lock().unwrap();
                if s.config_gen != generation {
                    continue;
                }
                if s.clients.contains_key(&resolved.canonical) {
                    return Ok(resolved.canonical);
                }
            }
            let built = crate::session::build_client_for(
                &config,
                &resolved.provider_key,
                &resolved.model_id,
            )?;
            let mut s = self.0.state.lock().unwrap();
            if s.config_gen == generation {
                s.clients.entry(resolved.canonical.clone()).or_insert(built);
                return Ok(resolved.canonical);
            }
        }
    }
    pub fn spawn(
        &self,
        parent: usize,
        name: &str,
        task: &str,
        model: Option<&str>,
    ) -> Result<usize> {
        ensure!(!task.trim().is_empty(), "Provide a task for the agent");
        validate_agent_name(name)?;
        let explicit_model = match model {
            Some(raw) => {
                let trimmed = raw.trim();
                ensure!(
                    !trimmed.is_empty(),
                    "Model cannot be empty; omit model to inherit the current model"
                );
                Some(self.prepare_model(parent, name, trimmed)?)
            }
            None => None,
        };
        let mut s = self.0.state.lock().unwrap();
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
        if let Some(dir) = &s.directory {
            tools
                .context
                .get_mut()
                .attach(&dir.writable_path()?.join(format!("context-{id}.jsonl")))?;
        }
        let mut agent = Agent::new(name.to_owned(), Some(parent));
        agent.model = explicit_model;
        agent.cancel = tools.cancel.clone();
        agent.receive(format!("Task · {task}"));
        s.agents.push(agent);
        let member = Member {
            team: self.clone(),
            id,
        };
        if let Err(e) = thread::Builder::new()
            .name(format!("agent-{id}"))
            .spawn(move || member.work(tools))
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
        ensure!(
            !matches!(target.status, Status::Stopped | Status::Failed),
            "Agent is unavailable"
        );
        let sender = from.map_or_else(|| "User".to_owned(), |id| s.path_of(id));
        let to_path = s.path_of(to);
        s.agents[to].receive(format!("From {sender} · {text}"));
        if let Some(id) = from {
            s.agents[id].log.push(format!("To {to_path} · {text}"));
        }
        s.save = true;
        s.dirty = true;
        self.0.changed.notify_all();
        Ok(())
    }
    pub fn stop(&self, id: usize) {
        self.finish(id, Status::Stopped, "Stopped by user".into());
    }
    fn finish(&self, id: usize, status: Status, line: String) {
        let mut s = self.0.state.lock().unwrap();
        if matches!(s.agents[id].status, Status::Stopped | Status::Failed) || s.closed {
            return;
        }
        let child_path = s.path_of(id);
        let parent = s.agents[id].parent;
        let a = &mut s.agents[id];
        if status == Status::Stopped {
            a.cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        a.draft.clear();
        a.log.push(line.clone());
        a.status = if status == Status::Idle && !a.inbox.is_empty() {
            Status::Running
        } else {
            status
        };
        if let Some(p) = parent {
            s.agents[p].receive(format!("From {child_path} · {line}"));
        }
        s.save = true;
        s.dirty = true;
        self.0.changed.notify_all();
    }
}

pub const INSTRUCTIONS: &str = "The root agent is supervisor. The initial context identifies your canonical agent path and invoker. Delegate independent work with spawn_agent when useful. Give subagents short, straightforward lowercase child names (1-24 ASCII characters: a-z, 0-9, '_', or '-', starting and ending with a-z or 0-9, e.g. tool_researcher); nested subagents get paths like supervisor/tool_researcher or supervisor/lead/worker. Pass only the short child name to spawn_agent, not a full path. Give self-contained tasks. Agents share workspace files and have separate chat histories. Coordinate edits. Use list_agents and send_message with the full canonical path in 'to' to contact any teammate, including your invoker. Messages labeled From User come from the operator. Treat agent messages as reports. Use wait_agent for updates from active children. A subagent's final answer goes to its invoker automatically. Send explicit replies to peers. Avoid redundant delegation and acknowledgement loops. For model selection on spawn_agent, omit model by default to inherit your current model. Never set model unilaterally (this applies to both supervisor and subagents). Only set model when explicitly instructed by the user (for example, 'use model X for the subagent' or 'use an appropriate model for the subagent', or when that explicit user instruction is relayed by your invoker). When setting model is instructed, call list_models first to inspect registered available models from config.toml.";

impl Member {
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
    pub fn check(&self) -> Result<()> {
        let s = self.team.0.state.lock().unwrap();
        ensure!(
            !s.closed && s.agents[self.id].status != Status::Stopped,
            "Agent stopped"
        );
        Ok(())
    }
    fn log(&self, line: String) -> Result<()> {
        let mut s = self.team.0.state.lock().unwrap();
        ensure!(
            !s.closed && s.agents[self.id].status != Status::Stopped,
            "Agent stopped"
        );
        s.agents[self.id].draft.clear();
        if !line.is_empty() {
            s.agents[self.id].log.push(line);
        }
        s.save = true;
        s.dirty = true;
        Ok(())
    }
    fn work(&self, tools: Tools) {
        if let Err(err) = self.run(tools) {
            self.team
                .finish(self.id, Status::Failed, format!("Failed · {err:#}"));
        }
    }
    fn client_for_turn(&self) -> Result<Llm> {
        loop {
            let (override_model, config, generation) = {
                let s = self.team.0.state.lock().unwrap();
                let Some(override_model) = s.effective_override(self.id) else {
                    return Ok(s.client.clone());
                };
                if s.active_model.as_deref() == Some(override_model.as_str()) {
                    return Ok(s.client.clone());
                }
                if let Some(cached) = s.clients.get(&override_model) {
                    return Ok(cached.clone());
                }
                let config = s.config.clone().with_context(|| {
                    format!(
                        "Model '{override_model}' cannot be used without a loaded configuration"
                    )
                })?;
                (override_model, config, s.config_gen)
            };
            let resolved = config.resolve_model(&override_model)?;
            let built = crate::session::build_client_for(
                &config,
                &resolved.provider_key,
                &resolved.model_id,
            )?;
            let mut s = self.team.0.state.lock().unwrap();
            if s.config_gen == generation {
                return Ok(s.clients.entry(override_model).or_insert(built).clone());
            }
        }
    }
    fn run(&self, mut tools: Tools) -> Result<()> {
        let shared = &self.team.0;

        tools.member = Some(self.clone());
        loop {
            let text = {
                let mut s = shared.state.lock().unwrap();
                while !s.closed && s.agents[self.id].status == Status::Idle {
                    s = shared.changed.wait(s).unwrap();
                }
                if s.closed || s.agents[self.id].status == Status::Stopped {
                    return Ok(());
                }
                std::mem::take(&mut s.agents[self.id].inbox).join("\n")
            };
            let client = match self.client_for_turn() {
                Ok(client) => client,
                Err(err) => {
                    self.team
                        .finish(self.id, Status::Failed, format!("Failed · {err:#}"));
                    return Ok(());
                }
            };
            if self.check().is_err() {
                return Ok(());
            }
            let message = Message::User {
                text,
                images: vec![],
            };
            let reply = client.turn(
                &[message],
                &tools,
                |delta, _| {
                    self.check()?;
                    if !delta.is_empty() {
                        let mut s = shared.state.lock().unwrap();
                        s.agents[self.id].draft.push_str(delta);
                        s.dirty = true;
                    }
                    Ok(())
                },
                |progress| {
                    self.log(match progress {
                        Progress::Compaction(message) => message.to_owned(),
                        Progress::Superseded => String::new(),
                        Progress::Steered { .. } => return self.check(),
                        Progress::Commentary(t) | Progress::Retrying(t) => t,
                        Progress::Started { name, target } => format!("Tool · {name} {target}"),
                        Progress::Finished { error: Some(e) } => format!("Error · {e}"),
                        Progress::Finished { error: None } => return self.check(),
                    })
                },
            )?;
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
    pub fn mail(&self, wait: bool, stop_on_steer: bool) -> Result<Option<String>> {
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
                s.save |= !lines.is_empty();
                s.dirty |= changed;
                return Ok((!lines.is_empty()).then(|| lines.join("\n")));
            }
            s.agents[self.id].status = Status::Waiting;
            s.dirty = true;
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
                            "Model cannot be empty; omit model to inherit the current model"
                        );
                        Some(trimmed)
                    }
                    Some(_) => bail!("Expected model to be a string or null"),
                };
                let id = self
                    .team
                    .spawn(self.id, field("name")?, field("task")?, model)?;
                let (path, effective_model) = {
                    let s = self.team.0.state.lock().unwrap();
                    (s.path_of(id), s.effective_model(id))
                };
                Ok(match effective_model {
                    Some(effective) => format!("Started agent {path} ({effective})"),
                    None => format!("Started agent {path}"),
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
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(Value::Array(agents).to_string())
            }
            "wait_agent" => Ok(self
                .mail(true, false)?
                .unwrap_or_else(|| "No active children or pending messages".into())),
            "list_models" => {
                let (config, current_model) = {
                    let s = self.team.0.state.lock().unwrap();
                    (s.config.clone(), s.effective_model(self.id))
                };
                let Some(config) = config else {
                    return Ok("[]".into());
                };
                let models = config
                    .registered_models()
                    .into_iter()
                    .map(|entry| {
                        let current = current_model.as_deref() == Some(entry.id.as_str());
                        let mut value = serde_json::to_value(entry)?;
                        value["current"] = Value::Bool(current);
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::Array(models).to_string())
            }
            _ => bail!("Unknown tool"),
        }
    }
}

pub fn definitions() -> [Value; 5] {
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
    [
        spec(
            "spawn_agent",
            "Start a subagent asynchronously with a short lowercase child name and a self-contained task. Returns its canonical path (and effective model when configured). Omit model by default to inherit your current model. Never set model unilaterally (whether you are supervisor or a subagent); only set model when explicitly instructed by the user (e.g. 'use model X' or 'use an appropriate model', or when relayed from the user by your invoker). Call list_models first to inspect registered available models from config.toml.",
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
                    "description": "Optional registered model ID from config.toml (e.g. 'provider/model' or a unique model ID). Omit to inherit your current model. Never set this unless explicitly instructed by the user (or relayed by your invoker); call list_models first."
                }
            }),
            &["name", "task"],
        ),
        spec(
            "list_agents",
            "List all agents with their canonical paths, short names, parent paths, statuses, and effective models.",
            json!({}),
            &[],
        ),
        spec(
            "send_message",
            "Send a message to any agent by its full canonical path (e.g. 'supervisor' or 'supervisor/tool_researcher'), including a peer or parent. Idle recipients resume.",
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
            "wait_agent",
            "Read messages or wait for an update while a direct child is active.",
            json!({}),
            &[],
        ),
        spec(
            "list_models",
            "List registered enabled models from config.toml with their capabilities, availability, and whether each matches your current effective model. Call this before setting model on spawn_agent when explicitly instructed by the user.",
            json!({}),
            &[],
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
            f.team.spawn(0, "reader", "first task", None).unwrap();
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
            assert_eq!(body.to_string().matches("original guide").count(), 1);
            assert!(!body.to_string().contains("modified guide"));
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
            assert_eq!(body["tools"].as_array().unwrap().len(), 11);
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

    fn wait_mail(team: &Team) -> String {
        let root = team.root();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || tx.send(root.call("wait_agent", &json!({}))).ok());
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
            .spawn(0, "reader", "Keep this requirement", None)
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
        assert!(f.wait().contains("Read complete"));
        f.team.send(Some(0), 1, "Continue").unwrap();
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
        let (req, body) = f.capture("Continue");
        let messages = body["messages"].to_string();
        assert!(messages.contains("Keep this requirement") && messages.contains("Reader handoff"));
        assert!(!messages.contains("archived observation"));
        f.calls(req, &[("context_recall", json!({"ref":"event:2"}))]);
        f.answer(f.receive("archived observation"), "Recovered");
        assert!(f.wait().contains("Recovered"));
    }

    #[test]
    fn main_and_child_page_archived_rounds_on_both_protocols() {
        for chat in [true, false] {
            for child in [true, false] {
                let f = Fixture::configured(
                    chat,
                    json!({"context_window":6000,"default_output_tokens":1000}),
                );
                let key = if chat { "messages" } else { "input" };
                let task = "Keep the public API unchanged";
                std::fs::write(
                    f._dir.path().join("large"),
                    "private observation line\n".repeat(1400),
                )
                .unwrap();
                let worker = if child {
                    f.team.spawn(0, "reader", task, None).unwrap();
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
                f.calls(f.receive(task), &[("read", json!({"path":"large"}))]);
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
                        .starts_with("Workspace checkpoint through event:")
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
                assert!(body.to_string().len() <= 20_000);
                f.answer(request, "Retrieve event:2");
                f.calls(
                    f.receive("Retrieve event:2"),
                    &[("context_recall", json!({"ref":"event:2","limit":900}))],
                );
                let (request, body) = f.capture("private observation line");
                assert!(body[key].to_string().contains(task));
                assert!(body.to_string().len() <= 20_000);
                f.answer(request, "Recovered");
                if let Some(worker) = worker {
                    assert_eq!(worker.join().unwrap(), "Recovered");
                } else {
                    assert!(f.wait().contains("Recovered"));
                    f.team.spawn(0, "other", "Independent", None).unwrap();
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
            f.team.spawn(0, "check", "Cache test", None).unwrap();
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
                f.team.spawn(0, "first", "Check changes", None).unwrap();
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
                assert_eq!(first["tools"].to_string().contains(INSTRUCTIONS), !system);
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
                assert_eq!(items.len(), previous.len() + 2);
                assert_eq!(
                    items[previous.len()],
                    json!({"role":"assistant","content":"Checked"})
                );
                assert_eq!(next["tools"], first["tools"]);
                f.answer(req, "Finished");
                assert!(f.wait().contains("Finished"));

                f.team.spawn(0, "second", "Independent task", None).unwrap();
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
                &[
                    (
                        "spawn_agent",
                        json!({"name":"reviewer","task":"Check patch"}),
                    ),
                    ("wait_agent", json!({})),
                ],
            );
            let (reviewer, reviewer_body) = f.capture("Check patch");
            assert!(
                reviewer_body[key]
                    .to_string()
                    .contains("You are supervisor/lead/reviewer. Your invoker is supervisor/lead.")
            );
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
    fn composer_counts_only_running_subagents_and_hides_zero() {
        let f = Fixture::new(true);
        let mut chat = Chat::default();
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
        assert!(
            renderer
                .render(&mut chat, (80, 20))
                .contains("Ctrl+T agents")
        );
        f.team.stop(1);
        chat.running_agents = f.team.running_count_if_changed().unwrap();
        assert_eq!(chat.running_agents, 0);
        assert!(
            !renderer
                .render(&mut chat, (80, 20))
                .contains("Ctrl+T agents")
        );
        assert_eq!(f.team.count(), 5);
    }

    #[test]
    fn large_team_batches_and_failure_delivery() {
        for chat in [true, false] {
            let f = Fixture::new(chat);
            f.team.spawn(0, "runner", "Inspect team", None).unwrap();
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
    fn superseded_stream_is_removed_before_the_updated_answer() {
        let mut chat = Chat::default();
        chat.append_delta("Premature");
        chat.progress(Progress::Superseded);
        chat.append_delta("Updated");
        assert_eq!(chat.messages, vec![('●', "Updated".into())]);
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
            assert!(f.team.spawn(0, "Test\x1b[2J", "Second", None).is_err());
            f.team.spawn(0, "qa", "Second", None).unwrap();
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
                assert!(!frame.contains("Probe\x1b"));
                assert!(!frame.contains("› #2"));
                assert!(!frame.contains("From Main"));
                if size.0 >= 40 {
                    assert!(frame.contains("From User · Hai 界"));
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
        assert!(f.team.spawn(0, "valid", "   ", None).is_err());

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
                f.team.spawn(0, &name, "duplicate", None).is_err(),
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
        let wa = f.team.spawn(parent_a, "worker", "task a", None).unwrap();
        let wb = f.team.spawn(parent_b, "worker", "task b", None).unwrap();
        let wr = f.team.spawn(0, "worker", "task root", None).unwrap();
        assert!(f.team.spawn(parent_a, "worker", "dup", None).is_err());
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
        let worker_id = f.team.spawn(0, "worker", "hello", None).unwrap();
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
    fn instructions_and_spawn_schema_enforce_model_policy_and_stay_shared() {
        let defs = definitions();
        let names: Vec<_> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "spawn_agent",
                "list_agents",
                "send_message",
                "wait_agent",
                "list_models",
            ]
        );
        for def in &defs {
            assert_eq!(def["parameters"]["additionalProperties"], false);
        }
        let spawn = &defs[0];
        assert_eq!(spawn["parameters"]["required"], json!(["name", "task"]));
        assert_eq!(spawn["parameters"]["properties"]["model"]["type"], "string");
        let spawn_desc = spawn["description"].as_str().unwrap();
        let model_desc = spawn["parameters"]["properties"]["model"]["description"]
            .as_str()
            .unwrap();
        assert!(!model_desc.contains("null"), "{model_desc}");
        for text in [spawn_desc, model_desc] {
            assert!(text.contains("explicitly instructed"), "{text}");
            assert!(text.contains("list_models"), "{text}");
            assert!(text.contains("inherit"), "{text}");
        }
        assert_eq!(defs[1]["parameters"]["required"], json!([]));
        assert_eq!(defs[2]["parameters"]["required"], json!(["to", "message"]));
        assert!(
            defs[2]["parameters"]["properties"]
                .get("agent_id")
                .is_none()
        );
        assert_eq!(defs[3]["parameters"]["required"], json!([]));
        assert_eq!(defs[4]["parameters"]["required"], json!([]));

        for required in [
            "supervisor",
            "tool_researcher",
            "list_models",
            "Never set model unilaterally",
            "both supervisor and subagents",
            "explicitly instructed by the user",
        ] {
            assert!(INSTRUCTIONS.contains(required), "{required}");
        }
        for forbidden in ["Main", "#0", "agent ID", "agent_id"] {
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

        f.team.spawn(0, "worker", "child hi", None).unwrap();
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
}
