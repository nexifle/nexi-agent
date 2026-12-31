//! Native Windows filesystem and process primitives.
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{JobObjects::*, Threading::*},
};

pub fn shell(command: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    if let Some(sh) = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("sh.exe"))
            .find(|p| p.is_file())
    }) {
        let mut cmd = std::process::Command::new(sh);
        cmd.arg("-c").arg(command);
        return cmd;
    }
    let mut cmd = std::process::Command::new("cmd.exe");
    cmd.args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{command}\""));
    cmd
}

// Reject private MCP files that grant access to principals other than the
// current user, SYSTEM and local administrators. Never infer ACLs from readonly.
pub fn check_private(file: &File) -> io::Result<()> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Security::{Authorization::*, *};
    struct Descriptor(PSECURITY_DESCRIPTOR);
    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    // SAFETY: the security descriptor owns its SID and ACL until dropped.
    // TOKEN_USER and its SID are backed by the aligned token buffer below.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut data = [0usize; 128];
        let mut len = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            std::mem::size_of_val(&data) as u32,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut sd = null_mut();
        let err = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut sd,
        );
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _guard = Descriptor(sd);
        if owner.is_null() || acl.is_null() || EqualSid(owner, user) == 0 {
            return Err(denied());
        }
        for index in 0..(*acl).AceCount {
            let mut ptr = null_mut();
            if GetAce(acl, index.into(), &mut ptr) == 0 {
                return Err(io::Error::last_os_error());
            }
            let header = &*ptr.cast::<ACE_HEADER>();
            if header.AceFlags & INHERIT_ONLY_ACE as u8 != 0 || header.AceType == 1 {
                continue;
            }
            if header.AceType != 0
                || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>()
            {
                return Err(denied());
            }
            let sid = std::ptr::addr_of_mut!((*ptr.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
            if EqualSid(sid, user) == 0
                && IsWellKnownSid(sid, WinLocalSystemSid) == 0
                && IsWellKnownSid(sid, WinBuiltinAdministratorsSid) == 0
            {
                return Err(denied());
            }
        }
    }
    Ok(())
}

pub struct SecretInput {
    pub tty: ConsoleIo,
    original: u32,
}
pub struct ConsoleIo;
impl SecretInput {
    pub fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::Console::*;
        let input = io::stdin().as_raw_handle();
        let mut original = 0;
        if unsafe { GetConsoleMode(input, &mut original) } == 0
            || unsafe {
                SetConsoleMode(
                    input,
                    original & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT),
                )
            } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            tty: ConsoleIo,
            original,
        })
    }
}
impl Drop for SecretInput {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleMode(
                io::stdin().as_raw_handle(),
                self.original,
            );
        }
    }
}
impl io::Read for ConsoleIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        io::stdin().read(buf)
    }
}
impl io::Write for ConsoleIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        io::stderr().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

pub fn info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut value = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed file stays alive and value is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut value) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}
pub fn identity(file: &File) -> io::Result<(u64, u64)> {
    let i = info(file)?;
    Ok((
        i.dwVolumeSerialNumber.into(),
        (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
    ))
}
pub fn single(file: &File) -> bool {
    info(file).is_ok_and(|i| {
        i.nNumberOfLinks == 1 && i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
    })
}
pub fn single_path(path: &Path) -> bool {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .is_ok_and(|f| single(&f))
}
pub fn path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: the handle is live and the supplied length matches the buffer.
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&buf[..n]).into())
}

// Windows cannot take a byte-range lock on a directory. Use a per-user
// lock file keyed by volume and directory ID, including for aliased paths.
pub fn directory_lock(dir: &Path) -> io::Result<File> {
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    let (volume, id) = identity(&handle)?;
    let locks = std::env::temp_dir().join("nexi-directory-locks");
    fs::create_dir_all(&locks)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(locks.join(format!("{volume:x}-{id:x}.lock")))?;
    if !single(&file) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

pub mod fs_ops {
    use super::*;
    use std::os::windows::io::OwnedHandle;
    bitflags::bitflags! {
        #[derive(Clone, Copy)]
        pub struct OFlags:u32 {
            const RDONLY=1; const WRONLY=2; const RDWR=4; const CREATE=8; const EXCL=16;
            const DIRECTORY=32; const NOFOLLOW=FILE_FLAG_OPEN_REPARSE_POINT;
            // File handles are non-inheritable by default. There are no Unix FIFOs or controlling ttys.
            const CLOEXEC=0; const NONBLOCK=0; const NOCTTY=0;
        }
        pub struct Mode:u32 {const RUSR=0o400; const WUSR=0o200;}
        pub struct AtFlags:u32 {}
    }
    #[derive(Debug, PartialEq, Eq)]
    pub struct Errno(i32);
    impl Errno {
        pub const LOOP: Self = Self(ERROR_CANT_ACCESS_FILE as i32);
        pub const NOTDIR: Self = Self(ERROR_DIRECTORY as i32);
        pub const NOENT: Self = Self(ERROR_FILE_NOT_FOUND as i32);
        pub const WOULDBLOCK: Self = Self(ERROR_LOCK_VIOLATION as i32);
        pub const AGAIN: Self = Self(ERROR_IO_PENDING as i32);
    }
    impl From<io::Error> for Errno {
        fn from(e: io::Error) -> Self {
            Self(e.raw_os_error().unwrap_or(ERROR_ACCESS_DENIED as i32))
        }
    }
    impl From<Errno> for io::Error {
        fn from(e: Errno) -> Self {
            if e == Errno::LOOP {
                return Self::new(
                    io::ErrorKind::PermissionDenied,
                    "Refusing a symbolic link or reparse point",
                );
            }
            Self::from_raw_os_error(e.0)
        }
    }
    impl std::fmt::Display for Errno {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            io::Error::from(Self(self.0)).fmt(f)
        }
    }
    pub fn open(path: impl AsRef<Path>, flags: OFlags, _mode: Mode) -> Result<OwnedHandle, Errno> {
        let mut opts = OpenOptions::new();
        opts.read(flags.intersects(OFlags::RDONLY | OFlags::RDWR))
            .write(flags.intersects(OFlags::WRONLY | OFlags::RDWR))
            .create(flags.contains(OFlags::CREATE))
            .create_new(flags.contains(OFlags::EXCL));
        if flags.contains(OFlags::DIRECTORY) {
            opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        if flags.contains(OFlags::NOFOLLOW) {
            // Open directories too, so callers can reject unexpected file types by handle.
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
        }
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if flags.contains(OFlags::NOFOLLOW)
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(Errno::LOOP);
        }
        if flags.contains(OFlags::DIRECTORY) && !meta.is_dir() {
            return Err(Errno::NOTDIR);
        }
        Ok(file.into())
    }
    fn child(dir: &File, name: impl AsRef<OsStr>) -> Result<PathBuf, Errno> {
        let name = name.as_ref();
        if Path::new(name).file_name() != Some(name) || name.as_encoded_bytes().contains(&b':') {
            return Err(Errno::LOOP);
        }
        Ok(path(dir)?.join(name))
    }
    pub fn openat(
        dir: &File,
        name: impl AsRef<OsStr>,
        flags: OFlags,
        mode: Mode,
    ) -> Result<OwnedHandle, Errno> {
        open(child(dir, name)?, flags, mode)
    }
    pub fn unlinkat(dir: &File, name: &str, _flags: AtFlags) -> Result<(), Errno> {
        Ok(fs::remove_file(child(dir, name)?)?)
    }
    pub fn renameat(
        dir: &File,
        from: &str,
        to_dir: &File,
        to: impl AsRef<OsStr>,
    ) -> Result<(), Errno> {
        use std::os::windows::ffi::OsStrExt;
        let wide = |p: PathBuf| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let src = wide(child(dir, from)?);
        let dst = wide(child(to_dir, to)?);
        // SAFETY: both paths are nul terminated and live through the call.
        if unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
    pub enum FlockOperation {
        NonBlockingLockExclusive,
        #[cfg(test)]
        LockExclusive,
    }
    pub fn flock(file: &File, op: FlockOperation) -> Result<(), Errno> {
        match op {
            #[cfg(test)]
            FlockOperation::LockExclusive => Ok(file.lock()?),
            FlockOperation::NonBlockingLockExclusive => file.try_lock().map_err(|e| match e {
                fs::TryLockError::WouldBlock => Errno::WOULDBLOCK,
                fs::TryLockError::Error(e) => e.into(),
            }),
        }
    }
}

pub struct Job(OwnedHandle);
impl Job {
    pub fn attach(child: &mut std::process::Child) -> io::Result<Self> {
        let result = Self::create(child);
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
    fn create(child: &std::process::Child) -> io::Result<Self> {
        // SAFETY: the job handle is owned immediately, the child is borrowed,
        // and the information buffer has the requested type and size.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(OwnedHandle::from_raw_handle(handle));
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
    #[cfg(test)]
    pub fn contains(&self, child: &std::process::Child) -> bool {
        let mut member = 0;
        // SAFETY: both handles remain live and the output pointer is writable.
        unsafe {
            IsProcessInJob(child.as_raw_handle(), self.0.as_raw_handle(), &mut member) != 0
                && member != 0
        }
    }
    pub fn kill(&self) {
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}
pub fn exited(child: &std::process::Child) -> io::Result<bool> {
    match unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}
pub fn pipe_ready(pipe: &impl AsRawHandle) -> io::Result<bool> {
    let mut count = 0;
    // SAFETY: PeekNamedPipe only writes the available count, not a data buffer.
    if unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut count,
            std::ptr::null_mut(),
        )
    } == 0
    {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::BrokenPipe {
            return Ok(true);
        }
        return Err(e);
    }
    Ok(count > 0)
}
#[cfg(test)]
pub fn symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    let src = src.as_ref().components().collect::<PathBuf>();
    let target = dst.as_ref().parent().unwrap_or(Path::new(".")).join(&src);
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    }
}
