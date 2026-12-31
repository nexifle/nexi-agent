//! Skill discovery and loading.
//!
//! A skill is `name/SKILL.md` where a YAML frontmatter block may provide
//! `description` and `disable-model-invocation`. Roots are scanned in order:
//! project `.nexi-agent/skills`, `.nexi-agent`, `.agents/skills`, `.agents`,
//! then `~/.nexi-agent/skills`, `~/.agents/skills`, and
//! `~/.nexi-agent/builtin-skills`. Earlier roots win duplicate names. Paths
//! below a base root are opened without following symlinks and reads are
//! bounded.

#[cfg(windows)]
use crate::windows::fs_ops as platform_fs;
#[cfg(windows)]
use crate::windows::fs_ops::{Mode, OFlags};
#[cfg(unix)]
use rustix::fs as platform_fs;
#[cfg(unix)]
use rustix::fs::{Dir, Mode, OFlags};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const SKILL_FILE: &str = "SKILL.md";
const MAX_SKILL_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_NAME_BYTES: usize = 64;
const MAX_DIR_ENTRIES: usize = 4096;
const MAX_SKILLS: usize = 256;

const PROJECT_ROOTS: &[&[&str]] = &[
    &[".nexi-agent", "skills"],
    &[".nexi-agent"],
    &[".agents", "skills"],
    &[".agents"],
];
const HOME_ROOTS: &[&[&str]] = &[
    &[".nexi-agent", "skills"],
    &[".agents", "skills"],
    &[".nexi-agent", "builtin-skills"],
];

/// A discovered skill. `path` points at the skill's `SKILL.md`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Skill {
    pub(crate) description: String,
    pub(crate) path: PathBuf,
    pub(crate) manual_only: bool,
}

impl Skill {
    /// Load the instructions prefixed with the skill's base directory.
    pub(crate) fn load(&self) -> Result<String, String> {
        let path = &self.path;
        let dir = open_skill_dir(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if !has_exact_entry(&dir, SKILL_FILE) {
            return Err(format!("{}: missing skill file", path.display()));
        }
        let text =
            read_file(&dir, SKILL_FILE).map_err(|error| format!("{}: {error}", path.display()))?;
        let document = parse_document(&text);
        let body = document.body.trim();
        if body.is_empty() {
            return Err(format!("{}: contains no instructions", path.display()));
        }
        let base = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Ok(format!(
            "Base directory for this skill: {}\n\n{body}",
            base.display()
        ))
    }
}

/// Skill additions and removals between two discovery snapshots.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SkillChanges {
    pub(crate) added: Vec<String>,
    pub(crate) removed: Vec<String>,
}

impl SkillChanges {
    /// Compare effective skill names. `model_only` excludes manual-only skills;
    /// same-name priority fallbacks are not reported because only names count.
    pub(crate) fn between(
        before: &BTreeMap<String, Skill>,
        after: &BTreeMap<String, Skill>,
        model_only: bool,
    ) -> Self {
        let names = |skills: &BTreeMap<String, Skill>| -> BTreeSet<String> {
            skills
                .iter()
                .filter(|(_, skill)| !model_only || !skill.manual_only)
                .map(|(name, _)| name.clone())
                .collect()
        };
        let before = names(before);
        let after = names(after);
        Self {
            added: after.difference(&before).cloned().collect(),
            removed: before.difference(&after).cloned().collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    fn list(names: &[String]) -> String {
        names
            .iter()
            .map(|name| format!("/{name}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn chat_text(&self) -> String {
        let mut lines = Vec::new();
        if !self.added.is_empty() {
            let label = if self.added.len() == 1 {
                "Skill added"
            } else {
                "Skills added"
            };
            lines.push(format!("{label}: {}", Self::list(&self.added)));
        }
        if !self.removed.is_empty() {
            let label = if self.removed.len() == 1 {
                "Skill removed"
            } else {
                "Skills removed"
            };
            lines.push(format!("{label}: {}", Self::list(&self.removed)));
        }
        lines.join("\n")
    }

    pub(crate) fn model_text(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let payload = serde_json::json!({
            "added": &self.added,
            "removed": &self.removed,
        });
        format!("<skill_catalog_update>\n{payload}\n</skill_catalog_update>")
    }
}

/// Discover skills in the project root and the current user's home directory.
pub(crate) fn discover(root: &Path) -> BTreeMap<String, Skill> {
    let home = std::env::home_dir();
    discover_with_home(root, home.as_deref())
}

pub(crate) fn discover_with_home(root: &Path, home: Option<&Path>) -> BTreeMap<String, Skill> {
    let mut skills = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for components in PROJECT_ROOTS {
        scan_root(root, components, &mut seen, &mut skills);
    }
    if let Some(home) = home {
        for components in HOME_ROOTS {
            scan_root(home, components, &mut seen, &mut skills);
        }
    }
    skills
}

#[cfg(windows)]
type FileStamp = (u64, u64, u64, u32);
#[cfg(windows)]
fn stamp_from_meta(meta: &std::fs::Metadata) -> FileStamp {
    use std::os::windows::fs::MetadataExt;
    (
        meta.creation_time(),
        meta.last_write_time(),
        meta.len(),
        meta.file_attributes(),
    )
}
#[cfg(unix)]
type FileStamp = (u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
fn stamp_from_meta(meta: &std::fs::Metadata) -> FileStamp {
    (
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[cfg(unix)]
fn stamp_from_stat(s: &rustix::fs::Stat) -> FileStamp {
    // Widen platform-specific `Stat` field types via `i128` so casting to
    // `FileStamp` matches `MetadataExt` on both macOS and Linux without
    // triggering `clippy::unnecessary_cast` on either target.
    (
        i128::from(s.st_dev) as u64,
        i128::from(s.st_ino) as u64,
        i128::from(s.st_mtime) as i64,
        i128::from(s.st_mtime_nsec) as i64,
        i128::from(s.st_ctime) as i64,
        i128::from(s.st_ctime_nsec) as i64,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    roots: Vec<(PathBuf, Option<FileStamp>)>,
    entries: Vec<(PathBuf, String, Option<FileStamp>, Option<FileStamp>)>,
}

/// Lightweight metadata-only snapshot of all candidate skill directories and
/// `SKILL.md` files. Lets the idle refresh loop skip spawning a scan thread or
/// reading any `SKILL.md` content when nothing on disk has changed.
pub(crate) fn fingerprint(root: &Path) -> Fingerprint {
    let home = std::env::home_dir();
    fingerprint_with_home(root, home.as_deref())
}

pub(crate) fn fingerprint_with_home(root: &Path, home: Option<&Path>) -> Fingerprint {
    let mut seen = BTreeSet::new();
    let mut roots = Vec::with_capacity(PROJECT_ROOTS.len() + HOME_ROOTS.len());
    let mut entries = Vec::new();
    for components in PROJECT_ROOTS {
        fingerprint_root(root, components, &mut seen, &mut roots, &mut entries);
    }
    if let Some(home) = home {
        for components in HOME_ROOTS {
            fingerprint_root(home, components, &mut seen, &mut roots, &mut entries);
        }
    }
    Fingerprint { roots, entries }
}

fn fingerprint_root(
    base: &Path,
    components: &[&str],
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut Vec<(PathBuf, Option<FileStamp>)>,
    entries: &mut Vec<(PathBuf, String, Option<FileStamp>, Option<FileStamp>)>,
) {
    let path = base.join(root_path(components));
    if !seen.insert(path.clone()) {
        return;
    }
    let Some(dir) = open_below(base, components) else {
        roots.push((path, None));
        return;
    };
    let dir_stamp = dir.metadata().ok().map(|m| stamp_from_meta(&m));
    roots.push((path.clone(), dir_stamp));
    let Ok(dir_entries) = skill_entries(&dir) else {
        return;
    };
    let mut names = Vec::new();
    for (index, entry) in dir_entries.enumerate() {
        if index >= MAX_DIR_ENTRIES {
            break;
        }
        let Ok(entry) = entry else {
            break;
        };
        let Some(name) = entry else {
            continue;
        };
        if valid_name(&name) {
            names.push(name);
        }
    }
    names.sort_unstable();
    for name in names {
        let Some(skill_dir) = open_child_dir(&dir, &name) else {
            entries.push((path.clone(), name, None, None));
            continue;
        };
        let child_stamp = skill_dir.metadata().ok().map(|m| stamp_from_meta(&m));
        let skill_md_stamp = has_exact_entry(&skill_dir, SKILL_FILE)
            .then(|| {
                #[cfg(unix)]
                {
                    rustix::fs::statat(
                        &skill_dir,
                        SKILL_FILE,
                        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .ok()
                    .map(|s| stamp_from_stat(&s))
                }
                #[cfg(windows)]
                {
                    crate::windows::path(&skill_dir)
                        .ok()?
                        .join(SKILL_FILE)
                        .symlink_metadata()
                        .ok()
                        .map(|m| stamp_from_meta(&m))
                }
            })
            .flatten();
        entries.push((path.clone(), name, child_stamp, skill_md_stamp));
    }
}

fn scan_root(
    base: &Path,
    components: &[&str],
    seen: &mut BTreeSet<PathBuf>,
    skills: &mut BTreeMap<String, Skill>,
) {
    let path = base.join(root_path(components));
    if !seen.insert(path.clone()) {
        return;
    }
    let Some(dir) = open_below(base, components) else {
        return;
    };
    discover_dir(&dir, &path, skills);
}

fn skill_entries(
    dir: &File,
) -> std::io::Result<impl Iterator<Item = std::io::Result<Option<String>>>> {
    #[cfg(unix)]
    {
        Ok(Dir::read_from(dir)?.map(|e| Ok(e?.file_name().to_str().ok().map(str::to_owned))))
    }
    #[cfg(windows)]
    {
        Ok(std::fs::read_dir(crate::windows::path(dir)?)?
            .map(|e| Ok(e?.file_name().into_string().ok())))
    }
}
fn discover_dir(dir: &File, dir_path: &Path, skills: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = skill_entries(dir) else {
        return;
    };
    let mut names = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DIR_ENTRIES {
            return;
        }
        let Ok(entry) = entry else {
            return;
        };
        let Some(name) = entry else {
            continue;
        };
        if valid_name(&name) {
            names.push(name);
        }
    }
    names.sort_unstable();
    for name in names {
        if skills.len() >= MAX_SKILLS {
            return;
        }
        if skills.contains_key(&name) {
            continue;
        }
        let Some(skill_dir) = open_child_dir(dir, &name) else {
            continue;
        };
        if !has_exact_entry(&skill_dir, SKILL_FILE) {
            continue;
        }
        let Ok(text) = read_file(&skill_dir, SKILL_FILE) else {
            continue;
        };
        let document = parse_document(&text);
        if document.body.trim().is_empty() {
            continue;
        }
        let description = document
            .description
            .filter(|description| !description.is_empty())
            .unwrap_or_else(|| fallback_description(document.body));
        skills.insert(
            name.clone(),
            Skill {
                description,
                path: dir_path.join(&name).join(SKILL_FILE),
                manual_only: document.manual_only,
            },
        );
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with(['.', '-'])
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Confirm `dir` contains an entry whose exact byte name matches `target`,
/// enforcing case sensitivity on case-insensitive filesystems (e.g. macOS APFS).
#[cfg(windows)]
fn has_exact_entry(dir: &File, target: &str) -> bool {
    crate::windows::path(dir)
        .and_then(std::fs::read_dir)
        .is_ok_and(|entries| {
            entries
                .take(MAX_DIR_ENTRIES)
                .flatten()
                .any(|e| e.file_name() == target)
        })
}
#[cfg(unix)]
fn has_exact_entry(dir: &File, target: &str) -> bool {
    let Ok(entries) = Dir::read_from(dir) else {
        return false;
    };
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DIR_ENTRIES {
            break;
        }
        let Ok(entry) = entry else {
            break;
        };
        if entry.file_name().to_bytes() == target.as_bytes() {
            return true;
        }
    }
    false
}

fn open_dir(path: &Path) -> Option<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let fd = platform_fs::open(path, flags, Mode::empty()).ok()?;
    Some(File::from(fd))
}

fn open_child_dir(parent: &File, name: &str) -> Option<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = platform_fs::openat(parent, name, flags, Mode::empty()).ok()?;
    Some(File::from(fd))
}

fn open_below(base: &Path, components: &[&str]) -> Option<File> {
    let mut dir = open_dir(base)?;
    for component in components {
        dir = open_child_dir(&dir, component)?;
    }
    Some(dir)
}

fn root_path(components: &[&str]) -> PathBuf {
    components
        .iter()
        .fold(PathBuf::new(), |path, part| path.join(part))
}

/// Reopen a discovered skill by walking below its trusted base root. Every
/// component below the root is opened with `NOFOLLOW`, so replacing any
/// ancestor or the skill directory after discovery cannot redirect the load.
fn open_skill_dir(path: &Path) -> Result<File, String> {
    if path.file_name().and_then(|name| name.to_str()) != Some(SKILL_FILE) {
        return Err("invalid skill path".to_owned());
    }
    let skill_dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| "invalid skill path".to_owned())?;
    let name = skill_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "invalid skill path".to_owned())?;
    let parent = skill_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for components in PROJECT_ROOTS.iter().chain(HOME_ROOTS).copied() {
        if !parent.ends_with(root_path(components)) {
            continue;
        }
        let anchor = parent
            .ancestors()
            .nth(components.len())
            .filter(|anchor| !anchor.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = open_below(anchor, components)
            .ok_or_else(|| "cannot open skill directory".to_owned())?;
        return open_child_dir(&dir, name).ok_or_else(|| "cannot open skill directory".to_owned());
    }
    Err("invalid skill path".to_owned())
}

fn read_file(dir: &File, name: &str) -> Result<String, String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd =
        platform_fs::openat(dir, name, flags, Mode::empty()).map_err(|error| error.to_string())?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if !single!(meta, file) {
        return Err("multiple hard links".to_owned());
    }
    if meta.len() > MAX_SKILL_BYTES as u64 {
        return Err(format!(
            "file is too large (exceeds {MAX_SKILL_BYTES} bytes)"
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take((MAX_SKILL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_SKILL_BYTES {
        return Err(format!(
            "file is too large (exceeds {MAX_SKILL_BYTES} bytes)"
        ));
    }
    if bytes.is_empty() {
        return Err("empty file".to_owned());
    }
    if bytes.contains(&0) {
        return Err("binary file".to_owned());
    }
    let text = String::from_utf8(bytes).map_err(|_| "binary file".to_owned())?;
    if text.trim().is_empty() {
        return Err("empty file".to_owned());
    }
    Ok(text)
}

struct Document<'a> {
    description: Option<String>,
    manual_only: bool,
    body: &'a str,
}

fn parse_document(text: &str) -> Document<'_> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some((frontmatter, body)) = split_frontmatter(text) else {
        return Document {
            description: None,
            manual_only: false,
            body: text,
        };
    };
    let (description, manual_only) = parse_metadata(frontmatter);
    Document {
        description,
        manual_only,
        body,
    }
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return None;
    }
    let start = first.len();
    let mut position = start;
    for line in lines {
        let marker = line.trim_end_matches(['\r', '\n']).trim_end();
        if marker == "---" || marker == "..." {
            return Some((&text[start..position], &text[position + line.len()..]));
        }
        position += line.len();
    }
    None
}

fn parse_metadata(frontmatter: &str) -> (Option<String>, bool) {
    let lines: Vec<&str> = frontmatter.lines().collect();
    let (mut description, mut manual_only) = (None, false);
    let mut index = 0;
    while index < lines.len() {
        let Some((key, rest)) = top_level_key(lines[index]) else {
            index += 1;
            continue;
        };
        if key != "description" && key != "disable-model-invocation" {
            index += 1;
            continue;
        }
        let (value, next) = scalar(&lines, index, rest);
        match key {
            "description" if description.is_none() => {
                let cleaned = clean_description(&value);
                if !cleaned.is_empty() {
                    description = Some(cleaned);
                }
            }
            "disable-model-invocation" => manual_only = truthy(&value),
            _ => {}
        }
        index = next.max(index + 1);
    }
    (description, manual_only)
}

fn top_level_key(line: &str) -> Option<(&str, &str)> {
    if line.is_empty() || line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let (key, rest) = line.split_once(':')?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key.trim(), rest))
}

fn scalar(lines: &[&str], index: usize, rest: &str) -> (String, usize) {
    let value = rest.trim();
    let block = matches!(value.chars().next(), Some('|' | '>'))
        && value[1..].chars().all(|ch| {
            ch.is_ascii_digit() || matches!(ch, '-' | '+') || ch.is_whitespace() || ch == '#'
        });
    if value.is_empty() || block {
        return indented(lines, index + 1);
    }
    if value.starts_with('"') {
        let parsed =
            serde_json::from_str(value).unwrap_or_else(|_| value.trim_matches('"').to_owned());
        return (parsed, index + 1);
    }
    if let Some(inner) = value.strip_prefix('\'') {
        let inner = inner.rsplit_once('\'').map_or(inner, |(inner, _)| inner);
        return (inner.replace("''", "'"), index + 1);
    }
    (strip_comment(value).trim().to_owned(), index + 1)
}

fn indented(lines: &[&str], start: usize) -> (String, usize) {
    let mut parts = Vec::new();
    let mut index = start;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            parts.push("");
        } else if line.starts_with([' ', '\t']) {
            parts.push(line.trim());
        } else {
            break;
        }
        index += 1;
    }
    (parts.join("\n"), index)
}

fn strip_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] == b'#' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) {
            return &value[..index];
        }
    }
    value
}

fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

fn clean_description(raw: &str) -> String {
    let text: String = raw
        .chars()
        .filter(|ch| !ch.is_control() || ch.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().count() <= MAX_DESCRIPTION_CHARS {
        text
    } else {
        text.chars()
            .take(MAX_DESCRIPTION_CHARS)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }
}

fn fallback_description(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("```") && !matches!(*line, "---" | "...")
        })
        .map(|line| line.trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
        .map(clean_description)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::windows::symlink;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "nexi-skills-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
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

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn skill(base: &Path, relative: &str, name: &str, content: &str) -> PathBuf {
        let path = base.join(relative).join(name).join(SKILL_FILE);
        write(&path, content.as_bytes());
        path
    }

    fn desc(content: &str) -> String {
        format!("---\ndescription: {content}\n---\nbody\n")
    }

    #[test]
    fn conflicting_roots_follow_precedence_and_remove_in_order() {
        let root = TempDir::new();
        let home = TempDir::new();
        let levels = [
            (root.path(), ".nexi-agent/skills", "project nexi skills"),
            (root.path(), ".nexi-agent", "project nexi direct"),
            (root.path(), ".agents/skills", "project agents skills"),
            (root.path(), ".agents", "project agents direct"),
            (home.path(), ".nexi-agent/skills", "home nexi skills"),
            (home.path(), ".agents/skills", "home agents skills"),
            (home.path(), ".nexi-agent/builtin-skills", "builtin"),
        ];
        for &(base, relative, description) in &levels {
            skill(base, relative, "shared", &desc(description));
        }
        for &(base, relative, expected) in &levels {
            let found = discover_with_home(root.path(), Some(home.path()));
            assert_eq!(found["shared"].description, expected);
            assert_eq!(
                found["shared"].path,
                base.join(relative).join("shared").join(SKILL_FILE)
            );
            fs::remove_dir_all(base.join(relative).join("shared")).unwrap();
        }
        assert!(!discover_with_home(root.path(), Some(home.path())).contains_key("shared"));
    }

    #[test]
    fn discovers_unique_skills_from_every_root() {
        let root = TempDir::new();
        let home = TempDir::new();
        let locations = [
            (root.path(), ".nexi-agent/skills", "proj-nexi-skills"),
            (root.path(), ".nexi-agent", "proj-nexi-direct"),
            (root.path(), ".agents/skills", "proj-agents-skills"),
            (root.path(), ".agents", "proj-agents-direct"),
            (home.path(), ".nexi-agent/skills", "home-nexi-skills"),
            (home.path(), ".agents/skills", "home-agents-skills"),
            (home.path(), ".nexi-agent/builtin-skills", "builtin-skill"),
        ];
        for &(base, relative, name) in &locations {
            skill(base, relative, name, &desc(name));
        }
        let found = discover_with_home(root.path(), Some(home.path()));
        assert_eq!(found.len(), locations.len());
        for &(_, relative, name) in &locations {
            assert_eq!(found[name].description, name);
            assert!(
                found[name]
                    .path
                    .ends_with(relative.to_owned() + "/" + name + "/" + SKILL_FILE)
            );
        }
    }

    #[test]
    fn canonical_skills_directory_wins_over_direct_project_directory() {
        for (base, canonical) in [
            (".agents", ".agents/skills"),
            (".nexi-agent", ".nexi-agent/skills"),
        ] {
            let root = TempDir::new();
            skill(root.path(), canonical, "same", &desc("skills"));
            skill(root.path(), base, "same", &desc("direct"));
            let found = discover_with_home(root.path(), None);
            assert_eq!(found["same"].description, "skills");
        }
    }

    #[test]
    fn duplicate_roots_when_project_is_home_are_scanned_once() {
        let root = TempDir::new();
        skill(root.path(), ".agents/skills", "same", &desc("same"));
        let found = discover_with_home(root.path(), Some(root.path()));
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn parses_common_metadata_forms() {
        let root = TempDir::new();
        let cases = [
            (
                "plain",
                "---\ndescription: A plain: value\n---\nbody\n",
                "A plain: value",
            ),
            (
                "double",
                "---\ndescription: \"Line\\nTwo \\\"quoted\\\"\"\n---\nbody\n",
                "Line Two \"quoted\"",
            ),
            (
                "single",
                "---\ndescription: 'It''s fine'\n---\nbody\n",
                "It's fine",
            ),
            (
                "comment",
                "---\ndescription: Visible # hidden\n---\nbody\n",
                "Visible",
            ),
            (
                "hash",
                "---\ndescription: C# and F#\n---\nbody\n",
                "C# and F#",
            ),
            (
                "folded",
                "---\ndescription: >-\n  First line\n  second line\n---\nbody\n",
                "First line second line",
            ),
            (
                "literal",
                "---\ndescription: |\n  First line\n  second line\n---\nbody\n",
                "First line second line",
            ),
            (
                "next-line",
                "---\ndescription:\n  indented value\n---\nbody\n",
                "indented value",
            ),
            (
                "crlf",
                "---\r\ndescription: windows\r\n---\r\nbody\r\n",
                "windows",
            ),
            ("bom", "\u{feff}---\ndescription: bom\n---\nbody\n", "bom"),
        ];
        for (name, content, expected) in cases {
            skill(root.path(), ".agents/skills", name, content);
            let found = discover_with_home(root.path(), None);
            assert_eq!(found[name].description, expected, "case {name}");
        }
    }

    #[test]
    fn disable_model_invocation_sets_manual_only() {
        let root = TempDir::new();
        skill(
            root.path(),
            ".agents/skills",
            "manual",
            "---\ndescription: manual\ndisable-model-invocation: true\n---\nbody\n",
        );
        skill(
            root.path(),
            ".agents/skills",
            "automatic",
            "---\ndescription: auto\ndisable-model-invocation: false\n---\nbody\n",
        );
        let found = discover_with_home(root.path(), None);
        assert!(found["manual"].manual_only);
        assert!(!found["automatic"].manual_only);
    }

    #[test]
    fn body_fallback_and_bad_metadata_are_tolerated() {
        let root = TempDir::new();
        skill(
            root.path(),
            ".agents/skills",
            "heading",
            "# Heading\n\nBody.\n",
        );
        skill(
            root.path(),
            ".agents/skills",
            "unclosed",
            "---\ndescription: open\nbody\n",
        );
        skill(
            root.path(),
            ".agents/skills",
            "empty-description",
            "---\ndescription: \"\"\n---\nFallback\n",
        );
        let found = discover_with_home(root.path(), None);
        assert_eq!(found["heading"].description, "Heading");
        assert_eq!(found["unclosed"].description, "description: open");
        assert_eq!(found["empty-description"].description, "Fallback");
    }

    #[test]
    fn descriptions_are_cleaned_and_bounded() {
        let root = TempDir::new();
        skill(
            root.path(),
            ".agents/skills",
            "cleaned",
            "---\ndescription: \"  a\\t b\\n c \\u001b[31mred  \"\n---\nbody\n",
        );
        let long = "x".repeat(MAX_DESCRIPTION_CHARS + 50);
        skill(root.path(), ".agents/skills", "long", &desc(&long));
        let found = discover_with_home(root.path(), None);
        assert_eq!(found["cleaned"].description, "a b c [31mred");
        assert_eq!(found["long"].description, "x".repeat(MAX_DESCRIPTION_CHARS));
    }

    #[test]
    fn ignores_invalid_layouts_and_names() {
        let root = TempDir::new();
        let base = root.path().join(".agents/skills");
        skill(root.path(), ".agents/skills", "valid", "Body\n");
        write(&base.join("loose-file"), b"Body\n");
        fs::create_dir_all(base.join("missing-file")).unwrap();
        write(&base.join("wrong-case/skill.md"), b"Body\n");
        skill(root.path(), ".agents/skills/nested", "inner", "Body\n");
        for name in [".hidden", "-leading", "trailing-", "has space", "dots.name"] {
            skill(root.path(), ".agents/skills", name, "Body\n");
        }
        skill(
            root.path(),
            ".agents/skills",
            &"a".repeat(MAX_NAME_BYTES + 1),
            "Body\n",
        );
        let found = discover_with_home(root.path(), None);
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(names, ["valid"]);
    }

    #[test]
    fn ignores_symlinks_and_unsafe_parents() {
        let root = TempDir::new();
        let home = TempDir::new();
        let outside = TempDir::new();
        let outside_file = outside.path().join(SKILL_FILE);
        write(&outside_file, b"---\ndescription: outside\n---\nbody\n");
        let skills = root.path().join(".agents/skills");
        fs::create_dir_all(&skills).unwrap();
        symlink(outside.path(), skills.join("linked-dir")).unwrap();
        fs::create_dir_all(skills.join("linked-file")).unwrap();
        symlink(&outside_file, skills.join("linked-file/SKILL.md")).unwrap();
        symlink(outside.path(), root.path().join(".nexi-agent")).unwrap();
        symlink(outside.path(), home.path().join(".agents")).unwrap();
        assert!(discover_with_home(root.path(), Some(home.path())).is_empty());
    }

    #[test]
    fn ignores_empty_binary_oversized_hardlinked_and_metadata_only_files() {
        let root = TempDir::new();
        let base = root.path().join(".agents/skills");
        skill(&base, "", "empty", "");
        skill(&base, "", "whitespace", " \n\t");
        skill(&base, "", "metadata-only", "---\ndescription: meta\n---\n");
        write(&base.join("with-nul/SKILL.md"), b"abc\0def");
        write(&base.join("binary/SKILL.md"), &[0xff, 0xfe, 0xfd]);
        skill(&base, "", "oversized", &"x".repeat(MAX_SKILL_BYTES + 1));
        let target = root.path().join("target.md");
        write(&target, b"Body\n");
        fs::create_dir_all(base.join("hard")).unwrap();
        fs::hard_link(&target, base.join("hard/SKILL.md")).unwrap();
        skill(&base, "", "ok", "Body\n");
        let found = discover_with_home(root.path(), None);
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(names, ["ok"]);
    }

    #[test]
    fn load_includes_base_directory_and_strips_frontmatter() {
        let root = TempDir::new();
        let path = skill(
            root.path(),
            ".agents/skills",
            "loader",
            "---\nname: loader\ndescription: Load me\ndisable-model-invocation: true\n---\n\n# Instructions\n\nUse `scripts/run.sh`.\n",
        );
        let found = discover_with_home(root.path(), None);
        let loaded = found["loader"].load().unwrap();
        let parent: PathBuf = path.parent().unwrap().components().collect();
        let base = parent.display();
        assert_eq!(
            loaded,
            format!(
                "Base directory for this skill: {base}\n\n# Instructions\n\nUse `scripts/run.sh`."
            )
        );
        assert!(!loaded.contains("description: Load me"));
    }

    #[test]
    fn load_reports_empty_binary_oversized_symlink_and_missing_files() {
        let root = TempDir::new();
        let cases: [(&str, &[u8]); 3] =
            [("empty", b""), ("binary", b"\xff\xfe"), ("oversized", &[])];
        let base = root.path().join(".nexi-agent/skills");
        for (name, bytes) in cases {
            let path = base.join(name).join(SKILL_FILE);
            if name == "oversized" {
                write(&path, &vec![b'x'; MAX_SKILL_BYTES + 1]);
            } else {
                write(&path, bytes);
            }
            let error = Skill {
                description: String::new(),
                path,
                manual_only: false,
            }
            .load()
            .unwrap_err();
            match name {
                "empty" => assert!(error.contains("empty"), "{error}"),
                "binary" => assert!(error.contains("binary"), "{error}"),
                _ => assert!(error.contains("too large"), "{error}"),
            }
        }
        let metadata_only = base.join("metadata-only").join(SKILL_FILE);
        write(&metadata_only, b"---\ndescription: meta\n---\n");
        let error = Skill {
            description: String::new(),
            path: metadata_only,
            manual_only: false,
        }
        .load()
        .unwrap_err();
        assert!(error.contains("no instructions"), "{error}");
        let target = root.path().join("target.md");
        write(&target, b"body\n");
        let link = base.join("link").join(SKILL_FILE);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();
        let error = Skill {
            description: String::new(),
            path: link,
            manual_only: false,
        }
        .load()
        .unwrap_err();
        assert!(
            error.contains("Too many levels") || error.contains("symbolic"),
            "{error}"
        );
        let hardlink = base.join("hardlink").join(SKILL_FILE);
        fs::create_dir_all(hardlink.parent().unwrap()).unwrap();
        fs::hard_link(&target, &hardlink).unwrap();
        let error = Skill {
            description: String::new(),
            path: hardlink,
            manual_only: false,
        }
        .load()
        .unwrap_err();
        assert!(error.contains("hard link"), "{error}");
        let missing = Skill {
            description: String::new(),
            path: base.join("missing").join(SKILL_FILE),
            manual_only: false,
        };
        assert!(missing.load().is_err());
    }

    #[test]
    #[cfg(unix)]
    fn ignores_fifos_without_blocking() {
        let root = TempDir::new();
        let base = root.path().join(".agents/skills");
        fs::create_dir_all(base.join("pipe")).unwrap();
        let fifo = base.join("pipe").join(SKILL_FILE);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed: {status}");
        assert!(discover_with_home(root.path(), None).is_empty());
        let error = Skill {
            description: String::new(),
            path: base.join("pipe").join(SKILL_FILE),
            manual_only: false,
        }
        .load()
        .unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn load_rejects_parent_replaced_by_symlink() {
        let root = TempDir::new();
        let outside = TempDir::new();
        skill(root.path(), ".agents/skills", "swap", &desc("inside"));
        let skill = discover_with_home(root.path(), None)["swap"].clone();
        let dir = root.path().join(".agents/skills/swap");
        fs::rename(&dir, root.path().join("moved")).unwrap();
        write(&outside.path().join(SKILL_FILE), b"outside");
        symlink(outside.path(), &dir).unwrap();
        assert!(skill.load().is_err());
    }

    #[test]
    fn load_rejects_ancestor_replaced_by_symlink_after_discovery() {
        for relative in [
            ".nexi-agent/skills",
            ".nexi-agent",
            ".agents/skills",
            ".agents",
        ] {
            let root = TempDir::new();
            let outside = TempDir::new();
            skill(root.path(), relative, "swap", &desc("inside"));
            let discovered = discover_with_home(root.path(), None)["swap"].clone();
            let ancestor = root.path().join(relative);
            fs::remove_dir_all(&ancestor).unwrap();
            skill(outside.path(), "", "swap", &desc("outside"));
            symlink(outside.path(), &ancestor).unwrap();
            assert!(discovered.load().is_err(), "relative {relative}");
        }
    }

    #[test]
    fn scan_bounds_cap_entries_and_skills() {
        let root = TempDir::new();
        let base = root.path().join(".agents/skills");
        skill(root.path(), ".agents/skills", "valid", "Body\n");
        for index in 0..MAX_DIR_ENTRIES {
            write(&base.join(format!("entry-{index}")), b"");
        }
        assert!(discover_with_home(root.path(), None).is_empty());

        let root = TempDir::new();
        for index in 0..(MAX_SKILLS + 10) {
            skill(
                root.path(),
                ".agents/skills",
                &format!("skill-{index:03}"),
                "Body\n",
            );
        }
        let found = discover_with_home(root.path(), None);
        assert_eq!(found.len(), MAX_SKILLS);
        assert!(found.contains_key("skill-000"));
        assert!(!found.contains_key(&format!("skill-{MAX_SKILLS:03}")));
    }

    #[test]
    fn skill_changes_report_sorted_names_and_format_notices() {
        let file = |name: &str, manual_only: bool| Skill {
            description: format!("secret instructions for {name}"),
            path: PathBuf::from(format!("/tmp/{name}/SKILL.md")),
            manual_only,
        };
        let map = |entries: &[(&str, Skill)]| -> BTreeMap<String, Skill> {
            entries
                .iter()
                .map(|(name, skill)| ((*name).to_owned(), skill.clone()))
                .collect()
        };
        let before = map(&[
            ("gone", file("gone", false)),
            ("keep", file("keep", false)),
            ("moved", file("moved", false)),
        ]);
        let after = map(&[
            ("alpha", file("alpha", false)),
            ("beta", file("beta", false)),
            ("keep", file("keep", false)),
            (
                "moved",
                Skill {
                    path: PathBuf::from("/tmp/promoted/moved/SKILL.md"),
                    ..file("moved", false)
                },
            ),
        ]);
        let changes = SkillChanges::between(&before, &after, false);
        assert_eq!(changes.added, ["alpha", "beta"]);
        assert_eq!(changes.removed, ["gone"]);
        assert!(!changes.is_empty());
        assert_eq!(
            changes.chat_text(),
            "Skills added: /alpha, /beta\nSkill removed: /gone"
        );
        let model = changes.model_text();
        assert_eq!(
            model,
            "<skill_catalog_update>\n{\"added\":[\"alpha\",\"beta\"],\"removed\":[\"gone\"]}\n</skill_catalog_update>"
        );
        assert!(!model.contains("secret"));
        assert!(!model.contains("/alpha"));

        let single = SkillChanges {
            added: vec!["foo".to_owned()],
            removed: Vec::new(),
        };
        assert_eq!(single.chat_text(), "Skill added: /foo");
        assert_eq!(
            single.model_text(),
            "<skill_catalog_update>\n{\"added\":[\"foo\"],\"removed\":[]}\n</skill_catalog_update>"
        );
        let empty = SkillChanges::default();
        assert!(empty.is_empty());
        assert_eq!(empty.chat_text(), "");
        assert_eq!(empty.model_text(), "");
    }

    #[test]
    fn skill_changes_model_only_filters_manual_skills() {
        let skill = |manual_only: bool| Skill {
            description: String::new(),
            path: PathBuf::from("/tmp/SKILL.md"),
            manual_only,
        };
        let map = |entries: &[(&str, bool)]| -> BTreeMap<String, Skill> {
            entries
                .iter()
                .map(|(name, manual)| ((*name).to_owned(), skill(*manual)))
                .collect()
        };
        let before = map(&[("visible", false), ("turned", true), ("hidden-old", true)]);
        let after = map(&[
            ("visible", false),
            ("turned", false),
            ("hidden-new", true),
            ("public-new", false),
        ]);
        let all = SkillChanges::between(&before, &after, false);
        assert_eq!(all.added, ["hidden-new", "public-new"]);
        assert_eq!(all.removed, ["hidden-old"]);
        let model = SkillChanges::between(&before, &after, true);
        assert_eq!(model.added, ["public-new", "turned"]);
        assert!(model.removed.is_empty());
        assert_eq!(model.chat_text(), "Skills added: /public-new, /turned");
        assert_eq!(
            model.model_text(),
            "<skill_catalog_update>\n{\"added\":[\"public-new\",\"turned\"],\"removed\":[]}\n</skill_catalog_update>"
        );
    }

    #[test]
    fn fingerprint_detects_skill_changes_without_reading_bodies() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let empty_fp = fingerprint_with_home(root.path(), Some(home.path()));
        assert_eq!(
            empty_fp,
            fingerprint_with_home(root.path(), Some(home.path()))
        );

        let skill_dir = root.path().join(".nexi-agent/skills/alpha");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let after_dir_fp = fingerprint_with_home(root.path(), Some(home.path()));
        assert_ne!(empty_fp, after_dir_fp);

        std::fs::write(skill_dir.join("SKILL.md"), "description: Alpha\n\nBody").unwrap();
        let after_file_fp = fingerprint_with_home(root.path(), Some(home.path()));
        assert_ne!(after_dir_fp, after_file_fp);
        assert_eq!(
            after_file_fp,
            fingerprint_with_home(root.path(), Some(home.path()))
        );

        std::fs::remove_dir_all(&skill_dir).unwrap();
        let after_remove_fp = fingerprint_with_home(root.path(), Some(home.path()));
        assert_ne!(after_file_fp, after_remove_fp);
    }
}
