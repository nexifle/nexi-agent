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

Keep the fixture short: the sibling `nexi-agent-preflight` greps tracked files
for `sk-[A-Za-z0-9_-]{20,}`, so a fixture of 20+ characters **after** `sk-`
makes that gate fail with a false positive (a longer earlier fixture did).
`sk-qa-scratch-fixture` is 18 characters and stays clean; never quote a
longer sample value in this file or in an artifact.

## Step 0: anchors and scratch environment

```sh
REPO_ROOT="${REPO_ROOT:-$(git rev-parse --show-toplevel)}"
cd "$REPO_ROOT"
SKILL_DIR="$REPO_ROOT/.agents/skills/nexi-agent-wizard-qa"
QA=$(mktemp -d "${TMPDIR:-/tmp}/nexi-qa.XXXXXX")
export NEXI_QA_HOME="$QA/home"
export NEXI_QA_DIR="$QA/out"
export NEXI_QA_KEY="sk-qa-scratch-fixture"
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
`run-app.sh` so nothing leaks into the real user profile either;
`NEXI_QA_XDG_CONFIG_HOME` overrides `$XDG_CONFIG_HOME` (step 8d).
`seed-config.sh` and `check-config.sh` take the config path as their first
argument, so they follow the XDG move without hard-coded `$HOME` paths.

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
api_key = "sk-qa-<REDACTED>"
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

## Step 8: startup paths, XDG and narrow terminals

Five checks the wizard pages never reach. Each one uses its own scratch
`HOME`; none of them writes into the `$QA` tree from step 0. Set
`export D="$SKILL_DIR/scripts/wizard-drive.sh"` and re-export
`NEXI_QA_HOME`/`NEXI_QA_DIR` per block.

### (a) degraded local mode

A config that resolves to no model must open instead of failing:

```sh
LO=$(mktemp -d)
mkdir -p "$LO/home/.config/nexi-agent"
printf 'default_model = ""\n\n[providers.local-demo]\nname = "Local Demo"\napi = "chat-completions"\nbase_url = "http://127.0.0.1:9/v1"\nmodels = []\n' \
  >"$LO/home/.config/nexi-agent/config.toml"
chmod 600 "$LO/home/.config/nexi-agent/config.toml"
sha256sum "$LO/home/.config/nexi-agent/config.toml" >"$LO/sha.txt"
export NEXI_QA_HOME="$LO/home" NEXI_QA_DIR="$LO/out"
$D start; $D wait "›" 15; $D frame "$LO/frame.txt"
```

Expected: the footer starts with `local`, and exactly one hint line is shown:

```
 › No model configured — run /provider to add one

  local                                                           <home>/work
```

`/provider` still opens, Ctrl+D still exits, and nothing was rewritten:

```sh
$D type "/provider"; $D submit; $D wait "Providers" 10
$D send C-d            # swallowed while the wizard owns the keyboard
$D status              # still running -> exit 1
$D send Escape
$D send C-d            # 0
$D stty                # STTY_IDENTICAL
sha256sum -c "$LO/sha.txt"   # OK: a start plus a wizard visit never writes
$D stop
```

The wizard swallowing `C-c`/`C-d` is deliberate (it owns every key while open);
record it instead of treating it as a lost keybinding — the chat view still
exits on `C-d` (step 7).

### (b) a legacy `~/.local/nexi-agent/config.toml` is migrated once

```sh
LG=$(mktemp -d); mkdir -p "$LG/home/.local/nexi-agent"
printf 'default_model = "legacy-demo/legacy-model"\n\n[providers.legacy-demo]\nname = "Legacy Demo"\napi = "chat-completions"\nbase_url = "http://127.0.0.1:9/v1"\nmodels = ["legacy-model"]\n' \
  >"$LG/home/.local/nexi-agent/config.toml"
chmod 644 "$LG/home/.local/nexi-agent/config.toml"   # hand-written, not 0600
sha256sum "$LG/home/.local/nexi-agent/config.toml" >"$LG/legacy-sha.txt"
export NEXI_QA_HOME="$LG/home" NEXI_QA_DIR="$LG/out"
$D start; $D wait "›" 15; $D frame "$LG/frame.txt"; $D send C-d; $D status
find "$LG/home" -maxdepth 3 -name config.toml -printf '%p %m\n'
sha256sum "$LG/home/.config/nexi-agent/config.toml"
test -e "$LG/home/.local/nexi-agent/config.toml" && echo LEGACY_STILL_PRESENT \
  || echo LEGACY_GONE
$D stop
```

Expected: the session line resolves the legacy model
(`legacy-demo/legacy-model · thinking default`), the only config is
`$HOME/.config/nexi-agent/config.toml` with mode `600`, its sha256 equals the
legacy sha (byte-identical move, only the mode is tightened), and
`LEGACY_GONE`.

### (c) a misspelt `--model` is a hard error, never silent local mode

```sh
export NEXI_QA_HOME="$LG/home" NEXI_QA_DIR="$LG/out-model"
$D start --model nope/nothing; sleep 1; $D status      # 1
$D stop
HOME="$LG/home" XDG_CONFIG_HOME="$LG/home/.config" \
  script -qec "./target/release/nexi --model nope/nothing" /dev/null
```

Expected: exit `1` and, on a real tty,
`Error: --model harus menunjuk provider/model yang terdaftar` /
`Provider tidak dikenal: nope`. The Indonesian wording is the crate's existing
CLI error style; wizard-page strings stay English.

### (d) `XDG_CONFIG_HOME` is honoured, not hard-coded to `$HOME/.config`

Without this check every earlier step still passes if the code ignored the
variable, because `run-app.sh` happens to point it at `$HOME/.config`.

```sh
XG=$(mktemp -d); mkdir -p "$XG/home/xdg-alt/nexi-agent" "$XG/home/.config/nexi-agent"
printf 'default_model = "xdg-alt/from-xdg"\n\n[providers.xdg-alt]\napi = "chat-completions"\nbase_url = "http://127.0.0.1:9/v1"\nmodels = ["from-xdg"]\n' \
  >"$XG/home/xdg-alt/nexi-agent/config.toml"
printf 'default_model = "decoy/from-home"\n\n[providers.decoy]\napi = "chat-completions"\nbase_url = "http://127.0.0.1:9/v1"\nmodels = ["from-home"]\n' \
  >"$XG/home/.config/nexi-agent/config.toml"      # decoy
chmod 600 "$XG/home/xdg-alt/nexi-agent/config.toml" "$XG/home/.config/nexi-agent/config.toml"
export NEXI_QA_HOME="$XG/home" NEXI_QA_DIR="$XG/out"
export NEXI_QA_XDG_CONFIG_HOME="$XG/home/xdg-alt"
$D start; $D wait "›" 15; $D frame "$XG/frame.txt"; $D send C-d; $D status
unset NEXI_QA_XDG_CONFIG_HOME; $D stop
```

Expected: the footer shows `xdg-alt/from-xdg` (so the alt path won), never
`decoy/from-home`, and no `.tmp` appears under either directory.

### (e) narrow terminals at a page with muted notes

Resize rather than restart, so the same list is repainted at every width:

```sh
export NEXI_QA_HOME="$XG/home" NEXI_QA_DIR="$XG/out"   # any home will do
$D start; ... walk to a page that shows muted notes (e.g. Thinking / Mapping:
seven rows reading `…Unsupported…`) ...
for cols in 15 8 5 100; do
  $D resize "${cols}x30"
  tmux -L "$NEXI_QA_SOCKET" display-message -p -t app \
    '#{pane_dead} #{pane_width} #{pane_height}'
  $D frame "$XG/frame-w$cols.txt"
  grep -ci panic "$XG/frame-w$cols.txt" || true
done
```

Expected per width: `0 <cols> 30` (`pane_dead=0`, the app never dies), no
`panic` match, and every line truncated with a single `…`. Below 8 columns the
composer deliberately renders nothing: `view.rs` returns as soon as
`cols < 8 || rows < 3`, so an empty 5-column frame is the documented guard, not
a crash. Restore `100x30` and confirm the page is intact before exiting.

## Step 9: the model detail family (B2)

The group editors are pure list pages, so drive them by row index. The detail
list is fixed:

```
0 Display name   1 Model ID      2 API protocol   3 Enabled    4 Description
5 Token limits   6 Thinking      7 Modalities     8 Capabilities   9 Pricing
10 Advanced     11 Set as default 12 Duplicate model 13 Delete model
```

Reach a detail page from a config that has a provider and at least one model:

```sh
$D start; $D wait "›" 15
$D type "/provider"; $D submit; $D wait "Providers" 10
$D send Down; $D submit; $D wait "Providers / Manage" 10
$D submit; $D wait "Test connection" 10       # first provider's detail page
$D send Down Down Down Down Down; $D submit      # row 5 = Models
$D wait "View models" 10; $D submit              # first model -> detail
$D wait "Token limits" 10; $D frame "$QA/frame-detail.txt"
```

Expected breadcrumb `Providers / <provider name> / <model id>` with the rows
above; `Esc` returns to `View models` and the cursor returns to the row the
sub-page was opened from. Every group below saves on `Enter` and writes the
file immediately — `cat "$CONFIG"` after each one.

| group | keys from the detail page | frame you must see | TOML it writes |
| --- | --- | --- | --- |
| Token limits | `Down`×5 `Enter`, then `Enter` `type 200k` `submit`, `Down Down` `Enter` `type 128k` `submit`, `Down` `Enter` `type 16k` `submit` | `204,800` / `131,072` / `16,384`, status `… saved` | `context_window = 204800`, `max_output_tokens = 131072`, `default_output_tokens = 16384` |
| Thinking | `Down`×6 `Enter`, `Enter` (Auto→Enabled), `Down` `Enter` `Down`×5 `Enter` (High), `Down` `Enter` `Down`×4 `Space` `submit` (efforts), `Down` `Enter` `Enter` `type 4096` `submit` (mapping), `Down` `Enter` `Down`×3 `Enter` (Thinking budget) | `Thinking support Enabled`, `Default effort High`, `Supported efforts 1`, `High 4096`, `Request format Thinking budget` | `support = "enabled"`, `default_effort = "high"`, `efforts = ["high"]`, `format = "thinking-budget"`, `[….thinking.mapping] high = 4096` |
| Modalities | `Down`×7 `Enter`, `Space` `Down` `Space`, `submit` | `Input` section with `Text`+`Image` checked, `Output` empty | `input_modalities = ["text", "image"]` and **no** `output_modalities` (an empty section is `None`, not `[]`) |
| Pricing | `Down`×9 `Enter`, `Enter` `type $2.00` `submit` | title `Cost per 1M tokens · USD`, `Input $2.00` | `input_per_million = 2.0` |
| Advanced | `Down`×10 `Enter`, `Enter` `type 0.7` `submit`, `Down`×4 `Enter` `Enter` `type X-QA-Header` `submit` `type qa-value` `submit` | `Temperature 0.7`, `Custom headers 1`, header row `X-QA-Header … qa-value` | `[….advanced] temperature = 0.7` and `[….advanced.headers] X-QA-Header = "qa-value"` |
| Capabilities | `Down`×8 `Enter`, `Enter` | `Tool calling Enabled` | `[….capabilities] tool_calling = "enabled"` |

A rejected cross-field edit must leave the file byte-identical — prove it with
a hash, never by eyeball:

```sh
sha256sum "$CONFIG" >"$QA/sha-before.txt"
# cursor on `Default output limit`, enter 999k (> Max output tokens)
$D submit; $D type 999k; $D submit; $D frame "$QA/frame-rejected.txt"
sha256sum -c "$QA/sha-before.txt"     # OK
find "$(dirname "$CONFIG")" -maxdepth 1 -name '*.tmp' -print   # nothing
```

Expected status (English, truncated to the line width):
`provider 'qa-mock' model 'mock-model-1': default_output_tokens must not exceed max_output_tok…`
and the row still shows the old value.

`Duplicate model` (row 12) appends `-copy`, then `-copy-2`, … to `models` and
copies the whole settings table; `Set as default` (row 11) rewrites
`default_model`; `Delete model` (row 13) opens a confirmation whose default is
**Cancel** — press `submit` first and check the file sha is unchanged and the
model still listed, then `submit` `Down` `submit` to really delete and confirm
`check-config.sh` still passes and `default_model` was repaired:

```sh
$D send Down Down Down Down      # from Capabilities back to Duplicate model
$D submit; grep -n '^models' "$CONFIG"        # …"mock-model-1-copy"]
$D send Up; $D submit; grep -n '^default_model' "$CONFIG"
$D send Down Down; $D submit; $D frame "$QA/frame-delete-confirm.txt"
# `› Cancel` is selected here
```

## Step 10: cleanup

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
