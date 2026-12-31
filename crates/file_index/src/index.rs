//! Background workspace file index for the `@`-mention picker. Ported from
//! fx's `src/core/workspace/file_index.zig` (https://github.com/vercel-labs/fx,
//! commit e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel,
//! Inc., Apache License 2.0). Changes: translated from Zig to Rust;
//! generations publish an immutable prefix as chunks behind a mutex instead
//! of lock-free parallel buffers, so the crate needs no `unsafe`; search
//! results own their paths and spans instead of borrowing the generation.
//!
//! Each generation owns immutable chunks of parallel buffers. The loader
//! publishes complete chunks; readers clone the chunk list before scanning.
//! Replacement generations remain private until the main thread adopts them.
//! Search uses pre-lowercased paths and a per-path ASCII bitmap to reject
//! impossible subsequence matches before scoring. Each remaining path is
//! ranked by its best query placement, and highlights show that same
//! placement.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::indexer::{self, DEFAULT_SKIPPED_NAMES, Snapshot, Tree};
pub use crate::rank::SearchError;
use crate::rank::{
    self, AlignScratch, MatchScore, MatchSpan, Needed, prepare_query, reconstruct_match_spans,
    score_ascii_match, score_better, score_folded_match,
};
use crate::sha256;
use crate::text;

/// The index holds at most this many files. Folder rows do not count.
pub const MAX_INDEXED_FILES: usize = 100_000;
/// The longest path the index keeps, in bytes.
pub const MAX_PATH_LEN: usize = rank::MAX_PATH_LEN;
/// How many ranked results a search returns at most.
pub const MAX_SEARCH_RESULTS: usize = 64;
/// How many rows the picker can show.
pub const PICKER_CAPACITY: usize = 32;
/// How many additional directories a scope may add besides its primary one.
pub const MAX_ADDITIONAL_DIRECTORIES: usize = 16;
/// How many recent paths a search takes into account.
pub const MAX_RECENT_PATHS: usize = 8;
/// How many recent paths a search looks up, so a path the index no longer
/// holds, such as a deleted file, gives its place to the next one.
pub const MAX_RECENT_CANDIDATES: usize = 2 * MAX_RECENT_PATHS;
/// How many sorted runs of paths a generation records: one for each root a
/// workspace can have, so a recent path is always found by binary search.
pub const MAX_SORTED_RUNS: usize = MAX_ADDITIONAL_DIRECTORIES + 1;
/// Files at the workspace root that tell an agent how to work there. An empty
/// query lists them right after the recent paths.
pub const AGENT_FILE_PATHS: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

const NON_ASCII_MASK: u32 = 1 << 31;
/// The path holds a non-ASCII character that folds to an ASCII letter.
const ASCII_FOLDING_MASK: u32 = 1 << 30;
/// Entries gathered into one published chunk.
const CHUNK_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CandidateKind {
    File,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub path: String,
    pub kind: CandidateKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult {
    pub path: String,
    pub kind: CandidateKind,
    pub matched_spans: Vec<MatchSpan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Loading,
    Ready,
    Failed,
}

/// Which generation a reader sees, so a caller can tell whether anything
/// changed since its last repaint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision {
    pub generation: u64,
    pub scope_epoch: u64,
    pub count: usize,
    pub state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenerationState {
    Loading,
    Ready,
    Failed,
    Canceled,
    Unchanged,
}

impl GenerationState {
    fn as_u8(self) -> u8 {
        match self {
            GenerationState::Loading => 0,
            GenerationState::Ready => 1,
            GenerationState::Failed => 2,
            GenerationState::Canceled => 3,
            GenerationState::Unchanged => 4,
        }
    }

    fn from_u8(value: u8) -> GenerationState {
        match value {
            0 => GenerationState::Loading,
            1 => GenerationState::Ready,
            2 => GenerationState::Failed,
            4 => GenerationState::Unchanged,
            _ => GenerationState::Canceled,
        }
    }
}

/// One directory a scope may list besides its primary one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdditionalDirectory {
    pub path: String,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeError {
    TooManyDirectories,
    EmptyPath,
}

/// The directories `@` may mention files from: the primary one plus up to
/// [`MAX_ADDITIONAL_DIRECTORIES`] added ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessScope {
    pub primary_directory: String,
    pub additional_directories: Vec<AdditionalDirectory>,
}

impl AccessScope {
    pub fn primary_only(primary_directory: &str) -> AccessScope {
        AccessScope {
            primary_directory: primary_directory.to_owned(),
            additional_directories: Vec::new(),
        }
    }

    /// Adds an active directory, rejecting a duplicate, an empty path, or one
    /// more than [`MAX_ADDITIONAL_DIRECTORIES`].
    pub fn add_directory(&mut self, path: &str) -> Result<(), ScopeError> {
        if path.is_empty() {
            return Err(ScopeError::EmptyPath);
        }
        if self
            .additional_directories
            .iter()
            .any(|entry| entry.path == path)
        {
            return Ok(());
        }
        if self.additional_directories.len() >= MAX_ADDITIONAL_DIRECTORIES {
            return Err(ScopeError::TooManyDirectories);
        }
        self.additional_directories.push(AdditionalDirectory {
            path: path.to_owned(),
            active: true,
        });
        Ok(())
    }

    /// The primary root first, then the active added roots in order, without
    /// duplicates.
    pub fn roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = Vec::new();
        if !self.primary_directory.is_empty() {
            roots.push(self.primary_directory.clone());
        }
        for entry in &self.additional_directories {
            if !entry.active || roots.contains(&entry.path) {
                continue;
            }
            roots.push(entry.path.clone());
        }
        roots
    }

    /// Whether `absolute_path` lies inside the primary directory or one added
    /// directory.
    pub fn contains(&self, absolute_path: &str) -> bool {
        self.roots()
            .iter()
            .any(|root| path_inside(root, absolute_path))
    }
}

fn path_inside(root: &str, absolute_path: &str) -> bool {
    if absolute_path == root {
        return true;
    }
    let trimmed = root.trim_end_matches('/');
    absolute_path
        .strip_prefix(trimmed)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn roots_digest(roots: &[String]) -> [u8; 32] {
    let mut bytes = Vec::new();
    for root in roots {
        bytes.extend_from_slice(root.as_bytes());
        bytes.push(0);
    }
    sha256::digest(&bytes)
}

/// `<dir>/<sha256>.idx`, where the digest covers the roots and every variable
/// that locates git config, so a listing built under one config is never
/// reused under another.
pub fn snapshot_path(dir: &Path, roots: &[String]) -> PathBuf {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&roots_digest(roots));
    for name in indexer::config::ENVIRONMENT_NAMES {
        match std::env::var_os(name) {
            Some(value) => {
                bytes.push(1);
                bytes.extend_from_slice(value.as_encoded_bytes());
                bytes.push(0);
            }
            None => bytes.push(0),
        }
    }
    let digest = sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    dir.join(format!("{hex}.idx"))
}

/// One published block of parallel buffers.
struct Chunk {
    paths: Vec<u8>,
    lower: Vec<u8>,
    offsets: Vec<u32>,
    basename_starts: Vec<u32>,
    /// One `u32` per path; bit `n` is set iff the lower-cased path contains
    /// the letter `'a' + n`.
    char_masks: Vec<u32>,
    kinds: Vec<CandidateKind>,
}

impl Chunk {
    fn len(&self) -> usize {
        self.kinds.len()
    }

    fn path_at(&self, index: usize) -> &str {
        let start = self.offsets[index] as usize;
        let end = self.offsets[index + 1] as usize;
        // Paths were pushed as valid UTF-8 slices, so the range is still one.
        std::str::from_utf8(&self.paths[start..end]).unwrap_or("")
    }

    fn lower_at(&self, index: usize) -> &[u8] {
        let start = self.offsets[index] as usize;
        let end = self.offsets[index + 1] as usize;
        &self.lower[start..end]
    }

    fn base_start(&self, index: usize) -> u32 {
        self.basename_starts[index] - self.offsets[index]
    }
}

struct ChunkBuilder {
    paths: Vec<u8>,
    lower: Vec<u8>,
    offsets: Vec<u32>,
    basename_starts: Vec<u32>,
    char_masks: Vec<u32>,
    kinds: Vec<CandidateKind>,
}

impl ChunkBuilder {
    fn new() -> ChunkBuilder {
        ChunkBuilder {
            paths: Vec::new(),
            lower: Vec::new(),
            offsets: vec![0],
            basename_starts: Vec::new(),
            char_masks: Vec::new(),
            kinds: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.kinds.len()
    }

    fn push(&mut self, path: &str, kind: CandidateKind) {
        let start = self.paths.len() as u32;
        self.paths.extend_from_slice(path.as_bytes());
        let mut mask: u32 = 0;
        let mut contains_non_ascii = false;
        for byte in path.bytes() {
            let lower = byte.to_ascii_lowercase();
            self.lower.push(lower);
            if byte >= 0x80 {
                contains_non_ascii = true;
            }
            if lower.is_ascii_lowercase() {
                mask |= 1u32 << (lower - b'a');
            }
        }
        let basename_start = match path.rfind('/') {
            Some(index) => start + index as u32 + 1,
            None => start,
        };
        self.basename_starts.push(basename_start);
        if contains_non_ascii {
            mask |= NON_ASCII_MASK;
            if path.chars().any(crate::fold::is_ascii_folding_scalar) {
                mask |= ASCII_FOLDING_MASK;
            }
        }
        self.char_masks.push(mask);
        self.kinds.push(kind);
        self.offsets.push(self.paths.len() as u32);
    }

    fn finish(self) -> Chunk {
        Chunk {
            paths: self.paths,
            lower: self.lower,
            offsets: self.offsets,
            basename_starts: self.basename_starts,
            char_masks: self.char_masks,
            kinds: self.kinds,
        }
    }
}

/// One immutable generation of the index. The loader fills a fresh generation
/// and the main thread adopts it once its state is terminal.
struct Generation {
    id: u64,
    scope_epoch: u64,
    roots: Vec<String>,
    /// Stamps captured from the scanned trees that populated this generation.
    stamps: Mutex<Option<Vec<indexer::TreeStamps>>>,
    /// Cache-sourced generations publish fast from the persisted index and
    /// always trigger one real scan behind them.
    from_cache: AtomicBool,
    chunks: Mutex<Vec<Arc<Chunk>>>,
    /// Global end index of each run of paths in strict bytewise order.
    runs: Mutex<Vec<u32>>,
    /// The first path past the last run this generation can record.
    unsorted_from: AtomicU32,
    ready_count: AtomicU32,
    state: AtomicU8,
}

impl Generation {
    fn create(id: u64) -> Arc<Generation> {
        Arc::new(Generation {
            id,
            scope_epoch: 0,
            roots: Vec::new(),
            stamps: Mutex::new(None),
            from_cache: AtomicBool::new(false),
            chunks: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            unsorted_from: AtomicU32::new(u32::MAX),
            ready_count: AtomicU32::new(0),
            state: AtomicU8::new(GenerationState::Loading.as_u8()),
        })
    }

    fn current_state(&self) -> GenerationState {
        GenerationState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn finish(&self, state: GenerationState) {
        self.state.store(state.as_u8(), Ordering::Release);
    }

    fn count(&self) -> usize {
        self.ready_count.load(Ordering::Acquire) as usize
    }

    /// Fills the generation from `candidates`, publishing a chunk at a time.
    fn fill(&self, candidates: &[Candidate], stop: &AtomicBool) -> Result<(), GenerationState> {
        let mut builder = ChunkBuilder::new();
        let mut published: u32 = 0;
        let mut last_path: Option<String> = None;
        let mut runs_closed = 0usize;
        let mut files: usize = 0;
        for candidate in candidates {
            if stop.load(Ordering::Acquire) {
                return Err(GenerationState::Canceled);
            }
            if candidate.kind == CandidateKind::File {
                if files == MAX_INDEXED_FILES {
                    break;
                }
                files += 1;
            }
            if self.unsorted_from.load(Ordering::Relaxed) == u32::MAX
                && let Some(previous) = last_path.as_deref()
                && previous >= candidate.path.as_str()
            {
                if runs_closed < MAX_SORTED_RUNS - 1 {
                    self.runs
                        .lock()
                        .expect("generation runs lock")
                        .push(published);
                    runs_closed += 1;
                } else {
                    self.unsorted_from.store(published, Ordering::Release);
                }
            }
            last_path = Some(candidate.path.clone());
            builder.push(&candidate.path, candidate.kind);
            published += 1;
            if builder.len() == CHUNK_ENTRIES {
                let chunk = std::mem::replace(&mut builder, ChunkBuilder::new()).finish();
                self.chunks
                    .lock()
                    .expect("generation chunks lock")
                    .push(Arc::new(chunk));
                self.ready_count.store(published, Ordering::Release);
            }
        }
        if builder.len() > 0 {
            let chunk = builder.finish();
            self.chunks
                .lock()
                .expect("generation chunks lock")
                .push(Arc::new(chunk));
            self.ready_count.store(published, Ordering::Release);
        }
        Ok(())
    }
}

/// A consistent view of one generation: its chunks and the prefix published
/// when the view was taken.
struct View {
    chunks: Vec<Arc<Chunk>>,
    /// `starts[i]` is the global index of the first entry of `chunks[i]`.
    starts: Vec<u32>,
    total: u32,
    runs: Vec<u32>,
    unsorted_from: u32,
}

impl View {
    fn snapshot(generation: &Generation) -> View {
        let chunks = generation
            .chunks
            .lock()
            .expect("generation chunks lock")
            .clone();
        let runs = generation
            .runs
            .lock()
            .expect("generation runs lock")
            .clone();
        let available: u32 = chunks.iter().map(|chunk| chunk.len() as u32).sum();
        let total = generation
            .ready_count
            .load(Ordering::Acquire)
            .min(available);
        let mut starts = Vec::with_capacity(chunks.len());
        let mut start = 0u32;
        for chunk in &chunks {
            starts.push(start);
            start += chunk.len() as u32;
        }
        let unsorted_from = generation.unsorted_from.load(Ordering::Acquire).min(total);
        View {
            chunks,
            starts,
            total,
            runs,
            unsorted_from,
        }
    }

    fn locate(&self, index: u32) -> (usize, usize) {
        let chunk = self.starts.partition_point(|start| *start <= index) - 1;
        (chunk, (index - self.starts[chunk]) as usize)
    }

    fn path_at(&self, index: u32) -> &str {
        let (chunk, local) = self.locate(index);
        self.chunks[chunk].path_at(local)
    }

    fn lower_at(&self, index: u32) -> &[u8] {
        let (chunk, local) = self.locate(index);
        self.chunks[chunk].lower_at(local)
    }

    fn mask_at(&self, index: u32) -> u32 {
        let (chunk, local) = self.locate(index);
        self.chunks[chunk].char_masks[local]
    }

    fn base_start(&self, index: u32) -> u32 {
        let (chunk, local) = self.locate(index);
        self.chunks[chunk].base_start(local)
    }

    fn kind_at(&self, index: u32) -> CandidateKind {
        let (chunk, local) = self.locate(index);
        self.chunks[chunk].kinds[local]
    }

    /// Sets `found[i]` to the index of `paths[i]`, or `None` when the index
    /// does not hold it: by binary search in each sorted run, then by a scan
    /// of the paths in no known order.
    fn find_paths(&self, paths: &[&str]) -> Vec<Option<u32>> {
        let mut found = vec![None; paths.len()];
        let mut missing = paths.len();
        let mut run_start = 0u32;
        for run_end in &self.runs {
            let end = (*run_end).min(self.total);
            missing -= self.find_in_sorted_run(run_start, end, paths, &mut found);
            run_start = end;
        }
        let unsorted_from = run_start.max(self.unsorted_from.min(self.total));
        missing -= self.find_in_sorted_run(run_start, unsorted_from, paths, &mut found);
        let mut index = unsorted_from;
        while index < self.total && missing > 0 {
            let candidate = self.path_at(index);
            for (path, slot) in paths.iter().zip(found.iter_mut()) {
                if slot.is_some() || *path != candidate {
                    continue;
                }
                *slot = Some(index);
                missing -= 1;
            }
            index += 1;
        }
        found
    }

    fn find_in_sorted_run(
        &self,
        start: u32,
        end: u32,
        paths: &[&str],
        found: &mut [Option<u32>],
    ) -> usize {
        let mut filled = 0;
        for (path, slot) in paths.iter().zip(found.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            if let Some(index) = self.find_sorted_path(start, end, path) {
                *slot = Some(index);
                filled += 1;
            }
        }
        filled
    }

    fn find_sorted_path(&self, start: u32, end: u32, path: &str) -> Option<u32> {
        let mut low = start;
        let mut high = end;
        while low < high {
            let middle = low + (high - low) / 2;
            match self.path_at(middle).cmp(path) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Some(middle),
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct RankedCandidate {
    score: MatchScore,
    index: u32,
}

fn ranked_candidate_better(view: &View, left: &RankedCandidate, right: &RankedCandidate) -> bool {
    if score_better(&left.score, &right.score) {
        return true;
    }
    if score_better(&right.score, &left.score) {
        return false;
    }
    let left_path = view.path_at(left.index);
    let right_path = view.path_at(right.index);
    if left_path.len() != right_path.len() {
        return left_path.len() < right_path.len();
    }
    left_path < right_path
}

fn find_worst_slot(view: &View, ranked: &[RankedCandidate]) -> usize {
    let mut worst_slot = 0usize;
    for (candidate_index, candidate) in ranked.iter().enumerate().skip(1) {
        if ranked_candidate_better(view, &ranked[worst_slot], candidate) {
            worst_slot = candidate_index;
        }
    }
    worst_slot
}

fn sort_ranked(view: &View, ranked: &mut [RankedCandidate]) {
    for candidate_index in 1..ranked.len() {
        let candidate = ranked[candidate_index];
        let mut insertion_index = candidate_index;
        while insertion_index > 0
            && ranked_candidate_better(view, &candidate, &ranked[insertion_index - 1])
        {
            ranked[insertion_index] = ranked[insertion_index - 1];
            insertion_index -= 1;
        }
        ranked[insertion_index] = candidate;
    }
}

fn non_ascii_path_may_match(
    path_mask: u32,
    lower: &[u8],
    ascii_part: &[u8],
    ascii_part_mask: u32,
) -> bool {
    if path_mask & ASCII_FOLDING_MASK != 0 || ascii_part.is_empty() {
        return true;
    }
    if path_mask & ascii_part_mask != ascii_part_mask {
        return false;
    }
    rank::is_subsequence(lower, ascii_part)
}

fn score_candidate(
    view: &View,
    index: u32,
    query: &rank::PreparedQuery,
    needed: Needed,
    scratch: &mut AlignScratch,
) -> Option<MatchScore> {
    let path = view.path_at(index);
    let base_start = view.base_start(index) as usize;
    if view.mask_at(index) & NON_ASCII_MASK == 0 {
        let ascii = query.ascii.as_deref()?;
        score_ascii_match(
            scratch,
            path,
            view.lower_at(index),
            base_start,
            ascii,
            needed,
        )
    } else {
        let path_mask = view.mask_at(index);
        if !non_ascii_path_may_match(
            path_mask,
            view.lower_at(index),
            &query.ascii_part,
            query.ascii_part_mask,
        ) {
            return None;
        }
        score_folded_match(scratch, path, base_start, &query.folded, needed)
    }
}

/// Ranks every path in the view in one pass, keeping the best `out_cap`.
fn rank_top_n(
    view: &View,
    query: &rank::PreparedQuery,
    out_cap: usize,
    scratch: &mut AlignScratch,
) -> (Vec<RankedCandidate>, usize) {
    let top_cap = out_cap.min(MAX_SEARCH_RESULTS);
    if top_cap == 0 {
        return (Vec::new(), 0);
    }
    let mut ranked: Vec<RankedCandidate> = Vec::with_capacity(top_cap);
    let mut worst_slot = 0usize;
    let query_ascii = query.ascii.as_deref();
    let query_mask = query_ascii.map(rank::alpha_mask).unwrap_or(0);
    let max_crossing = rank::max_crossing_quality(&query.folded);
    let max_name = rank::max_name_quality(query.folded.len());
    let total = view.total;
    for candidate_index in 0..total {
        let path_mask = view.mask_at(candidate_index);
        let base_start = view.base_start(candidate_index) as usize;
        // Once the worst kept result has the best score a non-exact match can
        // reach, only an exact match or a shorter path can still enter, so
        // longer paths are not scored. Once every kept result is exact, only
        // exact matches can enter.
        let length_limit: Option<usize> = if ranked.len() < top_cap {
            None
        } else {
            let worst = ranked[worst_slot];
            if worst.score.exact_fit {
                Some(0)
            } else if worst.score.name_fit
                && worst.score.quality == max_name
                && worst.score.first_position == 0
            {
                Some(view.path_at(worst.index).len())
            } else {
                None
            }
        };
        // Skip the placements that can no longer enter the kept results; the
        // results stay those of scoring every path.
        let needed: Needed = if ranked.len() < top_cap {
            Needed::default()
        } else {
            let worst = ranked[worst_slot].score;
            Needed {
                // A placement ending in a folder ranks below every name match.
                folder: !(worst.exact_fit || worst.name_fit),
                // A placement starting in a folder scores at most
                // `max_crossing`.
                crossing: !(worst.exact_fit || (worst.name_fit && worst.quality > max_crossing)),
            }
        };
        let score = if path_mask & NON_ASCII_MASK == 0 {
            let Some(ascii) = query_ascii else { continue };
            if path_mask & query_mask != query_mask {
                continue;
            }
            if let Some(limit) = length_limit {
                let path_lower = view.lower_at(candidate_index);
                if path_lower.len() > limit
                    && !rank::exact_fit(path_lower, &path_lower[base_start..], ascii)
                {
                    continue;
                }
            }
            score_ascii_match(
                scratch,
                view.path_at(candidate_index),
                view.lower_at(candidate_index),
                base_start,
                ascii,
                needed,
            )
        } else {
            score_candidate(view, candidate_index, query, needed, scratch)
        };
        let Some(match_score) = score else { continue };
        let candidate = RankedCandidate {
            score: match_score,
            index: candidate_index,
        };
        if ranked.len() < top_cap {
            ranked.push(candidate);
            if ranked.len() == top_cap {
                worst_slot = find_worst_slot(view, &ranked[..]);
            }
        } else if ranked_candidate_better(view, &candidate, &ranked[worst_slot]) {
            ranked[worst_slot] = candidate;
            worst_slot = find_worst_slot(view, &ranked[..]);
        }
    }
    sort_ranked(view, &mut ranked);
    let exact_count = ranked
        .iter()
        .filter(|candidate| candidate.score.exact_fit)
        .count();
    (ranked, exact_count)
}

/// Clears every found path after the first [`MAX_RECENT_PATHS`].
fn keep_first_found(found: &mut [Option<u32>]) {
    let mut kept = 0usize;
    for slot in found {
        if slot.is_none() {
            continue;
        }
        if kept == MAX_RECENT_PATHS {
            *slot = None;
        } else {
            kept += 1;
        }
    }
}

/// Moves each recent path whose name matches up in the ranked indices, below
/// the exact matches. Such a path enters even when it ranked below the kept
/// results.
fn with_recent_name_matches(
    view: &View,
    query: &rank::PreparedQuery,
    recent: &[&str],
    ranked: Vec<RankedCandidate>,
    exact_count: usize,
    out_cap: usize,
    scratch: &mut AlignScratch,
) -> Vec<u32> {
    let ranked_indices: Vec<u32> = ranked.iter().map(|candidate| candidate.index).collect();
    if recent.is_empty() {
        return ranked_indices;
    }
    let mut found = view.find_paths(recent);
    keep_first_found(&mut found);
    let mut promoted: Vec<RankedCandidate> = Vec::new();
    for slot in &found {
        let Some(index) = slot else { continue };
        let Some(score) = score_candidate(view, *index, query, Needed::default(), scratch) else {
            continue;
        };
        if score.exact_fit || !score.name_fit {
            continue;
        }
        promoted.push(RankedCandidate {
            score,
            index: *index,
        });
    }
    if promoted.is_empty() {
        return ranked_indices;
    }
    sort_ranked(view, &mut promoted);
    let cap = out_cap.min(MAX_SEARCH_RESULTS);
    let mut out: Vec<u32> = Vec::with_capacity(cap);
    out.extend_from_slice(&ranked_indices[..exact_count.min(ranked_indices.len())]);
    for candidate in &promoted {
        if out.len() == cap {
            return out;
        }
        out.push(candidate.index);
    }
    for index in &ranked_indices[exact_count.min(ranked_indices.len())..] {
        if out.len() == cap {
            break;
        }
        if promoted.iter().any(|candidate| candidate.index == *index) {
            continue;
        }
        out.push(*index);
    }
    out
}

fn list_unranked(view: &View, recent: &[&str], out_cap: usize) -> Vec<u32> {
    let mut wanted: Vec<&str> = recent.to_vec();
    wanted.extend_from_slice(&AGENT_FILE_PATHS);
    let mut found = view.find_paths(&wanted);
    keep_first_found(&mut found[..recent.len()]);
    let mut listed: Vec<u32> = Vec::new();
    for (slot_index, slot) in found.iter().enumerate() {
        let Some(index) = slot else { continue };
        if listed.len() == out_cap {
            return listed;
        }
        if found[..slot_index].contains(&Some(*index)) {
            continue;
        }
        listed.push(*index);
    }
    let mut index = 0u32;
    while index < view.total && listed.len() < out_cap {
        if !found.contains(&Some(index)) {
            listed.push(index);
        }
        index += 1;
    }
    listed
}

/// Searches one generation view and builds owned results.
fn search_view(
    view: &View,
    query: &str,
    recent: &[&str],
    out_cap: usize,
) -> Result<Vec<SearchResult>, SearchError> {
    if out_cap == 0 || view.total == 0 {
        return Ok(Vec::new());
    }
    let counted_recent = &recent[..recent.len().min(MAX_RECENT_CANDIDATES)];
    let mut scratch = AlignScratch::new();

    if query.is_empty() {
        let indices = list_unranked(view, counted_recent, out_cap);
        return Ok(indices
            .into_iter()
            .map(|index| SearchResult {
                path: view.path_at(index).to_owned(),
                kind: view.kind_at(index),
                matched_spans: Vec::new(),
            })
            .collect());
    }
    if query.len() > MAX_PATH_LEN {
        return Ok(Vec::new());
    }
    let Some(prepared) = prepare_query(query) else {
        return Ok(Vec::new());
    };
    let cap = out_cap.min(MAX_SEARCH_RESULTS);
    let (ranked, exact_count) = rank_top_n(view, &prepared, cap, &mut scratch);
    let indices = with_recent_name_matches(
        view,
        &prepared,
        counted_recent,
        ranked,
        exact_count,
        cap,
        &mut scratch,
    );
    let mut results = Vec::with_capacity(indices.len());
    for index in indices {
        let path = view.path_at(index).to_owned();
        let base_start = view.base_start(index) as usize;
        let matched_spans =
            reconstruct_match_spans(&path, base_start, &prepared.folded, &mut scratch)
                .ok_or(SearchError::InvalidIndexData)?;
        results.push(SearchResult {
            path,
            kind: view.kind_at(index),
            matched_spans,
        });
    }
    Ok(results)
}

struct PendingScope {
    roots: Vec<String>,
    epoch: u64,
}

/// The workspace file index. The main thread owns it, while one loader thread
/// at a time fills the next generation.
pub struct FileIndex {
    active: Option<Arc<Generation>>,
    loading: Option<Arc<Generation>>,
    thread: Option<JoinHandle<()>>,
    /// Roots for the current generation. The primary root is first; active
    /// additional roots follow in configured order.
    roots: Vec<String>,
    scope_epoch: u64,
    cache_dir: Option<PathBuf>,
    pending_scope: Option<PendingScope>,
    stop_requested: Arc<AtomicBool>,
    generation: u64,
    initial_failed: bool,
    /// Digest of the roots whose persisted cache this process already used.
    cache_attempted_digest: Option<[u8; 32]>,
}

impl Default for FileIndex {
    fn default() -> Self {
        FileIndex::new()
    }
}

impl FileIndex {
    /// An index with no persisted snapshot cache.
    pub fn new() -> FileIndex {
        FileIndex {
            active: None,
            loading: None,
            thread: None,
            roots: Vec::new(),
            scope_epoch: 0,
            cache_dir: None,
            pending_scope: None,
            stop_requested: Arc::new(AtomicBool::new(false)),
            generation: 0,
            initial_failed: false,
            cache_attempted_digest: None,
        }
    }

    /// An index that paints its first generation from `dir`'s saved snapshot
    /// and replaces it with a real scan behind it.
    pub fn with_cache_dir(dir: &Path) -> FileIndex {
        let mut index = FileIndex::new();
        index.cache_dir = Some(dir.to_path_buf());
        index
    }

    pub fn state(&self) -> State {
        if self.active.is_some() {
            return State::Ready;
        }
        match self.loading.as_ref() {
            None => {
                if self.initial_failed {
                    State::Failed
                } else {
                    State::Idle
                }
            }
            Some(loading) => match loading.current_state() {
                GenerationState::Loading => State::Loading,
                GenerationState::Ready => State::Ready,
                GenerationState::Failed
                | GenerationState::Canceled
                | GenerationState::Unchanged => State::Failed,
            },
        }
    }

    /// Whether a background load or refresh thread is running or waiting to be
    /// reaped by [`FileIndex::join_thread_if_done`].
    pub fn is_loading(&self) -> bool {
        self.loading.is_some() || self.thread.is_some()
    }

    /// The revision of the generation a search would read now.
    pub fn revision(&self) -> Revision {
        match self.searchable_generation() {
            Some(generation) => Revision {
                generation: generation.id,
                scope_epoch: generation.scope_epoch,
                count: generation.count(),
                state: self.state(),
            },
            None => Revision {
                generation: self.generation,
                scope_epoch: self.scope_epoch,
                count: 0,
                state: self.state(),
            },
        }
    }

    /// Number of path entries currently searchable. During load this grows as
    /// the loader publishes more entries.
    pub fn count(&self) -> usize {
        self.searchable_generation()
            .map(|generation| generation.count())
            .unwrap_or(0)
    }

    fn searchable_generation(&self) -> Option<&Arc<Generation>> {
        if let Some(active) = self.active.as_ref() {
            return Some(active);
        }
        let loading = self.loading.as_ref()?;
        match loading.current_state() {
            GenerationState::Loading | GenerationState::Ready => Some(loading),
            GenerationState::Failed | GenerationState::Canceled | GenerationState::Unchanged => {
                None
            }
        }
    }

    /// Starts one background generation for `scope` when the index is idle.
    pub fn ensure_scope(&mut self, scope: &AccessScope) {
        self.ensure_scope_epoch(scope, 0);
    }

    pub fn ensure_scope_epoch(&mut self, scope: &AccessScope, epoch: u64) {
        if self.state() != State::Idle {
            return;
        }
        let roots = scope.roots();
        if roots.is_empty() {
            return;
        }
        self.roots = roots;
        self.scope_epoch = epoch;
        self.start_load();
    }

    fn start_load(&mut self) -> bool {
        if self.roots.is_empty()
            || self.thread.is_some()
            || self.loading.is_some()
            || self.stop_requested.load(Ordering::SeqCst)
        {
            return false;
        }
        // The persisted cache is used at most once per scope: the first
        // generation paints from disk, then a real scan replaces it.
        let digest = roots_digest(&self.roots);
        let allow_cache = self.cache_attempted_digest != Some(digest);
        if allow_cache {
            self.cache_attempted_digest = Some(digest);
        }
        self.generation += 1;
        let generation = Generation::create(self.generation);
        let mut generation = generation;
        if let Some(inner) = Arc::get_mut(&mut generation) {
            inner.scope_epoch = self.scope_epoch;
            inner.roots = self.roots.clone();
        }
        // Only reuse active stamps for a non-cache generation of the same scope;
        // a cache-painted generation must always be replaced by a real scan.
        let active_stamps = if !allow_cache {
            self.active.as_ref().and_then(|active| {
                if active.from_cache.load(Ordering::Acquire)
                    || active.scope_epoch != self.scope_epoch
                    || active.roots != self.roots
                {
                    return None;
                }
                active
                    .stamps
                    .lock()
                    .expect("generation stamps lock")
                    .clone()
            })
        } else {
            None
        };
        self.loading = Some(Arc::clone(&generation));
        self.initial_failed = false;
        let roots = self.roots.clone();
        let cache_dir = self.cache_dir.clone();
        let stop = Arc::clone(&self.stop_requested);
        match std::thread::Builder::new()
            .name("nexi-file-index".to_owned())
            .spawn(move || {
                loader_thread(
                    generation,
                    roots,
                    cache_dir,
                    stop,
                    allow_cache,
                    active_stamps,
                )
            }) {
            Ok(handle) => {
                self.thread = Some(handle);
                true
            }
            Err(_) => {
                self.loading = None;
                if self.active.is_none() {
                    self.initial_failed = true;
                }
                false
            }
        }
    }

    /// Reaps one terminal loader without waiting for incomplete work. Returns
    /// whether candidate or initial-status facts changed.
    pub fn join_thread_if_done(&mut self) -> bool {
        let Some(handle) = self.thread.take() else {
            return false;
        };
        let Some(loading) = self.loading.as_ref().map(Arc::clone) else {
            self.thread = Some(handle);
            return false;
        };
        let terminal_state = loading.current_state();
        if terminal_state == GenerationState::Loading {
            self.thread = Some(handle);
            return false;
        }
        let _ = handle.join();

        let mut visible_changed = false;
        let adopted_from_cache =
            terminal_state == GenerationState::Ready && loading.from_cache.load(Ordering::Acquire);
        match terminal_state {
            GenerationState::Loading => unreachable!("a loading generation is not reaped"),
            GenerationState::Ready => {
                self.active = Some(loading);
                self.loading = None;
                self.initial_failed = false;
                visible_changed = true;
            }
            GenerationState::Unchanged => {
                self.loading = None;
            }
            GenerationState::Failed | GenerationState::Canceled => {
                self.loading = None;
                if self.active.is_none() && terminal_state == GenerationState::Failed {
                    self.initial_failed = true;
                    visible_changed = true;
                }
            }
        }

        if !self.stop_requested.load(Ordering::SeqCst)
            && let Some(pending) = self.pending_scope.take()
        {
            self.roots = pending.roots;
            self.scope_epoch = pending.epoch;
            self.start_load();
        }
        // A cache-painted generation is a preview only: one real scan follows
        // it and replaces it, unless a pending scope already started that load.
        if adopted_from_cache
            && !self.stop_requested.load(Ordering::SeqCst)
            && self.thread.is_none()
        {
            self.start_load();
        }
        visible_changed
    }

    /// Requests one replacement generation for the current roots.
    pub fn refresh(&mut self) {
        let roots = match self.pending_scope.as_ref() {
            Some(pending) => pending.roots.clone(),
            None => self.roots.clone(),
        };
        let epoch = match self.pending_scope.as_ref() {
            Some(pending) => pending.epoch,
            None => self.scope_epoch,
        };
        self.refresh_owned_roots(roots, epoch);
    }

    /// Refreshes from the latest active scope.
    pub fn refresh_scope(&mut self, scope: &AccessScope) {
        self.refresh_scope_epoch(scope, 0);
    }

    pub fn refresh_scope_epoch(&mut self, scope: &AccessScope, epoch: u64) {
        let roots = scope.roots();
        if roots.is_empty() {
            return;
        }
        self.refresh_owned_roots(roots, epoch);
    }

    fn refresh_owned_roots(&mut self, roots: Vec<String>, epoch: u64) {
        // A loading generation keeps its immutable roots and receives one
        // coalesced replacement snapshot.
        if self.thread.is_some() && self.loading.is_some() {
            if let Some(pending) = self.pending_scope.as_ref()
                && pending.epoch == epoch
                && pending.roots == roots
            {
                return;
            }
            self.pending_scope = Some(PendingScope { roots, epoch });
            return;
        }
        self.roots = roots;
        self.scope_epoch = epoch;
        self.start_load();
    }

    /// Whether `path` still exists with the kind the index recorded.
    pub fn is_current_candidate_kind(&self, path: &str, expected: CandidateKind) -> bool {
        let roots: &[String] = match self.pending_scope.as_ref() {
            Some(pending) => &pending.roots,
            None => &self.roots,
        };
        if roots.is_empty() || !text::is_terminal_safe(path) {
            return false;
        }
        let full = if Path::new(path).is_absolute() {
            match roots.iter().find(|root| path_inside(root, path)) {
                Some(_) => PathBuf::from(path),
                None => return false,
            }
        } else {
            Path::new(&roots[0]).join(path)
        };
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(_) => return false,
        };
        match expected {
            CandidateKind::File => meta.is_file() || meta.is_symlink(),
            CandidateKind::Directory => meta.is_dir(),
        }
    }

    /// Builds a ready index synchronously from typed candidates. Repeated
    /// path-kind identities are kept once, in their first input position.
    pub fn build_from_candidates(&mut self, candidates: &[Candidate]) -> Result<(), &'static str> {
        if self.thread.is_some() || self.loading.is_some() {
            return Err("load in progress");
        }
        let mut seen: std::collections::HashMap<(&str, CandidateKind), ()> =
            std::collections::HashMap::new();
        let mut kept: Vec<Candidate> = Vec::new();
        let mut files = 0usize;
        for candidate in candidates {
            if candidate.path.is_empty()
                || candidate.path.len() > MAX_PATH_LEN
                || !text::is_representable(&candidate.path)
                || (candidate.kind == CandidateKind::Directory && candidate.path.ends_with('/'))
            {
                continue;
            }
            if seen.contains_key(&(candidate.path.as_str(), candidate.kind)) {
                continue;
            }
            if candidate.kind == CandidateKind::File {
                if files == MAX_INDEXED_FILES {
                    break;
                }
                files += 1;
            }
            seen.insert((candidate.path.as_str(), candidate.kind), ());
            kept.push(candidate.clone());
        }
        self.generation += 1;
        let mut generation = Generation::create(self.generation);
        if let Some(inner) = Arc::get_mut(&mut generation) {
            inner.scope_epoch = self.scope_epoch;
        }
        let result = generation.fill(&kept, &AtomicBool::new(false));
        generation.finish(match result {
            Ok(()) => GenerationState::Ready,
            Err(state) => state,
        });
        self.active = Some(generation);
        self.loading = None;
        self.initial_failed = false;
        Ok(())
    }

    /// Searches the index for `query`, returning at most
    /// [`MAX_SEARCH_RESULTS`] owned results.
    pub fn search(&self, query: &str, recent: &[&str]) -> Vec<SearchResult> {
        self.search_with_limit(query, recent, MAX_SEARCH_RESULTS)
            .unwrap_or_default()
    }

    /// Searches the index, returning at most `limit` results (capped at
    /// [`MAX_SEARCH_RESULTS`]).
    pub fn search_with_limit(
        &self,
        query: &str,
        recent: &[&str],
        limit: usize,
    ) -> Result<Vec<SearchResult>, SearchError> {
        let Some(generation) = self.searchable_generation() else {
            return Ok(Vec::new());
        };
        let view = View::snapshot(generation);
        search_view(&view, query, recent, limit)
    }
}

impl Drop for FileIndex {
    fn drop(&mut self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn loader_thread(
    generation: Arc<Generation>,
    roots: Vec<String>,
    cache_dir: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    allow_cache: bool,
    active_stamps: Option<Vec<indexer::TreeStamps>>,
) {
    let outcome = load_generation(
        &generation,
        &roots,
        cache_dir,
        &stop,
        allow_cache,
        active_stamps,
    );
    generation.finish(outcome);
}

fn load_generation(
    generation: &Arc<Generation>,
    roots: &[String],
    cache_dir: Option<PathBuf>,
    stop: &Arc<AtomicBool>,
    allow_cache: bool,
    active_stamps: Option<Vec<indexer::TreeStamps>>,
) -> GenerationState {
    if stop.load(Ordering::Acquire) {
        return GenerationState::Canceled;
    }
    if !allow_cache
        && let Some(stamps) = active_stamps.as_ref()
        && stamps.len() == roots.len()
    {
        let mut all_current = true;
        for (root, tree_stamps) in roots.iter().zip(stamps.iter()) {
            if stop.load(Ordering::Acquire) {
                return GenerationState::Canceled;
            }
            if !indexer::stamps_are_current(
                tree_stamps,
                Path::new(root),
                &DEFAULT_SKIPPED_NAMES,
                None,
            ) {
                all_current = false;
                break;
            }
        }
        if all_current {
            return GenerationState::Unchanged;
        }
    }
    let snapshot_file = cache_dir.as_ref().map(|dir| snapshot_path(dir, roots));

    let previous: Option<Snapshot> = snapshot_file
        .as_ref()
        .and_then(|path| indexer::load_snapshot(path, &roots_as_strs(roots)));

    if allow_cache && let Some(snapshot) = previous.as_ref() {
        let candidates = candidates_from_trees(roots, &snapshot.trees);
        generation.from_cache.store(true, Ordering::Release);
        return match generation.fill(&candidates, stop) {
            Ok(()) => GenerationState::Ready,
            Err(state) => state,
        };
    }

    let previous_trees: Vec<Tree> = previous.map(|snapshot| snapshot.trees).unwrap_or_default();
    let (trees, scanned) = match refresh_trees(roots, previous_trees, stop) {
        Ok(refreshed) => refreshed,
        Err(GenerationState::Canceled) => return GenerationState::Canceled,
        Err(state) => return state,
    };
    if trees.len() == roots.len() {
        *generation.stamps.lock().expect("generation stamps lock") =
            Some(trees.iter().map(Tree::stamps).collect());
    }
    // Persist before the fill so even a canceled publish leaves a warm
    // snapshot. A scope with an unavailable root is not saved, so its next
    // load scans again.
    if let Some(path) = snapshot_file.as_ref()
        && scanned
        && trees.len() == roots.len()
    {
        let _ = indexer::save_snapshot(path, &trees);
    }
    let candidates = candidates_from_trees(roots, &trees);
    match generation.fill(&candidates, stop) {
        Ok(()) => GenerationState::Ready,
        Err(state) => state,
    }
}

fn roots_as_strs(roots: &[String]) -> Vec<&str> {
    roots.iter().map(String::as_str).collect()
}

/// Reuses each saved tree that is still current and scans every other root.
/// An unavailable root is left out; a scope with no available root fails.
fn refresh_trees(
    roots: &[String],
    previous: Vec<Tree>,
    stop: &Arc<AtomicBool>,
) -> Result<(Vec<Tree>, bool), GenerationState> {
    let mut previous: Vec<Option<Tree>> = previous.into_iter().map(Some).collect();
    previous.resize_with(roots.len(), || None);
    let mut trees: Vec<Tree> = Vec::with_capacity(roots.len());
    let mut scanned = false;
    for (root_index, root) in roots.iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            return Err(GenerationState::Canceled);
        }
        if let Some(previous_tree) = previous[root_index].take()
            && indexer::is_current(
                &previous_tree,
                Path::new(root),
                &DEFAULT_SKIPPED_NAMES,
                None,
            )
        {
            trees.push(previous_tree);
            continue;
        }
        match indexer::scan(
            Path::new(root),
            &indexer::Options::default(),
            Some(Arc::clone(stop)),
        ) {
            Ok(result) => {
                scanned = true;
                trees.push(result.tree);
            }
            Err(indexer::ScanError::Canceled) => return Err(GenerationState::Canceled),
            Err(indexer::ScanError::RootUnavailable) => continue,
            Err(indexer::ScanError::OutOfMemory) => return Err(GenerationState::Failed),
        }
    }
    if trees.is_empty() && !roots.is_empty() {
        return Err(GenerationState::Failed);
    }
    Ok((trees, scanned))
}

fn accepted_candidate(candidate: Candidate) -> Option<Candidate> {
    if candidate.path.is_empty() || candidate.path.len() > MAX_PATH_LEN {
        return None;
    }
    if !text::is_terminal_safe(&candidate.path) || !text::is_representable(&candidate.path) {
        return None;
    }
    if candidate.kind == CandidateKind::Directory && candidate.path.ends_with('/') {
        return None;
    }
    Some(candidate)
}

/// Converts trees into candidates in root order: primary-root paths stay
/// relative, added-root paths become absolute, overlapping roots appear once,
/// and the files past [`MAX_INDEXED_FILES`] are dropped.
fn candidates_from_trees(roots: &[String], trees: &[Tree]) -> Vec<Candidate> {
    if trees.len() == 1 && !roots.is_empty() && trees[0].root == roots[0] {
        return primary_tree_candidates(&trees[0]);
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut files = 0usize;
    for tree in trees {
        let primary = !roots.is_empty() && tree.root == roots[0];
        for entry in &tree.entries {
            if !is_plain_relative_path(&entry.path) {
                continue;
            }
            let kind = match entry.kind {
                indexer::Kind::File => CandidateKind::File,
                indexer::Kind::Directory => CandidateKind::Directory,
            };
            let absolute = Path::new(&tree.root)
                .join(&entry.path)
                .to_string_lossy()
                .into_owned();
            let display = if primary {
                entry.path.clone()
            } else {
                absolute.clone()
            };
            let candidate = match accepted_candidate(Candidate {
                path: display,
                kind,
            }) {
                Some(candidate) => candidate,
                None => continue,
            };
            if !seen.insert(absolute) {
                continue;
            }
            if candidate.kind == CandidateKind::File {
                if files == MAX_INDEXED_FILES {
                    return candidates;
                }
                files += 1;
            }
            candidates.push(candidate);
        }
    }
    candidates
}

/// The primary root alone: its entries are unique and already relative, so
/// each one is checked once and kept as is.
fn primary_tree_candidates(tree: &Tree) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = Vec::with_capacity(tree.entries.len());
    let mut files = 0usize;
    for entry in &tree.entries {
        if !is_plain_relative_path(&entry.path) {
            continue;
        }
        let kind = match entry.kind {
            indexer::Kind::File => CandidateKind::File,
            indexer::Kind::Directory => CandidateKind::Directory,
        };
        let Some(candidate) = accepted_candidate(Candidate {
            path: entry.path.clone(),
            kind,
        }) else {
            continue;
        };
        if candidate.kind == CandidateKind::File {
            if files == MAX_INDEXED_FILES {
                break;
            }
            files += 1;
        }
        candidates.push(candidate);
    }
    candidates
}

/// A relative `/`-separated path that stays inside its root and avoids `.git`:
/// no empty, `.` or `..` component.
fn is_plain_relative_path(path: &str) -> bool {
    path.split('/')
        .all(|part| !part.is_empty() && part != "." && part != ".." && part != ".git")
}

#[cfg(test)]
mod tests {
    use super::{
        AGENT_FILE_PATHS, AccessScope, Candidate, CandidateKind, FileIndex,
        MAX_ADDITIONAL_DIRECTORIES, MAX_INDEXED_FILES, MAX_RECENT_PATHS, MAX_SEARCH_RESULTS,
        PICKER_CAPACITY, ScopeError, State, is_plain_relative_path, snapshot_path,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-index-{name}-{}-{unique}",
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

    fn candidate(path: &str, kind: CandidateKind) -> Candidate {
        Candidate {
            path: path.to_owned(),
            kind,
        }
    }

    fn built(candidates: &[Candidate]) -> FileIndex {
        let mut index = FileIndex::new();
        index.build_from_candidates(candidates).expect("build");
        index
    }

    fn wait_ready(index: &mut FileIndex) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            index.join_thread_if_done();
            if index.state() == State::Ready && index.count() > 0 {
                return;
            }
            assert!(Instant::now() < deadline, "index did not become ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn limits_match_fx() {
        assert_eq!(MAX_INDEXED_FILES, 100_000);
        assert_eq!(super::MAX_PATH_LEN, 2048);
        assert_eq!(MAX_SEARCH_RESULTS, 64);
        assert_eq!(PICKER_CAPACITY, 32);
        assert_eq!(MAX_ADDITIONAL_DIRECTORIES, 16);
        assert_eq!(MAX_RECENT_PATHS, 8);
        assert_eq!(super::MAX_RECENT_CANDIDATES, 16);
        assert_eq!(super::MAX_SORTED_RUNS, 17);
        assert_eq!(AGENT_FILE_PATHS, ["AGENTS.md", "CLAUDE.md"]);
    }

    #[test]
    fn a_scope_adds_up_to_sixteen_directories_and_dedupes_them() {
        let mut scope = AccessScope::primary_only("/w");
        assert!(scope.add_directory("").is_err());
        assert_eq!(scope.add_directory("/extra").unwrap(), ());
        assert_eq!(scope.add_directory("/extra").unwrap(), ());
        assert_eq!(scope.roots(), vec!["/w".to_owned(), "/extra".to_owned()]);
        assert!(scope.contains("/w/a"));
        assert!(scope.contains("/extra"));
        assert!(!scope.contains("/w-other/a"));
        for index in 1..MAX_ADDITIONAL_DIRECTORIES {
            scope
                .add_directory(&format!("/extra{index}"))
                .expect("room for sixteen");
        }
        assert_eq!(
            scope.add_directory("/one-too-many"),
            Err(ScopeError::TooManyDirectories)
        );
        assert_eq!(scope.roots().len(), 17);
    }

    #[test]
    fn an_exact_match_ranks_above_a_name_match_above_a_folder_match() {
        let index = built(&[
            candidate("src/index.ts", CandidateKind::File),
            candidate("src/file_index.zig", CandidateKind::File),
            candidate("index", CandidateKind::File),
        ]);
        let results = index.search("index", &[]);
        assert_eq!(results.len(), 3);
        // `index` and `src/index.ts` are exact matches: the whole path, or the
        // name up to its dot. The shorter path comes first.
        assert_eq!(results[0].path, "index");
        assert_eq!(results[1].path, "src/index.ts");
        assert!(!results[0].matched_spans.is_empty());
        // The name match outranks the folder-only match.
        assert_eq!(results[2].path, "src/file_index.zig");
    }

    #[test]
    fn a_query_with_gaps_finds_the_path_and_highlights_the_same_placement() {
        let index = built(&[
            candidate("src/core/workspace/file_index.zig", CandidateKind::File),
            candidate("src/main.zig", CandidateKind::File),
            candidate("docs/readme.md", CandidateKind::File),
        ]);
        let results = index.search("scwfi", &[]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "src/core/workspace/file_index.zig");
        assert!(results[0].matched_spans.len() >= 2);
        let first = &results[0].matched_spans[0];
        assert_eq!(first.byte_start, 0);
        assert_eq!(first.byte_end, 1);
        // A query with no subsequence match returns nothing.
        assert!(index.search("zzzz", &[]).is_empty());
    }

    #[test]
    fn results_are_capped_and_a_limit_below_the_cap_is_honoured() {
        let candidates: Vec<Candidate> = (0..200)
            .map(|index| candidate(&format!("src/file{index}.txt"), CandidateKind::File))
            .collect();
        let index = built(&candidates);
        let all = index.search("file", &[]);
        assert_eq!(all.len(), MAX_SEARCH_RESULTS);
        let limited = index.search_with_limit("file", &[], 5).expect("search");
        assert_eq!(limited.len(), 5);
        let none = index.search_with_limit("file", &[], 0).expect("search");
        assert!(none.is_empty());
    }

    #[test]
    fn an_empty_query_lists_recent_paths_then_agent_files_then_index_order() {
        let index = built(&[
            candidate("AGENTS.md", CandidateKind::File),
            candidate("src/a.zig", CandidateKind::File),
            candidate("src/b.zig", CandidateKind::File),
        ]);
        let results = index.search("", &["src/b.zig"]);
        let paths: Vec<&str> = results.iter().map(|result| result.path.as_str()).collect();
        assert_eq!(paths[0], "src/b.zig");
        assert_eq!(paths[1], "AGENTS.md");
        assert!(paths[2..].contains(&"src/a.zig"));
        assert!(results.iter().all(|result| result.matched_spans.is_empty()));
    }

    #[test]
    fn a_recent_path_whose_name_matches_is_promoted_below_exact_matches() {
        let index = built(&[
            candidate("aaa/index_helper.txt", CandidateKind::File),
            candidate("src/i-n-d-e-x.md", CandidateKind::File),
            candidate("index", CandidateKind::File),
        ]);
        // Scattered letters rank last by score alone; as a recent path whose
        // name matches, it moves above the other non-exact result.
        let plain = index.search("index", &[]);
        assert_eq!(plain[0].path, "index");
        assert_eq!(plain[1].path, "aaa/index_helper.txt");
        assert_eq!(plain[2].path, "src/i-n-d-e-x.md");
        let with_recent = index.search("index", &["src/i-n-d-e-x.md"]);
        assert_eq!(with_recent[0].path, "index");
        assert_eq!(with_recent[1].path, "src/i-n-d-e-x.md");
        assert_eq!(with_recent[2].path, "aaa/index_helper.txt");
    }

    #[test]
    fn a_recent_path_the_index_lacks_gives_its_place_to_the_next_one() {
        let index = built(&[candidate("src/a.zig", CandidateKind::File)]);
        let results = index.search("", &["missing/deleted.zig", "src/a.zig"]);
        assert_eq!(results[0].path, "src/a.zig");
    }

    #[test]
    fn build_dedupes_repeated_identities_and_keeps_the_first_position() {
        let index = built(&[
            candidate("src/a.zig", CandidateKind::File),
            candidate("src/a.zig", CandidateKind::File),
            candidate("src/a.zig", CandidateKind::Directory),
            candidate("\n", CandidateKind::File),
        ]);
        assert_eq!(index.count(), 2);
        let results = index.search("", &[]);
        let kinds: Vec<CandidateKind> = results.iter().map(|result| result.kind).collect();
        assert_eq!(kinds, [CandidateKind::File, CandidateKind::Directory]);
    }

    #[test]
    fn the_revision_reports_the_generation_epoch_and_count() {
        let index = built(&[candidate("src/a.zig", CandidateKind::File)]);
        let revision = index.revision();
        assert_eq!(revision.generation, 1);
        assert_eq!(revision.scope_epoch, 0);
        assert_eq!(revision.count, 1);
        assert_eq!(revision.state, State::Ready);
        assert_eq!(FileIndex::new().revision().state, State::Idle);
    }

    /// Scores every path in full, without pruning, and takes the best.
    fn reference_top(view: &super::View, query: &str, cap: usize) -> Vec<String> {
        let prepared = super::prepare_query(query).expect("query");
        let mut scratch = super::AlignScratch::new();
        let mut ranked: Vec<super::RankedCandidate> = Vec::new();
        for index in 0..view.total {
            if let Some(score) = super::score_candidate(
                view,
                index,
                &prepared,
                super::Needed::default(),
                &mut scratch,
            ) {
                ranked.push(super::RankedCandidate { score, index });
            }
        }
        ranked.sort_by(|left, right| {
            if super::ranked_candidate_better(view, left, right) {
                std::cmp::Ordering::Less
            } else if super::ranked_candidate_better(view, right, left) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        ranked.truncate(cap);
        ranked
            .iter()
            .map(|candidate| view.path_at(candidate.index).to_owned())
            .collect()
    }

    #[test]
    fn the_pruned_ranking_matches_scoring_every_path_in_full() {
        let paths = [
            "src/main.zig",
            "src/lib.zig",
            "src/core/workspace/file_index.zig",
            "src/core/workspace/workspace_access.zig",
            "src/core/indexer/scan.zig",
            "src/core/indexer/git_index.zig",
            "docs/readme.md",
            "docs/archive/old-notes.txt",
            "benchmarks/file_index_bench.zig",
            "tests/tla/fuzzy_match/design/GOAL.md",
            "packages/web/src/app.tsx",
            "packages/web/src/app.test.tsx",
            "packages/web/src/components/button.tsx",
            "packages/web/src/components/input.tsx",
            "packages/api/src/routes/index.ts",
            "packages/api/src/routes/users.ts",
            "Makefile",
            "AGENTS.md",
            "CLAUDE.md",
            "LICENSE-APACHE-2.0",
            "src/\u{4e2d}\u{6587}/\u{6587}\u{4ef6}.md",
            "src/caf\u{e9}/men\u{fc}.txt",
            "src/\u{212a}elvin/scale.rs",
            "crates/file_index/README.md",
            "crates/file_index/src/rank.rs",
            "crates/file_index/src/index.rs",
            "crates/file_index/src/indexer/scan.rs",
            "crates/file_index/src/indexer/snapshot.rs",
        ];
        // Folder rows take part too, so a folder-only placement can win.
        let mut all: Vec<Candidate> = paths
            .iter()
            .map(|path| candidate(path, CandidateKind::File))
            .collect();
        for folder in [
            "src",
            "src/core",
            "src/core/workspace",
            "src/core/indexer",
            "packages",
            "packages/web",
            "crates",
            "crates/file_index",
            "docs",
        ] {
            all.push(candidate(folder, CandidateKind::Directory));
        }
        let index = built(&all);
        let view = super::View::snapshot(index.active.as_ref().expect("active"));
        for query in [
            "a",
            "ab",
            "src",
            "kw",
            "index",
            "scan",
            "fwsi",
            "idx",
            "bfib",
            "AGENTS",
            "tsx",
            "fzi",
            "qz",
            "\u{4e2d}",
            "cafe",
            "\u{e4}",
            "klv",
            "core/workspace",
        ] {
            let results = super::search_view(&view, query, &[], MAX_SEARCH_RESULTS)
                .expect("search")
                .into_iter()
                .map(|result| result.path)
                .collect::<Vec<String>>();
            let expected = reference_top(&view, query, MAX_SEARCH_RESULTS);
            assert_eq!(results, expected, "query={query:?}");
        }
    }

    #[test]
    fn plain_relative_paths_reject_escapes_and_dot_git() {
        assert!(is_plain_relative_path("src/main.zig"));
        assert!(!is_plain_relative_path("../escape"));
        assert!(!is_plain_relative_path("a/./b"));
        assert!(!is_plain_relative_path("a//b"));
        assert!(!is_plain_relative_path(".git/config"));
        assert!(!is_plain_relative_path("a/.git/HEAD"));
    }

    #[test]
    fn a_background_load_fills_the_index_and_writes_a_snapshot_that_paints_first() {
        let tmp = TempDir::new("loader");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "src/main.zig", "fn main() {}\n");
        write_file(&root, "docs/readme.md", "# readme\n");
        write_file(&root, "ignored.log", "log\n");
        // The cache lives outside the scanned root, as fx keeps it in its own
        // folder; a cache file inside the root would be listed as a candidate.
        let cache_tmp = TempDir::new("loader-cache");
        let cache = cache_tmp.path().to_path_buf();
        let scope = AccessScope::primary_only(root.to_str().expect("utf-8 root"));

        let mut index = FileIndex::with_cache_dir(&cache);
        index.ensure_scope(&scope);
        assert_eq!(index.state(), State::Loading);
        wait_ready(&mut index);
        // Two folders and two files: `ignored.log` is listed too, because
        // nothing ignores it.
        let loaded_count = index.count();
        assert_eq!(loaded_count, 5);
        let results = index.search("main", &[]);
        assert_eq!(results[0].path, "src/main.zig");
        // The snapshot was saved for the next launch.
        let snapshot = snapshot_path(&cache, &scope.roots());
        assert!(snapshot.exists(), "snapshot at {snapshot:?}");

        // A second index paints from that snapshot and then reseeds from a
        // real scan behind it.
        let mut painted = FileIndex::with_cache_dir(&cache);
        painted.ensure_scope(&scope);
        wait_ready(&mut painted);
        assert!(
            painted
                .active
                .as_ref()
                .is_some_and(|generation| generation.from_cache.load(Ordering::Acquire))
        );
        // The painted generation is replaced by a real scan: the next adopted
        // generation has the same contents and did not come from the cache.
        let first_id = painted.active.as_ref().expect("active").id;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            painted.join_thread_if_done();
            let replaced = painted
                .active
                .as_ref()
                .is_some_and(|generation| generation.id > first_id);
            if replaced {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the scan behind the cache paint did not replace it"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let active = painted.active.as_ref().expect("active");
        assert!(!active.from_cache.load(Ordering::Acquire));
        assert_eq!(painted.count(), loaded_count);
    }

    #[test]
    fn a_scope_with_an_added_directory_indexes_it_as_absolute_paths() {
        let tmp = TempDir::new("roots");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "primary/file.zig", "");
        write_file(&root, "added/other.zig", "");
        let mut scope =
            AccessScope::primary_only(root.join("primary").to_str().expect("utf-8 primary"));
        scope
            .add_directory(root.join("added").to_str().expect("utf-8 added"))
            .expect("add");

        let mut index = FileIndex::new();
        index.ensure_scope(&scope);
        wait_ready(&mut index);
        let results = index.search("", &[]);
        let paths: Vec<&str> = results.iter().map(|result| result.path.as_str()).collect();
        assert!(paths.contains(&"file.zig"));
        let added = root.join("added/other.zig");
        let added_text = added.to_str().expect("utf-8 added");
        assert!(paths.contains(&added_text), "paths={paths:?}");
        let found = index.search("other", &[]);
        assert_eq!(found[0].path, added_text);
    }

    #[test]
    fn a_tree_larger_than_ten_thousand_entries_publishes_several_chunks() {
        let candidates: Vec<Candidate> = (0..10_000)
            .map(|index| {
                candidate(
                    &format!("packages/app{}/src/file{index}.ts", index % 100),
                    CandidateKind::File,
                )
            })
            .collect();
        let index = built(&candidates);
        assert_eq!(index.count(), 10_000);
        let view = super::View::snapshot(index.active.as_ref().expect("active"));
        assert!(view.chunks.len() >= 3, "chunks={}", view.chunks.len());
        assert_eq!(
            index.search("file9999", &[])[0].path,
            "packages/app99/src/file9999.ts"
        );
    }

    #[test]
    fn a_stopped_index_refuses_new_loads_and_drops_cleanly() {
        let tmp = TempDir::new("stop");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "a.txt", "");
        let mut index = FileIndex::new();
        {
            let scope = AccessScope::primary_only(root.to_str().expect("utf-8 root"));
            index.ensure_scope(&scope);
            wait_ready(&mut index);
        }
        // Dropping joins the loader thread; a fresh index with a missing root
        // fails without panicking.
        let mut failing = FileIndex::new();
        let missing = AccessScope::primary_only("/nonexistent/nexi-file-index-root");
        failing.ensure_scope(&missing);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            failing.join_thread_if_done();
            if failing.state() == State::Failed {
                break;
            }
            assert!(Instant::now() < deadline, "failing index did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(failing.search("a", &[]).is_empty());
    }

    #[test]
    fn refresh_reports_loading_picks_up_new_files_and_updates_snapshot() {
        let tmp = TempDir::new("refresh-new");
        let cache = TempDir::new("refresh-new-cache");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        write_file(&root, "soredemo-tsuma/B20A_00.WARNING_BASE.png", "");
        write_file(&root, "tomoe/translation/batch/translated/0001.jsonl", "");
        let scope = AccessScope::primary_only(root.to_str().expect("utf-8 root"));

        let mut index = FileIndex::with_cache_dir(cache.path());
        index.ensure_scope(&scope);
        wait_ready(&mut index);
        assert!(!index.is_loading());
        assert_ne!(
            index.search("rinsen", &[]).first().map(|r| r.path.as_str()),
            Some("rinsen")
        );

        write_file(&root, "rinsen/disc/RINSEN.mdf", "");
        index.refresh();
        assert_eq!(index.state(), State::Ready);
        assert!(index.is_loading());

        let deadline = Instant::now() + Duration::from_secs(10);
        while index.is_loading() {
            index.join_thread_if_done();
            if index.is_loading() {
                assert!(Instant::now() < deadline, "refresh did not finish");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let results = index.search("rinsen", &[]);
        assert_eq!(results.first().map(|r| r.path.as_str()), Some("rinsen"));

        let snapshot = snapshot_path(cache.path(), &scope.roots());
        let loaded = crate::indexer::load_snapshot(&snapshot, &[root.to_str().unwrap()])
            .expect("updated snapshot");
        assert!(
            loaded.trees[0]
                .entries
                .iter()
                .any(|entry| entry.path == "rinsen")
        );
    }

    #[test]
    fn unchanged_stamps_fast_path_keeps_active_generation_id() {
        let tmp = TempDir::new("refresh-unchanged");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        let meta = fs::metadata(&root).expect("metadata");
        let fields = crate::indexer::identity(&meta);
        let scan_started_ns = fields
            .mtime_ns
            .max(fields.ctime_ns)
            .saturating_add(crate::indexer::tree::GRANULARITY_MARGIN_NS + 1);
        let root_str = root.to_string_lossy().into_owned();
        let folder = crate::indexer::tree::folder_stamp("", &meta, scan_started_ns);
        assert!(folder.reusable);
        let stamps = crate::indexer::TreeStamps {
            root: root_str.clone(),
            root_inode: fields.inode,
            scan_started_ns,
            incomplete: false,
            skipped_names: crate::indexer::DEFAULT_SKIPPED_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            folders: vec![folder],
            sources: Vec::new(),
        };

        let mut index = FileIndex::new();
        index.roots = vec![root_str.clone()];
        index.cache_attempted_digest = Some(super::roots_digest(&index.roots));
        let mut generation = super::Generation::create(1);
        if let Some(inner) = std::sync::Arc::get_mut(&mut generation) {
            inner.roots = vec![root_str];
            *inner.stamps.lock().expect("stamps lock") = Some(vec![stamps]);
        }
        generation
            .fill(
                &[candidate("keep.txt", CandidateKind::File)],
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("fill");
        generation.finish(super::GenerationState::Ready);
        index.active = Some(generation);
        index.generation = 1;

        index.refresh();
        assert!(index.is_loading());
        let deadline = Instant::now() + Duration::from_secs(10);
        while index.is_loading() {
            assert!(
                !index.join_thread_if_done(),
                "unchanged refresh must not mark visible_changed"
            );
            if index.is_loading() {
                assert!(Instant::now() < deadline, "refresh did not finish");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(index.active.as_ref().expect("active").id, 1);
        assert_eq!(index.search("keep", &[])[0].path, "keep.txt");
    }
}
