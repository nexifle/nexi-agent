//! Bounded reads of untrusted metadata files. Ported from fx's
//! `src/core/indexer/bounded_read.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; reads go
//! through `std::fs`.
//!
//! Only existing regular files are read: a final symlink is not followed, and
//! content larger than the cap is refused rather than truncated, so a caller
//! never acts on a partial file. `read_user_absolute` follows a final symlink,
//! as git does for the user's own config files.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub enum Outcome {
    /// Content, at most the requested cap.
    Content(Vec<u8>),
    Missing,
    /// Present but unsafe, unreadable or over the cap. Static reason.
    Unavailable(&'static str),
}

/// Reads `sub_path` relative to `dir`, accepting at most `max_bytes`, without
/// following a final symlink.
pub fn read_at(dir: &Path, sub_path: &str, max_bytes: usize) -> Outcome {
    read_no_follow(&dir.join(sub_path), max_bytes)
}

/// Reads an absolute `path` without following a final symlink.
pub fn read_absolute(path: &Path, max_bytes: usize) -> Outcome {
    if !path.is_absolute() {
        return Outcome::Unavailable("relative_path");
    }
    read_no_follow(path, max_bytes)
}

/// Reads an absolute `path` that the user's own git config or environment
/// names, following a final symlink as git does. The target must still be a
/// regular file within the cap.
pub fn read_user_absolute(path: &Path, max_bytes: usize) -> Outcome {
    if !path.is_absolute() {
        return Outcome::Unavailable("relative_path");
    }
    match fs::metadata(path) {
        Ok(meta) => read_checked(path, &meta, max_bytes),
        Err(error) if is_missing(&error) => Outcome::Missing,
        Err(_) => Outcome::Unavailable("stat_failed"),
    }
}

fn read_no_follow(path: &Path, max_bytes: usize) -> Outcome {
    match fs::symlink_metadata(path) {
        Ok(meta) => read_checked(path, &meta, max_bytes),
        Err(error) if is_missing(&error) => Outcome::Missing,
        Err(_) => Outcome::Unavailable("stat_failed"),
    }
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn read_checked(path: &Path, meta: &fs::Metadata, max_bytes: usize) -> Outcome {
    if !meta.is_file() {
        return Outcome::Unavailable("not_regular_file");
    }
    if meta.len() > max_bytes as u64 {
        return Outcome::Unavailable("too_large");
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return Outcome::Missing,
        Err(_) => return Outcome::Unavailable("open_failed"),
    };
    // One byte past the cap notices a file that grew since the stat, or one
    // whose file system reports no size, as Linux does for /proc.
    let mut content = Vec::with_capacity(meta.len() as usize);
    if file
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut content)
        .is_err()
    {
        return Outcome::Unavailable("read_failed");
    }
    if content.len() > max_bytes {
        return Outcome::Unavailable("too_large");
    }
    Outcome::Content(content)
}

#[cfg(test)]
mod tests {
    use super::{Outcome, read_absolute, read_at, read_user_absolute};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-bread-{name}-{}-{unique}",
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

    fn write(dir: &Path, name: &str, content: &str) {
        fs::write(dir.join(name), content).expect("write test file");
    }

    #[test]
    fn reads_content_and_reports_missing_oversize_and_non_regular() {
        let tmp = TempDir::new("outcomes");
        write(tmp.path(), "small", "abc");
        fs::create_dir_all(tmp.path().join("dir")).expect("create dir");

        match read_at(tmp.path(), "small", 3) {
            Outcome::Content(bytes) => assert_eq!(bytes, b"abc"),
            _ => panic!("expected content"),
        }
        assert!(matches!(
            read_at(tmp.path(), "absent", 16),
            Outcome::Missing
        ));
        match read_at(tmp.path(), "small", 2) {
            Outcome::Unavailable(reason) => assert_eq!(reason, "too_large"),
            _ => panic!("expected too_large"),
        }
        match read_at(tmp.path(), "dir", 16) {
            Outcome::Unavailable(reason) => assert_eq!(reason, "not_regular_file"),
            _ => panic!("expected not_regular_file"),
        }
        match read_absolute(Path::new("relative"), 16) {
            Outcome::Unavailable(reason) => assert_eq!(reason, "relative_path"),
            _ => panic!("expected relative_path"),
        }
    }

    #[test]
    fn a_final_symlink_is_refused_unless_the_user_named_it() {
        let tmp = TempDir::new("symlink");
        write(tmp.path(), "small", "abc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("small", tmp.path().join("link")).expect("create symlink");
            match read_at(tmp.path(), "link", 16) {
                Outcome::Unavailable(reason) => assert_eq!(reason, "not_regular_file"),
                _ => panic!("expected the symlink to be refused"),
            }
            match read_user_absolute(&tmp.path().join("link"), 16) {
                Outcome::Content(bytes) => assert_eq!(bytes, b"abc"),
                _ => panic!("expected the user read to follow the link"),
            }
        }
    }

    #[test]
    fn a_file_exactly_at_the_cap_is_accepted() {
        let tmp = TempDir::new("exact");
        write(tmp.path(), "exact", "0123456789");
        match read_at(tmp.path(), "exact", 10) {
            Outcome::Content(bytes) => assert_eq!(bytes, b"0123456789"),
            _ => panic!("expected content at the cap"),
        }
        write(tmp.path(), "empty", "");
        match read_at(tmp.path(), "empty", 10) {
            Outcome::Content(bytes) => assert!(bytes.is_empty()),
            _ => panic!("expected empty content"),
        }
    }
}
