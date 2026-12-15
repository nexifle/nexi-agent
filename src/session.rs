use crate::chat::Prompt;
use crate::config::Provider;
use crate::usage::Reply;
use crate::{
    config::Config,
    llm::{Image, Llm, Message},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

pub struct Session {
    prompts: Sender<Prompt>,
    replies: Receiver<Result<Reply>>,
    pub status: String,
    pub effort: Option<String>,
    pub context_window: Option<u64>,
    /// Configuration the session was created from (live-replaced on save).
    pub config: Config,
    /// Path the configuration was loaded from.
    pub path: PathBuf,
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
        Err(_) if requested.is_none() => Ok(None),
        Err(error) => Err(error.context("--model harus menunjuk provider/model yang terdaftar")),
    }
}

impl Session {
    pub fn load() -> Result<Start> {
        let mut args = env::args().skip(1);
        let mut model = None;
        let mut paths = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--model" => {
                    model = Some(args.next().context("--model memerlukan provider/model")?)
                }
                "--image" => paths.push(args.next().context("--image memerlukan path")?),
                "--help" | "-h" => {
                    println!(
                        "nexi [--model provider/model] [--image FILE]...\nKonfigurasi: $XDG_CONFIG_HOME/nexi-agent/config.toml (bawaan ~/.config/nexi-agent/config.toml)"
                    );
                    std::process::exit(0);
                }
                _ => bail!("Argumen tidak dikenal: {arg}"),
            }
        }
        // One resolution for both the path and the content: a legacy file is
        // migrated once here, before anything else touches the disk.
        let (loaded, path) = Config::load_default()?;
        let Some(config) = loaded else {
            ensure!(
                model.is_none() && paths.is_empty(),
                "Buat {} terlebih dahulu",
                path.display()
            );
            return Ok(Start::local(None, Some(path)));
        };
        let Some((provider, id)) = resolve_selection(&config, model.as_deref())? else {
            // Local mode: identical to a first run, plus a one-time hint. The
            // file is never rewritten here.
            return Ok(Start::local(Some(config), Some(path)));
        };
        let client = Llm::new(&provider, &id)?;
        let effort = client.effort.clone();
        let context_window = provider
            .settings
            .get(&id)
            .and_then(|settings| settings.context_window)
            .map(|tokens| tokens.get());
        let mut images = Vec::new();
        for path in paths {
            let bytes = fs::read(&path).with_context(|| path.clone())?;
            images.push(Image::from_bytes(&bytes).context(path)?);
        }
        let mut status = match &model {
            Some(name) => name.clone(),
            None => config.default_model.clone(),
        };
        if !images.is_empty() {
            status.push_str(&format!(" · {} gambar", images.len()));
        }
        let (prompts, requests) = mpsc::channel::<Prompt>();
        let (responses, replies) = mpsc::channel();
        // Keep network I/O and the full multimodal history off the UI thread.
        thread::spawn(move || {
            let mut history = Vec::new();
            for prompt in requests {
                let pasted = prompt
                    .images
                    .iter()
                    .map(|path| {
                        Image::from_bytes(&fs::read(path)?)
                            .with_context(|| format!("Gagal memuat {}", path.display()))
                    })
                    .collect::<Result<Vec<_>>>();
                let pasted = match pasted {
                    Ok(pasted) => pasted,
                    Err(error) => {
                        if responses.send(Err(error)).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let initial = images.len();
                let mut attached = std::mem::take(&mut images);
                attached.extend(pasted);
                history.push(Message::User {
                    text: prompt.text,
                    images: attached,
                });
                let result = client.complete(&history);
                match &result {
                    Ok(reply) => history.push(Message::Assistant(reply.text.clone())),
                    Err(_) => {
                        if let Some(Message::User { images: retry, .. }) = history.pop() {
                            images = retry;
                            images.truncate(initial);
                        }
                    }
                }
                if responses.send(result).is_err() {
                    break;
                }
            }
        });
        Ok(Start {
            session: Some(Self {
                prompts,
                replies,
                status,
                effort,
                context_window,
                config: config.clone(),
                path: path.clone(),
            }),
            config: Some(config),
            path: Some(path),
            pinned: model,
        })
    }

    pub fn send(&self, prompt: Prompt) -> Result<()> {
        self.prompts.send(prompt).context("Koneksi LLM terputus")
    }

    pub fn poll(&self) -> Result<Option<Result<Reply>>> {
        match self.replies.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("Koneksi LLM terputus"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;
    use std::collections::BTreeMap;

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

        // A misspelt `--model` stays a hard error, never a silent local mode.
        let error = resolve_selection(&config, Some("acme/ghost")).expect_err("must fail");
        let text = format!("{error:#}");
        assert!(text.contains("--model"), "{text}");
    }
}
