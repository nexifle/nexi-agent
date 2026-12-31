//! Platform-specific file creation, locking and link checks.
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io,
    path::Path,
};

pub trait PrivateMode {
    fn private_mode(&mut self, mode: u32) -> &mut Self;
}
impl PrivateMode for DirBuilder {
    fn private_mode(&mut self, mode: u32) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(self, mode);
        #[cfg(windows)]
        let _ = mode; // Windows inherits the parent directory's DACL.
        self
    }
}
impl PrivateMode for OpenOptions {
    fn private_mode(&mut self, mode: u32) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(self, mode);
        #[cfg(windows)]
        let _ = mode;
        self
    }
}
pub trait NoFollow {
    fn no_follow(&mut self) -> &mut Self;
}
impl NoFollow for OpenOptions {
    fn no_follow(&mut self) -> &mut Self {
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            std::os::unix::fs::OpenOptionsExt::custom_flags(
                self,
                (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32,
            )
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::OpenOptionsExt::custom_flags(
                self,
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            )
        }
    }
}
#[cfg(unix)]
pub fn directory_lock(dir: impl AsRef<Path>) -> io::Result<File> {
    File::open(dir)
}
#[cfg(windows)]
pub fn directory_lock(dir: impl AsRef<Path>) -> io::Result<File> {
    crate::windows::directory_lock(dir.as_ref())
}
#[cfg(all(test, windows))]
pub use crate::windows::symlink;
#[cfg(all(test, unix))]
pub use std::os::unix::fs::symlink;
#[cfg(test)]
pub fn test_id(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.metadata().unwrap().ino()
    }
    #[cfg(windows)]
    {
        crate::windows::identity(&File::open(path).unwrap())
            .unwrap()
            .1
    }
}
macro_rules! single {
    ($meta:expr,$file:expr) => {{
        #[cfg(unix)]
        {
            std::os::unix::fs::MetadataExt::nlink(&$meta) == 1
        }
        #[cfg(windows)]
        {
            crate::windows::single(&$file)
        }
    }};
}
macro_rules! single_path {
    ($meta:expr,$path:expr) => {{
        #[cfg(unix)]
        {
            std::os::unix::fs::MetadataExt::nlink(&$meta) == 1
        }
        #[cfg(windows)]
        {
            crate::windows::single_path(&$path)
        }
    }};
}
macro_rules! private_config {
    ($meta:expr,$path:expr) => {{
        #[cfg(unix)]
        {
            $meta.nlink() == 1 && $meta.mode() & 0o7777 == 0o600
        }
        #[cfg(windows)]
        {
            crate::windows::single_path($path)
        }
    }};
}
macro_rules! unsafe_replacement {
    ($old:expr,$new:expr) => {{
        #[cfg(unix)]
        {
            $old.uid() != $new.uid() || $old.gid() != $new.gid() || $old.mode() & 0o6000 != 0
        }
        #[cfg(windows)]
        {
            $old.permissions().readonly()
        }
    }};
}
macro_rules! private_file {
    ($meta:expr,$file:expr,$mask:expr) => {{
        #[cfg(unix)]
        {
            $meta.nlink() == 1 && $meta.uid() == current_uid() && $meta.mode() & $mask == 0
        }
        #[cfg(windows)]
        {
            crate::windows::single(&$file) && crate::windows::check_private(&$file).is_ok()
        }
    }};
}
macro_rules! private_dir {
    ($meta:expr,$mask:expr) => {{
        #[cfg(unix)]
        {
            $meta.uid() == current_uid() && $meta.mode() & $mask == 0
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::MetadataExt::file_attributes($meta)
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                == 0
        }
    }};
}
