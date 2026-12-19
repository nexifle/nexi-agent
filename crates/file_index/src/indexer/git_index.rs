//! Ported from fx (https://github.com/vercel-labs/fx), `src/core/indexer/git_index.zig`
//! at commit e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! licensed under the Apache License, Version 2.0 (see LICENSE-APACHE-2.0).
//! Changes: translated from Zig to Rust; reads through std::fs instead of fx's
//! bounded-read wrapper.
//!
//! git's index file (`.git/index`) read as data: which paths are tracked and
//! which are gitlinks (submodules). Versions 2 to 4 and SHA-1 or SHA-256
//! object ids are supported. Every read is bounds-checked, so a truncated or
//! hostile file is reported as unreadable instead of being trusted.

use std::io::Read;
use std::path::Path;

/// The index is never read beyond this size.
pub const MAX_INDEX_BYTES: usize = 128 * 1024 * 1024;

const MODE_TYPE_MASK: u32 = 0o170000;
const MODE_GITLINK: u32 = 0o160000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HashFormat {
    Sha1,
    Sha256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the worktree root, as stored in the index.
    pub path: Vec<u8>,
    pub gitlink: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    /// In index order (sorted by path). Unmerged paths appear once.
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    /// No index file: a repository with nothing staged yet.
    Missing,
    Index(Index),
    /// Static string naming why the index cannot be used.
    Unavailable(&'static str),
}

/// Reads and parses the index at `path`, capped at `max_bytes` (and at
/// MAX_INDEX_BYTES). Missing file is `Missing`; unreadable, non-regular,
/// symlinked, oversized or malformed files are `Unavailable(reason)`.
pub fn read(path: &Path, hash: HashFormat, max_bytes: usize) -> Outcome {
    let limit = max_bytes.min(MAX_INDEX_BYTES);
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => return missing_or_unavailable(err),
    };
    // A final symlink is never followed: only a regular file at `path` itself
    // is read, so a FIFO or device is refused without blocking.
    if !meta.file_type().is_file() {
        return Outcome::Unavailable("not_regular_file");
    }
    if meta.len() > limit as u64 {
        return Outcome::Unavailable("too_large");
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) => return missing_or_unavailable(err),
    };
    // Check the opened file too, so a path swapped between the stat and the
    // open is still refused.
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return Outcome::Unavailable(error_reason(err.kind())),
    };
    if !meta.is_file() {
        return Outcome::Unavailable("not_regular_file");
    }
    if meta.len() > limit as u64 {
        return Outcome::Unavailable("too_large");
    }
    // One byte past the limit shows whether the file grew since the stat.
    let mut data = Vec::with_capacity(meta.len() as usize);
    let mut reader = file.take(limit as u64 + 1);
    if let Err(err) = reader.read_to_end(&mut data) {
        return Outcome::Unavailable(error_reason(err.kind()));
    }
    if data.len() > limit {
        return Outcome::Unavailable("too_large");
    }
    parse(&data, hash)
}

/// Maps a stat or open failure: an absent path is a repository with nothing
/// staged yet, anything else names the error kind.
fn missing_or_unavailable(err: std::io::Error) -> Outcome {
    match err.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => Outcome::Missing,
        kind => Outcome::Unavailable(error_reason(kind)),
    }
}

/// Names the error kind as a static string, the way fx reports `@errorName`.
fn error_reason(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::NotADirectory => "not_a_directory",
        std::io::ErrorKind::IsADirectory => "is_a_directory",
        std::io::ErrorKind::InvalidInput => "invalid_input",
        std::io::ErrorKind::InvalidData => "invalid_data",
        std::io::ErrorKind::Interrupted => "interrupted",
        std::io::ErrorKind::WouldBlock => "would_block",
        std::io::ErrorKind::TimedOut => "timed_out",
        _ => "io_error",
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Some(bytes)
    }

    fn int_u16(&mut self) -> Option<u16> {
        let bytes = self.take(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn int_u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// git's decode_varint, used by v4 path compression.
    fn varint(&mut self) -> Option<usize> {
        let mut byte = self.take(1)?[0];
        let mut value: usize = (byte & 0x7f) as usize;
        while byte & 0x80 != 0 {
            value = value.checked_add(1)?;
            if value > usize::MAX >> 7 {
                return None;
            }
            byte = self.take(1)?[0];
            value = (value << 7) | (byte & 0x7f) as usize;
        }
        Some(value)
    }
}

/// Parses the index bytes. Exposed for tests and snapshot-free callers.
pub fn parse(data: &[u8], hash: HashFormat) -> Outcome {
    let hash_len: usize = match hash {
        HashFormat::Sha1 => 20,
        HashFormat::Sha256 => 32,
    };
    if data.len() < 12 + hash_len {
        return Outcome::Unavailable("index_truncated");
    }
    // The trailing checksum is not verified; every field below is bounds-checked.
    let mut reader = Reader {
        data: &data[..data.len() - hash_len],
        pos: 0,
    };
    let Some(signature) = reader.take(4) else {
        return Outcome::Unavailable("index_truncated");
    };
    if signature != b"DIRC" {
        return Outcome::Unavailable("index_signature");
    }
    let Some(version) = reader.int_u32() else {
        return Outcome::Unavailable("index_truncated");
    };
    if !(2..=4).contains(&version) {
        return Outcome::Unavailable("index_version");
    }
    let Some(count) = reader.int_u32() else {
        return Outcome::Unavailable("index_truncated");
    };
    let count = count as usize;
    // The smallest v4 entry is 40 + hash + 2 + 1 + 1 bytes.
    if count > reader.remaining() / (44 + hash_len) {
        return Outcome::Unavailable("index_truncated");
    }

    let mut entries: Vec<Entry> = Vec::with_capacity(count);
    let mut previous: Vec<u8> = Vec::new();
    let mut path_buffer: Vec<u8> = Vec::new();
    for _ in 0..count {
        let start = reader.pos;
        if reader.take(24).is_none() {
            return Outcome::Unavailable("index_truncated");
        }
        let Some(mode) = reader.int_u32() else {
            return Outcome::Unavailable("index_truncated");
        };
        if reader.take(12 + hash_len).is_none() {
            return Outcome::Unavailable("index_truncated");
        }
        let Some(flags) = reader.int_u16() else {
            return Outcome::Unavailable("index_truncated");
        };
        if flags & 0x4000 != 0 {
            if version < 3 {
                return Outcome::Unavailable("index_extended_flags");
            }
            if reader.int_u16().is_none() {
                return Outcome::Unavailable("index_truncated");
            }
        }
        let stage = (flags >> 12) & 0x3;

        let data = reader.data;
        let path: Vec<u8> = if version == 4 {
            let Some(strip) = reader.varint() else {
                return Outcome::Unavailable("index_prefix");
            };
            if strip > previous.len() {
                return Outcome::Unavailable("index_prefix");
            }
            let rest = &data[reader.pos..];
            let Some(end) = rest.iter().position(|&byte| byte == 0) else {
                return Outcome::Unavailable("index_truncated");
            };
            path_buffer.clear();
            path_buffer.extend_from_slice(&previous[..previous.len() - strip]);
            path_buffer.extend_from_slice(&rest[..end]);
            reader.pos += end + 1;
            path_buffer.clone()
        } else {
            let rest = &data[reader.pos..];
            let Some(end) = rest.iter().position(|&byte| byte == 0) else {
                return Outcome::Unavailable("index_truncated");
            };
            let name = &rest[..end];
            // Entries are padded with 1 to 8 NUL bytes to a multiple of 8.
            let fixed = reader.pos - start;
            let size = (fixed + name.len() + 8) & !0x7usize;
            if size > data.len() - start {
                return Outcome::Unavailable("index_truncated");
            }
            reader.pos = start + size;
            name.to_vec()
        };
        previous.clear();
        previous.extend_from_slice(&path);
        if path.is_empty() {
            return Outcome::Unavailable("index_empty_path");
        }
        // Unmerged paths carry stages 1 to 3 in sequence; keep the first.
        if stage != 0 && entries.last().is_some_and(|last| last.path == path) {
            continue;
        }
        entries.push(Entry {
            path,
            gitlink: mode & MODE_TYPE_MASK == MODE_GITLINK,
        });
    }

    // Extensions follow the entries. One starting with an upper-case letter is
    // optional; any other is required and changes how entries must be read.
    while reader.pos < reader.data.len() {
        let Some(name) = reader.take(4) else {
            return Outcome::Unavailable("index_truncated");
        };
        let Some(size) = reader.int_u32() else {
            return Outcome::Unavailable("index_truncated");
        };
        if !name[0].is_ascii_uppercase() {
            if name == b"link" {
                return Outcome::Unavailable("index_split");
            }
            if name == b"sdir" {
                return Outcome::Unavailable("index_sparse");
            }
            return Outcome::Unavailable("index_required_extension");
        }
        // `size` is a u32, so it always fits in a usize on the targets we build for.
        if reader.take(size as usize).is_none() {
            return Outcome::Unavailable("index_truncated");
        }
    }
    Outcome::Index(Index { entries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A test entry as git would store it. Test support only.
    struct TestEntry {
        path: &'static [u8],
        mode: u32,
        stage: u8,
    }

    const fn file(path: &'static [u8]) -> TestEntry {
        TestEntry {
            path,
            mode: 0o100644,
            stage: 0,
        }
    }

    const fn staged(path: &'static [u8], stage: u8) -> TestEntry {
        TestEntry {
            path,
            mode: 0o100644,
            stage,
        }
    }

    /// Builds an index the way git lays it out. Test support only.
    fn build_for_test(
        version: u32,
        hash: HashFormat,
        entries: &[TestEntry],
        extensions: &[u8],
    ) -> Vec<u8> {
        let hash_len: usize = if hash == HashFormat::Sha1 { 20 } else { 32 };
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"DIRC");
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        let mut previous: &[u8] = b"";
        for entry in entries {
            let start = out.len();
            out.resize(out.len() + 24, 0);
            out.extend_from_slice(&entry.mode.to_be_bytes());
            out.resize(out.len() + 12 + hash_len, 0);
            let name_len = entry.path.len().min(0xfff) as u16;
            out.extend_from_slice(&((entry.stage as u16) << 12 | name_len).to_be_bytes());
            if version == 4 {
                let mut common = 0;
                while common < previous.len()
                    && common < entry.path.len()
                    && previous[common] == entry.path[common]
                {
                    common += 1;
                }
                append_varint(&mut out, previous.len() - common);
                out.extend_from_slice(&entry.path[common..]);
                out.push(0);
            } else {
                out.extend_from_slice(entry.path);
                let fixed = out.len() - start - entry.path.len();
                let size = (fixed + entry.path.len() + 8) & !0x7usize;
                out.resize(start + size, 0);
            }
            previous = entry.path;
        }
        out.extend_from_slice(extensions);
        out.resize(out.len() + hash_len, 0xab);
        out
    }

    /// git's encode_varint.
    fn append_varint(out: &mut Vec<u8>, value: usize) {
        let mut buffer = [0u8; 16];
        let mut pos = buffer.len() - 1;
        let mut remaining = value;
        buffer[pos] = (remaining & 0x7f) as u8;
        loop {
            remaining >>= 7;
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            pos -= 1;
            buffer[pos] = 0x80 | (remaining & 0x7f) as u8;
        }
        out.extend_from_slice(&buffer[pos..]);
    }

    /// Builds a one-entry index whose entry carries the extended flags, which
    /// `build_for_test` never writes.
    fn build_single_extended_for_test(version: u32, path: &[u8], hash: HashFormat) -> Vec<u8> {
        let hash_len: usize = if hash == HashFormat::Sha1 { 20 } else { 32 };
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"DIRC");
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        let start = out.len();
        out.resize(out.len() + 24, 0);
        out.extend_from_slice(&0o100644u32.to_be_bytes());
        out.resize(out.len() + 12 + hash_len, 0);
        out.extend_from_slice(&(0x4000u16 | path.len() as u16).to_be_bytes());
        out.extend_from_slice(&0x8000u16.to_be_bytes());
        out.extend_from_slice(path);
        let fixed = out.len() - start - path.len();
        let size = (fixed + path.len() + 8) & !0x7usize;
        out.resize(start + size, 0);
        out.resize(out.len() + hash_len, 0xab);
        out
    }

    fn expect_paths(outcome: Outcome, expected: &[&[u8]], gitlinks: &[&[u8]]) {
        let entries = match outcome {
            Outcome::Index(index) => index.entries,
            other => panic!("expected an index, got {other:?}"),
        };
        assert_eq!(expected.len(), entries.len());
        for (want, entry) in expected.iter().zip(&entries) {
            assert_eq!(*want, entry.path.as_slice());
            let is_link = gitlinks.contains(want);
            assert_eq!(
                is_link,
                entry.gitlink,
                "gitlink flag for {:?}",
                String::from_utf8_lossy(want)
            );
        }
    }

    fn expect_unavailable(outcome: Outcome, reason: &str) {
        match outcome {
            Outcome::Unavailable(actual) => assert_eq!(actual, reason),
            other => panic!("expected unavailable({reason}), got {other:?}"),
        }
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// A unique temporary directory that removes itself on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi_git_index_test_{}_{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.join(name);
            std::fs::write(&path, data).expect("write temp file");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn index_reader_handles_versions_2_to_4_both_hash_formats_gitlinks_and_unmerged_paths() {
        let entries = [
            file(b"a.txt"),
            staged(b"conflict", 1),
            staged(b"conflict", 2),
            staged(b"conflict", 3),
            TestEntry {
                path: b"dir/deep/file.zig",
                mode: 0o100755,
                stage: 0,
            },
            TestEntry {
                path: b"dir/deep/link",
                mode: 0o120000,
                stage: 0,
            },
            TestEntry {
                path: b"mod",
                mode: 0o160000,
                stage: 0,
            },
        ];
        let expected: &[&[u8]] = &[
            b"a.txt",
            b"conflict",
            b"dir/deep/file.zig",
            b"dir/deep/link",
            b"mod",
        ];
        for version in [2u32, 3, 4] {
            for hash in [HashFormat::Sha1, HashFormat::Sha256] {
                let data = build_for_test(version, hash, &entries, b"TREE\x00\x00\x00\x02ab");
                expect_paths(parse(&data, hash), expected, &[b"mod"]);
            }
        }
    }

    #[test]
    fn read_reports_missing_index_regular_file_policy_and_unusable_content() {
        let tmp = TempDir::new();
        let good_bytes = build_for_test(2, HashFormat::Sha1, &[file(b"a.txt")], b"");
        let good = tmp.write("good", &good_bytes);
        expect_paths(
            read(&good, HashFormat::Sha1, MAX_INDEX_BYTES),
            &[b"a.txt"],
            &[],
        );

        // "not an index" is shorter than the header, so it is reported truncated.
        let bad = tmp.write("bad", b"not an index");
        expect_unavailable(
            read(&bad, HashFormat::Sha1, MAX_INDEX_BYTES),
            "index_truncated",
        );

        // No file at all means a repository with nothing staged yet.
        let missing = tmp.join("absent");
        assert!(matches!(
            read(&missing, HashFormat::Sha1, MAX_INDEX_BYTES),
            Outcome::Missing
        ));
        // A path below a file is not a directory either.
        assert!(matches!(
            read(&good.join("child"), HashFormat::Sha1, MAX_INDEX_BYTES),
            Outcome::Missing
        ));

        // A directory is not a regular file.
        let dir = tmp.join("dir");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        expect_unavailable(
            read(&dir, HashFormat::Sha1, MAX_INDEX_BYTES),
            "not_regular_file",
        );

        // A file over the cap is refused rather than truncated.
        expect_unavailable(
            read(&good, HashFormat::Sha1, good_bytes.len() - 1),
            "too_large",
        );
        expect_unavailable(read(&good, HashFormat::Sha1, 0), "too_large");
        // A cap above MAX_INDEX_BYTES is clamped, not rejected.
        expect_paths(read(&good, HashFormat::Sha1, usize::MAX), &[b"a.txt"], &[]);

        #[cfg(unix)]
        {
            // A final symlink is not followed, even when it points at an index.
            let link = tmp.join("link");
            std::os::unix::fs::symlink(&good, &link).expect("create symlink");
            expect_unavailable(
                read(&link, HashFormat::Sha1, MAX_INDEX_BYTES),
                "not_regular_file",
            );
            // A dangling link is present as a link, not missing.
            let dangling = tmp.join("dangling");
            std::os::unix::fs::symlink(tmp.join("absent"), &dangling).expect("create symlink");
            expect_unavailable(
                read(&dangling, HashFormat::Sha1, MAX_INDEX_BYTES),
                "not_regular_file",
            );
        }
    }

    #[test]
    fn index_reader_rejects_truncated_hostile_and_unsupported_indexes() {
        let entries = [file(b"a.txt"), file(b"b/c.txt")];
        let good = build_for_test(2, HashFormat::Sha1, &entries, b"");
        expect_paths(parse(&good, HashFormat::Sha1), &[b"a.txt", b"b/c.txt"], &[]);

        // Every truncation point is reported, never read past.
        for len in 0..good.len() - 1 {
            assert!(
                !matches!(parse(&good[..len], HashFormat::Sha1), Outcome::Index(_)),
                "truncated index of {len} bytes was accepted"
            );
        }
        let v4 = build_for_test(4, HashFormat::Sha1, &entries, b"");
        expect_paths(parse(&v4, HashFormat::Sha1), &[b"a.txt", b"b/c.txt"], &[]);
        for len in 0..v4.len() - 1 {
            assert!(
                !matches!(parse(&v4[..len], HashFormat::Sha1), Outcome::Index(_)),
                "truncated v4 index of {len} bytes was accepted"
            );
        }

        let mut bad_signature = good.clone();
        bad_signature[0] = b'X';
        expect_unavailable(parse(&bad_signature, HashFormat::Sha1), "index_signature");
        let mut bad_version = good.clone();
        bad_version[4..8].copy_from_slice(&9u32.to_be_bytes());
        expect_unavailable(parse(&bad_version, HashFormat::Sha1), "index_version");
        let mut huge_count = good.clone();
        huge_count[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        expect_unavailable(parse(&huge_count, HashFormat::Sha1), "index_truncated");

        let split = build_for_test(2, HashFormat::Sha1, &entries, b"link\x00\x00\x00\x00");
        expect_unavailable(parse(&split, HashFormat::Sha1), "index_split");
        let sparse = build_for_test(2, HashFormat::Sha1, &entries, b"sdir\x00\x00\x00\x00");
        expect_unavailable(parse(&sparse, HashFormat::Sha1), "index_sparse");
        let required = build_for_test(2, HashFormat::Sha1, &entries, b"abcd\x00\x00\x00\x00");
        expect_unavailable(
            parse(&required, HashFormat::Sha1),
            "index_required_extension",
        );
        let oversized_extension =
            build_for_test(2, HashFormat::Sha1, &entries, b"TREE\x7f\xff\xff\xff");
        expect_unavailable(
            parse(&oversized_extension, HashFormat::Sha1),
            "index_truncated",
        );

        let mut bad_prefix = v4.clone();
        // The second entry's strip count, just before its stored suffix, would
        // remove more than the previous path holds.
        let suffix = find_subslice(&bad_prefix, b"b/c.txt").expect("the second path is stored");
        bad_prefix[suffix - 1] = 0x7f;
        expect_unavailable(parse(&bad_prefix, HashFormat::Sha1), "index_prefix");
    }

    #[test]
    fn unmerged_entries_keep_only_the_first_stage_of_each_path() {
        let entries = [
            file(b"a"),
            staged(b"a", 2),
            staged(b"b", 1),
            staged(b"b", 2),
            staged(b"c", 3),
        ];
        let expected: &[&[u8]] = &[b"a", b"b", b"c"];
        for version in [2u32, 4] {
            let data = build_for_test(version, HashFormat::Sha1, &entries, b"");
            expect_paths(parse(&data, HashFormat::Sha1), expected, &[]);
        }

        // A lone staged entry for a new path is kept.
        let lone = [staged(b"only", 3)];
        let data = build_for_test(2, HashFormat::Sha1, &lone, b"");
        expect_paths(parse(&data, HashFormat::Sha1), &[b"only"], &[]);
    }

    #[test]
    fn entries_are_padded_to_a_multiple_of_eight_bytes() {
        // A SHA-1 v2 entry header is 62 bytes, so a 10-byte path already ends
        // on an 8-byte boundary and takes the full 8 NUL bytes, while a 9-byte
        // path takes 1 NUL.
        let entries = [file(b"0123456789"), file(b"012345678")];
        let data = build_for_test(2, HashFormat::Sha1, &entries, b"");
        assert_eq!(data.len(), 12 + 80 + 72 + 20);
        let expected: &[&[u8]] = &[b"0123456789", b"012345678"];
        for version in [2u32, 3, 4] {
            for hash in [HashFormat::Sha1, HashFormat::Sha256] {
                let data = build_for_test(version, hash, &entries, b"");
                expect_paths(parse(&data, hash), expected, &[]);
            }
        }
        // The parser rejected nothing, and a name of every length in an
        // 8-byte window round-trips.
        for len in 1..=17usize {
            let name = vec![b'x'; len];
            let leaked: &'static [u8] = Box::leak(name.into_boxed_slice());
            let entries = [file(leaked)];
            let data = build_for_test(2, HashFormat::Sha1, &entries, b"");
            expect_paths(parse(&data, HashFormat::Sha1), &[leaked], &[]);
        }
    }

    #[test]
    fn v4_prefix_compression_round_trips() {
        let entries = [
            file(b"src/a.rs"),
            file(b"src/b.rs"),
            file(b"src/deep/c.rs"),
            file(b"other"),
        ];
        let expected: &[&[u8]] = &[b"src/a.rs", b"src/b.rs", b"src/deep/c.rs", b"other"];
        let data = build_for_test(4, HashFormat::Sha1, &entries, b"");
        expect_paths(parse(&data, HashFormat::Sha1), expected, &[]);
        // v4 drops the 8-byte padding, so it is smaller than v2 for the same entries.
        let v2 = build_for_test(2, HashFormat::Sha1, &entries, b"");
        assert!(data.len() < v2.len());
    }

    #[test]
    fn empty_paths_are_refused() {
        let empty = [file(b"")];
        let data = build_for_test(2, HashFormat::Sha1, &empty, b"");
        expect_unavailable(parse(&data, HashFormat::Sha1), "index_empty_path");
        let data = build_for_test(4, HashFormat::Sha1, &empty, b"");
        expect_unavailable(parse(&data, HashFormat::Sha1), "index_empty_path");
        // Present after a valid entry, the empty path is still refused.
        let data = build_for_test(4, HashFormat::Sha1, &[file(b"a"), file(b"")], b"");
        expect_unavailable(parse(&data, HashFormat::Sha1), "index_empty_path");
    }

    #[test]
    fn extended_flags_are_refused_before_version_3_and_followed_from_version_3() {
        // The extended flag on a version 2 entry is refused by the version.
        let mut v2 = build_for_test(2, HashFormat::Sha1, &[file(b"a.txt")], b"");
        let sha1_flags = 12 + 24 + 4 + 12 + 20;
        v2[sha1_flags..sha1_flags + 2].copy_from_slice(&(0x4000u16 | 5).to_be_bytes());
        expect_unavailable(parse(&v2, HashFormat::Sha1), "index_extended_flags");

        // On version 3 the same flag is followed by two bytes of extended flags.
        for hash in [HashFormat::Sha1, HashFormat::Sha256] {
            let v3 = build_single_extended_for_test(3, b"a.txt", hash);
            expect_paths(parse(&v3, hash), &[b"a.txt"], &[]);
        }
        // A v3 entry whose extended flags are cut short is truncated.
        let v3 = build_single_extended_for_test(3, b"a.txt", HashFormat::Sha1);
        let flags = 12 + 24 + 4 + 12 + 20;
        let mut cut = v3.clone();
        cut.drain(flags + 2..flags + 4);
        expect_unavailable(parse(&cut, HashFormat::Sha1), "index_truncated");
    }
}
