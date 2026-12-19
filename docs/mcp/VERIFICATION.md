# MCP model-checking record

Design evidence and one isolated integration record, not verification of an implementation. [Contract and acceptance gates](README.md). The model sections are checked against [Mcp.tla](Mcp.tla) with [Mcp.cfg](Mcp.cfg) and [OAuth.tla](OAuth.tla) with [OAuth.cfg](OAuth.cfg); no application code is needed for them. The last section records a real-process check of the credential store path.

## Reproduce

From the repository root, use a clean scratch directory (TLC writes state and trace files). The JAR is not a project dependency.

```sh
set -eu
mkdir -p target
work=$(mktemp -d target/mcp-tlc.XXXXXX)
cp docs/mcp/Mcp.tla docs/mcp/Mcp.cfg "$work/"
cd "$work"
curl -fsSL https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar -o tla2tools.jar
echo 'b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7  tla2tools.jar' | sha256sum -c -
java -Xmx1g -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -workers 1 Mcp
```

Observed on Linux, GraalVM Java 25.0.2, TLC2 build 2026.12.16.022133 (7c00e6c). `Limit = 6`, breadth-first, deadlock checking on: **16,395 generated, 2,910 distinct, depth 16, queue empty**. Both temporal branches completed. Exit 0, no violation. TLC fingerprints are probabilistic; this is a bounded exhaustive search, not induction over arbitrary configurations. Rerun unchanged at the final gate on 2026-12-19 with the same counts and exit 0 (`target/mcp-qa/gate-tlc.log`). Neither `Mcp.tla` nor `Mcp.cfg` has changed since the original run, and no result here verifies the Rust implementation.

## Refinement map

One logical server name, initially absent; up to five generation changes including delete/re-add. `rev` abstracts a fresh observed generation, not a TOML field. The model collapses unrelated changes into invalidations. `blocked` includes missing credentials, untrusted configuration and invalid input; `enabled` means eligible, not merely a boolean on disk. Zero denotes an empty slot, never a valid generation.

| Model | Concrete obligation | Check |
|---|---|---|
| `Open`, `Dismiss`, `Save`, `External` | One wizard vs a serialized CLI write or observed reload. Only commit against the reviewed snapshot. Dismiss includes conflict acknowledgement. | `NoOverwrite` (C2) |
| `Commit`, `Start`, `Finish` | Retire catalog at invalidation; one outstanding discovery may succeed, fail, time out or arrive after replacement. | `Fresh`, `NoBlockedStart` (R1) |
| `Approve`, `Drop`, `Send` | One queued single-use approval; dispatch only for the live advertised generation, consume atomically. A stale ticket can remain queued but cannot be sent. | `Authorized` (R2) |
| `Settle`, `Finish` | One in-flight call and one probe slot; completion or local abandonment frees the slot even after revocation. | `Drains` (R3) |
| All actions | No future-generation references; bounded domain. | `Types` |

`WF_vars` assumes continuously enabled completion actions eventually run. `Drains` therefore requires a local deadline and cancellation path independent of the peer. It does **not** prove a wall-clock deadline, remote termination, eventual approval, successful discovery, or that every queued ticket is processed. In-flight work may survive a commit; the property concerns **new** dispatches. The model does not represent response bytes or prove their disposal.

## Negative controls actually run

In a scratch copy, apply **one** change at a time and rerun TLC, restoring the original between runs. Each produced the expected violation. A parse failure does not count. Use these traces as regression schedules; the fixed implementation must reject the last unsafe action or discard its payload.

| Change | Observed counterexample (initial state omitted) |
|---|---|
| Remove `draft = rev` from `Save` | `Open → External → Save`: `NoOverwrite` |
| Replace `IF probe = rev` with `IF TRUE` | `External → Start → External → Finish`: `Fresh` |
| Replace `ticket = catalog` in `Send` with `TRUE` | `External → Start → Finish → Approve → External → Send`: `Authorized` |
| Replace the mode test in `Start` with `TRUE` | `Start` while absent: `NoBlockedStart` |
| Remove `WF_vars(Settle)` from `Spec` | A sent flight can remain occupied forever: `Drains` |

## What is not proved

Atomic commit and admission, fresh non-wrapping generations, correct eligibility classification, immutable ticket contents and a single owner per slot are assumptions. Independent edits by programs ignoring locks, unobserved file changes, multiple servers, alias collisions, duplicate delivery, child cleanup, authentication, confidentiality, provider history, terminal behavior and protocol parsing require separate tests. `Save` abstracts valid changes, not add/remove preconditions or error recovery. A worker must correlate responses by unique request ID even within one generation. Never reuse a timed-out request slot as its identity.

Before claiming conformance, map each concrete transition to a model action or a stuttering step, and run deterministic interleaving tests with a fake clock and paused workers. If states, concurrency or approval policy change, update the abstraction and rerun both positive and negative checks. Do not remove a property or strengthen fairness merely to get a green run.

## OAuth token lifecycle

[OAuth.tla](OAuth.tla) with [OAuth.cfg](OAuth.cfg) models the OAuth credential record instead: refresh rotation under a cross-process lock, reuse rejection, authorization-server revocation, crash mid-refresh and logout from a second process. It is a separate model for a separate abstraction and shares no state with `Mcp.tla`. Its run counts, negative controls and limits are recorded in [OAUTH.md](OAUTH.md#o8--model-checking). It is design evidence for [OAUTH.md](OAUTH.md), not verification of the implementation.

## Credential store integration record

Not model checking: a real-process check of the OS credential store path through the shipped CLI against an isolated Secret Service, run on 2026-12-19 on Linux with gnome-keyring 50.0 and libsecret-tools `secret-tool`. No real account, provider or credential was used, and the user's own keyring was never on the private bus.

Reproduce in a scratch directory. `gnome-keyring-daemon --unlock` in this environment needs a non-empty password on standard input, otherwise `secret-tool` reports that the `login` collection does not exist.

```sh
set -eu
D=$(mktemp -d target/ss.XXXXXX)
mkdir -p "$D/home/.local/share/keyrings" "$D/home/.config" "$D/run" "$D/ctl"
chmod 700 "$D/home" "$D/home/.local/share/keyrings" "$D/home/.config" "$D/run" "$D/ctl"
dbus-daemon --session --fork --print-address=1 --address="unix:path=$PWD/$D/bus" >"$D/bus.addr"
export HOME=$PWD/$D/home XDG_CONFIG_HOME=$PWD/$D/home/.config XDG_RUNTIME_DIR=$PWD/$D/run
export DBUS_SESSION_BUS_ADDRESS=$(cat "$D/bus.addr")
printf 'scratch-keyring-password' | gnome-keyring-daemon --unlock --components=secrets --daemonize --control-directory="$D/ctl"
# mcp.toml holds [servers.docs] with auth = { kind = "stored" } and
# [servers.local] with env = { APP_KEY = "@stored" }. Run each nexi command as a
# separate process with no token variable in the environment:
printf '%s\n' canary-token | nexi mcp login docs --token-stdin   # signed in to docs
nexi mcp show docs                                              # health: signed in
# restart gnome-keyring-daemon with the same HOME, then show docs again: still signed in
# run with DBUS_SESSION_BUS_ADDRESS unset: health: credential store unavailable
```

Observed (58 checks passed in one run; scratch logs under `target/mcp-authqa/`, not tracked):

- Stored HTTP login through `--token-stdin` exits 0 with `signed in to docs`; a later process reports `health: signed in`; the record survives restarting the keyring daemon; an invalid token exits 1 with `bearer token must be 1 to 8192 printable ASCII characters without spaces` and is never echoed.
- With no bus, and with a decoy `DOCS_TOKEN` variable in the environment, `show` and `list` report `credential store unavailable` without an environment fallback; `nexi mcp test docs` is blocked with `not signed in` before any network contact.
- Stdio `@stored` login prints `stored credential for APP_KEY on local`; `show` reports `configured, not connected` while the value is present and `missing credential` after logout; a second logout reports `removed 0 stored credentials for local`.
- `logout docs` removes the HTTP record; `remove NAME` and an `auth` kind change purge their records, including the stdio secret, index and revision marker. Plain logout keeps only the non-secret stdio revision marker, whose value is a small integer.
- The canary token appears in no scratch file, `mcp.toml` or captured output; credential lock files are mode 0600 inside a 0700 `~/.nexi-agent/credential-locks` directory; keyring items carry only opaque `mcp-auth-<hex>` or `mcp-stdio/...` usernames under service `nexi-agent`.

Limits: Linux with `secret-tool` and gnome-keyring only. The macOS keychain backend, KWallet, a locked keyring, a slow store that hits the 10-second timeout and the browser opener were not exercised. OAuth discovery, registration, PKCE, state and issuer validation, refresh rotation, revocation, cancel and timeout are covered only by local mock authorization-server tests (`src/mcp/oauth*`); production OAuth endpoints are HTTPS-only, so a plain-HTTP loopback mock cannot drive the shipped CLI end to end. Nothing here verifies the Rust implementation beyond the checks listed.
