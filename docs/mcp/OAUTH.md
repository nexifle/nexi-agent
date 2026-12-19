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
| Client type | Native public client. No client secret is requested, stored or used. `token_endpoint_auth_method` is `none`. |
| Registration | Pre-registered `client_id` from configuration first; Dynamic Client Registration (RFC 7591) as fallback when the authorization server advertises `registration_endpoint`; otherwise a safe error. Client ID Metadata Documents are specified but cannot be used: they require the client to host an HTTPS document, which a local CLI does not do. DCR is deprecated by 2026-07-28 and is kept only as the compatibility path. |
| Discovery | RFC 9728 protected-resource metadata from the 401 challenge, else well-known path-inserted then root; then RFC 8414 and OIDC discovery in the stated order. |
| PKCE | Mandatory `S256`. A server whose metadata omits `code_challenge_methods_supported` is refused. |
| Redirect | `http://127.0.0.1:{port}/callback` only, listener bound to loopback for one request, exact path, single-use `state`, `iss` validation, 300 s window. |
| Token binding | `resource` (RFC 8707) on authorization, code exchange and refresh; tokens are keyed by (server, resource, client profile) and never reused for another issuer or resource. |
| Rotation | Refresh under a cross-process record lock held across the request, re-read, compare-and-swap persist. Reuse of a consumed refresh token is treated as fatal for the grant. |
| Revocation | RFC 7009 best effort on logout; local tokens are deleted regardless of the outcome. |
| Storage | Tokens only in the credential store. Never `mcp.toml`, the session snapshot, the journal or the transcript. |
| Scope escalation | None automatic. `403` is reported as insufficient permission; the operator re-logs in explicitly. |

## O1 — discovery

A single, bounded, *read-only* discovery request is sent to the MCP endpoint without a token: `server/discover` with the modern `_meta` shape, capped at 5 s. It is never `tools/call`. A 2xx response with a valid JSON-RPC result means the endpoint is anonymous and no login is offered. A 2xx response whose body is a JSON-RPC error or is unparseable is **not** evidence of an anonymous endpoint — a server that does not implement the probe method answers that way — so the profile continues with metadata discovery and uses only a 401/403 `WWW-Authenticate` challenge. A transport failure on the probe (refused connection, TLS or address-policy refusal, timeout) is likewise never an anonymous verdict: discovery continues, and if no metadata document succeeds the transport error itself is reported, not "metadata unavailable". Challenge and metadata are resolved in this order, stopping at the first 200 response that validates:

1. The `resource_metadata` URL from the `WWW-Authenticate: Bearer` challenge of the 401/403 response, when present and valid.
2. `https://{host}/.well-known/oauth-protected-resource{path}` — the MCP endpoint path with any trailing slash removed before insertion — only when the resource has a nonempty path.
3. `https://{host}/.well-known/oauth-protected-resource` (root).

Protected resource metadata validation (RFC 9728 §3.3): `resource` must be identical to the identifier used to build the URL — the MCP request URL for the header form, the resource identifier for the well-known form. Comparison is done on the RFC 3986 normalized form of both values: lowercase scheme and host and removal of the default port for the scheme are the only tolerances, so a server may spell `https://host/mcp` either way. The path must match exactly; `mcp/` and `mcp` are different resources, and an absent path and `/` are the same because URI parsing makes both `/`. A mismatch rejects that document; the client does not silently try a different document. `authorization_servers` must be present and nonempty and each entry must be an absolute HTTPS URL with no query, fragment or userinfo.

Authorization server metadata, per selected issuer, in priority order:

| Issuer form | Candidates in order |
|---|---|
| With path, e.g. `https://as.example/tenant1` | `/.well-known/oauth-authorization-server/tenant1`, `/.well-known/openid-configuration/tenant1`, `/tenant1/.well-known/openid-configuration` |
| Without path, e.g. `https://as.example` | `/.well-known/oauth-authorization-server`, `/.well-known/openid-configuration` |

Required validation before use: `issuer` byte-identical to the issuer used to build the well-known URL (no case folding, no default-port elision, no trailing-slash or percent-encoding normalization); `authorization_endpoint` and `token_endpoint` present and HTTPS; `code_challenge_methods_supported` present and containing `S256` — if absent on either OAuth or OIDC metadata, the client MUST refuse to continue; `token_endpoint_auth_methods_supported`, when present, containing `none` (absent means the RFC 8414 default `client_secret_basic`, which a public client cannot satisfy: the attempt is surfaced as a safe error, never resolved by inventing a secret). Recorded for later use: `authorization_response_iss_parameter_supported` (default false), `revocation_endpoint`, `registration_endpoint`, `scopes_supported`. Pushed authorization requests, device authorization, DPoP/mTLS-bound tokens and `private_key_jwt` are not used.

Choosing among several `authorization_servers`: every entry is validated, then the first valid entry is used. The profile defines no operator-pinned issuer in v1; if one is added, the caller checks the pin against this list before a login starts and the login layer keeps taking the first valid entry. The choice is persisted with the login. A later protected-resource document that no longer lists the recorded issuer makes the stored login unusable: the client requires a new login instead of moving credentials to another authorization server. Client credentials are never reused across issuers (2026-07-28, SEP-2352).

All metadata, token and revocation requests follow the transport policy of [PROTOCOL.md](PROTOCOL.md) P2: no redirects, no implicit proxies, resolved-address validation, HTTPS only. Plain numeric loopback HTTP is accepted by the endpoint URL validator so local mock authorization servers can be tested; the shipped configuration never selects a plain HTTP resource with `stored` or `oauth` (see [implementation status](README.md#implementation-status) and `store.rs` validation).

## O2 — client registration

Priority, matching the 2026-07-28 registration order:

1. **Pre-registered** — `auth = { kind = "oauth", client_id = "..." }`. The value is used verbatim. When it fails, the failure is surfaced; there is no fallback to registration, because a wrong pre-registered client is an operator error, not an invitation to create another one. Pre-registered credentials are specific to one authorization server; a mismatch with the discovered issuer is an error, not a silent retry.
2. **Client ID Metadata Documents** — not used by Nexi, for the reason in O0. A configured `client_id` that happens to be an HTTPS URL is simply passed through.
3. **Dynamic Client Registration** — used only when no `client_id` is configured and the metadata advertises `registration_endpoint`. The request is JSON: `application_type: "native"` (required by 2026-07-28; omitting it defaults to `web` and breaks loopback redirects on OIDC servers), `token_endpoint_auth_method: "none"`, `grant_types: ["authorization_code", "refresh_token"]`, `response_types: ["code"]`, `redirect_uris` with the exact loopback URI including its port, `client_name: "Nexi Agent"`, no scope. Any `client_secret`, `registration_access_token` or `registration_client_uri` in the response is discarded and never stored: the client stays public and there is no dynamic client management in v1. A rejection (including OIDC redirect-URI constraints) is reported as a safe error without an automatic retry using a different `application_type`.
4. Otherwise the login fails with "this server requires a pre-registered client id".

Registration state is keyed by issuer alone. Registration is not a grant: it authorises nothing until the operator completes a login.

## O3 — authorization request, PKCE, state, loopback

- PKCE: `code_verifier` is 32 random bytes from the OS generator, base64url without padding (43 characters, inside the RFC 7636 43–128 grammar); `code_challenge` is unpadded base64url of SHA-256 over the ASCII verifier; `code_challenge_method=S256`. `plain` is never used.
- The authorization request carries `response_type=code`, `client_id`, `redirect_uri`, `code_challenge`, `code_challenge_method`, `resource`, and `state`; `scope` per O5.
- `state` is 32 random bytes, single-use, bound to the same per-request record as the verifier and the recorded issuer (see O4). A callback with a missing or different `state` is rejected before the code is looked at, and the code is never exchanged.
- **One attempt per server.** Starting a login cancels the previous attempt: its listener is closed and its verifier, state and recorded issuer are dropped. A callback for a cancelled or superseded attempt has no effect.
- **Listener.** Bound to `127.0.0.1` on an ephemeral port (a configured fixed port is allowed), never `0.0.0.0`, never a public interface. It accepts exactly one request to the exact `/callback` path; anything else gets a plain 404 and the listener keeps waiting until the deadline. The response body is static HTML: no query text, no `error_description` and no server-supplied string is reflected. The listener stops on the first accepted callback, on cancel and on the deadline.
- Before opening a browser the operator sees the MCP resource URL, the discovered issuer (`scheme://host[:port]/path`) and the requested scope. The login entry point receives those three values together with the authorization URL from the discovery it already ran, so a caller never repeats discovery or opens a browser before the summary is on screen. When no browser can be opened, the authorization URL is shown so the operator can open it elsewhere; the URL is not written to the journal.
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
4. Exchange at the token endpoint: `grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`, `resource` — identical to the values used in the request. No client secret, no `client_assertion`.

Token response: `access_token` is required, nonblank and header-safe; `token_type` must be `Bearer`, case-insensitive, otherwise the response is refused; `expires_in`, when present, sets `expires_at = now + expires_in` in Unix seconds; `refresh_token` is stored when present and a missing one is never an error; the granted `scope` is recorded. A token response whose `scope` names a scope outside the requested set is refused as a safe error rather than accepted: the client records the granted set and never takes a wider grant without a new login. `id_token` and any OIDC material are ignored: Nexi authenticates the client, not the user.

## O5 — resource and scope

- `resource` is the RFC 3986 normalized form of the MCP endpoint URL: lowercase scheme and host, no default port for the scheme (`https://docs.example.org/mcp`, never `https://docs.example.org:443/mcp`), a root path omitted (`https://docs.example.org`, not `https://docs.example.org/`), no query, no fragment. It is sent on the authorization request, the code exchange and every refresh, and it does not change for the life of the grant. The configuration file and the server entry keep their own display form; the OAuth resource string is derived from the endpoint and is a separate value from it, so the credential identity binds the endpoint, not the spelling. An authorization server that demands a different resource requires a new login.
- Tokens are accepted only for the (issuer, resource, client profile) they were issued for. An access token is never sent to another server, another resource, or the provider API.
- Initial `scope`: the `scope` from the 401 `WWW-Authenticate` challenge when present; otherwise `scopes_supported` from the protected-resource metadata when present; otherwise the parameter is omitted entirely. The challenge set is authoritative for the current operation and need not be a subset of `scopes_supported`. When a set is being requested, `offline_access` is added if and only if the authorization server lists it in `scopes_supported`. When no set is known, the parameter is omitted even if the server lists `offline_access`: sending `scope=offline_access` alone would narrow the request to that one scope on an authorization server that treats the parameter as the full requested set.
- `403` with `error="insufficient_scope"` is reported as insufficient permission. The client does not start a step-up authorization, does not retry the call and does not widen scope on its own; the operator re-logs in explicitly when they want the extra permission. This is narrower than the MCP guidance that clients SHOULD attempt step-up, and it is deliberate: silent re-authorization mid-call would interleave a browser prompt with a queued tool approval.

## O6 — refresh rotation and revocation

Rotating refresh tokens are the correctness-critical part of this profile. Per OAuth 2.1 §4.3.1 an authorization server that rotates must revoke the whole grant when a consumed refresh token is presented again, so a second process or a retried request that presents a stale token destroys a live session. The client therefore treats the credential record as the single source of truth:

1. Take the per-record cross-process lock (private sibling lock file in the config directory, same discipline as [PROTOCOL.md](PROTOCOL.md) C2 persistence).
2. Re-read the record under the lock. Use the refresh token from the record, never the in-memory copy.
3. If the record is absent, or its token is not the one the authorization server still accepts, do not refresh: fail closed (O7).
4. Send the refresh (`grant_type=refresh_token`, `refresh_token`, `client_id`, `resource`). The lock is held across this request.
5. Persist the response with a compare-and-swap on the expected record plus a monotonic token revision; release the lock.

Consequences that the model in O8 checks:

- **Stale failure.** `invalid_grant` (or a 400 with that code) ends the grant: the record is deleted **only if it is still the record this request used**, the in-memory session is dropped and the server becomes "authorization expired, log in again". A late failure from a stale token must never delete a newer record written by another process.
- **Late rotation.** A successful rotation that arrives after the record was cleared must not resurrect the session. The compare-and-swap makes that write fail.
- **Crash mid-refresh.** If a process dies with the lock held, the OS releases the lock but the record may still hold the token the authorization server has already consumed. The next process sees a record that matches nothing the server accepts and fails closed to "login required" rather than presenting the consumed token.
- **Ambiguous outcome** (timeout, disconnect, 5xx): the result is unknown. The client re-reads the record under the lock; if the record moved it adopts the new value; if not it retries at most once, then reports a safe error and **keeps** the record.
- **Rotation keeps the old refresh token when the response omits one** (OAuth 2.1 §4.3.2), and the access token is replaced immediately.
- Proactive refresh happens when 60 s or less remain before `expires_at`; without `expires_in` the client refreshes only on a 401. A 401 triggers at most one refresh, and a `tools/call` is not retried automatically after an ambiguous outcome — the existing [PROTOCOL.md](PROTOCOL.md) R2 rule still applies.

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
| `grant_epoch` | Envelope field, incremented on login and logout only; an older epoch is a dead grant |
| `token_revision` | Envelope field, incremented on every persisted refresh; the compare-and-swap witness |

Registration state (issuer → client_id, redirect URIs) is separate and keyed by issuer alone. Tokens, codes, verifiers, state and client secrets never appear in `mcp.toml`, the session snapshot, the journal, the transcript or the command log. Changing the endpoint, the client profile or the name requires a new login; an unrelated edit does not.

**Deadlines** (absolute, not reset by progress):

| Step | Budget |
|---|---|
| Unauthenticated discovery request | 5 s |
| Each metadata fetch; fetch count per discovery | 5 s; at most 4 |
| Whole discovery | 12 s |
| Browser and callback window (configurable 30–600 s) | 300 s |
| Token request, refresh request | 15 s each |
| Revocation | 10 s |
| Cross-process lock wait | 5 s, then fail without spinning |
| Proactive refresh skew | 60 s before `expires_at` |

**Cancellation.** Cancelling a login or refresh — operator cancel, session stop, server retired, panel dismissed, process exit — closes the listener, aborts the request in flight and writes nothing. An aborted token request may already have been processed by the server, so its response is treated as unknown and never reused with the same code.

**Scrubbing.** `access_token`, `refresh_token`, the authorization code, `code_verifier`, `state`, any `client_secret` and every full authorization or callback URL with a query string are secrets in logs, errors, UI, journal and archived output. Safe to display: endpoint `scheme://host[:port]/path`, issuer, resource, `client_id`, granted scope and a fixed client-chosen reason string. Peer-supplied `error_description`, `WWW-Authenticate` text and metadata strings are scrubbed like any other peer text.

**Failure states** — what the operator sees and what the manager does:

| Condition | Operator sees | Manager does |
|---|---|---|
| No record for a server whose `auth` is `stored`/`oauth` | "login required" | Blocks that server only; retires aliases and pending approvals |
| `invalid_grant`, or a record the server no longer accepts | "authorization expired, log in again" | Deletes the record via compare-and-swap, drops the session, cancels affected work, no restart loop |
| `401` after one refresh | "authentication required" | No automatic `tools/call` retry |
| `403`, including `insufficient_scope` | "insufficient permission" | No escalation, no retry |
| Issuer change or issuer no longer listed | "authorization server changed, log in again" | Refuses the old credentials, requires a new login |
| Missing `code_challenge_methods_supported`, missing `none` auth method, registration rejected, `state`/`iss` mismatch | fixed reason, attempt ended | No token stored |

## O8 — model checking

[OAuth.tla](OAuth.tla) with [OAuth.cfg](OAuth.cfg) abstracts the token lifecycle of one server, one resource, one shared credential record and two processes. Design evidence only: it does not verify the Rust implementation, byte-level protocol behavior or wall-clock deadlines.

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

`WF_vars` on the rotation/rejection/abandonment and login-completion actions stands for local deadlines and cancellation. `Drains` therefore requires a deadline path independent of the peer; it does not prove a wall-clock deadline, remote termination, eventual approval, or that a queued login is ever started.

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
