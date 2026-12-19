# MCP OAuth profile — native public client (v1)

Part of the [Nexi MCP contract](README.md). [PROTOCOL.md](PROTOCOL.md) P2 sets the boundary: pre-issued bearer tokens are not an OAuth client, and browser login, token storage, refresh and logout needed a separate scope. This file is that scope for the **Nexi client**, running as a **native public client** on a user's desktop or in a terminal (including tmux). It is not guidance for writing an MCP server or an authorization server. Read the [implementation status](README.md#implementation-status) for what the shipped code and tests establish; nothing here is evidence of behavior by itself.

Sources read for this profile (fetched 2026-12-19, not quoted from memory):

| Source | Used for |
|---|---|
| [MCP authorization 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization) and its sub-pages [server discovery](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/authorization-server-discovery), [client registration](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration), [security considerations](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/security-considerations) | Roles, discovery obligations, registration priority, `iss` validation, `resource`, scope, refresh, error codes |
| [MCP changelog 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/changelog) | `iss` validation (SEP-2468), `application_type` (SEP-837), issuer-bound client credentials (SEP-2352), DCR deprecation (PR #2858) |
| [draft-ietf-oauth-v2-1-13](https://www.ietf.org/archive/id/draft-ietf-oauth-v2-1-13.txt) | PKCE, `code_verifier` grammar, refresh token rotation and reuse detection, record-lock free token response rules |
| [RFC 8252](https://www.rfc-editor.org/rfc/rfc8252.txt) §7.3, [RFC 9728](https://www.rfc-editor.org/rfc/rfc9728.txt), [RFC 8414](https://datatracker.ietf.org/doc/html/rfc8414), [RFC 8707](https://www.rfc-editor.org/rfc/rfc8707.txt), [RFC 9207](https://datatracker.ietf.org/doc/html/rfc9207), [RFC 7009](https://www.rfc-editor.org/rfc/rfc7009.txt), [OIDC Discovery 1.0](https://openid.net/specs/openid-connect-discovery-1_0.html), [OIDC Registration 1.0](https://openid.net/specs/openid-connect-registration-1_0.html) | Loopback redirects, protected-resource metadata, AS metadata, resource indicators, issuer identification, revocation, `application_type` |

MCP authorization is OPTIONAL and is defined for HTTP transports; stdio keeps its environment credentials. Nexi implements it for Streamable HTTP entries whose `auth` is `stored` or `oauth`.

## O0 — decisions

| Question | v1 answer |
|---|---|
| Client type | Native public client by default (`token_endpoint_auth_method = "none"`). Optional pre-registered `client_secret_env` (requires `client_id`) supports `client_secret_basic` (preferred, RFC 6749 §2.3.1 form-encoding + base64) or `client_secret_post`; the secret is read at use and never stored or logged. |
| Registration | Pre-registered `client_id` from configuration first; Dynamic Client Registration (RFC 7591) as fallback when the authorization server advertises `registration_endpoint`; otherwise a safe error. Client ID Metadata Documents are not hosted by Nexi. |
| Discovery | RFC 9728 protected-resource metadata from all 401/403 `WWW-Authenticate` challenges, else well-known path-inserted then root; if PRM is unavailable (not a mismatch), falls back to the MCP endpoint's origin issuer (MCP 2025-03-26); then RFC 8414 and OIDC discovery in order, trying subsequent `authorization_servers` if earlier ones fail metadata fetch/validation. |
| PKCE | Mandatory `S256`. A server whose metadata omits `code_challenge_methods_supported` is refused. |
| Redirect | `http://127.0.0.1:{port}/callback` only (ephemeral or configured `callback_port` `1..=65535`), single-use `state`, `iss` validation, configurable `login_timeout_secs` (`30..=600`, default 300 s), plus optional manual callback URL paste when no browser opens. |
| Token binding | `resource` (RFC 8707) on authorization, code exchange and refresh; tokens are keyed by `(server, endpoint, oauth[:<client_id>])` and never reused for another issuer or resource. |
| Rotation | Two-lock design: per-key `refresh-<sha256>.lock` held across the refresh request; `store.lock` held only for short read-before and compare-and-swap commit/adopt/delete-after steps. Terminal rejections (`invalid_grant`, `invalid_client`, `unauthorized_client`, `invalid_refresh_token`) CAS-delete the grant; transient errors keep the record. |
| Revocation | RFC 7009 best effort on logout (using `client_secret_env` best-effort when configured); local tokens are deleted first regardless of the outcome. |
| Storage | Tokens live only in the configured credential store (`auto` OS keyring with `0600` JSON file fallback, `keyring`, or `file`). Never `mcp.toml`, the session snapshot, the journal or the transcript. |
| Scope escalation | None automatic. `403` is reported as insufficient permission; the operator re-logs in explicitly. |

## O1 — discovery

A single, bounded, *read-only* discovery request is sent to the MCP endpoint without a token: `server/discover` with the modern `_meta` shape, `Accept: application/json, text/event-stream` and `MCP-Protocol-Version: 2026-07-28`, capped at 5 s. It is never `tools/call`. A 2xx response with a valid JSON-RPC result means the endpoint is anonymous and no login is offered. A 2xx response whose body is a JSON-RPC error or is unparseable is **not** evidence of an anonymous endpoint — a server that does not implement the probe method answers that way — so the profile continues with metadata discovery and inspects **all** `WWW-Authenticate` headers on a 401/403 response (skipping quoted strings with escapes when scanning schemes). A transport failure on the probe is likewise never an anonymous verdict: discovery continues, and if no metadata document succeeds a sanitized transport error is reported. Candidate URLs are deduplicated and fetched up to a budget of **8** requests, stopping at the first 200 response that validates:

1. Any `resource_metadata` URL from `WWW-Authenticate: Bearer` challenges on the 401/403 response (same-origin HTTPS, or loopback HTTP only when the resource is loopback HTTP; query strings are permitted).
2. `{scheme}://{host}/.well-known/oauth-protected-resource{path}` — the MCP endpoint path with any trailing slash removed before insertion — only when the resource has a nonempty path.
3. `{scheme}://{host}/.well-known/oauth-protected-resource` (root).
4. **PRM-less fallback (MCP 2025-03-26):** if all PRM candidates are unavailable (not a validation mismatch), fall back to authorization-server metadata discovery at the MCP endpoint's origin issuer.

Protected resource metadata validation (RFC 9728 §3.3): `resource` is compared after RFC 3986 normalization (lowercase scheme/host, default port removed, trailing-slash tolerant) and accepts an exact normalized path **or** a whole-segment prefix match (e.g. `https://example.com` covers `https://example.com/mcp`, while `/api` does not cover `/api2`). A mismatch rejects that document rather than silently switching documents. `authorization_servers` must be present and nonempty and each entry must be an absolute URL with no query, fragment or userinfo (HTTPS for remote resources; explicit numeric loopback HTTP allowed only when the resource is loopback HTTP). Explicit JSON `null` is treated as absent for optional PRM and AS metadata fields (`scopes_supported`, `registration_endpoint`, `revocation_endpoint`, `token_endpoint_auth_methods_supported`).

Authorization server metadata, per selected issuer, in priority order:

| Issuer form | Candidates in order |
|---|---|
| With path, e.g. `https://as.example/tenant1` | `/.well-known/oauth-authorization-server/tenant1`, `/.well-known/openid-configuration/tenant1`, `/tenant1/.well-known/openid-configuration` |
| Without path, e.g. `https://as.example` | `/.well-known/oauth-authorization-server`, `/.well-known/openid-configuration` |

Required validation before use: `issuer` byte-identical to the issuer used to build the well-known URL; `authorization_endpoint` and `token_endpoint` present and HTTPS (or explicit numeric loopback HTTP only when the resource is loopback HTTP); `code_challenge_methods_supported` present and containing `S256` — if absent, the client refuses to continue; `token_endpoint_auth_methods_supported`, when present, must allow `none` (when no `client_secret_env` is configured) or `client_secret_basic` / `client_secret_post` (when `client_secret_env` is configured). When `token_endpoint_auth_methods_supported` is absent or JSON `null`, `none` is permitted for public clients (and `client_secret_basic` is selected when a client secret is supplied). Recorded for later use: `authorization_response_iss_parameter_supported` (default false), `revocation_endpoint`, `registration_endpoint`, `scopes_supported`, `grant_types_supported`. Pushed authorization requests, device authorization, DPoP/mTLS-bound tokens and `private_key_jwt` are not used.

Choosing among several `authorization_servers`: Nexi iterates through the list in order and picks the first entry whose metadata fetch, validation and client auth method selection succeed. The choice is persisted with the login. Client credentials are never reused across issuers (2026-07-28, SEP-2352).

All metadata, token and revocation requests follow the transport policy of [PROTOCOL.md](PROTOCOL.md) P2: no redirects, no implicit proxies, resolved-address validation, HTTPS required for non-loopback endpoints. Explicit numeric loopback plain HTTP (`127.0.0.1`, `[::1]`) is accepted for local development; an `https://` resource/issuer is never allowed to point metadata, token or revocation endpoints at `http://127.0.0.1`.

## O2 — client registration

Priority, matching the 2026-07-28 registration order:

1. **Pre-registered** — `auth = { kind = "oauth", client_id = "..." }`. The value is used verbatim. When it fails, the failure is surfaced; there is no fallback to registration, because a wrong pre-registered client is an operator error, not an invitation to create another one. Pre-registered credentials are specific to one authorization server; a mismatch with the discovered issuer is an error, not a silent retry.
2. **Client ID Metadata Documents** — not used by Nexi, for the reason in O0. A configured `client_id` that happens to be an HTTPS URL is simply passed through.
3. **Dynamic Client Registration** — used only when no `client_id` is configured and the metadata advertises `registration_endpoint`. DCR gets its own 15 s deadline (bounded by the overall login deadline). The request is JSON: `application_type: "native"`, `token_endpoint_auth_method: "none"`, `grant_types` containing `"authorization_code"` (plus `"refresh_token"` only when omitted or listed in `grant_types_supported`), `response_types: ["code"]`, `redirect_uris` with the exact loopback URI including its port, `client_name: "Nexi Agent"`, no scope. Responses with omitted `redirect_uris` or RFC 8252 §7.3 port-normalized loopback `http://127.0.0.1[:port|*]/callback` are accepted. Any returned `client_secret`, `registration_access_token` or `registration_client_uri` is discarded and never stored.
4. Otherwise the login fails with "this server requires a pre-registered client id".

Registration state is keyed by issuer alone. Registration is not a grant: it authorises nothing until the operator completes a login.

## O3 — authorization request, PKCE, state, loopback

- PKCE: `code_verifier` is 32 random bytes from the OS generator, base64url without padding (43 characters, inside the RFC 7636 43–128 grammar); `code_challenge` is unpadded base64url of SHA-256 over the ASCII verifier; `code_challenge_method=S256`. `plain` is never used.
- The authorization request carries `response_type=code`, `client_id`, `redirect_uri`, `code_challenge`, `code_challenge_method`, `resource`, and `state`; `scope` per O5.
- `state` is 32 random bytes, single-use, bound to the same per-request record as the verifier and the recorded issuer (see O4). A callback with a missing or different `state` is rejected before the code is looked at, and the code is never exchanged.
- **One attempt per server.** Starting a login cancels the previous attempt: its listener is closed and its verifier, state and recorded issuer are dropped. A callback for a cancelled or superseded attempt has no effect.
- **Listener and manual callback.** Bound to `127.0.0.1` on an ephemeral port (or configured `callback_port` `1..=65535`), never `0.0.0.0`. Requests to paths other than `/callback` get 404; stray `/callback` requests with missing query or missing/mismatched `state` return HTTP 400 and the listener **continues waiting** so stale tabs or prefetches do not abort a live login. Only the request line is decoded as UTF-8 (toleration for non-UTF-8 unrelated headers); query strings are capped at 8192 bytes and 64 parameters. Accepted callbacks receive neutral static HTML (`"Callback received. You can close this tab and return to Nexi Agent."`) with no reflected query text. A manual callback URL channel is polled alongside the listener using the same validation so users can paste the full callback URL when no browser opens (CLI stdin on a terminal, or `Tab` masked input in `/mcp`).
- **Browser launch.** Before opening a browser, Nexi emits `LoginEvent::Prompt` (resource, issuer, scopes and full authorization URL), attempts browser launch via a trusted absolute-path opener (including `/run/current-system/sw/bin/xdg-open` and `/usr/bin/wslview`), and emits `LoginEvent::Browser { attempted, opened }`. Launching is skipped when `--no-browser` is passed, `NEXI_NO_OPEN_BROWSER` is `1`/`true`, `SSH_CONNECTION`/`SSH_TTY` is set, or (on non-macOS/non-Windows) both `DISPLAY` and `WAYLAND_DISPLAY` are unset. In `/mcp`, the full URL is wrapped without truncation (up to 16 KiB) with `c` to copy; the URL is never written to the journal.
- Deadlines are absolute, never reset by progress: see O7.

## O4 — callback validation and code exchange

Order of checks, each failure ending the attempt without a token request:

1. `state` matches the pending attempt byte for byte.
2. `iss` per RFC 9207 §2.4, against the issuer recorded before the redirect:

| `authorization_response_iss_parameter_supported` | `iss` present | Action |
|---|---|---|
| `true` | yes | compare with the recorded issuer, simple string comparison |
| `true` | no | reject the response |
| false or absent | yes | compare with the recorded issuer anyway |
| false or absent | no | proceed |

   Comparison is exact: no scheme or host case folding, no default-port elision, no trailing-slash or percent-encoding normalization. On a mismatch the client must not act on or display `error`, `error_description` or `error_uri`.
3. `error` parameter present: report a fixed English reason chosen by the client from the error code, never the server's text.
4. Exchange at the token endpoint: `grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`, `resource` — identical to the values used in the request. When `client_secret_env` is configured, authenticate using `client_secret_basic` (default when supported) or `client_secret_post`; otherwise no client secret is sent.

Token response: `access_token` is required, nonblank and header-safe; `token_type` must be `Bearer`, case-insensitive, otherwise the response is refused; `expires_in`, when present, accepts a `u64`, ASCII digit string, or non-negative integer-valued float and sets `expires_at = now + expires_in` in Unix seconds; `refresh_token` is stored when present and a missing one is never an error. On initial token exchange, extra granted scopes outside the requested set are accepted and recorded (refresh still rejects scope expansion beyond the originally granted `session.scopes`). `id_token` and any OIDC material are ignored: Nexi authenticates the client, not the user.

## O5 — resource and scope

- `resource` is the RFC 3986 normalized form of the MCP endpoint URL: lowercase scheme and host, no default port for the scheme (`https://docs.example.org/mcp`, never `https://docs.example.org:443/mcp`), a root path omitted (`https://docs.example.org`, not `https://docs.example.org/`), no query, no fragment. It is sent on the authorization request, the code exchange and every refresh, and it does not change for the life of the grant. The configuration file and the server entry keep their own display form; the OAuth resource string is derived from the endpoint and is a separate value from it, so the credential identity binds the endpoint, not the spelling. An authorization server that demands a different resource requires a new login.
- Tokens are accepted only for the (issuer, resource, client profile) they were issued for. An access token is never sent to another server, another resource, or the provider API.
- Initial `scope`: configured `auth.scopes` merged with the 401 `WWW-Authenticate` challenge `scope` when both are present (deduplicated union, configured first); otherwise configured `scopes`; otherwise the challenge `scope`; otherwise `scopes_supported` from protected-resource metadata; otherwise omitted entirely. When a set is being requested, `offline_access` is added if and only if the authorization server lists it in `scopes_supported`. When no set is known, the parameter is omitted even if the server lists `offline_access`.
- `403` with `error="insufficient_scope"` is reported as insufficient permission. The client does not start a step-up authorization, does not retry the call and does not widen scope on its own; the operator re-logs in explicitly when they want the extra permission. This is narrower than the MCP guidance that clients SHOULD attempt step-up, and it is deliberate: silent re-authorization mid-call would launch an unexpected browser prompt during tool execution.

## O6 — refresh rotation and revocation

Rotating refresh tokens are the correctness-critical part of this profile. Per OAuth 2.1 §4.3.1 an authorization server that rotates must revoke the whole grant when a consumed refresh token is presented again, so a second process or a retried request that presents a stale token destroys a live session. The client therefore treats the credential record as the single source of truth:

1. Take the per-key refresh lock (`<mcp.toml dir>/mcp-auth/locks/refresh-<sha256>.lock`, 20 s wait).
2. Briefly acquire `store.lock` (10 s wait), re-read the record (using the stored refresh token, never an in-memory copy), and release `store.lock`. If another process already replaced the token with a fresh one, return it immediately without calling the issuer.
3. Send the refresh (`grant_type=refresh_token`, `refresh_token`, `client_id`, `resource`, plus optional `client_secret_env` via the recorded auth method) while holding **only** the per-key refresh lock so unrelated store reads/writes remain unblocked.
4. Briefly acquire `store.lock` again, re-read the record, and compare-and-swap on `(generation, revision)` (never resurrecting a record removed by logout or overwriting a newer login).

Outcomes:

- **Terminal failure** (`invalid_grant`, `invalid_client`, `unauthorized_client`, `invalid_refresh_token` on HTTP 200 or non-429 4xx): the record is deleted **only if** `(generation, revision)` still matches, the grant epoch is bumped, and the error is `"authorization expired; sign in again"`. A late failure from a stale token never deletes a newer login, and if another process rotated it in place the new token is adopted.
- **Late rotation.** A successful rotation that arrives after logout finds the record absent and fails closed rather than resurrecting the session.
- **Transient failure** (network error, timeout, 429, 5xx, cancellation, or a missing `client_secret_env` when required by `auth_method`): re-read under `store.lock`; if another process rotated the record in place, adopt the new token; otherwise **keep** the record intact (no permanent lockout) and return the error.
- **Rotation keeps the old refresh token when the response omits one** (OAuth 2.1 §4.3.2), and the access token is replaced immediately.
- Proactive refresh happens when 60 s or less remain before `expires_at`; without `expires_in` the client refreshes only on a 401. On HTTP 401, the transport triggers one refresh (20 s invalidation budget) and retries that request once; if refresh fails or the retry still returns 401, the session is invalidated and reported as authentication required.

Revocation and logout (RFC 7009):

- `revocation_endpoint` present: POST `application/x-www-form-urlencoded` with `client_id`, revoke the refresh token (`token_type_hint=refresh_token`) and, when that succeeds or there is no refresh token, the access token (`token_type_hint=access_token`). Best effort: local tokens are deleted first and the revocation outcome never keeps them, and 2xx, `invalid_grant`, `unsupported_token_type` and 404 are all treated as a completed logout. Requests only go to the issuer that issued the token.
- No `revocation_endpoint`: delete local tokens and report "logged out locally; this authorization server has no revocation endpoint". Tokens are never retained because revocation failed. The local-only message is keyed on the recorded `revocation_endpoint` being absent, not on an error from the revocation call: a revocation call returns success for the outcome it cannot improve on, and the operator-facing distinction comes from the record.
- Logout is an operator action on the server entry, not on one process's session: it clears the record even when the calling process holds a stale token, and other processes observe the removal at their next admission check. It is the one unconditional delete; the failure and rotation paths in O6 stay compare-and-swap so they cannot remove a record another process has already replaced.

## O7 — storage, identity, deadlines, scrubbing

**Identity and keying.** A stored grant is identified by the server name, the endpoint and the client profile (`oauth` for a registered client, `oauth:<client_id>` for a pre-registered one). The session value handed between modules carries the tokens and the endpoints needed to refresh; the credential record wraps it as an envelope and adds `grant_epoch` and `token_revision`, which are not part of the session value:

| Field | Purpose |
|---|---|
| `issuer` | Exact issuer string of the authorization server that issued the tokens |
| `resource` | The RFC 8707 resource indicator the grant is bound to, in normalized form |
| `client_id` | The public client identifier used at that issuer |
| `access_token`, `expires_at`, `refresh_token` | The secrets and their expiry (Unix seconds, optional) |
| `token_endpoint`, `revocation_endpoint` | Needed to refresh and to log out without re-running discovery |
| `redirect_uri` | The loopback URI the client was registered with |
| `scopes` | The granted scope set as a list |
| `token_type`, `issued_at` | Response type (always `Bearer`) and when the tokens were issued |
| `registration` | Client registration: `client_id`, `registration_endpoint`; secret-bearing fields are present in the shape and always empty |
| `auth_method` | Selected token-endpoint auth method (`none`, `client_secret_basic` or `client_secret_post`); `client_secret` itself is never stored |
| `grant_epoch` (`generation`) | Envelope field, incremented on login, logout, purge and terminal refresh rejection; an older epoch is a dead grant |
| `token_revision` (`revision`) | Envelope field, incremented on every persisted refresh; the compare-and-swap witness |

Registration state (issuer → client_id, redirect URIs) is separate and keyed by issuer alone. Tokens, codes, verifiers, state and client secrets never appear in `mcp.toml`, the session snapshot, the journal, the transcript or the command log. Changing the endpoint, the client profile or the name requires a new login; an unrelated edit does not.

**Deadlines and limits** (absolute, not reset by progress):

| Step | Budget |
|---|---|
| Unauthenticated discovery request | 5 s |
| Each metadata fetch; fetch count per discovery | 5 s; at most 8 (deduplicated) |
| Whole discovery | 12 s |
| Dynamic client registration | 15 s (bounded by login window) |
| Browser and callback window (configurable 30–600 s) | 300 s |
| Token request, refresh request | 15 s each |
| HTTP 401 invalidation/refresh budget | 20 s |
| Revocation | 10 s |
| `store.lock` wait / `refresh-*.lock` wait | 10 s / 20 s |
| Proactive refresh skew | 60 s before `expires_at` |
| Max serialized credential record (`MAX_RECORD_BYTES`) | 48 KiB (fits 8 KiB access + 16 KiB refresh + metadata) |

**Cancellation.** Cancelling a login or refresh — operator cancel, session stop, server retired, panel dismissed, process exit — closes the listener, aborts the request in flight and writes nothing. An aborted token request may already have been processed by the server, so its response is treated as unknown and never reused with the same code.

**Scrubbing.** `access_token`, `refresh_token`, the authorization code, `code_verifier`, `state`, any `client_secret` and every full authorization or callback URL with a query string are secrets in logs, errors, UI, journal and archived output. Safe to display: endpoint `scheme://host[:port]/path`, issuer, resource, `client_id`, granted scope and a fixed client-chosen reason string. Peer-supplied `error_description`, `WWW-Authenticate` text and metadata strings are scrubbed like any other peer text.

**Failure states** — what the operator sees and what the manager does:

| Condition | Operator sees | Manager does |
|---|---|---|
| No record for a server whose `auth` is `stored`/`oauth` | "login required" | Keeps that server unstarted (`missing credential` / `not signed in`); retires stale aliases without opening a browser |
| `invalid_grant`, `invalid_client`, `unauthorized_client`, `invalid_refresh_token` | `"authorization expired; sign in again"` | Deletes the record via compare-and-swap, bumps grant epoch, drops the session, cancels affected work, no restart loop |
| `401` after one refresh | "authentication required" | No automatic `tools/call` retry |
| `403`, including `insufficient_scope` | "insufficient permission" | No escalation, no retry |
| Issuer change or issuer no longer listed | "authorization server changed, log in again" | Refuses the old credentials, requires a new login |
| Missing `code_challenge_methods_supported`, incompatible `token_endpoint_auth_methods_supported`, registration rejected, `iss` mismatch | fixed reason, attempt ended (stray bad-`state` callbacks return HTTP 400 and keep waiting) | No token stored |

## O8 — model checking

[OAuth.tla](OAuth.tla) with [OAuth.cfg](OAuth.cfg) abstracts the token lifecycle of one server, one resource, one shared credential record and two processes. Design evidence only: it does not verify the Rust implementation, byte-level protocol behavior or wall-clock deadlines. **Note:** `OAuth.tla` and `OAuth.cfg` (like `Mcp.tla`) were **not** modified or rerun in the update introducing the two-lock layout (`store.lock` + `refresh-*.lock`), optional `client_secret_env`, or HTTP 401 single-retry; the run below reflects the prior 2026-12-19 baseline.

Reproduce, from the repository root, in a scratch directory (TLC writes state and trace files; the JAR is not a project dependency):

```sh
set -eu
mkdir -p target/mcp-oauth
work=$(mktemp -d target/mcp-oauth/tlc.XXXXXX)
cp docs/mcp/OAuth.tla docs/mcp/OAuth.cfg "$work/"
cd "$work"
java -Xmx2g -XX:+UseParallelGC -cp ../../mcp-review/tla2tools.jar tlc2.TLC -workers 1 -coverage 1 OAuth
```

Observed on Linux, GraalVM Java 25.0.2, TLC2 build 2026.12.16.022133 (7c00e6c), `Limit = 6`, breadth-first, deadlock checking off (the model stops when the generation budget is spent): **17,179 states generated, 3,503 distinct, depth 20, queue empty**, four temporal branches checked, exit 0, no violation. Log: `target/mcp-oauth/gate-tlc.log`. TLC fingerprints are probabilistic; this is a bounded exhaustive search, not induction over arbitrary configurations. Every action is exercised (coverage counts for `BeginLogin`, `CancelLogin`, `FinishLogin`, `Read`, `Refresh`, `Rotate`, `Persist`, `Abandon`, `Reject`, `Expire`, `Drop`, `Forget`, `Logout`, `LogoutLocal`, `Use`).

| Model | Concrete obligation | Check |
|---|---|---|
| `gen`, `store`, `srv`, `held`, `resp` | One non-reused generation per issued refresh token; `store` is the record, `srv` what the server still accepts, `held[p]` one process's memory, `resp` a rotation not yet persisted | `Types` |
| `BeginLogin`, `CancelLogin`, `FinishLogin` | One attempt slot per server; a new attempt cancels the old; only a pending attempt may install a session | `LoginOnce`, `NoResurrect` |
| `Read`, `Refresh`, `Rotate`, `Persist`, `Abandon` | Lock held across the refresh; re-read; compare-and-swap persist; rotation consumes the old token; a lost response frees the slot | `NoReuse`, `NoBlindWrite`, `Drains` |
| `Reject`, `Expire`, `Drop`, `Forget` | `invalid_grant`, AS-side revocation and a mismatched record fail closed; only the holder of that record may clear it | `NoBlindWrite`, `NoResurrect`, `Authorized` |
| `Logout`, `LogoutLocal` | Operator logout clears the record with or without revocation; other processes observe it | `Authorized`, `Drains` |
| `Use` | Dispatch only with a live grant that is the record's and the server's current generation | `Authorized` |

`WF_vars` on the rotation/rejection/abandonment and login-completion actions stands for local deadlines and cancellation. `Drains` therefore requires a deadline path independent of the peer; it does not prove a wall-clock deadline, remote termination, or that a queued login is ever started.

**Negative controls actually run** (each from a copy of `OAuth.tla`, one design change at a time, original restored between runs; script `target/mcp-oauth/nc.py`, log `target/mcp-oauth/nc.log`). Each produced the expected violation; a parse error does not count.

| Change | Observed |
|---|---|
| `Refresh` accepts any token (`held[p] = srv` removed) | `NoReuse` — `BeginLogin → FinishLogin → Refresh → Rotate → Abandon → Read → Refresh` |
| `Persist` without compare-and-swap, and `FinishLogin` without the lock | `NoBlindWrite` — `… → Refresh → Rotate → BeginLogin → FinishLogin → Persist` |
| `Persist` without compare-and-swap, and `Logout` without serialization | `NoBlindWrite` — `… → Refresh → Rotate → Logout → Persist` (the resurrection case) |
| `FinishLogin` without the pending-attempt guard | `NoResurrect` on `Init → FinishLogin` (cancelled, superseded and replayed callbacks) |
| `Use` without the record check, or without the server check | `Authorized` — `… → LogoutLocal → Use` and `… → Refresh → Rotate → Read → Use` |
| `Refresh` without the record lock | `Drains` — the second refresh steals the lock and leaves the first slot occupied forever |
| `Logout` without serialization only | `Drains` — logout during a refresh strands the request slot |

Two single-guard removals stayed green: `Persist` without the compare-and-swap alone, and `FinishLogin` without the lock alone. The lock and the compare-and-swap are independently sufficient for `NoBlindWrite` in this model; the compare-and-swap still matters because a lock can be lost with the process, which the abstraction reaches through `Abandon`.

**What is not proved.** Atomic commit and admission, flock semantics, fresh non-wrapping generations, correct eligibility and issuer selection, that the record's fields are immutable, one owner per slot, and the grant-epoch versus token-revision split (the model uses one monotonic generation counter and collapses both granularities). Also out of the abstraction: discovery ordering and same-origin policy, PKCE arithmetic, `state`/`iss` comparison, the loopback listener, browser interaction, response bytes, TLS, wall-clock deadlines, OS credential store behavior, scope handling, multiple servers, multiple resources per server, and any second authorization server. The model assumes a lock is released only together with the memory of the request it guarded; a design that releases the lock before persisting needs its own argument.

## Out of scope, and what that leaves unverified

Not implemented and not claimed: Client ID Metadata Document hosting, `private_key_jwt` client authentication, pushed authorization requests, device authorization, DPoP or mTLS sender-constrained tokens, token exchange, step-up scope escalation, dynamic client management (`registration_client_uri`), multi-account credential storage, OIDC `id_token` validation or user identity, and OAuth for stdio servers. An authorization server that requires any of the first two cannot be used with Nexi.

Consequently nothing here shows interoperation with a real third-party authorization server or MCP server: all testing is expected to use local mock peers. Findings from a spec page are read facts about that page, not measurements of a live server.
