//! MCP fixtures must not inherit a shared Windows TEMP directory's ACL.
pub use tempfile::TempDir;

#[cfg(unix)]
pub use tempfile::tempdir;

#[cfg(windows)]
pub fn tempdir() -> std::io::Result<TempDir> {
    let home = std::env::home_dir().ok_or(std::io::ErrorKind::NotFound)?;
    tempfile::Builder::new()
        .prefix(".nexi-test-")
        .tempdir_in(home)
}
