//! Session management without loading a model, starting a team, or entering the TUI.
use super::{SessionDir, Summary};
use crate::chat::{Chat, clean};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{ffi::OsString, io::Write, path::Path};

const LIST_HELP: &str = "Usage:
  nexi sessions [list] [--json]

List conversations saved for the current working directory, newest first.

Options:
  --json      Print a JSON array of summaries with session IDs and folders.
  -h, --help  Show this help and exit.";

const SESSION_HELP: &str = "Usage:
  nexi session [inspect] TARGET [--json]
  nexi session resume [TARGET] [OPTIONS]
  nexi session fork TARGET [--json]
  nexi session recover TARGET [--json]

Commands:
  inspect  Show the session summary and conversation.
  resume   Open the interactive chat. Omit TARGET to choose a session.
  fork     Copy the conversation and its context into a new session.
  recover  Save complete records in a new session after an interrupted save.

TARGET is last, a unique session ID prefix, or a session folder in this project.
Use 'nexi sessions' to find IDs and folders. Close the session before opening it
here. Fork and recover never edit the original. If the commit metadata cannot be
read, recovery uses only the initial transcript snapshot.

Options:
  --json      Print JSON for inspect, fork, or recover.
  -h, --help  Show this help and exit.";

#[derive(Serialize)]
struct Entry<'a> {
    id: &'a str,
    path: &'a Path,
    #[serde(flatten)]
    summary: &'a Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcript: Option<Vec<Message<'a>>>,
}

#[derive(Serialize)]
struct Message<'a> {
    mark: char,
    text: &'a str,
}

impl<'a> Entry<'a> {
    fn new(summary: &'a Summary) -> Self {
        Self {
            id: summary.id(),
            path: &summary.path,
            summary,
            transcript: None,
        }
    }
}

fn single_line(value: &str) -> String {
    clean(value).replace('\n', " ")
}

pub(crate) fn run(command: &str, args: Vec<OsString>) -> Result<()> {
    let list = command == "sessions";
    let mut json = false;
    let mut positional = Vec::new();
    let mut out = std::io::stdout().lock();
    for arg in &args {
        match arg.to_str().context("Expected a UTF-8 session argument")? {
            "-h" | "--help" => {
                writeln!(out, "{}", if list { LIST_HELP } else { SESSION_HELP })?;
                return Ok(());
            }
            "--json" => json = true,
            flag if flag.starts_with('-') => bail!("Unknown option for {command}: {flag}"),
            other => positional.push(other),
        }
    }
    if list {
        ensure!(
            matches!(positional.as_slice(), [] | ["list"]),
            "{LIST_HELP}"
        );
        let sessions = SessionDir::open()?.list()?;
        if json {
            serde_json::to_writer(
                &mut out,
                &sessions.iter().map(Entry::new).collect::<Vec<_>>(),
            )?;
            writeln!(out)?;
        } else if sessions.is_empty() {
            writeln!(out, "No saved sessions in this working directory.")?;
        } else {
            for session in sessions {
                let updated = chrono::DateTime::from_timestamp_millis(session.updated)
                    .map(|time| {
                        time.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| "Unknown date".into());
                writeln!(
                    out,
                    "{}  {}  {}",
                    session.id(),
                    updated,
                    single_line(&session.title)
                )?;
            }
        }
        return Ok(());
    }
    if positional.is_empty() && !json {
        writeln!(out, "{SESSION_HELP}")?;
        return Ok(());
    }
    if let [selector] = positional.as_slice()
        && !matches!(*selector, "inspect" | "fork" | "resume" | "recover")
    {
        positional.insert(0, "inspect");
    }
    let [operation @ ("inspect" | "fork" | "recover"), selector] = positional.as_slice() else {
        bail!("{SESSION_HELP}");
    };
    ensure!(
        !selector.is_empty(),
        "Expected a session ID, last, or a folder"
    );
    let recover = *operation == "recover";
    let source = SessionDir::open()?.select_locked(selector, recover)?;
    let (dir, chat) = if *operation == "inspect" {
        let chat = Chat::snapshot(source.clone(), false)?;
        (source, Some(chat))
    } else {
        let copy = source.copy_snapshot(recover)?;
        (copy, None)
    };
    let mut summary = dir.saved_summary().context("Missing session summary")?;
    if let Some(chat) = &chat {
        summary.messages = chat.messages.len();
    }
    let mut entry = Entry::new(&summary);
    if json {
        entry.transcript = chat.as_ref().map(|chat| {
            chat.messages
                .iter()
                .map(|(mark, text)| Message { mark: *mark, text })
                .collect()
        });
        serde_json::to_writer(&mut out, &entry)?;
        writeln!(out)?;
    } else {
        let label = match *operation {
            "fork" => "Forked session",
            "recover" => "Recovered session",
            _ => "Session",
        };
        writeln!(out, "{label}: {}", entry.id)?;
        writeln!(
            out,
            "Folder: {}",
            single_line(&entry.path.to_string_lossy())
        )?;
        writeln!(out, "Title: {}", single_line(&summary.title))?;
        if let Some(chat) = chat {
            writeln!(out, "Messages: {}\n", summary.messages)?;
            for (mark, text) in chat.messages {
                writeln!(out, "{mark} {text}")?;
            }
        } else {
            writeln!(out, "Resume with: nexi resume {}", entry.id)?;
        }
    }
    Ok(())
}
