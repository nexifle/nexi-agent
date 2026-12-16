---
name: nexi-agent-preflight
description: Pre-release gate for the nexi-agent Rust TUI crate (fmt, clippy -D warnings, cargo test, release build) plus clean-tree and secret-hygiene checks. Use before committing a behaviour, tagging a release, or reporting a behaviour QA_passed or fix_built in this repo.
---

# nexi-agent preflight

The gate every behaviour must pass twice: once when it is built, once when it is
signed off. Run all of it; a green subset is not a green gate.

Scope: the crate in this repository (`nexi`, Rust 2024, binary + `examples/`).
For the end-to-end pty run that follows the gate, use the sibling skill
`nexi-agent-wizard-qa`; for the harness it builds on, `tui-pty-smoke`.

## Redact

Never copy an API key into a command, a log or an artifact. Use
`<REDACTED>` in every quoted output. Read keys from the environment
(`api_key_env`) rather than inlining them.

## Step 0: anchor the tree

Run from the checkout. From a neutral shell, set the anchor first
(`export REPO_ROOT=/path/to/nexi-agent`, an absolute path, never a guess):

```sh
REPO_ROOT="${REPO_ROOT:-$(git rev-parse --show-toplevel)}"
cd "$REPO_ROOT"
git rev-parse --show-toplevel
grep -m1 '^name' Cargo.toml
git log --oneline -1
git rev-parse HEAD
git status --short
```

Expected: the crate root is the repo root, `name = "nexi"`, one commit line, one
full SHA, and a `git status --short` listing **only** the files the current
behaviour is allowed to touch. Record the exact list — the pipeline requires
the tree to be byte-identical before and after QA.

Nothing outside the crate root: `target/` is ignored, scratch work belongs in
`$(mktemp -d)`, artifacts belong in the pipeline's artifact directory, never in
the repo.

## Step 1: secret hygiene

```sh
git grep -nE 'sk-[A-Za-z0-9_-]{20,}' -- ':!Cargo.lock' || echo "NO_API_KEYS"
git grep -nE 'Bearer [A-Za-z0-9._-]{20,}' -- ':!Cargo.lock' || echo "NO_BEARER_TOKENS"
git diff | grep -E '^\+.*(sk-[A-Za-z0-9_-]{20,}|Bearer [A-Za-z0-9._-]{20,})' || echo "DIFF_CLEAN"
# `git grep` and `git diff` only see tracked content: a new, not-yet-added
# file (e.g. the test designer's src/cases_<behaviour>.rs) is invisible to
# both. Scan the untracked set explicitly.
git ls-files --others --exclude-standard -z \
  | xargs -0 -r grep -nE 'sk-[A-Za-z0-9_-]{20,}|Bearer [A-Za-z0-9._-]{20,}' \
  || echo "UNTRACKED_CLEAN"
grep -nE '^[[:space:]]*api_key[[:space:]]*=' config.example.toml README.md \
  || echo "NO_INLINE_KEYS_IN_DOCS"
```

Expected:

```
NO_API_KEYS
NO_BEARER_TOKENS
DIFF_CLEAN
UNTRACKED_CLEAN
NO_INLINE_KEYS_IN_DOCS
```

Do not skip `UNTRACKED_CLEAN` when `git status --short` shows `??` lines: the
behaviour's own new test file is exactly the file the other two greps miss.

The `{20,}` bound is deliberate: the suite stores short synthetic fixtures
(`sk-test-123`, `sk-test-env-456`, `sk-inline`) to assert masking and header
merging, and those are not secrets. Anything at real key length in a tracked
file or in the diff is a blocker.

`config.example.toml` may only carry `api_key_env = "OPENAI_API_KEY"` style
placeholders. If a real value is found, stop, redact it, and treat it as a
release blocker (a key in git history is a rotation event, not an edit).

## Step 2: force the crate to recompile

A fully cached `clippy`/`test` run proves nothing about the files just changed.
Touch everything that moved (or the whole crate):

```sh
git status --porcelain | awk '{print $2}' | grep -E '\.rs$' | xargs -r touch
# or, heavier and dependency-preserving:
# cargo clean -p nexi
```

Expected: no output. Then the gate must print `Compiling nexi`, not only
`Finished`.

## Step 3: the gate triple

```sh
cargo fmt -- --check;                                 echo "fmt_exit=$?"
cargo clippy --all-targets --all-features -- -D warnings; echo "clippy_exit=$?"
cargo test;                                           echo "test_exit=$?"
```

Expected, in order:

- `cargo fmt -- --check` prints **nothing** and `fmt_exit=0`.
- `cargo clippy ...` ends with
  `Finished \`dev\` profile [unoptimized + debuginfo] target(s) in <t>`,
  after `Checking nexi v0.1.0 (<repo root>)`, and `clippy_exit=0`.
- `cargo test` ends with
  `test result: ok. <N> passed; 0 failed; 0 ignored; 0 measured; 0 filtered out`
  and `test_exit=0`.

`N` moves as tests are added; the invariants are **0 failed, 0 ignored** and a
count that is not lower than the previous behaviour's count. Cross-check the
claimed count independently:

```sh
cargo test -- --list 2>/dev/null | grep -c ': test$'
grep -rn '#\[ignore' src/ || echo "NO_IGNORED_TESTS"
```

Expected: the first number equals `N` above; `NO_IGNORED_TESTS`.

### Failure handling

| failure | handling |
| --- | --- |
| `fmt` diff | `cargo fmt`, then re-run the whole triple (formatting touches files) |
| clippy warning | fix the code; never add `#[allow]` to silence it, and never drop `-D warnings` |
| one failing test | `cargo test <name> -- --exact --nocapture`, fix, then re-run the full suite |
| a test must change | update the assertion to the new expected behaviour and say so explicitly; weakening, deleting or `#[ignore]` is forbidden |
| test count dropped | a test was removed or silenced: block and report, do not proceed |
| `grep` hit for a real-length key | redact, rotate, block the release |

## Step 4: release build

```sh
cargo build --release; echo "build_exit=$?"
ls -l target/release/nexi
sha256sum target/release/nexi
```

Expected: `Compiling nexi v0.1.0 (<repo root>)` followed by
`Finished \`release\` profile [optimized] target(s) in <t>` and `build_exit=0`;
an executable at `target/release/nexi`; a stable SHA for the record.

The release profile is what the pty smoke drives; the debug profile is what
`cargo test` used. Both must be built from the same tree.

Sanity: without a tty the binary must refuse to start, not hang. Use a
scratch `HOME` so the check does not depend on the developer's own config
(`Session::load` runs before `Terminal::enter`, so a broken config exits first
with a config error instead of the tty guard):

```sh
NO_TTY_HOME=$(mktemp -d)
HOME="$NO_TTY_HOME" ./target/release/nexi < /dev/null; echo "no_tty_exit=$?"
rm -rf "$NO_TTY_HOME"
```

Expected: `Error: Jalankan nexi di terminal interaktif.` and
`no_tty_exit=1`.

## Step 5: render benchmark still builds (only when `view.rs`/renderer changed)

```sh
cargo build --release --example render; echo "example_exit=$?"
```

Expected `example_exit=0`. `clippy --all-targets` already compiles it; this
step exists so a broken example is noticed even when the gate was skipped.

## Step 6: verdict checklist

| # | check | pass condition |
| --- | --- | --- |
| 1 | tree anchored | HEAD + `git status --short` recorded, only expected files |
| 2 | secret hygiene | no literal key in tracked files, the diff, or untracked files (`UNTRACKED_CLEAN`) |
| 3 | crate really recompiled | `Compiling nexi` in step 2 output |
| 4 | `cargo fmt -- --check` | exit 0, no output |
| 5 | `cargo clippy ... -D warnings` | exit 0 |
| 6 | `cargo test` | exit 0, 0 failed, 0 ignored, count not lower |
| 7 | no `#[ignore]` | `NO_IGNORED_TESTS` |
| 8 | `cargo build --release` | exit 0, binary present, SHA recorded |
| 9 | no-tty refusal | exit 1 with the Indonesian guard message |
| 10 | tree unchanged by the gate | `git status --short` identical to step 0 |

All ten green is `QA_passed` for the build/gate half only. The behaviour is
still not QA'd until the pty flow in `nexi-agent-wizard-qa` passes on a scratch
`HOME`.
