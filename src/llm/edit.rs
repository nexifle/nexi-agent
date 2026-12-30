//! One SDK invocation, including its authorization and private UI side channel.
use super::Executed;
use rust_agent_tool::{
    ApplyError, CallContext, EditSession, EditSink, EditTool, FileVersion, ReadNode, ReadSource,
    SourceFailure, Tool, ToolOutput, async_trait,
};
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};

pub(super) fn workspace_spec(
    spec: &rust_agent_tool::ToolSpec,
) -> Result<rust_agent_tool::ToolSpec, rust_agent_tool::ToolError> {
    let mut schema = spec.input_schema().clone();
    schema["required"] = serde_json::json!(["path", "edits"]);
    schema["properties"]["edits"]["description"] =
        Value::String("One atomic batch. Follow `next` on errors.".into());
    let description = r#"Atomically edit an existing UTF-8 file. Omit `rev` only for ONE `substitute` without `range` or rebase: `from` must match exactly once in the current file. Use enough surrounding text to identify the intended occurrence.
Otherwise use `rev` and original 1-based inclusive lines from the same search or read. Check both ends of each range and ref. Never mix revisions; nonconflicting changes rebase by default. Ranged substitute requires exactly `expect` literal matches (default 1); narrow the range on mismatch, never inflate `expect`. Matches and write spans must not overlap. `after:0` inserts at start. Keep insertion points outside targets; `boundary:"ordered"` allows shared insertions and replace/delete/compose endpoints, not `move` or `substitute`.
Generate only new text. For an enclosure, use one compose with `join:"lines"`, opener, one ref for the entire unchanged body, and closer. Example: {"op":"compose","range":[2,5],"join":"lines","parts":[{"text":"{"},{"ref":[2,5],"indent":2},{"text":"}"}]}. Use one ref per intact group to reorder. `join:"exact"` adds no separators; use it to preserve unterminated EOF. Specify `newline` for mixed endings. Optional `guard` must match all supplied conditions literally; `prev` is the line before insertion.
Request `feedback:"diff"` on the modifying call for a patch. Follow `next`: revise the batch in its original coordinates, reread for read_target/read_file, stop for stop. If `committed_unverified`, verify by reading; never resend. `read_required:true` means coordinates are uncertain. Check results against the request before continuing."#;
    rust_agent_tool::ToolSpec::new("edit", description, schema)
}

/// Never repair an explicit bad revision. Only the single literal form may
/// obtain a private base; the SDK still checks freshness and performs the CAS.
pub(super) fn workspace(
    host: super::Workspace,
    session: &EditSession,
    id: &str,
    mut input: Value,
) -> Executed {
    if input.get("rev").is_none() {
        match literal_base(&host, session, &input) {
            Ok(rev) => {
                input["rev"] = Value::String(rev);
                input["rebase"] = Value::Bool(false);
            }
            Err(message) => {
                return Executed::error(
                    serde_json::json!({"status":"error","next":"read_file","message":message})
                        .to_string(),
                );
            }
        }
    }
    run(host, session, id, input)
}

fn literal_base(
    host: &super::Workspace,
    session: &EditSession,
    input: &Value,
) -> Result<String, &'static str> {
    const NEED_REV: &str = "Use a revision from search or read. Without rev, send one unique literal substitute without range or rebase.";
    const UNAVAILABLE: &str = "Cannot obtain an editable text snapshot.";
    let Some([op]) = input["edits"].as_array().map(Vec::as_slice) else {
        return Err(NEED_REV);
    };
    if op["op"] != "substitute"
        || op.get("range").is_some()
        || op.get("expect").is_some_and(|v| v != 1)
        || input.get("rebase").is_some_and(|v| v != false)
        || !op["to"].is_string()
    {
        return Err(NEED_REV);
    }
    let from = op["from"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(NEED_REV)?;
    let path = input["path"]
        .as_str()
        .filter(|s| !s.is_empty() && s.trim() == *s)
        .ok_or(NEED_REV)?;
    let file = host.resolve(path).map_err(|_| UNAVAILABLE)?;
    let snapshot = super::snapshot(&file, true).map_err(|_| UNAVAILABLE)?;
    let text = std::str::from_utf8(&snapshot.1).map_err(|_| UNAVAILABLE)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Count overlapping candidates too (e.g. "aa" in "aaa"). Normalize
    // logical lines before comparing, just as the SDK does for CRLF files.
    let normalized;
    let (text, from) = if from.contains('\n') && (text.contains('\r') || from.contains('\r')) {
        normalized = (text.replace("\r\n", "\n"), from.replace("\r\n", "\n"));
        (normalized.0.as_str(), normalized.1.as_str())
    } else {
        (text, from)
    };
    let first = text
        .find(from)
        .ok_or("Literal not found. Check the current text.")?;
    if text.rfind(from) != Some(first) {
        return Err(
            "Ambiguous literal. Include more surrounding text or use a revision and range.",
        );
    }
    snapshot.register(path, session).ok_or(UNAVAILABLE)
}

struct Commit {
    path: String,
    before: String,
    after: String,
}

/// Constructed only after tool/role checks. Both backends restrict lookup to
/// editable paths. The SDK calls the grants synchronously on the exact snapshot
/// loaded for search or read back for preview (the original for a no-op).
struct EditHost<H> {
    inner: H,
    snapshot: Mutex<Option<(String, FileVersion)>>,
    commit: Arc<OnceLock<Commit>>,
}

impl<H> EditHost<H> {
    fn authorized(&self, path: &str, version: &FileVersion) -> bool {
        self.snapshot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(p, v)| p == path && v == version)
    }
}

#[async_trait]
impl<H: ReadSource> ReadSource for EditHost<H> {
    async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
        let result = self.inner.lookup(path).await;
        *self.snapshot.lock().unwrap() = match &result {
            Ok(ReadNode::File(file)) => file.body.version().map(|v| (path.to_owned(), v)),
            _ => None,
        };
        result
    }
}

#[async_trait]
impl<H: EditSink> EditSink for EditHost<H> {
    fn allow_global_search(&self, path: &str, version: &FileVersion) -> bool {
        self.authorized(path, version)
    }

    fn allow_preview(&self, path: &str, version: &FileVersion) -> bool {
        self.authorized(path, version)
    }

    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError> {
        let version = self
            .inner
            .compare_and_swap(path, expected, before, after)
            .await?;
        self.snapshot.lock().unwrap().take();
        // The SDK performs one CAS, with both inputs bounded by max_file_bytes.
        // Do not compute the diff under the session lock or read the path again.
        self.commit.get_or_init(|| Commit {
            path: path.to_owned(),
            before: before.to_owned(),
            after: after.to_owned(),
        });
        Ok(version)
    }
}

pub(super) fn run<H: ReadSource + EditSink + 'static>(
    inner: H,
    session: &EditSession,
    id: &str,
    input: Value,
) -> Executed {
    // Provider call IDs and paths may repeat. Only this invocation can populate
    // its slot, and the SDK must verify the commit before any bytes are shown.
    let commit = Arc::new(OnceLock::new());
    let host = EditHost {
        inner,
        snapshot: Mutex::default(),
        commit: commit.clone(),
    };
    let output = EditTool::new(host, session.clone())
        .and_then(|tool| {
            futures_executor::block_on(tool.call(&CallContext::with_call_id(id), input))
        })
        .unwrap_or_else(|e| ToolOutput::error_text(e.to_string()));
    Executed {
        edit_diff: commit.get().and_then(|c| c.ui_diff(&output)),
        attempted: commit.get().is_some(),
        output,
        exit: None,
    }
}

impl Commit {
    fn ui_diff(&self, output: &ToolOutput) -> Option<String> {
        if output.is_error() {
            return None;
        }
        let result: Value = serde_json::from_str(output.content()).ok()?;
        if result["status"] != "ok"
            || result["rev"].as_str()?.is_empty()
            || result["changed"].as_u64()? == 0
            || result.get("noop").is_some_and(|v| v != false)
        {
            return None;
        }
        result["diff"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(crate::llm::diff::for_display)
            .or_else(|| crate::llm::diff::unified(&self.path, &self.before, &self.after))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Tools, Workspace};
    use super::*;
    use serde_json::json;
    use std::fs;

    fn revision(tools: &Tools, tool: &str, path: &str) -> String {
        let read = tools.call("read", tool, &json!({"path":path}).to_string());
        read.content()
            .lines()
            .find_map(|line| line.strip_prefix("Revision: "))
            .unwrap()
            .into()
    }

    #[test]
    fn hybrid_literal_preserves_crlf_and_returns_a_usable_revision() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "\u{feff}one\r\n二\r\nthree\r\n").unwrap();
        let args = json!({"path":"file","edits":[{"op":"substitute","from":"one\n二","to":"updated\n二"}]});
        let result = tools.execute("1", "edit", &args.to_string(), 0);
        assert!(
            result.attempted && result.edit_diff.is_some(),
            "{}",
            result.output.content()
        );
        let out: Value = serde_json::from_str(result.output.content()).unwrap();
        assert_eq!(out["rebased"], false);
        let next = json!({"path":"file","rev":out["rev"],"edits":[{"op":"delete","range":[3,3]}]});
        assert!(!tools.call("2", "edit", &next.to_string()).is_error());
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            "\u{feff}updated\r\n二\r\n"
        );
        let spec = &tools.edit_spec;
        assert_eq!(spec.input_schema()["required"], json!(["path", "edits"]));
        assert!(spec.description().contains("Omit `rev` only"));
        assert!(!spec.description().contains("Read first."));
    }

    #[test]
    fn hybrid_rejects_ambiguous_missing_or_coordinate_based_edits() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let file = dir.path().join("file");
        let original = "aaa\ntwo\ntwo\nthree\n";
        fs::write(&file, original).unwrap();
        let op = json!({"op":"substitute","from":"three","to":"changed"});
        for mut args in [
            json!({"edits":[{"op":"delete","range":[1,1]}]}),
            json!({"edits":[{"op":"substitute","from":"aa","to":"X"}]}),
            json!({"edits":[{"op":"substitute","from":"two","to":"X"}]}),
            json!({"edits":[{"op":"substitute","from":"missing","to":"X"}]}),
            json!({"edits":[{"op":"substitute","from":"two","to":"X","expect":2}]}),
            json!({"edits":[{"op":"substitute","from":"three","to":"X","range":[4,4]}]}),
            json!({"edits":[op,op]}),
            json!({"rev":"bad","edits":[op]}),
            json!({"rev":null,"edits":[op]}),
            json!({"rebase":true,"edits":[op]}),
        ] {
            args["path"] = json!("file");
            let result = tools.execute("test", "edit", &args.to_string(), 0);
            assert!(result.output.is_error() && !result.attempted, "{args}");
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
        }
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(
            tools
                .call(
                    "link",
                    "edit",
                    &json!({"path":"link","edits":[op]}).to_string()
                )
                .is_error()
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn hybrid_private_base_rejects_concurrent_changes_even_outside_literal() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let host = Workspace(tools.root.clone());
        let file = dir.path().join("file");
        fs::write(&file, "before\ntarget").unwrap();
        let mut args =
            json!({"path":"file","edits":[{"op":"substitute","from":"target","to":"changed"}]});
        args["rev"] = json!(literal_base(&host, &tools.session, &args).unwrap());
        args["rebase"] = json!(false);
        fs::write(&file, "concurrent\ntarget").unwrap();
        let result = run(host, &tools.session, "race", args);
        assert!(result.output.is_error() && !result.attempted);
        assert_eq!(fs::read_to_string(file).unwrap(), "concurrent\ntarget");
    }

    #[test]
    fn workspace_and_memory_share_the_sdk_contract_but_not_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let mut tools = Tools::new(temp.path()).unwrap();
        let memory = crate::memory::Memory::new(temp.path().join("project"), tools.root.clone());
        tools.attach_memory(memory.clone()).unwrap();
        let path = "notes.md";
        for write in ["write", "write_memory"] {
            let written = tools.call(
                "w",
                write,
                &json!({"path":path,"content":"one\ntwo\nthree\n"}).to_string(),
            );
            assert!(!written.is_error(), "{}", written.content());
        }
        let unversioned =
            json!({"path":path,"edits":[{"op":"substitute","from":"two","to":"TWO"}]});
        assert!(
            tools
                .call("m", "edit_memory", &unversioned.to_string())
                .is_error()
        );
        assert_eq!(
            fs::read_to_string(memory.dir().join(path)).unwrap(),
            "one\ntwo\nthree\n"
        );
        let workspace_rev = revision(&tools, "read", path);
        let memory_rev = revision(&tools, "read_memory", path);
        for (tool, root, rev, foreign) in [
            ("edit", tools.root.as_path(), &workspace_rev, &memory_rev),
            ("edit_memory", memory.dir(), &memory_rev, &workspace_rev),
        ] {
            let call = |args: Value, success: bool, changed: bool| {
                let result = tools.execute("same-id", tool, &args.to_string(), 0);
                let body: Value = serde_json::from_str(result.output.content()).unwrap();
                assert_eq!(!result.output.is_error(), success, "{body}");
                assert_eq!(result.edit_diff.is_some(), changed, "{body}");
                body
            };
            let mut args = json!({"path":path,"rev":foreign,"feedback":"preview", "edits":[{"op":"substitute","from":"two","to":"TWO"}]});
            let stale = call(args.clone(), false, false);
            assert_eq!(stale["next"], "read_file");
            assert!(stale.get("preview").is_none());
            args["rev"] = json!(rev);
            let preview = call(args, true, true);
            assert_eq!(preview["preview"][0]["text"], "one\nTWO\nthree\n");
            assert!(preview.get("diff").is_none());
            let moved = call(
                json!({"path":path,"rev":preview["rev"],"feedback":"minimal", "edits":[{"op":"move","source":[1,1],"after":3}]}),
                true,
                true,
            );
            assert!(moved.get("changes").is_none() && moved.get("diff").is_none());
            let mut args = json!({
                "path": path, "rev": moved["rev"], "feedback": "diff", "newline": "lf", "rebase": false,
                "edits": [{
                    "op": "compose", "range": [1, 2], "join": "lines",
                    "guard": {"first":"wrong", "last":"three", "contains":"TWO"},
                    "parts": [{"text":"{"}, {"ref":[1,2],"indent":2}, {"text":"}"}]
                }]
            });
            let rejected = call(args.clone(), false, false);
            assert_eq!(rejected["code"], "AGT_EDIT_GUARD_MISMATCH");
            assert_eq!(rejected["next"], "read_target");
            assert_eq!(rejected["edit_index"], 0);
            args["edits"][0]["guard"]["first"] = json!("TWO");
            let composed = call(args, true, true);
            assert!(composed["diff"].as_str().unwrap().contains("+  TWO"));
            let ordered = call(
                json!({
                    "path": path, "rev": composed["rev"], "boundary": "ordered", "feedback": "summary",
                    "edits": [
                        {"op":"insert","after":5,"text":"a\n","guard":{"prev":"one"}},
                        {"op":"insert","after":5,"text":"b\n"}
                    ]
                }),
                true,
                true,
            );
            assert!(ordered.get("changes").is_some() && ordered.get("diff").is_none());
            let mut noop = json!({"path":path,"rev":ordered["rev"],"feedback":"preview","edits":[{"op":"move","source":[1,1],"after":1}]});
            let unchanged = call(noop.clone(), true, false);
            assert_eq!(unchanged["noop"], true);
            assert_eq!(unchanged["preview"], json!([]));
            noop["include_diff"] = json!(false);
            let invalid = call(noop, false, false);
            assert_eq!(invalid["next"], "revise");
            assert_eq!(invalid["field"], "feedback");
            assert_eq!(
                fs::read_to_string(root.join(path)).unwrap(),
                "{\n  TWO\n  three\n}\none\na\nb\n"
            );
        }
    }

    #[test]
    fn grants_require_an_editable_lookup_and_exact_version() {
        let dir = tempfile::tempdir().unwrap();
        let host = EditHost {
            inner: Workspace(dir.path().to_owned()),
            snapshot: Mutex::default(),
            commit: Arc::default(),
        };
        let version = host.inner.commit("note", None, "content").unwrap();
        let check = |path: &str, v: &FileVersion, allowed| {
            assert_eq!(host.allow_global_search(path, v), allowed);
            assert_eq!(host.allow_preview(path, v), allowed);
        };
        check("note", &version, false);
        futures_executor::block_on(host.lookup("note")).unwrap();
        check("note", &version, true);
        check("other", &version, false);
        check(
            "note",
            &FileVersion::new(&version.canonical_path, "different"),
            false,
        );
        std::os::unix::fs::symlink("note", dir.path().join("alias")).unwrap();
        for forbidden in ["alias", "nested/../note"] {
            assert!(matches!(
                futures_executor::block_on(host.lookup(forbidden)),
                Ok(ReadNode::OutsideWorkspace)
            ));
            check(forbidden, &version, false);
            check("note", &version, false);
        }
    }

    // A deterministic competing writer between the CAS and SDK readback.
    struct Interfering(Workspace);

    #[async_trait]
    impl ReadSource for Interfering {
        async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
            self.0.lookup(path).await
        }
    }

    #[async_trait]
    impl EditSink for Interfering {
        async fn compare_and_swap(
            &self,
            path: &str,
            expected: &FileVersion,
            before: &str,
            after: &str,
        ) -> Result<FileVersion, ApplyError> {
            let version = self
                .0
                .compare_and_swap(path, expected, before, after)
                .await?;
            self.0.commit(path, None, "other writer").unwrap();
            Ok(version)
        }
    }

    #[test]
    fn committed_unverified_never_shows_any_writers_patch() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        fs::write(dir.path().join("file"), "old").unwrap();
        let rev = revision(&tools, "read", "file");
        let result = run(
            Interfering(Workspace(tools.root.clone())),
            &tools.session,
            "id",
            json!({"path":"file","rev":rev,"feedback":"diff","edits":[{"op":"replace","range":[1,1],"text":"new"}]}),
        );
        assert!(result.output.is_error() && result.attempted && result.edit_diff.is_none());
        let body: Value = serde_json::from_str(result.output.content()).unwrap();
        assert_eq!(body["status"], "committed_unverified");
        assert_eq!(body["next"], "verify");
        assert!(body.get("diff").is_none());
    }

    #[test]
    fn ui_requires_a_verified_change_and_prefers_the_sdk_patch() {
        let commit = Commit {
            path: "note".into(),
            before: "old\n".into(),
            after: "new\n".into(),
        };
        let mut body = json!({"status":"ok","rev":"r","changed":1,"diff":"sdk"});
        assert_eq!(
            commit
                .ui_diff(&ToolOutput::text(body.to_string()))
                .as_deref(),
            Some("sdk")
        );
        assert!(
            commit
                .ui_diff(&ToolOutput::error_text(body.to_string()))
                .is_none()
        );
        body["diff"] = json!("");
        assert!(
            commit
                .ui_diff(&ToolOutput::text(body.to_string()))
                .unwrap()
                .contains("-old\n+new")
        );
        for (key, value) in [
            ("rev", Value::Null),
            ("changed", json!(0)),
            ("noop", json!(true)),
            ("status", json!("conflict")),
        ] {
            let mut invalid = body.clone();
            invalid[key] = value;
            assert!(
                commit
                    .ui_diff(&ToolOutput::text(invalid.to_string()))
                    .is_none()
            );
        }
    }
}
