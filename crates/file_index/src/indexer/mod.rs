//! Native workspace indexer: which files and folders exist under a set of
//! roots, decided by git's ignore rules read as data. Ported from fx's
//! `src/core/indexer/` (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). It never starts a process, so a repository's
//! configuration cannot make it run a program.
//!
//! Layers, lowest first:
//! - [`wildmatch`]: git's wildmatch, for ignore patterns and include conditions.
//! - [`ignore`]: gitignore pattern lists and exclusion decisions.
//! - [`bounded_read`]: capped reads of untrusted metadata files.
//! - [`layout`]: git's repository discovery, from `.git` directories and files.
//! - [`config`]: git config as data, for the settings that shape a listing.
//! - [`git_index`]: `.git/index` as data, for tracked paths and gitlinks.
//! - [`sources`]: the ignore sources in git's precedence.
//! - [`tree`]: one root's listing with the stamps that prove it is current.
//! - [`scan`]: the walk that produces a [`Tree`].
//! - [`snapshot`]: the saved trees that let `@` paint at launch.

pub mod bounded_read;
pub mod config;
pub mod git_index;
pub mod ignore;
pub mod layout;
pub mod scan;
pub mod snapshot;
pub mod sources;
pub mod tree;
pub mod wildmatch;

pub use scan::{
    CANDIDATE_CAP, COLLECT_FACTOR, DEFAULT_SKIPPED_NAMES, MAX_PATH_BYTES, MAX_WORKERS, Options,
    ScanError, ScanResult, scan,
};
pub use snapshot::{Snapshot, load as load_snapshot, save as save_snapshot};
pub use sources::Unavailable;
pub use tree::{
    Entry, FolderStamp, Kind, SourceStamp, Tree, TreeStamps, identity, is_current,
    stamps_are_current,
};
