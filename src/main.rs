mod chat;
mod config;
mod llm;
mod session;
mod usage;
mod view;

use chat::Chat;
use rustix::termios::{self, OptionalActions, SpecialCodeIndex, Termios};
use std::io::{self, IsTerminal, Write, stdin, stdout};

struct Terminal(Termios);

impl Terminal {
    fn enter() -> io::Result<Self> {
        if !stdin().is_terminal() || !stdout().is_terminal() {
            return Err(io::Error::other("Jalankan nexi di terminal interaktif."));
        }
        let original = termios::tcgetattr(stdin())?;
        let mut raw = original.clone();
        raw.make_raw();
        // Wake periodically to detect resizes even without keyboard input.
        raw.special_codes[SpecialCodeIndex::VMIN] = 0;
        raw.special_codes[SpecialCodeIndex::VTIME] = 2;
        termios::tcsetattr(stdin(), OptionalActions::Now, &raw)?;
        let terminal = Self(original);
        // Request distinct modified Enter keys via xterm modifyOtherKeys and Kitty.
        stdout().write_all(b"\x1b[?1049h\x1b[>4;1m\x1b[>1u\x1b[?1006h\x1b[?1002h")?;
        stdout().flush()?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(stdin(), OptionalActions::Now, &self.0);
        let _ =
            stdout().write_all(b"\x1b[0m\x1b[?1002l\x1b[?1006l\x1b[?25h\x1b[<u\x1b[>4m\x1b[?1049l");
        let _ = stdout().flush();
    }
}

fn main() -> anyhow::Result<()> {
    let session = session::Session::load()?;
    let _terminal = Terminal::enter()?;
    let mut chat = Chat::default();
    chat.status = session.as_ref().map(|s| s.status.clone());
    chat.workdir = std::env::current_dir()?.display().to_string();
    if let Some(session) = &session {
        chat.effort = session.effort.clone();
        chat.context_window = session.context_window;
    }
    let mut renderer = view::Renderer::default();
    let mut previous_size = None;
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(session) = &session
            && chat.waiting
            && let Some(reply) = session.poll()?
        {
            chat.finish(reply);
            previous_size = None;
        }
        let size = termios::tcgetwinsize(stdout())?;
        let dimensions = (size.ws_col as usize, size.ws_row as usize);
        if previous_size != Some(dimensions) {
            let frame = renderer.render(&mut chat, dimensions);
            stdout().write_all(frame.as_bytes())?;
            stdout().flush()?;
            previous_size = Some(dimensions);
        }
        let count = rustix::io::read(stdin(), &mut buffer[..])?;
        if count == 0 {
            chat.expire_escape();
        } else {
            if !chat.input(&buffer[..count]) {
                return Ok(());
            }
            if let (Some(session), Some(prompt)) = (&session, chat.submission.take()) {
                session.send(prompt)?;
            }
            previous_size = None;
        }
    }
}
