use crate::chat::Prompt;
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

impl Session {
    pub fn load() -> Result<Option<Self>> {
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
                        "nexi [--model provider/model] [--image FILE]...\nKonfigurasi: ~/.local/nexi-agent/config.toml"
                    );
                    std::process::exit(0);
                }
                _ => bail!("Argumen tidak dikenal: {arg}"),
            }
        }
        let path = Config::path()?;
        let Some(config) = Config::load(&path).with_context(|| path.display().to_string())? else {
            ensure!(
                model.is_none() && paths.is_empty(),
                "Buat {} terlebih dahulu",
                path.display()
            );
            return Ok(None);
        };
        let (provider, id) = config.select(model.as_deref())?;
        let client = Llm::new(provider, id)?;
        let effort = client.effort.clone();
        let context_window = provider
            .settings
            .get(id)
            .and_then(|s| s.context_window)
            .map(|n| n.get());
        let mut images = Vec::new();
        for path in paths {
            let bytes = fs::read(&path).with_context(|| path.clone())?;
            images.push(Image::from_bytes(&bytes).context(path)?);
        }
        let mut status = model.unwrap_or_else(|| config.default_model.clone());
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
        Ok(Some(Self {
            prompts,
            replies,
            status,
            effort,
            context_window,
            config,
            path,
        }))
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
