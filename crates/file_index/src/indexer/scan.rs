//! Lists the files and folders under a root. Inside a git repository the list
//! is what git shows: files from the index, untracked files no ignore rule
//! excludes, and git's folder rules. Outside a repository, and below a root
//! that is itself ignored, `.gitignore` files and a fixed set of folder names
//! decide. Ported from fx's `src/core/indexer/scan.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; paths are
//! `String`s, so a name that is not valid UTF-8 is skipped and marks the
//! listing incomplete; the worker pool starts its helpers at once instead of
//! after sixteen queued folders; `listImmediateFiles` is not ported.
//!
//! Symlinks are listed and never followed; submodules and nested repositories
//! are listed and never entered. Folders are read by a bounded pool of worker
//! threads, all joined before `scan` returns, and the output is sorted, so it
//! does not depend on scheduling unless the walk stops at the collection limit
//! (see `COLLECT_FACTOR`). A listing cut there is marked incomplete, and which
//! folders it holds can vary between runs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::config;
use super::git_index;
use super::ignore::{self, PatternList};
use super::layout;
use super::sources::{self, Chain, DirectoryList};
use super::tree::{self, Entry, FolderStamp, Kind, SourceStamp, Tree};

pub const DEFAULT_SKIPPED_NAMES: [&str; 8] = [
    ".git",
    ".zig-cache",
    "zig-out",
    "node_modules",
    ".next",
    "dist",
    "build",
    "coverage",
];

/// At most this many files are returned. Folder rows do not count; the
/// collection limit (`COLLECT_FACTOR`) bounds them.
pub const CANDIDATE_CAP: usize = 100_000;
pub const MAX_PATH_BYTES: usize = 2048;
pub const MAX_WORKERS: usize = 8;

/// Workers stop collecting past this many entries, so a huge tree cannot
/// exhaust memory. Below it, the cap keeps a sorted prefix. Past it, which
/// folders were read depends on thread timing, so the result is marked
/// incomplete with the cap reached.
pub const COLLECT_FACTOR: usize = 4;

pub struct Options<'a> {
    /// At most this many files are returned. Folder rows do not count.
    pub candidate_cap: usize,
    pub max_path_bytes: usize,
    /// Folder and file names skipped outside repositories and below an
    /// ignored root. Never applied inside a repository.
    pub skipped_names: &'a [&'a str],
    pub max_workers: usize,
    /// When the clock reaches this, the scan stops with `ScanError::Canceled`,
    /// as when its stop flag is raised.
    pub stop_at_ns: Option<i64>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            candidate_cap: CANDIDATE_CAP,
            max_path_bytes: MAX_PATH_BYTES,
            skipped_names: &DEFAULT_SKIPPED_NAMES,
            max_workers: MAX_WORKERS,
            stop_at_ns: None,
        }
    }
}

#[derive(Debug)]
pub struct ScanResult {
    pub tree: Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanError {
    OutOfMemory,
    Canceled,
    RootUnavailable,
}

struct SourceRequest {
    path: PathBuf,
    identity_only: bool,
    follow_symlinks: bool,
}

struct Rules {
    repository: bool,
    fold_case: bool,
    /// Worktree-relative path of the scan root: empty, or `a/b`.
    prefix: String,
    /// Worktree-relative paths of tracked files, of every folder above a
    /// tracked path, and of gitlinks.
    tracked_files: HashSet<String>,
    tracked_dirs: HashSet<String>,
    gitlinks: HashSet<String>,
    skipped_names: Vec<String>,
    max_path_bytes: usize,
    sources: Vec<SourceRequest>,
}

impl Rules {
    fn skipped(&self, name: &str) -> bool {
        self.skipped_names.iter().any(|skip| skip == name)
    }
}

struct Job {
    /// Relative to the scan root.
    rel: String,
    /// Path the ignore rules see: worktree-relative in a repository,
    /// root-relative otherwise.
    rule_path: String,
    chain: Option<Arc<Chain>>,
    excluded: bool,
    tracked: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildState {
    Boundary,
    Entered,
}

struct Child {
    rel: String,
    state: ChildState,
}

struct Listing {
    rel: String,
    tracked: bool,
    excluded: bool,
    /// An untracked folder that turned out to be a nested repository.
    boundary: bool,
    has_entries: bool,
    /// Holds content that is not ignored but was not listed (over the path
    /// limit), which keeps the folder visible.
    unlisted: bool,
    stamp: Option<FolderStamp>,
    /// Absolute path of the folder's `.gitignore`, when it has one.
    ignore_file: Option<PathBuf>,
    files: Vec<String>,
    children: Vec<Child>,
    /// Entries left out by name, as root-relative paths.
    skipped: Vec<String>,
}

struct QueueState {
    jobs: VecDeque<Job>,
    /// Queued plus running jobs.
    outstanding: usize,
    failed: Option<ScanError>,
}

struct Shared {
    root_abs: PathBuf,
    rules: Rules,
    stop: Option<Arc<AtomicBool>>,
    stop_at_ns: Option<i64>,
    collect_limit: usize,
    scan_started_ns: i64,
    queue: Mutex<QueueState>,
    wake: Condvar,
    listings: Mutex<Vec<Listing>>,
    collected: AtomicUsize,
    incomplete: AtomicBool,
    limit_reached: AtomicBool,
    overlong: AtomicU64,
    /// `stop_at_ns` passed; sticky, so every later check agrees.
    expired: AtomicBool,
    checks: AtomicU32,
}

impl Shared {
    fn stop_flag(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn canceled(&self) -> bool {
        if self.stop_flag() {
            return true;
        }
        let Some(at) = self.stop_at_ns else {
            return false;
        };
        if self.expired.load(Ordering::Acquire) {
            return true;
        }
        // A clock read on every entry would cost more than the entry.
        if !self
            .checks
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(64)
        {
            return false;
        }
        if tree::now_ns() < at {
            return false;
        }
        self.expired.store(true, Ordering::Release);
        true
    }

    /// `canceled`, reading the clock every time: for checks made once per
    /// phase or per folder rather than per entry.
    fn canceled_now(&self) -> bool {
        if self.stop_flag() {
            return true;
        }
        let Some(at) = self.stop_at_ns else {
            return false;
        };
        if self.expired.load(Ordering::Acquire) {
            return true;
        }
        if tree::now_ns() < at {
            return false;
        }
        self.expired.store(true, Ordering::Release);
        true
    }

    fn fail(&self, error: ScanError) {
        let mut queue = self.queue.lock().expect("scan queue lock");
        if queue.failed.is_none() {
            queue.failed = Some(error);
        }
        self.wake.notify_all();
    }

    /// Takes the next job, or `None` when the walk is finished or failed.
    fn take(&self) -> Option<Job> {
        let mut queue = self.queue.lock().expect("scan queue lock");
        loop {
            if queue.failed.is_some() {
                return None;
            }
            if let Some(job) = queue.jobs.pop_front() {
                return Some(job);
            }
            if queue.outstanding == 0 {
                return None;
            }
            queue = self.wake.wait(queue).expect("scan queue lock");
        }
    }

    fn finish(&self, children: Vec<Job>) {
        let mut queue = self.queue.lock().expect("scan queue lock");
        let count = children.len();
        queue.jobs.extend(children);
        queue.outstanding = queue.outstanding + count - 1;
        self.wake.notify_all();
    }
}

/// Lists the files and folders under the absolute `root`.
pub fn scan(
    root: &Path,
    options: &Options<'_>,
    stop: Option<Arc<AtomicBool>>,
) -> Result<ScanResult, ScanError> {
    // Taken before anything is read: a stamp is reusable only if its times
    // are older than this by the granularity margin.
    let scan_started_ns = tree::now_ns();
    if !root.is_absolute() {
        return Err(ScanError::RootUnavailable);
    }
    let root_meta = match fs::metadata(root) {
        Ok(meta) if meta.is_dir() => meta,
        _ => return Err(ScanError::RootUnavailable),
    };
    let root_inode = tree::identity(&root_meta).inode;

    let mut rules = Rules {
        repository: false,
        fold_case: false,
        prefix: String::new(),
        tracked_files: HashSet::new(),
        tracked_dirs: HashSet::new(),
        gitlinks: HashSet::new(),
        skipped_names: options
            .skipped_names
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        max_path_bytes: options.max_path_bytes,
        sources: Vec::new(),
    };
    let mut incomplete = false;
    let root_chain = repository_rules(root, &mut rules, &mut incomplete);

    let shared = Arc::new(Shared {
        root_abs: root.to_path_buf(),
        rules,
        stop,
        stop_at_ns: options.stop_at_ns,
        collect_limit: options.candidate_cap.saturating_mul(COLLECT_FACTOR),
        scan_started_ns,
        queue: Mutex::new(QueueState {
            jobs: VecDeque::new(),
            outstanding: 1,
            failed: None,
        }),
        wake: Condvar::new(),
        listings: Mutex::new(Vec::new()),
        collected: AtomicUsize::new(0),
        incomplete: AtomicBool::new(false),
        limit_reached: AtomicBool::new(false),
        overlong: AtomicU64::new(0),
        expired: AtomicBool::new(false),
        checks: AtomicU32::new(0),
    });
    shared
        .queue
        .lock()
        .expect("scan queue lock")
        .jobs
        .push_back(Job {
            rel: String::new(),
            rule_path: shared.rules.prefix.clone(),
            chain: root_chain,
            excluded: false,
            tracked: true,
        });

    let available = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    let worker_count = options.max_workers.clamp(1, available.max(1));
    let mut handles = Vec::new();
    for _ in 1..worker_count {
        let worker_shared = Arc::clone(&shared);
        match std::thread::Builder::new()
            .name("nexi-scan-worker".to_owned())
            .spawn(move || run_worker(&worker_shared))
        {
            Ok(handle) => handles.push(handle),
            Err(_) => break,
        }
    }
    run_worker(&shared);
    for handle in handles {
        let _ = handle.join();
    }

    if let Some(error) = shared.queue.lock().expect("scan queue lock").failed {
        return Err(error);
    }
    if shared.canceled_now() {
        return Err(ScanError::Canceled);
    }

    let listings = std::mem::take(&mut *shared.listings.lock().expect("scan listings lock"));
    let mut entries = assemble(&shared, &listings)?;
    // Assembling and sorting a large tree can take longer than the walk, so a
    // stop that comes due meanwhile still ends the scan.
    if shared.canceled_now() {
        return Err(ScanError::Canceled);
    }
    entries.sort_unstable_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.kind.as_u8().cmp(&right.kind.as_u8()))
    });
    if shared.canceled_now() {
        return Err(ScanError::Canceled);
    }
    let mut cap_reached = false;
    if let Some(len) = cap_cut(&entries, options.candidate_cap) {
        entries.truncate(len);
        cap_reached = true;
    }
    if shared.limit_reached.load(Ordering::Acquire) {
        cap_reached = true;
    }
    incomplete = incomplete
        || shared.limit_reached.load(Ordering::Acquire)
        || shared.incomplete.load(Ordering::Acquire);
    let skipped_overlong = shared.overlong.load(Ordering::Acquire);

    let mut folders = Vec::with_capacity(listings.len());
    let mut ignore_files = Vec::new();
    for listing in &listings {
        let Some(stamp) = listing.stamp.as_ref() else {
            continue;
        };
        if let Some(path) = listing.ignore_file.as_ref() {
            ignore_files.push(path.clone());
        }
        folders.push(FolderStamp {
            rel: stamp.rel.clone(),
            inode: stamp.inode,
            mtime_ns: stamp.mtime_ns,
            ctime_ns: stamp.ctime_ns,
            reusable: stamp.reusable,
            boundary: listing.boundary,
            excluded: listing.excluded,
        });
    }
    let mut skipped: Vec<String> = listings
        .iter()
        .flat_map(|listing| listing.skipped.iter().cloned())
        .collect();
    skipped.sort_unstable();

    // Every worker has been joined, so the shared state is the only owner left.
    let shared = match Arc::try_unwrap(shared) {
        Ok(shared) => shared,
        Err(_) => return Err(ScanError::OutOfMemory),
    };
    let rules = shared.rules;
    let mut sources: Vec<SourceRequest> = rules.sources;
    for path in ignore_files {
        sources.push(SourceRequest {
            path,
            identity_only: false,
            follow_symlinks: false,
        });
    }
    let sources: Vec<SourceStamp> = sources
        .iter()
        .map(|request| {
            tree::source_stamp(
                &request.path,
                request.identity_only,
                request.follow_symlinks,
                scan_started_ns,
            )
        })
        .collect();

    Ok(ScanResult {
        tree: Tree {
            root: root.to_string_lossy().into_owned(),
            root_inode,
            scan_started_ns,
            repository: rules.repository,
            incomplete,
            cap_reached,
            skipped_overlong,
            skipped_names: rules.skipped_names,
            skipped,
            entries,
            folders,
            sources,
        },
    })
}

fn run_worker(shared: &Arc<Shared>) {
    while let Some(job) = shared.take() {
        match list_directory(shared, &job) {
            Ok((listing, children)) => {
                shared
                    .listings
                    .lock()
                    .expect("scan listings lock")
                    .push(listing);
                shared.finish(children);
            }
            Err(error) => {
                shared.fail(error);
                return;
            }
        }
    }
}

fn list_directory(shared: &Arc<Shared>, job: &Job) -> Result<(Listing, Vec<Job>), ScanError> {
    let rules = &shared.rules;
    let mut listing = Listing {
        rel: job.rel.clone(),
        tracked: job.tracked,
        excluded: job.excluded,
        boundary: false,
        has_entries: false,
        unlisted: false,
        stamp: None,
        ignore_file: None,
        files: Vec::new(),
        children: Vec::new(),
        skipped: Vec::new(),
    };
    if shared.canceled() {
        return Err(ScanError::Canceled);
    }
    if shared.limit_reached.load(Ordering::Acquire) {
        return Ok((listing, Vec::new()));
    }

    let dir_path = if job.rel.is_empty() {
        shared.root_abs.clone()
    } else {
        shared.root_abs.join(&job.rel)
    };
    let dir_meta = match fs::symlink_metadata(&dir_path) {
        Ok(meta) if meta.is_dir() => meta,
        _ => {
            shared.incomplete.store(true, Ordering::Release);
            return Ok((listing, Vec::new()));
        }
    };
    listing.stamp = Some(tree::folder_stamp(
        &job.rel,
        &dir_meta,
        shared.scan_started_ns,
    ));
    let read_dir = match fs::read_dir(&dir_path) {
        Ok(read_dir) => read_dir,
        Err(_) => {
            shared.incomplete.store(true, Ordering::Release);
            return Ok((listing, Vec::new()));
        }
    };

    let mut chain = job.chain.clone();
    // Below an excluded folder everything is excluded, as in git, which stops
    // reading `.gitignore` files there.
    if !job.excluded {
        let loaded = sources::load_directory(&dir_path, &job.rule_path);
        if !matches!(loaded, DirectoryList::Absent) {
            listing.ignore_file = Some(dir_path.join(".gitignore"));
        }
        match loaded {
            DirectoryList::List(list) => chain = Some(Chain::extend(chain, list)),
            DirectoryList::Absent => {}
            DirectoryList::Unavailable(_) => {
                shared.incomplete.store(true, Ordering::Release);
            }
        }
    }
    let mut lists: Vec<&PatternList> = Vec::new();
    sources::flatten(chain.as_ref(), &mut lists);

    // At and below the repository root the rule path is the same string.
    let shares_rule_path = !rules.repository || job.rule_path == job.rel;
    let mut children: Vec<Job> = Vec::new();
    let mut saw_dot_git = false;
    for item in read_dir {
        if shared.canceled() {
            return Err(ScanError::Canceled);
        }
        let entry = match item {
            Ok(entry) => entry,
            Err(_) => {
                shared.incomplete.store(true, Ordering::Release);
                break;
            }
        };
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => {
                // fx lists these bytes as they are; this crate carries paths as
                // UTF-8, so the entry is left out and the listing is marked
                // incomplete rather than silently missing it.
                shared.incomplete.store(true, Ordering::Release);
                continue;
            }
        };
        if name == ".git" {
            saw_dot_git = true;
            continue;
        }
        listing.has_entries = true;
        if !rules.repository && rules.skipped(&name) {
            // Kept so a listing can name what it left out. A path over the
            // limit can't be named, so it counts as overlong instead.
            let skipped_rel = join_path(&job.rel, &name);
            if skipped_rel.len() > rules.max_path_bytes {
                shared.overlong.fetch_add(1, Ordering::AcqRel);
            } else {
                listing.skipped.push(skipped_rel);
            }
            continue;
        }

        let rel = join_path(&job.rel, &name);
        let rule_path = if shares_rule_path {
            rel.clone()
        } else {
            join_path(&job.rule_path, &name)
        };
        // A path over the limit is not listed, but it still exists and is not
        // ignored, so its folder stays visible.
        let overlong = rel.len() > rules.max_path_bytes;
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            let gitlink = rules.repository && rules.gitlinks.contains(&rule_path);
            let tracked = rules.repository && rules.tracked_dirs.contains(&rule_path);
            let excluded = !gitlink
                && (job.excluded || excluded_path(&lists, &rule_path, true, rules.fold_case));
            if excluded && !tracked {
                continue;
            }
            if overlong {
                shared.overlong.fetch_add(1, Ordering::AcqRel);
                listing.unlisted = true;
                continue;
            }
            if gitlink {
                listing.children.push(Child {
                    rel,
                    state: ChildState::Boundary,
                });
                continue;
            }
            children.push(Job {
                rel: rel.clone(),
                rule_path,
                chain: chain.clone(),
                excluded,
                tracked,
            });
            listing.children.push(Child {
                rel,
                state: ChildState::Entered,
            });
        } else if file_type.is_file() || file_type.is_symlink() {
            let tracked = rules.repository && rules.tracked_files.contains(&rule_path);
            if !tracked
                && (job.excluded || excluded_path(&lists, &rule_path, false, rules.fold_case))
            {
                continue;
            }
            if overlong {
                shared.overlong.fetch_add(1, Ordering::AcqRel);
                listing.unlisted = true;
                continue;
            }
            listing.files.push(rel);
        }
        // FIFOs, sockets and devices are never listed or opened.
    }

    // An untracked folder with its own repository is a boundary, as in git.
    if rules.repository && saw_dot_git && !job.tracked && !job.rel.is_empty() {
        let absolute = shared.root_abs.join(&job.rel);
        if layout::has_own_repository(&absolute) {
            listing.boundary = true;
            children.clear();
            return Ok((listing, children));
        }
    }

    let total = shared.collected.fetch_add(
        listing.files.len() + listing.children.len(),
        Ordering::AcqRel,
    ) + listing.files.len()
        + listing.children.len();
    if total > shared.collect_limit {
        shared.limit_reached.store(true, Ordering::Release);
        children.clear();
    }
    Ok((listing, children))
}

fn excluded_path(lists: &[&PatternList], path: &str, is_dir: bool, fold_case: bool) -> bool {
    ignore::decide(lists, path.as_bytes(), is_dir, fold_case) == ignore::Decision::Excluded
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// Applies git's folder rules bottom-up and gathers the visible entries.
fn assemble(shared: &Arc<Shared>, listings: &[Listing]) -> Result<Vec<Entry>, ScanError> {
    let by_path: HashMap<&str, usize> = listings
        .iter()
        .enumerate()
        .map(|(index, listing)| (listing.rel.as_str(), index))
        .collect();

    // Deeper folders first, so each folder sees its children's visibility.
    let mut order: Vec<usize> = (0..listings.len()).collect();
    order.sort_unstable_by(|left, right| {
        let depth = |rel: &str| rel.bytes().filter(|byte| *byte == b'/').count();
        depth(&listings[*right].rel).cmp(&depth(&listings[*left].rel))
    });
    let mut visible = vec![false; listings.len()];
    for index in order {
        let listing = &listings[index];
        visible[index] = if !shared.rules.repository
            || listing.tracked
            || listing.boundary
            || !listing.has_entries
        {
            true
        } else if listing.excluded {
            false
        } else if !listing.files.is_empty() || listing.unlisted {
            true
        } else {
            // A folder that could not be read counts as visible, as in git.
            let mut shown = false;
            for child in &listing.children {
                if child.state == ChildState::Boundary {
                    shown = true;
                    break;
                }
                match by_path.get(child.rel.as_str()) {
                    Some(child_index) if !visible[*child_index] => {}
                    _ => {
                        shown = true;
                        break;
                    }
                }
            }
            shown
        };
    }

    let mut out = Vec::new();
    for (index, listing) in listings.iter().enumerate() {
        if !visible[index] {
            continue;
        }
        if shared.canceled_now() {
            return Err(ScanError::Canceled);
        }
        for path in &listing.files {
            out.push(Entry {
                path: path.clone(),
                kind: Kind::File,
            });
        }
        for child in &listing.children {
            let shown = match child.state {
                ChildState::Boundary => true,
                ChildState::Entered => match by_path.get(child.rel.as_str()) {
                    Some(child_index) => visible[*child_index],
                    None => true,
                },
            };
            if shown {
                out.push(Entry {
                    path: child.rel.clone(),
                    kind: Kind::Directory,
                });
            }
        }
    }
    Ok(out)
}

/// Length of the sorted prefix that holds the first `cap` files, or `None`
/// when `entries` has no more than `cap` files. Folder rows do not count.
fn cap_cut(entries: &[Entry], cap: usize) -> Option<usize> {
    let mut files: usize = 0;
    for (index, entry) in entries.iter().enumerate() {
        if entry.kind != Kind::File {
            continue;
        }
        if files == cap {
            return Some(index);
        }
        files += 1;
    }
    None
}

/// Fills in repository rules when `root` is inside a repository and is not
/// itself ignored, and returns the ignore chain that applies above the root.
fn repository_rules(root: &Path, rules: &mut Rules, incomplete: &mut bool) -> Option<Arc<Chain>> {
    let maybe_found = layout::discover(root).unwrap_or_default();
    // A `.git` appearing above the root changes which rules apply. Inside a
    // repository only the folders up to its worktree root matter.
    let top: PathBuf = match maybe_found.as_ref() {
        Some(found) => found.worktree_root.clone(),
        None => PathBuf::from("/"),
    };
    let mut ancestor = root.to_path_buf();
    loop {
        rules.sources.push(SourceRequest {
            path: ancestor.join(".git"),
            identity_only: true,
            follow_symlinks: false,
        });
        if ancestor == top {
            break;
        }
        match ancestor.parent() {
            Some(parent) if parent != ancestor => ancestor = parent.to_path_buf(),
            _ => break,
        }
    }
    let found = maybe_found?;
    let context = config::Context::from_environment(Some(&found));
    let loaded = config::load_all(&context);
    let settings = config::ignore_settings(&loaded, &context);
    if !loaded.unavailable.is_empty() || !settings.invalid.is_empty() {
        *incomplete = true;
    }
    let wide = sources::load_repository_wide(&found, &settings);
    if !wide.unavailable.is_empty() {
        *incomplete = true;
    }
    for read in &loaded.paths {
        rules.sources.push(SourceRequest {
            path: read.path.clone(),
            identity_only: false,
            follow_symlinks: read.follow_symlinks,
        });
    }
    if let Some(path) = settings.excludes_file.as_ref() {
        rules.sources.push(SourceRequest {
            path: path.clone(),
            identity_only: false,
            follow_symlinks: settings.excludes_file_follows_symlinks,
        });
    }
    rules.sources.push(SourceRequest {
        path: sources::info_exclude_path(&found.common_dir),
        identity_only: false,
        follow_symlinks: false,
    });
    for name in ["index", "HEAD", "commondir"] {
        rules.sources.push(SourceRequest {
            path: found.git_dir.join(name),
            identity_only: false,
            follow_symlinks: false,
        });
    }

    let mut chain: Option<Arc<Chain>> = None;
    for list in wide.lists {
        chain = Some(Chain::extend(chain, list));
    }
    // `.gitignore` files above the root, from the worktree root down. The
    // root's own file is read by its job.
    if !found.prefix.is_empty() {
        let mut ancestors: Vec<&str> = vec![""];
        let mut start = 0usize;
        while let Some(offset) = found.prefix[start..].find('/') {
            let slash = start + offset;
            ancestors.push(&found.prefix[..slash]);
            start = slash + 1;
        }
        for rule_dir in ancestors {
            let absolute = if rule_dir.is_empty() {
                found.worktree_root.clone()
            } else {
                found.worktree_root.join(rule_dir)
            };
            if !absolute.is_dir() {
                *incomplete = true;
                continue;
            }
            rules.sources.push(SourceRequest {
                path: absolute.join(".gitignore"),
                identity_only: false,
                follow_symlinks: false,
            });
            match sources::load_directory(&absolute, rule_dir) {
                DirectoryList::List(list) => chain = Some(Chain::extend(chain, list)),
                DirectoryList::Absent => {}
                DirectoryList::Unavailable(_) => *incomplete = true,
            }
        }
        // Below an ignored root, plain rules apply.
        let mut lists: Vec<&PatternList> = Vec::new();
        sources::flatten(chain.as_ref(), &mut lists);
        if ignore::is_path_excluded(&lists, found.prefix.as_bytes(), true, settings.ignore_case) {
            return None;
        }
    }

    rules.repository = true;
    rules.fold_case = settings.ignore_case;
    rules.prefix = found.prefix.clone();
    let index_path = found.git_dir.join("index");
    let hash = match settings.object_format {
        config::ObjectFormat::Sha256 => git_index::HashFormat::Sha256,
        config::ObjectFormat::Sha1 => git_index::HashFormat::Sha1,
    };
    match git_index::read(&index_path, hash, git_index::MAX_INDEX_BYTES) {
        git_index::Outcome::Missing => {}
        git_index::Outcome::Unavailable(_) => {
            *incomplete = true;
        }
        git_index::Outcome::Index(index) => {
            for entry in index.entries {
                let path = match String::from_utf8(entry.path) {
                    Ok(path) => path,
                    Err(_) => {
                        *incomplete = true;
                        continue;
                    }
                };
                if entry.gitlink {
                    rules.gitlinks.insert(path.clone());
                } else {
                    rules.tracked_files.insert(path.clone());
                }
                let mut end = path.rfind('/');
                while let Some(slash) = end {
                    let parent = path[..slash].to_owned();
                    if !rules.tracked_dirs.insert(parent) {
                        break;
                    }
                    end = path[..slash].rfind('/');
                }
            }
        }
    }
    Some(chain)?
}

#[cfg(test)]
mod tests {
    use super::{
        CANDIDATE_CAP, COLLECT_FACTOR, DEFAULT_SKIPPED_NAMES, Options, ScanError, cap_cut, scan,
    };
    use crate::indexer::tree::Kind;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-scan-{name}-{}-{unique}",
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

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, content).expect("write file");
    }

    fn make_repo(root: &Path, git_dir: &str) {
        write_file(root, &format!("{git_dir}/HEAD"), "ref: refs/heads/main\n");
        fs::create_dir_all(root.join(git_dir).join("objects")).expect("objects");
        fs::create_dir_all(root.join(git_dir).join("refs")).expect("refs");
    }

    fn paths(result: &super::ScanResult) -> Vec<(&str, Kind)> {
        result
            .tree
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect()
    }

    #[test]
    fn limits_match_fx() {
        assert_eq!(CANDIDATE_CAP, 100_000);
        assert_eq!(COLLECT_FACTOR, 4);
        assert_eq!(super::MAX_PATH_BYTES, 2048);
        assert_eq!(super::MAX_WORKERS, 8);
        assert_eq!(
            DEFAULT_SKIPPED_NAMES,
            [
                ".git",
                ".zig-cache",
                "zig-out",
                "node_modules",
                ".next",
                "dist",
                "build",
                "coverage"
            ]
        );
    }

    #[test]
    fn a_plain_directory_lists_files_and_folders_sorted_with_skips_named() {
        let tmp = TempDir::new("plain");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "src/main.zig", "");
        write_file(&root, "src/lib.zig", "");
        write_file(&root, "docs/readme.md", "");
        write_file(&root, "node_modules/pkg/index.js", "");
        write_file(&root, "ignored.log", "");
        write_file(&root, ".gitignore", "*.log\n");

        let result = scan(&root, &Options::default(), None).expect("scan");
        let tree = &result.tree;
        assert!(!tree.repository);
        assert!(!tree.incomplete);
        assert_eq!(
            paths(&result),
            [
                (".gitignore", Kind::File),
                ("docs", Kind::Directory),
                ("docs/readme.md", Kind::File),
                ("src", Kind::Directory),
                ("src/lib.zig", Kind::File),
                ("src/main.zig", Kind::File),
            ]
        );
        // Names left out by the plain skip list are recorded, sorted.
        assert_eq!(tree.skipped, ["node_modules"]);
        assert_eq!(tree.skipped_names, DEFAULT_SKIPPED_NAMES);
        // Every folder that was read has a stamp; the root has one too.
        assert!(tree.folders.iter().any(|folder| folder.rel.is_empty()));
        assert!(tree.folders.iter().any(|folder| folder.rel == "src"));
        // The `.git` markers of every ancestor are stamped as sources.
        assert!(tree.sources.iter().any(|source| source.identity_only));
        assert!(
            tree.sources
                .iter()
                .any(|source| source.path.ends_with(".gitignore"))
        );
    }

    #[test]
    fn a_repository_lists_what_git_shows_and_hides_ignored_files() {
        let tmp = TempDir::new("repo");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        make_repo(&root, ".git");
        write_file(&root, ".gitignore", "*.log\nbuild-output/\n");
        write_file(&root, "keep.txt", "");
        write_file(&root, "skip.log", "");
        write_file(&root, "build-output/out.bin", "");
        write_file(&root, "src/main.zig", "");
        write_file(&root, ".git/info/exclude", "local-only\n");
        write_file(&root, "local-only", "");

        let result = scan(&root, &Options::default(), None).expect("scan");
        let tree = &result.tree;
        assert!(tree.repository);
        assert_eq!(
            paths(&result),
            [
                (".gitignore", Kind::File),
                ("keep.txt", Kind::File),
                ("src", Kind::Directory),
                ("src/main.zig", Kind::File),
            ]
        );
        assert!(!tree.entries.iter().any(|entry| entry.path == "skip.log"));
        assert!(!tree.entries.iter().any(|entry| entry.path == "local-only"));
        // Inside a repository the plain skip names never apply.
        write_file(&root, "node_modules/pkg.js", "");
        let with_modules = scan(&root, &Options::default(), None).expect("scan");
        assert!(
            with_modules
                .tree
                .entries
                .iter()
                .any(|entry| entry.path == "node_modules/pkg.js")
        );
        assert!(
            with_modules
                .tree
                .sources
                .iter()
                .any(|source| Path::new(&source.path).ends_with("info/exclude"))
        );
    }

    #[test]
    fn the_cap_counts_files_and_marks_a_cut_listing_incomplete_when_collecting_stops() {
        let tmp = TempDir::new("cap");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        for index in 0..5 {
            write_file(&root, &format!("dir{index}/file.txt"), "");
        }
        let options = Options {
            candidate_cap: 2,
            ..Options::default()
        };
        let result = scan(&root, &options, None).expect("scan");
        assert!(result.tree.cap_reached);
        assert_eq!(
            result
                .tree
                .entries
                .iter()
                .filter(|entry| entry.kind == Kind::File)
                .count(),
            2
        );
        let entries = &result.tree.entries;
        assert_eq!(cap_cut(entries, 2), None);
        assert_eq!(
            cap_cut(
                &[
                    super::Entry {
                        path: "a".to_owned(),
                        kind: Kind::Directory,
                    },
                    super::Entry {
                        path: "b".to_owned(),
                        kind: Kind::File,
                    },
                    super::Entry {
                        path: "c".to_owned(),
                        kind: Kind::File,
                    },
                    super::Entry {
                        path: "d".to_owned(),
                        kind: Kind::File,
                    },
                ],
                2
            ),
            Some(3)
        );
    }

    #[test]
    fn a_stop_flag_or_deadline_cancels_the_scan_and_a_relative_root_is_unavailable() {
        let tmp = TempDir::new("cancel");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "a/b/c.txt", "");
        let stop = Arc::new(AtomicBool::new(true));
        assert_eq!(
            scan(&root, &Options::default(), Some(stop)).unwrap_err(),
            ScanError::Canceled
        );
        let expired = Options {
            stop_at_ns: Some(0),
            ..Options::default()
        };
        assert_eq!(
            scan(&root, &expired, None).unwrap_err(),
            ScanError::Canceled
        );
        assert_eq!(
            scan(Path::new("relative"), &Options::default(), None).unwrap_err(),
            ScanError::RootUnavailable
        );
        assert_eq!(
            scan(&root.join("missing"), &Options::default(), None).unwrap_err(),
            ScanError::RootUnavailable
        );
    }

    #[test]
    fn a_plain_scan_does_not_read_a_parent_folders_gitignore() {
        // As in fx (and git outside a repository), only `.gitignore` files at
        // or below the scanned root decide what a plain scan lists.
        let tmp = TempDir::new("below");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, ".gitignore", "*.log\n");
        write_file(&root, "sub/keep.txt", "");
        write_file(&root, "sub/skip.log", "");
        write_file(&root, "sub/deep/file.txt", "");
        let sub = root.join("sub");
        let result = scan(&sub, &Options::default(), None).expect("scan");
        assert!(!result.tree.repository);
        assert_eq!(
            paths(&result),
            [
                ("deep", Kind::Directory),
                ("deep/file.txt", Kind::File),
                ("keep.txt", Kind::File),
                ("skip.log", Kind::File),
            ]
        );
    }
}
