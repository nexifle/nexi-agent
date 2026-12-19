//! Assemble a complete provider turn before allowing any side effects.
use super::{
    Api, context,
    tools::{Executed, MailOutcome, Tools},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

/// Transcript-safe summary of a tool call whose arguments are still streaming.
/// Never carries raw argument JSON, file contents, or tool output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamingCall {
    pub index: u64,
    pub name: String,
    pub name_ready: bool,
    pub target: String,
    pub bytes: usize,
}

/// Progress is local to the transcript. Keep command output out of team logs.
#[derive(Debug, PartialEq)]
pub enum Progress {
    Compaction(&'static str),
    Commentary(String),
    Steered {
        reply: Option<String>,
        ids: Vec<u64>,
    },
    Superseded,
    Retrying(String),
    /// In-flight tool call preview while provider arguments are still streaming.
    Calling(Vec<StreamingCall>),
    Started {
        edit_ops: Option<String>,
        name: String,
        target: String,
    },
    ExecOutput(String),
    Finished {
        error: Option<String>,
        name: Option<&'static str>,
        target: Option<String>,
    },
    /// Incoming team mail outside `wait_agent`. Contains only a sanitized
    /// sender and status summary, never raw message body content.
    Received(String),
    /// Incoming subagent completion mail outside `wait_agent`. Contains only a
    /// sanitized sender summary, never raw message body content.
    Completed(String),
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
pub(super) struct Calls {
    chat: BTreeMap<u64, Call>,
    responses_pending: BTreeMap<u64, Call>,
    output: Vec<Value>,
    reasoning: String,
}

const MAX_PARTIAL_TARGET_BYTES: usize = 4096;

enum TargetSpec {
    Field(&'static str),
    Literal(&'static str),
    /// Sanitized provenance instead of a model argument: an MCP alias never
    /// shows an argument value as its transcript target.
    Name,
}

// Only expose known operation names and counts, never provider-supplied text.
fn edit_summary(name: &str, args: &Value) -> Option<String> {
    if name != "edit" {
        return None;
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for edit in args["edits"].as_array()? {
        let op = edit["op"].as_str()?;
        if !matches!(
            op,
            "compose" | "copy" | "wrap" | "insert" | "delete" | "replace" | "substitute"
        ) {
            return None;
        }
        if let Some((_, n)) = counts.iter_mut().find(|(key, _)| *key == op) {
            *n += 1;
        } else {
            counts.push((op, 1));
        }
    }
    (!counts.is_empty()).then(|| {
        counts
            .into_iter()
            .map(|(op, n)| {
                if n == 1 {
                    op.to_owned()
                } else {
                    format!("{op} × {n}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    })
}

fn target_spec(name: &str) -> TargetSpec {
    if name.starts_with(crate::mcp::manager::PREFIX) {
        return TargetSpec::Name;
    }
    match name {
        "exec" => TargetSpec::Field("command"),
        "list_commands" => TargetSpec::Literal("commands"),
        "command_output" | "stop_command" | "wait_command" => TargetSpec::Field("command_id"),
        "context_recall" => TargetSpec::Field("ref"),
        "context_record" => TargetSpec::Field("entity"),
        "spawn_agent" => TargetSpec::Field("name"),
        "send_message" | "stop_agent" => TargetSpec::Field("to"),
        "list_agents" | "wait_agent" => TargetSpec::Literal("team"),
        "list_models" => TargetSpec::Literal("models"),
        _ => TargetSpec::Field("path"),
    }
}

fn skip_ws(bytes: &[u8], i: &mut usize) {
    while matches!(bytes.get(*i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        *i += 1;
    }
}

fn parse_hex4(bytes: &[u8], i: usize) -> Option<u16> {
    let slice = bytes.get(i..i + 4)?;
    let text = std::str::from_utf8(slice).ok()?;
    u16::from_str_radix(text, 16).ok()
}

fn skip_json_string_rest(bytes: &[u8], i: &mut usize) -> bool {
    while let Some(&byte) = bytes.get(*i) {
        if byte == b'"' {
            *i += 1;
            return true;
        }
        if byte == b'\\' {
            if *i + 1 >= bytes.len() {
                return false;
            }
            *i += 2;
        } else {
            *i += 1;
        }
    }
    false
}

fn read_json_string(
    raw: &str,
    i: &mut usize,
    cap: usize,
    stop_at_newline: bool,
) -> (String, bool, bool) {
    let bytes = raw.as_bytes();
    debug_assert_eq!(bytes.get(*i), Some(&b'"'));
    *i += 1;
    let mut out = String::new();
    while *i < bytes.len() {
        let byte = bytes[*i];
        if byte == b'"' {
            *i += 1;
            return (out, true, false);
        }
        let ch = if byte == b'\\' {
            let Some(&esc) = bytes.get(*i + 1) else {
                return (out, false, false);
            };
            match esc {
                b'"' => {
                    *i += 2;
                    '"'
                }
                b'\\' => {
                    *i += 2;
                    '\\'
                }
                b'/' => {
                    *i += 2;
                    '/'
                }
                b'b' => {
                    *i += 2;
                    '\u{0008}'
                }
                b'f' => {
                    *i += 2;
                    '\u{000c}'
                }
                b'n' => {
                    *i += 2;
                    '\n'
                }
                b'r' => {
                    *i += 2;
                    '\r'
                }
                b't' => {
                    *i += 2;
                    '\t'
                }
                b'u' => {
                    let Some(code) = parse_hex4(bytes, *i + 2) else {
                        return (out, false, false);
                    };
                    if (0xD800..=0xDBFF).contains(&code) {
                        if bytes.get(*i + 6) != Some(&b'\\') || bytes.get(*i + 7) != Some(&b'u') {
                            return (out, false, false);
                        }
                        let Some(low) = parse_hex4(bytes, *i + 8) else {
                            return (out, false, false);
                        };
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return (out, false, false);
                        }
                        let scalar = 0x1_0000
                            + ((u32::from(code) - 0xD800) << 10)
                            + (u32::from(low) - 0xDC00);
                        let Some(combined) = char::from_u32(scalar) else {
                            return (out, false, false);
                        };
                        *i += 12;
                        combined
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        return (out, false, false);
                    } else {
                        let Some(decoded) = char::from_u32(u32::from(code)) else {
                            return (out, false, false);
                        };
                        *i += 6;
                        decoded
                    }
                }
                _ => return (out, false, false),
            }
        } else {
            let ch = raw[*i..].chars().next().unwrap();
            *i += ch.len_utf8();
            ch
        };
        if stop_at_newline && matches!(ch, '\n' | '\r') {
            return (out, false, true);
        }
        if out.len() + ch.len_utf8() > cap {
            if stop_at_newline {
                return (out, false, true);
            }
            return (out, skip_json_string_rest(bytes, i), true);
        }
        out.push(ch);
    }
    (out, false, false)
}

fn skip_json_value(bytes: &[u8], i: &mut usize) -> bool {
    skip_ws(bytes, i);
    match bytes.get(*i) {
        None => false,
        Some(&b'"') => {
            *i += 1;
            skip_json_string_rest(bytes, i)
        }
        Some(&b'{' | &b'[') => {
            let mut depth = 0usize;
            while let Some(&byte) = bytes.get(*i) {
                match byte {
                    b'"' => {
                        *i += 1;
                        if !skip_json_string_rest(bytes, i) {
                            return false;
                        }
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        *i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        *i += 1;
                        if depth == 0 {
                            return true;
                        }
                    }
                    _ => *i += 1,
                }
            }
            false
        }
        Some(_) => {
            let start = *i;
            while let Some(&byte) = bytes.get(*i) {
                if matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                *i += 1;
            }
            *i > start
        }
    }
}

/// Extract a depth-1 JSON string value (even while the JSON object or string
/// is still incomplete), stopping cleanly before incomplete escapes/surrogates,
/// at the first newline, or at [`MAX_PARTIAL_TARGET_BYTES`].
fn extract_partial_json_string(raw: &str, key: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    skip_ws(bytes, &mut i);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        let (found, closed, truncated) = read_json_string(raw, &mut i, key.len(), false);
        if !closed {
            return None;
        }
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(bytes, &mut i);
        if !truncated && found == key {
            if bytes.get(i) != Some(&b'"') {
                return None;
            }
            let (value, _, _) = read_json_string(raw, &mut i, MAX_PARTIAL_TARGET_BYTES, true);
            return (!value.is_empty()).then_some(value);
        }
        if !skip_json_value(bytes, &mut i) {
            return None;
        }
        skip_ws(bytes, &mut i);
        match bytes.get(i) {
            Some(&b',') => i += 1,
            _ => return None,
        }
    }
}

// The first line is host-authored command metadata. Preserve output verbatim,
// including empty lines, and show launch/validation errors as they are.
fn exec_body(text: &str) -> &str {
    text.split_once('\n').map_or(text, |(_, output)| output)
}

fn prepare_reads(
    root: &std::path::Path,
    calls: &[Call],
) -> Vec<Option<super::tools::PreparedRead>> {
    // Each workspace snapshot can hold up to 32 MiB. Any other tool is a barrier.
    let count = calls
        .iter()
        .take(4)
        .take_while(|call| call.name == "read")
        .count();
    if count < 2 {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let jobs: Vec<_> = calls[..count]
            .iter()
            .map(|call| {
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    Tools::prepare_read(root, &serde_json::from_str(&call.arguments).ok()?)
                })
            })
            .collect();
        // Keep one slot per call. On spawn or worker failure, use the normal serial path.
        jobs.into_iter()
            .map(|job| job.ok().and_then(|j| j.join().ok().flatten()))
            .collect()
    })
}

impl Calls {
    pub fn chat_delta(&mut self, part: &Value) -> bool {
        if let Some(text) = part["reasoning_content"].as_str() {
            self.reasoning.push_str(text)
        }
        let Some(items) = part["tool_calls"].as_array() else {
            return false;
        };
        let mut updated = false;
        for (pos, item) in items.iter().enumerate() {
            let index = item["index"].as_u64().unwrap_or(pos as u64);
            let call = self.chat.entry(index).or_default();
            call.id.push_str(item["id"].as_str().unwrap_or_default());
            let function = &item["function"];
            call.name
                .push_str(function["name"].as_str().unwrap_or_default());
            call.arguments
                .push_str(function["arguments"].as_str().unwrap_or_default());
            updated = true;
        }
        updated
    }

    fn find_response_call_mut(&mut self, chunk: &Value) -> Option<&mut Call> {
        if let Some(index) = chunk["output_index"].as_u64()
            && self.responses_pending.contains_key(&index)
        {
            return self.responses_pending.get_mut(&index);
        }
        let item_id = chunk["item_id"].as_str().filter(|id| !id.is_empty())?;
        self.responses_pending
            .values_mut()
            .find(|call| call.id == item_id)
    }

    pub fn response_item_added(&mut self, chunk: &Value) -> bool {
        let item = &chunk["item"];
        if item["type"] != "function_call" {
            return false;
        }
        let index = chunk["output_index"]
            .as_u64()
            .unwrap_or(self.responses_pending.len() as u64);
        let call = self.responses_pending.entry(index).or_default();
        if let Some(id) = item["id"].as_str().or_else(|| item["call_id"].as_str()) {
            call.id = id.to_owned();
        }
        if let Some(name) = item["name"].as_str() {
            call.name = name.to_owned();
        }
        if let Some(arguments) = item["arguments"].as_str() {
            call.arguments = arguments.to_owned();
        }
        true
    }

    pub fn response_arguments_delta(&mut self, chunk: &Value) -> bool {
        let Some(delta) = chunk["delta"].as_str() else {
            return false;
        };
        let Some(call) = self.find_response_call_mut(chunk) else {
            return false;
        };
        call.arguments.push_str(delta);
        true
    }

    pub fn response_arguments_done(&mut self, chunk: &Value) -> bool {
        let Some(arguments) = chunk["arguments"].as_str() else {
            return false;
        };
        let Some(call) = self.find_response_call_mut(chunk) else {
            return false;
        };
        if call.name.is_empty()
            && let Some(name) = chunk["name"].as_str()
        {
            call.name = name.to_owned();
        }
        call.arguments = arguments.to_owned();
        true
    }

    pub fn streaming_calls(&self) -> Vec<StreamingCall> {
        let (map, always_ready) = if !self.chat.is_empty() {
            (&self.chat, false)
        } else {
            (&self.responses_pending, true)
        };
        map.iter()
            .filter(|(_, call)| {
                !call.id.is_empty() || !call.name.is_empty() || !call.arguments.is_empty()
            })
            .map(|(&index, call)| {
                let name_ready = always_ready || !call.arguments.is_empty();
                let target = if name_ready && !call.name.is_empty() {
                    match target_spec(&call.name) {
                        TargetSpec::Literal(value) => value.to_owned(),
                        TargetSpec::Field(field) => {
                            extract_partial_json_string(&call.arguments, field).unwrap_or_default()
                        }
                        // The frozen catalog only exists once the turn is built,
                        // so a preview shows the reserved alias itself.
                        TargetSpec::Name => call.name.clone(),
                    }
                } else {
                    String::new()
                };
                StreamingCall {
                    index,
                    name: call.name.clone(),
                    name_ready,
                    target,
                    bytes: call.arguments.len(),
                }
            })
            .collect()
    }

    pub fn finished_item(&mut self, item: &Value) {
        self.output.push(item.clone());
    }

    pub fn collect(&mut self, api: Api, body: &Value) {
        match api {
            Api::ChatCompletions => {
                self.chat_delta(&body["choices"][0]["message"]);
            }
            Api::Responses => {
                if let Some(items) = body["output"].as_array()
                    && !items.is_empty()
                {
                    self.output.clone_from(items);
                }
            }
        }
    }

    pub fn pending(&self) -> bool {
        !self.chat.is_empty() || self.output.iter().any(|v| v["type"] == "function_call")
    }

    pub fn run(
        self,
        api: Api,
        tools: &Tools,
        body: &mut Value,
        text: &str,
        parallel: bool,
        mut notify: impl FnMut(Progress) -> Result<()>,
    ) -> Result<(Vec<context::Observation>, Vec<super::tools::Steer>)> {
        let calls: Vec<Call> = match api {
            Api::ChatCompletions => self.chat.into_values().collect(),
            Api::Responses => self
                .output
                .iter()
                .filter(|v| v["type"] == "function_call")
                .map(|v| Call {
                    id: v["call_id"].as_str().unwrap_or_default().into(),
                    name: v["name"].as_str().unwrap_or_default().into(),
                    arguments: v["arguments"].as_str().unwrap_or_default().into(),
                })
                .collect(),
        };
        // Streaming can split function names across deltas. Only apply the
        // workspace batch limit once all names have been assembled.
        let workspace_calls = calls
            .iter()
            .filter(|c| {
                !matches!(
                    c.name.as_str(),
                    "spawn_agent"
                        | "list_agents"
                        | "send_message"
                        | "wait_agent"
                        | "list_models"
                        | "stop_agent"
                )
            })
            .count();
        ensure!(workspace_calls <= 32, "Too many workspace tool calls");
        let mut ids = HashSet::new();
        ensure!(
            calls
                .iter()
                .all(|c| !c.id.is_empty() && !c.name.is_empty() && ids.insert(&c.id)),
            "Invalid or duplicate tool call"
        );
        let key = api.input_key();
        let messages = body[key]
            .as_array_mut()
            .context("Expected a message list")?;
        match api {
            Api::ChatCompletions => {
                let items: Vec<_> = calls
                    .iter()
                    .map(|c| {
                        json!({"type":"function","id":c.id,
                           "function":{"name":c.name,"arguments":c.arguments}})
                    })
                    .collect();
                let mut message = json!({"role":"assistant","content":text,"tool_calls":items});
                if !self.reasoning.is_empty() {
                    message["reasoning_content"] = json!(self.reasoning)
                }
                messages.push(message);
            }
            Api::Responses => messages.extend(self.output),
        }
        if !text.trim().is_empty() {
            notify(Progress::Commentary(text.to_owned()))?;
        }
        let mut images = Vec::new();
        let mut observations = Vec::new();
        let mut steered = Vec::new();
        let mut prepared = Vec::new().into_iter();
        let mut batch_revision = 0;
        for (index, call) in calls.iter().enumerate() {
            if let Some(member) = &tools.member {
                member.check()?;
            }
            // Complete the wire batch without executing unstarted calls after
            // cancellation or once the user has submitted a steering message.
            let skip = if tools.cancelled() {
                Some(("interrupted", "Not executed: interrupted by user", true))
            } else {
                if steered.is_empty() {
                    steered = tools.take_steers();
                }
                (!steered.is_empty()).then_some((
                    "skipped",
                    "Not executed: skipped due to user steering message",
                    false,
                ))
            };
            if let Some((kind, message, failed)) = skip {
                messages.push(match api {
                    Api::ChatCompletions => {
                        json!({"role":"tool","tool_call_id":call.id,"content":message})
                    }
                    Api::Responses => {
                        json!({"type":"function_call_output","call_id":call.id,"output":message})
                    }
                });
                observations.push(context::Observation::capture(
                    tools,
                    kind,
                    &Value::Null,
                    failed,
                    None,
                    tools.revision().load(std::sync::atomic::Ordering::SeqCst),
                    &call.id,
                    false,
                ));
                continue;
            }
            let args: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
            let target = match target_spec(&call.name) {
                TargetSpec::Literal(value) => value.to_owned(),
                TargetSpec::Field(field) => args[field].as_str().unwrap_or_default().to_owned(),
                TargetSpec::Name => tools
                    .mcp_provenance(&call.name)
                    .unwrap_or_else(|| call.name.clone()),
            };
            notify(Progress::Started {
                edit_ops: edit_summary(&call.name, &args),
                name: call.name.clone(),
                target,
            })?;
            // Keep Started/Finished paired: the transcript marks the last
            // started action as finished. Only snapshot I/O runs ahead.
            if prepared.len() == 0 {
                batch_revision = tools.revision().load(std::sync::atomic::Ordering::SeqCst);
                if parallel {
                    prepared = prepare_reads(&tools.root, &calls[index..]).into_iter();
                }
            }
            let executed = match prepared.next().flatten() {
                Some(source) => Executed {
                    output: tools.finish_read(&call.id, args.clone(), source),
                    exit: None,
                    mail: None,
                    attempted: false,
                },
                None => tools.execute(&call.id, &call.name, &call.arguments, index),
            };
            let (result, exit, mail) = (executed.output, executed.exit, executed.mail);
            let mut observation = context::Observation::capture(
                tools,
                &call.name,
                &args,
                result.is_error(),
                exit,
                batch_revision,
                &call.id,
                executed.attempted,
            );
            observation.images = result.images().len();
            observations.push(observation);
            let error = result.is_error().then(|| {
                if matches!(call.name.as_str(), "exec" | "wait_command") {
                    if let Some(code) = exit {
                        return format!("Command failed (exit code {code})");
                    }
                    return "Command failed".to_owned();
                }
                match call.name.as_str() {
                    "read" => match result.content().split(':').next() {
                        Some("AGT_READ_NOT_FOUND") => "Not found",
                        Some("AGT_READ_OUTSIDE_WORKSPACE" | "AGT_READ_UNSAFE_PATH") => {
                            "Path blocked"
                        }
                        Some("AGT_READ_IS_DIRECTORY") => "Is a directory",
                        Some("AGT_READ_FORBIDDEN") => "Access denied",
                        Some("AGT_READ_BINARY") => "Binary file",
                        Some("AGT_READ_LIMIT_EXCEEDED") => "Read limit exceeded",
                        _ => "Read failed",
                    },
                    "write" => "Write failed",
                    "edit" => "Edit failed",
                    _ => "Failed",
                }
                .to_owned()
            });
            let (name, target) = if error.is_some() {
                (None, None)
            } else {
                match mail {
                    Some(MailOutcome::Received(summary)) => (Some("receive_mail"), Some(summary)),
                    Some(MailOutcome::Completed(summary)) => {
                        (Some("complete_agent"), Some(summary))
                    }
                    Some(MailOutcome::Empty) => (None, Some("team · no updates".into())),
                    None => (None, None),
                }
            };
            if call.name == "exec" {
                notify(Progress::ExecOutput(exec_body(result.content()).to_owned()))?;
            }
            notify(Progress::Finished {
                error,
                name,
                target,
            })?;
            let message = match api {
                Api::ChatCompletions => {
                    json!({"role":"tool","tool_call_id":call.id,"content":result.content()})
                }
                Api::Responses => {
                    json!({"type":"function_call_output","call_id":call.id,"output":result.content()})
                }
            };
            messages.push(message);
            for image in result.images() {
                let url = format!(
                    "data:{};base64,{}",
                    image.media_type(),
                    STANDARD.encode(image.bytes())
                );
                images.push(match api {
                    Api::ChatCompletions => json!({"type":"image_url","image_url":{"url":url}}),
                    Api::Responses => json!({"type":"input_image","image_url":url}),
                });
            }
        }
        if !images.is_empty() {
            messages.push(json!({"role":"user","content":images}))
        }
        Ok((observations, steered))
    }
}

const EDIT_DESCRIPTION: &str = r#"Edit an existing UTF-8 file atomically. First use the Revision from read as rev, then reuse the latest successful edit's non-null rev for this file. Use original 1-based inclusive line numbers throughout the batch.
Choose the smallest operation:
- substitute literal matches (exact expect count); insert new lines after N (0 at start); delete unwanted lines; copy to duplicate a block.
- wrap to enclose a block with full opening/closing lines. Handles line breaks; indent adds spaces to nonblank lines:
{"op":"wrap","range":[2,5],"before":"try {","after":"}","indent":2}
- replace for entirely new content (preserves final terminator). Prefer compose over large replace to reorder blocks or mix unchanged refs with new text. Check ref bounds. Parts join exactly; refs retain line endings, text needs explicit newlines:
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"text":"run();\n"},{"ref":[2,3]}]}
Keep targets disjoint. Each insert/copy point must be unique and outside other targets including boundaries ([2,5] excludes after 1 through 5). Merge touching insertions using wrap or compose.
Specify newline for mixed endings when wrapping. Nonconflicting edits rebase by default. On conflict reread and revise. Omit include_diff unless needed."#;
pub(super) fn definitions(api: Api, tools: &Tools, fallback: Option<&str>) -> Value {
    Value::Array(
        tools
            .specs()
            .map(|spec| {
                let description = if spec.name() == "edit" {
                    EDIT_DESCRIPTION
                } else {
                    spec.description()
                };
                json!({
                    "name":spec.name(),
                    "description":description,
                    "parameters":spec.input_schema()
                })
            })
            .chain(context::definitions())
            .chain(tools.member.iter().flat_map(|member| {
                let defaults = member.subagent_defaults();
                crate::team::definitions_for(Some(&defaults))
            }))
            // MCP descriptors follow the frozen turn, in catalog order, so the
            // tool prefix stays byte-stable while a turn is in flight.
            .chain(tools.mcp_definitions())
            .map(|mut function| {
                if let Some(prompt) = fallback {
                    function["description"] = json!(format!(
                        "{}\n{prompt}",
                        function["description"].as_str().unwrap()
                    ));
                }
                match api {
                    Api::ChatCompletions => json!({"type":"function","function":function}),
                    Api::Responses => {
                        function["type"] = json!("function");
                        function["strict"] = json!(false);
                        function
                    }
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Provider, llm::Llm};
    use std::time::Duration;
    use tiny_http::{Response, Server};

    #[test]
    fn continues_beyond_twelve_rounds_and_reports_real_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        std::fs::write(dir.path().join("note"), "data").unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions","base_url":format!("http://{}/v1",server.server_addr()),
            "models":["test"]
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = client
                .turn(
                    &[],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });
        for round in 0..=14 {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(body["messages"].as_array().unwrap().len(), 2 + round * 2);
            let message = if round == 14 {
                json!({"content":"Done"})
            } else {
                let path = if round == 0 { "missing" } else { "note" };
                json!({"content":if round==0 {"Checking files"} else {""},
                       "tool_calls":[{"id":format!("call-{round}"),"type":"function",
                       "function":{"name":"read","arguments":json!({"path":path}).to_string()}}]})
            };
            req.respond(Response::from_string(
                json!({"choices":[{"message":message}],
                "usage":{"total_tokens":2}})
                .to_string(),
            ))
            .unwrap();
        }
        let (reply, events) = worker.join().unwrap();
        assert_eq!(reply.text, "Done");
        assert_eq!(reply.usage.total, Some(2));
        assert_eq!(events.len(), 29);
        assert_eq!(events[0], Progress::Commentary("Checking files".into()));
        assert_eq!(
            events[1],
            Progress::Started {
                edit_ops: None,
                name: "read".into(),
                target: "missing".into()
            }
        );
        assert_eq!(
            events[2],
            Progress::Finished {
                error: Some("Not found".into()),
                name: None,
                target: None,
            }
        );
        assert_eq!(
            events[28],
            Progress::Finished {
                error: None,
                name: None,
                target: None,
            }
        );
    }

    #[test]
    fn command_details_exclude_exec_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        for (cmd, expected) in [
            ("true", ""),
            ("printf 'hello\\n'", "hello\n"),
            ("printf error >&2; exit 1", "error"),
        ] {
            let result = tools.call("cmd", "exec", &json!({"command":cmd}).to_string());
            assert_eq!(exec_body(result.content()), expected);
        }
    }

    #[test]
    fn reads_run_ahead_only_within_a_bounded_batch() {
        for parallel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let path = dir.path().join("file");
            std::fs::write(&path, "before").unwrap();
            let mut calls = Calls::default();
            for i in 0..5 {
                calls.finished_item(&json!({"type":"function_call","call_id":i.to_string(),
                    "name":"read","arguments":r#"{"path":"file"}"#}));
            }
            let mut body = json!({"input":[]});
            let mut events = Vec::new();
            let (_, steered) = calls
                .run(Api::Responses, &tools, &mut body, "", parallel, |event| {
                    events.push(event);
                    // Change the file between reporting the first and second calls.
                    if events.len() == 2 {
                        std::fs::write(&path, "after")?;
                    }
                    Ok(())
                })
                .unwrap();
            assert!(steered.is_empty());
            assert_eq!(events.len(), 10);
            for i in 0..5 {
                assert!(matches!(events[2 * i], Progress::Started { .. }));
                assert_eq!(
                    events[2 * i + 1],
                    Progress::Finished {
                        error: None,
                        name: None,
                        target: None,
                    }
                );
                let result = &body["input"][5 + i];
                assert_eq!(result["call_id"], i.to_string());
                let expected = if i == 0 || (parallel && i < 4) {
                    "before"
                } else {
                    "after"
                };
                assert!(result["output"].as_str().unwrap().contains(expected));
            }
        }
    }

    #[test]
    fn writes_separate_read_batches_and_parallel_revisions_support_edits() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for (id, name) in ["read", "read", "write", "read", "read"].iter().enumerate() {
            let mut args = json!({"path":"file"});
            if *name == "write" {
                args["content"] = json!("created\n");
            }
            calls.finished_item(&json!({"type":"function_call","call_id":id.to_string(),
                "name":name,"arguments":args.to_string()}));
        }
        let mut body = json!({"input":[]});
        let mut errors = Vec::new();
        let (observations, steered) = calls
            .run(Api::Responses, &tools, &mut body, "", true, |event| {
                if let Progress::Finished { error, .. } = event {
                    errors.push(error);
                }
                Ok(())
            })
            .unwrap();
        assert!(steered.is_empty());
        assert_eq!(
            errors,
            [
                Some("Not found".into()),
                Some("Not found".into()),
                None,
                None,
                None
            ]
        );
        assert_eq!(observations.len(), 5);
        let output = body["input"][9]["output"].as_str().unwrap();
        let rev = output
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Revision: ")
            .unwrap();
        let args = json!({"path":"file","rev":rev,"edits":[{"op":"replace","range":[1,1],"text":"edited"}]});
        let result = tools
            .execute("edit-id", "edit", &args.to_string(), 0)
            .output;
        assert!(!result.is_error(), "{}", result.content());
        let response: Value = serde_json::from_str(result.content()).unwrap();
        let next_rev = response["rev"].as_str().unwrap();
        assert_ne!(next_rev, rev);
        let next = json!({"path":"file","rev":next_rev,"edits":[{"op":"replace","range":[1,1],"text":"edited again"}]});
        let result = tools
            .execute("edit-again", "edit", &next.to_string(), 0)
            .output;
        assert!(!result.is_error(), "{}", result.content());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("file")).unwrap(),
            "edited again\n"
        );
    }

    #[test]
    fn duplicate_ids_reject_the_entire_batch() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        let item = json!({"type":"function_call","call_id":"same","name":"write",
            "arguments":r#"{"path":"file","content":"hello"}"#});
        calls.finished_item(&item);
        calls.finished_item(&item);
        let mut body = json!({"input":[]});
        assert!(
            calls
                .run(Api::Responses, &tools, &mut body, "", true, |_| Ok(()))
                .is_err()
        );
        assert!(!dir.path().join("file").exists());
    }

    #[test]
    fn edit_summary_counts_in_first_seen_order_without_leaking_arguments() {
        let args = json!({"edits":[{"op":"compose","parts":[{"text":"private"}]},{"op":"insert"},{"op":"compose"}]});
        assert_eq!(
            edit_summary("edit", &args).as_deref(),
            Some("compose × 2, insert")
        );
        assert_eq!(edit_summary("read", &args), None);
        assert_eq!(
            edit_summary("edit", &json!({"edits":[{"op":"private"}]})),
            None
        );
    }

    #[test]
    fn tool_descriptions_can_carry_the_workspace_for_both_apis() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let prompt = tools.instructions();
        for api in [Api::ChatCompletions, Api::Responses] {
            let specs = definitions(api, &tools, Some(&prompt));
            for spec in specs.as_array().unwrap() {
                let function = spec.get("function").unwrap_or(spec);
                assert!(function["description"].as_str().unwrap().contains(&prompt));
                let schema = &function["parameters"];
                match function["name"].as_str().unwrap() {
                    "edit" => {
                        let description = function["description"].as_str().unwrap();
                        assert!(!description.contains("Read first."));
                        assert!(description.contains("Prefer compose over large replace"));
                        assert!(description.contains(r#"{"ref":[4,5]},{"text":"#));
                        for op in [
                            "substitute",
                            "insert",
                            "delete",
                            "copy",
                            "wrap",
                            "replace",
                            "compose",
                        ] {
                            assert!(EDIT_DESCRIPTION.contains(op));
                        }
                        assert!(description.contains("use the Revision from read"));
                        assert!(
                            description.contains("reuse the latest successful edit's non-null rev")
                        );
                        assert!(description.contains("1-based inclusive line numbers"));
                    }
                    "exec" => {
                        assert!(
                            function["description"]
                                .as_str()
                                .unwrap()
                                .contains("Prefer edit for targeted file changes")
                        );
                        assert_eq!(schema["required"], json!(["command"]));
                        assert_eq!(schema["properties"]["background"]["default"], false);
                        assert_eq!(schema["properties"]["timeout_ms"]["minimum"], 0);
                    }
                    "command_output" | "wait_command" | "stop_command" => {
                        assert_eq!(schema["required"], json!(["command_id"]));
                        assert_eq!(schema["properties"]["command_id"]["type"], "string");
                    }
                    "list_commands" => assert_eq!(schema["properties"], json!({})),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn round_trip_both_protocols_and_stream_modes() {
        for chat in [true, false] {
            for stream in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let tools = Tools::new(dir.path()).unwrap();
                let server = Server::http("127.0.0.1:0").unwrap();
                let api = if chat {
                    "chat-completions"
                } else {
                    "responses"
                };
                let provider:Provider=serde_json::from_value(json!({
                    "api":api,"base_url":format!("http://{}/v1",server.server_addr()),"models":["test"],
                    "settings":{"test":{
                        "capabilities":{"tool_calling":"disabled","streaming":if stream{"enabled"}else{"disabled"}},
                        "advanced":{"extra_params":{"tool_choice":"none"}}
                    }}
                })).unwrap();
                let client = Llm::new(&provider, "test").unwrap();
                let worker =
                    std::thread::spawn(move || client.turn(&[], &tools, |_, _| Ok(()), |_| Ok(())));
                let receive = || {
                    let mut req = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    assert_eq!(body["tools"].as_array().unwrap().len(), 10);
                    let prompt = if chat {
                        &body["messages"][1]["content"]
                    } else {
                        &body["input"][0]["content"]
                    };
                    assert!(
                        prompt
                            .as_str()
                            .unwrap()
                            .contains(dir.path().canonicalize().unwrap().to_str().unwrap())
                    );
                    assert_eq!(body["tool_choice"], "auto");
                    assert_eq!(body["stream"] == true, stream);
                    (req, body)
                };
                let (req, body) = receive();
                let args = r#"{"path":"file","content":"hello"}"#;
                let response = if chat {
                    assert_eq!(body["tools"][0]["function"]["name"], "read");
                    let mut call = json!({"index":0,"id":"c1","type":"function","function":{"name":"write","arguments":args}});
                    if stream {
                        call["function"]["arguments"] = json!(&args[..5]);
                        let first = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
                        let last = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":&args[5..]}}]},"finish_reason":"tool_calls"}],"usage":{"total_tokens":3}});
                        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")
                    } else {
                        json!({"choices":[{"message":{"tool_calls":[call]}}],"usage":{"total_tokens":3}}).to_string()
                    }
                } else {
                    assert_eq!(body["tools"][0]["name"], "read");
                    let response = json!({"output":[{"type":"function_call","call_id":"c1","name":"write","arguments":args}],"usage":{"total_tokens":3}});
                    if stream {
                        format!(
                            "event: response.completed\ndata: {}\n\n",
                            json!({"response":response})
                        )
                    } else {
                        response.to_string()
                    }
                };
                req.respond(Response::from_string(response)).unwrap();
                let (req, body) = receive();
                assert_eq!(std::fs::read(dir.path().join("file")).unwrap(), b"hello");
                let final_reply = if chat {
                    assert_eq!(body["messages"][3]["tool_call_id"], "c1");
                    json!({"choices":[{"message":{"content":"done"}}],"usage":{"total_tokens":4}})
                } else {
                    assert_eq!(body["input"][2]["call_id"], "c1");
                    assert_eq!(body["input"][2]["type"], "function_call_output");
                    json!({"output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}],"usage":{"total_tokens":4}})
                };
                req.respond(Response::from_string(final_reply.to_string()))
                    .unwrap();
                let reply = worker.join().unwrap().unwrap();
                assert_eq!(reply.text, "done");
                assert_eq!(reply.usage.total, Some(4));
            }
        }
    }

    #[test]
    fn high_usage_compacts_complete_tool_round_before_delivering_steers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note"), "hello").unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions","base_url":format!("http://{}/v1", server.server_addr()),
            "models":["test"],
            "settings":{"test":{"context_window":200000,"max_output_tokens":128000}}
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let steers = tools.steers.clone();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let incoming = [crate::llm::Message::User {
                text: "start".into(),
                images: vec![],
            }];
            let reply = client
                .turn(
                    &incoming,
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });
        let receive = || {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
        };

        // The provider reports a full window even though the history fits.
        receive()
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"tool_calls":[{
                        "id":"c1","type":"function",
                        "function":{"name":"read","arguments":r#"{"path":"note"}"#}
                    }]}}],
                    "usage":{"prompt_tokens":199000,"completion_tokens":1000,"total_tokens":200000}
                })
                .to_string(),
            ))
            .unwrap();

        // Queue a steer while the private handoff is being generated.
        let mut req2 = receive();
        let snapshot: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert!(snapshot.to_string().contains("hello"));
        assert!(
            snapshot
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        steers
            .lock()
            .unwrap()
            .pending
            .push(super::super::tools::Steer {
                id: 7,
                prompt: crate::chat::Prompt {
                    text: "follow up".into(),
                    ..Default::default()
                },
            });
        req2.respond(Response::from_string(
            json!({
                "choices":[{"message":{"content":"intermediate"}}],
                "usage":{"prompt_tokens":169000,"completion_tokens":1000,"total_tokens":170000}
            })
            .to_string(),
        ))
        .unwrap();

        let mut request = receive();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        assert!(
            !body.contains("hello")
                && body.contains("intermediate")
                && body.contains("follow up")
                && body.contains("Another language model")
        );
        request
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"final"}}],
                    "usage":{"prompt_tokens":169000,"completion_tokens":1000,"total_tokens":170000}
                })
                .to_string(),
            ))
            .unwrap();

        let (reply, events) = worker.join().unwrap();
        assert_eq!(reply.text, "final");
        assert!(events.iter().any(|event| matches!(
            event, Progress::Steered { ids, .. } if ids == &[7]
        )));
    }

    #[test]
    fn team_progress_targets_and_list_models_batch_exemption() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for i in 0..34 {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": format!("m-{i}"),
                "name": "list_models",
                "arguments": "{}"
            }));
        }
        calls.finished_item(&json!({
            "type": "function_call",
            "call_id": "s-1",
            "name": "send_message",
            "arguments": r#"{"to":"supervisor/worker","message":"hi"}"#
        }));
        let mut body = json!({"input": []});
        let mut started = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", false, |event| {
                if let Progress::Started { name, target, .. } = event {
                    started.push((name, target));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(started.len(), 35);
        assert_eq!(started[0], ("list_models".into(), "models".into()));
        assert_eq!(
            started[34],
            ("send_message".into(), "supervisor/worker".into())
        );
    }

    #[test]
    fn wait_agent_progress_reports_mail_empty_and_errors() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "responses",
            "base_url": format!("http://{}/v1", server.server_addr()),
            "models": ["test"]
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();

        let run_wait = |tools: &Tools, arguments: &str| -> (Vec<Progress>, String) {
            let mut calls = Calls::default();
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": "w-1",
                "name": "wait_agent",
                "arguments": arguments
            }));
            let mut body = json!({"input": []});
            let mut events = Vec::new();
            calls
                .run(Api::Responses, tools, &mut body, "", false, |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap();
            let output = body["input"][1]["output"].as_str().unwrap().to_owned();
            (events, output)
        };

        // Without a member, wait_agent reports Failed / Unknown tool.
        let bare_tools = Tools::new(dir.path()).unwrap();
        let (events, output) = run_wait(&bare_tools, "{}");
        assert_eq!(output, "Unknown tool");
        assert_eq!(
            events,
            vec![
                Progress::Started {
                    edit_ops: None,
                    name: "wait_agent".into(),
                    target: "team".into(),
                },
                Progress::Finished {
                    error: Some("Failed".into()),
                    name: None,
                    target: None,
                },
            ]
        );

        let team = crate::team::Team::new(client, dir.path().into());
        let mut tools = Tools::new(dir.path()).unwrap();
        tools.member = Some(team.root());

        // Invalid JSON emits Failed with the standard error message.
        let (events, output) = run_wait(&tools, "{");
        assert_eq!(output, "Invalid JSON arguments");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: Some("Failed".into()),
                name: None,
                target: None,
            }
        );

        // Non-object JSON matches list_agents (accepted as valid JSON by Tools::execute).
        let list_out = tools.execute("l-1", "list_agents", "[]", 0).output;
        let wait = tools.execute("w-2", "wait_agent", "[]", 0);
        let (wait_out, wait_outcome) = (wait.output, wait.mail);
        assert!(!list_out.is_error());
        assert!(!wait_out.is_error());
        assert_eq!(wait_out.content(), crate::team::NO_MAIL_UPDATES);
        assert_eq!(wait_outcome, Some(MailOutcome::Empty));

        // Empty wait_agent transitions target to "team · no updates".
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, crate::team::NO_MAIL_UPDATES);
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: None,
                target: Some("team · no updates".into()),
            }
        );

        // Pending mail from a child rewrites name to "receive_mail" with summary only.
        team.root()
            .call("spawn_agent", &json!({"name": "rani", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");
        team.send(Some(1), 0, "SECRET_MAIL_BODY").unwrap();
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, "From supervisor/rani · SECRET_MAIL_BODY");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("receive_mail"),
                target: Some("supervisor/rani".into()),
            }
        );

        // Clean completion from a child rewrites name to "complete_agent".
        team.root()
            .call("spawn_agent", &json!({"name": "bima", "task": "finish"}))
            .unwrap();
        let bima_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("bima request");
        bima_req
            .respond(Response::from_string(
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "SECRET_DONE"}]}]})
                    .to_string(),
            ))
            .unwrap();
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, "From supervisor/bima · Result · SECRET_DONE");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("complete_agent"),
                target: Some("supervisor/bima".into()),
            }
        );

        // Mixed message + completion stays "receive_mail" with "(completed)" on the finisher.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[2].status != crate::team::Status::Idle {
            assert!(std::time::Instant::now() < deadline, "bima did not idle");
            std::thread::sleep(Duration::from_millis(5));
        }
        team.send(Some(0), 2, "finish again").unwrap();
        let bima_req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("bima second request");
        team.send(Some(1), 0, "still running").unwrap();
        bima_req2
            .respond(Response::from_string(
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "done 2"}]}]})
                    .to_string(),
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[2].status != crate::team::Status::Idle {
            assert!(std::time::Instant::now() < deadline, "bima did not idle");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (events, _) = run_wait(&tools, "{}");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("receive_mail"),
                target: Some("supervisor/rani, supervisor/bima (completed)".into()),
            }
        );

        // Closing the team while wait_agent is blocked produces Failed with no MailOutcome.
        let team_close = team.clone();
        let root_path = dir.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let mut wait_tools = Tools::new(&root_path).unwrap();
            wait_tools.member = Some(team_close.root());
            let mut calls = Calls::default();
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": "w-3",
                "name": "wait_agent",
                "arguments": "{}"
            }));
            let mut body = json!({"input": []});
            let mut events = Vec::new();
            calls
                .run(Api::Responses, &wait_tools, &mut body, "", false, |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap();
            let output = body["input"][1]["output"].as_str().unwrap().to_owned();
            (events, output)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[0].status != crate::team::Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "wait_agent stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
        team.close();
        let (events, output) = worker.join().unwrap();
        assert_eq!(output, "Agent stopped");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: Some("Failed".into()),
                name: None,
                target: None,
            }
        );
        let _ = child_req.respond(Response::from_string(
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}]})
                .to_string(),
        ));
    }

    #[test]
    fn stop_agent_batch_exemption_and_progress_target() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for i in 0..34 {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": format!("stop-{i}"),
                "name": "stop_agent",
                "arguments": r#"{"to":"supervisor/worker"}"#
            }));
        }
        let mut body = json!({"input": []});
        let mut started = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", false, |event| {
                if let Progress::Started { name, target, .. } = event {
                    started.push((name, target));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(started.len(), 34);
        assert_eq!(
            started[0],
            ("stop_agent".into(), "supervisor/worker".into())
        );
    }

    #[test]
    fn parallel_reads_mix_workspace_and_external_files() {
        let ws = tempfile::tempdir().unwrap();
        let sess = tempfile::tempdir().unwrap();
        let agents = sess.path().join("agents");
        std::fs::create_dir(&agents).unwrap();
        std::fs::write(ws.path().join("note.txt"), "workspace body\n").unwrap();
        let detail = agents.join("worker-1.json");
        std::fs::write(&detail, "{\"outcome\":\"stopped\"}\n").unwrap();
        let escape = agents.join("../agents.json");
        std::fs::write(sess.path().join("agents.json"), "[]").unwrap();

        let tools = Tools::new(ws.path()).unwrap();

        let mut calls = Calls::default();
        for (id, path) in [
            ("r-1", "note.txt".to_owned()),
            ("r-2", detail.to_string_lossy().into_owned()),
            ("r-3", escape.to_string_lossy().into_owned()),
        ] {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": id,
                "name": "read",
                "arguments": json!({"path": path}).to_string()
            }));
        }
        let mut body = json!({"input": []});
        let mut errors = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", true, |event| {
                if let Progress::Finished { error, .. } = event {
                    errors.push(error);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(errors, [None, None, None]);
        let external = body["input"][5]["output"].as_str().unwrap();
        assert!(external.contains("[]") && !external.contains("Revision: "));
        let ws_out = body["input"][3]["output"].as_str().unwrap();
        let detail_out = body["input"][4]["output"].as_str().unwrap();
        assert!(ws_out.contains("workspace body"));
        assert!(ws_out.starts_with("Revision: "), "{ws_out}");
        assert!(detail_out.contains("\"stopped\""), "{detail_out}");
        assert!(!detail_out.contains("Revision: "), "{detail_out}");
    }

    #[test]
    fn extract_partial_json_string_handles_escapes_nesting_and_limits() {
        assert_eq!(
            extract_partial_json_string(r#"{"path": "src/main.rs"}"#, "path").as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            extract_partial_json_string(r#"  { "path" : "src/ma"#, "path").as_deref(),
            Some("src/ma")
        );
        assert_eq!(
            extract_partial_json_string(
                r#"{"command": "echo \"hi\" \\ / \b\f\t \u00e9 \uD83D\uDE00"}"#,
                "command"
            )
            .as_deref(),
            Some("echo \"hi\" \\ / \u{0008}\u{000c}\t é 😀")
        );
        // Incomplete trailing escapes and incomplete/lone surrogates are dropped cleanly.
        assert_eq!(
            extract_partial_json_string(r#"{"path": "abc\"#, "path").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_partial_json_string(r#"{"path": "abc\u00"#, "path").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_partial_json_string(r#"{"path": "abc\uD83D"#, "path").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_partial_json_string(r#"{"path": "abc\uD83D\uDE"#, "path").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_partial_json_string(r#"{"path": "abc\uD83D"}"#, "path").as_deref(),
            Some("abc")
        );
        // Content before path stays None until path arrives; braces inside skipped strings ignored.
        assert_eq!(
            extract_partial_json_string(r#"{"content": "fn f() { \"path\": \"fake\" }"#, "path"),
            None
        );
        assert_eq!(
            extract_partial_json_string(
                r#"{"content": "fn f() { \"path\": \"fake\" }", "path": "real.rs"}"#,
                "path"
            )
            .as_deref(),
            Some("real.rs")
        );
        // Nested "path" inside objects/arrays is skipped.
        assert_eq!(
            extract_partial_json_string(
                r#"{"edits": [{"path": "nested.rs"}], "meta": {"path": "deep.rs"}, "path": "top.rs"}"#,
                "path"
            )
            .as_deref(),
            Some("top.rs")
        );
        // Multibyte key sharing a prefix with `key` does not match.
        assert_eq!(
            extract_partial_json_string(r#"{"path😀": "wrong", "path": "right"}"#, "path")
                .as_deref(),
            Some("right")
        );
        // Missing, empty, non-string, or leading-newline values return None.
        assert_eq!(extract_partial_json_string(r#"{"path": ""}"#, "path"), None);
        assert_eq!(
            extract_partial_json_string(r#"{"path": 123}"#, "path"),
            None
        );
        assert_eq!(
            extract_partial_json_string(r#"{"path": null}"#, "path"),
            None
        );
        assert_eq!(
            extract_partial_json_string(r#"{"other": "x"}"#, "path"),
            None
        );
        assert_eq!(extract_partial_json_string(r#"["path"]"#, "path"), None);
        assert_eq!(
            extract_partial_json_string(r#"{"command": "\nsecond"}"#, "command"),
            None
        );
        // Stops at first newline and caps huge strings on a UTF-8 char boundary.
        assert_eq!(
            extract_partial_json_string(r#"{"command": "echo hi\necho bye"}"#, "command")
                .as_deref(),
            Some("echo hi")
        );
        assert_eq!(
            extract_partial_json_string(r#"{"command": "line1\rline2"}"#, "command").as_deref(),
            Some("line1")
        );
        let huge = format!("{{\"command\": \"{}\"}}", "界".repeat(2000));
        let extracted = extract_partial_json_string(&huge, "command").unwrap();
        assert!(extracted.len() <= MAX_PARTIAL_TARGET_BYTES);
        assert_eq!(extracted.len(), (MAX_PARTIAL_TARGET_BYTES / 3) * 3);
    }

    #[test]
    fn streaming_calls_tracks_chat_completions_and_responses_independently() {
        // ChatCompletions: empty slot filtered, split name -> name_ready flips on first arg byte,
        // multi-index sorted, literal targets preserved.
        let mut chat = Calls::default();
        assert!(chat.chat_delta(&json!({"tool_calls": [{}]})));
        assert!(chat.streaming_calls().is_empty());
        assert!(chat.chat_delta(&json!({
            "tool_calls": [{"index": 0, "id": "c0", "function": {"name": "wr", "arguments": ""}}]
        })));
        assert_eq!(
            chat.streaming_calls(),
            vec![StreamingCall {
                index: 0,
                name: "wr".into(),
                name_ready: false,
                target: String::new(),
                bytes: 0,
            }]
        );
        chat.chat_delta(&json!({
            "tool_calls": [
                {"index": 1, "id": "c1", "function": {"name": "wait_agent", "arguments": "{}"}},
                {"index": 0, "function": {"name": "ite", "arguments": "{\"path\":\"src/"}}
            ]
        }));
        assert_eq!(
            chat.streaming_calls(),
            vec![
                StreamingCall {
                    index: 0,
                    name: "write".into(),
                    name_ready: true,
                    target: "src/".into(),
                    bytes: 13,
                },
                StreamingCall {
                    index: 1,
                    name: "wait_agent".into(),
                    name_ready: true,
                    target: "team".into(),
                    bytes: 2,
                },
            ]
        );

        // Responses: output_item.added, delta by item_id fallback, done by output_index;
        // output and pending() remain untouched until output_item.done / collect.
        let mut resp = Calls::default();
        assert!(!resp.response_item_added(&json!({
            "output_index": 0,
            "item": {"type": "message", "id": "msg_1"}
        })));
        assert!(resp.response_item_added(&json!({
            "output_index": 1,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "list_models", "arguments": ""}
        })));
        assert!(resp.response_item_added(&json!({
            "output_index": 2,
            "item": {"type": "function_call", "id": "fc_2", "call_id": "call_2", "name": "edit", "arguments": ""}
        })));
        assert!(resp.response_arguments_delta(&json!({
            "item_id": "fc_2",
            "delta": "{\"path\":\"src/lib.rs\""
        })));
        assert_eq!(
            resp.streaming_calls(),
            vec![
                StreamingCall {
                    index: 1,
                    name: "list_models".into(),
                    name_ready: true,
                    target: "models".into(),
                    bytes: 0,
                },
                StreamingCall {
                    index: 2,
                    name: "edit".into(),
                    name_ready: true,
                    target: "src/lib.rs".into(),
                    bytes: 20,
                },
            ]
        );
        assert!(resp.response_arguments_done(&json!({
            "output_index": 2,
            "arguments": "{\"path\":\"src/lib.rs\",\"edits\":[]}"
        })));
        assert_eq!(resp.streaming_calls()[1].bytes, 32);
        assert!(!resp.pending());
        assert!(resp.output.is_empty());
        resp.finished_item(&json!({
            "type": "function_call",
            "call_id": "call_2",
            "name": "edit",
            "arguments": "{\"path\":\"src/lib.rs\",\"edits\":[]}"
        }));
        assert!(resp.pending());
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;
    use crate::mcp::manager::{Catalog, Outcome, ToolDescriptor};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    const ALIAS: &str = "mcp__docs__0123456789abcdef01234567";

    fn descriptor(alias: &str, server: &str, tool: &str, description: &str) -> ToolDescriptor {
        ToolDescriptor {
            alias: alias.to_owned(),
            server: server.to_owned(),
            tool: tool.to_owned(),
            description: description.to_owned(),
            schema: json!({
                "type":"object",
                "properties":{"q":{"type":"string"}},
                "additionalProperties":false
            }),
        }
    }

    fn attach(
        tools: &mut Tools,
        generation: u64,
        outcome: Outcome,
    ) -> Arc<Mutex<Vec<crate::mcp::manager::SeenInvoke>>> {
        let invoked = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let catalog = Catalog {
            generation,
            tools: vec![descriptor(
                ALIAS,
                "docs",
                "search",
                "MCP server `docs`, tool `search`.",
            )],
        };
        tools.mcp = Some(crate::mcp::manager::stub(
            Some(catalog),
            outcome,
            invoked.clone(),
            shutdown,
        ));
        tools.freeze_mcp();
        invoked
    }

    #[test]
    fn reserved_aliases_never_use_an_argument_as_their_target() {
        assert!(matches!(target_spec(ALIAS), TargetSpec::Name));
        assert!(matches!(target_spec("read"), TargetSpec::Field("path")));
        assert!(matches!(target_spec("mcp__anything"), TargetSpec::Name));
    }

    #[test]
    fn a_streaming_preview_shows_the_reserved_alias() {
        let mut calls = Calls::default();
        assert!(calls.chat_delta(&json!({"tool_calls":[{
            "id":"c1",
            "type":"function",
            "function":{"name":ALIAS,"arguments":r#"{"q":"rust"}"#}
        }]})));
        let preview = calls.streaming_calls();
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].name, ALIAS);
        assert_eq!(preview[0].target, ALIAS);
        assert!(!preview[0].target.contains("rust"));
    }

    #[test]
    fn the_workspace_batch_limit_counts_mcp_calls() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        let items: Vec<Value> = (1..=33)
            .map(|i| {
                json!({
                    "id":format!("c{i}"),
                    "type":"function",
                    "function":{"name":ALIAS,"arguments":"{}"}
                })
            })
            .collect();
        assert!(calls.chat_delta(&json!({"tool_calls": items})));
        let mut body = json!({"messages":[]});
        let error = match calls.run(Api::ChatCompletions, &tools, &mut body, "", false, |_| {
            Ok(())
        }) {
            Ok(_) => panic!("expected the workspace batch limit"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("Too many workspace tool calls"),
            "{error}"
        );
    }

    #[test]
    fn an_mcp_call_is_a_barrier_with_one_output_per_call_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "first\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "second\n").unwrap();
        let mut tools = Tools::new(dir.path()).unwrap();
        let invoked = attach(
            &mut tools,
            4,
            Outcome::Completed {
                text: "remote".into(),
                is_error: false,
            },
        );
        let call = |id: &str, name: &str, args: Value| {
            json!({
                "id":id,
                "type":"function",
                "function":{"name":name,"arguments":args.to_string()}
            })
        };
        let mut calls = Calls::default();
        assert!(calls.chat_delta(&json!({"tool_calls":[
            call("r1", "read", json!({"path":"a.txt"})),
            call("r2", "read", json!({"path":"b.txt"})),
            call("m1", ALIAS, json!({"q":"x"})),
            call("r3", "read", json!({"path":"a.txt"})),
        ]})));
        let mut body = json!({"messages":[]});
        let (observations, steers) = calls
            .run(
                Api::ChatCompletions,
                &tools,
                &mut body,
                "",
                true,
                |_| Ok(()),
            )
            .unwrap();
        assert!(steers.is_empty());
        assert_eq!(observations.len(), 4);
        assert_eq!(
            tools.revision().load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0]["role"], "assistant");
        let outputs: Vec<(&str, &str)> = messages[1..]
            .iter()
            .map(|message| {
                assert_eq!(message["role"], "tool");
                (
                    message["tool_call_id"].as_str().unwrap(),
                    message["content"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            outputs.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["r1", "r2", "m1", "r3"]
        );
        assert!(outputs[0].1.contains("first"), "{}", outputs[0].1);
        assert!(outputs[1].1.contains("second"), "{}", outputs[1].1);
        assert_eq!(outputs[2].1, "remote");
        assert!(outputs[3].1.contains("first"), "{}", outputs[3].1);
        assert_eq!(invoked.lock().unwrap().len(), 1);
    }

    #[test]
    fn definitions_advertise_the_frozen_catalog_for_both_protocols() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = Tools::new(dir.path()).unwrap();
        attach(
            &mut tools,
            2,
            Outcome::Denied {
                message: "x".into(),
            },
        );
        for api in [Api::ChatCompletions, Api::Responses] {
            let definitions = definitions(api, &tools, None);
            let list = definitions.as_array().unwrap();
            let last = list.last().unwrap();
            let function = match api {
                Api::ChatCompletions => &last["function"],
                Api::Responses => last,
            };
            assert_eq!(function["name"], ALIAS);
            assert_eq!(function["description"], "MCP server `docs`, tool `search`.");
            assert_eq!(function["parameters"]["type"], "object");
            if api == Api::Responses {
                assert_eq!(function["type"], "function");
                assert_eq!(function["strict"], false);
            } else {
                assert_eq!(last["type"], "function");
            }
            // Names stay unique across every advertised tool.
            let names: std::collections::BTreeSet<&str> = list
                .iter()
                .map(|item| {
                    item["name"]
                        .as_str()
                        .or(item["function"]["name"].as_str())
                        .unwrap()
                })
                .collect();
            assert_eq!(names.len(), list.len());
        }
        // With system messages disabled the shared prompt rides on every
        // description, including MCP ones.
        let fallback = definitions(Api::ChatCompletions, &tools, Some("shared prompt"));
        let last = fallback.as_array().unwrap().last().unwrap();
        assert!(
            last["function"]["description"]
                .as_str()
                .unwrap()
                .ends_with("shared prompt")
        );
        // Ending the turn removes the descriptors again.
        tools.clear_mcp();
        let after = definitions(Api::ChatCompletions, &tools, None);
        assert!(
            !after
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["function"]["name"] == ALIAS)
        );
    }

    #[test]
    fn an_interrupted_batch_still_answers_every_mcp_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = Tools::new(dir.path()).unwrap();
        let invoked = attach(
            &mut tools,
            4,
            Outcome::Completed {
                text: "never".into(),
                is_error: false,
            },
        );
        tools
            .cancel
            .store(true, std::sync::atomic::Ordering::Release);
        let mut calls = Calls::default();
        assert!(calls.chat_delta(&json!({"tool_calls":[
            {"id":"m1","type":"function","function":{"name":ALIAS,"arguments":"{}"}},
            {"id":"m2","type":"function","function":{"name":ALIAS,"arguments":"{}"}},
        ]})));
        let mut body = json!({"messages":[]});
        let (observations, _) = calls
            .run(Api::ChatCompletions, &tools, &mut body, "", false, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(observations.len(), 2);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "assistant plus one output per call id");
        assert_eq!(messages[1]["tool_call_id"], "m1");
        assert_eq!(messages[2]["tool_call_id"], "m2");
        assert_eq!(messages[1]["content"], "Not executed: interrupted by user");
        assert_eq!(messages[2]["content"], "Not executed: interrupted by user");
        assert!(invoked.lock().unwrap().is_empty(), "zero sends");
        assert_eq!(
            tools.revision().load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}
