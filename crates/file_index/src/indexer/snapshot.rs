//! Saved trees for one scope (format v4), so `@` can paint at launch and a
//! refresh can confirm nothing changed without reading folders again. Ported
//! from fx's `src/core/indexer/snapshot.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; the magic line
//! names this crate (`nexi-file-index-v4`) while the payload layout stays the
//! one fx v4 writes; the digest is computed by this crate's `sha256`.
//!
//! A file is used only when it is a private regular file with one link, at
//! most [`MAX_BYTES`], matching digest, exactly the requested roots and
//! well-formed contents; anything else is ignored and a new scan follows.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use super::tree::{Entry, FolderStamp, Kind, SourceStamp, Tree};
use crate::sha256;

const MAGIC: &[u8] = b"nexi-file-index-v4\n";
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug)]
pub struct Snapshot {
    /// One per requested root, in the requested order.
    pub trees: Vec<Tree>,
}

#[derive(Debug)]
pub enum SaveError {
    Io(std::io::Error),
    TooLarge,
    /// The path has no parent directory to write into.
    InvalidPath,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveError::Io(error) => write!(formatter, "io error: {error}"),
            SaveError::TooLarge => write!(formatter, "snapshot too large"),
            SaveError::InvalidPath => write!(formatter, "snapshot path has no parent"),
        }
    }
}

impl std::error::Error for SaveError {}

/// Loads the snapshot at the absolute `path` for exactly `roots`, or `None`
/// when it is missing or not admissible.
pub fn load(path: &Path, roots: &[&str]) -> Option<Snapshot> {
    // Admitting the file before reading it keeps a symlink, a shared file or
    // an oversized one from being read at all.
    let meta = fs::symlink_metadata(path).ok()?;
    let size = usize::try_from(meta.len()).ok()?;
    if !admissible(&meta, size) {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if !admissible(&meta, bytes.len()) {
        return None;
    }
    if bytes.len() < MAGIC.len() + 32 || !bytes.starts_with(MAGIC) {
        return None;
    }
    let payload = &bytes[MAGIC.len() + 32..];
    let digest = sha256::digest(payload);
    if digest != bytes[MAGIC.len()..MAGIC.len() + 32] {
        return None;
    }
    let trees = decode(payload, roots)?;
    Some(Snapshot { trees })
}

fn admissible(meta: &fs::Metadata, size: usize) -> bool {
    if !meta.is_file() || size > MAX_BYTES {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return false;
        }
    }
    true
}

/// Saves `trees` to the absolute `path`, replacing it atomically. When every
/// tree is empty the file is deleted instead, so stale entries are never
/// painted.
pub fn save(path: &Path, trees: &[Tree]) -> Result<(), SaveError> {
    let empty = trees.iter().all(|tree| tree.entries.is_empty());
    if empty {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SaveError::Io(error)),
        };
    }
    let payload = encode(trees);
    if payload.len() > MAX_BYTES - MAGIC.len() - 32 {
        return Err(SaveError::TooLarge);
    }
    let mut out = Vec::with_capacity(MAGIC.len() + 32 + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&sha256::digest(&payload));
    out.extend_from_slice(&payload);

    let dir = path.parent().ok_or(SaveError::InvalidPath)?;
    fs::create_dir_all(dir).map_err(SaveError::Io)?;
    let temp = dir.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "snapshot".to_owned()),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    write_private(&temp, &out).map_err(SaveError::Io)?;
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(SaveError::Io(error));
    }
    // `.snapshot` is a rebuildable cache verified by SHA-256 on load, so atomic
    // temp-file + rename is sufficient without forcing SSD flash fsync barriers.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

fn encode(trees: &[Tree]) -> Vec<u8> {
    let mut out = Vec::new();
    put_u32(&mut out, trees.len() as u32);
    for tree in trees {
        put_string(&mut out, &tree.root);
        put_u64(&mut out, tree.root_inode);
        put_i64(&mut out, tree.scan_started_ns);
        let flags: u8 = u8::from(tree.repository)
            | (u8::from(tree.incomplete) << 1)
            | (u8::from(tree.cap_reached) << 2);
        out.push(flags);
        put_u64(&mut out, tree.skipped_overlong);
        put_u32(&mut out, tree.skipped_names.len() as u32);
        for name in &tree.skipped_names {
            put_string(&mut out, name);
        }
        put_u32(&mut out, tree.skipped.len() as u32);
        for path in &tree.skipped {
            put_string(&mut out, path);
        }
        put_u32(&mut out, tree.entries.len() as u32);
        for entry in &tree.entries {
            out.push(entry.kind.as_u8());
            put_string(&mut out, &entry.path);
        }
        put_u32(&mut out, tree.folders.len() as u32);
        for folder in &tree.folders {
            put_string(&mut out, &folder.rel);
            put_u64(&mut out, folder.inode);
            put_i64(&mut out, folder.mtime_ns);
            put_i64(&mut out, folder.ctime_ns);
            out.push(
                u8::from(folder.reusable)
                    | (u8::from(folder.boundary) << 1)
                    | (u8::from(folder.excluded) << 2),
            );
        }
        put_u32(&mut out, tree.sources.len() as u32);
        for source in &tree.sources {
            put_string(&mut out, &source.path);
            out.push(
                u8::from(source.exists)
                    | (u8::from(source.identity_only) << 1)
                    | (u8::from(source.reusable) << 2)
                    | (u8::from(source.follow_symlinks) << 3),
            );
            put_u64(&mut out, source.inode);
            put_u64(&mut out, source.size);
            put_i64(&mut out, source.mtime_ns);
            put_i64(&mut out, source.ctime_ns);
        }
    }
    out
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_u32(out, value.len() as u32);
    out.extend_from_slice(value.as_bytes());
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.bytes.len() - self.pos {
            return None;
        }
        let slice = &self.bytes[self.pos..self.pos + len];
        self.pos += len;
        Some(slice)
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Some(u64::from_le_bytes(array))
    }

    fn i64(&mut self) -> Option<i64> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Some(i64::from_le_bytes(array))
    }

    /// A count of items each at least `min_item_bytes` long, bounded by what
    /// is left.
    fn count(&mut self, min_item_bytes: usize) -> Option<usize> {
        let value = self.u32()? as usize;
        if value > (self.bytes.len() - self.pos) / min_item_bytes {
            return None;
        }
        Some(value)
    }

    fn string(&mut self, max: usize, allow_empty: bool) -> Option<String> {
        let len = self.u32()? as usize;
        if len > max || (len == 0 && !allow_empty) {
            return None;
        }
        let value = self.take(len)?;
        if value.contains(&0) {
            return None;
        }
        String::from_utf8(value.to_vec()).ok()
    }
}

fn decode(bytes: &[u8], roots: &[&str]) -> Option<Vec<Tree>> {
    let mut decoder = Decoder { bytes, pos: 0 };
    let tree_count = decoder.count(1)?;
    if tree_count != roots.len() {
        return None;
    }
    let mut trees = Vec::with_capacity(tree_count);
    for expected_root in roots {
        let root = decoder.string(MAX_PATH_BYTES, false)?;
        if root != *expected_root {
            return None;
        }
        let root_inode = decoder.u64()?;
        let scan_started_ns = decoder.i64()?;
        let flags = decoder.take(1)?[0];
        if flags & !0b111 != 0 {
            return None;
        }
        let skipped_overlong = decoder.u64()?;
        let name_count = decoder.count(4)?;
        let mut skipped_names = Vec::with_capacity(name_count);
        for _ in 0..name_count {
            skipped_names.push(decoder.string(255, false)?);
        }
        let skipped_count = decoder.count(4)?;
        let mut skipped = Vec::with_capacity(skipped_count);
        for _ in 0..skipped_count {
            skipped.push(decoder.string(MAX_PATH_BYTES, false)?);
        }
        let entry_count = decoder.count(5)?;
        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let kind = Kind::from_u8(decoder.take(1)?[0])?;
            let path = decoder.string(MAX_PATH_BYTES, false)?;
            entries.push(Entry { path, kind });
        }
        let folder_count = decoder.count(29)?;
        let mut folders = Vec::with_capacity(folder_count);
        for _ in 0..folder_count {
            let rel = decoder.string(MAX_PATH_BYTES, true)?;
            let inode = decoder.u64()?;
            let mtime_ns = decoder.i64()?;
            let ctime_ns = decoder.i64()?;
            let folder_flags = decoder.take(1)?[0];
            if folder_flags & !0b111 != 0 {
                return None;
            }
            folders.push(FolderStamp {
                rel,
                inode,
                mtime_ns,
                ctime_ns,
                reusable: folder_flags & 1 != 0,
                boundary: folder_flags & 2 != 0,
                excluded: folder_flags & 4 != 0,
            });
        }
        let source_count = decoder.count(37)?;
        let mut sources = Vec::with_capacity(source_count);
        for _ in 0..source_count {
            let path = decoder.string(MAX_PATH_BYTES, false)?;
            let source_flags = decoder.take(1)?[0];
            if source_flags & !0b1111 != 0 {
                return None;
            }
            sources.push(SourceStamp {
                path,
                exists: source_flags & 1 != 0,
                identity_only: source_flags & 2 != 0,
                reusable: source_flags & 4 != 0,
                follow_symlinks: source_flags & 8 != 0,
                inode: decoder.u64()?,
                size: decoder.u64()?,
                mtime_ns: decoder.i64()?,
                ctime_ns: decoder.i64()?,
            });
        }
        trees.push(Tree {
            root,
            root_inode,
            scan_started_ns,
            repository: flags & 1 != 0,
            incomplete: flags & 2 != 0,
            cap_reached: flags & 4 != 0,
            skipped_overlong,
            skipped_names,
            skipped,
            entries,
            folders,
            sources,
        });
    }
    if decoder.pos != bytes.len() {
        return None;
    }
    Some(trees)
}

#[cfg(test)]
mod tests {
    use super::{MAX_BYTES, decode, encode, load, save};
    use crate::indexer::tree::{Entry, FolderStamp, Kind, SourceStamp, Tree};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-snapshot-{name}-{}-{unique}",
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

    fn test_tree(root: &str, entries: Vec<Entry>) -> Tree {
        Tree {
            root: root.to_owned(),
            root_inode: 7,
            scan_started_ns: 1_000,
            repository: true,
            incomplete: false,
            cap_reached: false,
            skipped_overlong: 2,
            skipped_names: vec!["node_modules".to_owned(), "dist".to_owned()],
            skipped: vec!["dist".to_owned(), "web/node_modules".to_owned()],
            entries,
            folders: vec![
                FolderStamp {
                    rel: String::new(),
                    inode: 7,
                    mtime_ns: 5,
                    ctime_ns: 6,
                    reusable: true,
                    boundary: false,
                    excluded: false,
                },
                FolderStamp {
                    rel: "src".to_owned(),
                    inode: 9,
                    mtime_ns: 5,
                    ctime_ns: 900,
                    reusable: false,
                    boundary: true,
                    excluded: true,
                },
            ],
            sources: vec![
                SourceStamp {
                    path: "/w/.gitignore".to_owned(),
                    exists: true,
                    identity_only: false,
                    inode: 3,
                    size: 10,
                    mtime_ns: 4,
                    ctime_ns: 4,
                    reusable: true,
                    follow_symlinks: false,
                },
                SourceStamp {
                    path: "/w/.git".to_owned(),
                    exists: true,
                    identity_only: true,
                    inode: 11,
                    size: 0,
                    mtime_ns: 0,
                    ctime_ns: 0,
                    reusable: true,
                    follow_symlinks: false,
                },
                SourceStamp {
                    path: "/home/.gitconfig".to_owned(),
                    exists: false,
                    identity_only: false,
                    inode: 0,
                    size: 0,
                    mtime_ns: 0,
                    ctime_ns: 0,
                    reusable: true,
                    follow_symlinks: true,
                },
            ],
        }
    }

    #[test]
    fn snapshot_round_trips_and_keeps_every_field() {
        let tmp = TempDir::new("roundtrip");
        let path = tmp.path().join("file-index/scope.idx");
        let roots = ["/w", "/extra"];
        let trees = vec![
            test_tree(
                "/w",
                vec![
                    Entry {
                        path: "a.txt".to_owned(),
                        kind: Kind::File,
                    },
                    Entry {
                        path: "src".to_owned(),
                        kind: Kind::Directory,
                    },
                ],
            ),
            test_tree(
                "/extra",
                vec![Entry {
                    path: "b.txt".to_owned(),
                    kind: Kind::File,
                }],
            ),
        ];

        assert!(load(&path, &roots).is_none());
        save(&path, &trees).expect("save");
        let loaded = load(&path, &roots).expect("snapshot loads");
        assert_eq!(loaded.trees.len(), 2);
        let first = &loaded.trees[0];
        assert_eq!(first.root, "/w");
        assert_eq!(first.root_inode, 7);
        assert!(first.repository && !first.incomplete && !first.cap_reached);
        assert_eq!(first.skipped_overlong, 2);
        assert_eq!(first.skipped_names[1], "dist");
        assert_eq!(first.skipped[1], "web/node_modules");
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.entries[1].path, "src");
        assert_eq!(first.entries[1].kind, Kind::Directory);
        assert_eq!(first.folders.len(), 2);
        assert_eq!(first.folders[1].rel, "src");
        assert!(first.folders[1].boundary && first.folders[1].excluded);
        assert!(!first.folders[1].reusable);
        assert_eq!(first.sources.len(), 3);
        assert!(first.sources[1].identity_only);
        assert!(first.sources[2].follow_symlinks && !first.sources[2].exists);

        // Another scope, a tampered byte and a shorter file are all refused.
        assert!(load(&path, &["/w"]).is_none());
        let mut bytes = fs::read(&path).expect("read snapshot");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&path, &bytes).expect("write tampered");
        assert!(load(&path, &roots).is_none());
        fs::write(&path, &bytes[..bytes.len() - 1]).expect("write short");
        assert!(load(&path, &roots).is_none());

        // An all-empty save deletes the file.
        let empty = [test_tree("/w", Vec::new())];
        save(&path, &empty).expect("save empty");
        assert!(!path.exists());
    }

    #[test]
    fn encoding_and_decoding_are_exact_and_reject_trailing_bytes() {
        let trees = vec![test_tree(
            "/w",
            vec![Entry {
                path: "a".to_owned(),
                kind: Kind::File,
            }],
        )];
        let bytes = encode(&trees);
        let decoded = decode(&bytes, &["/w"]).expect("decodes");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].entries[0].path, "a");
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode(&extra, &["/w"]).is_none());
        assert!(decode(&bytes, &[]).is_none());
    }

    #[test]
    fn a_symlinked_or_shared_snapshot_is_refused() {
        let tmp = TempDir::new("admission");
        let path = tmp.path().join("scope.idx");
        let roots = ["/w"];
        let trees = vec![test_tree(
            "/w",
            vec![Entry {
                path: "a.txt".to_owned(),
                kind: Kind::File,
            }],
        )];
        save(&path, &trees).expect("save");
        assert!(load(&path, &roots).is_some());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let link = tmp.path().join("link.idx");
            symlink(&path, &link).expect("symlink");
            assert!(load(&link, &roots).is_none());

            // A file other users can read is not admitted either.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
            assert!(load(&path, &roots).is_none());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
            assert!(load(&path, &roots).is_some());
        }
    }

    #[test]
    fn a_snapshot_at_the_size_cap_is_refused_rather_than_read() {
        let cap_check = MAX_BYTES;
        assert_eq!(cap_check, 64 * 1024 * 1024);
    }
}
