---
name: nexi-agent-wizard-qa
description: End-to-end QA of the nexi-agent /provider wizard in this repo: scratch HOME, mock OpenAI-compatible server with request-body capture, real pty key sequences for the add and manage pages, and assertions on the written config.toml (mode 0600, no .tmp, new schema fields) plus reload. Use before reporting a wizard/config behaviour QA_passed, or when reproducing a wizard save, fetch, or request-wiring bug.
---

# nexi-agent wizard QA

Drives the **release binary** through the real wizard on a throwaway `HOME` and
proves three things unit tests cannot: the frames a human sees, the request
body that reaches the wire, and the file that ends up on disk (mode, schema,
no temp leftovers).

Prerequisites: `target/release/nexi` built from the tree under test (see the
sibling skill `nexi-agent-preflight`), `python3`, `tmux`. Encodes the
cross-terminal rules from `AGENTS.md`: plain-terminal keys must keep working,
the wizard must leave the chat history untouched, and the terminal must be
restored on exit.

## Redact

The scratch config holds a **synthetic** key. Still treat it as real: quote it
as `<REDACTED>` in every artifact, and never paste a frame or a request log
before checking that the token is not in it. `mock_openai.py` masks
`Authorization` as `Bearer <REDACTED>` in its own log.

## Step 0: anchors and scratch environment

```sh
REPO_ROOT="${REPO_ROOT:-$(git rev-parse --show-toplevel)}"
cd "$REPO_ROOT"
SKILL_DIR="$REPO_ROOT/.agents/skills/nexi-agent-wizard-qa"
QA=$(mktemp -d "${TMPDIR:-/tmp}/nexi-qa.XXXXXX")
export NEXI_QA_HOME="$QA/home"
export NEXI_QA_DIR="$QA/out"
export NEXI_QA_KEY="sk-qa-scratch-synthetic-key"
export NEXI_BIN="$REPO_ROOT/target/release/nexi"
mkdir -p "$NEXI_QA_HOME" "$NEXI_QA_DIR"
export NEXI_QA_SOCKET="nexi-qa-$$"
echo "QA=$QA"
```

From a neutral shell, set the anchor first:
`export REPO_ROOT=/path/to/nexi-agent`.

`HOME` moves every path the app touches: the config
(`$XDG_CONFIG_HOME/nexi-agent/config.toml`, default
`$HOME/.config/nexi-agent/config.toml`), the session/image folder
(`$HOME/.nexi-agent/sessions/…`). The `XDG_*` variables are set by
`run-app.sh` so nothing leaks into the real user profile either.

## Step 1: mock server (127.0.0.1 only)

```sh
mkdir -p "$QA/mock"
rm -f "$QA/mock/port"
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mock" &
MOCK_PID=$!
for _ in $(seq 50); do [ -s "$QA/mock/port" ] && break; sleep 0.1; done
PORT=$(cat "$QA/mock/port")
BASE="http://127.0.0.1:$PORT/v1"
echo "mock on $BASE"
```

`rm -f "$QA/mock/port"` matters: the readiness loop must not read the port of
an earlier run, or the app will be pointed at a dead port and the smoke fails
with `error sending request for url (...)`.

Expected: `mock on http://127.0.0.1:<n>/v1`, with `<n>` matching `PORT=<n>` in
the server's stdout.

Stop it with `kill "$MOCK_PID"`; never leave it running.

## Step 2: add a provider through the wizard (flow A)

```sh
D="$SKILL_DIR/scripts/wizard-drive.sh"
$D start
$D wait "›" 15            # composer is up
$D type "/provider"; $D submit
$D wait "Providers" 10
$D submit                 # Add provider -> Select API protocol
$D wait "Select API protocol"
$D submit                 # row 0: OpenAI Chat Completions -> 2/6 Name
$D wait "2/6"
$D type "QA Mock Provider"; $D submit
$D wait "3/6"
$D type "$BASE"; $D submit
$D wait "4/6"
$D submit                 # Authentication, row 0: API key
$D wait "API key"
$D type "$NEXI_QA_KEY"; $D submit
$D wait "5/6"
$D submit                 # Add models, row 0: Fetch available models
$D wait "available" 15
$D send Space             # toggle the first model row
$D submit                 # add selection -> 6/6 review
$D wait "6/6"
$D frame "$QA/frame-review.txt"
$D submit                 # Save provider -> wizard closes
```

Frames that prove it worked (`$D frame` at each `wait`):

```
  Providers

  › Add provider

  ↑↓ select    enter continue    esc close
```

```
  Providers / Add / Models                                                                   5/6

  › Search models…
  › ○ mock-model-1                                                                            8K
    ○ mock-model-2                                                                            4K

  0 selected · 2 available

  space toggle    enter add    esc back
```

```
  Providers / Add                                                                            6/6

  QA Mock Provider
  OpenAI Chat Completions
  http://127.0.0.1:<port>/v1
  API key                                                                             Configured
  Models                                                                                       1

  › Save provider
    Edit configuration
    Discard

  enter confirm    esc back
```

**Never** use `$D send Enter` right after `type`: nexi's paste heuristic
coalesces the text burst with the CR, so the CR becomes a newline in the draft
and nothing is submitted. `submit` sends `C-m` as its own keystroke.

## Step 3: assert the file the wizard wrote

```sh
CONFIG="$NEXI_QA_HOME/.config/nexi-agent/config.toml"
"$SKILL_DIR/scripts/check-config.sh" "$CONFIG" \
  'default_model = "qa-mock-provider/mock-model-1"'
cat "$CONFIG"
if grep -qF "$NEXI_QA_KEY" "$QA"/frame-*.txt; then echo "KEY_IN_FRAMES"; else echo "KEY_NOT_IN_FRAMES"; fi
grep -F 'authorization: Bearer <REDACTED>' "$QA/mock/requests.log"
```

Expected:

```
PASS mode 600
PASS no .tmp leftovers
PASS field: default_model = "qa-mock-provider/mock-model-1"
CONFIG_OK
```

and a config shaped like:

```toml
default_model = "qa-mock-provider/mock-model-1"

[providers.qa-mock-provider]
name = "QA Mock Provider"
api = "chat-completions"
base_url = "http://127.0.0.1:<port>/v1"
api_key = "sk-qa-scratch-<REDACTED>"
models = ["mock-model-1"]
```

`KEY_NOT_IN_FRAMES` and one `authorization: Bearer <REDACTED>` line for the
`/v1/models` request prove the key is used but never rendered. The server
writes `$QA/mock/requests.log` (method, path, headers with
`Bearer <REDACTED>`, raw body) and `$QA/mock/bodies.jsonl` (one raw JSON body
per line).

## Step 4: seed a full-schema config and reload (flow B)

The wizard only writes the fields it edits, so seed a config that carries
every `ModelSettings` field, then prove the binary accepts it:

```sh
"$SKILL_DIR/scripts/seed-config.sh" "$CONFIG" "$BASE"
"$SKILL_DIR/scripts/check-config.sh" "$CONFIG" \
  'default_output_tokens = 512' 'high = 2048' 'flag = true' 'temperature = 0.7'
```

Expected: `seeded <path>` then four `PASS` lines and `CONFIG_OK`.

Reload and use it — this is also the request-wiring assertion:

```sh
$D stop
$D start
$D wait "›" 15
$D frame "$QA/frame-reloaded.txt"
$D type "hello mock"; $D submit
$D wait "MOCK_REPLY_OK" 20
$D frame "$QA/frame-reply.txt"
```

Expected startup frame: the session line shows the model and effort from the
seeded config (`qa-mock/mock-model-2 · thinking high`). Expected reply frame:
the prompt and `MOCK_REPLY_OK`.

## Step 5: assert the wire contract

```sh
grep -F '"thinking":{"budget_tokens":2048}' "$QA/mock/bodies.jsonl"
grep -F '"max_tokens":512' "$QA/mock/bodies.jsonl"
grep -F '"flag":true' "$QA/mock/bodies.jsonl"
grep -F '"temperature":0.7' "$QA/mock/bodies.jsonl"
```

Expected (one line per grep, all from the same compact JSON body):

| assertion | why it matters |
| --- | --- |
| `thinking.budget_tokens = 2048` | `thinking.format = "thinking-budget"` + `mapping.high = 2048` |
| `max_tokens = 512` | `default_output_tokens` wins over `max_output_tokens = 4096` |
| `flag: true` | `advanced.extra_params` merged at the body root |
| `temperature: 0.7` | `advanced.temperature` reached the request |

Both greps read the same line of `bodies.jsonl`; the whole body it contains is
(verbatim, redacted nothing — it holds no secret):

```json
{"flag":true,"max_tokens":512,"messages":[{"content":"hello mock","role":"user"}],"model":"mock-model-2","temperature":0.7,"thinking":{"budget_tokens":2048}}
```

Pretty-print the whole body when a grep fails:

```sh
python3 -c 'import json,sys; print(json.dumps(json.loads(open(sys.argv[1]).read().splitlines()[-1]), indent=2, sort_keys=True))' \
  "$QA/mock/bodies.jsonl"
```

## Step 6: round-trip through the app's own save path (flow C)

The strongest schema check: edit one field in the wizard and prove the app's
re-serialisation preserves every other new field.

```sh
$D stop
$D start
$D wait "›" 15
$D type "/provider"; $D submit
$D wait "Providers" 10
$D send Down              # Manage provider
$D submit
$D wait "Providers / Manage" 10
$D submit                 # open the first provider
$D wait "Providers / QA Mock Provider" 10
$D submit                 # row 0: Name
$D wait "Provider name" 10
$D type " X"
$D submit                 # save: writes the whole config again
$D send Escape Escape Escape   # detail -> manage -> root -> close wizard
```

Assert the new fields survived and the write stayed private:

```sh
"$SKILL_DIR/scripts/check-config.sh" "$CONFIG" \
  'name = "QA Mock Provider X"' \
  'display_name = "Mock Two"' \
  'context_window = 8192' \
  'max_input_tokens = 4096' \
  'max_output_tokens = 4096' \
  'default_output_tokens = 512' \
  'input_modalities = ["text", "image"]' \
  'output_modalities = ["text"]' \
  'input_per_million = 1.5' \
  'support = "enabled"' \
  'default_effort = "high"' \
  'format = "thinking-budget"' \
  'high = 2048' \
  'tool_calling = "enabled"' \
  'temperature = 0.7' \
  'flag = true'
```

Expected: sixteen `PASS field:` lines, `PASS mode 600`, `PASS no .tmp
leftovers`, `CONFIG_OK`. Only key order may change — the app writes scalars
before sub-tables.

If a field is missing, the loss is real: the wizard re-serialises the whole
`Config`, so a missing field means the schema dropped it, not that the edit
removed it.

## Step 7: keybinding and terminal hygiene (AGENTS.md)

In the same session (wizard closed, draft restored to `/provider`):

```sh
$D type " plus more"
$D frame "$QA/frame-draft.txt"        # draft shows the restored text + typed text
$D send C-c                           # clears the draft, app stays alive
$D frame "$QA/frame-cleared.txt"
$D send C-c                           # empty draft -> exit
$D status                             # 0
$D stty                               # STTY_IDENTICAL: termios restored
```

Expected: after the first `C-c` the composer is empty and the process is still
running (`$D status` fails with `still running`); after the second `C-c` the
frame is gone, `exit.txt` holds `0`, and `stty` reports the pty state it
started with.

Newline without Enter, and Ctrl+D, on a fresh session:

```sh
$D start
$D wait "›" 15
$D type "line one"; $D send C-j; $D type "line two"
$D frame "$QA/frame-newline.txt"      # both lines visible, nothing submitted
$D send C-d
$D status                             # 0
$D stty                               # STTY_IDENTICAL
```

Expected composer (two lines, the second aligned under the first, nothing
sent):

```
 › line one
   line two
```

## Step 8: cleanup

```sh
$D stop
kill "$MOCK_PID" 2>/dev/null || true
tmux -L "$NEXI_QA_SOCKET" ls 2>/dev/null || echo "no stray sessions"
git status --short                    # no new files in the repo
rm -rf "$QA"
```

Expected: `no stray sessions`, and `git status --short` identical to the
snapshot taken before step 0.

## What this does and does not prove

| proven directly | only simulated |
| --- | --- |
| release binary, real pty, real HTTP on 127.0.0.1 | a real provider API (no TLS, no timeouts) |
| the exact frames a plain xterm-style terminal gets | Ghostty/Kitty/VTE behaviour for the kitty `>1u` / `modifyOtherKeys` / mouse sequences it emits |
| config write path, mode 0600, atomic temp-then-rename | non-Linux path resolution (only `$HOME` was moved) |
| request body and headers as sent | retries, streaming, cancellation races |

Report directly-verified, simulated and unverified separately. tmux byte tests
do **not** prove a real emulator; say so instead of implying coverage.

## Troubleshooting

| symptom | cause | fix |
| --- | --- | --- |
| fetch page stuck on `Fetching…` | mock not listening, or wrong base URL | `cat "$QA/mock/requests.log"`, `cat "$QA/mock/port"` |
| `5/6` page shows `Add manually` list | fetch failed | check `authorization:` line and the base URL trailing `/v1` |
| Enter appears to do nothing | paste coalescing | always `submit`, never `send Enter` after `type` |
| `timeout waiting for ...` | wrong page reached | `$D frame` and compare with the frames above |
| config written with mode 644 | `write_atomic` regression | block the release; this is a security finding |
| `.tmp` file left behind | crash mid-save, or a failed rename | rerun flow A on a clean scratch HOME; if it repeats, block |
