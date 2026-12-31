use crate::chat::{CacheTarget, Prompt};
use crate::config::Provider;
use crate::usage::{Estimate, Reply, RequestKind, Usage};
use crate::{
    config::Config,
    llm::{
        Image, Llm, Message,
        tools::{ReadLimits, Tools},
    },
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    cell::RefCell,
    env, fs,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
};

/// One message to the worker thread.
enum Command {
    Compact(u64),
    Prompt(u64, Option<Prompt>),
    /// Drain queued root notifications while no turn is active.
    Notify,
    /// Drain the latest queued client and compact immediately if idle and over budget.
    SyncClient(u64),
    #[cfg(test)]
    Barrier(Sender<()>),
}

/// Values the composer footer reads. Kept on the main thread and refreshed by
/// [`Session::reconfigure`], so the footer is correct before the worker has
/// answered anything.
#[derive(Clone, Debug)]
struct Live {
    status: String,
    effort: Option<String>,
    context_window: Option<u64>,
    cache_target: CacheTarget,
    config: Config,
}

pub enum Event {
    Progress(crate::llm::Progress),
    Delta(String, Usage, Estimate),
    RequestUsage(RequestKind, Usage, Estimate),
    Finished(Result<Reply>),
    CompactionFinished { manual: bool, result: Result<bool> },
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        self.team.close();
        self.team.background().shutdown();
        // Deny approvals, release waits and reap owned MCP children last.
        if let Some(mcp) = &self.mcp {
            mcp.shutdown();
        }
    }
}

pub struct Session {
    pub team: crate::team::Team,
    commands: Sender<Command>,
    replies: Receiver<(u64, u64, Event)>,
    generation: std::sync::Arc<std::sync::Mutex<u64>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    inline_images: std::sync::Arc<std::sync::atomic::AtomicBool>,
    steers: std::sync::Arc<std::sync::Mutex<crate::llm::tools::SteerQueue>>,
    notifications: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    pending_client: std::sync::Arc<std::sync::Mutex<crate::llm::tools::PendingClient>>,
    notice_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The session's own MCP manager handle, kept for the UI and for shutdown.
    mcp: Option<crate::mcp::manager::Handle>,
    stopping: std::cell::Cell<bool>,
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

#[derive(Default)]
pub(crate) struct AskRuntime {
    pub system: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionOptions {
    pub resume: Option<String>,
    pub effort: Option<crate::config::Effort>,
    pub model: Option<String>,
    pub image_paths: Vec<String>,
}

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

fn resolve_target_selection(
    config: &Config,
    requested: Option<&str>,
) -> Result<Option<(String, Provider, String)>> {
    let selection = requested.unwrap_or(&config.default_model);
    match config.select(requested) {
        Ok((provider, model)) => {
            let key = selection
                .split_once('/')
                .map_or(selection, |(key, _)| key)
                .to_owned();
            Ok(Some((key, provider.clone(), model.to_owned())))
        }
        // A bare model id (`--model gpt-4.1`) is accepted when exactly one
        // provider registers it: `Config::select` only understands
        // `provider/model`, and the ticket puts the override resolution here.
        Err(_) if requested.is_some_and(|name| !name.contains('/')) => {
            let name = requested.expect("checked above");
            match unique_model(config, name) {
                Some((key, provider, model)) => {
                    Ok(Some((key.to_owned(), provider.clone(), model.to_owned())))
                }
                None => Err(anyhow::anyhow!(
                    "--model must refer to a registered provider/model: {name}"
                )),
            }
        }
        Err(_) if requested.is_none() => Ok(None),
        Err(error) => Err(error.context("--model must refer to a registered provider/model")),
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
    Ok(resolve_target_selection(config, requested)?.map(|(_, provider, model)| (provider, model)))
}

/// The one provider that registers `model`, when exactly one does.
fn unique_model<'a>(
    config: &'a Config,
    model: &str,
) -> Option<(&'a str, &'a Provider, &'a String)> {
    let mut matches = config.providers.iter().filter_map(|(key, provider)| {
        provider
            .models
            .iter()
            .find(|id| id.as_str() == model)
            .map(|id| (key.as_str(), provider, id))
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn selection_cache_target(provider_key: String, provider: &Provider, model: &str) -> CacheTarget {
    let api = provider
        .settings
        .get(model)
        .and_then(|settings| settings.api)
        .unwrap_or(provider.api);
    CacheTarget::new(provider_key, model, api, &provider.base_url)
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
    Llm::with_config(&provider, &model, config)
}

pub(crate) fn can_build_client(config: &Config, selection: &str) -> bool {
    let runtime = config.with_efforts();
    build_client(&runtime, Some(selection)).is_ok()
}

/// Build a client for an explicit `(provider_key, model_id)` pair.
///
/// Expects `config` expanded via [`Config::with_efforts`], while still checking
/// effective settings for `enabled = false` and lazily validating the selected
/// provider's URL and authentication fields.
pub(crate) fn build_client_for(config: &Config, provider_key: &str, model_id: &str) -> Result<Llm> {
    let provider = config
        .providers
        .get(provider_key)
        .with_context(|| format!("Unknown provider: {provider_key}"))?;
    ensure!(
        !model_id.is_empty() && provider.models.iter().any(|id| id == model_id),
        "Unregistered model: {provider_key}/{model_id}"
    );
    if config
        .effective_model_settings(provider_key, model_id)
        .is_some_and(|settings| settings.enabled == Some(false))
    {
        bail!("Model '{provider_key}/{model_id}' is disabled");
    }
    provider.validate_connection(provider_key)?;
    Llm::with_config(provider, model_id, config)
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
    pub fn load(
        directory: &mut crate::storage::SessionDir,
        options: SessionOptions,
    ) -> Result<Start> {
        Self::load_for(directory, options, None)
    }

    pub(crate) fn load_for(
        directory: &mut crate::storage::SessionDir,
        options: SessionOptions,
        ask: Option<AskRuntime>,
    ) -> Result<Start> {
        let SessionOptions {
            resume,
            mut model,
            effort,
            image_paths: paths,
        } = options;
        if let Some(id) = resume {
            *directory = directory.select(&id)?;
        }
        // One resolution for both the path and the content: a legacy file is
        // migrated once here, before anything else touches the disk.
        // A TOML error chain may contain a source line with provider credentials.
        let (loaded, path) = Config::load_default()
            .map_err(|err| anyhow::anyhow!("Cannot load configuration: {err}"))?;
        let Some(mut config) = loaded else {
            ensure!(
                model.is_none() && effort.is_none() && paths.is_empty(),
                "Create {} first",
                path.display()
            );
            return Ok(Start::local(None, Some(path)));
        };
        if model.is_none()
            && let Some(saved) = directory.saved_model()
            && can_build_client(&config, &saved)
        {
            model = Some(saved);
        }
        if let Some(name) = &model {
            model = Some(config.resolve_cli_model(name)?.canonical);
        }
        if let Some(level) = effort {
            config.apply_effort(model.as_deref(), level)?;
        }
        let mut images = Vec::new();
        for path in paths {
            let bytes = fs::read(&path).with_context(|| path.clone())?;
            images.push(Image::from_bytes(&bytes).context(path)?);
        }
        Self::start_for(config, path, model, images, Some(directory), ask)
    }

    /// Start from supplied configuration and images without reading the default
    /// configuration path or restoring a session directory.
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
        Self::start_for(config, path, requested, images, directory, None)
    }

    fn start_for(
        config: Config,
        path: PathBuf,
        requested: Option<String>,
        images: Vec<Image>,
        directory: Option<&crate::storage::SessionDir>,
        ask: Option<AskRuntime>,
    ) -> Result<Start> {
        let runtime = config.with_efforts();
        let Some((provider_key, provider, id)) =
            resolve_target_selection(&runtime, requested.as_deref())?
        else {
            // Local mode: identical to a first run, plus a one-time hint. The
            // file is never rewritten here.
            return Ok(Start::local(Some(config), Some(path)));
        };
        let client = build_client(&runtime, requested.as_deref())?;
        let (effort, context_window) = selection_values(&provider, &id);
        let active_canonical = format!("{provider_key}/{id}");
        let cache_target = selection_cache_target(provider_key, &provider, &id);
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
        // Read budgets are global: apply them before the worker starts.
        tools.set_read_limits(ReadLimits::from(&config))?;
        let team = crate::team::Team::new(client.clone(), tools.root.clone());
        let memory_enabled = directory
            .and_then(crate::storage::SessionDir::saved_memory)
            .unwrap_or(config.memory_enabled);
        team.set_memory_enabled(memory_enabled);
        tools.commands = team.background().clone();
        if let Some(options) = &ask {
            tools.system_override = options.system.clone();
            if let Some(limit) = options.timeout_ms {
                tools.commands.set_timeout_limit(limit);
            }
        }
        tools.results = team.results().clone();
        tools
            .results
            .set_limit(config.tool_result_limit_bytes as usize);
        // The registry is shared by every agent of this session, so children
        // and restored agents read the same result cap.
        tools
            .commands
            .set_output_limit(config.command_output_limit_bytes as usize);
        if let Some(directory) = directory {
            tools.commands.attach(directory)?;
            tools.attach_memory(directory.memory())?;
            tools.session_dir = Some(directory.path().to_path_buf());
        }
        team.configure_runtime(Arc::new(runtime), active_canonical.clone(), client.clone());
        if let Some(directory) = directory
            && let Err(e) = team.attach(directory, &mut tools)
        {
            team.close();
            return Err(e);
        }
        // One MCP manager per live supervisor session. It starts no server on
        // its own and inherits no trust from an earlier session; children,
        // restored agents and standalone completions keep inert `Tools::new`.
        // One-shot sessions have no approval UI. Never leave a worker
        // waiting for a decision that cannot arrive.
        if ask.is_none() {
            tools.mcp = Some(crate::mcp::manager::start());
        }
        let session = Self::spawn(
            Live {
                status,
                effort,
                context_window,
                cache_target,
                config: config.clone(),
            },
            path.clone(),
            Some(active_canonical.clone()),
            client,
            tools,
            team,
            images,
        );
        Ok(Start {
            session: Some(session),
            config: Some(config),
            path: Some(path),
            pinned: Some(active_canonical),
        })
    }

    /// Build a session from an in-memory configuration.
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
        let mcp = tools.mcp.clone();

        team.bind_root(&mut tools);
        tools.member = Some(team.root());
        let cancel = tools.cancel.clone();
        let inline_images = tools.inline_images.clone();
        let steers = tools.steers.clone();
        let notifications = tools.notifications.clone();
        let pending_client = tools.pending_client.clone();
        let session_dir = tools.session_dir.clone();
        let notice_error = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let worker_error = notice_error.clone();
        let generation = std::sync::Arc::new(std::sync::Mutex::new(0));
        let current = generation.clone();
        thread::spawn(move || {
            let mut images = images;
            let mut client = client;
            for command in requests {
                let (id, prompt) = match command {
                    #[cfg(test)]
                    Command::Barrier(reply) => {
                        let _ = reply.send(());
                        continue;
                    }
                    Command::Notify => {
                        let ready = session_dir
                            .as_ref()
                            .is_none_or(|path| path.try_exists().unwrap_or(false));
                        if ready {
                            let pending = tools.take_notifications();
                            if !pending.is_empty()
                                && let Err(error) = tools.context.get_mut().ingest_notices(pending)
                            {
                                *worker_error.lock().unwrap() = Some(format!(
                                    "Failed to persist skill notification: {error:#}"
                                ));
                            }
                        }
                        continue;
                    }
                    Command::Compact(id) | Command::SyncClient(id) => {
                        let manual = matches!(command, Command::Compact(_));
                        let applied_revision = &tools.applied_client_revision;
                        let is_current = *current.lock().unwrap() == id;
                        if !is_current {
                            if manual
                                && responses
                                    .send((
                                        id,
                                        applied_revision.get(),
                                        Event::CompactionFinished {
                                            manual: true,
                                            result: Err(anyhow::anyhow!("Stopped by user")),
                                        },
                                    ))
                                    .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        client.apply_pending(&tools);
                        let publish = |event| {
                            responses
                                .send((id, applied_revision.get(), event))
                                .map_err(|_| ())
                        };
                        tools
                            .cancel
                            .store(false, std::sync::atomic::Ordering::Release);
                        let context = &tools.context;
                        let first = std::cell::Cell::new(None);
                        let last_output = std::cell::Cell::new(0u64);
                        let elapsed = std::cell::Cell::new(std::time::Duration::ZERO);
                        let outcome = client.compact_now(
                            &tools,
                            manual,
                            |delta, usage, output| {
                                if !delta.is_empty() || last_output.get() != output {
                                    let now = std::time::Instant::now();
                                    let start = first.get().unwrap_or(now);
                                    first.set(Some(start));
                                    elapsed.set(now.duration_since(start));
                                    last_output.set(output);
                                }
                                let estimate =
                                    Estimate::fallback(usage, None, output, elapsed.get());
                                publish(Event::Delta(delta.to_owned(), usage, estimate))
                                    .map_err(|_| anyhow::anyhow!("Session closed"))
                            },
                            |progress| {
                                if matches!(progress, crate::llm::Progress::Compacting) {
                                    first.set(None);
                                    last_output.set(0);
                                    elapsed.set(std::time::Duration::ZERO);
                                }
                                publish(Event::Progress(progress))
                                    .map_err(|_| anyhow::anyhow!("Session closed"))
                            },
                            |kind, usage, output| {
                                let estimate = Estimate::fallback(
                                    usage,
                                    context.borrow().estimate,
                                    output,
                                    elapsed.get(),
                                );
                                first.set(None);
                                last_output.set(0);
                                elapsed.set(std::time::Duration::ZERO);
                                publish(Event::RequestUsage(kind, usage, estimate))
                                    .map_err(|_| anyhow::anyhow!("Session closed"))
                            },
                        );
                        match outcome {
                            Ok(false) if !manual => {}
                            result => {
                                if publish(Event::CompactionFinished { manual, result }).is_err() {
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    Command::Prompt(id, prompt) => (id, prompt),
                };
                // Reset only for the newest submission, never over an Esc or a
                // newer steer. Superseded prompts still enter the journal.
                {
                    let active = current.lock().unwrap();
                    if *active == id {
                        tools
                            .cancel
                            .store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                let applied_revision = &tools.applied_client_revision;
                let publish = |event| {
                    responses
                        .send((id, applied_revision.get(), event))
                        .map_err(|_| ())
                };
                // Materialized session directories flush queued notices before
                // the incoming prompt so they persist and stay ordered first.
                let ready = session_dir
                    .as_ref()
                    .is_none_or(|path| path.try_exists().unwrap_or(false));
                if ready {
                    let pending = tools.take_notifications();
                    if !pending.is_empty()
                        && let Err(error) = tools.context.get_mut().ingest_notices(pending)
                    {
                        tools.end_turn(id);
                        if publish(Event::Finished(Err(anyhow::anyhow!(
                            "Failed to persist skill notification: {error:#}"
                        ))))
                        .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                }
                // A completion wakes the model through team mail, not a fabricated
                // user message. Do not consume attachments intended for the user.
                let wake = prompt.is_none();
                let prompt = prompt.unwrap_or_default();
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
                        tools.end_turn(id);
                        if publish(Event::Finished(Err(error))).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let initial = images.len();
                let mut attached = if wake {
                    Vec::new()
                } else {
                    std::mem::take(&mut images)
                };
                attached.extend(pasted);
                let prompt_tokens = std::cell::Cell::new(Some(
                    crate::usage::StreamingEstimator::text(&prompt.text),
                ));
                let message = Message::User {
                    text: prompt.text,
                    images: attached,
                };
                // Measure arrival on the network thread, before UI batching.
                let context = &tools.context;
                let first = std::cell::Cell::new(None);
                let last_output = std::cell::Cell::new(0u64);
                let elapsed = std::cell::Cell::new(std::time::Duration::ZERO);
                let mut answer_elapsed = None;
                let mut result = client.turn_with_usage_mut(
                    if wake {
                        &[]
                    } else {
                        std::slice::from_ref(&message)
                    },
                    &tools,
                    |delta, usage, output| {
                        if !delta.is_empty() || last_output.get() != output {
                            let now = std::time::Instant::now();
                            let start = first.get().unwrap_or(now);
                            first.set(Some(start));
                            elapsed.set(now.duration_since(start));
                            last_output.set(output);
                        }
                        let estimate =
                            Estimate::fallback(usage, prompt_tokens.get(), output, elapsed.get());
                        publish(Event::Delta(delta.to_owned(), usage, estimate))
                            .map_err(|_| anyhow::anyhow!("Session closed"))
                    },
                    |mut progress| {
                        use crate::llm::Progress;
                        if let Progress::AnswerReady { estimate, .. } = &mut progress {
                            estimate.elapsed = elapsed.get();
                            answer_elapsed = Some(estimate.elapsed);
                        }
                        if matches!(progress, Progress::Compacting) {
                            prompt_tokens.set(None);
                        }
                        if matches!(
                            progress,
                            Progress::Compacting
                                | Progress::Steered { .. }
                                | Progress::Retrying(_)
                                | Progress::Started { .. }
                                | Progress::Received(_)
                                | Progress::Completed(_)
                        ) {
                            first.set(None);
                            last_output.set(0);
                            elapsed.set(std::time::Duration::ZERO);
                        }
                        publish(Event::Progress(progress))
                            .map_err(|_| anyhow::anyhow!("Session closed"))
                    },
                    |kind, usage, output| {
                        prompt_tokens.set(None);
                        let estimate = Estimate::fallback(
                            usage,
                            context.borrow().estimate,
                            output,
                            elapsed.get(),
                        );
                        first.set(None);
                        last_output.set(0);
                        elapsed.set(std::time::Duration::ZERO);
                        publish(Event::RequestUsage(kind, usage, estimate))
                            .map_err(|_| anyhow::anyhow!("Session closed"))
                    },
                );
                if let Ok(reply) = &mut result {
                    // Buffered replies and final Responses events may have no text deltas.
                    reply.estimate = Estimate::fallback(
                        reply.usage,
                        context.borrow().estimate,
                        reply.estimated_output(),
                        answer_elapsed.unwrap_or(elapsed.get()),
                    );
                }
                if result.is_err()
                    && !wake
                    && !tools.cancelled()
                    && let Message::User { images: retry, .. } = message
                {
                    images = retry;
                    images.truncate(initial);
                }
                tools.end_turn(id);
                if publish(Event::Finished(result)).is_err() {
                    break;
                }
            }
        });
        Self {
            team,
            commands,
            replies,
            generation,
            cancel,
            inline_images,
            steers,
            notifications,
            pending_client,
            notice_error,
            mcp,
            stopping: Default::default(),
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

    /// Active cache identity for the resolved provider, model, protocol, and endpoint.
    pub fn cache_target(&self) -> CacheTarget {
        self.live.borrow().cache_target.clone()
    }

    /// Configuration the session currently runs with.
    pub fn config(&self) -> Config {
        self.live.borrow().config.clone()
    }

    /// Clone of this session's MCP manager handle, when one is attached.
    pub fn mcp(&self) -> Option<crate::mcp::manager::Handle> {
        self.mcp.clone()
    }

    pub fn switch_model(&mut self, config: Config, selection: &str) -> Result<()> {
        self.apply(config, Some(selection))?;
        self.pinned = Some(selection.to_owned());
        Ok(())
    }

    pub fn reconfigure(&self, config: Config) -> Result<()> {
        self.apply(config, self.pinned.as_deref())
    }

    pub fn set_memory_enabled(&self, enabled: bool) {
        self.team.set_memory_enabled(enabled);
    }

    pub fn set_inline_images(&self, enabled: bool) {
        self.inline_images
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    fn apply(&self, config: Config, selection: Option<&str>) -> Result<()> {
        config.validate()?;
        let runtime = config.with_efforts();
        let client = build_client(&runtime, selection)?;
        let Some((provider_key, provider, model)) = resolve_target_selection(&runtime, selection)?
        else {
            bail!("There is no active model to switch to");
        };
        let active_canonical = format!("{provider_key}/{model}");
        let (effort, context_window) = selection_values(&provider, &model);
        let cache_target = selection_cache_target(provider_key, &provider, &model);
        let status = selection_label(
            &provider,
            selection.unwrap_or(&config.default_model),
            &model,
        );
        self.pending_client.lock().unwrap().replace(client.clone());
        let id = *self.generation.lock().unwrap();
        self.commands
            .send(Command::SyncClient(id))
            .context("Lost connection to the LLM")?;
        self.team
            .configure_runtime(Arc::new(runtime), active_canonical, client);
        *self.live.borrow_mut() = Live {
            status,
            effort,
            context_window,
            cache_target,
            config,
        };
        Ok(())
    }

    /// Request an immediate manual LLM compaction while idle.
    pub fn compact(&self) -> Result<()> {
        let mut generation = self.generation.lock().unwrap();
        *generation += 1;
        let id = *generation;
        self.stopping.set(false);
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        drop(generation);
        self.team.wake();
        self.commands
            .send(Command::Compact(id))
            .context("Lost connection to the LLM")
    }

    #[cfg(test)]
    fn drain_worker(&self) {
        let (tx, rx) = mpsc::channel();
        self.commands.send(Command::Barrier(tx)).unwrap();
        rx.recv().unwrap();
    }

    pub fn send(&self, prompt: Prompt) -> Result<()> {
        self.start_turn(Some(prompt))
    }

    pub fn wake_for_mail(&self) -> Result<()> {
        self.start_turn(None)
    }

    /// Queue an already-formatted root notice for the next prompt or safe
    /// request boundary. This never starts a turn or changes steering state.
    pub fn notify_skills(&self, text: String) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.notifications.lock().unwrap().push(text);
        self.commands
            .send(Command::Notify)
            .context("Lost connection to the LLM")
    }

    fn start_turn(&self, prompt: Option<Prompt>) -> Result<()> {
        let mut generation = self.generation.lock().unwrap();
        *generation += 1;
        let id = *generation;
        self.stopping.set(false);
        {
            let mut steers = self.steers.lock().unwrap();
            steers.pending.clear();
            steers.busy = true;
            steers.turn = id;
        }
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        drop(generation);
        self.team.wake();
        self.commands
            .send(Command::Prompt(id, prompt))
            .context("Lost connection to the LLM")
    }

    /// Enqueue a non-interrupting steering message for the active turn.
    /// Returns `false` if the turn is already finishing or stopping.
    pub fn steer(&self, id: u64, prompt: Prompt) -> bool {
        if self.stopping.get() {
            return false;
        }
        let generation = self.generation.lock().unwrap();
        let mut steers = self.steers.lock().unwrap();
        if !steers.busy || steers.turn != *generation {
            return false;
        }
        steers.pending.push(crate::llm::tools::Steer { id, prompt });
        drop(steers);
        drop(generation);
        self.team.wake();
        true
    }

    /// Withdraw a pending steering message if the worker has not drained it yet.
    pub fn cancel_steer(&self, id: u64) -> bool {
        let mut steers = self.steers.lock().unwrap();
        let Some(pos) = steers.pending.iter().position(|steer| steer.id == id) else {
            return false;
        };
        steers.pending.remove(pos);
        true
    }

    pub fn stop(&self) {
        let mut generation = self.generation.lock().unwrap();
        if !self.stopping.replace(true) {
            *generation += 1;
        }
        {
            let mut steers = self.steers.lock().unwrap();
            steers.pending.clear();
            steers.busy = false;
        }
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        drop(generation);
        self.team.wake();
    }

    pub fn poll(&self) -> Result<Option<Event>> {
        if let Some(error) = self.notice_error.lock().unwrap().take() {
            bail!("{error}");
        }
        let generation = *self.generation.lock().unwrap();
        loop {
            match self.replies.try_recv() {
                Ok((id, rev, mut event)) if id == generation => {
                    if let Event::Finished(Ok(reply)) = &mut event
                        && rev != self.pending_client.lock().unwrap().revision
                    {
                        reply.effort = None;
                    }
                    return Ok(Some(event));
                }
                // Forward usage and transcript updates already committed before Esc.
                Ok((
                    id,
                    _,
                    event @ (Event::RequestUsage(..)
                    | Event::Progress(
                        crate::llm::Progress::AnswerReady { .. }
                        | crate::llm::Progress::Commentary(_)
                        | crate::llm::Progress::Compacted { .. }
                        | crate::llm::Progress::CompactionRolledBack
                        | crate::llm::Progress::Steered { .. },
                    )),
                )) if self.stopping.get() && id + 1 == generation => {
                    return Ok(Some(event));
                }
                Ok((id, _, Event::Finished(_))) if self.stopping.get() && id + 1 == generation => {
                    return Ok(Some(Event::Finished(Err(anyhow::anyhow!(
                        "Stopped by user"
                    )))));
                }
                Ok((id, _, Event::CompactionFinished { manual, .. }))
                    if self.stopping.get() && id + 1 == generation =>
                {
                    return Ok(Some(Event::CompactionFinished {
                        manual,
                        result: Err(anyhow::anyhow!("Stopped by user")),
                    }));
                }
                Ok(_) => continue,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => bail!("Lost connection to the LLM"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;
    use std::collections::BTreeMap;
    use std::num::NonZeroU64;

    pub(super) fn gated_exec_command(gate: &std::path::Path, tail: &str) -> String {
        let quoted = gate.to_string_lossy().replace('\'', "'\\''");
        format!(
            "i=0; while [ ! -e '{quoted}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; {tail}"
        )
    }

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
    /// records the URL it received. The user's own `mcp.toml` decides whether
    /// MCP servers add `toolbox` and `mcp__*` tools after the built-in
    /// catalog, so only the built-in prefix is pinned here.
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
                let builtin: Vec<_> = names
                    .iter()
                    .take_while(|name| **name != "toolbox" && !name.starts_with("mcp__"))
                    .copied()
                    .collect();
                assert_eq!(
                    builtin,
                    [
                        "read",
                        "write",
                        "edit",
                        "search",
                        "exec",
                        "list_commands",
                        "command_output",
                        "stop_command",
                        "read_result",
                        "load_skill",
                        "context_recall",
                        "context_record",
                        "spawn_agent",
                        "list_agents",
                        "send_message",
                        "list_models",
                        "stop_agent",
                    ]
                );
                let extra = &names[builtin.len()..];
                assert!(
                    extra
                        .iter()
                        .all(|name| *name == "toolbox" || name.starts_with("mcp__")),
                    "only MCP tools may follow the built-in catalog: {extra:?}"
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
    fn stop_forwards_committed_compaction_and_skips_live_events() {
        use crate::llm::Progress;

        let mut session = Session::from_parts(config("acme/m1", &["m1"]), None).unwrap();
        let (events, replies) = mpsc::channel();
        session.replies = replies;
        for event in [
            Event::Progress(Progress::Compacting),
            Event::Delta(String::new(), Usage::default(), Estimate::default()),
            Event::RequestUsage(
                RequestKind::Compaction,
                Usage::default(),
                Estimate::default(),
            ),
            Event::Progress(Progress::Compacted {
                before: 70_000,
                after: 4_000,
                post_turn: true,
                manual: false,
            }),
            Event::Finished(Err(anyhow::anyhow!("Interrupted request"))),
        ] {
            events.send((0, 0, event)).unwrap();
        }
        session.stop();

        assert!(matches!(
            session.poll().unwrap(),
            Some(Event::RequestUsage(..))
        ));
        assert!(matches!(
            session.poll().unwrap(),
            Some(Event::Progress(Progress::Compacted {
                before: 70_000,
                after: 4_000,
                post_turn: true,
                manual: false,
            }))
        ));
        assert!(matches!(
            session.poll().unwrap(),
            Some(Event::Finished(Err(error))) if error.to_string() == "Stopped by user"
        ));
        assert!(session.poll().unwrap().is_none());
    }

    #[test]
    fn stopping_required_compaction_keeps_previous_context_and_counts_summary_usage() {
        use crate::llm::Progress;

        let mut session = Session::from_parts(config("acme/m1", &["m1"]), None).unwrap();
        let (events, replies) = mpsc::channel();
        session.replies = replies;
        let mut chat = crate::chat::Chat::default();
        chat.commit_usage(
            Usage {
                input: Some(69_990),
                output: Some(10),
                ..Default::default()
            },
            Estimate::default(),
        );
        let summary = Usage {
            input: Some(60_000),
            output: Some(500),
            ..Default::default()
        };
        // Esc can retire the generation after summary usage is queued and
        // before the checkpoint is installed or the TUI reads Compacting.
        for event in [
            Event::Progress(Progress::Compacting),
            Event::RequestUsage(RequestKind::Compaction, summary, Estimate::default()),
            Event::Finished(Err(anyhow::anyhow!("Interrupted request"))),
        ] {
            events.send((0, 0, event)).unwrap();
        }
        session.stop();

        while let Some(event) = session.poll().unwrap() {
            match event {
                Event::RequestUsage(kind, usage, estimate) => {
                    chat.commit_request_usage(kind, usage, estimate);
                }
                Event::Finished(result) => chat.finish(result),
                _ => panic!("unexpected event after stop"),
            }
        }
        assert_eq!(chat.messages, [('!', "Stopped by user".into())]);
        assert_eq!(chat.totals.total(), Some(130_500));
        assert_eq!(chat.totals.last_input, Some(69_990));
    }

    #[test]
    fn stopping_post_turn_compaction_before_poll_keeps_buffered_answer_and_usage() {
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
        config.model_auto_compact_threshold_percent = Some(50);
        let session = Session::from_parts(config, None).unwrap();
        session
            .send(Prompt {
                text: "task".into(),
                ..Default::default()
            })
            .unwrap();
        let receive = || {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
        };
        receive().respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"finished answer"}}],"usage":{"prompt_tokens":69990,"completion_tokens":10}}"#
        )).unwrap();
        // Hold the maintenance response until cancellation. All answer events
        // are now queued under the generation that Esc is about to retire.
        let _summary = receive();
        session.stop();
        let mut chat = crate::chat::Chat::default();
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(3));
            match session.poll().unwrap() {
                Some(Event::Progress(progress)) => chat.progress(progress),
                Some(Event::Finished(result)) => {
                    chat.finish(result);
                    break;
                }
                None => thread::sleep(Duration::from_millis(5)),
                _ => panic!("unexpected event after stop"),
            }
        }
        assert_eq!(
            chat.messages,
            [
                ('●', "finished answer".into()),
                ('!', "Stopped by user".into())
            ]
        );
        assert_eq!(chat.totals.total(), Some(70_000));
        assert_eq!(chat.totals.last_input, Some(69_990));
        assert_eq!(chat.displayed_totals(), chat.totals);
    }

    #[test]
    fn post_turn_compaction_starts_its_own_stream_timing() {
        use crate::llm::Progress;
        use std::time::Duration;

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
        config.model_auto_compact_threshold_percent = Some(50);
        let session = Session::from_parts(config, None).unwrap();
        session
            .send(Prompt {
                text: "first task".into(),
                ..Default::default()
            })
            .unwrap();
        let respond = |body| {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
                .respond(
                    tiny_http::Response::from_string(body).with_header(
                        "Content-Type: text/event-stream"
                            .parse::<tiny_http::Header>()
                            .unwrap(),
                    ),
                )
                .unwrap();
        };
        respond(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"first answer\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":69990,\"completion_tokens\":10,\"total_tokens\":70000}}\n\n",
            "data: [DONE]\n\n",
        ));
        respond(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"private summary\"}}]}\n\n",
            "data: [DONE]\n\n",
        ));

        let mut compacting = false;
        loop {
            let (_, _, event) = session
                .replies
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            match event {
                Event::Progress(Progress::AnswerReady { estimate, .. }) => {
                    // A single text delta has no measurable interval. Neither
                    // provider usage nor the answer boundary counts as output.
                    assert_eq!(estimate.elapsed, Duration::ZERO);
                }
                Event::Delta(text, _, _) if !compacting => {
                    assert!(text.is_empty() || text == "first answer")
                }
                Event::Progress(Progress::Compacting) => compacting = true,
                Event::Delta(text, _, estimate) if compacting && estimate.output.is_some() => {
                    assert!(text.is_empty());
                    assert_eq!(estimate.elapsed, Duration::ZERO);
                    break;
                }
                Event::Finished(result) => {
                    result.unwrap();
                    panic!("Compaction emitted no timed delta");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn promotion_returns_to_model_and_completion_wakes_idle_session() {
        use crate::{chat::Chat, team::ROOT_NAME};
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let session = Session::from_parts(
            http_config(&format!("http://{}/v1", server.server_addr())),
            None,
        )
        .unwrap();
        let mut chat = Chat::default();
        chat.command_registry = session.team.background().clone();
        let receive = || {
            let mut request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
            (request, body)
        };
        let respond = |req: tiny_http::Request, message: Value| {
            let reply = json!({"choices":[{"message":message}]});
            req.respond(tiny_http::Response::from_string(reply.to_string()))
                .unwrap();
        };
        let until = |check: &mut dyn FnMut() -> bool| {
            let start = Instant::now();
            while !check() {
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            }
        };
        let mut finished = || match session.poll().unwrap() {
            Some(Event::Finished(result)) => {
                result.unwrap();
                true
            }
            _ => false,
        };
        session
            .send(Prompt {
                text: "start".into(),
                ..Default::default()
            })
            .unwrap();
        respond(
            receive().0,
            json!({"tool_calls":[{"id":"cmd","type":"function","function":{
                "name":"exec","arguments":json!({"command":"sleep 60", "timeout_ms":0}).to_string()
            }}]}),
        );
        until(&mut || chat.command_registry.foreground(ROOT_NAME));
        chat.input(b"keep this draft");
        chat.input(b"\x02");
        let (req, body) = receive();
        let result = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            result.contains("user moved this command to the background"),
            "{result}"
        );
        respond(req, json!({"content":"Started."}));
        until(&mut finished);
        let info = &chat.command_registry.list(ROOT_NAME)[0];
        assert!(info.user_backgrounded);
        chat.command_registry.stop(ROOT_NAME, &info.id).unwrap();
        until(&mut || {
            for (owner, text) in chat.command_registry.drain_completions() {
                session.team.background_completed(&owner, text);
            }
            session.team.pending_mail()
        });
        session.wake_for_mail().unwrap();
        let (req, body) = receive();
        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains(&info.id)
        );
        assert!(!session.team.pending_mail());
        assert_eq!(chat.draft, "keep this draft");
        respond(req, json!({"content":"Stopped."}));
        until(&mut finished);
    }

    #[test]
    fn steer_waits_for_tool_batch_and_batches_consecutive_messages() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};
        for api in [Api::ChatCompletions, Api::Responses] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
            config.providers.get_mut("acme").unwrap().api = api;
            let session = Session::from_parts(config, None).unwrap();
            let prompt = |text: &str| Prompt {
                text: text.into(),
                ..Default::default()
            };
            let receive = || {
                let mut req = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                (req, body)
            };
            let until = |check: &dyn Fn(&Event) -> bool| {
                let start = Instant::now();
                loop {
                    if let Some(event) = session.poll().unwrap()
                        && check(&event)
                    {
                        break event;
                    }
                    assert!(start.elapsed() < Duration::from_secs(5));
                    thread::sleep(Duration::from_millis(5));
                }
            };

            session.send(prompt("initial task")).unwrap();
            let (req1, _) = receive();
            let gate_dir = tempfile::tempdir().unwrap();
            let gate = gate_dir.path().join("gate");
            let first_cmd = gated_exec_command(&gate, "printf done-first");
            let second_cmd = "printf done-second";
            let response1 = match api {
                Api::ChatCompletions => json!({
                    "choices": [{"message": {"tool_calls": [
                        {"type":"function","id":"c1","function":{"name":"exec","arguments":json!({"command":first_cmd}).to_string()}},
                        {"type":"function","id":"c2","function":{"name":"exec","arguments":json!({"command":second_cmd}).to_string()}}
                    ]}}]
                }),
                Api::Responses => json!({
                    "output": [
                        {"type":"function_call","call_id":"c1","name":"exec","arguments":json!({"command":first_cmd}).to_string()},
                        {"type":"function_call","call_id":"c2","name":"exec","arguments":json!({"command":second_cmd}).to_string()}
                    ]
                }),
            };
            req1.respond(tiny_http::Response::from_string(response1.to_string()))
                .unwrap();

            until(
                &|event| matches!(event, Event::Progress(Progress::Started { name, .. }) if name == "exec"),
            );
            assert!(session.steer(1, prompt("first steer")));
            assert!(session.steer(2, prompt("second steer")));
            assert!(session.steer(3, prompt("cancel me")));
            assert!(session.cancel_steer(3));
            assert!(!session.cancel_steer(3));
            std::fs::write(&gate, "go").unwrap();

            until(&|event| {
                matches!(
                    event,
                    Event::Progress(Progress::Finished { error: None, .. })
                )
            });
            until(&|event| {
                matches!(
                    event,
                    Event::Progress(Progress::Finished { error: None, .. })
                )
            });
            let steered =
                until(&|event| matches!(event, Event::Progress(Progress::Steered { .. })));
            assert!(matches!(
                steered,
                Event::Progress(Progress::Steered { reply: None, ref ids }) if ids == &[1, 2]
            ));
            assert!(!session.cancel_steer(1));

            let (req2, body2) = receive();
            let key = if api == Api::ChatCompletions {
                "messages"
            } else {
                "input"
            };
            let items = body2[key].as_array().unwrap();
            let id_key = if api == Api::ChatCompletions {
                "tool_call_id"
            } else {
                "call_id"
            };
            let out_key = if api == Api::ChatCompletions {
                "content"
            } else {
                "output"
            };
            let first_out = items
                .iter()
                .find(|m| m[id_key] == "c1" && m.get(out_key).is_some())
                .unwrap()
                .get(out_key)
                .unwrap()
                .as_str()
                .unwrap();
            assert!(first_out.contains("done-first"), "{first_out:?}");
            let second_out = items
                .iter()
                .find(|m| m[id_key] == "c2" && m.get(out_key).is_some())
                .unwrap()
                .get(out_key)
                .unwrap()
                .as_str()
                .unwrap();
            assert!(second_out.contains("done-second"), "{second_out:?}");
            assert_eq!(items.last().unwrap()["role"], "user");
            assert_eq!(
                items.last().unwrap()["content"],
                "first steer\n\nsecond steer"
            );
            assert!(!body2.to_string().contains("cancel me"));

            let response2 = match api {
                Api::ChatCompletions => json!({"choices":[{"message":{"content":"all updated"}}]}),
                Api::Responses => {
                    json!({"output":[{"type":"message","content":[{"type":"output_text","text":"all updated"}]}]})
                }
            };
            req2.respond(tiny_http::Response::from_string(response2.to_string()))
                .unwrap();
            until(
                &|event| matches!(event, Event::Finished(Ok(reply)) if reply.text == "all updated"),
            );
            assert!(!session.steer(4, prompt("too late")));
        }
    }

    #[test]
    fn steer_does_not_interrupt_in_flight_request_and_supports_images_and_cancel() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();
        let prompt = |text: &str| Prompt {
            text: text.into(),
            ..Default::default()
        };
        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };
        let until = |check: &dyn Fn(&Event) -> bool| {
            let start = Instant::now();
            loop {
                if let Some(event) = session.poll().unwrap()
                    && check(&event)
                {
                    break event;
                }
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. In-flight final text reply completes untouched; batched steers follow it.
        session.send(prompt("question")).unwrap();
        let (req1, _) = receive();
        assert!(session.steer(1, prompt("follow up 1")));
        assert!(session.steer(2, prompt("follow up 2")));
        assert!(
            server
                .recv_timeout(Duration::from_millis(120))
                .unwrap()
                .is_none()
        );
        req1.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"initial answer"}}]}"#,
        ))
        .unwrap();
        let event = until(&|event| matches!(event, Event::Progress(Progress::Steered { .. })));
        assert!(matches!(
            event,
            Event::Progress(Progress::Steered { reply: Some(ref text), ref ids })
                if text == "initial answer" && ids == &[1, 2]
        ));
        let (req2, body2) = receive();
        let messages = body2["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["role"], "assistant");
        assert_eq!(messages[messages.len() - 2]["content"], "initial answer");
        assert_eq!(messages[messages.len() - 1]["role"], "user");
        assert_eq!(
            messages[messages.len() - 1]["content"],
            "follow up 1\n\nfollow up 2"
        );

        // 2. Cancelling before response finishes prevents sending a steer.
        assert!(session.steer(3, prompt("never mind")));
        assert!(session.cancel_steer(3));
        req2.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"final answer"}}]}"#,
        ))
        .unwrap();
        until(&|event| matches!(event, Event::Finished(Ok(reply)) if reply.text == "final answer"));
        assert!(
            server
                .recv_timeout(Duration::from_millis(80))
                .unwrap()
                .is_none()
        );

        // 3. Steer arriving before a tool call starts waits for that call to finish and merges images.
        let dir = tempfile::tempdir().unwrap();
        let img1 = dir.path().join("a.png");
        let img2 = dir.path().join("b.png");
        fs::write(&img1, b"\x89PNG\r\n\x1a\nA").unwrap();
        fs::write(&img2, b"\x89PNG\r\n\x1a\nB").unwrap();
        session.send(prompt("build")).unwrap();
        let (req3, _) = receive();
        assert!(session.steer(
            4,
            Prompt {
                text: String::new(),
                images: vec![img1],
            }
        ));
        assert!(session.steer(
            5,
            Prompt {
                text: "use release".into(),
                images: vec![img2],
            }
        ));
        req3.respond(tiny_http::Response::from_string(
            json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"c1","function":{"name":"exec","arguments":r#"{"command":"printf ran-before-steer"}"#}}]}}]}).to_string(),
        ))
        .unwrap();
        let (req4, body4) = receive();
        let messages = body4["messages"].as_array().unwrap();
        let tool_out = messages.iter().find(|m| m["tool_call_id"] == "c1").unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(tool_out.contains("ran-before-steer"), "{tool_out:?}");
        let parts = messages.last().unwrap()["content"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "use release");
        assert_eq!(parts.len(), 3);
        req4.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"built"}}]}"#,
        ))
        .unwrap();
        until(&|event| matches!(event, Event::Finished(Ok(reply)) if reply.text == "built"));
    }

    #[test]
    fn stop_cancels_exec_batch_tail_and_drops_undelivered_steers() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();
        let send = |text: &str| {
            session
                .send(Prompt {
                    text: text.into(),
                    ..Default::default()
                })
                .unwrap()
        };
        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };
        let until = |check: &dyn Fn(&Event) -> bool| {
            let start = Instant::now();
            loop {
                if let Some(event) = session.poll().unwrap()
                    && check(&event)
                {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(5));
            }
        };
        send("initial task");
        let (_stalled, first) = receive();
        send("changed direction");
        let (req, next) = receive();
        let messages = next["messages"].as_array().unwrap();
        assert!(messages.starts_with(first["messages"].as_array().unwrap()));
        assert_eq!(messages.last().unwrap()["content"], "changed direction");
        let calls = ["sleep 15", "echo unexpected"].map(|command| json!({
            "type":"function", "id":command, "function":{"name":"exec","arguments":json!({"command":command}).to_string()}
        }));
        req.respond(tiny_http::Response::from_string(
            json!({"choices":[{"message":{"tool_calls":calls}}]}).to_string(),
        ))
        .unwrap();
        until(&|event| matches!(event, Event::Progress(Progress::Started { .. })));
        assert!(session.steer(
            1,
            Prompt {
                text: "undelivered steer".into(),
                ..Default::default()
            }
        ));
        session.stop();
        session.stop();
        assert!(!session.steer(
            2,
            Prompt {
                text: "while stopping".into(),
                ..Default::default()
            }
        ));
        until(
            &|event| matches!(event, Event::Finished(Err(e)) if e.to_string() == "Stopped by user"),
        );
        send("continue");
        let (req, next) = receive();
        let messages = next["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"], "continue");
        assert!(!next.to_string().contains("undelivered steer"));
        assert!(
            messages
                .iter()
                .any(|m| m["tool_call_id"] == "echo unexpected"
                    && m["content"] == "Not executed: interrupted by user")
        );
        req.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"done"}}]}"#,
        ))
        .unwrap();
        until(&|event| matches!(event, Event::Finished(Ok(reply)) if reply.text == "done"));
    }

    #[test]
    fn root_finishes_turn_while_subagent_runs_and_wakes_on_updates_and_forwards_steered_on_stop() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();
        let prompt = |text: &str| Prompt {
            text: text.into(),
            ..Default::default()
        };
        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };
        session.send(prompt("delegate")).unwrap();
        let (req1, _) = receive();
        req1.respond(tiny_http::Response::from_string(
            json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"s1","function":{"name":"spawn_agent","arguments":r#"{"name":"worker","task":"slow task"}"#}}]}}]}).to_string(),
        ))
        .unwrap();
        let (a, body_a) = receive();
        let (b, _body_b) = receive();
        let (parent_req, child_req) = if body_a.to_string().contains("slow task")
            && body_a["messages"][1]["content"]
                .as_str()
                .is_some_and(|s| s.contains("supervisor/worker"))
        {
            (b, a)
        } else {
            (a, b)
        };
        parent_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"waiting on worker"}}]}"#,
            ))
            .unwrap();
        // Root finishes its turn naturally while worker is still running.
        let start = Instant::now();
        loop {
            if let Some(Event::Finished(Ok(reply))) = session.poll().unwrap() {
                assert_eq!(reply.text, "waiting on worker");
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }

        // Complete the child and verify pending_mail + wake_for_mail delivers both messages.
        child_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"child done"}}]}"#,
            ))
            .unwrap();
        let start = Instant::now();
        while !session.team.pending_mail() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }
        session.wake_for_mail().unwrap();
        let (woken_req, woken_body) = receive();
        let woken_messages = woken_body["messages"].as_array().unwrap();
        assert!(
            woken_messages
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"] == "waiting on worker"),
            "{woken_body}"
        );
        assert!(
            woken_messages.iter().any(|m| m["content"]
                .as_str()
                .is_some_and(|s| s.contains("child done"))),
            "{woken_body}"
        );
        woken_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"all done"}}]}"#,
            ))
            .unwrap();
        let start = Instant::now();
        loop {
            if let Some(Event::Finished(Ok(reply))) = session.poll().unwrap() {
                assert_eq!(reply.text, "all done");
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }

        // Verify send_message from a child also marks pending_mail for an idle root.
        session
            .team
            .send(Some(1), 0, "intermediate update")
            .unwrap();
        assert!(session.team.pending_mail());
        session.wake_for_mail().unwrap();
        let (msg_req, msg_body) = receive();
        assert!(
            msg_body.to_string().contains("intermediate update"),
            "{msg_body}"
        );
        msg_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"noted"}}]}"#,
            ))
            .unwrap();
        let start = Instant::now();
        loop {
            if let Some(Event::Finished(Ok(reply))) = session.poll().unwrap() {
                assert_eq!(reply.text, "noted");
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }

        // Verify Progress::Steered is still forwarded on session.stop() when emitted right before Esc.
        session.send(prompt("first")).unwrap();
        let (steer_req1, _) = receive();
        assert!(session.steer(1, prompt("summarize now")));
        steer_req1
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"first reply"}}]}"#,
            ))
            .unwrap();
        let (steered_req, steered_body) = receive();
        assert_eq!(
            steered_body["messages"].as_array().unwrap().last().unwrap()["content"],
            "summarize now"
        );
        session.stop();
        let start = Instant::now();
        let mut saw_steered = false;
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(Progress::Steered { ids, .. }) if ids == [1] => {
                        saw_steered = true;
                    }
                    Event::Finished(Err(err)) if err.to_string() == "Stopped by user" => break,
                    _ => {}
                }
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_steered);
        drop(steered_req);
    }

    #[test]
    fn footer_accumulates_totals_while_keeping_context_per_request() {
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
                .unwrap_or_else(|| {
                    for (_, _, event) in session.replies.try_iter() {
                        if let Event::Finished(Err(error)) = event {
                            panic!("Session failed: {error:#}");
                        }
                    }
                    panic!("Expected a provider request");
                })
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
        let mut saw_request_usage = 0usize;
        loop {
            match session
                .replies
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .2
            {
                Event::Finished(result) => {
                    chat.finish(Ok(result.unwrap()));
                    break;
                }
                Event::RequestUsage(kind, usage, estimate) => {
                    assert_eq!(kind, RequestKind::Conversation);
                    saw_request_usage += 1;
                    chat.commit_request_usage(kind, usage, estimate);
                    // Committed totals reflect request 1 once with no in-flight double-count.
                    assert_eq!(chat.totals.input, Some(5980));
                    assert_eq!(chat.totals.output, Some(20));
                    assert_eq!(chat.displayed_totals(), chat.totals);
                }
                Event::Delta(text, usage, estimate) => {
                    if text == "done" {
                        assert_eq!(usage, Usage::default());
                        assert_eq!(estimate.output, Some(1));
                    }
                    chat.update_usage(usage, estimate);
                    if text == "done" {
                        assert_eq!(estimate.input, None);
                        assert_eq!(chat.displayed_totals().input, Some(5980));
                        assert_eq!(chat.displayed_totals().last_input, Some(5980));
                        assert_eq!(chat.displayed_totals().output, Some(21));
                        assert!(chat.displayed_totals().output_estimated);
                    }
                    if !text.is_empty() {
                        chat.append_delta(&text);
                    }
                }
                Event::Progress(event) => chat.progress(event),
                Event::CompactionFinished { manual, result } => {
                    chat.finish_compaction(manual, result);
                }
            }
        }
        assert_eq!(saw_request_usage, 1);
        let mut frame = String::new();
        crate::view::footer(&mut frame, &chat, 160, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains(" 64%"), "{plain}");
        assert!(plain.contains("↑ 12.4K · ↓ 120 · 12.5K tokens"), "{plain}");
        assert_eq!(chat.usage.total, Some(6500));
        assert_eq!(chat.usage.input, Some(6400));
        assert_eq!(chat.usage.output, Some(100));
        assert_eq!(chat.totals.input, Some(12380));
        assert_eq!(chat.totals.output, Some(120));
        assert!(!chat.totals.total_estimated());
        assert_eq!(chat.displayed_totals(), chat.totals);
    }

    #[test]
    fn intermediate_usage_captures_non_streaming_and_responses_and_survives_stop() {
        use crate::usage::SessionUsage;
        use serde_json::json;
        use std::time::{Duration, Instant};

        let drain = |session: &Session, chat: &mut crate::chat::Chat| {
            let start = Instant::now();
            loop {
                if let Some(event) = session.poll().unwrap() {
                    match event {
                        Event::Progress(progress) => chat.progress(progress),
                        Event::Delta(text, usage, estimate) => {
                            chat.update_usage(usage, estimate);
                            if !text.is_empty() {
                                chat.append_delta(&text);
                            }
                        }
                        Event::RequestUsage(kind, usage, estimate) => {
                            chat.commit_request_usage(kind, usage, estimate);
                        }
                        Event::Finished(result) => {
                            let ok = result.is_ok();
                            chat.finish(result);
                            return ok;
                        }
                        Event::CompactionFinished { manual, result } => {
                            chat.finish_compaction(manual, result);
                        }
                    }
                }
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. Api::Responses streaming `response.completed` on a tool round emits no Delta usage,
        //    yet must be accumulated via RequestUsage; non-streaming JSON follows the same path.
        for api in [Api::Responses, Api::ChatCompletions] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
            config.providers.get_mut("acme").unwrap().api = api;
            config.model_settings_mut("acme", "m1").context_window = NonZeroU64::new(100_000);
            let session = Session::from_parts(config, None).unwrap();
            session
                .send(Prompt {
                    text: "check".into(),
                    images: vec![],
                })
                .unwrap();
            let req1 = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body1 = match api {
                Api::Responses => format!(
                    "event: response.completed\ndata: {}\n\n",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "output": [{
                                "type": "function_call",
                                "call_id": "c1",
                                "name": "list_agents",
                                "arguments": "{}"
                            }],
                            "usage": {"input_tokens": 1000, "output_tokens": 50, "total_tokens": 1050}
                        }
                    })
                ),
                Api::ChatCompletions => json!({
                    "choices": [{"message": {"tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": {"name": "list_agents", "arguments": "{}"}
                    }]}}],
                    "usage": {"prompt_tokens": 1000, "completion_tokens": 50, "total_tokens": 1050}
                })
                .to_string(),
            };
            req1.respond(tiny_http::Response::from_string(body1))
                .unwrap();

            let req2 = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body2 = match api {
                Api::Responses => format!(
                    "event: response.completed\ndata: {}\n\n",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                            "usage": {"input_tokens": 1200, "output_tokens": 30, "total_tokens": 1230}
                        }
                    })
                ),
                Api::ChatCompletions => json!({
                    "choices": [{"message": {"content": "ok"}}],
                    "usage": {"prompt_tokens": 1200, "completion_tokens": 30, "total_tokens": 1230}
                })
                .to_string(),
            };
            req2.respond(tiny_http::Response::from_string(body2))
                .unwrap();

            let mut chat = crate::chat::Chat::default();
            assert!(drain(&session, &mut chat), "{api:?}");
            assert_eq!(
                chat.totals,
                SessionUsage {
                    input: Some(2200),
                    output: Some(80),
                    input_estimated: false,
                    output_estimated: false,
                    cached: None,
                    actual_input: Some(2200),
                    cache_requests: 2,
                    cache_hits: 0,
                    last_input: Some(1200),
                    last_input_estimated: false,
                },
                "{api:?}"
            );
            assert_eq!(chat.usage.total, Some(1230), "{api:?}");
        }

        // 2. Esc/stop before polling preserves completed intermediate RequestUsage without
        //    committing the aborted follow-up request.
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut config = http_config(&format!("http://{}/v1", server.server_addr()));
        config.model_settings_mut("acme", "m1").context_window = NonZeroU64::new(200_000);
        let session = Session::from_parts(config, None).unwrap();
        let mut chat = crate::chat::Chat::default();
        chat.context_window = session.context_window();
        session
            .send(Prompt {
                text: "run".into(),
                images: vec![],
            })
            .unwrap();
        server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": {"name": "list_agents", "arguments": "{}"}
                    }]}}],
                    "usage": {"prompt_tokens": 180_000, "completion_tokens": 1_000, "total_tokens": 181_000}
                })
                .to_string(),
            ))
            .unwrap();
        let followup = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        session.stop();
        assert!(!drain(&session, &mut chat));
        drop(followup);
        assert_eq!(chat.totals.input, Some(180_000));
        assert_eq!(chat.totals.output, Some(1_000));
        assert_eq!(chat.displayed_totals(), chat.totals);

        // 3. Manual compaction runs through the LLM, preserves cumulative totals,
        //    and ctx % drops on the next request.
        session.compact().unwrap();
        let mut compact_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let compact_body: serde_json::Value =
            serde_json::from_reader(compact_req.as_reader()).unwrap();
        assert!(
            compact_body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        compact_req
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "checkpoint summary"}}],
                    "usage": {"prompt_tokens": 500, "completion_tokens": 100, "total_tokens": 600}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(progress) => chat.progress(progress),
                    Event::Delta(text, usage, estimate) => {
                        chat.update_usage(usage, estimate);
                        if !text.is_empty() {
                            chat.append_delta(&text);
                        }
                    }
                    Event::RequestUsage(kind, usage, estimate) => {
                        chat.commit_request_usage(kind, usage, estimate);
                    }
                    Event::CompactionFinished { manual, result } => {
                        assert!(manual);
                        assert!(result.unwrap());
                        chat.finish_compaction(manual, Ok(true));
                        break;
                    }
                    Event::Finished(Ok(_)) => panic!("unexpected Finished(Ok) during compaction"),
                    Event::Finished(Err(err)) => {
                        panic!("unexpected Finished(Err) during compaction: {err}")
                    }
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(chat.totals.input, Some(180_500));
        assert_eq!(chat.totals.output, Some(1_100));
        session
            .send(Prompt {
                text: "after compact".into(),
                images: vec![],
            })
            .unwrap();
        server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "short"}}],
                    "usage": {"prompt_tokens": 19_500, "completion_tokens": 500, "total_tokens": 20_000}
                })
                .to_string(),
            ))
            .unwrap();
        assert!(drain(&session, &mut chat));
        let mut frame = String::new();
        crate::view::footer(&mut frame, &chat, 180, 24);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains(" 9.8%"), "{plain}");
        assert!(plain.contains("↑ 200K · ↓ 1.6K · 201.6K tokens"), "{plain}");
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

        // Leave room for the tool schemas: this server handles one request, not a handoff.
        let mut second = http_config(&base_b);
        second
            .providers
            .get_mut("acme")
            .expect("provider exists")
            .settings
            .entry("m1".to_owned())
            .or_default()
            .context_window = NonZeroU64::new(80_000);
        session.reconfigure(second).expect("the save applies");
        // The footer state is correct before any reply arrives.
        assert_eq!(session.status(), "(Acme) m1");
        assert_eq!(session.context_window(), Some(80_000));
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

    #[test]
    fn cache_target_resolves_bare_model_per_model_api_and_sanitizes_base_url() {
        let mut cfg = config("acme/m1", &["m1", "m2"]);
        cfg.providers.get_mut("acme").unwrap().base_url =
            "https://user:secret@example.com/v1/".into();
        cfg.model_settings_mut("acme", "m2").api = Some(Api::Responses);

        let bare = Session::start(cfg.clone(), PathBuf::new(), Some("m1".into()), vec![])
            .unwrap()
            .session
            .unwrap();
        let mut full = Session::start(cfg.clone(), PathBuf::new(), Some("acme/m1".into()), vec![])
            .unwrap()
            .session
            .unwrap();
        let expected_m1 =
            CacheTarget::new("acme", "m1", Api::ChatCompletions, "https://example.com/v1");
        assert_eq!(bare.cache_target(), expected_m1);
        assert_eq!(full.cache_target(), expected_m1);

        full.switch_model(cfg.clone(), "acme/m2").unwrap();
        assert_eq!(
            full.cache_target(),
            CacheTarget::new("acme", "m2", Api::Responses, "https://example.com/v1")
        );

        // Failed reconfigure does not alter the live cache target.
        let mut bad = cfg.clone();
        bad.providers.get_mut("acme").unwrap().base_url = "https://other.example/v1?k=1".into();
        assert!(full.reconfigure(bad).is_err());
        assert_eq!(full.cache_target().base_url, "https://example.com/v1");

        // Changing provider base_url updates the live cache target.
        let mut moved = cfg;
        moved.providers.get_mut("acme").unwrap().base_url = "https://other.example/v1".into();
        full.reconfigure(moved).unwrap();
        assert_eq!(full.cache_target().base_url, "https://other.example/v1");
    }

    #[test]
    fn build_client_and_reconfigure_wire_global_timeout_and_retries() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut cfg = http_config(&format!("http://{}/v1", server.server_addr()));
        cfg.request_timeout_secs = 37;
        cfg.max_retries = 6;
        let client = build_client(&cfg.with_efforts(), None).unwrap();
        assert_eq!(client.timeout_secs(), 37);
        assert_eq!(client.max_retries(), 6);

        let dir = tempfile::tempdir().unwrap();
        let session = Session::start(cfg.clone(), dir.path().join("config.toml"), None, vec![])
            .unwrap()
            .session
            .unwrap();
        cfg.max_retries = 0;
        session.reconfigure(cfg).unwrap();
        session
            .send(Prompt {
                text: "ping".into(),
                ..Default::default()
            })
            .unwrap();
        let req = server
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        req.respond(
            tiny_http::Response::from_string(r#"{"error":{"message":"unavailable"}}"#)
                .with_status_code(503),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match session.poll().unwrap() {
                Some(Event::Finished(result)) => {
                    assert!(result.is_err());
                    break;
                }
                Some(Event::Progress(crate::llm::Progress::Retrying(msg))) => {
                    panic!("expected no retries after reconfigure, got {msg}");
                }
                Some(_) => {}
                None => {
                    assert!(std::time::Instant::now() < deadline, "timed out waiting");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        assert!(
            server
                .recv_timeout(std::time::Duration::from_millis(100))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn build_client_for_validates_provider_and_model_lazily() {
        use crate::config::{Effort, ModelSettings};

        let mut cfg = config("acme/m1", &["m1", "off", "off-preset"]);
        cfg.request_timeout_secs = 42;
        cfg.max_retries = 4;
        cfg.effort_overrides.insert("acme/m1".into(), Effort::High);
        cfg.model_settings_mut("acme", "off").enabled = Some(false);
        cfg.presets.insert(
            "hidden".into(),
            ModelSettings {
                enabled: Some(false),
                ..ModelSettings::default()
            },
        );
        cfg.model_settings_mut("acme", "off-preset").preset = Some("hidden".into());

        // Local provider with slash-containing model ID and no auth.
        let mut local = provider(&["openai/gpt-4o"]);
        local.api_key = None;
        cfg.providers.insert("openrouter".into(), local);

        // Unrelated malformed providers must not block valid providers.
        let mut both_keys = provider(&["m"]);
        both_keys.api_key = Some("sk-inline".into());
        both_keys.api_key_env = Some("NEXI_TEST_SESSION_BOTH_KEYS".into());
        cfg.providers.insert("both-keys".into(), both_keys);

        let mut bad_url = provider(&["m"]);
        bad_url.base_url = "https://example.com/v1?key=leak".into();
        cfg.providers.insert("bad-url".into(), bad_url);

        let mut bad_env = provider(&["m"]);
        bad_env.api_key = None;
        bad_env.api_key_env = Some("123BAD".into());
        cfg.providers.insert("bad-env".into(), bad_env);

        let mut missing_env = provider(&["m"]);
        missing_env.api_key = None;
        missing_env.api_key_env = Some("NEXI_TEST_SESSION_MISSING_ENV_9F3A".into());
        // SAFETY: Unique test-only variable name.
        unsafe { std::env::remove_var("NEXI_TEST_SESSION_MISSING_ENV_9F3A") };
        cfg.providers.insert("missing-env".into(), missing_env);

        let runtime = cfg.with_efforts();
        let client = build_client_for(&runtime, "acme", "m1").expect("valid model builds");
        assert_eq!(client.timeout_secs(), 42);
        assert_eq!(client.max_retries(), 4);
        assert_eq!(client.effort.as_deref(), Some("high"));

        assert!(build_client_for(&runtime, "openrouter", "openai/gpt-4o").is_ok());

        assert!(
            build_client_for(&runtime, "ghost", "m1")
                .err()
                .unwrap()
                .to_string()
                .contains("Unknown provider")
        );
        assert!(
            build_client_for(&runtime, "acme", "missing")
                .err()
                .unwrap()
                .to_string()
                .contains("Unregistered model")
        );
        assert!(
            build_client_for(&runtime, "acme", "")
                .err()
                .unwrap()
                .to_string()
                .contains("Unregistered model")
        );
        assert!(
            build_client_for(&runtime, "acme", "off")
                .err()
                .unwrap()
                .to_string()
                .contains("disabled")
        );
        assert!(
            build_client_for(&runtime, "acme", "off-preset")
                .err()
                .unwrap()
                .to_string()
                .contains("disabled")
        );
        // Even an unexpanded Config still rejects a preset-disabled model.
        assert!(
            build_client_for(&cfg, "acme", "off-preset")
                .err()
                .unwrap()
                .to_string()
                .contains("disabled")
        );
        assert!(
            build_client_for(&runtime, "both-keys", "m")
                .err()
                .unwrap()
                .to_string()
                .contains("not both")
        );
        assert!(
            build_client_for(&runtime, "bad-url", "m")
                .err()
                .unwrap()
                .to_string()
                .contains("base_url")
        );
        assert!(
            build_client_for(&runtime, "bad-env", "m")
                .err()
                .unwrap()
                .to_string()
                .contains("api_key_env")
        );
        assert!(
            build_client_for(&runtime, "missing-env", "m")
                .err()
                .unwrap()
                .to_string()
                .contains("NEXI_TEST_SESSION_MISSING_ENV_9F3A")
        );
    }

    #[test]
    fn apply_updates_team_model_catalog_and_active_model_immediately() {
        use crate::config::Effort;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.server_addr());
        let make_cfg = |models: &[&str]| {
            let mut cfg = config("acme/m1", models);
            cfg.providers.get_mut("acme").unwrap().base_url = base_url.clone();
            cfg
        };
        let list_models = |session: &Session| -> Vec<(String, bool, Option<String>)> {
            let raw = session.team.root().call("list_models", &json!({})).unwrap();
            let items: Vec<Value> = serde_json::from_str(&raw).unwrap();
            items
                .into_iter()
                .map(|item| {
                    (
                        item["id"].as_str().unwrap().to_owned(),
                        item["current"].as_bool().unwrap(),
                        item.get("effort")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    )
                })
                .collect()
        };

        // Start with a bare model pin to confirm Team receives the canonical active ID.
        let mut session = Session::start(
            make_cfg(&["m1", "m2"]),
            PathBuf::new(),
            Some("m1".into()),
            Vec::new(),
        )
        .unwrap()
        .session
        .unwrap();
        assert_eq!(
            list_models(&session),
            [
                ("acme/m1".into(), true, None),
                ("acme/m2".into(), false, None),
            ]
        );

        // Hold an in-flight request so the worker cannot drain Command::Client yet.
        session
            .send(Prompt {
                text: "hold".into(),
                ..Default::default()
            })
            .unwrap();
        let req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();

        let mut updated = make_cfg(&["m1", "m2", "m3"]);
        updated.model_settings_mut("acme", "m2").enabled = Some(false);
        updated
            .effort_overrides
            .insert("acme/m3".into(), Effort::High);
        session.reconfigure(updated.clone()).unwrap();
        assert_eq!(
            list_models(&session),
            [
                ("acme/m1".into(), true, None),
                ("acme/m3".into(), false, Some("high".into())),
            ]
        );

        // Switching the active model mid-turn updates Team immediately as well.
        session.switch_model(updated, "acme/m3").unwrap();
        assert_eq!(
            list_models(&session),
            [
                ("acme/m1".into(), false, None),
                ("acme/m3".into(), true, Some("high".into())),
            ]
        );

        // A rejected reconfigure leaves Team's live catalog untouched.
        let mut invalid = make_cfg(&["m1"]);
        invalid.providers.get_mut("acme").unwrap().base_url = "https://example.com/v1?x=1".into();
        assert!(session.reconfigure(invalid).is_err());
        assert_eq!(
            list_models(&session),
            [
                ("acme/m1".into(), false, None),
                ("acme/m3".into(), true, Some("high".into())),
            ]
        );

        req.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"ok"}}]}"#,
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(Ok(_))) = session.poll().unwrap() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for turn finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // Wait for the worker to drain both queued Command::Client messages behind the turn.
        session.drain_worker();
        assert_eq!(
            list_models(&session),
            [
                ("acme/m1".into(), false, None),
                ("acme/m3".into(), true, Some("high".into())),
            ]
        );
    }

    fn model_notice(added: &[&str], removed: &[&str]) -> String {
        format!(
            "<skill_catalog_update>\n{}\n</skill_catalog_update>",
            serde_json::json!({"added": added, "removed": removed})
        )
    }

    fn finish_turn(session: &Session) -> Result<Reply> {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(Event::Finished(result)) = session.poll()? {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for turn finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn idle_notify_skills_waits_for_prompt_and_keeps_ordered_notices() {
        use std::time::Duration;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let session = Session::from_parts(
            http_config(&format!("http://{}/v1", server.server_addr())),
            None,
        )
        .unwrap();
        let generation = *session.generation.lock().unwrap();
        let added = model_notice(&["alpha"], &[]);
        session.notify_skills(added.clone()).unwrap();
        session.notify_skills(" \n".into()).unwrap();
        session.notify_skills(String::new()).unwrap();
        assert_eq!(*session.generation.lock().unwrap(), generation);
        assert!(!session.steers.lock().unwrap().busy);
        assert!(!matches!(
            server.recv_timeout(Duration::from_millis(100)),
            Ok(Some(_))
        ));

        session
            .send(Prompt {
                text: "hello".into(),
                ..Default::default()
            })
            .unwrap();
        let mut request = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(request.as_reader()).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let notices: Vec<_> = messages
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("skill_catalog_update"))
            })
            .collect();
        assert_eq!(notices.len(), 1, "{body}");
        assert_eq!(notices[0]["content"].as_str(), Some(added.as_str()));
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["content"] == "hello")
                .count(),
            1,
            "{body}"
        );
        request
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();

        let removed = model_notice(&[], &["alpha"]);
        let generation = *session.generation.lock().unwrap();
        session.notify_skills(removed.clone()).unwrap();
        assert_eq!(*session.generation.lock().unwrap(), generation);
        assert!(!matches!(
            server.recv_timeout(Duration::from_millis(100)),
            Ok(Some(_))
        ));
        session
            .send(Prompt {
                text: "second".into(),
                ..Default::default()
            })
            .unwrap();
        let mut request = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(request.as_reader()).unwrap();
        let notices: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("skill_catalog_update"))
            })
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(notices, [added.as_str(), removed.as_str()], "{body}");
        assert_eq!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["content"] == "second")
                .count(),
            1,
            "{body}"
        );
        request
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn notify_skills_during_active_turn_reaches_next_request_boundary() {
        use crate::llm::Progress;
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let session = Session::from_parts(
            http_config(&format!("http://{}/v1", server.server_addr())),
            None,
        )
        .unwrap();
        session
            .send(Prompt {
                text: "start".into(),
                ..Default::default()
            })
            .unwrap();
        let mut first = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let _first_body: serde_json::Value = serde_json::from_reader(first.as_reader()).unwrap();
        let generation = *session.generation.lock().unwrap();
        let notice = model_notice(&["gamma"], &[]);
        session.notify_skills(notice.clone()).unwrap();
        assert_eq!(*session.generation.lock().unwrap(), generation);

        first
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"list_agents","arguments":"{}"}}]}}]}"#,
            ))
            .unwrap();
        let mut second = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(second.as_reader()).unwrap();
        let notices: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("skill_catalog_update"))
            })
            .collect();
        assert_eq!(notices.len(), 1, "{body}");
        assert_eq!(notices[0]["content"], notice);
        assert_eq!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["content"] == "start")
                .count(),
            1,
            "{body}"
        );
        second
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"done"}}]}"#,
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_steered = false;
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(Progress::Steered { .. }) => saw_steered = true,
                    Event::Finished(result) => {
                        result.unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for turn finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!saw_steered);
    }

    #[test]
    fn notify_skills_during_final_reply_waits_for_next_user_turn() {
        use std::time::Duration;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let session = Session::from_parts(
            http_config(&format!("http://{}/v1", server.server_addr())),
            None,
        )
        .unwrap();
        session
            .send(Prompt {
                text: "first".into(),
                ..Default::default()
            })
            .unwrap();
        let mut first = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let _: serde_json::Value = serde_json::from_reader(first.as_reader()).unwrap();
        session
            .notify_skills(model_notice(&["delta"], &[]))
            .unwrap();
        first
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"one"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();
        assert!(!matches!(
            server.recv_timeout(Duration::from_millis(100)),
            Ok(Some(_))
        ));

        session
            .send(Prompt {
                text: "second".into(),
                ..Default::default()
            })
            .unwrap();
        let mut second = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(second.as_reader()).unwrap();
        let notices: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("skill_catalog_update"))
            })
            .collect();
        assert_eq!(notices.len(), 1, "{body}");
        assert_eq!(
            notices[0]["content"],
            "<skill_catalog_update>\n{\"added\":[\"delta\"],\"removed\":[]}\n</skill_catalog_update>"
        );
        second
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"two"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn idle_notification_survives_session_resume_once() {
        use std::time::Duration;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let root = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        dir.writable_path().unwrap();
        let started =
            Session::start_in(config.clone(), PathBuf::new(), None, Vec::new(), Some(&dir))
                .unwrap();
        let session = started.session.unwrap();
        let notice = model_notice(&["epsilon"], &[]);
        session.notify_skills(notice.clone()).unwrap();
        // One recent entry makes the barrier flush the queued notice without compacting.
        session.drain_worker();
        drop(session);

        let started =
            Session::start_in(config, PathBuf::new(), None, Vec::new(), Some(&dir)).unwrap();
        let session = started.session.unwrap();
        session
            .send(Prompt {
                text: "next".into(),
                ..Default::default()
            })
            .unwrap();
        let mut request = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(request.as_reader()).unwrap();
        let notices: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("skill_catalog_update"))
            })
            .collect();
        assert_eq!(notices.len(), 1, "{body}");
        assert_eq!(notices[0]["content"], notice);
        request
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn pending_idle_notification_defers_until_session_materializes() {
        use std::time::Duration;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let root = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        assert!(!dir.path().try_exists().unwrap());
        let started =
            Session::start_in(config, PathBuf::new(), None, Vec::new(), Some(&dir)).unwrap();
        let session = started.session.unwrap();
        let notice = model_notice(&["pending"], &[]);
        session.notify_skills(notice.clone()).unwrap();
        // FIFO barrier: the idle notification was handled without creating the
        // pending session directory.
        session.drain_worker();
        assert!(
            !dir.path().try_exists().unwrap(),
            "idle notification must not materialize the pending session"
        );

        // chat.save_chat materializes the directory before submitting. The
        // deferred notice must flush before the incoming prompt and persist.
        dir.writable_path().unwrap();
        session
            .send(Prompt {
                text: "hello".into(),
                ..Default::default()
            })
            .unwrap();
        let mut request = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(request.as_reader()).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let notice_pos = messages
            .iter()
            .position(|message| message["role"] == "user" && message["content"] == notice)
            .expect("deferred notice in request");
        let prompt_pos = messages
            .iter()
            .position(|message| message["role"] == "user" && message["content"] == "hello")
            .expect("prompt in request");
        assert!(notice_pos < prompt_pos, "{body}");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["content"] == notice)
                .count(),
            1,
            "{body}"
        );
        let saved = std::fs::read_to_string(dir.path().join("context-0.jsonl")).unwrap();
        assert!(
            saved.contains("skill_catalog_update") && saved.contains("pending"),
            "{saved}"
        );
        request
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
            ))
            .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn idle_notification_journal_failure_surfaces_through_poll() {
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let root = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        dir.writable_path().unwrap();
        let started =
            Session::start_in(config, PathBuf::new(), None, Vec::new(), Some(&dir)).unwrap();
        let session = started.session.unwrap();
        std::fs::create_dir(dir.path().join("context-0.jsonl")).unwrap();
        session
            .notify_skills(model_notice(&["blocked"], &[]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match session.poll() {
                Ok(Some(_)) => panic!("unexpected event before journal failure"),
                Ok(None) => {}
                Err(error) => {
                    assert!(
                        error
                            .to_string()
                            .contains("Failed to persist skill notification"),
                        "{error}"
                    );
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for journal failure"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn mid_turn_effort_change_applies_to_next_tool_round_without_handoff() {
        use crate::config::Effort;
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gate_dir = tempfile::tempdir().unwrap();
        let gate1 = gate_dir.path().join("gate1");
        let gate2 = gate_dir.path().join("gate2");
        let mut cfg = Config {
            default_model: "a/m1".into(),
            providers: std::collections::BTreeMap::from([(
                "a".to_owned(),
                Provider {
                    name: Some("A".to_owned()),
                    api: crate::llm::Api::ChatCompletions,
                    base_url: format!("http://{}/v1", server.server_addr()),
                    api_key: Some("sk-a".to_owned()),
                    api_key_env: None,
                    models: vec!["m1".to_owned()],
                    headers: std::collections::BTreeMap::new(),
                    settings: std::collections::BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").thinking = Some(
            toml::from_str(
                r#"
                default_effort = "low"
                efforts = ["low", "medium", "high"]
                "#,
            )
            .unwrap(),
        );
        let session = Session::from_parts(cfg.clone(), None).unwrap();
        assert_eq!(session.effort().as_deref(), Some("low"));
        session
            .send(Prompt {
                text: "run two tools".into(),
                ..Default::default()
            })
            .unwrap();

        let mut req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body1: Value = serde_json::from_reader(req1.as_reader()).unwrap();
        assert_eq!(body1["reasoning_effort"], "low");
        req1.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "c1",
                            "type": "function",
                            "function": {
                                "name": "exec",
                                "arguments": json!({"command": gated_exec_command(&gate1, "echo first")}).to_string()
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        ))
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Progress(Progress::Started { name, .. })) = session.poll().unwrap()
                && name == "exec"
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Change effort twice while tool 1 is running: high -> medium.
        let mut cfg_high = cfg.clone();
        cfg_high
            .effort_overrides
            .insert("a/m1".into(), Effort::High);
        session.reconfigure(cfg_high).unwrap();
        assert_eq!(session.effort().as_deref(), Some("high"));

        let mut cfg_medium = cfg.clone();
        cfg_medium
            .effort_overrides
            .insert("a/m1".into(), Effort::Medium);
        session.reconfigure(cfg_medium).unwrap();
        assert_eq!(session.effort().as_deref(), Some("medium"));
        std::fs::write(&gate1, "go").unwrap();

        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert_eq!(body2["reasoning_effort"], "medium");
        assert!(!body2["messages"].to_string().contains("turn_handoff"));
        req2.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "c2",
                            "type": "function",
                            "function": {
                                "name": "exec",
                                "arguments": json!({"command": gated_exec_command(&gate2, "echo second")}).to_string()
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        ))
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Progress(Progress::Started { name, .. })) = session.poll().unwrap()
                && name == "exec"
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Reset effort back to Default while tool 2 is running.
        session.reconfigure(cfg).unwrap();
        assert_eq!(session.effort().as_deref(), Some("low"));
        std::fs::write(&gate2, "go").unwrap();

        let mut req3 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body3: Value = serde_json::from_reader(req3.as_reader()).unwrap();
        assert_eq!(body3["reasoning_effort"], "low");
        assert!(!body3["messages"].to_string().contains("turn_handoff"));
        req3.respond(tiny_http::Response::from_string(
            json!({"choices": [{"message": {"content": "all done"}}]}).to_string(),
        ))
        .unwrap();

        let reply = finish_turn(&session).unwrap();
        assert_eq!(reply.text, "all done");
        assert_eq!(reply.effort.as_deref(), Some("low"));
    }

    #[test]
    fn late_mid_turn_effort_reset_clears_stale_reply_effort() {
        use crate::config::Effort;
        use serde_json::{Value, json};
        use std::time::Duration;

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut base_cfg = Config {
            default_model: "a/m1".into(),
            providers: std::collections::BTreeMap::from([(
                "a".to_owned(),
                Provider {
                    name: Some("A".to_owned()),
                    api: crate::llm::Api::Responses,
                    base_url: format!("http://{}/v1", server.server_addr()),
                    api_key: Some("sk-a".to_owned()),
                    api_key_env: None,
                    models: vec!["m1".to_owned()],
                    headers: std::collections::BTreeMap::new(),
                    settings: std::collections::BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        base_cfg.model_settings_mut("a", "m1").thinking = Some(
            toml::from_str(
                r#"
                default_effort = "low"
                efforts = ["low", "high"]
                "#,
            )
            .unwrap(),
        );
        let mut high_cfg = base_cfg.clone();
        high_cfg
            .effort_overrides
            .insert("a/m1".into(), Effort::High);

        // Case 1: reconfigure while the final request is in flight (hits post_swap).
        let session = Session::from_parts(high_cfg.clone(), None).unwrap();
        session
            .send(Prompt {
                text: "one shot".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body1: Value = serde_json::from_reader(req1.as_reader()).unwrap();
        assert_eq!(body1["reasoning"]["effort"], "high");

        session.reconfigure(base_cfg.clone()).unwrap();
        assert_eq!(session.effort().as_deref(), Some("low"));
        req1.respond(tiny_http::Response::from_string(
            json!({
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "done 1"}]
                }],
                "reasoning": {"effort": "high"}
            })
            .to_string(),
        ))
        .unwrap();
        let reply1 = finish_turn(&session).unwrap();
        assert_eq!(reply1.text, "done 1");
        assert_eq!(reply1.effort, None);
        assert_eq!(session.effort().as_deref(), Some("low"));

        // Case 2: reconfigure after Event::Finished is queued, before poll() drains it.
        session.reconfigure(high_cfg).unwrap();
        session
            .send(Prompt {
                text: "second shot".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert_eq!(body2["reasoning"]["effort"], "high");
        req2.respond(tiny_http::Response::from_string(
            json!({
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "done 2"}]
                }],
                "reasoning": {"effort": "high"}
            })
            .to_string(),
        ))
        .unwrap();
        // Give the worker time to finish and queue Event::Finished before reconfiguring.
        thread::sleep(Duration::from_millis(100));
        session.reconfigure(base_cfg).unwrap();
        assert_eq!(session.effort().as_deref(), Some("low"));
        let reply2 = finish_turn(&session).unwrap();
        assert_eq!(reply2.text, "done 2");
        assert_eq!(reply2.effort, None);
        assert_eq!(session.effort().as_deref(), Some("low"));
    }

    #[test]
    fn manual_compact_calls_llm_below_threshold_and_skips_when_already_compacted() {
        use crate::llm::Progress;
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();

        // Tiny turn well below auto-compact threshold.
        session
            .send(Prompt {
                text: "remember alpha".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"noted alpha"}}],"usage":{"prompt_tokens":150,"completion_tokens":50,"total_tokens":200}}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();

        session.compact().unwrap();
        let mut compact_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let compact_body: serde_json::Value =
            serde_json::from_reader(compact_req.as_reader()).unwrap();
        assert!(
            compact_body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION"),
            "{compact_body}"
        );
        compact_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"handoff checkpoint alpha"}}],"usage":{"prompt_tokens":180,"completion_tokens":30,"total_tokens":210}}"#,
            ))
            .unwrap();

        let mut saw_compacting = false;
        let mut saw_compaction_usage = false;
        let mut saw_compacted = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(Progress::Compacting) => saw_compacting = true,
                    Event::RequestUsage(RequestKind::Compaction, usage, _) => {
                        assert_eq!(usage.input, Some(180));
                        assert_eq!(usage.output, Some(30));
                        saw_compaction_usage = true;
                    }
                    Event::Progress(Progress::Compacted {
                        before,
                        after,
                        post_turn,
                        manual,
                    }) => {
                        assert!(before > 0 && after > 0);
                        assert!(!post_turn);
                        assert!(manual);
                        saw_compacted = true;
                    }
                    Event::CompactionFinished { manual, result } => {
                        assert!(manual);
                        assert!(result.unwrap());
                        break;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_compacting && saw_compaction_usage && saw_compacted);

        // Second immediate manual compaction finds only the checkpoint and skips HTTP.
        session.compact().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::CompactionFinished { manual, result } => {
                        assert!(manual);
                        assert!(!result.unwrap());
                        break;
                    }
                    _ => panic!("unexpected event on second compact"),
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(server.try_recv().unwrap().is_none());

        // Next turn includes the returned checkpoint summary.
        session
            .send(Prompt {
                text: "next question".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: serde_json::Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert!(
            body2["messages"]
                .to_string()
                .contains("handoff checkpoint alpha"),
            "{body2}"
        );
        req2.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"ok"}}]}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn manual_compact_on_empty_session_returns_false_without_materializing() {
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let root = tempfile::tempdir().unwrap();
        let dir =
            crate::storage::SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        assert!(!dir.path().try_exists().unwrap());
        let started =
            Session::start_in(config, PathBuf::new(), None, Vec::new(), Some(&dir)).unwrap();
        let session = started.session.unwrap();

        session.compact().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::CompactionFinished { manual, result }) = session.poll().unwrap() {
                assert!(manual);
                assert!(!result.unwrap());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(server.try_recv().unwrap().is_none());
        assert!(
            !dir.path().try_exists().unwrap(),
            "empty manual compaction must not materialize the pending session"
        );
    }

    #[test]
    fn manual_compact_stop_cancels_and_rolls_back_history() {
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();

        session
            .send(Prompt {
                text: "keep original fact".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"original answer"}}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120}}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();

        session.compact().unwrap();
        let compact_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        session.stop();
        drop(compact_req);

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::CompactionFinished { manual, result }) = session.poll().unwrap() {
                assert!(manual);
                assert_eq!(result.unwrap_err().to_string(), "Stopped by user");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Original history must still be intact on the next turn.
        session
            .send(Prompt {
                text: "follow up after cancel".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: serde_json::Value = serde_json::from_reader(req2.as_reader()).unwrap();
        let rendered = body2["messages"].to_string();
        assert!(rendered.contains("keep original fact"), "{rendered}");
        assert!(rendered.contains("original answer"), "{rendered}");
        req2.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"still here"}}]}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();
    }

    #[test]
    fn manual_compact_error_rolls_back_and_reports_failure() {
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let config = http_config(&format!("http://{}/v1", server.server_addr()));
        let session = Session::from_parts(config, None).unwrap();

        session
            .send(Prompt {
                text: "keep fact on error".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"answer before error"}}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120}}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();

        session.compact().unwrap();
        let compact_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        compact_req
            .respond(
                tiny_http::Response::from_string(
                    r#"{"error":{"message":"Compaction backend rejected"}}"#,
                )
                .with_status_code(400),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(Event::CompactionFinished { manual, result }) = session.poll().unwrap() {
                assert!(manual);
                assert!(result.is_err());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Original history must remain intact after a failed compaction.
        session
            .send(Prompt {
                text: "follow up after error".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: serde_json::Value = serde_json::from_reader(req2.as_reader()).unwrap();
        let rendered = body2["messages"].to_string();
        assert!(rendered.contains("keep fact on error"), "{rendered}");
        assert!(rendered.contains("answer before error"), "{rendered}");
        req2.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"recovered"}}]}"#,
        ))
        .unwrap();
        finish_turn(&session).unwrap();
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    fn config() -> Config {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "api":"chat-completions",
            "base_url":"http://127.0.0.1:1/v1",
            "models":["m"]
        }))
        .unwrap();
        Config {
            default_model: "acme/m".into(),
            providers: std::collections::BTreeMap::from([("acme".to_owned(), provider)]),
            ..Config::default()
        }
    }

    #[test]
    fn a_live_session_owns_one_mcp_manager_handle() {
        let started = Session::start(config(), PathBuf::new(), None, Vec::new()).expect("session");
        let session = started.session.expect("a live session");
        assert!(
            session.mcp().is_some(),
            "a live supervisor session owns a manager"
        );
        // The handle is cloneable for the UI and the runtime at the same time.
        let first = session.mcp().unwrap();
        let second = session.mcp().unwrap();
        first.reconcile();
        second.reconcile();
        // Session-derived starts (CLI `--model`, `/models`, wizard) all go
        // through the same construction path.
        let from_parts = Session::from_parts(config(), Some("acme/m".into())).expect("session");
        assert!(from_parts.mcp().is_some());
    }

    #[test]
    fn local_mode_has_no_session_and_therefore_no_manager() {
        let start = Start::local(None, None);
        assert!(start.session.is_none());
    }

    #[test]
    fn idle_reconfigure_shrinking_context_window_compacts_immediately() {
        use crate::llm::Progress;
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr());
        let mut cfg = Config {
            default_model: "acme/m1".into(),
            providers: std::collections::BTreeMap::from([(
                "acme".to_owned(),
                Provider {
                    name: Some("Acme".to_owned()),
                    api: crate::llm::Api::ChatCompletions,
                    base_url: base,
                    api_key: Some("sk-test".to_owned()),
                    api_key_env: None,
                    models: vec!["m1".to_owned()],
                    headers: std::collections::BTreeMap::new(),
                    settings: std::collections::BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        let session = Session::from_parts(cfg.clone(), None).unwrap();

        // First turn reports 30,500 active tokens (well under 128K default).
        session
            .send(Prompt {
                text: "initial question".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"initial reply"}}],"usage":{"prompt_tokens":30000,"completion_tokens":500,"total_tokens":30500}}"#,
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                res.unwrap();
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Shrink context_window to 20,000 while idle -> triggers immediate compaction.
        cfg.model_settings_mut("acme", "m1").context_window = NonZeroU64::new(20_000);
        session.reconfigure(cfg.clone()).unwrap();

        let mut compact_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_reader(compact_req.as_reader()).unwrap();
        assert!(
            body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        compact_req
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"idle summary"}}],"usage":{"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020}}"#,
            ))
            .unwrap();

        let mut saw_compacting = false;
        let mut saw_compacted = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(Progress::Compacting) => saw_compacting = true,
                    Event::Progress(Progress::Compacted {
                        post_turn, manual, ..
                    }) => {
                        assert!(!post_turn && !manual);
                        saw_compacted = true;
                    }
                    Event::CompactionFinished { manual, result } => {
                        assert!(!manual);
                        assert!(result.unwrap());
                        break;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_compacting && saw_compacted);

        // Also verify shrinking via default_output_tokens triggers immediate compaction.
        cfg.model_settings_mut("acme", "m1").context_window = NonZeroU64::new(45_000);
        session.reconfigure(cfg.clone()).unwrap();
        session
            .send(Prompt {
                text: "follow up".into(),
                ..Default::default()
            })
            .unwrap();
        let req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(tiny_http::Response::from_string(
            r#"{"choices":[{"message":{"content":"follow up reply"}}],"usage":{"prompt_tokens":22000,"completion_tokens":500,"total_tokens":22500}}"#,
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                res.unwrap();
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        cfg.model_settings_mut("acme", "m1").default_output_tokens = NonZeroU64::new(25_000);
        session.reconfigure(cfg).unwrap();

        let mut compact_req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: serde_json::Value = serde_json::from_reader(compact_req2.as_reader()).unwrap();
        assert!(
            body2["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        compact_req2
            .respond(tiny_http::Response::from_string(
                r#"{"choices":[{"message":{"content":"output-reserved summary"}}],"usage":{"prompt_tokens":900,"completion_tokens":20,"total_tokens":920}}"#,
            ))
            .unwrap();

        let mut saw_compacted2 = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(Progress::Compacted {
                        post_turn, manual, ..
                    }) => {
                        assert!(!post_turn && !manual);
                        saw_compacted2 = true;
                    }
                    Event::CompactionFinished { manual, result } => {
                        assert!(!manual);
                        assert!(result.unwrap());
                        break;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_compacted2);
    }

    #[test]
    fn two_sessions_isolate_model_selection_across_reconfigure() {
        let mut cfg = Config {
            default_model: "acme/m1".into(),
            providers: std::collections::BTreeMap::from([(
                "acme".to_owned(),
                Provider {
                    name: Some("Acme".to_owned()),
                    api: crate::llm::Api::ChatCompletions,
                    base_url: "http://127.0.0.1:1/v1".to_owned(),
                    api_key: Some("sk-test".to_owned()),
                    api_key_env: None,
                    models: vec!["m1".to_owned(), "m2".to_owned()],
                    headers: std::collections::BTreeMap::new(),
                    settings: std::collections::BTreeMap::new(),
                },
            )]),
            ..Config::default()
        };
        let mut session_a = Session::from_parts(cfg.clone(), None).unwrap();
        let session_b = Session::from_parts(cfg.clone(), None).unwrap();
        assert_eq!(session_a.status(), "(Acme) m1");
        assert_eq!(session_b.status(), "(Acme) m1");

        // Switching session A does not affect session B, even if default_model changes.
        session_a.switch_model(cfg.clone(), "acme/m2").unwrap();
        assert_eq!(session_a.status(), "(Acme) m2");
        assert_eq!(session_b.status(), "(Acme) m1");

        cfg.default_model = "acme/m2".into();
        session_b.reconfigure(cfg).unwrap();
        assert_eq!(session_b.status(), "(Acme) m1");
    }

    #[test]
    fn mid_turn_switch_model_routes_next_tool_round_to_new_server() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("switch-note.txt");
        let gate = dir.path().join("gate");
        std::fs::write(&note, "session-mid-turn-42").unwrap();
        let cfg = Config {
            default_model: "a/m1".into(),
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();
        session
            .send(Prompt {
                text: format!("read {}", note.display()),
                ..Default::default()
            })
            .unwrap();

        let req_a = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req_a
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{
                        "message": {
                            "tool_calls": [{
                                "id": "c1",
                                "type": "function",
                                "function": {
                                    "name": "exec",
                                    "arguments": json!({"command": super::tests::gated_exec_command(&gate, "echo ok")}).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Progress(Progress::Started { name, .. })) = session.poll().unwrap()
                && name == "exec"
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Switch model mid-turn while the tool call is running.
        session.switch_model(cfg, "b/m2").unwrap();
        std::fs::write(&gate, "go").unwrap();

        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        assert_eq!(body_b["model"], "m2");
        assert!(!body_b["messages"].to_string().contains("turn_handoff"));
        assert!(body_b["messages"].to_string().contains("tool_calls"));
        req_b
            .respond(tiny_http::Response::from_string(
                json!({"choices": [{"message": {"content": "done on b"}}]}).to_string(),
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(result)) = session.poll().unwrap() {
                assert_eq!(result.unwrap().text, "done on b");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(server_a.try_recv().unwrap().is_none());
    }

    #[test]
    fn esc_switch_model_and_continue_preserves_full_tool_history() {
        use crate::llm::Progress;
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let mut cfg = Config {
            default_model: "a/m1".into(),
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(200_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(200_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        // Turn 1 on A: heavy multiline tool output (under read_max_line_bytes per line).
        let big_output = format!(
            "PRIOR-TURN-PAYLOAD\n{}",
            "alpha alpha alpha alpha alpha alpha\n".repeat(600)
        );
        let prior_file = dir.path().join("prior.txt");
        std::fs::write(&prior_file, &big_output).unwrap();
        session
            .send(Prompt {
                text: "inspect prior".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "call-prior",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": json!({"path": prior_file.display().to_string()}).to_string()
                            }
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 50_000, "completion_tokens": 100, "total_tokens": 50_100}
            })
            .to_string(),
        ))
        .unwrap();
        let req1b = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1b
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "turn 1 done"}}],
                    "usage": {"prompt_tokens": 60_000, "completion_tokens": 100, "total_tokens": 60_100}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "turn 1 done");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Turn 2 on A: read tool finishes, then second tool is interrupted with Esc.
        let turn2_file = dir.path().join("turn2.txt");
        let turn2_payload = format!(
            "INTERRUPTED-TURN-PAYLOAD\n{}",
            "beta beta beta beta beta beta beta\n".repeat(350)
        );
        std::fs::write(&turn2_file, &turn2_payload).unwrap();
        session
            .send(Prompt {
                text: "run turn 2".into(),
                ..Default::default()
            })
            .unwrap();
        let req2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "call-t2-read",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": json!({"path": turn2_file.display().to_string()}).to_string()
                            }
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 80_000, "completion_tokens": 100, "total_tokens": 80_100}
            })
            .to_string(),
        ))
        .unwrap();
        let req2b = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2b
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{
                        "message": {
                            "tool_calls": [{
                                "id": "call-t2-exec",
                                "type": "function",
                                "function": {
                                    "name": "exec",
                                    "arguments": json!({"command": super::tests::gated_exec_command(&gate, "echo late")}).to_string()
                                }
                            }]
                        }
                    }],
                    "usage": {"prompt_tokens": 90_000, "completion_tokens": 100, "total_tokens": 90_100}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Progress(Progress::Started { name, .. })) = session.poll().unwrap()
                && name == "exec"
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // User hits Esc, releases gate, switches to B, and sends "lanjut".
        session.stop();
        std::fs::write(&gate, "go").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(_)) = session.poll().unwrap() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        session.switch_model(cfg, "b/m2").unwrap();
        session
            .send(Prompt {
                text: "lanjut".into(),
                ..Default::default()
            })
            .unwrap();

        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        assert_eq!(body_b["model"], "m2");
        let serialized = body_b["messages"].to_string();
        assert!(serialized.contains("PRIOR-TURN-PAYLOAD"), "lost turn 1");
        assert!(
            serialized.contains("INTERRUPTED-TURN-PAYLOAD"),
            "lost interrupted turn"
        );
        assert!(!serialized.contains("turn_handoff"));
        assert!(serialized.contains("tool_calls"));
        assert!(serialized.contains("tool_call_id"));
        assert!(serialized.contains("call-prior"));
        assert!(
            serialized.len() > 30_000,
            "context collapsed to {} bytes",
            serialized.len()
        );
        req_b
            .respond(tiny_http::Response::from_string(
                json!({"choices": [{"message": {"content": "continued on b"}}]}).to_string(),
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "continued on b");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(server_a.try_recv().unwrap().is_none());
    }

    #[test]
    fn esc_switch_model_sync_compaction_includes_prior_tool_history() {
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("sync-compact.txt");
        std::fs::write(
            &note,
            format!("COMPACT-HISTORY-99 {}", "gamma ".repeat(500)),
        )
        .unwrap();
        let mut cfg = Config {
            default_model: "a/m1".into(),
            model_auto_compact_threshold_percent: Some(75),
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(200_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(100_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        session
            .send(Prompt {
                text: "read sync-compact".into(),
                ..Default::default()
            })
            .unwrap();
        let req_a = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req_a
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{
                        "message": {
                            "tool_calls": [{
                                "id": "call-sc",
                                "type": "function",
                                "function": {
                                    "name": "read",
                                    "arguments": json!({"path": note.display().to_string()}).to_string()
                                }
                            }]
                        }
                    }],
                    "usage": {"prompt_tokens": 120_000, "completion_tokens": 100, "total_tokens": 120_100}
                })
                .to_string(),
            ))
            .unwrap();
        let req_a2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        // Report 80k active tokens (< 75% of 200k, > 75% of 100k).
        req_a2
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "read complete"}}],
                    "usage": {"prompt_tokens": 80_000, "completion_tokens": 100, "total_tokens": 80_100}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "read complete");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        // Stop (Esc) then switch to smaller model B -> SyncClient compacts with A's history.
        session.stop();
        session.switch_model(cfg, "b/m2").unwrap();

        let mut compact_req = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let compact_body: Value = serde_json::from_reader(compact_req.as_reader()).unwrap();
        let compact_text = compact_body["messages"].to_string();
        assert!(compact_text.contains("CONTEXT CHECKPOINT COMPACTION"));
        assert!(
            compact_text.contains("COMPACT-HISTORY-99"),
            "compaction ran on empty history: {compact_text}"
        );
        assert!(!compact_text.contains("turn_handoff"));
        assert!(compact_text.contains("tool_calls"));
        compact_req
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "summary keeping COMPACT-HISTORY-99"}}],
                    "usage": {"prompt_tokens": 2_000, "completion_tokens": 50, "total_tokens": 2_050}
                })
                .to_string(),
            ))
            .unwrap();

        let mut saw_compacted = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(crate::llm::Progress::Compacted { .. }) => saw_compacted = true,
                    Event::CompactionFinished { manual, result } => {
                        assert!(!manual);
                        assert!(result.unwrap());
                        break;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_compacted);

        session
            .send(Prompt {
                text: "lanjut".into(),
                ..Default::default()
            })
            .unwrap();
        let mut next_req = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let next_body: Value = serde_json::from_reader(next_req.as_reader()).unwrap();
        assert!(
            next_body["messages"]
                .to_string()
                .contains("summary keeping COMPACT-HISTORY-99")
        );
        next_req
            .respond(tiny_http::Response::from_string(
                json!({"choices": [{"message": {"content": "ok after sync compact"}}]}).to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "ok after sync compact");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn http_503_after_tools_and_mail_then_switch_model_preserves_all_context() {
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("system.md");
        std::fs::write(&note, "SYSTEM-MD-SENTINEL\nline 2\nline 3\n").unwrap();
        let mut cfg = Config {
            default_model: "a/m1".into(),
            max_retries: 0,
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(200_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(500_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        session
            .send(Prompt {
                text: "inspect system.md".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "call-sys",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": json!({"path": note.display().to_string()}).to_string()
                            }
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 50_000, "completion_tokens": 100, "total_tokens": 50_100}
            })
            .to_string(),
        ))
        .unwrap();
        let req2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(
            tiny_http::Response::from_string(
                r#"{"error":{"message":"Service temporarily unavailable"}}"#,
            )
            .with_status_code(503),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert!(res.is_err());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        session
            .team
            .background_completed(crate::team::ROOT_NAME, "BG-CMD-FINISHED-SENTINEL".into());
        assert!(session.team.pending_mail());
        session.wake_for_mail().unwrap();
        let req3 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req3.respond(
            tiny_http::Response::from_string(
                r#"{"error":{"message":"Service temporarily unavailable"}}"#,
            )
            .with_status_code(503),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert!(res.is_err());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!session.team.pending_mail());

        session.switch_model(cfg, "b/m2").unwrap();
        session
            .send(Prompt {
                text: "lanjutkan".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        let rendered = body_b["messages"].to_string();
        assert!(
            rendered.contains("inspect system.md"),
            "lost prompt: {rendered}"
        );
        assert!(
            rendered.contains("SYSTEM-MD-SENTINEL"),
            "lost tool round: {rendered}"
        );
        assert!(
            rendered.contains("BG-CMD-FINISHED-SENTINEL"),
            "lost drained mail: {rendered}"
        );
        assert!(!rendered.contains("turn_handoff"), "{rendered}");
        assert!(rendered.contains("<team_updates>"), "{rendered}");
        assert!(rendered.contains("tool_calls"), "{rendered}");
        assert!(rendered.contains("call-sys"), "{rendered}");
        req_b
            .respond(tiny_http::Response::from_string(
                json!({"choices": [{"message": {"content": "continued with full context"}}]})
                    .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "continued with full context");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn remote_compaction_on_a_then_switch_to_b_recovers_pre_compaction_context() {
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("remote-note.txt");
        std::fs::write(&note, "REMOTE-CKPT-SENTINEL-77\nsecond line\n").unwrap();
        let mut cfg = Config {
            default_model: "a/m1".into(),
            model_auto_compact_threshold_percent: Some(50),
            max_retries: 0,
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::Responses,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::Responses,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(100_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(200_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        session
            .send(Prompt {
                text: "inspect remote note".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            json!({
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "call_id": "rc-1",
                    "name": "read",
                    "arguments": json!({"path": note.display().to_string()}).to_string()
                }],
                "usage": {"input_tokens": 20_000, "output_tokens": 50, "total_tokens": 20_050}
            })
            .to_string(),
        ))
        .unwrap();
        let req2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(tiny_http::Response::from_string(
            json!({
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "read finished on a"}]
                }],
                "usage": {"input_tokens": 60_000, "output_tokens": 100, "total_tokens": 60_100}
            })
            .to_string(),
        ))
        .unwrap();

        let mut compact_req = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let compact_body: Value = serde_json::from_reader(compact_req.as_reader()).unwrap();
        assert_eq!(
            compact_body["input"].as_array().unwrap().last().unwrap()["type"],
            "compaction_trigger"
        );
        compact_req
            .respond(tiny_http::Response::from_string(
                json!({
                    "status": "completed",
                    "output": [{"type": "compaction", "encrypted_content": "opaque-a-secret"}],
                    "usage": {"input_tokens": 60_000, "output_tokens": 50, "total_tokens": 60_050}
                })
                .to_string(),
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "read finished on a");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        session.switch_model(cfg, "b/m2").unwrap();
        session
            .send(Prompt {
                text: "lanjutkan".into(),
                ..Default::default()
            })
            .unwrap();

        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        let rendered = body_b["input"].to_string();
        assert!(!rendered.contains("opaque-a-secret"), "{rendered}");
        assert!(rendered.contains("REMOTE-CKPT-SENTINEL-77"), "{rendered}");
        assert!(rendered.contains("read finished on a"), "{rendered}");
        assert!(rendered.contains("lanjutkan"), "{rendered}");
        req_b
            .respond(tiny_http::Response::from_string(
                json!({
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": "continued on b with recovered history"}]
                    }]
                })
                .to_string(),
            ))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "continued on b with recovered history");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn remote_compaction_on_a_then_switch_to_b_uses_portable_fallback_across_protocols() {
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("fallback-note.txt");
        std::fs::write(&note, "PORTABLE-FALLBACK-SENTINEL-88\nsecond line\n").unwrap();
        let mut cfg = Config {
            default_model: "a/m1".into(),
            model_auto_compact_threshold_percent: Some(50),
            max_retries: 0,
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::Responses,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(100_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(200_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        session
            .send(Prompt {
                text: "inspect fallback note".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            json!({
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "call_id": "fb-1",
                    "name": "read",
                    "arguments": json!({"path": note.display().to_string()}).to_string()
                }],
                "usage": {"input_tokens": 20_000, "output_tokens": 50, "total_tokens": 20_050}
            })
            .to_string(),
        ))
        .unwrap();
        let req2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(tiny_http::Response::from_string(
            json!({
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "read finished for fallback"}]
                }],
                "usage": {"input_tokens": 60_000, "output_tokens": 100, "total_tokens": 60_100}
            })
            .to_string(),
        ))
        .unwrap();
        let compact_req = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        compact_req
            .respond(tiny_http::Response::from_string(
                json!({
                    "status": "completed",
                    "output": [{"type": "compaction", "encrypted_content": "opaque-fb-secret"}],
                    "usage": {"input_tokens": 60_000, "output_tokens": 50, "total_tokens": 60_050}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "read finished for fallback");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        session.switch_model(cfg, "b/m2").unwrap();
        session
            .send(Prompt {
                text: "lanjutkan".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        let rendered = body_b["messages"].to_string();
        assert!(!rendered.contains("opaque-fb-secret"), "{rendered}");
        assert!(
            rendered.contains("PORTABLE-FALLBACK-SENTINEL-88"),
            "{rendered}"
        );
        assert!(
            rendered.contains("read finished for fallback"),
            "{rendered}"
        );
        assert!(rendered.contains("lanjutkan"), "{rendered}");
        assert!(!rendered.contains("turn_handoff"), "{rendered}");
        req_b
            .respond(tiny_http::Response::from_string(
                json!({"choices": [{"message": {"content": "continued on chat completions"}}]})
                    .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "continued on chat completions");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn switch_from_large_175k_context_to_larger_and_smaller_models_uses_real_tokens() {
        use serde_json::{Value, json};
        use std::num::NonZeroU64;
        use std::time::{Duration, Instant};

        let server_a = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_b = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let server_c = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        let lines: String = (0..1_200)
            .map(|i| format!("line-{i:04} LARGE-175K-SENTINEL {}\n", "x".repeat(60)))
            .collect();
        std::fs::write(&big, &lines).unwrap();
        let mut cfg = Config {
            default_model: "a/m1".into(),
            model_auto_compact_threshold_percent: Some(90),
            max_retries: 0,
            providers: std::collections::BTreeMap::from([
                (
                    "a".to_owned(),
                    Provider {
                        name: Some("A".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_a.server_addr()),
                        api_key: Some("sk-a".to_owned()),
                        api_key_env: None,
                        models: vec!["m1".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "b".to_owned(),
                    Provider {
                        name: Some("B".to_owned()),
                        api: crate::llm::Api::Responses,
                        base_url: format!("http://{}/v1", server_b.server_addr()),
                        api_key: Some("sk-b".to_owned()),
                        api_key_env: None,
                        models: vec!["m2".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
                (
                    "c".to_owned(),
                    Provider {
                        name: Some("C".to_owned()),
                        api: crate::llm::Api::ChatCompletions,
                        base_url: format!("http://{}/v1", server_c.server_addr()),
                        api_key: Some("sk-c".to_owned()),
                        api_key_env: None,
                        models: vec!["m3".to_owned()],
                        headers: std::collections::BTreeMap::new(),
                        settings: std::collections::BTreeMap::new(),
                    },
                ),
            ]),
            ..Config::default()
        };
        cfg.model_settings_mut("a", "m1").context_window = NonZeroU64::new(200_000);
        cfg.model_settings_mut("b", "m2").context_window = NonZeroU64::new(500_000);
        cfg.model_settings_mut("c", "m3").context_window = NonZeroU64::new(100_000);
        let mut session = Session::from_parts(cfg.clone(), None).unwrap();

        session
            .send(Prompt {
                text: "read big.txt".into(),
                ..Default::default()
            })
            .unwrap();
        let req1 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "content": "reading",
                        "tool_calls": [{
                            "id": "big-1",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": json!({"path": big.display().to_string()}).to_string()
                            }
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 50_000, "completion_tokens": 50, "total_tokens": 50_050}
            })
            .to_string(),
        ))
        .unwrap();
        let req2 = server_a
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{"message": {"content": "read done on a"}}],
                "usage": {"prompt_tokens": 175_000, "completion_tokens": 100, "total_tokens": 175_100}
            })
            .to_string(),
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                assert_eq!(res.unwrap().text, "read done on a");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        session.switch_model(cfg.clone(), "b/m2").unwrap();
        session
            .send(Prompt {
                text: "lanjut on larger model".into(),
                ..Default::default()
            })
            .unwrap();
        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        let rendered_b = body_b["input"].to_string();
        assert!(
            !rendered_b.contains("CONTEXT CHECKPOINT COMPACTION"),
            "{rendered_b}"
        );
        assert!(!rendered_b.contains("turn_handoff"), "{rendered_b}");
        assert!(rendered_b.contains("function_call"), "{rendered_b}");
        assert!(rendered_b.contains("LARGE-175K-SENTINEL"), "{rendered_b}");
        req_b
            .respond(tiny_http::Response::from_string(
                json!({
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": "continued on 500k"}]
                    }],
                    "usage": {"input_tokens": 176_000, "output_tokens": 50, "total_tokens": 176_050}
                })
                .to_string(),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let seen_input_b = loop {
            if let Some(Event::Finished(res)) = session.poll().unwrap() {
                let reply = res.unwrap();
                assert_eq!(reply.text, "continued on 500k");
                break reply.usage.input;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(seen_input_b, Some(176_000));

        session.switch_model(cfg, "c/m3").unwrap();
        let mut compact_req = server_c
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let compact_body: Value = serde_json::from_reader(compact_req.as_reader()).unwrap();
        let compact_text = compact_body["messages"].to_string();
        assert!(
            compact_text.contains("CONTEXT CHECKPOINT COMPACTION"),
            "{compact_text}"
        );
        assert!(
            compact_text.contains("LARGE-175K-SENTINEL"),
            "{compact_text}"
        );
        compact_req
            .respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"content": "compact summary for 100k"}}],
                    "usage": {"prompt_tokens": 90_000, "completion_tokens": 80, "total_tokens": 90_080}
                })
                .to_string(),
            ))
            .unwrap();
        let mut saw_compacted = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                match event {
                    Event::Progress(crate::llm::Progress::Compacted { .. }) => saw_compacted = true,
                    Event::CompactionFinished { manual, result } => {
                        assert!(!manual);
                        result.unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_compacted);
    }
}
