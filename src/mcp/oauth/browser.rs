//! Best-effort system browser opener without a shell or `PATH` lookup.
//!
//! The authorization URL is passed as a single literal argument to a fixed
//! absolute system opener. Candidates come from a hard-coded list in trusted
//! system directories; the process `PATH` is never consulted. Failure is never
//! fatal: the caller always presents the URL so the user can open it manually.

use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
const OPENERS: &[&str] = &["/usr/bin/open"];
#[cfg(target_os = "windows")]
const OPENERS: &[&str] = &[];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const OPENERS: &[&str] = &[
    "/usr/bin/xdg-open",
    "/usr/local/bin/xdg-open",
    "/bin/xdg-open",
    "/run/current-system/sw/bin/xdg-open",
    "/usr/bin/wslview",
];

/// True when the URL is plausible for browser display: ASCII, no whitespace or
/// control characters, bounded, and an http(s) URL.
fn openable(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 8192
        && url.bytes().all(|b| (0x21..=0x7e).contains(&b))
        && (url.starts_with("https://") || url.starts_with("http://"))
}

/// True when `path` is a regular executable file not writable by other users.
fn trusted_executable(path: &str) -> bool {
    let path = Path::new(path);
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        // Owner/group/world execute bit set and no world-writable bit.
        if mode & 0o111 == 0 || mode & 0o002 != 0 {
            return false;
        }
    }
    true
}

fn candidates() -> impl Iterator<Item = &'static str> {
    OPENERS
        .iter()
        .copied()
        .filter(|candidate| Path::new(candidate).is_absolute())
}

/// True when launching the system browser should be attempted in this session.
///
/// Skips opening when `requested` is false, `NEXI_NO_OPEN_BROWSER` is `1` or
/// `true`, `SSH_CONNECTION`/`SSH_TTY` is set, or (on Linux) neither `DISPLAY`
/// nor `WAYLAND_DISPLAY` is set.
pub(crate) fn should_open(requested: bool) -> bool {
    should_open_with(requested, |name| std::env::var(name).ok())
}

fn env_present(value: Option<String>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

fn env_truthy(value: Option<String>) -> bool {
    value.is_some_and(|text| {
        let trimmed = text.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn should_open_with(requested: bool, env: impl Fn(&str) -> Option<String>) -> bool {
    if !requested {
        return false;
    }
    if env_truthy(env("NEXI_NO_OPEN_BROWSER")) {
        return false;
    }
    if env_present(env("SSH_CONNECTION")) || env_present(env("SSH_TTY")) {
        return false;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if !env_present(env("DISPLAY")) && !env_present(env("WAYLAND_DISPLAY")) {
        return false;
    }
    true
}

/// Ask the desktop opener from a trusted absolute path to open `url`.
///
/// Returns `true` when a process was spawned. Never blocks on the opener.
pub(crate) fn open(url: &str) -> bool {
    if !openable(url) {
        return false;
    }
    for opener in candidates() {
        if !trusted_executable(opener) {
            continue;
        }
        let mut command = Command::new(opener);
        command
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group so the opener never receives Nexi's signals.
            command.process_group(0);
        }
        let Ok(mut child) = command.spawn() else {
            continue;
        };
        // Reap asynchronously; the browser process may outlive Nexi.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_urls_are_openable() {
        assert!(openable("https://auth.example.com/authorize?x=1"));
        assert!(openable("http://127.0.0.1:8080/callback"));
        assert!(!openable(""));
        assert!(!openable("file:///etc/passwd"));
        assert!(!openable("https://auth.example.com/a b"));
        assert!(!openable("https://auth.example.com/a\nb"));
        assert!(!openable("javascript:alert(1)"));
        assert!(!openable(&format!(
            "https://a.example/{}",
            "x".repeat(9000)
        )));
    }

    #[test]
    fn opener_candidates_are_absolute_trusted_paths() {
        for candidate in OPENERS {
            assert!(Path::new(candidate).is_absolute(), "{candidate}");
            assert!(!candidate.contains(".."), "{candidate}");
            assert!(!candidate.contains(' '), "{candidate}");
            assert!(
                candidate.starts_with("/usr/bin/")
                    || candidate.starts_with("/usr/local/bin/")
                    || candidate.starts_with("/bin/")
                    || candidate.starts_with("/run/current-system/sw/bin/"),
                "{candidate}"
            );
        }
    }

    #[test]
    fn should_open_respects_flag_and_headless_environment() {
        let desktop = |name: &str| match name {
            "DISPLAY" => Some(":0".to_owned()),
            _ => None,
        };
        assert!(should_open_with(true, desktop));
        assert!(!should_open_with(false, desktop));
        assert!(!should_open_with(true, |name| match name {
            "DISPLAY" => Some(":0".to_owned()),
            "NEXI_NO_OPEN_BROWSER" => Some("1".to_owned()),
            _ => None,
        }));
        assert!(!should_open_with(true, |name| match name {
            "DISPLAY" => Some(":0".to_owned()),
            "NEXI_NO_OPEN_BROWSER" => Some("true".to_owned()),
            _ => None,
        }));
        assert!(!should_open_with(true, |name| match name {
            "DISPLAY" => Some(":0".to_owned()),
            "SSH_CONNECTION" => Some("1 2 3 4".to_owned()),
            _ => None,
        }));
        assert!(!should_open_with(true, |name| match name {
            "DISPLAY" => Some(":0".to_owned()),
            "SSH_TTY" => Some("/dev/pts/0".to_owned()),
            _ => None,
        }));
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert!(!should_open_with(true, |_| None));
            assert!(should_open_with(true, |name| match name {
                "WAYLAND_DISPLAY" => Some("wayland-0".to_owned()),
                _ => None,
            }));
        }
    }
}
