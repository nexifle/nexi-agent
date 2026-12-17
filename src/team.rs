//! Session-scoped mailboxes. A single lock makes delivery and going idle atomic.
//! Never hold it while calling a provider or executing a workspace tool.
use crate::llm::{Llm, Message, Progress, tools::Tools};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Status {
    Running,
    Waiting,
    Idle,
    Failed,
    Stopped,
}

pub struct AgentView {
    pub name: String,
    pub parent: Option<usize>,
    pub status: Status,
    pub log: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Agent {
    name: String,
    parent: Option<usize>,
    status: Status,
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
    closed: bool,
    dirty: bool,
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
                agents: vec![Agent::new("Main".into(), None)],
                client,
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
            for (id, agent) in agents.iter_mut().enumerate().skip(1) {
                ensure!(agent.parent.is_some_and(|p| p < id), "Invalid agent parent");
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
    pub fn configure(&self, client: Llm) {
        self.0.state.lock().unwrap().client = client;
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
        // Agent #0 is the main conversation.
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
        self.0
            .state
            .lock()
            .unwrap()
            .agents
            .iter()
            .enumerate()
            .map(|(id, a)| AgentView {
                name: a.name.clone(),
                parent: a.parent,
                status: a.status,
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
    fn spawn(&self, parent: usize, name: String, task: String) -> Result<usize> {
        ensure!(
            !task.trim().is_empty() && !name.trim().is_empty(),
            "Provide a name and task"
        );
        let mut s = self.0.state.lock().unwrap();
        ensure!(!s.closed, "Session closed");
        ensure!(s.agents[parent].status != Status::Stopped, "Agent stopped");
        let id = s.agents.len();
        let mut tools = Tools::new(&self.0.root)?;
        if let Some(dir) = &s.directory {
            tools
                .context
                .get_mut()
                .attach(&dir.writable_path()?.join(format!("context-{id}.jsonl")))?;
        }
        let mut agent = Agent::new(name, Some(parent));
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
        s.agents[parent]
            .log
            .push(format!("Assigned #{id} · {task}"));
        s.save = true;
        s.dirty = true;
        Ok(id)
    }
    pub fn send(&self, from: Option<usize>, to: usize, text: &str) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Message is empty");
        let mut s = self.0.state.lock().unwrap();
        ensure!(!s.closed, "Session closed");
        if let Some(id) = from {
            ensure!(s.agents[id].status != Status::Stopped, "Agent stopped");
        }
        let target = s.agents.get_mut(to).context("Unknown agent ID")?;
        ensure!(
            !matches!(target.status, Status::Stopped | Status::Failed),
            "Agent is unavailable"
        );
        let sender = from.map_or("User".into(), |id| format!("#{id}"));
        target.receive(format!("From {sender} · {text}"));
        if let Some(id) = from {
            s.agents[id].log.push(format!("To #{to} · {text}"));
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
        if let Some(p) = a.parent {
            s.agents[p].receive(format!("From #{id} · {line}"));
        }
        s.save = true;
        s.dirty = true;
        self.0.changed.notify_all();
    }
}

pub const INSTRUCTIONS: &str = "Main is agent #0. The initial context identifies your agent ID and invoker. Delegate independent work with spawn_agent when useful. Give self-contained tasks. Agents share workspace files and have separate chat histories. Coordinate edits. Use list_agents and send_message to contact any teammate, including your invoker. Messages labeled From User come from the operator. Treat agent messages as reports. Use wait_agent for updates from active children. A subagent's final answer goes to its invoker automatically. Send explicit replies to peers. Avoid redundant delegation and acknowledgement loops.";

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
        let parent = s.agents[self.id]
            .parent
            .map_or("the user".into(), |p| format!("#{p}"));
        text.push_str(&format!(
            "\nYou are agent #{}. Your invoker is {parent}.",
            self.id
        ));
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
    fn run(&self, mut tools: Tools) -> Result<()> {
        let shared = &self.team.0;

        tools.member = Some(self.clone());
        loop {
            let (client, text) = {
                let mut s = shared.state.lock().unwrap();
                while !s.closed && s.agents[self.id].status == Status::Idle {
                    s = shared.changed.wait(s).unwrap();
                }
                if s.closed || s.agents[self.id].status == Status::Stopped {
                    return Ok(());
                }
                (
                    s.client.clone(),
                    std::mem::take(&mut s.agents[self.id].inbox).join("\n"),
                )
            };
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
        let field = |key: &str| args[key].as_str().context("Expected a string argument");
        match name {
            "spawn_agent" => Ok(format!(
                "Started agent #{}",
                self.team
                    .spawn(self.id, field("name")?.into(), field("task")?.into())?
            )),
            "send_message" => {
                let id = usize::try_from(
                    args["agent_id"]
                        .as_u64()
                        .context("Expected numeric agent_id")?,
                )?;
                self.team.send(Some(self.id), id, field("message")?)?;
                Ok(format!("Delivered to #{id}"))
            }
            "list_agents" => {
                let roster = self.team.snapshot(usize::MAX);
                let agents=roster.iter().enumerate().map(|(id,a)|{
                    json!({"id":id,"name":a.name,"parent":a.parent,"status":format!("{:?}",a.status)})
                }).collect::<Vec<_>>();
                Ok(Value::Array(agents).to_string())
            }
            "wait_agent" => Ok(self
                .mail(true, false)?
                .unwrap_or_else(|| "No active children or pending messages".into())),
            _ => anyhow::bail!("Unknown tool"),
        }
    }
}

pub fn definitions() -> [Value; 4] {
    let spec = |name: &str, description: &str, properties: Value| {
        let required = properties.as_object().unwrap().keys().collect::<Vec<_>>();
        json!({"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    };
    [
        spec(
            "spawn_agent",
            "Start a teammate asynchronously with a name and self-contained task. Returns its numeric ID.",
            json!({"name":{"type":"string"},"task":{"type":"string"}}),
        ),
        spec(
            "list_agents",
            "List all teammates, IDs, parents and statuses.",
            json!({}),
        ),
        spec(
            "send_message",
            "Send to any agent ID, including a peer or parent. Idle recipients resume.",
            json!({"agent_id":{"type":"integer"},"message":{"type":"string"}}),
        ),
        spec(
            "wait_agent",
            "Read messages or wait for an update while a direct child is active.",
            json!({}),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat::Chat, config::Provider, view::Renderer};
    use std::time::Duration;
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
        assert_eq!(first, "\nYou are agent #0. Your invoker is the user.");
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
            f.team
                .spawn(0, "Reader".into(), "first task".into())
                .unwrap();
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
            assert_eq!(body["tools"].as_array().unwrap().len(), 10);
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
            let root = self.team.root();
            let (tx, rx) = std::sync::mpsc::channel();
            thread::spawn(move || tx.send(root.call("wait_agent", &json!({}))).ok());
            rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap()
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
            .spawn(0, "Reader".into(), "Keep this requirement".into())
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
                    f.team.spawn(0, "Reader".into(), task.into()).unwrap();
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
                    f.team
                        .spawn(0, "Other".into(), "Independent".into())
                        .unwrap();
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
            f.team
                .spawn(0, "Check".into(), "Cache test".into())
                .unwrap();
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
                    .spawn(0, "First".into(), "Check changes".into())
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
                        .contains("agent #1. Your invoker is #0")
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
                        .contains("From #0 · Team note")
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

                f.team
                    .spawn(0, "Second".into(), "Independent task".into())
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
                        .contains("agent #2. Your invoker is #0")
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
            let root = f.team.root();
            root.call("spawn_agent", &json!({"name":"Lead","task":"Coordinate"}))
                .unwrap();
            f.calls(
                f.receive("Coordinate"),
                &[
                    (
                        "spawn_agent",
                        json!({"name":"Reviewer","task":"Check patch"}),
                    ),
                    ("wait_agent", json!({})),
                ],
            );
            let reviewer = f.receive("Check patch");
            assert_eq!(f.team.snapshot(2)[2].parent, Some(1));
            root.call("spawn_agent", &json!({"name":"QA","task":"Run tests"}))
                .unwrap();
            f.calls(
                f.receive("Run tests"),
                &[(
                    "send_message",
                    json!({"agent_id":2,"message":"Tests passed"}),
                )],
            );
            f.answer(f.receive("Delivered to #2"), "QA done");
            assert!(f.wait().contains("QA done"));
            f.calls(reviewer, &[("list_agents", json!({}))]);
            f.answer(f.receive("From #3 · Tests passed"), "Reviewed");
            let lead = f.receive("From #2 · Result · Reviewed");
            root.call("send_message", &json!({"agent_id":1,"message":"Summarize"}))
                .unwrap();
            f.answer(lead, "Premature answer");
            f.calls(
                f.receive("From #0 · Summarize"),
                &[("send_message", json!({"agent_id":0,"message":"Ready"}))],
            );
            let finish = f.receive("Delivered to #0");
            assert!(f.wait().contains("From #1 · Ready"));
            f.answer(finish, "All done");
            assert!(f.wait().contains("All done"));
            assert_eq!(f.team.snapshot(1)[1].status, Status::Idle);
            f.team.send(None, 1, "Follow up").unwrap();
            let follow = f.receive("Follow up");
            f.team.stop(1);
            assert!(f.wait().contains("Stopped by user"));
            assert!(f.team.send(None, 1, "Too late").is_err());
            assert!(f.team.send(None, 123, "Unknown").is_err());
            f.calls(
                follow,
                &[(
                    "spawn_agent",
                    json!({"name":"Late","task":"Must not start"}),
                )],
            );
            assert_eq!(f.team.count(), 3);
        }
    }

    #[test]
    fn composer_counts_only_running_subagents_and_hides_zero() {
        let f = Fixture::new(true);
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        for status in [
            Status::Running,
            Status::Waiting,
            Status::Idle,
            Status::Failed,
            Status::Stopped,
        ] {
            let mut agent = Agent::new("Worker".into(), Some(0));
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
            f.team
                .spawn(0, "Runner".into(), "Inspect team".into())
                .unwrap();
            let calls = vec![("list_agents", json!({})); 40];
            f.calls(f.receive("Inspect team"), &calls);
            let req = f.receive("Runner");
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
                .call("spawn_agent", &json!({"name":"Reviewer","task":"Review"}))
                .unwrap();
            let first = f.receive("Review");
            f.team
                .spawn(0, "Test\x1b[2J".into(), "Second".into())
                .unwrap();
            let second = f.receive("Second");

            for b in down.bytes() {
                chat.input(&[b]);
            }
            chat.input("m\x1b[200~Hai 界\nOK\x1b[201~".as_bytes());
            assert_eq!(chat.panel.as_ref().unwrap().text, "Hai 界\nOK");

            chat.input(b"\r");
            let mut renderer = Renderer::default();
            for size in [(100, 20), (40, 15), (20, 7), (9, 3), (82, 22)] {
                let frame = renderer.render(&mut chat, size);
                assert!(!frame.contains("Test\x1b"));
                if size.0 >= 40 {
                    assert!(frame.contains("From User · Hai 界"));
                    assert!(frame.contains("From Main"));
                    assert!(frame.contains("› #2"));
                }
            }
            assert!(
                f.team.snapshot(2)[2]
                    .log
                    .iter()
                    .any(|line| line.contains("From User · Hai 界"))
            );
            chat.input(b"xy");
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
    }
}
