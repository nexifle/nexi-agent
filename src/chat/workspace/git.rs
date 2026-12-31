use crate::platform::NoFollow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DIFF_BYTES: u64 = 1024 * 1024;
const STATS_BYTES: u64 = 4 * DIFF_BYTES;
const STATS_READS: usize = 32;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stats {
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub partial: bool,
    pub unknown: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub path: OsString,
    pub state: char,
    pub untracked: bool,
    pub stats: Stats,
    pub untracked_stamp: Option<FileStamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn new(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                size: metadata.len(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                device: 0,
                inode: metadata.creation_time(),
                size: metadata.len(),
                modified: (metadata.last_write_time() as i64, 0),
                changed: (metadata.file_attributes().into(), 0),
            }
        }
    }
}

#[derive(Default)]
pub(super) struct UntrackedStats {
    root: PathBuf,
    entries: BTreeMap<OsString, (FileStamp, Stats)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    Header,
    Count,
    Files,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub project: String,
    pub branch: Option<String>,
    pub root: Option<PathBuf>,
    pub files: Vec<ChangedFile>,
    pub file_count: Option<usize>,
    pub files_loaded: bool,
    pub error: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diff {
    pub text: String,
    pub truncated: bool,
}

fn command(dir: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("--no-pager")
        .arg("--literal-pathspecs")
        .args(["-c", "core.fsmonitor=false"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    git
}

fn git(dir: &Path, arguments: &[&str]) -> Option<Vec<u8>> {
    let output = command(dir).args(arguments).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn line(output: &[u8]) -> &[u8] {
    output.strip_suffix(b"\n").unwrap_or(output)
}

pub(super) fn project(dir: &Path) -> String {
    dir.file_name()
        .unwrap_or(dir.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn validated_path(bytes: &[u8]) -> Option<OsString> {
    #[cfg(unix)]
    let path = Path::new(OsStr::from_bytes(bytes));
    #[cfg(windows)]
    let path = Path::new(std::str::from_utf8(bytes).ok()?);
    path.components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
        .then(|| path.as_os_str().to_owned())
}

fn working_tree_status(output: &[u8]) -> Vec<ChangedFile> {
    output
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            if entry.get(2) != Some(&b' ') {
                return None;
            }
            let untracked = entry.starts_with(b"??");
            let state = match (entry[0], entry[1]) {
                (b'U', _) | (_, b'U') | (b'D', b'D') | (b'A', b'A') => 'U',
                _ if untracked => 'A',
                (b'A', _) => 'A',
                (_, b'D') | (b'D', b' ') => 'D',
                (b'T', _) | (_, b'T') => 'T',
                _ => 'M',
            };
            Some(ChangedFile {
                path: validated_path(&entry[3..])?,
                state,
                untracked,
                stats: Stats::default(),
                untracked_stamp: None,
            })
        })
        .collect()
}

fn numstat(output: &[u8]) -> BTreeMap<&[u8], Stats> {
    output
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let mut fields = entry.splitn(3, |&byte| byte == b'\t');
            let added = fields.next()?;
            let removed = fields.next()?;
            let path = fields.next()?;
            let count = |value| std::str::from_utf8(value).ok()?.parse::<usize>().ok();
            let stats = if added == b"-" && removed == b"-" {
                Stats {
                    binary: true,
                    ..Stats::default()
                }
            } else {
                Stats {
                    added: count(added)?,
                    removed: count(removed)?,
                    ..Stats::default()
                }
            };
            Some((path, stats))
        })
        .collect()
}

fn base(root: &Path) -> Option<String> {
    git(root, &["rev-parse", "--verify", "HEAD"])
        .or_else(|| git(root, &["hash-object", "-t", "tree", "/dev/null"]))
        .and_then(|output| String::from_utf8(line(&output).to_vec()).ok())
}

fn tracked_diff(root: &Path, base: &str) -> Command {
    let mut git = command(root);
    git.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
    ]);
    if base.is_empty() {
        git.arg("--cached");
    }
    git
}

fn untracked_contents(root: &Path, path: &OsStr) -> io::Result<Option<Vec<u8>>> {
    let path = root.join(path);
    let kind = path.symlink_metadata()?.file_type();
    if kind.is_symlink() {
        return Ok(Some(
            path.read_link()?.into_os_string().into_encoded_bytes(),
        ));
    }
    if !kind.is_file() {
        return Ok(None);
    }
    let file = File::options().read(true).no_follow().open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut contents = Vec::new();
    file.take(DIFF_BYTES + 1).read_to_end(&mut contents)?;
    Ok(Some(contents))
}

pub(super) fn snapshot(dir: &Path, refresh: Refresh, cache: &mut UntrackedStats) -> Snapshot {
    let Some(root) = git(dir, &["rev-parse", "--show-toplevel"]) else {
        return Snapshot {
            project: project(dir),
            branch: None,
            root: None,
            files: Vec::new(),
            file_count: None,
            files_loaded: refresh == Refresh::Files,
            error: false,
        };
    };
    #[cfg(unix)]
    let root = PathBuf::from(OsString::from_vec(line(&root).to_vec()));
    #[cfg(windows)]
    let root = PathBuf::from(String::from_utf8_lossy(line(&root)).as_ref());
    let branch = git(&root, &["symbolic-ref", "--short", "HEAD"])
        .or_else(|| git(&root, &["rev-parse", "--short", "HEAD"]))
        .map(|output| String::from_utf8_lossy(line(&output)).into_owned());
    let mut snapshot = Snapshot {
        project: project(&root),
        branch,
        root: Some(root.clone()),
        files: Vec::new(),
        file_count: None,
        files_loaded: refresh == Refresh::Files,
        error: false,
    };
    if refresh == Refresh::Header {
        return snapshot;
    }
    let Some(status) = git(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    ) else {
        snapshot.error = true;
        return snapshot;
    };
    snapshot.file_count = Some(status.iter().filter(|&&byte| byte == 0).count());
    if refresh == Refresh::Count {
        return snapshot;
    }
    snapshot.files = working_tree_status(&status);
    if snapshot.files.iter().any(|file| !file.untracked) {
        snapshot.error = !load_tracked_stats(&root, &mut snapshot.files);
    }
    cache.load(&root, &mut snapshot.files);
    snapshot
}

fn load_tracked_stats(root: &Path, files: &mut [ChangedFile]) -> bool {
    let base = base(root).unwrap_or_default();
    let mut diff = tracked_diff(root, &base);
    diff.args(["--numstat", "-z"]);
    if !base.is_empty() {
        diff.arg(base);
    }
    let output = diff
        .arg("--")
        .output()
        .ok()
        .filter(|out| out.status.success());
    let counts = output
        .as_ref()
        .map_or_else(BTreeMap::new, |output| numstat(&output.stdout));
    for file in files.iter_mut().filter(|file| !file.untracked) {
        if let Some(stats) = counts.get(file.path.as_encoded_bytes()) {
            file.stats = *stats;
        }
    }
    output.is_some()
}

impl UntrackedStats {
    fn load(&mut self, root: &Path, files: &mut [ChangedFile]) {
        if self.root != root {
            self.entries.clear();
            self.root = root.to_path_buf();
        }
        let mut entries = BTreeMap::new();
        let mut bytes_left = STATS_BYTES;
        let mut reads_left = STATS_READS;
        for file in files.iter_mut().filter(|file| file.untracked) {
            file.stats.unknown = true;
            let Ok(metadata) = root.join(&file.path).symlink_metadata() else {
                continue;
            };
            let stamp = FileStamp::new(&metadata);
            file.untracked_stamp = Some(stamp);
            let stats = if let Some((_, stats)) = self
                .entries
                .get(&file.path)
                .filter(|(old, _)| *old == stamp)
            {
                *stats
            } else if metadata.is_file() && stamp.size > DIFF_BYTES {
                Stats {
                    partial: true,
                    ..Stats::default()
                }
            } else if reads_left > 0 && bytes_left > 0 && bytes_left >= stamp.size {
                reads_left -= 1;
                let Ok(Some(contents)) = untracked_contents(root, &file.path) else {
                    continue;
                };
                bytes_left = bytes_left.saturating_sub(contents.len() as u64);
                let binary = contents.contains(&0);
                let partial = contents.len() as u64 > DIFF_BYTES;
                Stats {
                    added: if binary || partial {
                        0
                    } else {
                        contents.split_inclusive(|&byte| byte == b'\n').count()
                    },
                    binary,
                    partial,
                    ..Stats::default()
                }
            } else {
                continue;
            };
            file.stats = stats;
            entries.insert(file.path.clone(), (stamp, stats));
        }
        self.entries = entries;
    }
}

pub(super) fn diff(root: &Path, path: &OsStr, untracked: bool) -> Option<Diff> {
    if untracked {
        let contents = untracked_contents(root, path).ok()??;
        if contents.contains(&0) {
            return Some(Diff {
                text: "Binary file".into(),
                truncated: false,
            });
        }
        let truncated = contents.len() as u64 > DIFF_BYTES;
        let contents =
            String::from_utf8_lossy(&contents[..contents.len().min(DIFF_BYTES as usize)]);
        let mut text = String::new();
        if !contents.is_empty() {
            text = format!("@@ -0,0 +1,{} @@", contents.lines().count());
            for line in contents.lines() {
                text.push_str("\n+");
                text.push_str(line);
            }
        }
        return Some(Diff { text, truncated });
    }
    let base = base(root).unwrap_or_default();
    let output = |mut git: Command| -> Option<Diff> {
        git.arg("--").arg(path).stdout(Stdio::piped());
        let mut child = git.spawn().ok()?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()?
            .take(DIFF_BYTES + 1)
            .read_to_end(&mut bytes);
        let truncated = bytes.len() as u64 > DIFF_BYTES;
        if truncated || read.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().ok()?;
        read.ok()?;
        if !status.success() && !truncated {
            return None;
        }
        bytes.truncate(DIFF_BYTES as usize);
        Some(Diff {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
        })
    };
    let mut git = tracked_diff(root, &base);
    if !base.is_empty() {
        git.arg(base);
    }
    let diff = output(git)?;
    if !diff.text.is_empty() {
        return Some(diff);
    }
    // A staged change can be reversed in the working tree. Retain its
    // staged patch when the combined diff has no hunks.
    output(tracked_diff(root, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn nul_delimited_paths_keep_tabs_newlines_and_invalid_utf8() {
        let files = working_tree_status(b" M a\tb\n.txt\x00?? -n\xff\x00");
        assert_eq!(files[0].path.as_bytes(), b"a\tb\n.txt");
        assert_eq!(files[1].path.as_bytes(), b"-n\xff");
        assert_eq!(
            numstat(b"1\t2\ta\tb\n.txt\x00")[&b"a\tb\n.txt"[..]].removed,
            2
        );
    }

    #[test]
    fn compares_real_staged_unstaged_and_untracked_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| assert!(git(root, args).is_some());
        run(&["init", "-b", "workspace-test"]);
        std::fs::write(root.join("tracked"), "old\n").unwrap();
        run(&["add", "tracked"]);
        let mut cache = UntrackedStats::default();
        let initial = snapshot(root, Refresh::Files, &mut cache);
        assert_eq!(initial.branch.as_deref(), Some("workspace-test"));
        assert_eq!(initial.files[0].stats.added, 1);
        run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "Initial",
        ]);
        std::fs::write(root.join("tracked"), "old\nstaged\n").unwrap();
        run(&["add", "tracked"]);
        std::fs::write(root.join("tracked"), "old\nstaged\nworking\n").unwrap();
        std::fs::write(
            root.join(if cfg!(windows) {
                "bonus file"
            } else {
                ":bonus\tfile"
            }),
            "first\nlast",
        )
        .unwrap();

        let header = snapshot(root, Refresh::Header, &mut cache);
        assert_eq!(header.branch.as_deref(), Some("workspace-test"));
        assert_eq!(header.file_count, None);
        assert!(header.files.is_empty());
        assert!(cache.entries.is_empty());
        let counts = snapshot(root, Refresh::Count, &mut cache);
        assert_eq!(counts.file_count, Some(2));
        assert!(counts.files.is_empty());
        assert!(cache.entries.is_empty());

        let snapshot = snapshot(root, Refresh::Files, &mut cache);
        let changed = snapshot
            .files
            .iter()
            .find(|file| file.path == "tracked")
            .unwrap();
        assert_eq!((changed.stats.added, changed.stats.removed), (2, 0));
        let diff = diff(root, &changed.path, false).unwrap();
        assert!(diff.text.contains("+staged\n+working"));
        let untracked = snapshot.files.iter().find(|file| file.untracked).unwrap();
        assert_eq!(untracked.stats.added, 2);
        let patch = super::diff(root, &untracked.path, true).unwrap();
        assert!(patch.text.contains("+first\n+last"));
    }

    #[test]
    fn untracked_stats_have_a_read_budget_and_reuse_unchanged_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(git(root, &["init"]).is_some());
        for index in 0..=STATS_READS {
            std::fs::write(root.join(format!("{index:03}.txt")), "line\n").unwrap();
        }

        let mut cache = UntrackedStats::default();
        let first = snapshot(root, Refresh::Files, &mut cache);
        assert_eq!(first.file_count, Some(STATS_READS + 1));
        assert_eq!(cache.entries.len(), STATS_READS);
        assert!(first.files.last().unwrap().stats.unknown);
        let second = snapshot(root, Refresh::Files, &mut cache);
        assert_eq!(cache.entries.len(), STATS_READS + 1);
        assert!(second.files.iter().all(|file| file.stats.added == 1));

        std::fs::write(root.join("000.txt"), "two\nlines\n").unwrap();
        std::fs::remove_file(root.join("001.txt")).unwrap();
        let updated = snapshot(root, Refresh::Files, &mut cache);
        assert_eq!(updated.files[0].stats.added, 2);
        assert_ne!(
            updated.files[0].untracked_stamp,
            first.files[0].untracked_stamp
        );
        assert!(!cache.entries.contains_key(OsStr::new("001.txt")));
    }

    #[test]
    fn untracked_symlinks_show_the_link_without_reading_its_target() {
        let root = tempfile::tempdir().unwrap();
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(target.path(), "excluded file data").unwrap();
        let link = OsStr::new("link");
        crate::platform::symlink(target.path(), root.path().join(link)).unwrap();
        let patch = diff(root.path(), link, true).unwrap();
        assert!(
            patch
                .text
                .contains(&format!("+{}", target.path().display()))
        );
        assert!(!patch.text.contains("excluded file data"));
    }
}
