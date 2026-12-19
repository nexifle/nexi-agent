------------------------------ MODULE OAuth ------------------------------
(***************************************************************************)
(* Abstract token lifecycle for the Nexi MCP OAuth profile (docs/mcp/       *)
(* OAUTH.md). One authorization server, one protected resource, one shared  *)
(* credential record (the OS credential store entry) and two processes.     *)
(*                                                                          *)
(* A refresh token is identified by the non-reused generation that issued   *)
(* it, so `store`, `srv` and `held[p]` can hold a generation instead of a   *)
(* byte string. Zero means "no token in this slot", never a valid           *)
(* generation. `srv` is the generation the authorization server still       *)
(* accepts; `store` is the generation in the shared record; `held[p]` is    *)
(* what process p remembers.                                                *)
(*                                                                          *)
(* The model exists to check the races that a second process, a revocation  *)
(* or a crash can create: rotation reuse, dispatch after revocation or      *)
(* logout, blind record writes, resurrection of a cleared record, stale     *)
(* callbacks and unfinished attempts. Discovery, PKCE arithmetic, the       *)
(* loopback listener, browser interaction, scope step-up, bytes on the wire *)
(* and wall-clock deadlines are outside this abstraction.                   *)
(***************************************************************************)
EXTENDS Naturals

CONSTANT Limit
Procs == 1..2
Phases == {"idle", "login", "sent", "got"}

VARIABLES gen, store, srv, active, lock, held, phase, resp, used

vars == <<gen, store, srv, active, lock, held, phase, resp, used>>

\* `gen`        last generation ever issued
\* `store`      generation in the shared credential record (0 = record absent)
\* `srv`        generation the authorization server still accepts (0 = none)
\* `active`     the authorization grant is live at the authorization server
\* `lock`       cross-process record lock (0 = free, p = held by process p)
\* `held[p]`    generation process p holds in memory (0 = no session)
\* `phase[p]`   "idle", "login" (waiting for the callback), "sent" (refresh
\*              request in flight), "got" (rotation received, not persisted)
\* `resp`       generation returned by the rotation in progress (0 = none)
\* `used`       toggled whenever a process would dispatch an MCP request

Init ==
  /\ gen = 0
  /\ store = 0
  /\ srv = 0
  /\ active = FALSE
  /\ lock = 0
  /\ held = [p \in Procs |-> 0]
  /\ phase = [p \in Procs |-> "idle"]
  /\ resp = 0
  /\ used = FALSE

\* The token a process p has sent to the authorization server, if any.
SentToken(p) == IF phase[p] = "got" THEN resp ELSE held[p]

(***************************************************************************)
(* Login: one attempt slot per server. Starting an attempt cancels any      *)
(* other pending attempt, the attempt owns the loopback listener and its    *)
(* single-use state, and only the attempt that is still pending may install *)
(* a session. A callback that arrives after cancellation or a newer attempt *)
(* therefore has no effect.                                                 *)
(***************************************************************************)
BeginLogin(p) ==
  /\ phase[p] = "idle"
  /\ gen < Limit
  /\ phase' = [q \in Procs |-> IF q = p THEN "login"
                                 ELSE IF phase[q] = "login" THEN "idle" ELSE phase[q]]
  /\ UNCHANGED <<gen, store, srv, active, lock, held, resp, used>>

CancelLogin(p) ==
  /\ phase[p] = "login"
  /\ phase' = [q \in Procs |-> IF phase[q] = "login" THEN "idle" ELSE phase[q]]
  /\ UNCHANGED <<gen, store, srv, active, lock, held, resp, used>>

\* Code exchange under the record lock: a new grant replaces the record.
FinishLogin(p) ==
  /\ phase[p] = "login"
  /\ lock = 0
  /\ gen < Limit
  /\ gen' = gen + 1
  /\ srv' = gen + 1
  /\ store' = gen + 1
  /\ active' = TRUE
  /\ held' = [held EXCEPT ![p] = gen + 1]
  /\ phase' = [q \in Procs |-> IF phase[q] = "login" THEN "idle" ELSE phase[q]]
  /\ UNCHANGED <<lock, resp, used>>

\* A process picks up the stored session (startup or a re-read after a
\* revocation-free observation).
Read(p) ==
  /\ phase[p] = "idle"
  /\ held[p] = 0
  /\ store # 0
  /\ held' = [held EXCEPT ![p] = store]
  /\ UNCHANGED <<gen, store, srv, active, lock, phase, resp, used>>

(***************************************************************************)
(* Refresh under the cross-process lock. The lock is taken before the       *)
(* record is read and released only after the rotated token has been        *)
(* persisted, so a second process cannot observe an intermediate state and  *)
(* present a consumed refresh token.                                        *)
(***************************************************************************)
Refresh(p) ==
  /\ phase[p] = "idle"
  /\ lock = 0
  /\ held[p] # 0
  /\ held[p] = store        \* use the record's token, never the memory copy
  /\ active
  /\ held[p] = srv          \* never present a token the server consumed
  /\ lock' = p
  /\ phase' = [phase EXCEPT ![p] = "sent"]
  /\ UNCHANGED <<gen, store, srv, active, held, resp, used>>

\* The authorization server rotates: the previous refresh token is consumed.
Rotate(p) ==
  /\ phase[p] = "sent"
  /\ lock = p
  /\ held[p] = srv
  /\ active
  /\ gen < Limit
  /\ gen' = gen + 1
  /\ srv' = gen + 1
  /\ resp' = gen + 1
  /\ phase' = [phase EXCEPT ![p] = "got"]
  /\ UNCHANGED <<store, active, lock, held, used>>

\* Persist with a compare-and-swap: the record must still hold the token
\* this refresh used, and the returned token must still be the server's
\* current one, otherwise the result is discarded instead.
Persist(p) ==
  /\ phase[p] = "got"
  /\ lock = p
  /\ resp # 0
  /\ held[p] = store
  /\ held[p] # 0
  /\ active
  /\ resp = srv
  /\ store' = resp
  /\ held' = [held EXCEPT ![p] = resp]
  /\ phase' = [phase EXCEPT ![p] = "idle"]
  /\ resp' = 0
  /\ lock' = 0
  /\ UNCHANGED <<gen, srv, active, used>>

\* Local abandonment: deadline, cancellation or process death. The lock is
\* released and memory is discarded; nothing is written. A lost response is
\* an unknown outcome, so the next attempt must start from the record.
Abandon(p) ==
  /\ lock = p
  /\ phase[p] \in {"sent", "got"}
  /\ lock' = 0
  /\ resp' = 0
  /\ held' = [held EXCEPT ![p] = 0]
  /\ phase' = [phase EXCEPT ![p] = "idle"]
  /\ UNCHANGED <<gen, store, srv, active, used>>

\* invalid_grant: the authorization server rejects the presented token and
\* revokes the grant (rotation reuse detection, expiry, administrator
\* action). The local record is cleared only if it is still the record this
\* process was working with; a newer record written by another process
\* survives.
Reject(p) ==
  /\ lock = p
  /\ phase[p] \in {"sent", "got"}
  /\ (SentToken(p) # srv \/ ~active)
  /\ lock' = 0
  /\ srv' = 0
  /\ active' = FALSE
  /\ resp' = 0
  /\ phase' = [phase EXCEPT ![p] = "idle"]
  /\ held' = [held EXCEPT ![p] = IF held[p] = store THEN 0 ELSE held[p]]
  /\ store' = IF held[p] = store THEN 0 ELSE store
  /\ UNCHANGED <<gen, used>>

\* The authorization server revokes the grant on its own (password change,
\* logout at the authorization server, idle expiry).
Expire ==
  /\ srv # 0
  /\ srv' = 0
  /\ active' = FALSE
  /\ UNCHANGED <<gen, store, lock, held, phase, resp, used>>

\* The record no longer matches the token the server accepts (for example
\* after a crash between rotation and persist): fail closed and require a new
\* login. Only the process that holds that exact record may clear it.
Drop(p) ==
  /\ phase[p] = "idle"
  /\ lock = 0
  /\ held[p] # 0
  /\ held[p] = store
  /\ held[p] # srv
  /\ store' = 0
  /\ held' = [held EXCEPT ![p] = 0]
  /\ UNCHANGED <<gen, srv, active, lock, phase, resp, used>>

\* The process observes that its in-memory session no longer matches the
\* record (another process logged in, rotated or logged out).
Forget(p) ==
  /\ phase[p] = "idle"
  /\ held[p] # 0
  /\ held[p] # store
  /\ held' = [held EXCEPT ![p] = 0]
  /\ UNCHANGED <<gen, store, srv, active, lock, phase, resp, used>>

(***************************************************************************)
(* Operator logout: an explicit action on the server entry, not on one      *)
(* process's session, so it always clears the record. Revocation at the     *)
(* authorization server is best effort and only affects the grant whose    *)
(* token is the record's token.                                             *)
(***************************************************************************)
Logout ==
  /\ \A p \in Procs : phase[p] \in {"idle", "login"}
  /\ lock = 0
  /\ store # 0
  /\ store' = 0
  /\ lock' = 0
  /\ srv' = IF srv = store THEN 0 ELSE srv
  /\ active' = IF srv = store THEN FALSE ELSE active
  /\ UNCHANGED <<gen, held, phase, resp, used>>

\* Logout when the authorization server has no revocation endpoint: the local
\* record disappears, the grant stays live at the server until it expires.
LogoutLocal ==
  /\ \A p \in Procs : phase[p] \in {"idle", "login"}
  /\ lock = 0
  /\ store # 0
  /\ store' = 0
  /\ lock' = 0
  /\ UNCHANGED <<gen, srv, active, held, phase, resp, used>>

(***************************************************************************)
(* Dispatch: the only way an MCP request carries a token. It requires a     *)
(* live grant, the server's current generation, the record's current        *)
(* generation and the process's own session to be that same generation.    *)
(***************************************************************************)
Use(p) ==
  /\ phase[p] = "idle"
  /\ held[p] # 0
  /\ held[p] = store
  /\ held[p] = srv
  /\ active
  /\ used' = ~used
  /\ UNCHANGED <<gen, store, srv, active, lock, held, phase, resp>>

PStep(p) ==
  BeginLogin(p) \/ CancelLogin(p) \/ FinishLogin(p) \/ Read(p) \/ Refresh(p)
  \/ Rotate(p) \/ Persist(p) \/ Abandon(p) \/ Reject(p) \/ Drop(p) \/ Forget(p)
  \/ Use(p)

Next == PStep(1) \/ PStep(2) \/ Logout \/ LogoutLocal \/ Expire

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Rotate(1) \/ Rotate(2) \/ Reject(1) \/ Reject(2)
                   \/ Abandon(1) \/ Abandon(2))
        /\ WF_vars(CancelLogin(1) \/ CancelLogin(2)
                   \/ FinishLogin(1) \/ FinishLogin(2))

(***************************************************************************)
(* Obligations. Each one restates a rule of the profile independently of    *)
(* the guard that implements it.                                            *)
(***************************************************************************)
Types ==
  /\ gen \in 0..Limit /\ store \in 0..Limit /\ srv \in 0..Limit /\ resp \in 0..Limit
  /\ active \in BOOLEAN /\ lock \in 0..2 /\ used \in BOOLEAN
  /\ \A p \in Procs : held[p] \in 0..Limit /\ phase[p] \in Phases

\* No refresh request ever presents a token the authorization server has
\* already replaced or revoked, and no request goes out without the lock.
\* This is what keeps rotation reuse detection from killing a live grant.
NoReuse ==
  [][\A p \in Procs :
       (phase[p] = "idle" /\ phase'[p] = "sent") =>
         (active /\ srv # 0 /\ held[p] = srv /\ held[p] = store /\ lock' = p)]_vars

\* An MCP request is only dispatched while the grant is live at the server,
\* the record still holds that same generation and the process's session is
\* that generation. Covers revocation, logout in another process, AS-side
\* expiry and a session that a newer login superseded.
Authorized ==
  [][(used' # used) =>
       (\E p \in Procs :
          (phase[p] = "idle" /\ held[p] # 0 /\ held[p] = store
           /\ held[p] = srv /\ active))]_vars

\* The record only changes to a nonempty value either because a login
\* installed a new grant or because the process that held that exact record
\* persisted a rotation. No blind overwrite.
NoBlindWrite ==
  [][(store' # store /\ store' # 0) =>
       ((\E p \in Procs : (held[p] = store /\ held[p] # 0 /\ held'[p] = store'))
        \/ (gen' # gen /\ store' = gen' /\ srv' = gen' /\ active'))]_vars

\* A cleared record is only refilled by a completed login; a late rotation
\* cannot resurrect a session that was logged out or whose record a failure
\* released.
NoResurrect ==
  [][(store = 0 /\ store' # 0) =>
       (\E p \in Procs : (phase[p] = "login" /\ phase'[p] = "idle"
                          /\ gen' # gen /\ store' = gen' /\ srv' = gen'
                          /\ active'))]_vars

\* A callback that is no longer the pending attempt cannot install a session.
\* Cancelled, superseded and replayed callbacks consume nothing.
LoginOnce ==
  [][(gen' # gen /\ store' # store) =>
       (\E p \in Procs : (phase[p] = "login" /\ phase'[p] = "idle"
                          /\ store' = gen' /\ held'[p] = gen'))]_vars

\* Every in-flight refresh and every pending login attempt ends, by a server
\* answer or by a local deadline, cancellation or process death.
Drains ==
  /\ (\A p \in Procs : ((phase[p] = "sent") ~> (phase[p] # "sent")))
  /\ (\A p \in Procs : ((phase[p] = "login") ~> (phase[p] # "login")))

=======================================================================
