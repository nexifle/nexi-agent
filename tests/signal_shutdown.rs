//! Real-PTY integration tests verifying graceful terminal restoration on
//! SIGTERM, SIGINT, SIGHUP, and normal raw-mode Ctrl+C exit.

#![cfg(unix)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, fcntl_setfl, open};
use rustix::process::{Pid, Signal, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{self, Termios, Winsize};
use tempfile::TempDir;

struct PtyChild {
    _home: TempDir,
    master: File,
    slave_keepalive: File,
    original: Termios,
    child: Child,
    output: Vec<u8>,
}

impl PtyChild {
    fn spawn() -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let master_fd = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
        grantpt(&master_fd).expect("grantpt");
        unlockpt(&master_fd).expect("unlockpt");
        let slave_path = ptsname(&master_fd, Vec::new()).expect("ptsname");
        let slave_fd =
            open(&slave_path, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).expect("open");

        let size = Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        termios::tcsetwinsize(&slave_fd, size).expect("tcsetwinsize");
        let original = termios::tcgetattr(&slave_fd).expect("tcgetattr");
        fcntl_setfl(&master_fd, OFlags::NONBLOCK).expect("nonblock master");

        let slave_file = File::from(slave_fd);
        let slave_keepalive = slave_file.try_clone().expect("clone slave");
        let slave_stdout = slave_file.try_clone().expect("clone slave stdout");
        let slave_stderr = slave_file.try_clone().expect("clone slave stderr");

        let child = Command::new(env!("CARGO_BIN_EXE_nexi"))
            .env("HOME", home.path())
            .env("TERM", "xterm-256color")
            .env("NEXI_DISABLE_KEYCHAIN", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("TMUX")
            .env_remove("TERM_PROGRAM")
            .stdin(Stdio::from(slave_file))
            .stdout(Stdio::from(slave_stdout))
            .stderr(Stdio::from(slave_stderr))
            .spawn()
            .expect("spawn nexi");

        Self {
            _home: home,
            master: File::from(master_fd),
            slave_keepalive,
            original,
            child,
            output: Vec::new(),
        }
    }

    fn drain_until(&mut self, timeout: Duration, mut done: impl FnMut(&[u8]) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 8192];
        loop {
            if done(&self.output) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let wait = remaining.min(Duration::from_millis(50));
            let ts = Timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            };
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
            loop {
                match self.master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.output.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }

    fn wait_ready(&mut self) {
        let ready = self.drain_until(Duration::from_secs(5), |out| {
            contains_bytes(out, b"\x1b[?1049h") && contains_bytes(out, b"\x1b[?2026l")
        });
        assert!(
            ready,
            "nexi did not finish its initial frame; captured {} bytes: {:?}",
            self.output.len(),
            String::from_utf8_lossy(&self.output)
        );
    }

    fn send_signal(&self, sig: Signal) {
        let pid = Pid::from_raw(self.child.id() as i32).expect("valid pid");
        kill_process(pid, sig).expect("kill_process");
    }

    fn write_input(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write pty");
        self.master.flush().expect("flush pty");
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 8192];
        loop {
            loop {
                match self.master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.output.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                // Drain any final bytes queued right before process exit.
                self.drain_until(Duration::from_millis(100), |_| false);
                return status;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "nexi did not exit within {timeout:?}; captured {} bytes",
                self.output.len()
            );
            let wait = remaining.min(Duration::from_millis(20));
            let ts = Timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            };
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
    }

    fn assert_terminal_restored(&self) {
        let restored = termios::tcgetattr(&self.slave_keepalive).expect("tcgetattr after exit");
        assert_eq!(
            restored.input_modes, self.original.input_modes,
            "input_modes"
        );
        assert_eq!(
            restored.output_modes, self.original.output_modes,
            "output_modes"
        );
        assert_eq!(
            restored.control_modes, self.original.control_modes,
            "control_modes"
        );
        // macOS/BSD PTY drivers may transiently set `PENDIN` when returning from
        // raw mode to canonical mode.
        assert_eq!(
            restored.local_modes - termios::LocalModes::PENDIN,
            self.original.local_modes - termios::LocalModes::PENDIN,
            "local_modes"
        );
        assert_eq!(
            format!("{:?}", restored.special_codes),
            format!("{:?}", self.original.special_codes),
            "special_codes"
        );

        let pairs: &[(&[u8], &[u8])] = &[
            (b"\x1b[?1049h", b"\x1b[?1049l"),
            (b"\x1b[?2004h", b"\x1b[?2004l"),
            (b"\x1b[>4;1m", b"\x1b[>4m"),
            (b"\x1b[>1u", b"\x1b[<u"),
            (b"\x1b[?1006h", b"\x1b[?1006l"),
            (b"\x1b[?1002h", b"\x1b[?1002l"),
            (b"\x1b[?1004h", b"\x1b[?1004l"),
            (b"\x1b[22;2t", b"\x1b[23;2t"),
        ];
        for (enable, disable) in pairs {
            let enabled_at = rfind_bytes(&self.output, enable).unwrap_or_else(|| {
                panic!(
                    "missing enable sequence {:?}",
                    String::from_utf8_lossy(enable)
                )
            });
            let disabled_at = rfind_bytes(&self.output, disable).unwrap_or_else(|| {
                panic!(
                    "missing disable sequence {:?}",
                    String::from_utf8_lossy(disable)
                )
            });
            assert!(
                disabled_at > enabled_at,
                "sequence {:?} was not disabled after last enable (enabled={enabled_at}, disabled={disabled_at})",
                String::from_utf8_lossy(enable)
            );
        }
        assert!(
            contains_bytes(&self.output, b"\x1b[?1003l"),
            "missing any-event mouse disable sequence"
        );
        assert!(
            contains_bytes(&self.output, b"\x1b[?25h"),
            "missing cursor-show sequence"
        );
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn assert_graceful_signal_exit(sig: Signal) {
    let mut app = PtyChild::spawn();
    app.wait_ready();
    app.send_signal(sig);
    let status = app.wait_exit(Duration::from_secs(5));
    assert_eq!(status.signal(), None, "process died by unhandled signal");
    assert_eq!(
        status.code(),
        Some(128 + sig.as_raw()),
        "unexpected exit code for signal {sig:?}: {status:?}"
    );
    app.assert_terminal_restored();
}

#[test]
fn sigterm_restores_terminal_and_exits_gracefully() {
    assert_graceful_signal_exit(Signal::TERM);
}

#[test]
fn sigint_restores_terminal_and_exits_gracefully() {
    assert_graceful_signal_exit(Signal::INT);
}

#[test]
fn sighup_restores_terminal_and_exits_gracefully() {
    assert_graceful_signal_exit(Signal::HUP);
}

#[test]
fn raw_ctrl_c_clears_draft_then_exits_zero() {
    let mut app = PtyChild::spawn();
    app.wait_ready();
    app.write_input(b"draft");
    let saw_draft = app.drain_until(Duration::from_secs(2), |out| contains_bytes(out, b"draft"));
    assert!(saw_draft, "typed draft did not render");
    app.write_input(b"\x03");
    app.drain_until(Duration::from_millis(200), |_| false);
    assert!(
        app.child.try_wait().expect("try_wait").is_none(),
        "first Ctrl+C should clear draft, not exit"
    );
    app.write_input(b"\x03");
    let status = app.wait_exit(Duration::from_secs(5));
    assert_eq!(status.signal(), None);
    assert_eq!(status.code(), Some(0));
    app.assert_terminal_restored();
}

#[test]
fn shell_command_in_real_pty_cannot_steal_tty_or_trigger_sigttin() {
    let mut app = PtyChild::spawn();
    app.wait_ready();
    // Send command text and Enter separately so read_input does not coalesce
    // the burst as an unmarked paste.
    app.write_input(
        b"!if ( : < /dev/tty ) 2>/dev/null; then printf 'TTY_%s\\n' OPEN; else printf 'TTY_%s\\n' CLOSED; fi",
    );
    app.drain_until(Duration::from_millis(100), |_| false);
    app.write_input(b"\r");
    let saw_closed = app.drain_until(Duration::from_secs(3), |out| {
        contains_bytes(out, b"TTY_CLOSED")
    });
    assert!(
        saw_closed,
        "expected TTY_CLOSED in PTY output; captured {} bytes",
        app.output.len()
    );
    assert!(
        !contains_bytes(&app.output, b"TTY_OPEN"),
        "child command opened /dev/tty inside PTY"
    );
    assert!(
        app.child.try_wait().expect("try_wait").is_none(),
        "nexi exited unexpectedly after shell command"
    );
    app.write_input(b"\x04");
    let status = app.wait_exit(Duration::from_secs(5));
    assert_eq!(status.signal(), None);
    assert_eq!(status.code(), Some(0));
    app.assert_terminal_restored();
}
