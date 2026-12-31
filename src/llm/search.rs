//! Search immutable file snapshots and register only the returned groups for edits.
use super::{Snapshot, Tools, Workspace, snapshot};
use anyhow::{Context, Result, ensure};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use regex::{Regex, RegexBuilder};
use rust_agent_tool::{EditConfig, ToolError, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::VecDeque, fmt::Write, path::Path};

const MAX_ENTRIES: usize = 100_000;
const MAX_SCAN: u64 = 256 << 20;
const MAX_RETAINED: usize = 32 << 20;
const MAX_OUTPUT: usize = 16 << 10;
const MAX_LINE: usize = 320;
const MAX_QUERY: usize = 1024;
const MAX_MATCHES: usize = 100;
const DEFAULT_LIMIT: usize = 30;
const MAX_CONTEXT: usize = 5;

pub(super) fn spec() -> Result<ToolSpec, ToolError> {
    ToolSpec::new(
        "search",
        "Search UTF-8 lines (case-sensitive literal by default). Directory walks skip hidden/ignored files and links. Each path has an edit rev; N:match, N-context (1-based). Read if clipped or more code needed.",
        json!({
            "type":"object", "additionalProperties":false, "required":["query"],
            "properties":{
                "query":{"type":"string","minLength":1,"maxLength":MAX_QUERY},
                "path":{"type":"string","description":"File or directory","default":"."},
                "regex":{"type":"boolean","description":"Rust regex instead of literal"},
                "glob":{"type":"string","description":"Include pattern, e.g. *.rs"},
                "context":{"type":"integer","minimum":0,"maximum":MAX_CONTEXT,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_MATCHES,"default":DEFAULT_LIMIT,"description":"Matching lines"}
            }
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    query: String,
    path: Option<String>,
    #[serde(default)]
    regex: bool,
    glob: Option<String>,
    #[serde(default)]
    context: usize,
    limit: Option<usize>,
}

struct Group {
    path: String,
    body: Snapshot,
    rows: String,
    rev: String,
}

// Re-observing a cached revision doesn't refresh its position in the SDK FIFO.
// A later group can evict it. Verify a stable pass over the same bytes; cap
// retries even for an adversarial FIFO ordering. Never reopen the path.
fn register(tools: &Tools, groups: &mut [Group]) -> Result<()> {
    for _ in 0..4 {
        let mut changed = false;
        for group in &mut *groups {
            ensure!(!tools.cancelled(), "Stopped by user");
            let rev = group
                .body
                .clone()
                .register(&group.path, &tools.session)
                .context("Cannot register search snapshot; narrow the search")?;
            if group.rev != rev {
                group.rev = rev;
                changed = true;
            }
        }
        if !changed || groups.len() == 1 {
            return Ok(());
        }
    }
    anyhow::bail!("Search revisions expired; narrow the search")
}

fn row(rows: &mut String, number: usize, line: &str, hit: Option<usize>) {
    let marker = if hit.is_some() { ':' } else { '-' };
    let offset = hit.unwrap_or(0).saturating_sub(MAX_LINE / 4);
    let start = line.floor_char_boundary(offset.min(line.len().saturating_sub(MAX_LINE)));
    let end = line.floor_char_boundary((start + MAX_LINE).min(line.len()));
    let left = if start > 0 { "…" } else { "" };
    let right = if end < line.len() { "…" } else { "" };
    writeln!(rows, "{number}{marker}{left}{}{right}", &line[start..end]).unwrap();
}

// Keep only the unprinted leading context. Trailing context is emitted as
// we go, so a second match in that window is never duplicated or mislabeled.
fn matching_rows(
    text: &str,
    pattern: &Regex,
    context: usize,
    remaining: &mut usize,
    budget: usize,
) -> (String, bool) {
    let mut rows = String::new();
    let mut before = VecDeque::with_capacity(context);
    let mut through = 0;
    for (i, line) in text.lines().enumerate() {
        let number = i + 1;
        let prev = rows.len();
        if let Some(hit) = pattern.find(line) {
            if *remaining == 0 {
                return (rows, true);
            }
            for (n, s) in before.drain(..) {
                row(&mut rows, n, s, None);
            }
            row(&mut rows, number, line, Some(hit.start()));
            *remaining -= 1;
            through = number + context;
        } else if number <= through {
            row(&mut rows, number, line, None);
        } else if context > 0 {
            if before.len() == context {
                before.pop_front();
            }
            before.push_back((number, line));
        }
        if rows.len() > budget {
            rows.truncate(prev);
            return (rows, true);
        }
        if *remaining == 0 && number >= through {
            return (rows, true);
        }
    }
    (rows, false)
}

fn display_path<'a>(root: &Path, file: &'a Path) -> Option<&'a str> {
    let relative = file.strip_prefix(root).unwrap_or(file);
    let path = if relative.starts_with("~") {
        file
    } else {
        relative
    }
    .to_str()?;
    (path.trim() == path && !path.chars().any(char::is_control)).then_some(path)
}

pub(super) fn run(tools: &Tools, input: Value) -> Result<String> {
    let args: Input = serde_json::from_value(input)?;
    let mut remaining = args.limit.unwrap_or(DEFAULT_LIMIT);
    ensure!(
        (1..=MAX_MATCHES).contains(&remaining),
        "limit must be 1..{MAX_MATCHES}"
    );
    ensure!(
        args.context <= MAX_CONTEXT,
        "context must be 0..{MAX_CONTEXT}"
    );
    ensure!(
        !args.query.is_empty()
            && args.query.chars().count() <= MAX_QUERY
            && !args.query.contains(['\r', '\n', '\0']),
        "Expected a single-line query of 1..{MAX_QUERY} characters"
    );
    let source = if args.regex {
        args.query
    } else {
        regex::escape(&args.query)
    };
    let pattern = RegexBuilder::new(&source).size_limit(2 << 20).build()?;
    let raw = args.path.as_deref().unwrap_or(".");
    ensure!(
        !raw.is_empty() && raw.trim() == raw,
        "Expected a file or directory path"
    );
    let root = Workspace(tools.root.clone())
        .resolve(raw)
        .context("Invalid search path or link")?;
    let single = root.metadata()?.is_file();
    let mut builder = OverrideBuilder::new(if single {
        root.parent().unwrap()
    } else {
        &root
    });
    if let Some(glob) = args.glob {
        ensure!(
            !glob.trim().is_empty() && glob.len() <= MAX_QUERY && !glob.starts_with(['!', '#']),
            "Expected a single include glob"
        );
        builder.add(&glob)?;
    }
    let filter = builder.build()?;
    let walk = WalkBuilder::new(&root)
        .require_git(false)
        .sort_by_file_name(Ord::cmp)
        .build();
    let mut groups = Vec::new();
    let mut scanned = 0;
    let mut retained = 0;
    let mut budget = MAX_OUTPUT - 128; // Reserve the footer.
    let mut skipped = 0;
    let mut limited = false;
    let max_file = EditConfig::default().max_file_bytes as u64;
    for (i, entry) in walk.enumerate() {
        ensure!(!tools.cancelled(), "Stopped by user");
        if i >= MAX_ENTRIES {
            limited = true;
            break;
        }
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let file = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file())
            || filter.matched(file, false).is_ignore()
        {
            continue;
        }
        let Some(path) = display_path(&tools.root, file) else {
            skipped += 1;
            continue;
        };
        if !entry.metadata().is_ok_and(|m| m.len() <= max_file) {
            skipped += 1;
            continue;
        }
        let Ok(body) = snapshot(file, true) else {
            skipped += 1;
            continue;
        };
        scanned += body.1.len() as u64;
        if scanned > MAX_SCAN {
            limited = true;
            break;
        }
        let Ok(text) = std::str::from_utf8(&body.1) else {
            continue;
        };
        if text.contains('\0') || (!args.regex && !pattern.is_match(text)) {
            continue;
        }
        if text
            .match_indices('\r')
            .any(|(i, _)| text.as_bytes().get(i + 1) != Some(&b'\n'))
        {
            skipped += 1;
            continue;
        }
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let header = path.len() + 40; // Separator, label, and SDK revision.
        let (rows, full) = matching_rows(
            text,
            &pattern,
            args.context,
            &mut remaining,
            budget.saturating_sub(header),
        );
        if !rows.is_empty() {
            retained += body.1.len();
            if retained > MAX_RETAINED {
                limited = true;
                break;
            }
            budget -= header + rows.len();
            groups.push(Group {
                path: path.to_owned(),
                body,
                rows,
                rev: String::new(),
            });
        }
        if full {
            limited = true;
            break;
        }
    }
    register(tools, &mut groups)?;
    let mut out = String::new();
    for g in groups {
        writeln!(out, "{} rev:{}", g.path, g.rev)?;
        out.push_str(&g.rows);
    }
    if out.is_empty() && !limited {
        out.push_str("No matches.\n");
    }
    if limited {
        out.push_str("[Limit reached; narrow search.]\n");
    }
    if skipped > 0 {
        writeln!(
            out,
            "[Skipped {skipped} unreadable, unsupported or oversized entries.]"
        )?;
    }
    Ok(out.trim_end_matches('\n').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::symlink;
    use std::{fs, sync::atomic::Ordering};

    fn search(tools: &Tools, args: Value) -> String {
        let result = tools.call("s", "search", &args.to_string());
        assert!(!result.is_error(), "{}", result.content());
        result.content().to_owned()
    }

    fn rev<'a>(result: &'a str, name: &str) -> &'a str {
        result
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name} rev:")))
            .unwrap_or_else(|| panic!("no revision for {name}: {result}"))
    }

    #[test]
    fn grouped_context_edits_use_the_exact_search_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let a = dir.path().join("a.rs");
        let b = dir.path().join("b.rs");
        fs::write(&a, "\u{feff}start\r\n  a.b\r\nα\r\na.b a.b\r\nend\r\naxb").unwrap();
        fs::write(&b, "a.b").unwrap();
        let result = search(&tools, json!({"query":"a.b","context":1}));
        let ra = rev(&result, "a.rs");
        let rb = rev(&result, "b.rs");
        assert_ne!(ra, rb);
        assert_eq!(
            result,
            format!("a.rs rev:{ra}\n1-start\n2:  a.b\n3-α\n4:a.b a.b\n5-end\nb.rs rev:{rb}\n1:a.b")
        );
        let edit = tools.call("e", "edit", &json!({"path":"a.rs", "rev":ra, "edits":[{"op":"replace","range":[2,2],"text":"new"}]}).to_string());
        assert!(!edit.is_error(), "{}", edit.content());
        assert_eq!(
            fs::read_to_string(a).unwrap(),
            "\u{feff}start\r\nnew\r\nα\r\na.b a.b\r\nend\r\naxb"
        );
        fs::write(&b, "changed externally").unwrap();
        let stale = tools.call("e", "edit", &json!({"path":"b.rs", "rev":rb, "edits":[{"op":"replace","range":[1,1],"text":"lost"}]}).to_string());
        assert!(stale.is_error(), "{}", stale.content());
        let diagnostic: Value = serde_json::from_str(stale.content()).unwrap();
        assert_eq!(diagnostic["next"], "read_file");
        assert_eq!(fs::read_to_string(b).unwrap(), "changed externally");
    }

    #[test]
    fn traversal_respects_ignores_globs_links_and_binary_data() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        for name in ["yes.rs", "no.txt", ".hidden.rs", "ignored.rs"] {
            fs::write(src.join(name), "A5\nA57").unwrap();
        }
        fs::write(src.join("bad.rs"), b"A5\n\xff").unwrap();
        fs::write(src.join("binary.rs"), b"A5\n\0").unwrap();
        symlink("yes.rs", src.join("link.rs")).unwrap();
        let result = search(
            &tools,
            json!({"path":"src", "query":"^A[0-9]$", "regex":true, "glob":"*.rs"}),
        );
        let r = rev(&result, "src/yes.rs");
        assert_eq!(result, format!("src/yes.rs rev:{r}\n1:A5"));
        let read = tools.call("r", "read", r#"{"path":"src/yes.rs"}"#);
        assert!(read.content().starts_with(&format!("Revision: {r}\n")));
        assert_eq!(search(&tools, json!({"query":"a5"})), "No matches.");
        assert!(search(&tools, json!({"path":"src/.hidden.rs", "query":"A5"})).contains("2:A57"));
    }

    #[test]
    fn unsupported_rows_do_not_consume_the_match_limit() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        fs::write(dir.path().join("bad"), "hit\rnot a newline").unwrap();
        fs::write(dir.path().join("good"), "hit").unwrap();
        let result = search(&tools, json!({"query":"hit", "limit":1}));
        assert!(result.starts_with("good rev:"), "{result}");
        assert!(result.contains("Skipped 1"));
    }
    #[test]
    fn bounded_unicode_clips_preserve_the_hit_and_report_limits() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let line = format!("{}match{}\n", "界".repeat(300), "🙂".repeat(300));
        fs::write(dir.path().join("long"), line.repeat(101)).unwrap();
        let result = search(&tools, json!({"query":"match","limit":100}));
        assert!(result.len() <= MAX_OUTPUT);
        assert!(result.contains("1:…") && result.contains("…\n2:…"));
        assert!(result.contains("Limit reached"));
        assert_eq!(result.matches("match").count(), result.lines().count() - 2);
        let result = search(&tools, json!({"query":"match","limit":2}));
        assert_eq!(result.matches("match").count(), 2);
        assert!(result.contains("Limit reached"));
    }

    #[test]
    fn invalid_arguments_and_cancellation_fail_without_searching() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        symlink(".", dir.path().join("link")).unwrap();
        for args in [
            json!({}),
            json!({"query":""}),
            json!({"query":"a\nb"}),
            json!({"query":"[","regex":true}),
            json!({"query":"x","glob":""}),
            json!({"query":"x","limit":0}),
            json!({"query":"x","limit":101}),
            json!({"query":"x","context":6}),
            json!({"query":"x","path":"link"}),
            json!({"query":"x","path":"missing"}),
            json!({"query":"x","unknown":1}),
        ] {
            assert!(
                tools.call("s", "search", &args.to_string()).is_error(),
                "{args}"
            );
        }
        tools.cancel.store(true, Ordering::Release);
        assert!(tools.call("s", "search", r#"{"query":"x"}"#).is_error());
    }

    #[test]
    fn cached_fifo_head_survives_broad_search() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        for i in 0..EditConfig::default().max_snapshots {
            let name = format!("{i:03}");
            fs::write(dir.path().join(&name), if i == 0 { "hit" } else { "miss" }).unwrap();
            let read = tools.call("r", "read", &json!({"path":name}).to_string());
            assert!(!read.is_error());
        }
        fs::write(dir.path().join("z"), "hit").unwrap();
        let result = search(&tools, json!({"query":"hit"}));
        let edit = tools.call("e", "edit", &json!({"path":"000", "rev":rev(&result, "000"), "edits":[{"op":"replace","range":[1,1],"text":"new"}]}).to_string());
        assert!(!edit.is_error(), "{}", edit.content());
    }
}
