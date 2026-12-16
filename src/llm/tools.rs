//! Local capabilities shared by one conversation.
use rust_agent_tool::*;
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub struct Tools(Vec<Box<dyn Tool>>);

impl Tools {
    pub fn new(root: &Path, shell: bool) -> anyhow::Result<Self> {
        let host = Workspace(root.canonicalize()?);
        let session = EditSession::new(EditConfig::default())?;
        let mut tools = vec![
            ReadTool::new(host.clone(), ReadConfig::new())?
                .with_session(session.clone())
                .boxed(),
            WriteTool::new(WriteConfig::new(), host.clone()).boxed(),
            EditTool::new(host.clone(), session)?.boxed(),
        ];
        if shell {
            tools.push(
                ExecToolBuilder::new(
                    ShellSpec::new("/bin/sh", ShellKind::Posix)?,
                    Arc::new(host),
                    Arc::new(StdRunner),
                )
                .env(Arc::new(ShellEnv))
                .build()?
                .boxed(),
            );
        }
        Ok(Self(tools))
    }

    pub(super) fn specs(&self) -> impl Iterator<Item = &ToolSpec> {
        self.0.iter().map(|tool| tool.spec())
    }

    pub(super) fn call(&self, id: &str, name: &str, args: &str) -> ToolOutput {
        let Some(tool) = self.0.iter().find(|tool| tool.spec().name() == name) else {
            return ToolOutput::error_text("Unknown or disabled tool");
        };
        let Ok(input) = serde_json::from_str(args) else {
            return ToolOutput::error_text("Invalid JSON arguments");
        };
        futures_executor::block_on(tool.call(&CallContext::with_call_id(id), input))
            .unwrap_or_else(|e| ToolOutput::error_text(e.to_string()))
    }
}

#[derive(Clone)]
struct Workspace(PathBuf);

impl Workspace {
    // Reject links in every path component, including dangling links on create.
    fn resolve(&self, path: &str) -> io::Result<PathBuf> {
        let mut file = self.0.clone();
        for part in Path::new(path).components() {
            match part {
                Component::CurDir => continue,
                Component::Normal(name) => file.push(name),
                _ => return Err(io::ErrorKind::PermissionDenied.into()),
            }
            match file.symlink_metadata() {
                Ok(m) if m.is_symlink() || (!m.is_dir() && (!m.is_file() || m.nlink() != 1)) => {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(file)
    }

    // Nexi writers sharing this workspace coordinate through the directory inode.
    fn commit(
        &self,
        path: &str,
        expected: Option<(&FileVersion, &str)>,
        content: &str,
    ) -> Result<FileVersion, ApplyError> {
        let lock = File::open(&self.0).map_err(|_| ApplyError::Io)?;
        lock.lock().map_err(|_| ApplyError::Io)?;
        let file = self.resolve(path).map_err(|_| ApplyError::UnsafePath)?;
        let parent = file
            .parent()
            .filter(|_| file != self.0)
            .ok_or(ApplyError::UnsafePath)?;
        if expected.is_none() {
            fs::create_dir_all(parent).map_err(|_| ApplyError::Io)?;
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| ApplyError::Io)?;
        temp.write_all(content.as_bytes())
            .map_err(|_| ApplyError::Io)?;
        if let Some((version, before)) = expected {
            let snapshot = snapshot(&file).map_err(|_| ApplyError::ConcurrentChange)?;
            if snapshot.0 != *version || snapshot.1 != before.as_bytes() {
                return Err(ApplyError::ConcurrentChange);
            }
        }
        if file.try_exists().map_err(|_| ApplyError::Io)? {
            let old = file.metadata().map_err(|_| ApplyError::Io)?;
            let new = temp.as_file().metadata().map_err(|_| ApplyError::Io)?;
            if !old.is_file()
                || old.nlink() != 1
                || old.uid() != new.uid()
                || old.gid() != new.gid()
                || old.mode() & 0o6000 != 0
            {
                return Err(ApplyError::Metadata);
            }
            temp.as_file()
                .set_permissions(old.permissions())
                .map_err(|_| ApplyError::Metadata)?;
        } else if expected.is_some() {
            return Err(ApplyError::ConcurrentChange);
        }
        let saved = temp.persist(&file).map_err(|_| ApplyError::Io)?;
        Ok(match saved.metadata() {
            Ok(meta) => version(&file, &meta),
            Err(_) => FileVersion::new(file.to_string_lossy(), "unverified"),
        })
    }
}

fn version(path: &Path, m: &Metadata) -> FileVersion {
    FileVersion::new(
        path.to_string_lossy(),
        format!(
            "{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec()
        ),
    )
}

struct Snapshot(FileVersion, Vec<u8>);
fn snapshot(file: &Path) -> io::Result<Snapshot> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let handle = File::open(file)?;
    let initial = version(file, &handle.metadata()?);
    let mut bytes = Vec::new();
    (&handle).take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("File exceeds 32 MiB"));
    }
    if initial != version(file, &handle.metadata()?) {
        return Err(io::Error::other("File changed during read"));
    }
    Ok(Snapshot(initial, bytes))
}

#[async_trait]
impl FileBody for Snapshot {
    fn version(&self) -> Option<FileVersion> {
        Some(self.0.clone())
    }
    async fn read_at(&self, at: u64, max: usize) -> Result<Vec<u8>, SourceFailure> {
        let start = at.min(self.1.len() as u64) as usize;
        let remaining = &self.1[start..];
        Ok(remaining[..remaining.len().min(max)].to_vec())
    }
}

#[async_trait]
impl ReadSource for Workspace {
    async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
        let Ok(file) = self.resolve(path) else {
            return Ok(ReadNode::OutsideWorkspace);
        };
        if file.is_dir() {
            return Ok(ReadNode::Directory);
        }
        match snapshot(&file) {
            Ok(body) => Ok(ReadNode::File(FileMeta::new(body.1.len() as u64, body))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReadNode::Absent),
            Err(e) => Err(SourceFailure::new(e.to_string())),
        }
    }
}

#[async_trait]
impl WriteSink for Workspace {
    async fn prepare(&self, path: &str, _: &str) -> Result<WritePermit, PrepareError> {
        let file = self
            .resolve(path)
            .map_err(|_| PrepareError::Refusal(WriteRefusal::OutsideWorkspace))?;
        if file.is_dir() {
            return Err(PrepareError::Refusal(WriteRefusal::IsDirectory));
        }
        Ok(WritePermit::new(file.exists(), Newline::AsIs))
    }
    async fn write(&self, path: &str, content: &str) -> Result<(), SinkFailure> {
        self.commit(path, None, content)
            .map(|_| ())
            .map_err(|e| SinkFailure::new(format!("Cannot replace file ({e:?})")))
    }
}

#[async_trait]
impl EditSink for Workspace {
    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError> {
        self.commit(path, Some((expected, before)), after)
    }
}

// Avoid passing provider credentials through the child environment by default.
// This reduces accidental disclosure. The shell still has the user's privileges.
struct ShellEnv;

#[async_trait]
impl ExecEnv for ShellEnv {
    async fn prepare(&self, _: &CommandView<'_>) -> Result<Vec<(String, String)>, HostFailure> {
        Ok(["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
            .collect())
    }
}

#[async_trait]
impl ExecCwd for Workspace {
    async fn check(&self, cwd: Option<&str>) -> Result<CwdDecision, HostFailure> {
        if let Ok(path) = self.resolve(cwd.unwrap_or("."))
            && path.is_dir()
            && let Some(directory) = path.to_str()
        {
            return Ok(CwdDecision::Accept {
                directory: directory.into(),
            });
        }
        Ok(CwdDecision::Reject {
            message: "Use a relative workspace directory".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_stop_at_eof() {
        let view = Snapshot(FileVersion::new("file", "1"), b"abc".to_vec());
        let read = |offset| futures_executor::block_on(view.read_at(offset, 8)).unwrap();
        assert_eq!(read(1), b"bc");
        assert!(read(u64::MAX).is_empty());
    }

    #[test]
    fn shared_revisions_and_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path(), false).unwrap();
        let file = dir.path().join("sub/file");
        let write = tools.call("1", "write", r#"{"path":"sub/file","content":"hello\n"}"#);
        assert!(!write.is_error(), "{}", write.content());
        let read = || {
            let output = tools.call("2", "read", r#"{"path":"sub/file"}"#);
            assert!(!output.is_error(), "{}", output.content());
            output
                .content()
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Revision: ")
                .unwrap()
                .to_owned()
        };
        let edit = |rev: String| {
            tools.call("3","edit",&json!({"path":"sub/file","rev":rev,"edits":[{"op":"replace","range":[1,1],"text":"changed"}]}).to_string())
        };
        let result = edit(read());
        assert!(!result.is_error(), "{}", result.content());
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
        let stale = read();
        fs::write(&file, "outside").unwrap();
        assert!(edit(stale).is_error());
        assert_eq!(fs::read_to_string(file).unwrap(), "outside");
    }

    #[test]
    fn paths_and_disabled_shell() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join("link")).unwrap();
        let tools = Tools::new(dir.path(), false).unwrap();
        for path in ["../escape", "link/file", "/absolute"] {
            assert!(
                tools
                    .call(
                        "1",
                        "write",
                        &json!({"path":path,"content":"hello"}).to_string()
                    )
                    .is_error()
            );
            assert!(
                tools
                    .call("2", "read", &json!({"path":path}).to_string())
                    .is_error()
            );
        }
        assert!(!other.path().join("file").exists());
        assert!(tools.call("3", "exec", r#"{"command":"true"}"#).is_error());
        assert!(tools.call("4", "read", "{").is_error());
    }

    #[test]
    fn shell_runs_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path(), true).unwrap();
        let result = tools.call(
            "1",
            "exec",
            r#"{"command":"printf hello > file && cat file"}"#,
        );
        assert!(!result.is_error(), "{}", result.content());
        assert!(result.content().contains("hello"));
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"hello");
        assert!(
            tools
                .call("2", "exec", r#"{"command":"true","cwd":".."}"#)
                .is_error()
        );
    }
}
