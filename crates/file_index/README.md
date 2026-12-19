# nexi_file_index

Workspace file index, fuzzy ranking and `@`-mention completion for Nexi Agent.

> **Credits.** This crate is a Rust port of the file index of
> [fx](https://github.com/vercel-labs/fx) (commit
> `e3712e71ca95c9757da7adefd3fdf3d80b257342`, Copyright 2025 Vercel, Inc.),
> licensed under the Apache License, Version 2.0. The algorithm, its layers and
> its limits are fx's work; every source file that was ported carries the
> upstream path and commit in its header. See `LICENSE-APACHE-2.0`. The Unicode
> simple case-fold table comes from the Unicode Character Database and is used
> under <https://www.unicode.org/license.txt>.

## What it does

An `@` query in the composer has two shapes, and each has its own lookup:

| Query | Lookup | Source |
|---|---|---|
| `@main.rs`, `@scwfi` (no separator) | the in-memory **file index** | a snapshot of every root of the scope |
| `@~/Dow`, `@/tmp/x`, `@./`, `@../shared/`, `@src/core/` | a one-folder **listing** | `readdir` of exactly that folder |
| `@core/workspace/file` naming no folder | falls back to the **file index** | `Error::FolderMissing` says so |

The index is built in the background, published progressively while it loads,
and can paint from a saved snapshot before the first scan finishes.

## Layers

The crate keeps fx's layering, one module per upstream file:

| This crate | fx (`src/core/...`) | Role |
|---|---|---|
| `indexer::wildmatch` | `indexer/wildmatch.zig` | git's wildmatch for ignore patterns and include conditions |
| `indexer::ignore` | `indexer/ignore.zig` | gitignore pattern lists, negation, precedence |
| `indexer::bounded_read` | `indexer/bounded_read.zig` | capped reads of untrusted metadata files |
| `indexer::layout` | `indexer/layout.zig` | git repository discovery (`.git` dir/file, `commondir`) |
| `indexer::config` | `indexer/git_config.zig` | git config as data: scopes, includes, ignore settings |
| `indexer::git_index` | `indexer/git_index.zig` | `.git/index` v2–v4, SHA-1/SHA-256, gitlinks |
| `indexer::sources` | `indexer/sources.zig` | ignore sources in git's precedence |
| `indexer::tree` | `indexer/tree.zig` | one root's listing plus the stamps that prove it current |
| `indexer::scan` | `indexer/scan.zig` | the walk that produces a `Tree` |
| `indexer::snapshot` | `indexer/snapshot.zig` | saved trees (format v4) for the first paint |
| `rank` | `workspace/file_index.zig` (scoring) | fzf v2 path-scheme scoring, exact best placement |
| `index` | `workspace/file_index.zig` (index) | generations, background loader, `@` search |
| `path_completion` | `workspace/path_completion.zig` | explicit-path queries and folder listing |
| `fold` | `workspace/unicode_simple_fold.zig` | Unicode 17.0 simple case folding |
| `text` | `shared/text_utils.zig`, `input/file_picker_path.zig` | terminal-safe path rules |
| `sha256` | Zig standard library | the snapshot digest |

## Limits (identical to fx)

| Limit | Value |
|---|---|
| indexed files (folder rows do not count) | 100 000 |
| longest path or query kept | 2048 bytes |
| results per search | 64 |
| picker rows | 32 |
| additional directories per scope | 16 |
| recent paths considered / looked up | 8 / 16 |
| sorted runs per generation | 17 (one per root) |
| collection limit (folders) | 4 × `candidate_cap` |
| stamp granularity margin | 2 s |
| snapshot file cap | 64 MiB |
| pattern file cap | 1 MiB |
| git config: file cap / total bytes / files / include depth | 1 MiB / 1 MiB / 64 / 10 |
| `.git/index` cap | 128 MiB |
| wildmatch steps per match | 20 000 |
| alignment cells before the greedy fallback | 4096 |
| default skipped names outside a repository | `.git`, `.zig-cache`, `zig-out`, `node_modules`, `.next`, `dist`, `build`, `coverage` |

Memory, as in fx: `2 × path bytes + 13` bytes per entry (`paths`, `lower`,
`offsets`, `basename_starts`, `char_masks`, `kinds`). A 100 000-file repository
with 45-byte paths needs about 11 MiB, plus a second generation while a
refresh is in flight.

## The algorithm in one paragraph

Every path is stored pre-lowercased with a 26-bit letter bitmap, so a query
letter that the path lacks rejects it in O(1) before any scoring. The
survivors are scored with fzf's v2 path scheme (`score_match = 16`, gap
penalties, boundary/delimiter/camel bonuses, a `name_bonus = 4` for a match
inside the file name) by finding the **best placement** of the query: inside
the name, crossing from the folder into the name, or anywhere. The placement
search is an exact sparse dynamic program over positions where
`query[r] == text[i]`, carrying the run bonus fzf's consecutive rule needs in
one of four slots, bounded by a 4096-cell budget with a leftmost-greedy
fallback; highlight spans are rebuilt from that same placement. Only the best
64 results are kept in one pass, with pruning that turns off a placement kind
once the worst kept result has made it pointless. Recent paths whose name
matches are promoted below exact matches.

## Using it

```toml
# Cargo.toml
[dependencies]
nexi_file_index = { path = "crates/file_index" }
```

```rust
use nexi_file_index::{AccessScope, FileIndex, State, complete, query_mode, QueryMode};

let mut index = FileIndex::with_cache_dir(&cache_dir);
let mut scope = AccessScope::primary_only(&workspace_root);
scope.add_directory(&extra_root)?;
index.ensure_scope(&scope);

// In the frame loop: adopt a finished loader generation.
index.join_thread_if_done();

// Typing `@` in the composer:
let query = "scwfi";
let rows = match query_mode(query) {
    QueryMode::WorkspaceIndex => index.search(query, &recent_paths),
    QueryMode::ExplicitPath => complete(&workspace_root, home_dir, query)
        .unwrap_or_default(),
};
```

`FileIndex::search` returns owned `SearchResult { path, kind, matched_spans }`
rows (at most 64). `complete` returns owned rows for one folder (at most 32).
`FileIndex::state` and `FileIndex::revision` tell the UI whether to repaint.

## Where this port differs from fx

Kept on purpose: every layer, the scoring constants, the pruning rules, the
recent-path promotion, the empty-query listing, the snapshot format, and every
limit above. What is different:

- **No `unsafe`.** fx publishes lock-free parallel buffers with release/acquire
  atomics. This crate publishes immutable *chunks* of those buffers behind a
  mutex and clones the chunk list per search, which keeps progressive results
  without a data race. Search results own their paths and spans instead of
  borrowing the generation, so they carry no lifetime.
- **Paths are UTF-8 `String`s.** A file name that is not valid UTF-8 is skipped
  and marks the tree incomplete (fx lists raw bytes). A tracked path in
  `.git/index` that is not UTF-8 is skipped and marks the listing incomplete,
  and git config or `.gitignore` files that are not UTF-8 are reported
  unavailable, as fx reports an unreadable file.
- **Highlight spans approximate display clusters.** fx uses its full
  display-width table; this crate merges a base character with combining
  marks, variation selectors, joiners and tag characters, and treats emoji
  glue only through U+200D.
- **No filter-driver scan.** `loadRepositoryEveryInclude` and
  `filterDriverNames` exist in fx for tools that run git filters; the index
  never starts a process, so they are not ported.
- **Workers start immediately.** fx starts scan helpers once sixteen folders
  wait in the queue; this crate starts its pool right away. Output is sorted
  either way, and the collection limit can cut it the same way.
- **`listImmediateFiles` is not ported.** It serves a different picker path in
  fx; here an explicit path lists its folder directly.
- **No picker/UI state in the crate.** The 32-row window, `@` token parsing,
  the directory completion job, prompt-history scanning for recent paths and
  the picker's `stale` bookkeeping live outside this crate; Nexi's composer
  implements them in `src/chat/mention.rs` and `src/view/mention.rs`.
  Callers pass recent paths in and receive rows out.
- **Snapshot magic differs** (`nexi-file-index-v4` instead of
  `fx-file-index-v4`). The payload layout, digest placement and admission
  checks match fx's v4.

## Checks

```
cargo build --all-targets
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo test --all-targets
```
