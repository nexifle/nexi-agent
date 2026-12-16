use crate::chat::Prompt;
use crate::config::Provider;
use crate::usage::{Estimate, Reply, Usage};
use crate::{
    config::Config,
    llm::{Image, Llm, Message, tools::Tools},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    cell::RefCell,
    env, fs,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

/// One message to the worker thread.
enum Command {
    Compact(Sender<Result<bool>>),
    Prompt(Prompt),
    /// Replace only the client, preserving history, tools and pending images.
    Client(Box<Llm>),
}

/// Values the composer footer reads. Kept on the main thread and refreshed by
/// [`Session::reconfigure`], so the footer is correct before the worker has
/// answered anything.
#[derive(Clone, Debug)]
struct Live {
    status: String,
    effort: Option<String>,
    context_window: Option<u64>,
    config: Config,
}

pub enum Event {
    Progress(crate::llm::Progress),
    Delta(String, Usage, Estimate),
    Finished(Result<Reply>),
}

impl Drop for Session {
    fn drop(&mut self) {
        self.team.close();
    }
}

pub struct Session {
    pub team: crate::team::Team,
    commands: Sender<Command>,
    replies: Receiver<Event>,
    /// Interior mutability keeps [`Session::reconfigure`] a `&self` method, so
    /// the host can reconfigure while it holds the session.
    live: RefCell<Live>,
    /// Path the configuration was loaded from.
    pub path: PathBuf,
    /// Runtime override from `--model` or `/models`.
    pinned: Option<String>,
}

/// Hint shown in the composer while no model is configured. Defined next to the
/// renderer that draws it and re-exported here for the startup code and tests.
/// The re-export is only read by the test modules, so allow the unused import
/// warning of the non-test build.
#[allow(unused_imports, reason = "re-exported for the startup tests")]
pub(crate) use crate::view::LOCAL_NOTE;

/// Outcome of [`Session::load`].
///
/// A configuration that resolves to nothing is not an error: the app opens in
/// local mode, exactly like a first run without a configuration file. Only an
/// explicit `--model` request may fail the startup.
pub struct Start {
    /// `Some` when a provider/model resolved and the worker owns a client.
    pub session: Option<Session>,
    /// Configuration found on disk, even when it resolves to nothing, so the
    /// wizard edits the same file and `chat.config` stays accurate.
    pub config: Option<Config>,
    /// Path the configuration was loaded from.
    pub path: Option<PathBuf>,
    /// `--model` override, when one was given; the session is then pinned to
    /// that model and never falls back to local mode on a wizard save.
    pub pinned: Option<String>,
}

impl Start {
    /// Local mode: chat is usable, no client is built.
    fn local(config: Option<Config>, path: Option<PathBuf>) -> Self {
        Self {
            session: None,
            config,
            path,
            pinned: None,
        }
    }
}

/// Resolve the configuration the session should run with.
///
/// `Ok(None)` means "local mode": nothing resolved, so no client is built.
/// An explicit `--model` must resolve, otherwise the startup fails loudly.
pub(crate) fn resolve_selection(
    config: &Config,
    requested: Option<&str>,
) -> Result<Option<(Provider, String)>> {
    match config.select(requested) {
        Ok((provider, model)) => Ok(Some((provider.clone(), model.to_owned()))),
        // A bare model id (`--model gpt-4.1`) is accepted when exactly one
        // provider registers it: `Config::select` only understands
        // `provider/model`, and the ticket puts the override resolution here.
        Err(_) if requested.is_some_and(|name| !name.contains('/')) => {
            let name = requested.expect("checked above");
            match unique_model(config, name) {
                Some((provider, model)) => Ok(Some((provider.clone(), model.to_owned()))),
                None => Err(anyhow::anyhow!(
                    "--model must refer to a registered provider/model: {name}"
                )),
            }
        }
        Err(_) if requested.is_none() => Ok(None),
        Err(error) => Err(error.context("--model must refer to a registered provider/model")),
    }
}

/// The one provider that registers `model`, when exactly one does.
fn unique_model<'a>(config: &'a Config, model: &str) -> Option<(&'a Provider, &'a String)> {
    let mut matches = config.providers.values().filter_map(|provider| {
        provider
            .models
            .iter()
            .find(|id| id.as_str() == model)
            .map(|id| (provider, id))
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Build the client a configuration resolves to, refusing a disabled model.
///
/// Used by both [`Session::load`] and live configuration changes, so the two
/// paths can never disagree about what a valid selection is.
fn build_client(config: &Config, pinned: Option<&str>) -> Result<Llm> {
    let Some((provider, model)) = resolve_selection(config, pinned)? else {
        bail!("There is no active model to switch to");
    };
    if provider
        .settings
        .get(&model)
        .and_then(|settings| settings.enabled)
        == Some(false)
    {
        bail!("Model {model} is disabled: enable it in the model detail page first");
    }
    let mut client = Llm::new(&provider, &model)?;
    client.compaction = config.compaction();
    Ok(client)
}

fn selection_label(provider: &Provider, selection: &str, model: &str) -> String {
    let key = selection.split('/').next().unwrap_or(selection);
    let name = provider
        .settings
        .get(model)
        .and_then(|settings| settings.display_name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            model
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(model)
        });
    format!("({}) {name}", provider.display(key).trim())
}

/// The effort and context window of a selection, read from the settings exactly
/// like `Llm::new` does, without building a client.
fn selection_values(provider: &Provider, model: &str) -> (Option<String>, Option<u64>) {
    let settings = provider.settings.get(model);
    let effort = settings.and_then(|settings| {
        settings
            .thinking
            .as_ref()
            .and_then(|thinking| thinking.default_effort)
            .map(|effort| effort.as_str().to_owned())
            .or_else(|| settings.reasoning_effort.clone())
    });
    let context_window = settings
        .and_then(|settings| settings.context_window)
        .map(|tokens| tokens.get());
    (effort, context_window)
}

impl Session {
    pub fn load(directory: &mut crate::storage::SessionDir) -> Result<Start> {
        let mut args = env::args().skip(1).peekable();
        let mut resume = None;
        let mut model = None;
        let mut paths = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--resume" | "resume" => {
                    resume = Some(args.next_if(|s| !s.starts_with('-')).unwrap_or_default());
                }
                _ if arg.starts_with("--resume=") => resume = Some(arg[9..].to_owned()),
                "--model" => {
                    model = Some(
                        args.next()
                            .context("--model requires a provider/model argument")?,
                    )
                }
                "--image" => paths.push(args.next().context("--image requires a file path")?),
                "--help" | "-h" => {
                    println!(
                        "nexi [--resume [ID]] [--model provider/model] [--image FILE]...\nnexi resume [ID]\nResume the latest session in this directory or specify a unique ID prefix.\nModels can read and change workspace files and run unrestricted shell commands automatically.\nConfig: $XDG_CONFIG_HOME/nexi-agent/config.toml (default: ~/.config/nexi-agent/config.toml)"
                    );
                    std::process::exit(0);
                }
                _ => bail!("Unknown argument: {arg}"),
            }
        }
        if let Some(id) = resume {
            *directory = directory.select(&id)?;
        }
        // One resolution for both the path and the content: a legacy file is
        // migrated once here, before anything else touches the disk.
        let (loaded, path) = Config::load_default()?;
        let Some(config) = loaded else {
            ensure!(
                model.is_none() && paths.is_empty(),
                "Create {} first",
                path.display()
            );
            return Ok(Start::local(None, Some(path)));
        };
        let mut images = Vec::new();
        for path in paths {
            let bytes = fs::read(&path).with_context(|| path.clone())?;
            images.push(Image::from_bytes(&bytes).context(path)?);
        }
        Self::start_in(config, path, model, images, Some(directory))
    }

    /// Pure startup: everything `Session::load` does after it has parsed the
    /// command line, so the tests can build a session against a mock server
    /// without touching `env::args` or the real configuration path.
    pub(crate) fn start(
        config: Config,
        path: PathBuf,
        requested: Option<String>,
        images: Vec<Image>,
    ) -> Result<Start> {
        Self::start_in(config, path, requested, images, None)
    }
    pub(crate) fn start_in(
        config: Config,
        path: PathBuf,
        requested: Option<String>,
        images: Vec<Image>,
        directory: Option<&crate::storage::SessionDir>,
    ) -> Result<Start> {
        let runtime = config.with_efforts();
        let Some((provider, id)) = resolve_selection(&runtime, requested.as_deref())? else {
            // Local mode: identical to a first run, plus a one-time hint. The
            // file is never rewritten here.
            return Ok(Start::local(Some(config), Some(path)));
        };
        let client = build_client(&runtime, requested.as_deref())?;
        let (effort, context_window) = selection_values(&provider, &id);
        let attachments = images.len();
        let mut status = selection_label(
            &provider,
            requested.as_deref().unwrap_or(&config.default_model),
            &id,
        );
        if attachments > 0 {
            status.push_str(&format!(
                " · {attachments} {}",
                if attachments == 1 { "image" } else { "images" }
            ));
        }
        let mut tools = Tools::new(&env::current_dir()?)?;
        let team = crate::team::Team::new(client.clone(), tools.root.clone());
        if let Some(directory) = directory
            && let Err(e) = team.attach(directory, &mut tools)
        {
            team.close();
            return Err(e);
        }
        let session = Self::spawn(
            Live {
                status,
                effort,
                context_window,
                config: config.clone(),
            },
            path.clone(),
            requested.clone(),
            client,
            tools,
            team,
            images,
        );
        Ok(Start {
            session: Some(session),
            config: Some(config),
            path: Some(path),
            pinned: requested,
        })
    }

    /// Build a session outside `Session::load`, which parses `env::args`.
    /// Used by the host when the first valid configuration lands in local mode,
    /// and by the tests that prove a reconfigure reaches the new base URL.
    #[allow(dead_code, reason = "session seam behind the live-reload tests")]
    pub(crate) fn from_parts(config: Config, override_model: Option<String>) -> Result<Self> {
        let path = Config::path().unwrap_or_default();
        Self::start(config, path, override_model, Vec::new())?
            .session
            .context("There is no active model to switch to")
    }

    /// Spawn the worker that owns the client and the conversation history.
    fn spawn(
        live: Live,
        path: PathBuf,
        pinned: Option<String>,
        client: Llm,
        tools: Tools,
        team: crate::team::Team,
        images: Vec<Image>,
    ) -> Self {
        let (commands, requests) = mpsc::channel::<Command>();
        let (responses, replies) = mpsc::channel();
        // Keep network I/O and the full multimodal history off the UI thread.
        let mut tools = tools;

        tools.member = Some(team.root());
        let workers = team.clone();
        thread::spawn(move || {
            let mut images = images;
            let mut client = client;
            for command in requests {
                let prompt = match command {
                    Command::Compact(reply) => {
                        let _ = reply.send(tools.context.get_mut().compact());
                        continue;
                    }
                    Command::Client(next) => {
                        client = *next;
                        workers.configure(client.clone());
                        continue;
                    }
                    Command::Prompt(prompt) => prompt,
                };
                let pasted = prompt
                    .images
                    .iter()
                    .map(|path| {
                        Image::from_bytes(&fs::read(path)?)
                            .with_context(|| format!("Failed to load {}", path.display()))
                    })
                    .collect::<Result<Vec<_>>>();
                let pasted = match pasted {
                    Ok(pasted) => pasted,
                    Err(error) => {
                        if responses.send(Event::Finished(Err(error))).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let initial = images.len();
                let mut attached = std::mem::take(&mut images);
                attached.extend(pasted);
                let message = Message::User {
                    text: prompt.text,
                    images: attached,
                };
                // Measure arrival on the network thread, before UI batching.
                let context = &tools.context;
                let first = std::cell::Cell::new(None);
                let bytes = std::cell::Cell::new(0u64);
                let elapsed = std::cell::Cell::new(std::time::Duration::ZERO);
                let mut result = client.turn(
                    std::slice::from_ref(&message),
                    &tools,
                    |delta, usage| {
                        if !delta.is_empty() {
                            let now = std::time::Instant::now();
                            let start = first.get().unwrap_or(now);
                            first.set(Some(start));
                            elapsed.set(now.duration_since(start));
                            bytes.set(bytes.get() + delta.len() as u64);
                        }
                        let estimate = Estimate::fallback(
                            usage,
                            context.borrow().estimate,
                            bytes.get(),
                            elapsed.get(),
                        );
                        responses
                            .send(Event::Delta(delta.to_owned(), usage, estimate))
                            .map_err(|_| anyhow::anyhow!("Session closed"))
                    },
                    |progress| {
                        if matches!(
                            progress,
                            crate::llm::Progress::Superseded
                                | crate::llm::Progress::Retrying(_)
                                | crate::llm::Progress::Started { .. }
                        ) {
                            first.set(None);
                            bytes.set(0);
                            elapsed.set(std::time::Duration::ZERO);
                        }
                        responses
                            .send(Event::Progress(progress))
                            .map_err(|_| anyhow::anyhow!("Session closed"))
                    },
                );
                if let Ok(reply) = &mut result {
                    // Buffered replies and final Responses events may have no text deltas.
                    reply.estimate = Estimate::fallback(
                        reply.usage,
                        context.borrow().estimate,
                        reply.text.len() as u64,
                        elapsed.get(),
                    );
                }
                if result.is_err()
                    && let Message::User { images: retry, .. } = message
                {
                    images = retry;
                    images.truncate(initial);
                }
                if responses.send(Event::Finished(result)).is_err() {
                    break;
                }
            }
        });
        Self {
            team,
            commands,
            replies,
            live: RefCell::new(live),
            path,
            pinned,
        }
    }

    /// Status shown in the composer (model name, or the vendor label).
    pub fn status(&self) -> String {
        self.live.borrow().status.clone()
    }

    /// Effort reported for the active model.
    pub fn effort(&self) -> Option<String> {
        self.live.borrow().effort.clone()
    }

    /// Context window of the active model.
    pub fn context_window(&self) -> Option<u64> {
        self.live.borrow().context_window
    }

    /// Configuration the session currently runs with.
    pub fn config(&self) -> Config {
        self.live.borrow().config.clone()
    }

    pub fn switch_model(&mut self, config: Config, selection: &str) -> Result<()> {
        self.apply(config, Some(selection))?;
        self.pinned = Some(selection.to_owned());
        Ok(())
    }

    pub fn reconfigure(&self, config: Config) -> Result<()> {
        self.apply(config, self.pinned.as_deref())
    }

    fn apply(&self, config: Config, selection: Option<&str>) -> Result<()> {
        config.validate()?;
        let runtime = config.with_efforts();
        let client = build_client(&runtime, selection)?;
        let Some((provider, model)) = resolve_selection(&runtime, selection)? else {
            bail!("There is no active model to switch to");
        };
        let (effort, context_window) = selection_values(&provider, &model);
        let status = selection_label(
            &provider,
            selection.unwrap_or(&config.default_model),
            &model,
        );
        self.commands
            .send(Command::Client(Box::new(client)))
            .context("Lost connection to the LLM")?;
        *self.live.borrow_mut() = Live {
            status,
            effort,
            context_window,
            config,
        };
        Ok(())
    }

    // Only requested while idle. Wait for the journal append before reporting success.
    pub fn compact(&self) -> Result<bool> {
        let (tx, rx) = mpsc::channel();
        self.commands
            .send(Command::Compact(tx))
            .context("Session closed")?;
        rx.recv().context("Session closed")?
    }

    pub fn send(&self, prompt: Prompt) -> Result<()> {
        self.commands
            .send(Command::Prompt(prompt))
            .context("Lost connection to the LLM")
    }

    pub fn poll(&self) -> Result<Option<Event>> {
        match self.replies.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("Lost connection to the LLM"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;
    use std::collections::BTreeMap;
    use std::num::NonZeroU64;

    fn provider(models: &[&str]) -> Provider {
        Provider {
            name: Some("Acme".to_owned()),
            api: Api::ChatCompletions,
            base_url: "https://example.com/v1".to_owned(),
            api_key: Some("sk-test".to_owned()),
            api_key_env: None,
            models: models.iter().map(|id| (*id).to_owned()).collect(),
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        }
    }

    fn config(default_model: &str, models: &[&str]) -> Config {
        Config {
            default_model: default_model.to_owned(),
            providers: BTreeMap::from([("acme".to_owned(), provider(models))]),
            ..Config::default()
        }
    }

    #[test]
    fn global_compaction_round_trips_and_follows_model_selection() {
        let mut config: Config = toml::from_str(
            r#"
            default_model = "acme/m1"
            model_auto_compact_token_limit = 160000
            model_auto_compact_token_limit_scope = "total"
            model_post_turn_compact_threshold_percent = 80
        "#,
        )
        .unwrap();
        config
            .providers
            .insert("acme".into(), provider(&["m1", "m2"]));
        config.validate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap().unwrap();
        assert_eq!(loaded, config);
        for selection in [None, Some("acme/m2")] {
            let policy = build_client(&loaded, selection).unwrap().compaction;
            assert_eq!(policy.limit, Some(160000));
            assert_eq!(policy.scope, crate::config::CompactScope::Total);
            assert_eq!(policy.post_turn_percent, Some(80));
        }
        for bad in [
            "model_auto_compact_token_limit = 0",
            "model_auto_compact_token_limit_scope = 'unknown'",
            "model_post_turn_compact_threshold_percent = 0",
            "model_post_turn_compact_threshold_percent = 101",
        ] {
            assert!(toml::from_str::<Config>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn footer_uses_display_names_or_the_provider_key_and_last_model_segment() {
        let id = "org/family/model";
        let mut provider = provider(&[id]);
        let selection = "acme/org/family/model";
        assert_eq!(selection_label(&provider, selection, id), "(Acme) model");
        provider.name = None;
        provider.settings.entry(id.into()).or_default().display_name = Some("  ".into());
        assert_eq!(selection_label(&provider, selection, id), "(acme) model");
        provider.settings.get_mut(id).unwrap().display_name = Some("Custom / Pro".into());
        assert_eq!(
            selection_label(&provider, selection, id),
            "(acme) Custom / Pro"
        );
    }

    #[test]
    fn a_configuration_that_resolves_to_nothing_opens_local_mode() {
        // An empty `default_model` is valid in every situation.
        let empty_default = config("", &["m1"]);
        empty_default
            .validate()
            .expect("an empty default_model is valid");
        assert!(resolve_selection(&empty_default, None).unwrap().is_none());

        // A non-empty value that names nothing is rejected by `validate` (the
        // wizard then refuses the save) but startup still falls back to local
        // mode instead of aborting.
        for default_model in ["acme/missing", "ghost/m1", "no-slash"] {
            let config = config(default_model, &["m1"]);
            assert!(
                config.validate().is_err(),
                "{default_model:?} must be rejected by validate"
            );
            assert!(
                resolve_selection(&config, None).unwrap().is_none(),
                "{default_model:?} must open local mode instead of failing"
            );
        }
        // No configuration at all, and a provider that registers no model yet.
        assert!(
            resolve_selection(&Config::default(), None)
                .unwrap()
                .is_none()
        );
        let empty_provider = config("", &[]);
        empty_provider
            .validate()
            .expect("a provider without models is valid");
        assert!(resolve_selection(&empty_provider, None).unwrap().is_none());
    }

    /// One-shot HTTP mock: answers with a minimal Chat Completions body and
    /// records the URL it received.
    fn mock_server() -> (String, std::sync::mpsc::Receiver<String>) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("mock server binds");
        let address = server
            .server_addr()
            .to_ip()
            .expect("mock server has an IP address");
        let (seen, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(mut request) = server.recv() {
                let payload: serde_json::Value =
                    serde_json::from_reader(request.as_reader()).unwrap();
                let names: Vec<_> = payload["tools"]
                    .as_array()
                    .expect("tools advertised after reconfiguration")
                    .iter()
                    .map(|item| item["function"]["name"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    names,
                    [
                        "read",
                        "write",
                        "edit",
                        "exec",
                        "context_recall",
                        "context_record",
                        "spawn_agent",
                        "list_agents",
                        "send_message",
                        "wait_agent"
                    ]
                );
                let _ = seen.send(request.url().to_owned());
                let body = r#"{"choices":[{"message":{"content":"ok"}}]}"#;
                let header: tiny_http::Header = "Content-Type: application/json"
                    .parse()
                    .expect("header parses");
                let _ = request.respond(tiny_http::Response::from_string(body).with_header(header));
            }
        });
        (format!("http://{address}/v1"), requests)
    }

    fn http_config(base_url: &str) -> Config {
        let mut entry = provider(&["m1"]);
        entry.base_url = base_url.to_owned();
        Config {
            default_model: "acme/m1".to_owned(),
            providers: BTreeMap::from([("acme".to_owned(), entry)]),
            ..Config::default()
        }
    }

    #[test]
    fn footer_uses_only_the_current_request_after_a_tool_call() {
        use std::time::Duration;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
        config.model_settings_mut("acme", "m1").context_window = NonZeroU64::new(10000);
        let session = Session::from_parts(config, None).unwrap();
        session
            .send(Prompt {
                text: "hi".into(),
                images: vec![],
            })
            .unwrap();
        let respond = |body: &str| {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
                .respond(tiny_http::Response::from_string(body))
                .unwrap();
        };
        respond(
            r#"data: {"choices":[{"delta":{"content":"checking","tool_calls":[{"index":0,"id":"1","type":"function","function":{"name":"list_agents","arguments":"{}"}}]}}],"usage":{"prompt_tokens":5980,"completion_tokens":20}}

data: [DONE]

"#,
        );
        respond(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":6400,\"completion_tokens\":100,\"total_tokens\":6500}}\n\ndata: [DONE]\n\n",
        );
        let mut chat = crate::chat::Chat::default();
        chat.context_window = session.context_window();
        loop {
            match session
                .replies
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
            {
                Event::Finished(result) => {
                    chat.finish(Ok(result.unwrap()));
                    break;
                }
                Event::Delta(text, usage, estimate) => {
                    if text == "done" {
                        assert_eq!(usage, Usage::default());
                        assert_eq!(estimate.output, Some(1));
                    }
                    chat.usage = usage;
                    chat.estimate = estimate;
                    if !text.is_empty() {
                        chat.append_delta(&text);
                    }
                }
                Event::Progress(event) => chat.progress(event),
            }
        }
        let mut frame = String::new();
        crate::view::footer(&mut frame, &chat, 160, 24);
        assert!(
            frame
                .replace("\x1b[0m", "")
                .replace(crate::view::MUTED, "")
                .contains("ctx 65%"),
            "{frame}"
        );
        assert_eq!(chat.usage.total, Some(6500));
        assert_eq!(chat.usage.input, Some(6400));
        assert_eq!(chat.usage.output, Some(100));
    }

    #[test]
    fn reconfigure_updates_the_footer_and_rebuilds_the_client() {
        let (base_a, seen_a) = mock_server();
        let (base_b, seen_b) = mock_server();
        let mut first = http_config(&base_a);
        first
            .providers
            .get_mut("acme")
            .expect("provider exists")
            .settings
            .entry("m1".to_owned())
            .or_default()
            .context_window = NonZeroU64::new(1_000);
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.toml");
        first.save(&path).expect("fixture configuration is written");
        let start = Session::start(first, path, None, Vec::new()).expect("session starts");
        let session = start.session.expect("a client is built");
        assert_eq!(session.context_window(), Some(1_000));

        // The same model moves to a second server with a bigger context window.
        let mut second = http_config(&base_b);
        second
            .providers
            .get_mut("acme")
            .expect("provider exists")
            .settings
            .entry("m1".to_owned())
            .or_default()
            .context_window = NonZeroU64::new(8_000);
        session.reconfigure(second).expect("the save applies");
        // The footer state is correct before any reply arrives.
        assert_eq!(session.status(), "(Acme) m1");
        assert_eq!(session.context_window(), Some(8_000));
        assert_eq!(session.config().default_model, "acme/m1");

        session
            .send(Prompt {
                text: "hi".to_owned(),
                images: Vec::new(),
            })
            .expect("the prompt is queued");
        let mut reply = None;
        for _ in 0..200 {
            if let Some(Event::Finished(result)) = session.poll().expect("polling works") {
                reply = Some(result);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let reply = reply
            .expect("the worker answers")
            .expect("the reply parses");
        assert_eq!(reply.usage, Usage::default());
        assert!(reply.estimate.input.is_some());
        assert_eq!(reply.estimate.output, Some(1));
        assert_eq!(
            seen_b
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("the new base URL received the request"),
            "/v1/chat/completions"
        );
        assert!(
            seen_a.try_recv().is_err(),
            "the old base URL must not be contacted again"
        );
    }

    #[test]
    fn model_switch_overrides_the_cli_pin_and_survives_reconfiguration() {
        let mut config = config("acme/m1", &["m1", "m2", "m3"]);
        config.model_settings_mut("acme", "m3").context_window = NonZeroU64::new(8192);
        let mut session = Session::start(
            config.clone(),
            PathBuf::new(),
            Some("acme/m2".into()),
            vec![],
        )
        .unwrap()
        .session
        .unwrap();
        session.switch_model(config.clone(), "acme/m3").unwrap();
        assert_eq!(session.status(), "(Acme) m3");
        assert_eq!(session.context_window(), Some(8192));
        assert_eq!(session.config().default_model, "acme/m1");
        assert!(
            session
                .switch_model(config.clone(), "acme/missing")
                .is_err()
        );
        session.reconfigure(config).unwrap();
        assert_eq!(session.status(), "(Acme) m3");
    }

    #[test]
    fn reconfigure_rejects_a_disabled_model_or_an_invalid_config() {
        let (base, _seen) = mock_server();
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.toml");
        let start =
            Session::start(http_config(&base), path, None, Vec::new()).expect("session starts");
        let session = start.session.expect("a client is built");

        let mut disabled = http_config(&base);
        disabled
            .providers
            .get_mut("acme")
            .expect("provider exists")
            .settings
            .entry("m1".to_owned())
            .or_default()
            .enabled = Some(false);
        let error = session
            .reconfigure(disabled)
            .expect_err("a disabled model is refused");
        assert!(error.to_string().contains("disabled"), "{error}");

        let mut invalid = http_config(&base);
        invalid
            .providers
            .get_mut("acme")
            .expect("provider exists")
            .base_url = "https://api.example.com/v1?key=leak".to_owned();
        let error = session
            .reconfigure(invalid)
            .expect_err("an invalid configuration is refused");
        assert!(error.to_string().contains("base_url"), "{error}");
        // The running selection is untouched by both rejections.
        assert_eq!(session.config().default_model, "acme/m1");
    }

    #[test]
    fn a_resolved_selection_wins_and_an_explicit_model_must_resolve() {
        let config = config("acme/m1", &["m1", "m2"]);
        let (provider, model) = resolve_selection(&config, None).unwrap().expect("resolved");
        assert_eq!(model, "m1");
        assert_eq!(provider.base_url, "https://example.com/v1");

        // `--model` overrides the default and must still resolve.
        let (_, model) = resolve_selection(&config, Some("acme/m2"))
            .unwrap()
            .expect("resolved");
        assert_eq!(model, "m2");

        // A bare model id resolves when exactly one provider registers it.
        let (_, model) = resolve_selection(&config, Some("m2"))
            .unwrap()
            .expect("resolved");
        assert_eq!(model, "m2");

        // A misspelt `--model` stays a hard error, never a silent local mode.
        let error = resolve_selection(&config, Some("acme/ghost")).expect_err("must fail");
        let text = format!("{error:#}");
        assert!(text.contains("--model"), "{text}");
    }
}
