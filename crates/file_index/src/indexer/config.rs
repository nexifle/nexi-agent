//! Git config read as data: line syntax, scopes, includes and the settings
//! that shape ignore decisions and index parsing. Ported from fx's
//! `src/core/indexer/git_config.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; config text
//! must be valid UTF-8 (a file that is not is reported unavailable), and the
//! filter-driver scan (`loadRepositoryEveryInclude`, `filterDriverNames`) is
//! left out because the file index never starts a filter process.

use std::fs;
use std::path::{Path, PathBuf};

use super::bounded_read;
use super::bounded_read::Outcome;
use super::layout::{self, Layout};
use super::wildmatch::{Flags, wildmatch};

const MAX_CONFIG_FILE_BYTES: usize = 1024 * 1024;
const MAX_INCLUDE_DEPTH: usize = 10;
const MAX_CONFIG_FILES: usize = 64;
const MAX_CONFIG_TOTAL_BYTES: usize = MAX_CONFIG_FILE_BYTES;

/// Every environment variable `Context::from_environment` reads to locate
/// config, so a saved listing is reused only under the same values.
pub const ENVIRONMENT_NAMES: [&str; 5] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Lowercase.
    pub section: String,
    /// Exact for `[section "sub"]`; lowercase for legacy `[section.sub]`.
    pub subsection: Option<String>,
    /// Lowercase.
    pub name: String,
    /// `None` when the line has no `=`, which git reads as boolean true.
    pub value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    InvalidConfig,
}

struct Reader<'a> {
    text: &'a [u8],
    pos: usize,
    eof: bool,
}

impl<'a> Reader<'a> {
    fn new(text: &'a [u8]) -> Self {
        let pos = if text.starts_with(b"\xef\xbb\xbf") {
            3
        } else {
            0
        };
        Self {
            text,
            pos,
            eof: false,
        }
    }

    /// git's `get_next_char`: folds CRLF to LF and reports EOF as LF.
    fn next(&mut self) -> u8 {
        if self.pos >= self.text.len() {
            self.eof = true;
            return b'\n';
        }
        let byte = self.text[self.pos];
        self.pos += 1;
        if byte == b'\r' && self.pos < self.text.len() && self.text[self.pos] == b'\n' {
            self.pos += 1;
            return b'\n';
        }
        byte
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

/// Parses config `text`. Malformed input is `InvalidConfig`, as git refuses the
/// whole file.
pub fn parse(text: &str) -> Result<Vec<Entry>, ParseError> {
    let mut reader = Reader::new(text.as_bytes());
    let mut entries = Vec::new();
    let mut section: Option<String> = None;
    let mut subsection: Option<String> = None;
    let mut comment = false;
    loop {
        let byte = reader.next();
        if byte == b'\n' {
            if reader.eof {
                break;
            }
            comment = false;
            continue;
        }
        if comment || is_space(byte) {
            continue;
        }
        if byte == b'#' || byte == b';' {
            comment = true;
            continue;
        }
        if byte == b'[' {
            let (next_section, next_subsection) = parse_header(&mut reader)?;
            section = Some(next_section);
            subsection = next_subsection;
            continue;
        }
        if !byte.is_ascii_alphabetic() {
            return Err(ParseError::InvalidConfig);
        }
        let current_section = section.clone().ok_or(ParseError::InvalidConfig)?;

        let mut name = String::new();
        name.push(byte.to_ascii_lowercase() as char);
        let mut ch;
        loop {
            ch = reader.next();
            if reader.eof || !is_key_char(ch) {
                break;
            }
            name.push(ch.to_ascii_lowercase() as char);
        }
        while ch == b' ' || ch == b'\t' {
            ch = reader.next();
        }
        let value = if ch != b'\n' {
            if ch != b'=' {
                return Err(ParseError::InvalidConfig);
            }
            Some(parse_value(&mut reader)?)
        } else {
            None
        };
        entries.push(Entry {
            section: current_section,
            subsection: subsection.clone(),
            name,
            value,
        });
    }
    Ok(entries)
}

/// git's `get_base_var` and `get_extended_base_var`.
fn parse_header(reader: &mut Reader<'_>) -> Result<(String, Option<String>), ParseError> {
    let mut base = String::new();
    let mut quoted: Option<String> = None;
    loop {
        let byte = reader.next();
        if reader.eof {
            return Err(ParseError::InvalidConfig);
        }
        if byte == b']' {
            break;
        }
        if is_space(byte) {
            let mut ch = byte;
            loop {
                if ch == b'\n' {
                    return Err(ParseError::InvalidConfig);
                }
                ch = reader.next();
                if !is_space(ch) {
                    break;
                }
            }
            if ch != b'"' {
                return Err(ParseError::InvalidConfig);
            }
            let mut sub: Vec<u8> = Vec::new();
            loop {
                let mut q = reader.next();
                if q == b'\n' {
                    return Err(ParseError::InvalidConfig);
                }
                if q == b'"' {
                    break;
                }
                if q == b'\\' {
                    q = reader.next();
                    if q == b'\n' {
                        return Err(ParseError::InvalidConfig);
                    }
                }
                sub.push(q);
            }
            if reader.next() != b']' {
                return Err(ParseError::InvalidConfig);
            }
            quoted = Some(String::from_utf8(sub).map_err(|_| ParseError::InvalidConfig)?);
            break;
        }
        if !is_key_char(byte) && byte != b'.' {
            return Err(ParseError::InvalidConfig);
        }
        base.push(byte.to_ascii_lowercase() as char);
    }
    if base.is_empty() {
        return Err(ParseError::InvalidConfig);
    }
    let dot = base.find('.');
    let section = match dot {
        Some(index) => base[..index].to_owned(),
        None => base.clone(),
    };
    if section.is_empty() {
        return Err(ParseError::InvalidConfig);
    }
    let dotted_rest = dot.map(|index| base[index + 1..].to_owned());
    let subsection = match (quoted, dotted_rest) {
        (Some(quoted), Some(rest)) => Some(format!("{rest}.{quoted}")),
        (Some(quoted), None) => Some(quoted),
        (None, Some(rest)) => Some(rest),
        (None, None) => None,
    };
    Ok((section, subsection))
}

/// git's `parse_value`: quotes toggle, `\t \b \n \\ \"` escape, a backslash at
/// line end continues the value, unquoted `#` or `;` starts a comment, and
/// unquoted trailing whitespace is dropped.
fn parse_value(reader: &mut Reader<'_>) -> Result<String, ParseError> {
    let mut value: Vec<u8> = Vec::new();
    let mut quote = false;
    let mut comment = false;
    let mut trim_len: usize = 0;
    loop {
        let mut byte = reader.next();
        if byte == b'\n' {
            if quote {
                return Err(ParseError::InvalidConfig);
            }
            if trim_len != 0 {
                value.truncate(trim_len);
            }
            return String::from_utf8(value).map_err(|_| ParseError::InvalidConfig);
        }
        if comment {
            continue;
        }
        if is_space(byte) && !quote {
            if trim_len == 0 {
                trim_len = value.len();
            }
            if !value.is_empty() {
                value.push(byte);
            }
            continue;
        }
        if !quote && (byte == b';' || byte == b'#') {
            comment = true;
            continue;
        }
        trim_len = 0;
        if byte == b'\\' {
            byte = reader.next();
            match byte {
                b'\n' => continue,
                b't' => byte = b'\t',
                b'b' => byte = 0x08,
                b'n' => byte = b'\n',
                b'\\' | b'"' => {}
                _ => return Err(ParseError::InvalidConfig),
            }
            value.push(byte);
            continue;
        }
        if byte == b'"' {
            quote = !quote;
            continue;
        }
        value.push(byte);
    }
}

/// git's `git_config_bool`. `None` for a value git rejects.
pub fn parse_bool(value: Option<&str>) -> Option<bool> {
    let value = match value {
        None => return Some(true),
        Some(value) => value,
    };
    if value.is_empty() {
        return Some(false);
    }
    for word in ["true", "yes", "on"] {
        if value.eq_ignore_ascii_case(word) {
            return Some(true);
        }
    }
    for word in ["false", "no", "off"] {
        if value.eq_ignore_ascii_case(word) {
            return Some(false);
        }
    }
    value.parse::<i64>().ok().map(|number| number != 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    System,
    Global,
    Local,
    Worktree,
}

#[derive(Clone, Debug)]
pub struct LoadedEntry {
    pub entry: Entry,
    pub scope: Scope,
}

#[derive(Clone, Debug)]
pub struct Unavailable {
    pub path: PathBuf,
    /// Static reason.
    pub reason: &'static str,
}

/// A config file read or looked for. System and user config follow a final
/// symlink, as git does; repository config never does.
#[derive(Clone, Debug)]
pub struct ReadPath {
    pub path: PathBuf,
    pub follow_symlinks: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Loaded {
    /// In file order, with included files spliced in at their directive.
    pub entries: Vec<LoadedEntry>,
    pub unavailable: Vec<Unavailable>,
    /// Every config file read or looked for, missing ones included, so a later
    /// change to any of them can be detected.
    pub paths: Vec<ReadPath>,
}

impl Loaded {
    /// The last entry for the key, or `None` when unset.
    pub fn last(&self, section: &str, subsection: Option<&str>, name: &str) -> Option<&Entry> {
        self.last_loaded(section, subsection, name)
            .map(|loaded| &loaded.entry)
    }

    /// Like `last`, with the scope the entry came from.
    pub fn last_loaded(
        &self,
        section: &str,
        subsection: Option<&str>,
        name: &str,
    ) -> Option<&LoadedEntry> {
        self.entries
            .iter()
            .rev()
            .find(|loaded| key_matches(&loaded.entry, section, subsection, name))
    }
}

fn key_matches(entry: &Entry, section: &str, subsection: Option<&str>, name: &str) -> bool {
    if entry.section != section || entry.name != name {
        return false;
    }
    match subsection {
        Some(want) => entry.subsection.as_deref() == Some(want),
        None => entry.subsection.is_none(),
    }
}

/// Where config comes from and what conditions are evaluated against.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub home: Option<PathBuf>,
    /// Never empty: git treats an empty `XDG_CONFIG_HOME` as unset.
    pub xdg_config_home: Option<PathBuf>,
    /// `GIT_CONFIG_GLOBAL`: replaces the user files when set.
    pub global_override: Option<PathBuf>,
    /// `GIT_CONFIG_SYSTEM`, or the conventional `/etc/gitconfig`. Git's
    /// compiled-in system path can differ; that is a parity limitation.
    pub system_path: PathBuf,
    pub no_system: bool,
    pub layout: Option<Layout>,
    /// `realpath` of `layout.git_dir`, tried first by `gitdir:` like git.
    pub git_dir_real: Option<PathBuf>,
    pub branch: Option<String>,
}

impl Context {
    /// Reads git's environment variables and the repository's `HEAD`.
    pub fn from_environment(layout: Option<&Layout>) -> Context {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let global_override = std::env::var_os("GIT_CONFIG_GLOBAL")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let no_system = std::env::var("GIT_CONFIG_NOSYSTEM")
            .ok()
            .and_then(|value| parse_bool(Some(&value)))
            .unwrap_or(false);
        let system_path = std::env::var_os("GIT_CONFIG_SYSTEM")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/gitconfig"));
        let mut context = Context {
            home,
            xdg_config_home,
            global_override,
            system_path,
            no_system,
            layout: layout.cloned(),
            git_dir_real: None,
            branch: None,
        };
        if let Some(found) = layout {
            context.git_dir_real = fs::canonicalize(&found.git_dir).ok();
            context.branch = layout::current_branch(found);
        }
        context
    }
}

struct Loader<'a> {
    context: &'a Context,
    entries: Vec<LoadedEntry>,
    unavailable: Vec<Unavailable>,
    paths: Vec<ReadPath>,
    files_seen: usize,
    bytes_parsed: usize,
    stopped: bool,
}

impl<'a> Loader<'a> {
    fn read_file(&mut self, path: &Path, scope: Scope, depth: usize) {
        if self.stopped {
            return;
        }
        if self.files_seen == MAX_CONFIG_FILES {
            self.stop(path, "include_limit");
            return;
        }
        self.files_seen += 1;
        if depth > MAX_INCLUDE_DEPTH {
            self.mark_unavailable(path, "include_depth");
            return;
        }
        // git reads /dev/null as an empty file; it is commonly used to disable
        // a config level.
        if path == Path::new("/dev/null") {
            return;
        }
        // System and user config, and what they include, are the user's own
        // files, often links from a dotfile manager.
        let follow = matches!(scope, Scope::System | Scope::Global);
        self.paths.push(ReadPath {
            path: path.to_path_buf(),
            follow_symlinks: follow,
        });
        let outcome = if follow {
            bounded_read::read_user_absolute(path, MAX_CONFIG_FILE_BYTES)
        } else {
            bounded_read::read_absolute(path, MAX_CONFIG_FILE_BYTES)
        };
        let content = match outcome {
            Outcome::Content(bytes) => bytes,
            Outcome::Missing => return,
            Outcome::Unavailable(reason) => {
                self.mark_unavailable(path, reason);
                return;
            }
        };
        if content.len() > MAX_CONFIG_TOTAL_BYTES - self.bytes_parsed {
            self.stop(path, "config_bytes_limit");
            return;
        }
        self.bytes_parsed += content.len();
        let text = match String::from_utf8(content) {
            Ok(text) => text,
            Err(_) => {
                self.mark_unavailable(path, "invalid_config");
                return;
            }
        };
        let parsed = match parse(&text) {
            Ok(parsed) => parsed,
            Err(ParseError::InvalidConfig) => {
                self.mark_unavailable(path, "invalid_config");
                return;
            }
        };
        for entry in parsed {
            let include_value = if entry.name == "path" {
                entry.value.clone()
            } else {
                None
            };
            let included = if entry.section == "include" && entry.subsection.is_none() {
                true
            } else if entry.section == "includeif" {
                match entry.subsection.as_deref() {
                    Some(condition) => self.condition_matches(condition, path),
                    None => false,
                }
            } else {
                false
            };
            self.entries.push(LoadedEntry { entry, scope });
            if !included {
                continue;
            }
            let include_value = match include_value {
                Some(value) => value,
                None => continue,
            };
            let target = match self.include_path(&include_value, path) {
                Some(target) => target,
                None => continue,
            };
            self.read_file(&target, scope, depth + 1);
        }
    }

    fn mark_unavailable(&mut self, path: &Path, reason: &'static str) {
        self.unavailable.push(Unavailable {
            path: path.to_path_buf(),
            reason,
        });
    }

    /// Ends the load where it is: `path` and every later file go unread.
    fn stop(&mut self, path: &Path, reason: &'static str) {
        self.stopped = true;
        self.mark_unavailable(path, reason);
    }

    /// git's include path handling: `~/` from HOME, relative to the including
    /// file's directory otherwise. `None` when it cannot expand.
    fn include_path(&self, raw: &str, config_path: &Path) -> Option<PathBuf> {
        let expanded = self.expand_home(raw)?;
        if expanded.is_absolute() {
            return Some(expanded);
        }
        let dir = config_path.parent()?;
        Some(dir.join(expanded))
    }

    fn expand_home(&self, raw: &str) -> Option<PathBuf> {
        if raw.is_empty() {
            return None;
        }
        if !raw.starts_with('~') {
            return Some(PathBuf::from(raw));
        }
        let rest = raw.strip_prefix("~/")?;
        let home = self.context.home.as_ref()?;
        Some(home.join(rest))
    }

    fn condition_matches(&self, condition: &str, config_path: &Path) -> bool {
        if let Some(rest) = condition.strip_prefix("gitdir:") {
            return self.gitdir_matches(rest, false, config_path);
        }
        if let Some(rest) = condition.strip_prefix("gitdir/i:") {
            return self.gitdir_matches(rest, true, config_path);
        }
        if let Some(rest) = condition.strip_prefix("onbranch:") {
            return self.branch_matches(rest);
        }
        false
    }

    /// git's `include_by_gitdir` and `prepare_include_condition_pattern`.
    fn gitdir_matches(&self, raw: &str, fold_case: bool, config_path: &Path) -> bool {
        let layout = match self.context.layout.as_ref() {
            Some(layout) => layout,
            None => return false,
        };
        let mut pattern = match self.expand_home(raw) {
            Some(pattern) => pattern,
            None => return false,
        };
        let mut literal_len: usize = 0;
        if let Some(rest) = pattern
            .to_string_lossy()
            .strip_prefix("./")
            .map(str::to_owned)
        {
            let real_config = match fs::canonicalize(config_path) {
                Ok(path) => path,
                Err(_) => return false,
            };
            let dir = match real_config.parent() {
                Some(dir) => dir.to_path_buf(),
                None => return false,
            };
            let mut joined = dir.clone();
            joined.push(&rest);
            literal_len = dir.to_string_lossy().len() + 1;
            pattern = joined;
        } else if !pattern.is_absolute() {
            let mut joined = PathBuf::from("**");
            joined.push(&pattern);
            pattern = joined;
        }
        if pattern.to_string_lossy().ends_with('/') {
            pattern.push("**");
        }
        let pattern_text = pattern.to_string_lossy().into_owned();
        let candidates = [self.context.git_dir_real.as_ref(), Some(&layout.git_dir)];
        for candidate in candidates.into_iter().flatten() {
            let text = candidate.to_string_lossy().into_owned();
            if literal_len > 0 {
                if text.len() < literal_len || pattern_text.len() < literal_len {
                    continue;
                }
                let same = if fold_case {
                    pattern_text[..literal_len].eq_ignore_ascii_case(&text[..literal_len])
                } else {
                    pattern_text[..literal_len] == text[..literal_len]
                };
                if !same {
                    continue;
                }
            }
            let matched = if fold_case {
                wildmatch(
                    &pattern_text.as_bytes()[literal_len..],
                    &text.as_bytes()[literal_len..],
                    Flags {
                        pathname: true,
                        casefold: true,
                    },
                )
            } else {
                wildmatch(
                    &pattern_text.as_bytes()[literal_len..],
                    &text.as_bytes()[literal_len..],
                    Flags {
                        pathname: true,
                        casefold: false,
                    },
                )
            };
            if matched {
                return true;
            }
        }
        false
    }

    /// git's `include_by_branch`.
    fn branch_matches(&self, raw: &str) -> bool {
        let branch = match self.context.branch.as_deref() {
            Some(branch) => branch,
            None => return false,
        };
        let pattern = if raw.ends_with('/') {
            format!("{raw}**")
        } else {
            raw.to_owned()
        };
        wildmatch(
            pattern.as_bytes(),
            branch.as_bytes(),
            Flags {
                pathname: true,
                casefold: false,
            },
        )
    }

    fn result(self) -> Loaded {
        Loaded {
            entries: self.entries,
            unavailable: self.unavailable,
            paths: self.paths,
        }
    }
}

/// Loads system, user and repository config in git's precedence order.
pub fn load_all(context: &Context) -> Loaded {
    let mut loader = Loader {
        context,
        entries: Vec::new(),
        unavailable: Vec::new(),
        paths: Vec::new(),
        files_seen: 0,
        bytes_parsed: 0,
        stopped: false,
    };
    if !context.no_system {
        loader.read_file(&context.system_path, Scope::System, 0);
    }
    match context.global_override.as_ref() {
        Some(path) => {
            if !path.as_os_str().is_empty() {
                loader.read_file(path, Scope::Global, 0);
            }
        }
        None => {
            if let Some(xdg) = context.xdg_config_home.as_ref() {
                loader.read_file(&xdg.join("git/config"), Scope::Global, 0);
            } else if let Some(home) = context.home.as_ref() {
                loader.read_file(&home.join(".config/git/config"), Scope::Global, 0);
            }
            if let Some(home) = context.home.as_ref() {
                loader.read_file(&home.join(".gitconfig"), Scope::Global, 0);
            }
        }
    }
    if let Some(layout) = context.layout.as_ref() {
        let local_start = loader.entries.len();
        loader.read_file(&layout.common_dir.join("config"), Scope::Local, 0);
        let mut worktree_config = false;
        for loaded in &loader.entries[local_start..] {
            let entry = &loaded.entry;
            if entry.section == "extensions"
                && entry.subsection.is_none()
                && entry.name == "worktreeconfig"
            {
                worktree_config = parse_bool(entry.value.as_deref()).unwrap_or(false);
            }
        }
        if worktree_config {
            loader.read_file(&layout.git_dir.join("config.worktree"), Scope::Worktree, 0);
        }
    }
    loader.result()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

#[derive(Clone, Debug)]
pub struct IgnoreSettings {
    /// Absolute path of the excludes file to read, or `None` for none.
    pub excludes_file: Option<PathBuf>,
    /// Whether system or user config named the excludes file, or it is git's
    /// default location, so it is the user's own and a symlink is followed.
    pub excludes_file_follows_symlinks: bool,
    pub ignore_case: bool,
    pub object_format: ObjectFormat,
    /// Settings git would refuse, by key. Static strings.
    pub invalid: Vec<&'static str>,
}

/// Settings that shape ignore decisions and index parsing, from config loaded
/// in `values` mode.
pub fn ignore_settings(loaded: &Loaded, context: &Context) -> IgnoreSettings {
    let mut invalid: Vec<&'static str> = Vec::new();
    let ignore_case = match loaded.last("core", None, "ignorecase") {
        Some(entry) => match parse_bool(entry.value.as_deref()) {
            Some(value) => value,
            None => {
                invalid.push("core.ignorecase");
                false
            }
        },
        None => false,
    };

    let mut object_format = ObjectFormat::Sha1;
    for loaded_entry in loaded.entries.iter().rev() {
        if loaded_entry.scope != Scope::Local {
            continue;
        }
        if !key_matches(&loaded_entry.entry, "extensions", None, "objectformat") {
            continue;
        }
        let value = loaded_entry.entry.value.as_deref().unwrap_or("");
        if value.eq_ignore_ascii_case("sha256") {
            object_format = ObjectFormat::Sha256;
        } else if !value.eq_ignore_ascii_case("sha1") {
            invalid.push("extensions.objectformat");
        }
        break;
    }

    let mut excludes_file_follows_symlinks = true;
    let excludes_file: Option<PathBuf> = match loaded.last_loaded("core", None, "excludesfile") {
        Some(entry) => {
            excludes_file_follows_symlinks = matches!(entry.scope, Scope::System | Scope::Global);
            match entry.entry.value.as_deref() {
                None | Some("") => None,
                Some(raw) => {
                    if let Some(rest) = raw.strip_prefix("~/") {
                        context.home.as_ref().map(|home| home.join(rest))
                    } else if Path::new(raw).is_absolute() {
                        Some(PathBuf::from(raw))
                    } else {
                        // git resolves a relative path from the worktree root,
                        // its cwd.
                        context
                            .layout
                            .as_ref()
                            .map(|layout| layout.worktree_root.join(raw))
                    }
                }
            }
        }
        None => {
            if let Some(xdg) = context.xdg_config_home.as_ref() {
                Some(xdg.join("git/ignore"))
            } else {
                context
                    .home
                    .as_ref()
                    .map(|home| home.join(".config/git/ignore"))
            }
        }
    };

    IgnoreSettings {
        excludes_file,
        excludes_file_follows_symlinks,
        ignore_case,
        object_format,
        invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::{Context, Entry, ParseError, parse, parse_bool};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-config-{name}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry(section: &str, subsection: Option<&str>, name: &str, value: Option<&str>) -> Entry {
        Entry {
            section: section.to_owned(),
            subsection: subsection.map(str::to_owned),
            name: name.to_owned(),
            value: value.map(str::to_owned),
        }
    }

    #[test]
    fn config_parser_follows_git_section_key_and_value_syntax() {
        let text = "\u{feff}# comment\r\n[Core]\r\n\tExcludesFile = ~/ignore  ; trailing comment\r\n\tbare\n[filter \"My \\\"LFS\\\"\"]\n clean = run \"a  b\" # c\n[Section.Sub]\nkey=one\\\n two\nesc = \"tab\\there\\n\"\nspaced =   inner  value   \n";
        let parsed = parse(text).expect("first config must parse");
        let expected = [
            entry("core", None, "excludesfile", Some("~/ignore")),
            entry("core", None, "bare", None),
            entry("filter", Some("My \"LFS\""), "clean", Some("run a  b")),
            entry("section", Some("sub"), "key", Some("one two")),
            entry("section", Some("sub"), "esc", Some("tab\there\n")),
            entry("section", Some("sub"), "spaced", Some("inner  value")),
        ];
        assert_eq!(parsed.len(), expected.len());
        for (want, have) in expected.iter().zip(parsed.iter()) {
            assert_eq!(want, have);
        }
    }

    #[test]
    fn config_parser_rejects_input_git_refuses() {
        let bad = [
            "key = value\n",
            "[core]\nname # no equals\n",
            "[core]\nname = \"unterminated\n",
            "[core]\nname = bad\\q\n",
            "[core\n",
            "[]\n",
            "[core \"sub\" ]\n",
            "[core]\n9name = x\n",
        ];
        for text in bad {
            assert_eq!(
                parse(text).map(|_| ()),
                Err(ParseError::InvalidConfig),
                "text={text:?}"
            );
        }
    }

    #[test]
    fn config_booleans_follow_git() {
        assert_eq!(parse_bool(None), Some(true));
        assert_eq!(parse_bool(Some("")), Some(false));
        assert_eq!(parse_bool(Some("true")), Some(true));
        assert_eq!(parse_bool(Some("Yes")), Some(true));
        assert_eq!(parse_bool(Some("ON")), Some(true));
        assert_eq!(parse_bool(Some("false")), Some(false));
        assert_eq!(parse_bool(Some("No")), Some(false));
        assert_eq!(parse_bool(Some("oFF")), Some(false));
        assert_eq!(parse_bool(Some("1")), Some(true));
        assert_eq!(parse_bool(Some("0")), Some(false));
        assert_eq!(parse_bool(Some("-3")), Some(true));
        assert_eq!(parse_bool(Some("maybe")), None);
    }

    fn context_with_home(home: &Path) -> Context {
        Context {
            home: Some(home.to_path_buf()),
            xdg_config_home: None,
            global_override: None,
            system_path: home.join("system-gitconfig"),
            no_system: true,
            layout: None,
            git_dir_real: None,
            branch: None,
        }
    }

    #[test]
    fn includes_follow_relative_and_home_paths_and_skip_missing_files() {
        let tmp = TempDir::new("include");
        fs::write(tmp.path().join("extra"), "[core]\n\tignorecase = true\n").expect("write");
        fs::write(
            tmp.path().join(".gitconfig"),
            "[include]\n\tpath = extra\n[include]\n\tpath = ~/missing\n",
        )
        .expect("write");
        let context = context_with_home(tmp.path());
        let loaded = super::load_all(&context);
        assert!(loaded.unavailable.is_empty());
        assert_eq!(
            loaded
                .last("core", None, "ignorecase")
                .and_then(|entry| entry.value.as_deref()),
            Some("true")
        );
        let settings = super::ignore_settings(&loaded, &context);
        assert!(settings.ignore_case);
    }

    #[test]
    fn ignore_settings_default_excludes_file_and_invalid_values() {
        let tmp = TempDir::new("settings");
        let context = context_with_home(tmp.path());
        let loaded = super::Loaded::default();
        let settings = super::ignore_settings(&loaded, &context);
        assert_eq!(
            settings.excludes_file,
            Some(tmp.path().join(".config/git/ignore"))
        );
        assert!(settings.excludes_file_follows_symlinks);
        assert!(!settings.ignore_case);
        assert_eq!(settings.object_format, super::ObjectFormat::Sha1);
        assert!(settings.invalid.is_empty());
    }
}
