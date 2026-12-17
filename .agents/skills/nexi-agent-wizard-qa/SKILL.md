---
name: nexi-agent-wizard-qa
description: End-to-end QA of the nexi-agent /provider wizard in this repo: scratch HOME, mock OpenAI-compatible server with request-body capture, real pty key sequences for the add, manage, model-management and model-detail pages, live reload across two mock servers, and assertions on the written config.toml (mode 0600, no .tmp, new schema fields) plus reload. Use before reporting a wizard/config behaviour QA_passed, or when reproducing a wizard save, fetch, model fetch/add/remove/refresh, or request-wiring bug.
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
with `error sending request for url (...)`. Clear `requests.log`/`bodies.jsonl`
too when a directory is reused, or the request counts of two runs add up.

Two flags make the `/models` side scriptable, both without touching the default
payload:

- `--models FILE` replaces the model list (OpenRouter fields and garbage items
  included), so metadata parsing and `Added` marking can be asserted.
  Shape it on what the parser really accepts: an object without a string `id`
  is skipped, but a bare JSON **string** element is taken as a model id (the
  documented `["id", …]` form), so a garbage string renders as a model row.
  Use an object (`{"garbage": true}`) when the point is "unparseable entry".
- `--models-status 500` makes `GET /v1/models` fail, which is the only way to
  reach the model-fetch failure page (B3 manage flow). Either
  `Fetch available models` or `Refresh metadata` on a seeded provider lands on
  `Unable to fetch models` + `500 Internal Server Error` and must render all
  five actions in this order: `Retry`, `Edit API key`, `Edit base URL`,
  `Add manually`, `Back`. Walk `Down` four times and check the `›` marker sits
  on each row in turn; `Enter` on row 3 opens `Providers / {provider} / Base URL`
  prefilled with the configured URL, and `Esc` there returns to the fetch page,
  a second `Esc` (or `Enter` on `Back`) to `Providers / {provider} / Models`
  with the config sha unchanged. An empty action list makes the page a dead end
  where only `Retry` is reachable: that is a blocking finding.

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
PASS valid TOML 1.0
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
every `ModelSettings` field, then prove the binary accepts it. `seed-config.sh`
intentionally stays in the **legacy nested-header format** (with redundant
`enabled = true`) so step 4 exercises backward-compatible load and step 6
exercises pruning and migration on save; step 10a seeds the new canonical
mixed-`models` layout directly.

```sh
"$SKILL_DIR/scripts/seed-config.sh" "$CONFIG" "$BASE"
"$SKILL_DIR/scripts/check-config.sh" "$CONFIG" \
  'default_output_tokens = 512' 'high = 2048' 'flag = true' 'temperature = 0.7'
```

Expected: `seeded <path>` then `PASS mode 600`, `PASS no .tmp leftovers`,
`PASS valid TOML 1.0`, four `PASS field:` lines, and `CONFIG_OK`.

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
save path preserves every other field while normalizing and migrating the
changed model to canonical strict TOML 1.0. Because `seed-config.sh` includes
`enabled = true`, `Config::normalize` drops it before `Config::save`, which
marks `mock-model-2` changed and re-emits it with dotted/inline sub-tables
(unchanged providers and unchanged model settings stay untouched via
`toml_edit`).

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
$D submit                 # save: normalizes and patches config.toml
$D send Escape Escape Escape   # detail -> manage -> root -> close wizard
```

Assert the fields survived in canonical strict TOML 1.0 form, the redundant
default and legacy nested headers were removed, and the write stayed private:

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
  'thinking.support = "enabled"' \
  'thinking.default_effort = "high"' \
  'thinking.efforts = ["off", "low", "medium", "high"]' \
  'thinking.format = "thinking-budget"' \
  'thinking.mapping = { high = 2048 }' \
  'capabilities.tool_calling = "enabled"' \
  'pricing = { input_per_million = 1.5, output_per_million = 3.0, cache_read_per_million = 0.15 }' \
  'advanced = { temperature = 0.7, extra_params = { flag = true } }'
! grep -qE '^[[:space:]]*enabled = true$|\.(thinking|mapping|capabilities|advanced|extra_params)\]' "$CONFIG" \
  && echo "LEGACY_AND_DEFAULTS_PRUNED"
```

Expected: `PASS mode 600`, `PASS no .tmp leftovers`, `PASS valid TOML 1.0`,
sixteen `PASS field:` lines, `CONFIG_OK`, and `LEGACY_AND_DEFAULTS_PRUNED`.
When also testing `/effort`, verify `effort = "<level>"` is written inline on
the model entry in `models` (or last inside its `settings` table) instead of a
top-level `[effort_overrides]` table, and that any legacy `[effort_overrides]`
entry for that model is removed (dropping the empty header).

If a field is missing (other than pruned `enabled = true` or redundant `auto`),
the loss is real: the schema or serializer dropped it rather than the edit
removing it.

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
file immediately — `cat "$CONFIG"` after each one. Entries fitting within 120
chars (including 2-space indent and trailing comma) stay inline in `models`;
once longer, they overflow to `[providers.<id>.settings.<model>]` with dotted
or inline sub-tables (no nested `.thinking`/`.mapping`/`.capabilities`/`.pricing`/`.advanced`/`.headers` headers).

| group | keys from the detail page | frame you must see | TOML it writes |
| --- | --- | --- | --- |
| Token limits | `Down`×5 `Enter`, then `Enter` `type 200k` `submit`, `Down Down` `Enter` `type 128k` `submit`, `Down` `Enter` `type 16k` `submit` | `204,800` / `131,072` / `16,384`, status `… saved` | Inline in `models` (110 chars `<= 120`): `{ id = "mock-model-1", context_window = 204800, max_output_tokens = 131072, default_output_tokens = 16384 }` |
| Thinking | `Down`×6 `Enter`, `Enter` (Auto→Enabled), `Down` `Enter` `Down`×5 `Enter` (High), `Down` `Enter` `Down`×4 `Space` `submit` (efforts), `Down` `Enter` `Enter` `type 4096` `submit` (mapping), `Down` `Enter` `Down`×3 `Enter` (Thinking budget) | `Thinking support Enabled`, `Default effort High`, `Supported efforts 1`, `High 4096`, `Request format Thinking budget` | Overflows to `[providers.<id>.settings.mock-model-1]` with `thinking.support = "enabled"`, `thinking.default_effort = "high"`, `thinking.efforts = ["high"]`, `thinking.format = "thinking-budget"`, `thinking.mapping = { high = 4096 }` |
| Modalities | `Down`×7 `Enter`, `Space` `Down` `Space`, `submit` | `Input` section with `Text`+`Image` checked, `Output` empty | `input_modalities = ["text", "image"]` and **no** `output_modalities` (an empty section is `None`, not `[]`) |
| Pricing | `Down`×9 `Enter`, `Enter` `type $2.00` `submit` | title `Cost per 1M tokens · USD`, `Input $2.00` | `pricing.input_per_million = 2.0` (single-key dotted syntax) |
| Advanced | `Down`×10 `Enter`, `Enter` `type 0.7` `submit`, `Down`×4 `Enter` `Enter` `type X-QA-Header` `submit` `type qa-value` `submit` | `Temperature 0.7`, `Custom headers 1`, header row `X-QA-Header … qa-value` | `advanced.temperature = 0.7`, then `advanced = { temperature = 0.7, headers = { X-QA-Header = "qa-value" } }` once the header is added |
| Capabilities | `Down`×8 `Enter`, `Enter` | `Parallel tool calls Enabled` | `capabilities.parallel_tool_calls = "enabled"` (cycling back to `Auto` prunes the key and drops empty `capabilities`; `tool_calling` is only set via metadata fetch or manual edit) |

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
copies its settings (inline or `settings` table, excluding any saved `effort`
override); `Set as default` (row 11) rewrites
`default_model`; `Delete model` (row 13) opens a confirmation whose default is
**Cancel** — press `submit` first and check the file sha is unchanged and the
model still listed, then `submit` `Down` `submit` to really delete and confirm
`check-config.sh` still passes and `default_model` was repaired (with any saved
`effort` for that model removed):

```sh
$D send Down Down Down Down      # from Capabilities back to Duplicate model
$D submit; awk '/^models = /{print; f=!/\]$/; next} f{print; if (/^\]$/) f=0}' "$CONFIG"
$D send Up; $D submit; grep -n '^default_model' "$CONFIG"
$D send Down Down; $D submit; $D frame "$QA/frame-delete-confirm.txt"
# `› Cancel` is selected here
```

## Step 10: model management and live reload (B3)

Five management panes, two mock servers and one live reload. Nothing here
restarts the CLI: every save is supposed to reach the running session.

The pane map (row indexes are fixed, so drive them by index):

```
Providers / {provider}                        row 5 = Models
Providers / {provider} / Models               0 View models (N)      1 Fetch available models
                                              2 Add model manually   3 Remove models
                                              4 Refresh metadata     then one row per model
Providers / {provider} / Models / View models
Providers / {provider} / Models / Fetch
Providers / {provider} / Models / Add manually
Providers / {provider} / Models / Remove
Providers / {provider} / Models / Refresh
Delete model(s)?                              Cancel (default) / Delete models
```

Row notes are display name (or id), then `1M`/`200K`/`2,048`, then `IMG` for
an image input modality, then `Added` for an already-registered fetch row. An
unset field is **omitted**, never `-`.

### 10a: fixtures and a B3 config

```sh
D="$SKILL_DIR/scripts/wizard-drive.sh"
QA=$(mktemp -d "${TMPDIR:-/tmp}/nexi-b3.XXXXXX")
export NEXI_QA_HOME="$QA/home" NEXI_QA_DIR="$QA/out"
export NEXI_QA_SOCKET="nexi-b3-$$"
export NEXI_QA_KEY="${NEXI_QA_KEY:-sk-qa-scratch-fixture}"
mkdir -p "$NEXI_QA_HOME/.config/nexi-agent" "$NEXI_QA_DIR" "$QA/mockA" "$QA/mockB"
cat >"$QA/models-fetch.json" <<'EOF'
[
  {"id": "mock-model-1", "object": "model"},
  {"id": "new-a", "object": "model", "context_length": 32000},
  {"id": "new-b", "object": "model", "context_length": 64000}
]
EOF
cat >"$QA/models-refresh.json" <<'EOF'
[
  {"id": "two-hundred", "context_length": 5000,
   "pricing": {"prompt": "0.000001", "completion": "0.000002"}},
  {"id": "bare-model", "context_length": 65536,
   "pricing": {"prompt": "0.000003", "completion": "0.000015"},
   "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}}
]
EOF
cat >"$QA/models-openrouter.json" <<'EOF'
[
  {"id": "or-model", "context_length": 1000000,
   "pricing": {"prompt": "0.000002", "completion": "0.000004", "input_cache_read": "0.0000005"},
   "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]},
   "supported_parameters": ["tools", "tool_choice", "reasoning"]},
  {"garbage": true},
  "not-an-object",
  {"id": "or-top", "top_provider": {"context_length": 128000}, "max_context_length": 128000}
]
EOF
rm -f "$QA/mockA/port"
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockA" --models "$QA/models-fetch.json" &
MOCK_A_PID=$!
for _ in $(seq 50); do [ -s "$QA/mockA/port" ] && break; sleep 0.1; done
PORT_A=$(cat "$QA/mockA/port"); BASE_A="http://127.0.0.1:$PORT_A/v1"
CONFIG="$NEXI_QA_HOME/.config/nexi-agent/config.toml"
cat >"$CONFIG" <<EOF
default_model = "qa-b3/million"

[providers.qa-b3]
name = "QA B3 Provider"
api = "chat-completions"
base_url = "$BASE_A"
api_key_env = "NEXI_QA_KEY"
models = [
  { id = "million", display_name = "Million Model", context_window = 1000000 },
  { id = "two-hundred", context_window = 200000 },
  { id = "img-model", context_window = 2048, input_modalities = ["text", "image"] },
  "bare-model",
  "mock-model-1",
]
EOF
chmod 600 "$CONFIG"
echo "QA=$QA PORT_A=$PORT_A"
```

Three models exercise the note columns: `million` (display name + `1M`),
`two-hundred` (`200K`, text only so **no** `IMG`), `img-model` (`2,048 · IMG`).
`bare-model` and `mock-model-1` carry no settings at all, so their note is
empty — that is the "no `-` placeholder" assertion.

### 10b: the submenu and the read-only list

```sh
$D start; $D wait "›" 15
$D type "/provider"; $D submit; $D wait "Providers" 10
$D send Down; $D submit; $D wait "Providers / Manage" 10
$D submit; $D wait "Test connection" 10
$D send Down Down Down Down Down; $D submit; $D wait "Refresh metadata" 10
$D frame "$QA/frame-models-submenu.txt"
$D send Home; $D submit; $D wait "View models" 10
$D frame "$QA/frame-view-models.txt"
$D send Escape
```

Submenu (actions, a blank line, then every registered model with its default
marker):

```
  Providers / QA B3 Provider / Models

  › View models                                                                                5
    Fetch available models
    Add model manually
    Remove models
    Refresh metadata

    ◉ Million Model                                                                 million · 1M
    ○ two-hundred                                                                           200K
    ○ img-model                                                                      2,048 · IMG

  ↑↓ select    enter open    esc back
```

`End` on the submenu scrolls to the bare rows; `bare-model` must print with no
note at all. The list behind `View models` repeats them and ends with
`5 models`.

### 10c: fetch success, `Added` marking and the counters

```sh
$D send Down; $D submit; $D wait "Search models" 20
$D frame "$QA/frame-fetch.txt"
$D send Space; $D frame "$QA/frame-fetch-added.txt"
$D send Down Space Down Space; $D frame "$QA/frame-fetch-selected.txt"
$D submit; $D wait "Added 2 models" 10
awk '/^models = /{print; f=!/\]$/; next} f{print; if (/^\]$/) f=0}' "$CONFIG"
```

Expected: `mock-model-1` is marked `Added` and `Space` on it leaves
`0 selected · 2 new · 1 existing` unchanged; after selecting `new-a`/`new-b`
the footer reads `2 selected · 2 new · 1 existing`; `enter` lands back on the
submenu with `Added 2 models`. Because `new-a` and `new-b` fit well within 120
chars, their response metadata (`context_length`) lands **inline** inside the
multiline `models` array (not under `[providers.qa-b3.settings.*]`):

```toml
  { id = "new-a", context_window = 32000 },
  { id = "new-b", context_window = 64000 },
```

### 10d: `Add model manually` validation

```sh
$D send Down; $D submit; $D wait "Add manually" 10
$D submit; $D frame "$QA/frame-manual-empty.txt"
$D type "million"; $D submit; $D frame "$QA/frame-manual-duplicate.txt"
$D send C-c; $D type "gamma,delta epsilon"; $D submit; $D wait "Added 3 models" 10
awk '/^models = /{print; f=!/\]$/; next} f{print; if (/^\]$/) f=0}' "$CONFIG"
```

Expected statuses, all English: `Enter at least one model id`,
`million is already registered`, then `Added 3 models`. Both separators split,
so `gamma,delta epsilon` is **three** ids (`gamma`, `delta`, `epsilon`); an
assertion that expects two is wrong, not the app.

### 10e: `Remove models`, default `Cancel`, default-model repair

```sh
$D send Down; $D submit; $D wait "0 selected" 10
$D send Space; $D submit; $D wait "Delete model(s)?" 10
$D frame "$QA/frame-remove-confirm.txt"
sha256sum "$CONFIG" >"$QA/sha-cancel.txt"
$D submit                      # Enter on the default `Cancel`
sha256sum -c "$QA/sha-cancel.txt"
$D submit; $D wait "Delete model(s)?" 10; $D send Down; $D submit; $D wait "Deleted" 10
grep -n '^default_model' "$CONFIG"
```

Expected: the confirmation page lists the ids and shows `› Cancel` before
`Delete models`; `enter` there returns with the sha unchanged. The real
removal prints `Deleted 1 models` and repairs the selection, because the
deleted id was the active model:

```toml
default_model = "qa-b3/two-hundred"
```

### 10f: `Refresh metadata` fills only what the user left unset

Restart the mock on the same port with the refresh payload:

```sh
kill "$MOCK_A_PID"; sleep 1
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockA" --port "$PORT_A" \
  --models "$QA/models-refresh.json" &
MOCK_A_PID=$!
sleep 1
```

```sh
$D send Down; $D submit; $D wait "with new metadata" 20
$D frame "$QA/frame-refresh.txt"
$D send Space Down Space; $D submit; $D wait "Updated 2 models" 10
grep -F 'id = "two-hundred"' "$CONFIG"
sed -n '/settings\.bare-model/,/^$/p' "$CONFIG"
$D submit; $D wait "No models available" 20
$D submit; $D wait "No metadata changes" 10
$D frame "$QA/frame-refresh-second.txt"
```

The empty list still needs an `enter` to publish the status: the page opens on
`No models available`, and the second `enter` is what prints
`No metadata changes`. Waiting for that text after a single `enter` hangs.

The server reports `context_length: 5000` for `two-hundred`, whose
`context_window` is `200000`. Only the pricing may land; at 115 chars (`<= 120`),
`two-hundred` stays inline in `models`:

```toml
  { id = "two-hundred", context_window = 200000, pricing = { input_per_million = 1.0, output_per_million = 2.0 } },
```

Meanwhile `bare-model` exceeds 120 chars inline and overflows to a `settings`
table:

```toml
[providers.qa-b3.settings.bare-model]
context_window = 65536
input_modalities = ["text", "image"]
output_modalities = ["text"]
pricing = { input_per_million = 3.0, output_per_million = 15.0 }
```

A refreshed model whose every reported field is already set is not even
listed (`No models available`, `0 with new metadata`), and the second run
answers `No metadata changes` — a listed model that reappears unchanged is a
bug in the unset-only rule.
### 10g: OpenRouter payload and garbage entries

```sh
kill "$MOCK_A_PID"; sleep 1
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockA" --port "$PORT_A" \
  --models "$QA/models-openrouter.json" &
MOCK_A_PID=$!
sleep 1
$D send Escape; $D send Up Up Up; $D submit; $D wait "Search models" 20
$D frame "$QA/frame-openrouter.txt"
$D send Space; $D submit; $D wait "Added 1 models" 10
sed -n '/settings\.or-model/,/^$/p' "$CONFIG"
! grep -q 'thinking' "$CONFIG" && echo "NO_STALE_THINKING_AUTO"
```

`{"garbage": true}` is skipped, the bare string renders as an id, and the
fetch still succeeds. Metadata must land converted (with dotted/inline
sub-tables and **no** `thinking.support = "auto"`):

```toml
[providers.qa-b3.settings.or-model]
context_window = 1000000
input_modalities = ["text", "image", "file"]
output_modalities = ["text"]
capabilities.tool_calling = "enabled"
pricing = { input_per_million = 2.0, output_per_million = 4.0, cache_read_per_million = 0.5 }
```

That single snippet proves per-token → per-million (`0.000002` → `2.0`,
`0.0000005` → `0.5`), `architecture.*` → modalities, and
`supported_parameters` (`tools`) → `capabilities.tool_calling = "enabled"`.
`reasoning` is intentionally not persisted because `thinking.support = "auto"`
is the implicit default and is pruned on save (avoiding a `Refresh metadata`
loop). `or-top` (context only through `top_provider` / `max_context_length`)
must show `128K` in the fetch row.

### 10h: the model-fetch failure page

```sh
kill "$MOCK_A_PID"; sleep 1
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockA" --port "$PORT_A" --models-status 500 &
MOCK_A_PID=$!
sleep 1
sha256sum "$CONFIG" >"$QA/sha-fail.txt"
$D submit; $D wait "Unable to fetch models" 20
$D frame "$QA/frame-fetch-failed.txt"
for i in 1 2 3 4; do $D send Down; $D frame "$QA/frame-fetch-failed-$i.txt"; done
grep -o '› [A-Za-z ]*' "$QA"/frame-fetch-failed*.txt
$D submit                      # Enter on `Back`
sha256sum -c "$QA/sha-fail.txt"
```

Expected marker order, one per frame: `Retry`, `Edit API key`, `Edit base
URL`, `Add manually`, `Back`; then the submenu is back and the config sha is
unchanged.

### 10i: live reload across two mocks

Server A goes back to a working payload, B starts beside it:

```sh
kill "$MOCK_A_PID"; sleep 1
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockA" --models "$QA/models-fetch.json" &
MOCK_A_PID=$!
python3 "$SKILL_DIR/scripts/mock_openai.py" --log-dir "$QA/mockB" --models "$QA/models-fetch.json" &
MOCK_B_PID=$!
for _ in $(seq 50); do [ -s "$QA/mockB/port" ] && break; sleep 0.1; done
PORT_B=$(cat "$QA/mockB/port"); BASE_B="http://127.0.0.1:$PORT_B/v1"
rm -f "$QA/mockA/requests.log" "$QA/mockA/bodies.jsonl"
echo "BASE_B=$BASE_B"
```

Switch the active model (footer must move **before** any request):

```sh
$D send Escape                  # refresh page -> submenu (`Refresh metadata` row)
$D send Home; $D send Down Down Down Down Down
$D submit; $D wait "Refresh metadata" 10
$D send Home; $D submit; $D wait "View models" 10
$D send End; $D submit; $D wait "Model ID" 10
$D send Down Down Down Down Down Down Down Down Down Down Down; $D submit
$D frame "$QA/frame-default-switched.txt"
grep -n '^default_model' "$CONFIG"
```

`Escape` from the submenu lands on the provider detail; `Home` + five `Down`
is the deterministic way back to `Models` whatever row the detail cursor was
left on. Do **not** count on the detail cursor already sitting on `Models`.

The frame proves `Set as default` corrected the footer while the wizard was
still open: `qa-b3/or-model · thinking default` instead of
`qa-b3/two-hundred`.

Repoint the provider, close the wizard, and send exactly one prompt:

```sh
$D send Escape Escape Escape; $D send Up Up Up
$D submit; $D wait "Base URL" 10
$D send C-c; $D type "$BASE_B"; $D submit; $D wait "Base URL saved" 10
grep -n '^base_url' "$CONFIG"
$D send Escape Escape Escape
$D frame "$QA/frame-wizard-closed.txt"
$D send C-c; $D type "which mock am i talking to"; $D submit; $D wait "MOCK_REPLY_OK" 20
cat "$QA/mockB/bodies.jsonl"
cat "$QA/mockA/requests.log" 2>/dev/null || echo "NO_MOCKA_REQUESTS"
```

Expected: `base_url` on disk is `$BASE_B`; the single prompt appears in
`$QA/mockB/bodies.jsonl` with `"model":"or-model"`, and A logs
`NO_MOCKA_REQUESTS`. A hit on **both** servers, or a hit on A with an empty B,
means the worker kept the old client.

A refused switch must be loud and harmless:

```sh
$D type "/provider"; $D submit; $D wait "Providers" 10
$D send Down; $D submit; $D wait "Providers / Manage" 10; $D submit; $D wait "Test connection" 10
$D send Down Down Down Down Down; $D submit; $D wait "Refresh metadata" 10
$D send Home; $D submit; $D wait "View models" 10; $D send Down; $D submit; $D wait "Model ID" 10
$D send Down Down Down; $D submit
$D frame "$QA/frame-model-disabled.txt"
$D send Down Down Down Down Down Down Down Down; $D submit
$D frame "$QA/frame-switch-refused.txt"
$D send Escape Escape Escape Escape Escape Escape
rm -f "$QA/mockB/bodies.jsonl"
$D send C-c; $D type "second prompt after refusal"; $D submit; $D wait "MOCK_REPLY_OK" 20
cat "$QA/mockB/bodies.jsonl"
```

Expected: `Enabled` flips to `Disabled` and `enabled = false` is written inline
on `img-model` in `models` (`{ id = "img-model", enabled = false, context_window = 2048, input_modalities = ["text", "image"] }`); the
`Set as default` save pushes a chat error
`! Model img-model is disabled: enable it in the model detail page first` while
the footer keeps `qa-b3/or-model`; the next prompt still lands on B with
`"model":"or-model"`. The config `default_model` now points at the disabled
model: the file and the running client intentionally disagree after a
refused switch, so do not "repair" the file, re-enable the model instead.

## Step 11: cleanup

```sh
$D stop
kill "$MOCK_PID" "$MOCK_A_PID" "$MOCK_B_PID" 2>/dev/null || true
ss -ltn 2>/dev/null | grep -E '127\.0\.0\.1:(${PORT}|${PORT_A}|${PORT_B})$' || echo "no mock listeners"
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
| `OSError: [Errno 98] Address already in use` on a mock restart | the old server outlived `kill` (a failed restart overwrote its pid variable) | `ss -ltnp \| grep ':<port>'`, kill that pid, start again |
| fetch page stuck on `Fetching…` | mock not listening, or wrong base URL | `cat "$QA/mock/requests.log"`, `cat "$QA/mock/port"` |
| model fetch always fails with `500 Internal Server Error` | the mock was started with `--models-status 500` | restart it without the flag |
| `5/6` page shows `Add manually` list | fetch failed | check `authorization:` line and the base URL trailing `/v1` |
| Enter appears to do nothing | paste coalescing | always `submit`, never `send Enter` after `type` |
| `timeout waiting for ...` | wrong page reached | `$D frame` and compare with the frames above |
| config written with mode 644 | `write_atomic` regression | block the release; this is a security finding |
| `.tmp` file left behind | crash mid-save, or a failed rename | rerun flow A on a clean scratch HOME; if it repeats, block |
