use crate::session::SessionOptions;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Launch {
    pub options: SessionOptions,
    pub prompt: Option<String>,
    pub picker: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Session(Launch),
    Help,
    ResumeHelp,
    Version,
    Mcp(Vec<OsString>),
    Ask(Vec<OsString>),
    Sessions(String, Vec<OsString>),
    Models(Vec<String>),
    Config(Vec<String>),
}

pub const RESUME_HELP: &str = "Usage:
  nexi resume [last|ID|FOLDER] [OPTIONS]
  nexi session resume [last|ID|FOLDER] [OPTIONS]

Use last for the latest session, a unique ID prefix, or a session folder.
Without a target, nexi resume continues the latest session in this directory.
Use nexi session resume or nexi -r to open the picker.

Options:
  --model ID        Override the session model.
  --effort LEVEL    Override the model's thinking effort.
  --image FILE      Attach an image to the next prompt. Repeatable.
  -h, --help        Show this help.";

pub const HELP: &str = "Usage:
  nexi [OPTIONS] [PROMPT]
  nexi COMMAND [ARGS]

Start an interactive chat. Quote the initial prompt to send it as one message.
Use -- before a prompt that starts with a dash or matches a command.

Commands:
  ask          Run a prompt without opening the interactive chat.
  resume       Continue the latest session or specify an ID or folder.
  sessions     Browse saved sessions.
  session      Manage an individual session.
  models       List registered models and supported thinking efforts.
  config       Read or change preferences.
  mcp          Manage tool servers.

Options:
  -c, --continue   Continue the latest session in this directory.
  -r [TARGET]      Choose a session or specify last, an ID, or a folder.
  --resume [ID]    Resume the latest session or the specified target.
  --model ID       Use provider/model or a unique registered model ID.
  --effort LEVEL   Set thinking effort for this launch only.
  --image FILE     Attach an image to the first prompt. Repeatable.
  -v, --version    Print the version and exit.
  -h, --help       Show this help or use nexi COMMAND --help.

Configuration:
  Agent   $XDG_CONFIG_HOME/nexi-agent/config.toml
  MCP     $XDG_CONFIG_HOME/nexi-agent/mcp.toml
  If XDG_CONFIG_HOME is unset, it defaults to ~/.config.

Safety:
  Models can read any file you can access, change workspace files, and run
  unrestricted shell commands automatically.";

fn text(arg: OsString) -> Result<String> {
    arg.into_string()
        .map_err(|_| anyhow::anyhow!("Expected a UTF-8 argument"))
}

pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Invocation> {
    let mut args = args.peekable();
    let mut launch = Launch::default();
    let first = args.peek().and_then(|s| s.to_str());
    let resume_command = first == Some("resume");
    let mut session_resume = false;
    match first {
        // Only the leading command delegates. Preserve raw argument tails.
        Some("mcp") => return Ok(Invocation::Mcp(args.skip(1).collect())),
        Some("ask") => return Ok(Invocation::Ask(args.skip(1).collect())),
        Some("config") => {
            return Ok(Invocation::Config(
                args.skip(1).map(text).collect::<Result<_>>()?,
            ));
        }
        Some("models") => {
            return Ok(Invocation::Models(
                args.skip(1).map(text).collect::<Result<_>>()?,
            ));
        }
        Some("session" | "sessions") => {
            let command = text(args.next().unwrap())?;
            if command != "session" || args.peek().is_none_or(|a| a != "resume") {
                return Ok(Invocation::Sessions(command, args.collect()));
            }
            session_resume = true;
        }
        _ => {}
    }
    let mut literal = false;
    while let Some(arg) = args.next() {
        let arg = text(arg)?;
        let options = &mut launch.options;
        if literal {
            launch.prompt = Some(arg);
        } else {
            match arg.as_str() {
                "--" => {
                    literal = true;
                    continue;
                }
                "-h" | "--help" => {
                    return Ok(if resume_command || session_resume {
                        Invocation::ResumeHelp
                    } else {
                        Invocation::Help
                    });
                }
                "-v" | "--version" => return Ok(Invocation::Version),
                "-c" | "--continue" => {
                    launch.picker = false;
                    options.resume = Some(String::new());
                }
                "resume" | "-r" | "--resume" => {
                    let target = args
                        .next_if(|arg| !arg.as_encoded_bytes().starts_with(b"-"))
                        .map(text)
                        .transpose()?;
                    launch.picker = target.is_none() && (arg == "-r" || session_resume);
                    options.resume = (!launch.picker).then(|| target.unwrap_or_default());
                }
                _ if arg.starts_with("--resume=") => {
                    launch.picker = false;
                    options.resume = Some(arg[9..].to_owned());
                }
                "--model" => {
                    options.model = Some(text(
                        args.next()
                            .context("--model requires a provider/model argument")?,
                    )?)
                }
                "--effort" => {
                    let value = text(args.next().context("--effort requires a level")?)?;
                    options.effort = Some(crate::config::Config::parse_effort(&value)?);
                }
                "--image" => options
                    .image_paths
                    .push(text(args.next().context("--image requires a file path")?)?),
                "mcp" => bail!("The mcp command must come first"),
                _ if arg.starts_with('-')
                    || arg.starts_with("resume=")
                    || arg.starts_with("mcp=") =>
                {
                    bail!("Unknown argument: {arg}")
                }
                _ => launch.prompt = Some(arg),
            }
        }
        if launch.prompt.is_some() && args.peek().is_some() {
            bail!("Expected a single quoted prompt after the options");
        }
    }
    Ok(Invocation::Session(launch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Invocation> {
        parse(args.iter().map(OsString::from))
    }

    fn session(args: &[&str]) -> SessionOptions {
        let Invocation::Session(options) = parse_args(args).unwrap() else {
            panic!("Expected a session")
        };
        options.options
    }

    #[test]
    fn launch_distinguishes_the_picker_from_the_latest_session() {
        for args in [&["-r"][..], &["session", "resume"]] {
            assert_eq!(
                parse_args(args).unwrap(),
                Invocation::Session(Launch {
                    picker: true,
                    ..Launch::default()
                })
            );
        }
        for flag in ["resume", "-c", "--continue", "--resume"] {
            assert_eq!(session(&[flag]).resume.as_deref(), Some(""));
        }
        for target in ["last", "abc", "/tmp/project/session"] {
            assert_eq!(session(&["-r", target]).resume.as_deref(), Some(target));
            assert_eq!(
                session(&["session", "resume", target]).resume.as_deref(),
                Some(target)
            );
        }
    }

    #[test]
    fn prompts_do_not_invoke_commands_or_simulate_keystrokes() {
        for prompt in [
            "!echo hello",
            "/exit",
            "ask",
            "--help",
            "line one\nline two",
        ] {
            let Invocation::Session(launch) =
                parse_args(&["--model", "p/m", "--effort", "high", "--", prompt]).unwrap()
            else {
                panic!()
            };
            assert_eq!(launch.options.effort, Some(crate::config::Effort::High));
            let mut chat = crate::chat::Chat::default();
            chat.status = Some("p/m".into());
            chat.submit_prompt(launch.prompt.unwrap());
            assert_eq!(chat.submission.unwrap().text, prompt);
            assert!(chat.session_action.is_none());
        }
        assert!(parse_args(&["--effort", "unknown"]).is_err());
    }
    #[test]
    fn resume_is_optional_and_only_the_long_flag_accepts_inline_ids() {
        for (args, id) in [
            (&["resume", "abc"][..], "abc"),
            (&["--resume", "--image", "a"], ""),
            (&["--resume=-a=b"], "-a=b"),
            (&["--resume=abc", "resume"], ""),
        ] {
            assert_eq!(session(args).resume.as_deref(), Some(id));
        }
        for arg in ["resume=id", "--model=a", "--image=b", "-h=", "mcp=list"] {
            assert_eq!(
                parse_args(&[arg]).unwrap_err().to_string(),
                format!("Unknown argument: {arg}")
            );
        }
    }

    #[test]
    fn required_values_consume_flags_and_images_keep_their_order() {
        let options = session(&[
            "--image", "-h", "--model", "a", "--model", "b", "--image", "mcp",
        ]);
        assert_eq!(options.model.as_deref(), Some("b"));
        assert_eq!(options.image_paths, ["-h", "mcp"]);
        for (arg, error) in [
            ("--image", "--image requires a file path"),
            ("--model", "--model requires a provider/model argument"),
        ] {
            assert_eq!(parse_args(&[arg]).unwrap_err().to_string(), error);
        }
    }

    #[test]
    fn help_stops_at_the_first_help_flag() {
        for flag in ["--help", "-h"] {
            assert_eq!(
                parse_args(&["resume", flag, "unknown"]).unwrap(),
                Invocation::ResumeHelp
            );
            assert!(parse_args(&["unknown", flag]).is_err());
        }
    }

    #[test]
    fn only_leading_mcp_receives_the_raw_argument_tail() {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;
        #[cfg(unix)]
        let raw = OsString::from_vec(vec![0xff]);
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt;
        #[cfg(windows)]
        let raw = OsString::from_wide(&[0xd800]);
        let args = [OsString::from("mcp"), raw.clone()];
        assert_eq!(parse(args.into_iter()).unwrap(), Invocation::Mcp(vec![raw]));
        assert!(parse_args(&["--resume=id", "mcp"]).is_err());
    }
}
