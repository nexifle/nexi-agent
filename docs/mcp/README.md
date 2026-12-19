# Nexi MCP client — implementation contract v1

**Implemented; the verified status is recorded under [implementation status](#implementation-status).** Repository baseline `2b679b1` plus the MCP working tree. This file is the **contract** the implementation was built and checked against, not a user guide: the user-facing reference is the repository [README](../../README.md) with [mcp.example.toml](../../mcp.example.toml). It specifies a **client** exposing MCP tools to the Nexi supervisor, not a server for exporting Nexi tools. Read [wire and security requirements](PROTOCOL.md), the [OAuth profile](OAUTH.md) and the [model-checking record](VERIFICATION.md) together with this file.

Sections A1 and C1–R3 below, together with [PROTOCOL.md](PROTOCOL.md) and the [OAuth profile](OAUTH.md), are the normative requirements. Where the shipped code is narrower than a requirement, or where evidence is missing, the gap is listed under [implementation status](#implementation-status). Nothing else in this file should be read as an observation of behavior; commands shown are contract examples with placeholder paths and hosts.

## Implementation instructions (the briefing this change was built from)

1. Read `AGENTS.md`, check the baseline against the current tree and map each ID below to owners and named tests **before editing**. Requirements marked MUST or described as gates are mandatory. File and type names for new components are suggestions.
2. Keep one configuration store, one command service and one admission policy. No CLI-only validation, second wizard store, provider-specific MCP client or direct model tool for managing servers. Do not activate MCP by default in workspaces.
3. Implement in gate order. Keep unrelated CLI, provider, session and built-in tool behavior unchanged. If a requirement is incompatible with the SDK or codebase, document the conflict and request a decision rather than silently weakening it. Recheck the model when changing its assumptions.
4. At handoff, supply `ID → code → test → result`, commands actually run, terminal coverage and remaining risks. Passing TLC alone cannot establish implementation compliance.

## Architecture findings

| Existing seam | Required integration |
|---|---|
| `src/main.rs::main` opens `SessionDir` before `Session::load` parses arguments in `src/session.rs`, then enters raw mode. | Dispatch first-position `mcp` **before** all three. Accept non-TTY pipes, no provider or `config.toml` required. Keep resume, model, image and help semantics; add help discovery. `src/commands.rs` is a shell-process registry, not the CLI parser. |
| `src/config.rs::resolve_config_path`, `Config::save_edits`, `save_text`; `src/storage.rs::atomic_write` | Reuse pure XDG resolution and review private-write patterns. Do not trigger provider migration, depend on a session's loaded path or assume atomic rename alone serializes writers. |
| `src/chat.rs::Chat::submit`, `src/chat/slash.rs::Registry`, `Chat::slash` | Register `/mcp` once for discovery, highlighting and dispatch. Match the exact first token with arguments; suggestions use the entire draft. Explicitly handle the waiting allowlist. Never send management input as prompts, steers or history. |
| `src/wizard/mod.rs::ComposerPanel`, `src/wizard/components.rs`, `Chat::apply_panel_save`, `src/main.rs::read_input` | Add an exclusive MCP panel using shared key decoding, rendering, bounds, scrolling, deferred Escape, busy and poll paths. Emit a separate MCP-change event; `PanelSave` carries provider `Config` and must not be repurposed as a fake provider update. |
| `Session::start_in`, `Session::spawn`, `Live`, `src/team.rs` | Own one MCP manager per live supervisor session. Attach a handle explicitly to root `Tools`; leave `Tools::new` inert for children, restored agents, tests and standalone completions. No secrets, handles or grants in session snapshots. |
| `src/llm.rs` builds tools via `src/llm/calls.rs::definitions`; `Calls::run` validates batches before `src/llm/tools.rs::Tools::execute`. | Inject immutable function descriptors before API wrapping; intercept only reserved aliases before workspace/team fallback. Route results through existing progress, observations, cancellation and provider message pairing. Do not depend on `rust-agent-tool` accepting dynamic static-lifetime names. |

Flow as implemented: CLI argv or composer intent → typed operation → shared validator/store → immutable snapshot. One manager per live session reconciles the file into generations, owns trust grants, transport clients and the bounded catalog, and publishes a catalog only for the current trusted generation. Provider request → frozen alias map → single-use approval → manager admission → transport → normalized result. Only the manager spawns, sends, invalidates or publishes. It runs a private single-worker Tokio runtime (`nexi-mcp`) with short-lived threads for discovery and close, so no runtime is nested inside the provider runtime and the render loop never waits on network I/O. There is no request queue between UI and manager: the UI thread calls the handle and waits on a bounded approval deadline while the manager mutex is held only for state changes, never across a network wait or a user review.

## C1 — command surface

```text
nexi mcp list
nexi mcp show NAME
nexi mcp add NAME [--disabled] [--env CHILD=SOURCE]... -- PROGRAM [ARG...]
nexi mcp add NAME [--disabled] --url URL (--bearer-env SOURCE | --stored | --oauth [--client-id ID] | --none)
nexi mcp auth NAME (--bearer-env SOURCE | --stored | --oauth [--client-id ID] | --none)
nexi mcp login NAME [--token-stdin] [--child CHILD]
nexi mcp logout NAME
nexi mcp enable NAME
nexi mcp disable NAME
nexi mcp remove NAME
nexi mcp test NAME
nexi mcp --help
```

`--` ends Nexi parsing; preserve each following argument, including empty arguments and flags. Exactly one transport. No shell parsing or expansion. Reject unknown options, repeated scalar options, duplicate mappings and invalid UTF-8 without echoing input. `auth` is HTTP-only and accepts one mutually exclusive mode; `--client-id` applies only to `--oauth`. Use the wizard or file to edit stdio environment bindings, where `@stored` is allowed. No inline token option and no secret in argv: `login` reads a stored token without echo on a terminal or as one line with `--token-stdin`, starts an OAuth browser sign-in, or stores one stdio `@stored` child value. `logout` removes saved credentials for an entry; `remove` removes entries and their saved credentials, and changing an entry's auth kind or client id discards credentials saved for the previous setting. `test` is the only CLI operation that contacts a server; it performs discovery, never a tool call. It requires an eligible entry, including a satisfied sign-in, and explicit operator intent; print the sanitized target before starting. `add` never overwrites. Missing target is an error. Repeating enable/disable is a successful no-op. List sorted by name; show transport, configured state, auth kind and safe health reason, not argv, headers, paths containing credentials or environment values. Distinguish configured from connected. Exit 0 success, 2 usage, 1 other failure; diagnostics to stderr, no escape sequences or prompts in pipes.

```text
nexi mcp add docs --url https://docs.example.org/mcp --bearer-env DOCS_TOKEN
nexi mcp add api --url https://api.example.org/mcp --oauth
nexi mcp add vaulted --url https://vaulted.example.org/mcp --stored
nexi mcp add local --env APP_KEY=@stored -- /opt/bin/docs-mcp --read-only
nexi mcp login vaulted
nexi mcp logout vaulted
nexi mcp disable local
nexi mcp remove docs
```

## C2 — file contract and serialization

Use `resolve_config_path(xdg, home).with_file_name("mcp.toml")`: `$XDG_CONFIG_HOME/nexi-agent/mcp.toml` for a nonempty absolute base, otherwise `~/.config/nexi-agent/mcp.toml`. No project file, session override, implicit import or fallback to the working directory. A missing file is empty; reads do not create it.

```toml
version = 1

[servers.local]
transport = "stdio"
command = "/opt/bin/docs-mcp"
args = ["--read-only"]
env = { APP_KEY = "LOCAL_MCP_KEY" }
enabled = false

[servers.docs]
transport = "http"
url = "https://docs.example.org/mcp"
auth = { kind = "bearer_env", source = "DOCS_TOKEN" }
enabled = true
protocol = "auto"
startup_timeout_ms = 15000
call_timeout_ms = 60000
allow_tools = ["search"]
```

- Nonempty documents require `version = 1`. Names match `[a-z][a-z0-9_-]{0,31}`. Table keys are identities; rename is remove plus add. Require transport and its matching endpoint only. No implicit type coercion, unknown fields, duplicate keys, control characters in identifiers, empty program, malformed URL or mixed transport fields. Reject the whole invalid snapshot and report safe field location; never overwrite malformed or newer data. Core Nexi remains usable.
- Defaults: `enabled = true`, `protocol = "auto"` (also `"2026-07-28"` or `"2025-11-25"`), timeouts as above, each 100–300000 ms, `args = []`, `env = {}`, HTTP `auth = { kind = "none" }`. Environment names match `[A-Za-z_][A-Za-z0-9_]*`. `allow_tools` omitted means all eligible tools; an empty list means none. Match exact original names; reject duplicates. HTTP `auth` is one of `{ kind = "none" }`, `{ kind = "bearer_env", source = NAME }`, `{ kind = "stored" }` or `{ kind = "oauth" }` with an optional `client_id` of 1 to 512 printable ASCII characters without spaces; `source` is valid only on `bearer_env` and `client_id` only on `oauth`. Reject inline credential fields (`token`, `access_token`, `refresh_token`, `secret`, `client_secret`, `password`, `authorization`, `credential`, `api_key`, `value` and similar), issuer or token-endpoint fields, an unknown key, and any kind other than `none` on plain `http://` loopback. A stdio `env` source is a parent variable name or the literal `@stored`; any other value starting with `@` is invalid. The version stays 1: existing files remain valid and are never migrated. Apply [P1–P3](PROTOCOL.md) even to disabled entries except runtime credential resolution.
- Use `toml_edit` to preserve comments, unrelated entries and ordering; validate the result again. Limit file to 1 MiB and 32 entries. Serialize cooperating writers via a private stable sibling lock, not the replaced inode. Under lock reread exact bytes, compare wizard baseline including missing vs present and file identity, reject conflict, patch, sync a unique same-directory private temp, atomically rename, sync parent. Bound lock wait. Refuse unsafe ownership, links, nonregular files and writable-by-others config directory; create private directories/files (0700/0600). Use descriptor-relative safe operations and check the opened object. No truncation in place. On pre-rename failure leave the old file and remove the temp. On post-rename sync failure report uncertain durability and reread, not blind retry.
- Compare before replacement even for manual edits. Editors ignoring locks can race the final rename; do not promise filesystem CAS against them. The model assumes serialized commits and fresh **observed** generations. An unchanged byte-for-byte snapshot alone is not a reusable authorization token.

## A1 — saved credentials, child secrets and sign-in

A credential is resolved at use and is never written to `mcp.toml`, a session snapshot, the journal or the transcript. HTTP entries use an environment reference (`bearer_env`), a saved bearer token (`stored`) or OAuth (`oauth`); a stdio binding may use the literal `@stored` instead of a parent variable name. The OAuth contract, threat model and limits are in [OAUTH.md](OAUTH.md).

- **OS credential store.** Values live only in the OS credential store. On Linux this is the default Secret Service collection, reached through `secret-tool` resolved only in `/usr/bin`, `/usr/local/bin` or `/bin` (regular, root-owned, not group- or other-writable, executable; never `PATH`), started with a clean allowlisted environment (`DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `HOME`, `USER`, `LOGNAME`, `DISPLAY`, `LC_ALL`), the value on standard input only, and item attributes `service=nexi-agent`, `username=<opaque key>` with label `Nexi Agent credential`. On macOS it is a login-keychain generic password item, service `nexi-agent`, account `<opaque key>`. There is no plaintext credential file, no unrelated environment-variable fallback and no test hook in shipped builds. A missing tool, an unreachable or locked service, a 10-second timeout or a non-zero exit fails closed with a safe message; a missing item means no credential, and deletion is idempotent. Values never appear in errors, `Debug` output or logs.
- **Locking and epochs.** Updates take a per-key cross-process lock under the private `~/.nexi-agent/credential-locks` directory (0700; files `sha256(key).lock`, 0600; bounded wait) and write and verify the value under that lock. Credential records are superseded by a monotonic grant epoch stored without secrets in `mcp-auth/state.json` beside `mcp.toml`, so a sign-in or sign-out in any process invalidates an open session (`credentials changed; connect again`) while a refresh rotation does not.
- **Saved HTTP token.** `stored` accepts one bearer token of 1 to 8192 printable ASCII characters without spaces, never in argv. Interactive login reads from `/dev/tty` without echo and restores terminal modes on every path; `--token-stdin` reads exactly one line, stripping a trailing CR/LF and rejecting NUL, a second nonblank line, invalid UTF-8, more than 64 KiB, a blank value or control characters. Without a terminal and without `--token-stdin` it refuses as a usage error. A record is bound to the server name, endpoint and auth profile; a mismatching record is unusable.
- **Saved stdio child value.** Each `@stored` binding stores one child variable per login, bound to the exact server name, child variable, command, argument list and full environment map; editing any of them invalidates it and requires a new login. A single `@stored` child is inferred; several require `--child`. Values must be non-empty, not all whitespace, at most 8192 bytes and free of control characters. Logout removes all stored children for that server, including stale fingerprints from earlier configurations, and advances the per-server revision. Spawn resolves stored values only after admission; a missing, blank or invalid value blocks launch. Resolved values join the redaction set for that server.
- **OAuth.** Discovery, PKCE S256, callback state and issuer validation, dynamic client registration, `resource` binding, refresh rotation and revocation follow [OAUTH.md](OAUTH.md). Tokens live only in the credential store; access tokens refresh automatically, rotation is persisted under the record lock, and logout revokes remotely when an endpoint exists and always deletes locally.
- **Removal and switching.** `remove NAME` purges that entry's saved credentials before deleting the configuration: every indexed HTTP record for that name across endpoints, profiles and client ids (with remote revocation attempted for an OAuth session), or every stored stdio child, the per-server index and the revision marker. When cleanup fails, `remove` exits 1 with a safe error and leaves the entry untouched so it can be retried; removal is never partial. For a stdio entry with no current `@stored` binding, an unavailable credential store does not block removal. `auth NAME` purges only when the auth value actually changes (kind or client id); re-applying the same value keeps credentials, and a purge failure leaves the configuration unchanged. After a purge, re-adding the same entry reports `not signed in` and needs a new login. Manual edits outside Nexi can still strand a record: restore the entry and run `logout`.
- **UI.** `/mcp login NAME` and `/mcp logout NAME` deep-link to the sign-in page or confirmation. Entries that can use saved credentials show their state (`signed in`, `not signed in`, `signed-in token expired`) and the actions **Sign in** or **Sign in again** and **Sign out**. Secrets are entered only in a masked field that renders bullets and never appear in the draft summary, history, logs or artifacts; pasted newlines are dropped. OAuth shows the documented URL fallback with resource, issuer and scopes, and Esc or Ctrl+C cancels promptly. Sign out requires a named confirmation that defaults to Cancel. A reload or configuration change during sign-in cancels and discards the attempt.

## U1 — composer wizard

`/mcp` or `/mcp list` opens a server list with disabled, untrusted, missing credentials, discovering, ready (tool count) and failed states plus **Add server**. `/mcp add [NAME]`, `/mcp edit NAME`, `/mcp auth NAME`, `/mcp login NAME`, `/mcp logout NAME`, `/mcp enable NAME`, `/mcp disable NAME`, `/mcp remove NAME` and `/mcp test NAME` deep-link to the corresponding form, sign-in, or confirmation. `/mcp reload` reconciles disk without granting trust. Only names are accepted as operands; reject extra input, attachments and multiline commands locally. No token, URL or argv pasted into slash syntax. Do not clear unrelated attachments on validation failure.

- Add/edit: Name → Transport → Program and separate argument rows or URL → Environment mappings or Authentication → Enabled, protocol, deadlines and tool filter → Review → Save. Allow backtracking, clear incompatible fields on transport change with confirmation, validate before progressing and again when saving. Display safe differences, including the exact destination and credential **reference**, never resolved values. Never guess quoted argv. Remove and disable require named confirmation; default Cancel. Test uses the committed configuration, not an unsaved draft. Cancel and failed validation make no writes or connections. A conflict retains the draft and offers reload/discard, never force-save.
- Provide keyboard-only navigation, focus and inline English feedback. Esc backs out, Ctrl+C clears the focused draft or exits when empty, Ctrl+D exits, Enter selects/confirms, Ctrl+J remains newline in the normal composer. No auto-confirm from pasted text or buffered keys. Preserve prior composer state on dismissal, excluding the consumed command. Reuse clipping and resize handling. No ANSI execution from untrusted strings.
- While waiting, allow `/mcp` and its exact deep links for inspection and revocation; no management operation becomes a steer. Queue at most one approval view at a time, never steal focus from another panel; timeout or loss of the UI denies it. Ignore late events for closed views. Keep cancellation and terminal restoration available during slow operations. Management works before provider setup.
- Sign-in and sign-out follow [A1](#a1--saved-credentials-child-secrets-and-sign-in): masked entry cells for saved tokens and stored child values, bullet-only rendering, no echo in history or logs, an OAuth page with URL fallback and cancellation, and named confirmation for sign-out that defaults to Cancel.

## R1–R3 — runtime contract

**R1. Reconciliation.** A file entry is configuration, not permission to execute code. Before first use per session, require explicit trust of the reviewed command/argv, directory and mappings or endpoint and auth reference. Do not start on list, save, resume or mere file discovery. Trust can be granted via a separate Connect action in the wizard. CLI `test` grants only that probe. No inherited approval from an earlier session. Reconcile at startup, after local saves, on reload, before each provider request, probe and dispatch, and poll during active work (target ≤1 s). Recheck the file under the cooperating lock at admission. External edits are effective at observation, not retroactively. On change, invalid input, disable, missing credentials, removal, expired catalog or disconnect, atomically retire affected aliases and pending approvals, advance a non-reused generation and cancel affected work. Require fresh trust on configuration changes. An unreadable file revokes all. A missing credential blocks only that server. Discard late completions. Publish only a complete validated catalog for the current trusted generation. No automatic repeated restart loops.

**R2. Calls.** Reserve `mcp__` and map `(server, original tool name)` to a deterministic provider-safe alias, e.g. `mcp__<server>__<first 24 lowercase hex digits of SHA-256(original UTF-8 name)>`. Keep names within 64 ASCII characters. Reject collisions with built-ins or other entries, never overwrite or decode an alias heuristically. Include original provenance in the sanitized description. `Llm::run_turn` builds `body["tools"]` before the request loop. Freeze the exact alias→server, tool, schema, generation mapping for that turn, including retries. Newly available tools appear next turn; revocations deny dispatch immediately even if an old descriptor is still in the prefix. Check the frozen map and live generation again before dispatch; never redirect an old name to a replacement server. Deny unknown aliases and all child-agent calls, including guessed names. Treat every tool as potentially destructive even with read-only annotations. Validate arguments locally, show the exact destination, tool and reviewable arguments, then require a **single-use** approval bound to session, generation, request, call ID, tool and immutable arguments. Deny by default if review is unavailable or incomplete. Atomically consume at send admission, not when queued. No automatic retry of `tools/call` after an ambiguous outcome.

**R3. Completion.** Keep existing validation of complete streamed names, duplicate IDs and the 32-call limit. MCP is a sequential barrier, not a speculative read. Preserve one terminal output per accepted provider call ID in order, including skipped, denied, stale, interrupted, malformed and failed calls. Pair Started/Finished when started. Reject late payloads on revocation, report unknown remote outcome if already sent. Never let a dropped receiver stall the UI. Session stop, replacement, exit and worker failure must release waits and reap owned children. Never replay calls from history. See P3 for result limits.

**Context and display.** `src/llm/context.rs::Observation::capture` otherwise classifies MCP as `unknown`; `Index::record` then collapses unrelated calls. Use a distinct MCP kind and key by server and tool, retain call IDs, and conservatively advance the workspace revision after any attempted remote execution (including ambiguous failure). Never treat an MCP result as a trusted file revision. Account for sorted definitions in prefix cost and cache identity; supervisor and child prefixes may differ. In `target_spec`, streaming previews and activity labels, use sanitized provenance rather than the default `path` argument. Keep secrets out of the journal before ingestion, not only at render time.

## Implementation gates — tests required before claiming completion

| Gate | Minimum evidence |
|---|---|
| C1/C2 | Temp HOME and absolute/relative/empty XDG, no provider, non-TTY CLI help and all verbs, exact argv, no I/O on list, duplicate/missing names, invalid TOML/version, comments preserved, permissions and link refusal, two writers and stale wizard, fault before/after rename. Compare CLI and wizard snapshots. |
| U1 | Exact slash token and completion, waiting and first-run, edit/back/cancel/conflict, split Escape, paste, Unicode, resize, scrolling, busy cancellation and no prompt/history leakage. Exercise CR, CSI-u, modifyOtherKeys, Ctrl+J/C/D and no mouse/no truecolor. Report direct Kitty or Ghostty, xterm or VTE and tmux runs separately from simulated byte streams; list unverified environments. |
| P1–P3 | Use local scripted stdio and HTTP peers, not live credentials. Both revisions and fallback, JSON and SSE, malformed frames, pagination cycles, bad headers, 401/403, redirect refusal, secret canaries, schema limits, timeouts, partial replies, child cleanup and no replay. |
| A1 | An isolated Secret Service (private bus and keyring, scratch `HOME`, no token in the environment) with real processes: store, read from a new process, survive a keyring daemon restart, fail closed without a bus, ignore a decoy environment variable, purge on remove and auth switch, and leak no canary into files or output. Local mock authorization server only: discovery, registration, PKCE, state and issuer checks, refresh rotation, revocation, cancel and timeout. UI sign-in and sign-out flows in tmux/PTY and in-process key variants. |
| R1–R3 | Replay [negative-control traces](VERIFICATION.md), blocked auth, delete/re-add during discovery and approval, late result after stop, alias collision, guessed child call, concurrent built-ins, cancellation/steer mid-batch, session replacement and resume. Run Chat Completions and Responses × streamed and buffered, including fallback descriptions and context compaction. Assert zero unintended sends. |
| Final | Rerun TLC, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`; distinguish baseline failures. Update README/help and ship a non-secret example only when implemented. |

## Implementation status

Recorded at the gate run on 2026-12-19 (Linux, baseline `2b679b1` plus the MCP and auth work). Logs are written to the git-ignored `target/mcp-authqa/`, `target/mcp-qa/` and `target/mcp-journey/` and are not tracked.

| Command or check | Result | Log |
|---|---|---|
| `cargo fmt --check` | exit 0, no diffs | `target/mcp-authqa/gate-fmt.log` |
| `cargo clippy --all-targets -- -D warnings` | exit 0, no warnings | `target/mcp-authqa/gate-clippy.log` |
| `cargo test --all-targets` | exit 0 — 1103 bin tests, 21 `tests/mcp_cli.rs`, 1015 `examples/render`; 0 failed | `target/mcp-authqa/gate-test.log` |
| `cargo build --release` | exit 0 | `target/mcp-authqa/gate-release.log` |
| Isolated Secret Service CLI lifecycle: private bus and gnome-keyring, real `nexi mcp` processes, scratch `HOME`, no token in the environment | 58/58 checks pass | `target/mcp-authqa/lifecycle-run-final.log`, [VERIFICATION.md](VERIFICATION.md#credential-store-integration-record) |
| tmux/PTY wizard flows 01–07, release binary sha256 `f5b92e37…`, including real saved-token sign-in and sign-out against the isolated Secret Service | all seven pass | `target/mcp-authqa/tmux-flows-gate.log` |
| tmux/PTY approval journeys, same release binary, local mock provider and stdio peer | approve path 57/57, default Deny path 39/39 | `target/mcp-authqa/journey-approve.log`, `target/mcp-authqa/journey-deny.log` |
| TLC `Mcp.tla` (`-workers 1`) | last run unchanged: exit 0, 16,395 generated, 2,910 distinct, depth 16 | `target/mcp-qa/gate-tlc.log` |
| TLC `OAuth.tla` | recorded in [OAUTH.md](OAUTH.md#o8--model-checking) | per OAUTH.md |

### Where the code is

| Area | Module | Contract | Unit tests in file |
|---|---|---|---|
| Configuration schema, validation, health, credential references, auth kinds | `src/mcp/store.rs` | C2, P2, A1 | 20 |
| File locking, compare-and-replace, generations | `src/mcp/store/persistence.rs` | C2 | 18 |
| JSON-RPC envelope, revisions, negotiation, pagination, budgets, schema subset, results, aliases, scrubbing | `src/mcp/protocol.rs`, `src/mcp/protocol/` | P1–P3, R2, R3 | 40 |
| stdio transport: spawn, cleared environment, `@stored` resolution, framing, deadlines, child cleanup | `src/mcp/stdio.rs` | P1, P2, A1 | 22 |
| Streamable HTTP transport: address policy, TLS, saved and OAuth tokens at use, JSON/SSE, legacy session | `src/mcp/http.rs` | P1, P2, A1, [OAUTH.md](OAUTH.md) | 40 |
| Per-session manager: reconciliation, trust, catalog, admission, single-use approval | `src/mcp/manager.rs` | R1–R3 | 26 |
| CLI verbs, including `login`, `logout`, `remove` and `auth` purge | `src/mcp/cli.rs`, dispatch in `src/main.rs` | C1, A1 | 32 |
| OS credential store backend, allowlisted `secret-tool`, per-key locks, epochs | `src/mcp/credentials.rs` | A1, P2 | 13 |
| Saved HTTP login, grant epochs, redaction, refresh and revocation glue | `src/mcp/auth.rs` | A1 | 21 |
| Stored stdio child secrets: binding, index, revision, login and purge | `src/mcp/childkey.rs` | A1 | 8 |
| OAuth native public client: discovery, registration, PKCE, callback, refresh rotation, revocation | `src/mcp/oauth.rs`, `src/mcp/oauth/` | [OAUTH.md](OAUTH.md) | 75 |
| Composer panel, sign-in pages, approval view, `/mcp` registration | `src/wizard/mcp.rs`, `src/chat/mcp.rs`, `src/chat/slash.rs` | U1, A1 | 33 + 8 |
| Provider tools, approval, cache hint, journal kind `mcp`, workspace revision | `src/llm/tools.rs`, `src/llm/calls.rs`, `src/llm.rs`, `src/llm/context.rs`, `src/session.rs` | R2, R3 | 18 + 21 + 36 + 35 + 19 in those files |

### What the evidence covers

- **Peers.** Every transport, protocol, manager and provider test runs in-process or against local scripted peers: a fake stdio child and a `127.0.0.1` HTTP server (`tiny_http` in unit tests, `target/mcp-qa/mock/*.py` in the terminal flows). Both revisions and the `auto` fallback, JSON and SSE responses, malformed frames, pagination, `400` fallback, 401/403, redirect refusal, secret canaries, schema and byte budgets, timeouts and child cleanup are exercised there. No live third-party MCP server and no real credential were used.
- **Wizard, real PTY.** tmux with `TERM=xterm-256color`, isolated `HOME`/`XDG_*` per case, `target/release/nexi` sha256 `f5b92e37…`: flows 01–07 pass — `/mcp` list and ordering, deep links, Escape back-out and close, default-Cancel disable and remove confirmations, auth edit selecting `Bearer token from environment` and saving `ALT_TOKEN` after rejecting an invalid name, add stdio through every page with no spawn on save, add HTTP with no network contact and `No authentication`, Ctrl+J newline, Ctrl+C clears then exits, Ctrl+D exit 0, resize with the pane alive, `stty` identical before and after, and no canary in any artifact. `mcp.toml` stays mode 0600 with no temporary leftovers. Flow 07 drives real sign-in and sign-out for a saved token against the isolated Secret Service under the case scratch: the list shows `not signed in`, the actions offer `Sign in` and no `Sign out`, the masked page shows bullets and never the canary, `Signed in to vaulted` appears, the keyring holds one opaque `mcp-auth-<hex>` item, the list then shows `signed in` and the actions offer `Sign in again` and `Sign out`, the sign-out confirmation defaults to Cancel and keeps the record, and a confirmed sign-out removes it and reports `Signed out of vaulted`. Flows 03–05 were updated for the renamed labels introduced by the auth work. The same binary passed both approval journeys against a local mock provider and scripted stdio peer: 57/57 checks on the approve path, 39/39 on the default Deny path.
- **Wizard, byte sequences only.** CR versus CSI-u and modifyOtherKeys (`ESC[13u`, `ESC[27;1;13~`), split Escape, bracketed paste, masked sign-in fields (including terminal key variants), OAuth confirmation and URL-fallback cancellation, approval Deny/Approve keys and expired or replaced approvals, and panel rendering at narrow widths are covered by in-process tests, not by a terminal emulator.
- **Credential store, real processes.** The isolated Secret Service run in [VERIFICATION.md](VERIFICATION.md#credential-store-integration-record) exercises the shipped CLI across separate processes with no token environment variable: stored login, visibility from a new process, survival of a keyring daemon restart, fail-closed behavior without a bus and with a decoy `DOCS_TOKEN` variable, blocked `test`, stdio `@stored` login and logout, purge on `remove` and auth switch, private lock permissions, and no canary in scratch files or output. OAuth discovery, registration, PKCE, callback checks, refresh rotation, revocation, cancel and timeout run against local loopback authorization-server mocks only.
- **Provider side.** The `llm` and `session` tests assert the frozen descriptor and provenance on Chat Completions and Responses, the sequential MCP barrier with one output per call ID, the 32-call limit counting MCP calls, an interrupted batch still answering every call ID, denial without a send for a blocked or stale catalog and for aliases that appear after the turn froze, a reserved alias never falling back to team tools, the `mcp` journal kind keeping call IDs without arguments, and the `nexi-v1-mcp-<16 hex>` cache hint. Buffered (non-streamed) MCP turns and cancellation or steer in the middle of a dispatched MCP call have no dedicated MCP test.

### What is not established

- **Not a line-by-line conformance audit.** The gates above show the listed behavior passing. A MUST in A1, C1–R3 or [OAUTH.md](OAUTH.md) that no test above exercises is unverified, and this page does not claim it.
- **No direct emulator runs.** Nothing here was run in Ghostty, Kitty, xterm, VTE or another emulator directly. All PTY evidence is tmux plus in-process byte replay; replaying bytes in tmux does not establish compatibility with the emulator that produced them.
- **One approval journey, not every approval path.** The tmux evidence covers one approved call and the default Deny path against a local mock provider and stdio peer. Expired windows, replaced or revoked requests, navigation between Deny and Approve, and narrow-width rendering of the overlay are covered only by in-process tests.
- **Model checking is design evidence.** [VERIFICATION.md](VERIFICATION.md) bounds the abstract machine for one logical server and does not verify the Rust implementation, wall-clock deadlines, remote termination or byte-level protocol behavior; [OAUTH.md](OAUTH.md#o8--model-checking) does the same for the credential record. `Mcp.tla` was last run unchanged earlier in this change, not rerun at this gate.
- **Out of scope by decision.** Resources, prompts, roots, sampling, elicitation, tasks, subscriptions, custom transports and standalone legacy HTTP+SSE are not implemented. OAuth follows the exclusions in [OAUTH.md](OAUTH.md): no device authorization grant, no confidential clients or client secrets, no OIDC `id_token` login, no scope consent UI beyond the browser, no proxy support, no redirects, no non-HTTPS remote endpoints and no automatic step-up.
- **Platform and network coverage for credentials.** The credential store was exercised only on Linux with gnome-keyring and `secret-tool`; the macOS keychain backend, KWallet, a locked keyring, a store that hits the 10-second timeout and the browser opener were not run. OAuth was tested against local mock authorization servers only: production endpoints are HTTPS-only, so a plain-HTTP loopback mock cannot drive the shipped CLI end to end, and no real authorization server or account was used.
- **Secrets.** Redaction matches known literal values only (P2); it cannot catch a secret a server derives, encodes or returns in another form.
- **Reviewer checklist for the next change.** If the profile, limits, approval policy or the TLA abstraction changes, update this section with fresh command output rather than editing the claims.
