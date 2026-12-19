//! Workspace file index and `@`-mention completion for Nexi Agent.
//!
//! This crate is a port of fx's file index
//! (<https://github.com/vercel-labs/fx>, commit
//! `e3712e71ca95c9757da7adefd3fdf3d80b257342`, Copyright 2025 Vercel, Inc.,
//! licensed under the Apache License, Version 2.0; see
//! `LICENSE-APACHE-2.0`). Credit for the algorithm, its layers and its limits
//! belongs to the fx authors. The changes made here are listed in `README.md`.
//!
//! It keeps fx's layers and limits:
//!
//! - [`indexer`]: lists roots through git's ignore rules read as data, with
//!   per-root trees, stamps and a saved-snapshot cache.
//! - [`rank`]: fzf v2 path-scheme scoring with an exact best-placement search.
//! - [`index`]: the background file index, its generations, and `@` search.
//! - [`path_completion`]: explicit-path queries (`~/`, `/`, `./`, `../`),
//!   which list one folder instead of searching the index.

pub mod fold;
pub mod index;
pub mod indexer;
pub mod path_completion;
pub mod rank;
pub mod sha256;
pub mod text;

pub use index::{
    AGENT_FILE_PATHS, AccessScope, AdditionalDirectory, Candidate, CandidateKind, FileIndex,
    MAX_ADDITIONAL_DIRECTORIES, MAX_INDEXED_FILES, MAX_PATH_LEN, MAX_RECENT_CANDIDATES,
    MAX_RECENT_PATHS, MAX_SEARCH_RESULTS, MAX_SORTED_RUNS, PICKER_CAPACITY, Revision, ScopeError,
    SearchError, SearchResult, State, snapshot_path,
};
pub use indexer::{
    CANDIDATE_CAP, COLLECT_FACTOR, DEFAULT_SKIPPED_NAMES, Entry, FolderStamp, Kind, ScanError,
    Snapshot, SourceStamp, Tree, scan,
};
pub use path_completion::{
    Error as PathCompletionError, QueryMode, complete, complete_cancellable,
    is_current_candidate_kind, is_current_candidate_kind_in, parse_explicit_query, query_mode,
};
pub use rank::{MatchScore, MatchSpan, NameQuery};
