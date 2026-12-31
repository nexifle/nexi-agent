# Nexi Agent

Nexi Agent is a Rust coding CLI for ANSI-compatible Unix terminals. It renders the interface directly using ANSI escape sequences. To start, install Rust 1.99.1 or later and Cargo and run the following command.

```sh
cargo run
```

Without a configuration file, Nexi runs locally and saves messages without sending them to a model. Press Enter to send, Ctrl+D to quit, or Ctrl+C to clear the draft. Ctrl+C exits when the draft is empty.

## Command-line quick reference

Run `nexi --help` for an overview, `nexi COMMAND --help` for command details, or `nexi -v` for the installed version.

- `nexi "Explain the project layout"` opens chat and submits the prompt. Use `--` before literal text that resembles a command or flag. Add `--image FILE` before the prompt for each attachment.
- `nexi models` lists enabled models. Start a chat with `nexi --model provider/model --effort high` to override the model and thinking effort for this run. A unique model ID also works.
- `nexi ask "Summarize the changes"` prints a Markdown reply without opening chat. Omit the prompt to read standard input. Choose `--json` for one result, `--stream-events` for newline-delimited JSON, or `--quiet` to suppress standard output. Tools can still run commands and change files.
- `nexi config list` shows global preferences. Read one with `nexi config get scroll_lines`, change it with `nexi config set scroll_lines 5`, or restore the default with `nexi config unset scroll_lines`.
- `nexi sessions` lists saved conversations. Use `nexi session inspect`, `fork`, `recover`, or `resume` with a target. See `nexi session --help` for details.

### Noninteractive runs

`nexi ask` saves the conversation by default. Use `--resume last` or `--resume TARGET` to continue one. For a disposable session, use `--no-save` instead. These options are mutually exclusive, and disposable storage does not undo workspace edits. `--system TEXT` replaces the base system prompt. `--timeout SECONDS` caps each shell command, including background commands, not the entire run. MCP servers are disabled because there is no interactive approval step.

The `--json` result includes `output` (all assistant text), `final_output` (the final reply), `partial` (whether an error left an unfinished reply), and `usage` (token counts and estimation flags). It may also include `session_id`, `subagents`, and `error`. With `--stream-events`, the last line contains the same result with `type` set to `result`.

## Workspace

The chat header groups the project, Git branch, and session title in a breadcrumb. Turn status and elapsed time appear in the Workspace title row while the sidebar is open. At 120 columns or wider, the workspace sidebar opens beside the chat. In a narrower terminal it opens across the full width on demand.

The terminal tab shows the session title and project, with a spinner while Nexi is working. The title can include text from your first prompt. Use `/name` to give the session a different title.

Open `/config notifications` to choose when Nexi signals a completed reply or a failed request. Notifications contain only the status. Desktop alerts depend on terminal support and system permissions. Nexi uses the terminal bell in tmux and on unrecognized terminals. In tmux, enable `set -g focus-events on` for focus detection. To forward the pane title to the outer terminal, use `set -g set-titles on` and `set -g set-titles-string '#T'`.

Press **Ctrl+X** to open or focus the workspace. Press it again while focused to hide the workspace. Use **Tab** or **←/→** to switch tabs, **↑/↓** or **Page Up/Down** to navigate, and **Esc** to return to chat. Click the turn status to close the workspace. Click the status in a wide terminal or the **[|]** icon in a narrow terminal to reopen it. You can also click tabs or rows to select them.

- **Activity** shows live and recent tool actions with their status glyphs and, when available, the local time of the latest status change.
- **Files** shows staged, unstaged, and untracked changes. Line counts load in the background while the tab is visible. Select a file to preview its diff. Press **Enter** or click its preview heading to open the full diff. Use **↑/↓** to scroll and **←/→** to pan. Press **Esc** to go back. Nexi limits displayed patches to 1 MiB of source data.
- **Agents** shows the supervisor and subagent statuses. Select a subagent and press **Enter** to open its details. **Ctrl+T** and **/agents** also open the agent panel.

## Markdown in chat

User messages and model replies support headings, bold, italics, strikethrough, block quotes, lists, checkboxes, tables, links, inline code, and code blocks. The composer shows Markdown source and sends the original text to the model. Links show the URL beside the title, and bare `http://` and `https://` URLs are underlined too. **Click** or **Ctrl+click** an underlined link or URL to open it with the desktop opener. Nexi also emits OSC 8 hyperlinks so terminals with their own link shortcut can open them. Inline code appears in bold on a caramel background. Code blocks preserve indentation and have a distinct background.

Sent prompts appear in tinted Markdown blocks when the terminal reports its background color. The copy icon copies the original prompt.

Nexi parses Markdown with `pulldown-cmark` with default features disabled. The renderer caches parsed messages and reflows tables on resize. Tables follow Markdown column alignment, wrap long cells, and switch to a vertical layout when the columns no longer fit.

## Images and session folders

Copy an image or screenshot and press **Ctrl+V** or **Alt+V** in the composer. Nexi saves clipboard images as PNG files and inserts clipboard text into the draft. Terminal paste shortcuts such as Ctrl+Shift+V typically forward only text. Nexi needs access to the desktop clipboard, including when running in tmux.

Attachments appear as `[#image 1]`, `[#image 2]`, and so on, numbered in paste order within each session. You can move across an attachment, delete it, undo, or redo. Press Enter to send images with or without text. The model receives images in draft order. Removing an attachment from the draft excludes it from the message and leaves the PNG in the session folder.

**Click** or **Ctrl+click** an underlined image label in the chat history, or **Ctrl+click** it in the draft, to open its PNG in a desktop app. Manually typed labels cannot open files. Nexi provides OSC 8 links and handles clicks when the terminal forwards SGR mouse events. Some terminals use their own link shortcuts. You can also open the file directly from the session folder.

Click the underlined path in a completed **Read** image row to open the image viewer. Press **Esc** to close it. If the terminal does not support inline images, Nexi opens the file in your desktop image viewer instead.

Nexi creates `~/.nexi-agent/sessions/<project>/YYYY-MM-DD/<uuid>/` when you send the first message or paste a clipboard image. `<project>` is the working directory you started Nexi in: a readable part of its name plus a short digest of its absolute path, so two projects with the same name keep separate folders. A `project.json` in that folder records the working directory. Opening Nexi, browsing sessions, or running `/new` or `/clear` leaves no new folder by itself. Images are named `image-1.png`, `image-2.png`, and so on. At startup, Nexi removes only empty UUID directories dated at least seven calendar days ago. It keeps directories containing files.

Sessions written by earlier versions live in the flat `sessions/YYYY-MM-DD/<uuid>/` layout. The next start moves them into their project folder before anything else runs, and writes `sessions/migrate.log` with each move. A folder moves only after Nexi reads the working directory it recorded and locks it, so an open session is left for a later start. The move also repoints an image attachment path inside `chat.jsonl`, which would otherwise fail the resume check. Empty folders and folders without a readable working directory stay where they are for cleanup. Rollback is moving the logged folders back.

## Choose a model

Run `/models` to open the model list below the composer. Type to search by provider, model ID, or display name, or start with `/models query`. The detail line shows the model ID, plus the missing environment variable when a provider's API key is not set. The check mark identifies the active model. Move the arrow with ↑/↓, Page Up/Down, Home/End, or the mouse wheel. Press Enter to switch or Esc to cancel.

The selection takes effect on the next message and keeps the current conversation. Nexi remembers your choice across restarts, working directories, `/new`, and `/resume`. At startup, `--model` takes precedence for that run only. Selecting a model updates `default_model` in `config.toml` immediately.

## Adjust thinking effort

Open `/effort` to choose the active model's thinking level. Type to filter the list by effort name or the payload it sends, or start with `/effort high`. Press Enter to apply the highlighted choice or Esc to cancel. Select **Default** to restore the model's configured behavior. Nexi remembers the level separately for each provider/model across restarts and applies the current provider mapping. **Default** removes that saved level.

Nexi saves effort choices inline as `effort` on the model entry in `config.toml` (inside its inline table in `models`, or inside `providers.<provider>.settings."<model-id>"` when the model uses a settings table), without changing `thinking.default_effort` or the provider mapping. Choosing **Default** removes `effort` (collapsing `{ id = "model-a" }` back to `"model-a"`, or dropping an otherwise-empty `settings` table). Unsupported levels are ignored.

```toml
[providers.acme]
api = "chat-completions"
base_url = "https://api.example.com/v1"
models = [
  { id = "model-a", effort = "high" },
  "model-b",
]
```

Legacy top-level `[effort_overrides]` tables remain supported on load (specifying `effort` in both places for the same model is rejected) and migrate inline when that provider or model effort is saved. Orphan entries for deleted or unregistered models are dropped on save and when deleting a model or provider.

The panel previews the value sent to the provider, including mapped strings, booleans, token budgets, and custom fields. **Omit** sends no thinking parameter. Levels marked `unsupported` or excluded by `thinking.efforts` are hidden. Without an explicit list, Nexi offers the standard levels unless thinking is disabled. Check the provider's accepted levels before using an unconfigured model.

## Project instructions (`AGENTS.md`)

On the first model request, Nexi reads `AGENTS.md` from the nearest Git root down to the launch directory. Outside Git it checks only the launch directory. More specific files take precedence. Nexi does not scan descendant directories. It skips links, non-regular files, unreadable, empty or invalid UTF-8 files, and files that do not fit the combined 32 KiB budget. It considers the closest files first and never includes a partial file.

The selected text is sent to the provider in the initial user context, not in system instructions or tool definitions. Review project instructions before using an unfamiliar checkout. Nexi saves this context fragment once per session, even if no guide was found. All agents reuse it across turns, model changes, compaction and resume. Editing or deleting the file does not rewrite the session prefix. Sessions created before this feature keep their original prefix without a guide. Use `/new` or `/clear` to pick up changes.

## Steer or stop a turn

While Nexi is working, type a follow-up or correction and press **Enter** to steer without interrupting the active request or running tool call. Pending steering messages appear above the composer and stay out of the saved transcript until sent. When the current tool batch finishes, Nexi sends all pending steering messages together in the next request, separated by blank lines. If the model finishes without calling tools, its reply is kept and all pending steering messages are sent immediately afterward.

Press **Alt+↑** to cancel the latest pending steering message before it is sent and return it (with any pasted attachments) to the composer so you can edit it or clear it with **Ctrl+C**. Press it again to withdraw earlier pending messages. If your terminal intercepts Alt+↑, use **Ctrl+↑** or **Ctrl+P**.

Press **Esc** to stop the main turn without sending or clearing your draft. An open menu or panel takes precedence. Nexi cancels network waits, retries and foreground shell commands, skips remaining calls, and returns any undelivered steering messages to the composer. File operations already in progress may finish. Stopping does not undo changes or stop independent subagents; manage them with `/agents`.

## Mention a file with `@`

Type `@` at the start of a token to open the file picker directly above the composer. The picker is not modal: typing keeps editing the draft, left/right moves the cursor, and the query follows the text between `@` and the cursor. Leaving the token closes the panel. **↑/↓** moves the selection, **Tab** or **Enter** inserts the selected row, and **Esc** closes the panel while keeping the typed token. Selecting a folder drills into it; selecting the folder row itself inserts the folder path. **Enter** with no matches only closes the panel, so it cannot send a half-typed mention by accident.

Bare queries search the workspace index (`@main.rs`, `@btn`). A query with a separator lists one folder instead (`@src/`, `@./`, `@../`, `@/tmp/`, `@~/Downloads`); a relative query that names no folder such as `@core/workspace/file` falls back to the index. Empty queries list recently mentioned paths from the prompt history first, then `AGENTS.md` / `CLAUDE.md`, then index order. Paths with spaces or punctuation are quoted on insert (`@"my dir/my file.txt"`); this quoting is the `@` token grammar, not shell syntax, and mentions stay plain text in the prompt.

The index builds in the background from the working directory using git's ignore rules read as data: Nexi never runs `git`, lists symlinks without following them, skips `.git` and common build folders, and caps files, path length, rows and metadata reads. Snapshots live in `~/.nexi-agent/file-index`. Before a row is inserted, Nexi checks that the path still exists with the same kind and refuses stale rows. Explicit anchored paths (`@/...`, `@~/...`, `@../...`) may list outside the workspace; unanchored `./` paths that resolve outside are refused. Recent history only promotes canonical tokens that name a representable path.

Use `/new` or its alias `/clear` to start a fresh conversation with the same working directory and model settings. Each new session has its own history, token counts and agents. The previous conversation stays available through `/resume`. Use `/exit` to close Nexi, just like Ctrl+D.

## Resume a conversation

Run `nexi -c`, `nexi -r last`, `nexi --resume`, or `nexi resume` to continue the most recently updated conversation in the current working directory. Use `nexi -r` or `nexi session resume` to open the picker. To resume a specific conversation, pass a session ID, unique prefix, or folder to `nexi -r TARGET` or `nexi resume TARGET`. Empty sessions are skipped. A session can only be open in one process at a time.

In chat, type `/resume` to see sessions from this directory, newest first. Nexi automatically names each session from the first meaningful user request, skipping greetings and attachment labels when possible. It generates the name locally without another model request. Type to filter by session name, opening prompt, model label or ID. You can also start with `/resume query`. Navigate with ↑/↓, Page Up/Down, Home/End or the mouse wheel. Press Enter to continue or Esc to go back. The picker shows the last update time, message and subagent counts, model and session ID.

Use `/name Release planning` to set a custom name for the current session. You can rename it again at any time between turns. The name persists across restarts, and `/resume` still searches the opening prompt. If you name an empty session, Nexi saves the name with your first message.

Nexi uses the current model configuration, including any `--model` override. It restores completed model turns and keeps local-only messages in the transcript. Open `/agents` to review subagent logs and send follow-ups. Interrupted workers wait for a new message. Resuming never reruns a tool automatically.

Nexi writes the initial transcript to `chat.jsonl` and appends new or updated rows in batches. It keeps streaming token deltas in memory. A small `metadata.json` snapshot tracks the latest title, usage and committed transcript length. Nexi syncs journal appends and the snapshot before replacing it, so a crash leaves either the old snapshot or the new one. The session picker reads this summary without scanning the conversation. Older transcripts remain readable and acquire the new metadata on the next change.

Team state and mailboxes live in `agents.json`. New log lines go to `agent-log.jsonl`. Nexi moves embedded logs from older sessions to the journal on the first team save.

Opening a locked session whose journal is shorter than its snapshot keeps the complete records up to the last newline, validates every row, attachment, shared blob and agent parent, then repairs only the small snapshot offset. The original snapshot is kept once as `metadata.recovery.json` or `agents.recovery.json` in that session directory; the journal itself is never rewritten on open. Any other damage, such as an incomplete committed record, malformed JSON, a transcript index gap, a missing or damaged blob, an invalid snapshot or a missing base, fails without writing. Recovery cannot restore rows that were never written. After an interrupted save, readers ignore any uncommitted journal suffix, and the next append replaces it. This protects against a process interruption. It does not guarantee durability across sudden power loss.

Each agent appends its model history to `context-<id>.jsonl`. The transcript, team logs and context journals share identical large strings (16 KiB or larger) through private `blob-<sha256>` files. PNG data URLs use binary storage, with copy-on-write clones on supported Linux filesystems. Nexi verifies the digest when loading shared data. `workspace-guide.json` stores the initial project instructions. The recovery backups hold only the previous small snapshot; copy the entire session directory when backing up a conversation. Older Nexi versions cannot reliably read updated sessions.

These private files are unencrypted and may contain sensitive prompts, images, provider responses and tool output. To delete a conversation, close it and remove its UUID directory.

## LLM configuration

Set `OPENAI_API_KEY` in your shell and copy the [example configuration](../config.example.toml) before starting Nexi.

```sh
mkdir -p ~/.config/nexi-agent
cp -n config.example.toml ~/.config/nexi-agent/config.toml
cargo run
```

Nexi reads `$XDG_CONFIG_HOME/nexi-agent/config.toml`. If the variable is unset or relative, it uses `~/.config/nexi-agent/config.toml`. Nexi automatically migrates the legacy file at `~/.local/nexi-agent/config.toml` once. If migration fails, for example on a read-only directory or across filesystems, Nexi reads the original file in place without modifying it.

Nexi writes strict TOML 1.0 using a mixed `models` array, inline/dotted sub-tables, inline `effort`, and optional top-level `[presets]`. Legacy `models` + `settings` + `[effort_overrides]` files remain supported on load. See [Model settings](#model-settings).

Session folders and images stay in `~/.nexi-agent/sessions/`, one folder per working directory.

The example defaults to the Responses API. To use Chat Completions or another model at startup, specify a registered provider and model ID.

```sh
cargo run -- --model openai-chat/gpt-4.1
cargo run -- --model openai/gpt-4.1-mini --image screen.png --image diagram.jpg
```

Each `--image` attaches one local image to the first message. Choose a model that accepts images. Supported formats include PNG, JPEG, WebP, and non-animated GIF. Nexi detects the format from the file header. The provider validates the contents.

Nexi automatically selects context before each request. User prompts and their images stay in the working context and can incur repeated input charges. Replies appear as the provider sends text. You can scroll, copy text, and edit your next draft while waiting. If the first request fails, images remain attached for the next attempt.

### Agent tools

Run `nexi` in the project directory with a model that supports function calls. Every model session automatically offers three [rust-agent-tool](https://crates.io/crates/rust-agent-tool) file tools, four command tools, one stored-result pager, two context tools, a skill loader when model-visible skills are installed, and five team tools, including after a model switch. This works with Chat Completions and Responses, including streaming. The model decides when to call a tool. Trusted MCP servers add their own tools to the same list ([MCP tool servers](#mcp-tool-servers)); the counts above describe the built-in tools only.

| Tool | Behavior |
| --- | --- |
| `read` | Read a file up to 32 MiB and return a revision for editable text. Output and image budgets are configurable; see below. |
| `search` | Find matching lines in a file or directory. Results group numbered lines by path and include an edit revision for editable files. |
| `write` | Create parent directories and create or replace a whole file. |
| `edit` | Apply an atomic batch against a revision from `read` or `search`, or replace one unique literal without a revision. Follow the result's `next` guidance on failure. |
| `exec` | Run a command with `/bin/sh` in the foreground or background. |
| `list_commands` | List background jobs, including finished ones, with IDs, owners and statuses. |
| `command_output` | Read output by `command_id`. Optional `offset` and `limit` are in bytes. With `tail: true`, skip `offset` bytes from the end. With `query`, list the lines that contain that literal text, each with the byte offset of its line, up to `max_matches` (default 50, maximum 200); a line longer than 64 KiB is matched on its first 64 KiB and shown from its first 400 bytes. |
| `stop_command` | Force-stop the process group for `command_id`. |
| `read_result` | Page or search a stored tool result by `handle`. `offset` and `limit` are in bytes and pages stay on UTF-8 boundaries; `query` lists the lines that contain that literal text instead, each with the byte offset of its line, up to `max_matches` (default 50, maximum 200). The first line of every result is a JSON metadata object. |
| `context_recall` | Retrieve an original event or a page of it by reference or indexed entity. |
| `context_record` | Record, replace or retire an agent decision or task status with explicit evidence dependencies. |
| `load_skill` | Load one model-visible skill's instructions by exact name, once per endpoint/model context. Repeated loads return a cached notice; manual-only skills are rejected. The tagged result includes the skill's base directory. |
| `spawn_agent` | Start a child subagent with a short lowercase name, a task, and optional `model` and `effort` overrides (only when explicitly instructed by the user). |
| `list_agents` | List all agents in the session with their canonical path, name, parent path, status, effective model, and effective thinking effort. |
| `send_message` | Send a message to another agent by its canonical path (`to`). Idle recipients resume. Only the invoker can resume a failed agent. Stopped agents cannot be resumed. |
| `list_models` | List enabled models registered in `config.toml` with metadata, supported `efforts`, availability, and which model (and `current_effort`, when set) is current for the caller. |
| `stop_agent` | Force-stop a direct child subagent by its canonical path (`to`) and recursively stop all of its non-terminal descendants. |

**Built-in and admitted MCP tool calls run automatically and results go to the provider.** Neither built-in tools nor admitted MCP tool calls prompt for per-call approval (see [MCP tool servers](#mcp-tool-servers)). Use trusted projects, servers and providers. Nexi sends the absolute launch directory in the initial context of each conversation. Relative paths start in this directory. `read` can access any regular file readable by the current user, including files outside the workspace, through absolute paths, `..`, symlinks and hard links. This includes sensitive files such as credentials. `read`, `write`, `edit` and `exec` working directories accept absolute paths, `~/` and leading `../` outside the launch directory. For example, use `~/projects/me/fx` for the mention `@~/projects/me/fx/`. Writes, edits and command working directories reject symlinks and embedded `..` components. Only editable files receive revisions; multiply linked files remain read-only. Nexi coordinates its writes with a directory lock. External programs that ignore the lock can still race a replacement.

**Code search.** `search` looks for a case-sensitive literal by default. For example, `{"query":"connect(","path":"src","glob":"*.rs","context":2}` shows the matching Rust lines and up to two lines on each side. Set `regex:true` for a regular expression. Recursive searches skip hidden and ignored files and do not follow symlinks. Use `limit` to bound matching lines (default 30, maximum 100). If the result shows the complete edit target, pass its path, revision and line numbers directly to `edit`. If you need more context, use `read` and take both the revision and line numbers from that read.

**Editing a known literal.** If you already saw the exact target (for example, in `exec` output), `edit` accepts `{"path":"src/config.rs","edits":[{"op":"substitute","from":"let timeout = 30;","to":"let timeout = 60;"}]}` without `rev`. This form checks the current file, not the context you saw earlier. It requires one match, including overlapping candidates, and does not rebase. Missing or ambiguous text leaves the file untouched. Use a revision when surrounding context matters, for ranges and batches, and for every `edit_memory` call. Never omit a revision to bypass a conflict.

**Revision-based editing.** `edit` and, when project memory is enabled for writing, `edit_memory` use the rust-agent-tool 0.3 contract. Memory edits use a separate revision from `read_memory` and accept only `MEMORY.md` or flat lowercase topic filenames. All operations in a batch use the original revision's 1-based inclusive lines. Use `replace`, `delete`, `insert`, `copy`, `move`, `compose` or literal `substitute`. For an enclosure use `compose` with `join:"lines"`, an opener, a `ref` (optionally indented) and a closer. The default `join:"exact"` adds no separators. Optional `guard` checks boundary lines or contained text for replace/delete/compose, or the preceding line for insert/copy. `boundary:"ordered"` permits compatible insertions at shared points; strict boundaries are the default. Set `newline` for mixed endings and `rebase:false` to require the current revision.

A substitute without `range` searches the entire authorized version and requires exactly one match. `feedback` selects `summary` (default), `minimal`, bounded `preview` excerpts or a `diff` patch. Do not combine it with legacy `include_diff`. Search and preview are authorized separately for the edit target, not granted by unrestricted `read`. The chat can show a verified change from the transaction even when the model requested no patch. On error or conflict, follow `next` (`revise`, `read_target`, `read_file` or `stop`). `committed_unverified` means the write happened but could not be verified: read again to verify it, never blindly resend.

One `read` call returns at most 2000 lines, 2000 bytes per line, 48 KiB of numbered text and 5 MiB of one image by default. Four global keys in `config.toml` change those budgets for every agent in the session: `read_max_lines` (1–100000), `read_max_line_bytes` (1–1048576), `read_max_output_bytes` (320–1048576) and `read_max_image_bytes` (1–20971520); values outside the range are rejected. A requested `limit` above `read_max_lines` is clamped, and the footer reports the applied cap. A line longer than `read_max_line_bytes` ends with `[line truncated]`. When the output budget fills, the call stops early and the footer names the next `offset`.

A `read` image reaches the model only when its header verifies: it must be a PNG, JPEG, GIF or WebP file of at most 8000 pixels per side and at most 5 MiB once base64 encoded. `read_max_image_bytes` still caps the raw bytes read. Images whose dimensions cannot be verified, GIF files with more than one frame, APNG and animated WebP are not attached. A refusal is still a normal `read` result, not an error: the model gets the reason and a suggested next step as text and no image is sent. These rules apply to `read` results only; images you attach with `--image` are unaffected.

Every tool result the model receives is capped centrally: 64 KiB by default, or `tool_result_limit_bytes` (4096–262144) in `config.toml`. The cap covers every tool except `exec`, `list_commands`, `command_output`, `stop_command` and `read_result`, which keep their own cap and paging. A larger result is stored in full under `<session_dir>/tool-results/` as a private file (`0600` in a `0700` directory, unencrypted like the other session files), and the model receives the first and the last bytes around a marker that states the exact omitted byte count plus a footer naming the handle. `read_result` pages the stored text by bytes with `offset`, `limit` and `next_offset` (null on the last page), or searches it line by line with `query`; a query lists one line per match as the byte offset of the line start followed by the shown line. Without an active session directory only the bounded preview is returned and no handle is offered. The context journal and `context_recall` record the preview and handle, not the stored text.

**Shell commands run with your account privileges.** The initial working directory must be inside the project, but commands can access files outside it and use the network. Use an isolated environment for untrusted work.

When a model returns multiple tool calls, Nexi automatically runs up to four consecutive `read` calls concurrently per agent. No configuration is required. Other calls run in order and separate read batches; MCP calls run in order too and count toward the per-round limit. A background `exec` returns as soon as it starts, so its process can run alongside later calls. Results stay in request order. Nexi accepts up to 32 workspace tool calls per round. Team operations are separate from this count. It continues until the model answers or an error occurs. There is no round limit, so long tasks can incur additional provider charges. Press Ctrl+D to exit.

The transcript keeps the model’s progress notes and groups consecutive actions. Each row shows a command or file path, with a status for running and failed actions. The final answer has its own copy button. Raw tool output stays out of the transcript.

### Background commands

`exec` defaults to foreground with a 30-second timeout. The model can set `background: true` to return immediately with a command ID and no default timeout. In either mode, `timeout_ms: 0` means no deadline; a positive value sets the limit in milliseconds. For example, `{"command":"npm run dev","background":true}` starts a server without blocking the conversation.

Press **Ctrl+B** while a foreground command runs in chat to move that same process to the background. The shortcut appears just above the input field. In tmux it shows **Alt+B** because tmux normally consumes Ctrl+B. Both bindings work if the terminal forwards them. The model receives a notice that you moved the command. **Moving it does not restart the process, reset its timer or remove its timeout.** Up to 16 background commands may run per session across all agents.

Open **Ctrl+X → Activity → Background Commands**. Use **↑/↓** to select a command and **Enter** to inspect its status, owner, working directory and live output. Click a command to open the same dialog. Click **⧉ Copy** or press **C** to copy the full command, even when its preview is clipped. Scroll up to pause following, pan with **←/→**, use **End** to follow new output and **Esc** or the top-right **×** to go back. **X** followed by **Y** force-stops the selected process group, including children that have not detached from it. Page Up/Down still scroll the activity list outside the dialog.

**Completion can start another paid model turn.** Success, failure, timeout and manual stop notify the owning agent. A busy agent receives the update at a tool or response boundary; an idle agent wakes automatically. The supervisor can manage all jobs. A subagent can manage its own and its descendants’ jobs. Its result tells its invoker which of its commands are still running. Finishing or cancelling a turn does not stop background jobs. Force-stopping an agent stops its jobs. Starting a new session, switching sessions or exiting stops all remaining jobs. Resume restores history, never processes.

Nexi streams combined stdout and stderr for foreground and background commands to `<session_dir>/commands/cmd-<number>.log`, with separate `.json` metadata. Logs can contain secrets. The live preview buffer holds up to 256 KiB per running command. The model receives one bounded result per call, 16 KiB by default and 4–256 KiB through `command_output_limit_bytes` in `config.toml`. A result that does not fit carries the oldest and the newest bytes with the offsets of the gap, so the end of a long command's output arrives without another call; every result names `total`, `retained_from`, `complete` and, when it applies, `omitted_bytes` and `tail_offset`. Control bytes in that text are escaped as `\xNN` and the result then says `escaped: true`, while the log keeps the bytes the command wrote. `command_output` supports paging with `next_offset` relative to the retained output. Each command keeps at most ten 10 MiB segments. Rotation renames files rather than copying their contents and drops the oldest segment at the limit. The current file is `.log`, preceded by `.log.1`, `.log.2` and so on. Offsets shift when the oldest segment expires.

### Prompt caching and history

Nexi keeps instructions and tool definitions stable across agents. The first context message supplies the workspace path, agent path and invoker. When system messages are disabled, the shared instructions go in the tool descriptions. New tasks and team updates follow the existing conversation. While history fits before compaction, the projected conversation stays strictly append-only; after compaction, a frozen checkpoint sits at the front and state updates append as a trailing delta after the selected history (and any budget-pressure fallback snapshot also appends at the tail).

#### Context compaction

Automatic compaction defaults to **75% of the active context window** (96,000 tokens when the window is unknown). To override it, place these global options **before any TOML table** in `~/.config/nexi-agent/config.toml`. They apply to every model, provider and subagent, not individual model settings or presets.

```toml
model_auto_compact_threshold_percent = 85
model_auto_compact_token_limit_scope = "total"
```

Set a whole percentage from 1 to 95. For example, 85% of a 200,000-token window is 170,000 tokens. `total` counts the latest request including output plus new tool results, not cumulative session usage. `body_after_prefix` subtracts the first request's input in each window. A 95% safety cap on the full request applies in both modes.

Older files can still use `model_auto_compact_token_limit` instead of the percentage. The old `model_post_turn_compact_threshold_percent` no longer controls a separate trigger. Saving the threshold in `/config` replaces both legacy keys.

Nexi checks the same threshold before adding the next prompt, before continuing a tool or steering round, and after an answer. Compaction makes a separate, potentially billable request. Nexi tries `compaction_trigger` on every Responses provider. If the remote request fails without cancellation, Nexi falls back to a handoff generated by the active model. Chat Completions uses this handoff directly. The handoff retains up to approximately 20,000 tokens of recent user text. The checkpoint replaces the active history, not the transcript or archived evidence. Checkpoints and usage baselines survive resume. While a compaction request runs, the status row reads `Compacting context…`. A finished automatic compaction adds a transcript line such as `Context compacted automatically · 96K → ~18K tokens`. A failed required compaction stops the turn; a failed optional post-turn compaction reports the error and preserves the answer.

Run `/compact` between turns to compact `supervisor`'s context immediately. Nexi keeps the latest answer and required context, including your prompts. Older optional details leave the next request but remain available through `context_recall`. The chat transcript stays intact and the compaction boundary survives `/resume`.

`supervisor` and every subagent use Reversible Context Projection before each inference, including tool follow-ups. Compaction makes no model requests. Each worker archives the original messages and provider responses with tool calls in a private temporary file and saves its context journal at the end of each turn. Each new tool observation gets its own event ID, including repeated operations on the same entity in one response. The next request acknowledges all pending calls. Historical evidence can be selected individually as complete call/output pairs with their images. When all records fit, Nexi reuses the original provider envelope including reasoning. Older journals keep their original IDs and batch granularity. The archive retains what the tool returned, including any truncation that the tool already applied.

Event IDs start at `event:1` within each agent. An idle agent keeps its archive. Resuming a session rebuilds the recall index from the saved journal with the same event IDs. Archive size grows with the conversation. Failed turns are excluded from future projections and recall. Completed commands and edits still take effect. Switching endpoints or models preserves user prompts and final replies. Tool rounds, team updates and their indexes stay scoped to their original endpoint and model.

- Nexi keeps the system instructions, user prompts, images and team updates verbatim. It treats every user message as potentially containing constraints. The latest prompt drives lookup of explicit event references and matching entity names.
- Each observation updates the entity and version indexes. Successful writes and edits advance a shared workspace revision. Common direct test and build commands such as `cargo test` and `npm run build` use the process exit status. Other shell commands conservatively advance the revision, even if they failed or only inspected files. A revision change marks older checks stale across the team. External edits and changes made inside a recognized test or build are not tracked.
- The projector reserves pinned rules, explicit evidence and transitive decision dependencies. Under pressure it prioritizes active state and unresolved errors, then other latest state records and recent observations. It drops superseded observations first and emits selected records in original order. Under pressure it can replace a large observation with a page reference. Explicit evidence dependencies must fit in full. Compaction establishes a frozen state checkpoint at the start of the conversation; while history fits before compaction, no checkpoint or delta is emitted. Subsequent changes—including revision updates, stale post-resume observations and retired decisions—are emitted as a trailing delta after the selected records so the checkpoint and earlier messages remain byte-stable. Only a later compaction replaces the frozen checkpoint; if budget pressure exceeds the input target without a compaction boundary (or exceeds the available state budget), an ephemeral full state snapshot is emitted at the tail instead so earlier retained messages stay unshifted. Files stay indexed regardless of age. Provider cache reuse depends on the resulting prefix.
- The estimated input limit is the smaller of `max_input_tokens` and `context_window` minus the requested output allowance. Missing window metadata defaults to 128,000 tokens. An explicit `default_output_tokens` or advanced output override is reserved in full. In automatic mode Nexi reserves one eighth of the window up to 4,096 tokens and the model output ceiling. The automatic `max_output_tokens` ceiling sent to the provider shrinks to fit the estimated remaining window. The estimate includes the request envelope, instructions, tool definitions and images. If required context exceeds the estimate, Nexi returns `CONTEXT_OVERFLOW` before sending the request. Provider tokenizers and image pricing vary, so a provider can still reject a request.

For example, the model can call `context_recall` with `{"ref":"event:42"}` or `{"entity":"engine.rs","type":"failed_test","version":"previous"}`. File-based test lookup covers workspace checks since the file was first observed. It does not prove file-specific test coverage. The default version is `latest`. Concatenate the returned `data` strings using `next_offset` as the next byte `offset` until it is null. Use a smaller `limit` for tight budgets. The default page size is 4,096 bytes, rounded up to a complete UTF-8 character.

A `context_record` call such as `{"entity":"locking","value":"Use atomic replacement","dependencies":["event:42"]}` keeps linked evidence available. Reuse the key to replace the note or send `resolved: true` to retire it. Agent notes have no authority over user instructions. Nexi does not infer arbitrary semantic dependencies from prose.

By default, Nexi relies on provider-managed caching. Set `capabilities.prompt_caching = "enabled"` to send the shared routing hint `prompt_cache_key = "nexi-v1"`. When a turn advertises MCP tool descriptors, the generated hint is that session's MCP routing identity (`nexi-v1-mcp-<16 hex digits>`) instead, because the tool prefix differs from sessions without MCP tools. If the endpoint rejects this generated key with HTTP 400 or 422 and identifies the parameter, Nexi retries without it. The `auto` and `disabled` settings omit the generated hint. Providers can still cache automatically. Use `advanced.extra_params` to supply a custom key or provider-supported retention setting. Nexi preserves explicit parameters.

### Working with subagents

Only `supervisor` and its subagents can create subagents. Open **/agents** to monitor their work, send a follow-up or stop an agent. **Ctrl+T** opens the same panel while a reply is streaming and preserves your chat draft. The panel shows subagents in an indented hierarchy with each agent's status, canonical path, invoker, effective model and thinking effort (when configured and space permits; effort drops before the model name is truncated on narrow terminals) and activity. On narrow terminals the roster moves above the selected agent's log.

| Key | Action |
| --- | --- |
| ↑ / ↓ or j / k | Select an agent (or click a roster row; scroll the roster with the mouse wheel or scrollbar) |
| PgUp / PgDn, Home / End | Scroll the log or jump to its beginning or end |
| m or Enter | Message the selected agent, including an idle one; failed and stopped agents reject the message |
| Enter / Ctrl+J | Send the draft or insert a newline |
| x then y | Stop the selected agent (single agent; leaves its children independent) |
| Esc | Cancel the current action or return to chat |

The root agent is `supervisor`. Each subagent has a short, straightforward lowercase name (1–24 characters using `a-z`, `0-9`, `_`, and `-`, starting and ending with `a-z` or `0-9`, such as `tool_researcher`) that must be unique among siblings of the same parent across all statuses. Names combine into nested canonical paths such as `supervisor/tool_researcher/helper`; the same leaf name may be reused under different parents.

Each agent can use the five team tools: `spawn_agent` (with optional `model` and `effort`), `list_agents`, `send_message` (using a `to` canonical path), `list_models`, and `stop_agent` (using a `to` canonical path for a direct child). Agents can delegate recursively and send messages across branches. Messages arrive between provider requests. After spawning a child, an agent continues with other independent work or ends its turn without polling and receives child results automatically. An idle subagent resumes with its own conversation history when messaged. Only the invoker can resume a failed direct child with `send_message`, reusing its history and detail chain; failure reports do not restart it, and stopped agents cannot be resumed. An idle `supervisor` wakes automatically when subagent updates or background command completions arrive (preserving your composer draft). Incoming updates delivered to `supervisor` appear in the chat transcript as `Completed` rows when every sender in the batch finished cleanly or `Received` rows otherwise, listing canonical sender paths (with `(completed)` in mixed batches and `(failed)` or `(stopped)` when applicable) without showing raw message bodies, and the `/agents` detail log highlights each agent's own `Result · ` prefix in green and formats direct-child updates as `Completed`, `Failed`, or `Stopped`.

By default, omitting `model` or `effort` in `spawn_agent` inherits the invoker's effective model and thinking effort, including across nested delegation. Setting `subagent_model` in `/config` (or `config.toml`) changes that default: when it resolves to an enabled registered model, omitting `model` uses it and the shared team prompt and `spawn_agent` schema replace the inherit guidance with the configured model; `subagent_effort` then overrides that model's configured effort for subagents (an unsupported level is ignored, so spawns use the model's default effort); an unset, disabled, or removed model keeps inheriting. Setting `model` without `effort` uses the target model's configured effort rather than carrying over the invoker's effort override. Accepted `effort` values (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) are validated against the target model's effective settings and `thinking.mapping`: levels marked `unsupported` (or disallowed by `thinking.support = "disabled"` or `thinking.efforts`) are rejected, while levels mapped to `omit` remain supported and send no thinking parameter. Neither `supervisor` nor any subagent may set a subagent's `model` or `effort` unilaterally; an override may be used only when explicitly instructed by the user (for example, "use model X with high effort for the subagent", "use high effort", or "use an appropriate model and effort for the subagent"), calling `list_models` first to inspect enabled models registered in `config.toml`, their supported `efforts`, and `current_effort` on the caller's current model (when set).

Agents share the project directory, workspace tools and account permissions, and keep separate conversations. Subagents without an explicit model override in their ancestor chain follow the active model when starting a turn; subagents without an explicit effort override in their model scope follow that model's configured effort (or the active effort when following the active model). `list_agents` reports each agent's effective `model` and `effort`. Coordinate edits to shared files. Calling `stop_agent` force-stops a direct child and recursively stops all of its active or idle descendants, whereas pressing `x` then `y` in `/agents` stops only the selected agent and leaves its children independent. Stopping signals cancellation to abort in-flight provider requests, retries, waits, and shell subprocesses (synchronous file reads, writes, and edits already in progress finish before the worker exits). When a session directory is active, each completed, failed, or stopped subagent writes a detail JSON snapshot (containing its path, status, outcome, effective model and effort, result/error/reason, and new log lines, without credentials) to `<session_dir>/agents/<name>-<uuid>.json` (`0600` inside a `0700` directory); reports and `stop_agent` responses include the file path so callers can inspect it read-only with `read` when needed. Follow the optional `previous_detail` path for earlier log entries. The agent panel shows the combined history.

Nexi sets no limit on team size or delegation depth. Each subagent uses a worker thread and can incur provider charges. The composer shows `supervisor`'s usage only. Machine resources and provider limits still apply.

### Streaming responses

Chat Completions and Responses both support server-sent events. Nexi updates a single Markdown message and its token counts as text arrives. Nexi retries temporary connection failures, timeouts, HTTP 408, 429 and 5xx responses, interrupted streams and recognized transient provider errors. Stream interruptions include gateway errors such as `after_output`, `idle_timeout` and `upstream_timeout`. By default Nexi retries three times after delays of 1, 2 and 4 seconds, plus up to 500 ms of random jitter to stagger concurrent agents. Longer `Retry-After` values extend the delay up to 120 seconds. Set `advanced.max_retries` per model to change the number of retries or set it to `0` to disable them.

The chat shows the retry count and reason. Each retry replaces the interrupted draft and resends only the current model request, including any completed tool results. The provider may charge for additional requests. If retries run out, Nexi displays the last error and keeps any text from the final attempt. It excludes the failed turn from subsequent requests.

Set `streaming` in the model’s `capabilities` table. The default `auto` requests streaming and falls back to a regular request if the provider explicitly rejects the streaming parameter. Use `enabled` to request streaming without that fallback or `disabled` to request a single response. Nexi also accepts providers that return a complete JSON reply to a streaming request.

## MCP tool servers

Nexi can offer tools from Model Context Protocol (MCP) servers to `supervisor`. Enabled servers in `mcp.toml` with usable credentials auto-connect in the background when a live interactive provider session attaches — no per-session manual Connect confirmation is required. Local mode before provider setup stays passive, and CLI `list` and `show` never start servers or open connections. Only `supervisor` can call MCP tools (or `toolbox`). Subagents, restored agents and standalone completions never receive them.

Servers live in `$XDG_CONFIG_HOME/nexi-agent/mcp.toml`, or `~/.config/nexi-agent/mcp.toml` when the variable is unset or relative. Nexi reads no project file, session override or working-directory fallback, and a missing file means no servers. [mcp.example.toml](../mcp.example.toml) lists every field. A non-empty file requires `version = 1`, allows at most 32 entries and 1 MiB, and rejects unknown fields, invalid names, malformed URLs and fields of the other transport with a safe field location. An unreadable or invalid file revokes every server while Nexi stays usable.

Nexi writes entries with mode `0600` inside a `0700` directory, refuses symlinks, non-regular files and targets writable by group or others, keeps comments and order of untouched keys, and serializes cooperating writers through the sibling lock file `mcp.toml.lock`. Editors that ignore the lock can still race the final rename. Sessions store no MCP secrets, handles or grants. Inline credential fields inside `auth` (such as `token`, `secret`, `client_secret`, `password` or `api_key`) are rejected; tokens, OAuth sessions and `"@stored"` values live in the credential store, while literal values in `headers` stay in the `0600` `mcp.toml` (or use `"@stored"` / `header_env` to keep them out of `mcp.toml`).

| Field | Meaning |
| --- | --- |
| `version` | Top-level required field (`1`) for non-empty files. |
| `credentials_store` | Optional top-level credential backend: `"auto"` (default, omitted when default), `"keyring"` or `"file"`. |
| `credentials_path` | Optional top-level file path (absolute or `~/...`, no control characters, omitted when default) used when the file backend is active. Defaults to `mcp-auth/credentials.json` beside `mcp.toml`. |
| `transport` | `"stdio"` or `"http"`. The fields of the matching transport are required; the other transport's fields are rejected. |
| `command`, `args`, `env`, `cwd` | stdio only. `command` is an absolute path, a home-relative `~/...` path, or a bare name resolved through your `PATH` (skipping empty, relative, control-character or `..` entries, and falling back to `/usr/local/bin`, `/usr/bin` and `/bin` when none remain); bare `~`, relative paths with `/` (such as `./` or `../`), `..` components, trailing `/` and control characters are rejected. `args` is literal argv. `env` maps a child variable name to the parent variable name (up to 128 bytes) that holds its value, or to `"@stored"` to keep the value in the credential store and set it with `nexi mcp login` or `/mcp login`. `PATH`, `LD_*` and `DYLD_*` cannot be bound. `cwd` is optional (absolute or `~/...`, 1–4096 bytes, no control characters, no `..`, no trailing `/` except `/`, omitted when unset); when omitted, the child starts in Nexi's current working directory (falling back to `$HOME` if unavailable). |
| `url`, `auth` | http only. `https://` anywhere, or `http://` on explicit numeric loopback (`127.0.0.1`, `[::1]`) including with auth/OAuth for local development; non-loopback stays strictly `https://`; no userinfo, query, fragment or backslash. `auth` is `{ kind = "none" }` by default, `{ kind = "bearer_env", source = "DOCS_TOKEN" }`, `{ kind = "stored" }`, or `{ kind = "oauth" }`. `bearer_env` and `stored` accept optional `header` and `prefix` (default header `Authorization` and prefix `"Bearer "`; a custom header defaults to `""` prefix unless specified). `oauth` accepts optional `client_id`, `client_secret_env` (requires `client_id`; value is never stored), `scopes` (up to 64), `callback_port` (`1`–`65535`) and `login_timeout_secs` (`30`–`600`). |
| `headers`, `header_env` | http only, up to 32 combined entries. `headers` maps a header name to a literal string (up to 8192 bytes, printable ASCII/tab, stored in `0600` `mcp.toml`, never printed by `show` and scrubbed from peer output) or `"@stored"` (kept in the credential store). `header_env` maps a header name to a parent environment variable name (`"Header" = "ENV_VAR"`). Reserved headers (`host`, `content-length`, `transfer-encoding`, `connection`, `accept`, `content-type`, `te`, `trailer`, `upgrade`, `keep-alive`, `proxy-connection`, `mcp-*`, `mcp-param-*`) and case-insensitive duplicates across `headers`, `header_env` and the effective `auth` header are rejected. |
| `enabled` | Default `true`. Disabled entries are never contacted or tested. |
| `always_loaded` | Optional boolean, default `false` (omitted when `false`). When `true`, Nexi exposes the server's tool schemas directly alongside `toolbox`, sharing a `64 KiB` direct-schema budget; tools that overflow stay accessible through `toolbox`. |
| `protocol` | `"auto"` (default) probes `2026-07-28` first and may fall back to one legacy `initialize` handshake (accepting `2025-11-25`, `2025-06-18` or `2025-03-26`); on stdio, if the initial `server/discover` probe exits or closes stdout before any response frame, Nexi respawns the server once to try legacy `initialize` (`2025-11-25`) within the remaining startup deadline. `"2026-07-28"` and `"2025-11-25"` pin a revision. |
| `startup_timeout_ms`, `call_timeout_ms` | 100 to 300000 ms. Defaults: 15000 for startup, 60000 for calls. |
| `allow_tools` | Exact original tool names. Omitted admits every eligible tool; `[]` admits none. |

### MCP servers from the shell

```sh
nexi mcp credentials
nexi mcp credentials --store file --path ~/.config/nexi-agent/mcp-auth/credentials.json
nexi mcp add docs --url https://docs.example.org/mcp --bearer-env DOCS_TOKEN
nexi mcp add custom --url https://api.example.org/mcp --stored --auth-header X-API-Key --header-env X-Tenant=TENANT_ID --header-stored X-Extra
nexi mcp add api --url https://api.example.org/mcp --oauth --scope read --callback-port 8765
nexi mcp add local --env APP_KEY=@stored -- /opt/bin/docs-mcp --read-only
nexi mcp login custom --from-env API_KEY
nexi mcp login custom --header X-Extra --token-stdin < ./extra-key.txt
nexi mcp login api --no-browser
nexi mcp list
nexi mcp show custom
nexi mcp auth docs --none
nexi mcp test api
nexi mcp logout custom
nexi mcp disable local
nexi mcp enable local
nexi mcp remove docs
```

`nexi mcp` runs before any session, provider setup or `config.toml` is loaded, needs no API key and works in pipes. Arguments are read as raw OS strings and never shell-split or expanded, so everything after `--` reaches the server verbatim, including empty strings and option-like tokens. Exit status is `0` on success, `2` for a usage error and `1` for any other failure. Messages go to standard error prefixed with `nexi mcp:` and never echo invalid UTF-8 or terminal escape sequences. `nexi mcp --help` prints the usage text.

| Verb | Behavior |
| --- | --- |
| `credentials [--store auto\|keyring\|file] [--path PATH \| --default-path]` | With no flags, prints the configured credential store mode, path (or `default`) and active backend. With flags, updates `credentials_store` and/or `credentials_path` (resets to default when `--default-path` is given) and prints the updated setting. |
| `list` | One line per server with name, transport, enabled state, auth kind (`stored` for stdio entries with `@stored` bindings) and health. Never starts a server. |
| `show NAME` | Transport, state, active credential store label, `always_loaded: true` (when set), auth reference (including non-default `header`/`prefix`, OAuth options and non-secret session summary when signed in), endpoint or environment bindings (and `cwd` when set for stdio), `headers` (names with `(stored)` or `(set)`, never literal values), `header_env` (`NAME=ENV_VAR`), protocol, timeouts, tool filter and health. Never starts a server, and never prints argv, literal header values or environment values. |
| `add NAME ...` | Adds one entry and never overwrites an existing name. Exactly one transport: `-- PROGRAM [ARG...]` with repeatable `--env CHILD=SOURCE` (or `CHILD=@stored`) and optional `--cwd DIR`, or `--url URL` with optional `--none`, `--bearer-env SOURCE`, `--stored` (the latter two take optional `--auth-header NAME`, `--auth-prefix PREFIX`) or `--oauth` (optional `--client-id ID`, `--client-secret-env ENV`, repeatable `--scope SCOPE`, `--callback-port PORT`, `--login-timeout SECS`), plus repeatable `--header NAME=VALUE`, `--header-env NAME=ENV_VAR` and `--header-stored NAME`. `--disabled` adds the entry disabled, and `--always-loaded` sets `always_loaded = true`. |
| `auth NAME ...` | Sets HTTP authentication (`--bearer-env`, `--stored`, `--oauth` or `--none` plus the same auth-specific flags as `add`). Preserves existing `headers` and `header_env` (rejecting header-name conflicts). Changing the auth kind, `client_id` or auth `header` deletes credentials saved for the previous setting; re-applying the same value keeps them. Stdio bindings are edited in `/mcp` or in the file. |
| `login NAME [--token-stdin \| --from-env VAR] [--child CHILD] [--header HEADER] [--no-browser]` | Stores a saved credential: an HTTP `stored` token, an HTTP `@stored` header (inferred when single and `auth` is not `stored`/`oauth`, or selected with `--header`), a stdio `@stored` child value (inferred when single, or selected with `--child`), or an OAuth sign-in (`--no-browser` skips launching a browser). Reads without echo on a terminal, as one line from stdin with `--token-stdin`, or from environment variable `VAR` with `--from-env`. `login` and `auth` never take a secret in argv (note that `add --header NAME=VALUE` accepts literal header values in argv; use `--header-stored` or `--header-env` for secret header values). |
| `logout NAME` | Removes saved credentials for that entry (including `@stored` HTTP headers); the entry stays configured. Repeating it is a successful no-op. |
| `enable NAME`, `disable NAME` | Repeating either is a successful no-op. |
| `remove NAME [--force]` | Removes that entry and its saved credentials. Cleanup runs first: if it fails, the command exits 1 and leaves the entry unchanged so it can be retried. With `--force`, if cleanup fails because the credential store is unavailable (for example strict `keyring` mode without D-Bus), removes the entry and warns on stderr that credentials may remain in the unavailable store. |
| `test NAME` | The only CLI verb that contacts a server. Prints the sanitized destination first (including custom header/prefix and extra header count, never values), runs discovery only (never a tool call) and reports the discovered tool count. Tools the probe excluded are listed with their reason on standard error, up to eight lines. Requires an enabled entry with resolvable credentials and present `@stored` HTTP headers. |

### Sign-in and saved credentials

Three auth mechanisms plus extra HTTP headers can supply credentials, and tokens/OAuth sessions/`"@stored"` secrets never appear in `mcp.toml`, a session snapshot, the journal or the transcript:

| Kind | Applies to | Where the value comes from |
| --- | --- | --- |
| `bearer_env` | HTTP | The parent process environment variable named by `source` (sent in `header` with `prefix`). |
| `stored` | HTTP (`auth`), `"@stored"` in HTTP `headers`, or `"@stored"` in stdio `env` | The configured credential store, filled by `nexi mcp login` or `/mcp login`. |
| `oauth` | HTTP | Tokens from an OAuth sign-in ([OAuth profile](mcp/OAUTH.md)), kept in the credential store. |

- **Credential store location.** Configured via top-level `credentials_store` (`"auto"`, `"keyring"` or `"file"`, default `"auto"`) and optional `credentials_path` (default `$XDG_CONFIG_HOME/nexi-agent/mcp-auth/credentials.json`, or `~/.config/nexi-agent/mcp-auth/credentials.json` when `XDG_CONFIG_HOME` is unset or relative).
  - **`auto` (default):** uses the OS keyring when available — unless `NEXI_DISABLE_KEYCHAIN` is `1` or `true` — and otherwise falls back to the private file backend (useful on headless Linux, SSH and WSL).
  - **`keyring`:** strictly requires the OS keyring and fails closed when it is missing, locked or unreachable. On Linux Nexi runs `secret-tool` from libsecret-tools, found only in `/usr/bin`, `/usr/local/bin` or `/bin`, with `DBUS_SESSION_BUS_ADDRESS` and a minimal allowlisted environment (`LC_ALL=C`), storing items under service `nexi-agent`. On macOS the login keychain is used without GUI prompts.
  - **`file`:** always uses the private JSON file (`{"version":1,"entries":{...}}`, max 1 MiB). Nexi creates missing directories with mode `0700` and writes the file with mode `0600` via an atomic temporary file, `fsync`, rename and parent-directory `fsync`. Reads use `O_NOFOLLOW` and refuse symlinks, non-regular files, hard links (`nlink != 1`), wrong owner UID or permissions accessible to group/others (`mode & 0o077 != 0`, suggesting `chmod 600`). Corrupt JSON or an unknown version fails closed and is never overwritten.
  - **Keys and locking.** Vault keys are opaque SHA-256 identifiers (`mcp-auth-<sha256>`, `mcp-header-<sha256>`, `mcp-stdio-<sha256>`) containing no server name, URL, header name or secret. Nexi uses two advisory locks under `mcp-auth/locks/` beside `mcp.toml`: `store.lock` (short local metadata/read/write only) and `refresh-<sha256>.lock` (held across an OAuth network refresh so other store operations stay unblocked).
- **Saved HTTP token and `@stored` headers.** `nexi mcp login NAME` prompts on the terminal without echo; `/mcp login NAME` opens a masked field. `--token-stdin` reads exactly one line from standard input; `--from-env VAR` reads from the named environment variable. Without a terminal and without `--token-stdin` or `--from-env`, interactive login fails with exit 2. For `Bearer ` tokens the value must be 1 to 8192 printable ASCII characters without spaces; for custom headers/prefixes (and `@stored` headers) printable ASCII and tabs up to 8192 bytes are accepted. Errors never echo the value. Use `--header HEADER` to populate a specific `@stored` HTTP header (inferred automatically when a server has only one and does not use `stored`/`oauth` auth).
- **Saved stdio value.** A login for a stdio entry with one `@stored` binding stores that child variable; with several, `--child CHILD` (or the child picker in the panel) selects one. The stored value is bound to the exact server name, child variable, command, arguments, full environment map and optional `cwd`, so editing any of them invalidates it and requires a new login. Success prints `stored credential for CHILD on NAME`. The value is resolved only at spawn and joins the redaction set for that server.
- **OAuth.** `nexi mcp auth NAME --oauth` configures PKCE S256 sign-in with a loopback `http://127.0.0.1:<port>/callback` redirect (ephemeral by default, or fixed via `--callback-port`), metadata discovery, optional `client_id` / `client_secret_env` / `--scope` / `--login-timeout` (30–600 s, default 300 s), and dynamic client registration when no `client_id` is set. `nexi mcp login NAME` prints the resource, issuer, scopes and full authorization URL (never truncated) to standard error, then opens a browser unless `--no-browser` is passed, `NEXI_NO_OPEN_BROWSER` is `1`/`true`, the session is over SSH, or no `DISPLAY`/`WAYLAND_DISPLAY` is set on Unix; when no browser opens on a terminal, you can paste the full callback URL directly. Access tokens refresh automatically; transient refresh failures keep the saved record, terminal refusals (`invalid_grant`, `invalid_client`, `unauthorized_client`, `invalid_refresh_token`) delete it, and an HTTP 401 triggers one refresh and retries that request once. Details are in [docs/mcp/OAUTH.md](mcp/OAUTH.md).
- **Sign-out.** `nexi mcp logout NAME`, or `/mcp logout NAME` with confirmation, removes the saved credentials for that entry (including `@stored` HTTP headers) without removing the entry. HTTP prints `signed out of NAME`; for OAuth it prints `revoked at the authorization server` or `logged out locally; this authorization server has no revocation endpoint`, and a failed remote revocation reports `signed out locally; token revocation failed` with exit 1. Stdio prints `removed N stored credentials for NAME`.
- **State in `list` and `show`.** Stored and OAuth entries report `signed in`, `not signed in`, `expired` or `credential store unavailable` (corrupt or mismatched records report `not signed in` rather than `credential store unavailable`). Stdio entries with `@stored` bindings report `missing credential`, `invalid credential` or `credential store unavailable`, and `configured, not connected` when every stored value is present. `nexi mcp list` never starts a server.
- **Removal and auth changes.** `nexi mcp remove NAME` and a change of auth kind, `client_id` or auth `header` delete the credentials saved for that entry, so re-adding the same server needs a new sign-in. Editing `mcp.toml` by hand can leave a credential record behind: restore the entry and run `logout` to clear it.
- **Credential changes and connection state.** Signing in immediately reconciles the active session so an enabled server auto-connects when auto-connect is active. Signing out or changing credentials in another process retires the previous session and aliases; servers without saved credentials stay in `not signed in` / `missing credential` without opening a browser automatically.

### Servers in chat (`/mcp`)

`/mcp` or `/mcp list` opens a server panel in place of the composer while chat history stays visible. `/mcp add [NAME]`, `/mcp edit NAME`, `/mcp auth NAME`, `/mcp login NAME`, `/mcp logout NAME`, `/mcp enable NAME`, `/mcp disable NAME`, `/mcp remove NAME`, `/mcp test NAME` and `/mcp reload` open the matching form, confirmation or reload. Only server names are accepted as operands; extra words, multiline commands and attachments are rejected locally without clearing your draft, and management input is never sent as a prompt or a steer. The panel also opens while a reply is streaming.

The list shows a compact `Credentials: <store>` line indicating the active backend (OS keyring or private file path). Rows show the transport, one state and, after a test, the probe result; states are `disabled`, `not connected`, `missing VAR`, `discovering…`, `ready · N tools` and `failed · reason`. Entries that use saved credentials also show their sign-in state (`signed in`, `not signed in` or `signed-in token expired`), and the actions header names the auth reference. The list ends with **Reload configuration** and **Add server**. Select a server to open its actions: **Connect** (or **Reconnect** when `ready` or `failed`, running immediately without a confirmation dialog), **Test configuration**, **Edit**, **Edit authentication** for HTTP entries, **Sign in** or **Sign in again** (with the method: saved token, OAuth in the browser, stored HTTP headers, or stored secrets for a child variable; when an HTTP server has both `stored`/`oauth` auth and `@stored` headers, a separate action lets you set a stored header), **Sign out** once credentials are saved, **Enable** or **Disable**, **Remove** and **Back**.

- Add and Edit walk through Name (read-only/skipped when editing an existing server; rename is remove plus add), Transport, Program, Arguments and Environment (or URL, Authentication and Headers), then Options, where Enabled toggles and Protocol, Startup timeout, Call timeout and Tool filter have their own pages, and finally Review. Each page validates the fields it owns and the whole entry is validated again on save. Changing transport asks before clearing fields that belong to the other transport. Authentication offers **No authentication**, **Bearer token from environment** (with optional auth header and prefix), **Saved token** (with optional auth header and prefix) and **OAuth (browser)** (with optional client ID, client secret env var, scopes, callback port and login timeout). HTTP **Headers** lets you add or remove `Header=Value` (literal or `@stored`) and `Header=ENV_VAR` (`header_env`) rows without displaying literal values in summaries (they appear as `(set)` or `@stored`). Environment accepts `CHILD=@stored`.
- Remove, Disable and Sign out ask for confirmation naming the server and default to Cancel; Sign out asks `Sign out of "NAME"? Saved credentials for this server will be removed.` Saving over a file that changed on disk keeps the draft and reports the conflict instead of overwriting it.
- **Enter** advances or confirms, **Esc** goes back or closes the panel from the server list, **Ctrl+C** clears the focused field or closes the panel when it is empty, **Ctrl+D** exits Nexi, and arrow keys, **Home**/**End**, **Page Up**/**Page Down** and clicks navigate.
- **Sign in** asks for a saved token, `@stored` HTTP header or stored child value in a masked field that renders only bullets; pasted text stays literal and newlines are dropped, and submission errors keep the field open with the inline error. OAuth asks to confirm, then shows the resource, issuer, scopes, browser-open status (opened, failed or skipped) and the full authorization URL wrapped across lines without truncation; press **c** to copy the URL to the clipboard, **Tab** to open a masked callback URL paste field, or **Esc** / **Ctrl+C** to cancel. The login state updates immediately when OAuth completes, and a reload or configuration change during sign-in cancels it. Secrets never appear in the draft summary, history or logs.

### Connection lifecycle and execution

Only servers you configure in `mcp.toml` can run. When a live interactive provider session attaches, every enabled server with usable credentials auto-connects in the background (servers missing required env vars, `@stored` values or OAuth sign-in remain `missing credential` / `not signed in` without launching a browser; failed servers are not retried in a loop until their configuration or credential epoch changes or you choose **Reconnect**). Local mode before provider setup stays passive, and CLI `nexi mcp list` and `show` never start servers. Nexi re-reads `mcp.toml` before each provider request, after `/mcp` edits, saves and sign-ins, and at each tool admission, retiring stale sessions and aliases whenever an entry changes, is disabled, loses a credential or is removed. Choosing **Connect** or **Reconnect** in `/mcp` starts discovery immediately with no confirmation prompt.

Admitted MCP tool calls execute automatically with **no per-call approval prompt**, matching Nexi's built-in tools. Before sending `tools/call`, Nexi still validates arguments against the tool's schema, rechecks the live generation and configuration under lock, and revalidates zero-TTL descriptors. An outcome that is unknown after sending, such as a timeout or a lost connection, is reported as such and is never retried automatically.

### MCP tool behavior, `toolbox` and limits

To scale across many servers and hundreds of tools without bloating requests or breaking prompt-cache prefixes, Nexi uses **deferred loading** whenever at least one enabled MCP server is configured:

- **`toolbox` tool.** Instead of dumping every MCP schema into `tools`, Nexi exposes a single `toolbox` function keeping `body["tools"]` fixed across turns. Pass exactly one of `search` (BM25 lexical search returning names and short descriptions, default 5 / max 20 per page with `cursor` pagination), `open` (returns the full input schema for one tool as a tool result, capped at 64 KiB), or `run` (executes a tool directly with `arguments` — no prior `open` required, so compaction never strands a tool), with optional `server` filtering or disambiguation.
- **Name-only menu and on-disk cache.** `toolbox` embeds a compact, sorted, name-only menu of configured servers and their tool names (capped at 32 KiB, with truncation note when exceeded). Discovered tool **names only** (never schemas or secrets) are cached per non-secret server configuration in `mcp-tools/<sha256>.json` beside `mcp.toml` (mode `0600` in a `0700` directory, max 1 MiB and 4096 names).
- **Direct `always_loaded` tools.** Setting `always_loaded = true` on a server (or passing `--always-loaded` to `nexi mcp add`) appends its schemas directly after `toolbox`, sharing a `64 KiB` direct-schema budget; overflow tools remain reachable through `toolbox`.
- **Aliases and freezing.** Readable aliases have the form `mcp__<server>__<tool>` when unambiguous and at most 64 ASCII bytes; otherwise Nexi emits a deterministic hashed fallback `mcp__<server>__<prefix>_<16 lowercase hex digits of SHA-256>`. Aliases stay frozen for the turn, including retries; a newly added or revoked tool takes effect on the next turn, and an old alias is never redirected to a replacement server or tool. Unknown, guessed or malformed aliases are denied. A tool whose descriptor changed since discovery is rejected, and a server's `tools/list_changed` notification refreshes its catalog for the next turn. A tool whose name, schema or headers fall outside the supported subset is excluded with a reason instead of being advertised; `nexi mcp test` prints those reasons.

Calls count toward the 32-call per-round limit and run in order rather than in a parallel read batch. Each accepted call ID gets exactly one result in request order, including skipped, denied, stale and failed calls.

Finished MCP tool calls (`toolbox` and direct `always_loaded` `mcp__*` calls) can be expanded inline like `exec` commands: click the row marked **▸** or press **Ctrl+O** (step through inspectable entries with **Ctrl+U** / **Ctrl+N**), scroll with the mouse wheel or **Page Up** / **Page Down**, and copy pretty-printed **Params** or **Output** with the panel's toolbar buttons or **Ctrl+G** / **Ctrl+R** (the panel shows the resolved call label, failure status and duration, displays `Params` and `Output` sections with ANSI/control stripping on screen, and preserves the original text when copied). Breakdown details are capped at 64 KiB per section and kept strictly in memory (up to 64 recent MCP calls per session) — never written to `chat.jsonl` or session snapshots.

| Limit | Value |
| --- | --- |
| Servers per file | 32 |
| Tools discovered per server | 2048 |
| `tools/list` pages followed | 64 |
| Total tools in catalog | 8192 |
| `toolbox` name-only menu | 32 KiB |
| Direct `always_loaded` / single `open` schema budget | 64 KiB |
| `toolbox` search page / payload | 5 default (20 max) / 16 KiB |
| On-disk tool-name cache per server | 1 MiB / 4096 names |
| Tool arguments | 64 KiB, validated against a JSON Schema subset (including 2-element nullable `type` arrays such as `["string", "null"]`) |
| Returned text per call | 64 KiB, then `[truncated]` |
| Frame / operation size | 1 MiB / 4 MiB |

Results, descriptions and error text from a server are untrusted. Nexi strips terminal escape sequences and control characters, collapses text to one line where it is displayed, replaces known literal secret values with `[redacted]` and truncates at the limits above. Scrubbing matches literal known values only, so it cannot catch a secret the server derives, encodes or returns in another form. An MCP result is never treated as a trusted file revision, but any attempt that may have reached the server advances the workspace revision. The context journal keeps the call ID and `server/tool` provenance under kind `mcp` without storing arguments.

**MCP servers run with your account privileges and your network.** A stdio server is a child process started in its configured `cwd` when set, or otherwise in Nexi's current working directory (falling back to your home directory if unavailable), from a cleared environment, inheriting only `HOME`, `LOGNAME`, `PATH` (filtered to absolute directories without `..`, falling back to `/usr/local/bin:/usr/bin:/bin`), `SHELL`, `TERM` and `USER` (skipping empty, NUL-containing or `()`-prefixed shell-function values) plus the environment bindings you reviewed (which override non-blocked inherited variables and include any value you stored for an `@stored` child). Unrelated variables such as provider API keys are never inherited. If a stdio server closes stdout before responding, the error includes its exit status or signal (when available) plus a bounded, sanitized, redacted tail of its last stderr lines (up to 3 lines / 240 bytes); stderr is never parsed as protocol or forwarded to the transcript. It keeps running until the session ends or the entry is revoked. An HTTP server receives its configured auth credential and extra headers only at the configured endpoint; Nexi never follows redirects or server-provided links, requires HTTPS except on explicit numeric loopback, and refuses hosts that resolve to non-public addresses unless the endpoint itself is loopback. Saved tokens, OAuth tokens, `@stored` headers and literal `headers` values are never printed, never sent to the model, and are scrubbed from server output like other known secrets. Saved credentials live in your OS keyring or your private `0600` credential file: anyone who can read that keyring, read that file or run as your user can use them, and a trusted stdio child receives its stored values as ordinary environment variables. An MCP tool call executes automatically and can change files, spend money or contact other systems. Configure only servers and models you trust.

## Adding a provider

For a compatible local server, add this block to your TOML file and adjust the URL and model IDs.

```toml
[providers.local]
api = "chat-completions"
base_url = "http://127.0.0.1:8080/v1"
models = ["model-a", "model-b"]
```

Start with `--model local/model-a` or change `default_model` at the top of the file. `models` preserves order and can also mix bare IDs with single-line inline tables for short per-model settings (see [Model settings](#model-settings)). Nexi appends `/chat/completions` to `base_url` for `chat-completions` and `/responses` for `responses`. For Bearer authentication, set `api_key_env` to the name of the environment variable holding the key. Use HTTPS for remote servers.

## Skills

Skills add reusable procedures to a session as `name/SKILL.md` files. `SKILL.md` is Markdown with an optional YAML frontmatter block: `description` supplies the summary shown in menus and the model catalog, and `disable-model-invocation: true` makes the skill manual-only.

Nexi scans these locations in order and keeps the first match for duplicate names:

1. `<project>/.nexi-agent/skills/<name>/SKILL.md`, then `<project>/.nexi-agent/<name>/SKILL.md`
2. `<project>/.agents/skills/<name>/SKILL.md`, then `<project>/.agents/<name>/SKILL.md`
3. `~/.nexi-agent/skills/<name>/SKILL.md`
4. `~/.agents/skills/<name>/SKILL.md`
5. `~/.nexi-agent/builtin-skills/<name>/SKILL.md`

A minimal skill looks like this:

```markdown
---
name: release-check
description: Run the repository release checks.
disable-model-invocation: true
---
Run `cargo test` and report any failures.
```

`name` is the conventional matching frontmatter field; discovery keys skills by directory name. `disable-model-invocation: true` makes the skill manual-only: it stays available from slash commands, is hidden from the model catalog, and `load_skill` rejects it. Omit the key or set it to `false` to let the model load it.

Only direct `name/SKILL.md` entries are considered. Discovery skips symbolic links, non-regular files, hard links, empty files, metadata-only files with no instructions, binary or non-UTF-8 content, and files above 64 KiB. Each scanned directory is capped at 4096 entries, discovery returns at most 256 skills, and descriptions are whitespace-normalized and capped at 1024 characters; when metadata has no `description`, the first meaningful body line is used. Skills are discovered at startup, refreshed asynchronously while a `/` prefix is typed or the command menu is open, and checked by an always-on background scan about once per second, so added or removed skills appear without restarting. Chat shows plain `Skill added: /foo` or `Skills removed: /foo, /bar` notices; chat notices include manual-only skills, while model notices cover only model-visible ones. Changes detected by the background scan are batched into one user message containing a single `<skill_catalog_update>` block, delivered at the next model request. That message is retained in conversation history and is not re-added on later requests. Its JSON body lists `added` and `removed` skill names, for example `<skill_catalog_update>\n{"added":["foo"],"removed":[]}\n</skill_catalog_update>`, without slash prefixes, descriptions, instructions or file content. It reports skill availability only and does not load or unload skills automatically; changes never start a turn on their own. The model catalog refreshes at the next safe request boundary (for example the next user turn, never mid-request), and changed files do not reset loaded skill instructions; the loaded cache clears only at compaction.

Type `/name arguments` at the start of a message to invoke a skill, for example `/my-skill fix the failing test`. The skill appears in the `/` menu with its description. Its instructions are loaded once for the context as tagged guidance, while the rest of the message is sent as the prompt; only the first slash token counts, and a skill invocation is an ordinary prompt that enters history and can steer a running turn. If a skill name collides with a built-in command (for example `/name`), Nexi lists it as `/skill:name`: `/skill:name arguments` always selects the skill, while the built-in keeps its direct token. Manual-only skills remain available from slash commands.

Models see every skill except manual-only ones in the `load_skill` catalog and call `load_skill` with `{"name": "<skill>"}` to load instructions on demand. The result is tagged as untrusted skill guidance and includes the skill's base directory so relative paths in the instructions resolve correctly. Within one endpoint/model context, a skill's instructions are inserted at most once: repeated `load_skill` calls and slash invocations return a short cached notice instead of duplicating the text. Compaction clears that cache and drops previously loaded skill bodies, so a skill can be loaded again once after compaction; loaded skill instructions are not carried over the boundary. Provider tool calls reject manual-only skills. `load_skill` is advertised only when at least one model-visible skill exists, while the skill guidance note in the shared instructions is omitted only when no skills are installed at all, so manual-only skills still work through slash invocations.

## Slash commands

Type `/` at the start of a message to open **Commands** above the composer. Keep typing to filter the list. Use ↑ and ↓ to select, Tab to complete, Enter to run, or Esc to close the list without changing the draft. Recognized commands appear in bold green. Arguments keep the terminal text color. Discovered skills also appear here as `/name` or `/skill:name`; see [Skills](#skills).

## Settings (`/config`)

Run `/config` (or `/config <query>` to open pre-filtered) to edit global settings directly in place of the composer while keeping chat history visible above. You can also open `/config` while a reply is streaming. Closing the panel clears the composer draft.

Settings are grouped visually under **Compaction**, **Interface**, **Requests**, and **Subagents**, and stored as flat top-level keys in `config.toml`:

| Setting | TOML key | Default | Notes |
| --- | --- | --- | --- |
| Compaction threshold | `model_auto_compact_threshold_percent` | `75%` | `1`–`95` (optional `%`) of the full context window during and after turns. Empty, `auto`, or `default` resets to 75%. Applies next turn. |
| Auto-compact scope | `model_auto_compact_token_limit_scope` | `Full request` (`total`) | `Full request` (`total`) or `After initial input` (`body_after_prefix`). Applies next turn. |
| Scroll lines | `scroll_lines` | `3 lines` | `1`–`100` rows per mouse wheel step. Applies immediately. |
| Paste collapse lines | `paste_collapse_lines` | `30 lines` | Collapse pastes longer than this many lines; `0`, `off`, or `none` disables line-count collapsing while keeping the 4,000-character limit. Applies immediately. |
| Notifications | `notifications` | `"unfocused"` | Use `"off"` to disable alerts, `"unfocused"` to require a reported loss of focus, or `"always"` to include the active tab. Applies immediately. |
| Request timeout | `request_timeout_secs` | `120s` | Default HTTP timeout in seconds (optional `s`/`sec`/`seconds`); per-model `advanced.request_timeout_secs` overrides it. Applies next turn. |
| Max retries | `max_retries` | `3 retries` | Default retry attempts (`0`, `off`, or `none` disables retries); per-model `advanced.max_retries` overrides it. Applies next turn. |
| Subagent model | `subagent_model` | `Inherit current model` | Model (`provider/model` or a unique bare ID) that `spawn_agent` uses when `model` is omitted. **Enter** opens the `/models` selector itself (same rows, search field, hints, and ✓ on the value in effect) with `Inherit current model` added on top, and **←**/**→** and **Space** cycle that same list. The row takes no typed input; a model ID must be free of whitespace and control characters. An unregistered or disabled model also inherits, and a model whose API key environment variable is missing shows that reason in its detail line. Applies next turn. |
| Subagent effort | `subagent_effort` | `Model default` | Thinking effort new subagents use with the configured `subagent_model`. **Enter** opens the `/effort` selector for the configured model (`Default` plus every level it supports), and **←**/**→** and **Space** cycle them. Each row previews the payload a spawned subagent sends, so `Default` already includes a per-model `effort` override saved for that model. Ignored while no subagent model applies, or when the level is unsupported. Applies next turn. |

Start typing to search settings by name, TOML key, section, description, option, or keyword (or press **/** or **Ctrl+F** to focus the search bar; press **Backspace** or **Ctrl+W** while browsing to edit an active filter). Move with ↑/↓, **PgUp**/**PgDn** (scaled to the visible list height), Home/End, or the mouse wheel/click (the mouse wheel clamps at the top and bottom without wrapping). Press **Enter** in search mode to keep the filter and return to browsing; in browse mode press **Enter** to edit a numeric value (defaults start empty with a placeholder and live preview; customized values pre-fill; empty or `default` resets to default; invalid input keeps the editor open and displays the error in red) or to open the `/models` or `/effort` selector for the Subagent rows — the same picker those commands use, so it searches as you type, applies with **Enter**, and returns to `/config` with **Esc** — **←**/**→** and **Space** to switch an enum value or cycle the Subagent model or effort options, or **Enter** and click the focused row to switch an enum value. Press **Esc** to cancel an edit, clear an active search filter, or close the panel, **Ctrl+C** to clear an active input or selector filter (or exit search/edit when empty, or close when unfiltered; inside a selector it exits Nexi like `/models`), and **Ctrl+D** to exit Nexi. Changes save immediately and atomically to `config.toml` (`0600`), preserving comments, formatting, and other keys, and removing keys reverted to their defaults. Provider and per-model settings stay in `/provider`.

## Provider wizard

Type `/provider` to open the wizard. Choose `Add provider` to set the protocol, name, base URL, authentication, and models. Use `Manage provider` to edit a provider, test its connection, duplicate it, or delete it. The `Delete provider` confirmation defaults to `Cancel`. New providers are written to TOML when you choose `Save provider` and take effect immediately. A save writes only the fields you changed in the wizard, so a setting another session changed in the meantime keeps its saved value, and a `config.toml` that cannot be read or parsed is left untouched instead of being rebuilt.

### Models and metadata

Open `Models` in the provider details to see five actions followed by the registered models.

| Action | Behavior |
| --- | --- |
| `View models` | Browse a read-only list showing the display name or ID, context size when known (`1M`, `200K`, `2,048`), and `IMG` for image input. Unknown fields are omitted. The active model is marked and the footer shows the model count. |
| `Fetch available models` | Fetch `GET {base_url}/models` in the background and search the results. Existing models are marked `Added` and cannot be selected again. The footer shows `{count} selected · {new} new · {existing} existing`. Enter adds selected IDs and metadata. On failure, choose `Retry`, `Edit API key`, `Edit base URL`, `Add manually`, or `Back`. |
| `Add model manually` | Separate IDs with commas or spaces. Empty input, duplicates, and existing IDs trigger a status message and leave the file unchanged. |
| `Remove models` | Select models and confirm `Delete model(s)?`. The default is `Cancel`. Removal also drops any saved `effort` override and updates `default_model` using the same rules as provider deletion. |
| `Refresh metadata` | Select registered models with available server metadata. Enter fills only missing values for `context_window`, `max_input_tokens`, `max_output_tokens`, `input_modalities`, `output_modalities`, and `pricing`. Fields already inherited from a preset are treated as set and stay on the preset instead of being copied onto the model. The status reads `Updated N models` or `No metadata changes`. |

Nexi accepts OpenAI-style `{"data":[{"id": …}]}` responses from `/models` and reads OpenRouter fields including `context_length`, `top_provider.context_length`, `max_context_length`, `pricing.prompt`, `pricing.completion`, `architecture.input_modalities`, and `architecture.output_modalities`. It converts USD per token to USD per million tokens. In `supported_parameters`, `tools` maps to `capabilities.tool_calling` (while `reasoning` leaves `thinking.support` omitted, since `auto` is the default and is pruned on save). Missing fields remain unset and malformed entries are skipped.

### Live configuration updates

Saving in the wizard updates the current session. The composer immediately reflects the model, effort, and context window. The worker receives the updated HTTP client and keeps the conversation history. Disabled models and invalid configurations trigger an error. If the new client fails to initialize, Nexi shows the error in chat and keeps the previous client for retries. Changing the default model affects the next request unless you selected a model with `--model` or `/models`.

## Development

- `src/main.rs`, `src/chat.rs`, and `src/view.rs` handle the terminal, composer, and chat display.
- `src/config.rs` reads TOML and validates provider and model selections.
- `src/session.rs` runs requests on a worker thread.
- `src/llm/context.rs` archives events, indexes evidence and projects each request.
- `src/llm.rs` handles HTTP, message formatting, and image conversion with `Image::from_bytes`.

Run `cargo test` to test the TUI, configuration, and both protocols with a local HTTP server. No API key is required.

## How to verify

The release checks and the manual QA walkthrough live in two versioned procedures, so you do not need any agent tooling to find or run them. They are plain `SKILL.md` documents that a human can follow step by step (no pi required).

- `.agents/skills/nexi-agent-preflight/SKILL.md` — the gate sequence: `cargo fmt -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`, then a release build.
- `.agents/skills/nexi-agent-wizard-qa/SKILL.md` — interactive QA: a scratch `HOME`, a mock OpenAI-compatible server, a tmux pane walk through the wizard, and assertions on the written config.
- `AGENTS.md` — the cross-terminal rules (Kitty/xterm key protocols, tmux, resize handling, terminal restore) that every change must keep working.

## Composer

Press **Enter** to send the entire draft. Use **Shift+Enter** or **Ctrl+J** for a newline. If your terminal sends the same code for Shift+Enter and Enter, use Ctrl+J. Nexi supports the Kitty keyboard protocol and xterm modifyOtherKeys.

Paste multiple lines into the composer and press **Enter** when ready to send. Nexi uses bracketed paste and falls back to detecting bursts of text. Without bracketed paste, a long delay before a line break may cause Nexi to interpret it as Enter.

Pasting more than `paste_collapse_lines` (default 30 lines; `0` disables the line-count check) or 4,000 characters creates a single text attachment such as `[#255 lines]`. Move across it with ← or →. Delete it with **Backspace** from the right or **Delete** from the left. You can insert text and newlines on either side. Chat history shows the compact label. The model receives the full text at the label’s position.

**Ctrl+←** moves to the start of a word and **Ctrl+→** to the end. Navigation crosses line breaks and treats each attachment as one word. If the terminal intercepts these keys, try **Alt+← / →** or **Alt+B / Alt+F**. Alt+B moves a running foreground command to the background instead when one is active.

**Ctrl+Backspace** or **Alt+Backspace** deletes back to the previous word boundary. Use **Ctrl+W** if Ctrl+Backspace and Backspace send the same code. **Ctrl+Delete** or **Alt+Delete** deletes through the next word. Each attachment counts as one word.

Press **Ctrl+Z** to undo or **Ctrl+Y** to redo. **Ctrl+Shift+Z** also works when the terminal distinguishes it from Ctrl+Z. Nexi groups consecutive typing by word. Each paste or **Ctrl+C** draft clear can be undone in one step, restoring attachments and cursor position. Sending clears undo history.

**Ctrl+K** deletes the current logical line, including attachments. Soft wraps remain part of the same line.

In a multiline draft, ↑ and ↓ move between visual lines, including soft wraps. Scroll over the composer or drag its scrollbar to read other lines without moving the cursor. Typing brings the cursor back into view.

↑ and ↓ also walk the global prompt history. Nexi keeps the newest 200 prompts sent from any session or working directory in `~/.nexi-agent/prompt-history.json` (mode `0600`, unencrypted like the session files). Sending a prompt that is already stored moves it to the front instead of repeating it. Every submit reads the file and merges under an exclusive lock on `~/.nexi-agent/prompt-history.lock`, so Nexi processes running side by side add to the same list instead of overwriting each other; a running process picks up the other's prompts on its next submit or restart. On the first visual row ↑ recalls the previous prompt, and on the last row ↓ walks forward again and finally restores the draft you were typing. In a multiline draft the arrows move the cursor between rows first, so keep pressing ↑ until the cursor reaches the first row. While the composer shows a stored prompt the hint reads `↑↓ history 2/200`; **Esc** puts your draft back, and editing a recalled prompt makes it the draft. Only the text that reaches the model is stored: images and pasted attachments stay behind. Slash commands are not added to the list. When there is nothing left to recall, ↑ and ↓ scroll the chat as before.

Click text to position the cursor. Indicators such as `↑ 2 lines` and `↓ 3 lines` count hidden lines above and below the composer, including soft wraps.

| Terminal height in rows | Maximum composer text rows |
| --- | --- |
| 3–5 | 1 |
| 6–11 | 2 |
| 12–19 | 3 |
| 20 or more | 40% of terminal height, rounded down |

The composer grows with the draft. Terminals with 24, 43, and 60 rows allow up to 9, 17, and 24 text rows respectively.

## Copying messages

Consecutive tool calls stay grouped until the next reply starts. The active group stays expanded while the agent thinks. It shows the latest five actions and keeps failures and running tools visible. Click **earlier actions** to show the rest. Completed groups collapse automatically, including when you resume a session. Failures and stopped commands stay visible. Click a group header to expand or collapse it manually.

**Alt+P** and **Alt+N** focus the previous and next activity groups. **Alt+G** toggles the visible group with focus, the visible group you are inspecting, or the latest visible group. **Alt+I** toggles earlier actions in an expanded group. Showing earlier actions keeps the group open as the agent replies or finishes.

Click a completed command or MCP tool call marked **▸** to inspect it inline. Click again to collapse it. Use **⧉** on the row or **⧉ Command** / **⧉ Params** in the expanded toolbar to copy the command or pretty-printed MCP parameters. For `exec`, the panel shows the command when it was shortened and the captured output when present; for MCP (`toolbox` and direct `mcp__*`), it shows the call summary (server/tool, failure marker if any, and duration) plus `Params` and `Output` sections. Use its copy icons to copy either part. Scroll inside the panel with the mouse wheel or Page Up / Page Down. At either end, keep scrolling in the same direction to scroll the chat after a brief pause. Ctrl+Page Up / Ctrl+Page Down still scroll the chat. `exec` command details are saved in the session transcript and can contain sensitive data (older transcripts may only have a summary); MCP breakdown details are capped at 64 KiB per section and kept strictly in memory (up to 64 recent calls per session), never written to `chat.jsonl` or session snapshots.

**Ctrl+O** opens the latest completed command or MCP tool call, or closes the panel. **Ctrl+U** and **Ctrl+N** select the previous and next inspectable entries. While the panel is open, **Ctrl+G** copies the command (or MCP `Params`) and **Ctrl+R** copies its output.

Click **⧉** at the top right of a user message or model reply. For about 1.5 seconds the icon shows **✓** on success or **×** on failure. With the command panel closed, **Ctrl+G** copies the bottommost visible message, even when the terminal is narrower than 16 columns and hides the icons.

Nexi copies the original Markdown and full text attachments. Images remain labels such as `[#image 1]`. Copying requires access to the desktop clipboard where Nexi runs.

## Chat navigation

A scrollbar appears on the right when history exceeds the chat area. The composer stays at the bottom. New replies preserve your reading position while you browse older messages. Send a message or scroll to the bottom to follow new replies.

| Control | Action |
| --- | --- |
| ↑ / ↓ | Browse the prompt history at the draft edges, otherwise scroll one chat row |
| Mouse wheel | Scroll `scroll_lines` rows (default 3) on terminals with SGR mouse support |
| Click or drag the scrollbar | Jump to a position or drag with the left mouse button |
| Home / End | Move to the start or end of the current visual line, including soft wraps |
| Ctrl+Home / Ctrl+End | Move to the start or end of the draft, or chat history if the draft is empty |
| Ctrl+A / Ctrl+E | Move to the start or end of the draft |
| Page Up / Page Down | Page through the composer when it has hidden lines, otherwise page through chat history |
| Ctrl+Page Up / Ctrl+Page Down | Page through chat history even when the composer can scroll |

Hold Shift to select text with the mouse if your terminal supports it.

## Session status

The composer shows the active provider and model, thinking effort, and usage below the `›` input. The draft sits in a padded field with a tint derived from the terminal background when available. The model and usage rows align with the field on the native background. The shortcut hints hide when the draft wraps or contains multiple lines. The model row shows a compact context meter when usage is known and space allows. When a request fails or retries, the usage drops its in-flight counts and restores the previous context reading. Nexi uses configured display names when available. Otherwise it shows the provider key and the final segment of the model ID. `local` means there is no LLM connection. `default` means the provider controls the effort and has not reported its value.

| Indicator | Meaning |
| --- | --- |
| `ctx` | Most recent provider-reported input divided by configured model capacity, capped at 100%, followed by that capacity (`ctx 41.1% / 200K`). Shows `—` when the configured model has a context window and no provider reading yet. After a compaction the reading is an estimate, marked with `~` until the next request reports input. The size uses the same short form as the model list (`1M`, `200K`, `2,048`) and follows the active model when it changes. |
| `↑` / `↓` | Cumulative input and output tokens across all `supervisor` requests in the session (including resubmitted history and the active in-flight request) |
| `tokens` | Cumulative `↑ + ↓` tokens for the session |
| `tok/s` | Latest request’s average output tokens per second from the first to the latest output update. Hidden for streams shorter than 50 ms. |
| `cache` | Share of input tokens served from the provider cache across completed requests |
| `hit` | Share of completed requests with at least one cached input token |

While streaming, `ctx` stays at the last reported input count until the provider supplies a new one. Output and local estimates never increase this percentage. A post-turn compaction replaces the reading with the estimated size of the compacted context immediately, marked with `~` until the next request reports input. Automatic compaction uses its own budget, which includes output and tool results.

The model row shows the context window only while the full model label and effort still fit beside it. On narrow panes `ctx` moves to the usage row, where the window size appears only if it does not displace a token count, rate, or cache reading.

Each tool follow-up, steer, or mail-superseded round starts a new request. `↑`, `↓`, and `tokens` accumulate across turns and compactions, persist across `/resume`, and reset on `/new` or `/clear`. Switching provider, endpoint, protocol, or model resets the context and cache readings while preserving session token totals.

A `~` marks estimates. While waiting for usage, Nexi counts the submitted prompt once and estimates streamed text, reasoning, and tool arguments separately. Each whitespace-delimited span uses one token per four UTF-8 bytes, rounded up across chunk boundaries. Provider counts replace estimates as they arrive. If a completed request omits input usage, Nexi estimates that request from its projected body, including protocol overhead and 1,024 tokens per image. A cumulative total stays marked with `~` if any contributing request used an estimate.

Both cache percentages use completed requests with positive reported input. Missing cache reads count as zero. Invalid counts above the input size are excluded. For example, if one of two equal-sized requests reads half its input from cache and the other reads none, the composer shows `cache 25%` and `hit 50%`. Sessions saved before request counts were tracked start collecting `hit` on their next request.

Nexi abbreviates large counts (for example, `125.4K` for 125,400 tokens) and hides zero cache percentages in the composer. Narrow panes keep the model, effort, context, and total tokens visible when available. Run `/usage` to see the full model, provider, and effort alongside exact token counts and cache details.

Replace `MODEL-ID` with your model ID and adjust the capacity to match your endpoint. Set `reasoning_effort` only for models that support it. Nexi sends the value to the API.

```toml
models = [
  { id = "MODEL-ID", context_window = 128000, reasoning_effort = "medium" },
]
```

## Model settings

`config.toml` uses strict TOML 1.0 (compatible with Python `tomllib` and standard TOML 1.0 tools). Each provider's `models` array preserves insertion order and mixes bare model IDs (`"gpt-4.1"`) with single-line inline tables (`{ id = "gpt-4.1-mini", preset = "gpt-4-1-mini" }`):

- An all-bare `models` array stays on one line up to 120 characters; once it exceeds 120 characters or contains any inline table, it expands to multiple lines with 2-space indentation and trailing commas.
- Entries that fit within 120 characters (including the 2-space indent and trailing comma) stay inline in `models`. Entries that exceed 120 characters remain bare IDs in `models` and overflow to `[providers.<provider>.settings."<model-id>"]` tables emitted in `models` order (not alphabetically).
- Do not combine extra inline keys (such as `preset`, `effort`, or other settings) with a `settings."<model-id>"` table for the same model; specify one or the other.
- Inside `settings."<model-id>"` and expanded `[presets.<name>]` tables, Nexi avoids deeply nested `.thinking`, `.pricing`, or `.advanced` headers. Fixed-schema sub-structs (`thinking`, `capabilities`, `pricing`, `advanced`, `compatibility`) collapse a single key to dotted syntax (such as `thinking.support = "enabled"`), stay inline when the line is 120 characters or shorter, or expand to dotted keys. Free-form maps (`headers`, `extra_params`, `mapping`) keep braces when 120 characters or shorter (such as `advanced.headers = { X-Title = "Nexi Agent" }`) and expand to dotted keys when longer than 120 characters. Provider-level `headers` follow the same rule.

All keys below are optional. Models without settings inherit provider and built-in defaults. See the [full example](../config.example.toml).

| Key | Meaning |
| --- | --- |
| `preset` | Name of a top-level preset in `[presets]` to inherit unset fields from. |
| `display_name` | Label in the model list. Defaults to the model ID. |
| `description` | Short note about the model, excluded from API requests. |
| `enabled` | Set to `false` to hide the model. Omitted means enabled; redundant `enabled = true` is pruned on wizard save unless overriding `enabled = false` from a preset. |
| `api` | Protocol override for this model, either `responses` or `chat-completions`. Defaults to the provider protocol. |
| `context_window` | Total context capacity used for projection and the composer’s `ctx` indicator. |
| `max_input_tokens`, `max_output_tokens` | Input and output limits. Neither may exceed `context_window`. |
| `default_output_tokens` | Output limit sent on every request. Defaults to `auto` and must not exceed `max_output_tokens`. |
| `reasoning_effort` | Legacy effort setting such as `medium`. Still supported. |
| `input_modalities`, `output_modalities` | Lists of `text`, `image`, `audio`, `video`, or `file`. Unspecified by default. |
| `thinking` | Reasoning settings described below. |
| `capabilities` | Set `tool_calling`, `parallel_tool_calls`, `streaming`, `structured_output`, `system_message`, and `prompt_caching` individually to `auto`, `enabled`, or `disabled`. |
| `pricing` | `input_per_million`, `output_per_million`, `cache_read_per_million`, and `cache_write_per_million` in USD per million tokens. Values must be finite and nonnegative. |
| `advanced` | `temperature` (0.0–2.0), `top_p` (0.0–1.0), `max_retries`, `request_timeout_secs` (default 120 seconds), `headers`, `extra_params`, and `compatibility`. |
| `effort` | Saved `/effort` override for this model, kept distinct from `thinking.default_effort` and emitted last. Not allowed inside `[presets]`. |

Model-specific `advanced.headers` override matching provider headers. Nexi merges `advanced.extra_params` into the JSON request body. Custom values override defaults except for the protected fields `messages`, `input`, `model`, `stream`, and `tools`. Nexi treats `tool_choice = "none"` as `"auto"` and keeps `capabilities.tool_calling` as provider metadata only. Chat Completions uses `max_tokens` for the output limit. Responses uses `max_output_tokens` even when `compatibility.max_tokens_field = "enabled"`, because Responses has no `max_tokens` field.

For reasoning models, describe the payload the provider accepts under `thinking`.

```toml
[providers.openai.settings."MODEL-ID"]
thinking.support = "enabled"
thinking.default_effort = "medium"
thinking.efforts = ["minimal", "low", "medium", "high", "xhigh"]
thinking.format = "thinking-budget"
thinking.budget = 4096
thinking.mapping = { low = "low", medium = 4096, high = "omit", xhigh = "unsupported" }
```

Set `format` to `auto` for protocol defaults, `reasoning-effort` for root-level `reasoning_effort`, `reasoning-effort-nested` for `reasoning.effort`, `thinking-budget` for `thinking.budget_tokens`, or `custom:dotted.path` for another field. The `budget` accepts `auto` or a token count. Each `mapping` value may be a string, integer, boolean, `omit` to skip the thinking payload for that effort, or `unsupported`. When `thinking.efforts` is set, every key in `thinking.mapping` must be listed in `thinking.efforts`. Without a `thinking` block, Responses uses `reasoning.effort` and Chat Completions uses root-level `reasoning_effort`.

### Presets

Use the optional top-level `[presets]` table to share common model settings across models and providers without copying fields or applying defaults implicitly to unrelated models.

```toml
[presets]
gpt-4-1-mini = { display_name = "GPT-4.1 mini", context_window = 1047576 }

[providers.openai-chat]
api = "chat-completions"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = [
  { id = "gpt-4.1-mini", preset = "gpt-4-1-mini" },
  "gpt-4.1",
]
```

- Presets are opt-in and flat: a preset cannot reference another preset, and `effort` is not allowed inside a preset.
- Preset keys must be lowercase slugs matching `[a-z0-9-]+` with no leading or trailing dash. Presets up to 120 characters stay inline under `[presets]`; longer presets expand to `[presets.<name>]`. Unused presets remain valid (and are still validated on save).
- When a model sets `preset`, its scalars and lists (`input_modalities`, `output_modalities`, `thinking.efforts`) replace the preset's when set, nested sub-structs merge recursively, and free-form maps (`headers`, `extra_params`, `mapping`) merge by key with the model overriding matching keys.
- In v1, edit presets directly in `config.toml`; the `/provider` wizard has no preset editor yet. Because TOML has no `null`, clearing an inherited field in `/provider` reverts it to the preset value, and removing an inherited key from `headers`, `extra_params`, or `mapping` is a no-op (override it on the model or edit the preset in `config.toml`).

### Pruning, compatibility, and validation

- **Auto-pruning**: When saving from `/provider`, Nexi removes empty sub-tables (and empty model settings entries) unconditionally, and drops `enabled = true` and redundant `auto` values (`thinking.support`, `thinking.format`, `thinking.budget`, `capabilities.*`, and `advanced.compatibility.*`) relative to the model's preset or built-in defaults. Explicit overrides that differ from a preset (such as `enabled = true` over a preset's `enabled = false`, or `thinking.budget = "auto"` over a fixed preset budget) are kept. `capabilities.tool_calling = "auto"` is always kept unpruned so hand-edited pins are not overwritten by metadata refresh.
- **Backward-compatible load and saving**: Legacy files using separate `models` arrays, `settings` tables (including nested `.thinking`, `.capabilities`, `.pricing`, `.advanced` headers), and `[effort_overrides]` continue to load and migrate as entries are saved (orphan `effort_overrides` keys for deleted or unregistered models are dropped on save). Nexi updates existing valid files in place with `toml_edit`, preserving comments and formatting on unchanged sections, using a directory lock and atomic `0600` writes. It does not perform a 3-way merge of concurrent external edits made after `/provider` opened.
- **Validation**: Nexi validates lowercase provider and preset slugs, forbids preset chaining and `effort` inside presets, rejects unknown presets, rejects models that mix inline settings/`effort` with a `settings` table or duplicate `effort` with `[effort_overrides]`, and checks `base_url`, `api_key` and `api_key_env` options, environment variable names, empty or duplicate model IDs, settings for unregistered models, conflicting token limits, allowed efforts, `temperature` and `top_p` ranges, and pricing (for both standalone presets and merged effective model settings). The default model must reference a registered provider and model. Nexi never writes invalid configurations to disk.

## Renderer benchmarks

Run benchmarks in release mode. Each scenario uses 10,000 synthetic messages in a 120 × 40 terminal. Timings cover input processing and in-memory ANSI generation. The benchmark skips terminal output and makes no LLM requests.

```sh
cargo build --release --example render
for scenario in typing long scroll resize; do
    /usr/bin/time -f 'CPU %U + %S s, RSS %M KiB' target/release/examples/render "$scenario"
done
```

`cold` measures the first frame. `steady` gives the average frame time after indexing. The `long` scenario adds a long Unicode message. The `resize` scenario alternates between 119 and 120 columns without changing line wrapping. When a width change affects wrapping, the renderer rebuilds its row index.
