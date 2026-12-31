//! A single noninteractive exchange with the same worker and journals as the TUI.
use crate::{
    SignalWatcher,
    chat::Chat,
    config::Config,
    llm::Progress,
    session::{AskRuntime, Event, Session, SessionOptions},
    storage::SessionDir,
    team::Status,
    usage::SessionUsage,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{self, IsTerminal, Read, Write},
    process::ExitCode,
    time::Duration,
};

const HELP: &str = "Usage: nexi ask [OPTIONS] [PROMPT...]

Run one prompt without opening the terminal interface. If the prompt is omitted,
read it from standard input. Use -- to pass text beginning with a dash.

Options:
  --model MODEL      Select a configured model for this run
  --effort LEVEL     Choose off, minimal, low, medium, high, xhigh, or max
  --image FILE       Attach an image (repeat for multiple files)
  --system TEXT      Replace the base system prompt
  --json             Print one JSON result instead of Markdown
  --stream-events    Print live JSON events, one per line, then a result
  --quiet            Suppress stdout; errors still go to stderr
  --timeout SECONDS  Limit each shell command, including background commands
  --no-save          Use disposable storage (cannot be used with --resume)
  --resume TARGET    Continue last, a session ID, or a session folder
  -h, --help         Show this help

The last of --json, --stream-events and --quiet selects the output format.

Local tools can edit files and run commands. MCP servers are disabled because
there is no interactive approval step. --no-save does not undo workspace edits.";

#[derive(Default, PartialEq, Eq)]
enum Output {
    #[default]
    Markdown,
    Json,
    Events,
    Quiet,
}

#[derive(Default)]
struct Options {
    session: SessionOptions,
    runtime: AskRuntime,
    prompt: String,
    no_save: bool,
    output: Output,
    help: bool,
}

impl Options {
    fn parse(&mut self, args: &[OsString]) -> Result<()> {
        let mut words = Vec::new();
        let mut args = args
            .iter()
            .map(|arg| arg.to_str().context("Arguments must be valid UTF-8"));
        while let Some(arg) = args.next() {
            let arg = arg?;
            if arg == "--" {
                words.extend(args.collect::<Result<Vec<_>>>()?);
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                words.push(arg);
                continue;
            }
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let mut value = || -> Result<&str> {
                let val = match inline {
                    Some(value) => value,
                    None => args
                        .next()
                        .transpose()?
                        .filter(|v| !v.starts_with("--"))
                        .with_context(|| format!("{flag} requires a value"))?,
                };
                ensure!(!val.trim().is_empty(), "{flag} requires a nonempty value");
                Ok(val)
            };
            match flag {
                "--model" => self.session.model = Some(value()?.to_owned()),
                "--effort" => self.session.effort = Some(Config::parse_effort(value()?)?),
                "--image" => self.session.image_paths.push(value()?.to_owned()),
                "--system" => self.runtime.system = Some(value()?.to_owned()),
                "--resume" => self.session.resume = Some(value()?.to_owned()),
                "--timeout" => {
                    self.runtime.timeout_ms = Some(
                        value()?
                            .parse::<u64>()
                            .ok()
                            .filter(|s| *s > 0)
                            .and_then(|s| s.checked_mul(1000))
                            .context("--timeout requires a positive whole number of seconds")?,
                    )
                }
                _ => match arg {
                    "--quiet" => self.output = Output::Quiet,
                    "--json" => self.output = Output::Json,
                    "--stream-events" => self.output = Output::Events,
                    "--no-save" => self.no_save = true,
                    "--help" | "-h" => {
                        self.help = true;
                        return Ok(());
                    }
                    _ => bail!("Unknown ask option: {arg}. See nexi ask --help"),
                },
            }
        }
        ensure!(
            !self.no_save || self.session.resume.is_none(),
            "--no-save cannot be combined with --resume"
        );
        self.prompt = words.join(" ");
        if words.is_empty() && !io::stdin().is_terminal() {
            io::stdin()
                .read_to_string(&mut self.prompt)
                .context("Could not read prompt from stdin")?;
        }
        ensure!(
            !self.prompt.trim().is_empty(),
            "Provide a prompt or pipe text to nexi ask"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Report {
    output: String,
    draft: String,
    final_output: Option<String>,
    usage: SessionUsage,
    subagents: Vec<Value>,
    session_id: Option<String>,
    stream: bool,
}

fn write_line(line: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()?;
    Ok(())
}

impl Report {
    // Deltas are provisional: some providers send a complete replacement on
    // the last event, others return only a buffered reply. Commit text once.
    fn append(&mut self, text: &str) {
        self.draft.clear();
        if !text.is_empty() {
            if !self.output.is_empty() {
                self.output.push_str("\n\n");
            }
            self.output.push_str(text);
        }
    }

    fn progress(&mut self, progress: &Progress) -> Result<()> {
        match progress {
            Progress::Commentary(text) => self.append(text),
            Progress::Retrying(_) | Progress::Compacting => self.draft.clear(),
            Progress::AnswerReady { text, .. } => self.final_output = Some(text.clone()),
            _ => {}
        }
        if self.stream {
            let event = match progress {
                Progress::Started { name, target, .. } => {
                    json!({"type":"tool_start", "name":name,"target":target})
                }
                Progress::Finished {
                    error,
                    name,
                    target,
                } => json!({"type":"tool_end", "name":name, "target":target, "error":error}),
                Progress::Retrying(message) => json!({"type":"retry","message":message}),
                Progress::Commentary(text) => json!({"type":"commentary","text":text}),
                Progress::Compacting => json!({"type":"compacting"}),
                Progress::Received(message) | Progress::Completed(message) => {
                    json!({"type":"team","message":message})
                }
                _ => return Ok(()),
            };
            write_line(&event.to_string())?;
        }
        Ok(())
    }

    fn finish(&mut self, options: &Options, error: Option<&str>) -> Result<()> {
        if options.output == Output::Quiet {
            return Ok(());
        }
        if let Some(text) = self.final_output.take() {
            self.append(&text);
            self.final_output = Some(text);
        } else if error.is_some() {
            let draft = std::mem::take(&mut self.draft);
            self.append(&draft);
        }
        if options.output == Output::Markdown {
            if !self.output.is_empty() {
                write_line(&self.output)?;
            }
            return Ok(());
        }
        let mut result = json!({
            "output": self.output,
            "final_output": self.final_output.as_deref().unwrap_or_default(),
            "partial": error.is_some() && self.final_output.is_none() && !self.output.is_empty(),
            "usage": {"input_tokens":self.usage.input,"output_tokens":self.usage.output,
                "total_tokens":self.usage.total(),"cached_tokens":self.usage.cached,
                "input_estimated":self.usage.input_estimated,"output_estimated":self.usage.output_estimated},
        });
        if let Some(id) = &self.session_id {
            result["session_id"] = json!(id);
        }
        if !self.subagents.is_empty() {
            result["subagents"] = json!(self.subagents);
        }
        if options.output == Output::Events {
            result["type"] = json!("result");
        }
        if let Some(error) = error {
            result["error"] = json!(error);
        }
        write_line(&result.to_string())
    }
}

fn drive(
    session: &Session,
    chat: &mut Chat,
    report: &mut Report,
    signals: &SignalWatcher,
) -> Result<()> {
    let team = &session.team;
    loop {
        if signals.signal().is_some() {
            bail!("Interrupted");
        }
        let running = team.background().has_running();
        for (owner, message) in team.background().drain_completions() {
            team.background_completed(&owner, message);
        }
        if !chat.waiting {
            let active = running
                || team
                    .snapshot(usize::MAX)
                    .iter()
                    .skip(1)
                    .any(|a| matches!(a.status, Status::Running | Status::Waiting));
            if team.pending_mail() {
                if let Some(text) = report.final_output.take() {
                    report.append(&text);
                }
                session.wake_for_mail()?;
                chat.waiting = true;
            } else if !active {
                return Ok(());
            }
        }
        let Some(event) = session.poll()? else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        match event {
            Event::Progress(progress) => {
                report.progress(&progress)?;
                chat.progress(progress);
            }
            Event::Delta(text, usage, estimate) => {
                chat.update_usage(usage, estimate);
                if !text.is_empty() {
                    if report.stream {
                        write_line(&json!({"type":"delta","text":text}).to_string())?;
                    }
                    report.draft.push_str(&text);
                    chat.append_delta(&text);
                }
            }
            Event::RequestUsage(kind, usage, estimate) => {
                report
                    .usage
                    .add(SessionUsage::from_request(usage, estimate));
                chat.commit_request_usage(kind, usage, estimate);
            }
            Event::Finished(Ok(reply)) => {
                report
                    .usage
                    .add(SessionUsage::from_request(reply.usage, reply.estimate));
                report.final_output = Some(reply.text.clone());
                chat.finish(Ok(reply));
            }
            Event::Finished(Err(error)) => {
                chat.finish(Err(anyhow::anyhow!("{error:#}")));
                return Err(error);
            }
            Event::CompactionFinished { manual, result } => chat.finish_compaction(manual, result),
        }
    }
}

fn execute(options: &mut Options, report: &mut Report, signals: &SignalWatcher) -> Result<()> {
    // The runtime journals context, command output and team state while the
    // request runs. Isolate all of them, not just the final transcript save.
    let scratch = options.no_save.then(tempfile::tempdir).transpose()?;
    let mut directory = if let Some(temp) = &scratch {
        SessionDir::pending(temp.path(), chrono::Local::now().date_naive())
    } else {
        SessionDir::open()?
    };
    let start = Session::load_for(
        &mut directory,
        std::mem::take(&mut options.session),
        Some(std::mem::take(&mut options.runtime)),
    )?;
    let session = start
        .session
        .context("No model configured. Configure a provider and default model, or use --model")?;
    if !options.no_save {
        report.session_id = directory
            .path()
            .file_name()
            .map(|s| s.to_string_lossy().into_owned());
    }
    let mut chat = Chat::default();
    chat.restore_chat(directory)?;
    chat.model_override = start.pinned;
    chat.config = session.config();
    chat.root = std::env::current_dir()?;
    crate::sync_session_state(&mut chat, Some(&session))?;
    chat.submit_prompt(std::mem::take(&mut options.prompt));
    chat.save_chat()?;
    report.stream = options.output == Output::Events;
    if report.stream {
        write_line(
            &json!({"type":"start","session_id":report.session_id,"model":chat.model_override})
                .to_string(),
        )?;
    }
    let before = session.team.snapshot(0);
    session.send(chat.submission.take().context("No prompt to send")?)?;
    let outcome = drive(&session, &mut chat, report, signals);
    report.subagents = session
        .team
        .snapshot(0)
        .into_iter()
        .enumerate()
        .skip(1)
        .filter(|(index, agent)| before.get(*index) != Some(agent))
        .map(|(_, a)| {
            json!({
                "name":a.name,"path":a.path,"model":a.model,"effort":a.effort,"status":a.status
            })
        })
        .collect();
    chat.save_chat()?;
    session.team.save(false)?;
    outcome
}

pub(crate) fn run(args: &[OsString]) -> Result<ExitCode> {
    let mut options = Options::default();
    let mut report = Report::default();
    let parsed = options.parse(args);
    if options.help {
        write_line(HELP)?;
        return Ok(ExitCode::SUCCESS);
    }
    let signals = SignalWatcher::install()?;
    let outcome = parsed.and_then(|()| execute(&mut options, &mut report, &signals));
    let error = outcome.err().map(|err| format!("{err:#}"));
    report.finish(&options, error.as_deref())?;
    if let Some(error) = error {
        eprintln!("Error: {error}");
        return Ok(signals
            .signal()
            .map_or(ExitCode::FAILURE, crate::signal_exit_code));
    }
    Ok(ExitCode::SUCCESS)
}
