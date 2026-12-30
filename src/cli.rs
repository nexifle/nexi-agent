use crate::session::SessionOptions;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fmt::Write;

#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Session(SessionOptions),
    Help,
    Mcp(Vec<OsString>),
}

#[derive(Clone, Copy)]
enum Action {
    Resume,
    Model,
    Image,
    Help,
    Mcp,
}

struct Entry {
    name: &'static str,
    short: Option<&'static str>,
    argument: &'static str,
    description: &'static str,
    action: Action,
}

const ROOT: &[Entry] = &[
    Entry {
        name: "resume",
        short: None,
        argument: "[ID]",
        description: "Resume the latest session here or by unique ID prefix.",
        action: Action::Resume,
    },
    Entry {
        name: "mcp",
        short: None,
        argument: "<command>",
        description: "Manage tool servers. See 'nexi mcp --help'.",
        action: Action::Mcp,
    },
    Entry {
        name: "--resume",
        short: None,
        argument: "[ID]",
        description: "Same as 'nexi resume [ID]'.",
        action: Action::Resume,
    },
    Entry {
        name: "--model",
        short: None,
        argument: "provider/model",
        description: "Use a registered model for this session.",
        action: Action::Model,
    },
    Entry {
        name: "--image",
        short: None,
        argument: "FILE",
        description: "Attach an image to the first prompt. Repeatable.",
        action: Action::Image,
    },
    Entry {
        name: "--help",
        short: Some("-h"),
        argument: "",
        description: "Show this help and exit.",
        action: Action::Help,
    },
];

impl Entry {
    fn is_option(&self) -> bool {
        self.name.starts_with('-')
    }

    fn label(&self) -> String {
        let mut label = String::new();
        if let Some(short) = self.short {
            write!(label, "{short}, ").unwrap();
        }
        label.push_str(self.name);
        if !self.argument.is_empty() {
            write!(label, " {}", self.argument).unwrap();
        }
        label
    }
}

pub fn help() -> String {
    let mut text = String::from("Usage:\n  nexi [OPTIONS]\n");
    for entry in ROOT.iter().filter(|entry| !entry.is_option()) {
        writeln!(text, "  nexi {}", entry.label()).unwrap();
    }
    for (heading, options) in [("Commands", false), ("Options", true)] {
        writeln!(text, "\n{heading}:").unwrap();
        for entry in ROOT.iter().filter(|entry| entry.is_option() == options) {
            writeln!(text, "  {:24}{}", entry.label(), entry.description).unwrap();
        }
    }
    text.push_str(
        "
Configuration:
  Agent   $XDG_CONFIG_HOME/nexi-agent/config.toml
  MCP     $XDG_CONFIG_HOME/nexi-agent/mcp.toml
  If XDG_CONFIG_HOME is unset, it defaults to ~/.config.

Safety:
  Models can read any file you can access, change workspace files, and run
  unrestricted shell commands automatically.",
    );
    text
}

fn text(arg: OsString) -> Result<String> {
    arg.into_string()
        .map_err(|_| anyhow::anyhow!("Expected a UTF-8 argument"))
}

pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Invocation> {
    let mut args = args.enumerate().peekable();
    let mut options = SessionOptions::default();
    while let Some((index, arg)) = args.next() {
        let arg = text(arg)?;
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
        let Some(entry) = ROOT
            .iter()
            .find(|entry| entry.name == name || entry.short == Some(name))
        else {
            bail!("Unknown argument: {arg}");
        };
        match (entry.action, inline) {
            // Only a literal first token delegates. Never decode the MCP argument tail.
            (Action::Mcp, None) if index == 0 => {
                return Ok(Invocation::Mcp(args.map(|(_, arg)| arg).collect()));
            }
            (Action::Resume, Some(id)) if entry.is_option() => options.resume = Some(id.to_owned()),
            (Action::Resume, None) => {
                let id = args.next_if(|(_, arg)| !arg.as_encoded_bytes().starts_with(b"-"));
                options.resume = Some(
                    id.map(|(_, arg)| text(arg))
                        .transpose()?
                        .unwrap_or_default(),
                );
            }
            (Action::Model, None) => {
                let (_, model) = args
                    .next()
                    .context("--model requires a provider/model argument")?;
                options.model = Some(text(model)?);
            }
            (Action::Image, None) => {
                let (_, path) = args.next().context("--image requires a file path")?;
                options.image_paths.push(text(path)?);
            }
            (Action::Help, None) => return Ok(Invocation::Help),
            _ => bail!("Unknown argument: {arg}"),
        }
    }
    Ok(Invocation::Session(options))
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
        options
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
                Invocation::Help
            );
            assert!(parse_args(&["unknown", flag]).is_err());
        }
    }

    #[test]
    fn only_leading_mcp_receives_the_raw_argument_tail() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![0xff]);
        let args = [OsString::from("mcp"), raw.clone()];
        assert_eq!(parse(args.into_iter()).unwrap(), Invocation::Mcp(vec![raw]));
        assert!(parse_args(&["--resume=id", "mcp"]).is_err());
    }
}
