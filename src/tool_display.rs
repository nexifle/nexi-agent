//! One display definition per tool. Both argument phases interpret the same
//! target strategy; the transcript and Activity sidebar select different verbs.
use crate::mcp::manager::{PREFIX, TOOLBOX};

pub(crate) enum TargetSpec {
    Field(&'static str),
    Literal(&'static str),
    /// MCP aliases must never expose an argument as their target.
    Name,
    Toolbox,
    Search,
    /// Resolve the command id only after arguments are complete.
    Command,
}

pub(crate) enum Category {
    Read,
    Command,
    Write,
    Edit,
    Action,
}

impl Category {
    pub const SUMMARY: [(Self, &'static str); 5] = [
        (Self::Read, "read"),
        (Self::Command, "command"),
        (Self::Write, "write"),
        (Self::Edit, "edit"),
        (Self::Action, "action"),
    ];
}

pub(crate) struct Display<'a> {
    pub target: TargetSpec,
    pub compact: &'a str,
    pub running: &'static str,
    pub done: &'static str,
    pub category: Category,
}

pub(crate) fn display(name: &str) -> Display<'_> {
    use Category::{Action, Edit, Read, Write};
    use TargetSpec::{Command, Field, Literal, Name, Search, Toolbox};
    let path = Field("path");
    let (target, compact, running, done, category) = match name {
        "read" | "read_image" => (path, "Read", "Reading", "Read", Read),
        "search" => (Search, "Search", "Searching", "Searched", Action),
        "read_result" => (
            Field("handle"),
            "Page result",
            "Paging result",
            "Paged result",
            Action,
        ),
        "exec" => (Field("command"), "Run", "Running", "Ran", Category::Command),
        "list_commands" => (Literal("commands"), "List", "Listing", "Listed", Action),
        "command_output" => (
            Command,
            "Read output",
            "Reading output",
            "Read output",
            Action,
        ),
        "stop_command" => (
            Command,
            "Stop command",
            "Stopping command",
            "Stopped command",
            Action,
        ),
        "write" => (path, "Write", "Writing", "Wrote", Write),
        "edit" => (path, "Edit", "Editing", "Edited", Edit),
        "list_memory" => (
            Literal("memories"),
            "List memory",
            "Listing memory",
            "Listed memory",
            Action,
        ),
        "read_memory" => (path, "Read memory", "Reading memory", "Read memory", Read),
        "write_memory" => (
            path,
            "Write memory",
            "Writing memory",
            "Wrote memory",
            Write,
        ),
        "edit_memory" => (path, "Edit memory", "Editing memory", "Edited memory", Edit),
        "delete_memory" => (
            path,
            "Delete memory",
            "Deleting memory",
            "Deleted memory",
            Action,
        ),
        "context_recall" => (Field("ref"), "Recall", "Recalling", "Recalled", Action),
        "context_record" => (Field("entity"), "Record", "Recording", "Recorded", Action),
        "spawn_agent" => (Field("name"), "Start", "Starting", "Started", Action),
        "send_message" => (Field("to"), "Message", "Messaging", "Messaged", Action),
        "stop_agent" => (Field("to"), "Stop", "Stopping", "Stopped", Action),
        "list_agents" => (Literal("team"), "List", "Listing", "Listed", Action),
        "list_models" => (Literal("models"), "List", "Listing", "Listed", Action),
        "load_skill" => (
            Field("name"),
            "Load skill",
            "Loading skill",
            "Loaded skill",
            Action,
        ),
        // Synthetic events and persisted legacy transcripts.
        "skill_cached" => (
            Field("name"),
            "Skill already loaded",
            "Skill already loaded",
            "Skill already loaded",
            Action,
        ),
        "wait_command" => (Command, "Wait for", "Waiting for", "Waited for", Action),
        "wait_agent" => (Field("to"), "Wait for", "Waiting for", "Checked", Action),
        "receive_mail" => (path, "Receive", "Receiving", "Received", Action),
        "complete_agent" => (path, "Complete", "Completing", "Completed", Action),
        TOOLBOX => (Toolbox, "Call", "Calling", "Called", Action),
        alias if alias.starts_with(PREFIX) => (Name, "Call", "Calling", "Called", Action),
        "" => (path, "Preparing tool", "Calling", "Called", Action),
        _ => (path, name, "Calling", "Called", Action),
    };
    Display {
        target,
        compact,
        running,
        done,
        category,
    }
}
