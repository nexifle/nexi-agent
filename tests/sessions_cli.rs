//! Session commands use local snapshots only: no terminal, configuration or network.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

const ID: &str = "34567890-0123-4567-8899-0123456789ab";

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nexi"))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .current_dir(home)
        .args(args)
        .output()
        .unwrap()
}

fn json_output(home: &Path, args: &[&str]) -> Value {
    let output = run(home, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn fixture() -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join(".nexi-agent/sessions/2026-03-11").join(ID);
    fs::create_dir_all(&session).unwrap();
    let header = json!({
        "cwd": home.path(), "updated": 100, "title": "Planning", "manual_title": true,
        "opening": "Hello", "messages": 1, "agents": 0, "model": "demo",
        "session_model": "demo/model", "session_memory": false,
    });
    let usage = json!([{}, {"elapsed": {"secs": 1, "nanos": 0}}]);
    let prompt = json!([["›", "Hello"], null, null]);
    fs::write(
        session.join("chat.jsonl"),
        format!("{header}\n{usage}\n{prompt}\n"),
    )
    .unwrap();
    // Resolve the path after the existing legacy-layout migration.
    let list = json_output(home.path(), &["sessions", "list", "--json"]);
    assert_eq!(list[0]["id"], ID);
    (home, PathBuf::from(list[0]["path"].as_str().unwrap()))
}

#[test]
fn list_inspect_and_fork_share_selectors_and_do_not_write_the_source() {
    let (home, path) = fixture();
    let root = home.path();
    let journal = fs::read(path.join("chat.jsonl")).unwrap();
    fs::write(path.join("workspace-guide.json"), r#""Guide""#).unwrap();
    for selector in ["last", "3456", ID, path.to_str().unwrap()] {
        let entry = json_output(root, &["session", "inspect", selector, "--json"]);
        assert_eq!(entry["transcript"][0]["text"], "Hello");
        assert_eq!(entry["id"], ID);
    }
    assert_eq!(json_output(root, &["session", "last", "--json"])["id"], ID);
    assert_eq!(json_output(root, &["session", ID, "--json"])["messages"], 1);
    let fork = json_output(root, &["session", "fork", "last", "--json"]);
    assert_ne!(fork["id"], ID);
    assert_eq!(fork["forked"], true);
    assert_eq!(fork["session_memory"], false);
    assert_eq!(fork["session_model"], "demo/model");
    let copy = Path::new(fork["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(copy.join("workspace-guide.json")).unwrap(),
        r#""Guide""#
    );
    assert_eq!(fs::read(path.join("chat.jsonl")).unwrap(), journal);
    assert!(!path.join("metadata.json").exists());
    let list = json_output(root, &["sessions", "--json"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["id"], fork["id"]);
    let output = run(root, &["session", "inspect", fork["id"].as_str().unwrap()]);
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("› Hello")
    );
}

#[test]
fn recover_copies_only_complete_team_records_including_legacy_logs() {
    let (home, path) = fixture();
    let log = "[0,[\"Saved\"]]\n[0,[\"Torn";
    let team = json!([{
        "name": "supervisor", "parent": null, "status": "Idle", "draft": "",
        "inbox": [], "log": ["Legacy"], "log_bytes": log.len() + 4
    }]);
    fs::write(path.join("agents.json"), team.to_string()).unwrap();
    fs::write(path.join("agent-log.jsonl"), log).unwrap();
    let recovered = json_output(home.path(), &["session", "recover", ID, "--json"]);
    let copy = Path::new(recovered["path"].as_str().unwrap());
    let copied = fs::read_to_string(copy.join("agent-log.jsonl")).unwrap();
    assert_eq!(copied, "[0,[\"Legacy\"]]\n[0,[\"Saved\"]]\n");
    let state: Value =
        serde_json::from_slice(&fs::read(copy.join("agents.json")).unwrap()).unwrap();
    assert_eq!(state[0]["log_bytes"], copied.len());
    assert_eq!(
        fs::read_to_string(path.join("agents.json")).unwrap(),
        team.to_string()
    );
    assert_eq!(
        fs::read_to_string(path.join("agent-log.jsonl")).unwrap(),
        log
    );
    assert!(!path.join("agents.recovery.json").exists());
}

#[test]
fn recover_short_journal_or_damaged_snapshot_to_a_new_session_only() {
    let (home, path) = fixture();
    let root = home.path();
    let journal = path.join("chat.jsonl");
    let mut lines = fs::read_to_string(&journal).unwrap();
    let mut header: Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
    header["usage"] = serde_json::from_str(lines.lines().nth(1).unwrap()).unwrap();
    lines.push_str("[1,[[\"●\",\"Visible\"],null,null]]\n[2,[[\"●\",\"Torn");
    fs::write(&journal, &lines).unwrap();
    header["messages"] = json!(3);
    header["bytes"] = json!(lines.len() + 20);
    let meta = path.join("metadata.json");
    for (snapshot, expected) in [(header.to_string(), 2), ("{".to_owned(), 1)] {
        fs::write(&meta, &snapshot).unwrap();
        let recovered = json_output(root, &["session", "recover", ID, "--json"]);
        assert_ne!(recovered["id"], ID);
        assert_eq!(recovered["messages"], expected);
        assert_eq!(fs::read_to_string(&meta).unwrap(), snapshot);
        assert_eq!(fs::read_to_string(&journal).unwrap(), lines);
        assert!(!path.join("metadata.recovery.json").exists());
    }
}

#[test]
fn locked_ambiguous_outside_and_unsafe_sessions_are_not_copied() {
    let (home, path) = fixture();
    let root = home.path();
    #[cfg(unix)]
    let lock = {
        let lock = fs::File::open(&path).unwrap();
        lock.try_lock().unwrap();
        lock
    };
    #[cfg(windows)]
    let lock = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .unwrap()
    };
    assert!(!run(root, &["session", "fork", ID]).status.success());
    drop(lock);
    assert!(
        !run(root, &["session", "fork", root.to_str().unwrap()])
            .status
            .success()
    );
    let other = path.with_file_name("34567890-0123-4567-8899-0123456789ac");
    fs::create_dir(&other).unwrap();
    fs::copy(path.join("chat.jsonl"), other.join("chat.jsonl")).unwrap();
    let output = run(root, &["session", "inspect", "345"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Ambiguous")
    );
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;
    symlink(path.join("chat.jsonl"), path.join("context-0.jsonl")).unwrap();
    assert!(!run(root, &["session", "fork", ID]).status.success());
    fs::write(other.join("chat.jsonl"), "broken\n").unwrap();
    assert!(
        !run(root, &["session", "recover", other.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(
        json_output(root, &["sessions", "--json"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn help_and_usage_work_without_sessions() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["session", "--help"][..],
        &["sessions", "--help"],
        &["session", "recover", "-h"],
    ] {
        let output = run(home.path(), args);
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains("Usage:"));
    }
    assert!(!run(home.path(), &["session", "fork"]).status.success());
    assert!(
        !run(home.path(), &["sessions", "--unknown"])
            .status
            .success()
    );
    assert_eq!(json_output(home.path(), &["sessions", "--json"]), json!([]));
}
