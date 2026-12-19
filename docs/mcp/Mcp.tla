----------------------------- MODULE Mcp -----------------------------
EXTENDS Naturals
CONSTANT Limit
VARIABLES rev, mode, draft, probe, catalog, ticket, flight
vars == <<rev, mode, draft, probe, catalog, ticket, flight>>
Modes == {"absent", "disabled", "blocked", "enabled"}
\* Zero means no owner. A positive generation is never reused.
Init == /\ rev = 1 /\ mode = "absent"
        /\ draft = 0 /\ probe = 0 /\ catalog = 0 /\ ticket = 0 /\ flight = 0

Open == /\ draft = 0 /\ draft' = rev
        /\ UNCHANGED <<rev, mode, probe, catalog, ticket, flight>>
Dismiss == /\ draft # 0 /\ draft' = 0
           /\ UNCHANGED <<rev, mode, probe, catalog, ticket, flight>>
\* Save and CLI/external reconciliation share the same invalidation barrier.
\* enabled -> enabled also models replacing an endpoint or credentials.
Commit == /\ rev < Limit /\ rev' = rev + 1
          /\ mode' \in Modes /\ (mode' # mode \/ mode = "enabled")
          /\ catalog' = 0 /\ UNCHANGED <<probe, ticket, flight>>
External == Commit /\ UNCHANGED draft
Save == /\ draft # 0 /\ draft = rev /\ draft' = 0 /\ Commit

Start == /\ mode = "enabled" /\ catalog = 0 /\ probe = 0
         /\ probe' = rev /\ UNCHANGED <<rev, mode, draft, catalog, ticket, flight>>
Finish == /\ probe # 0 /\ probe' = 0
          /\ catalog' \in (IF probe = rev THEN {0, probe} ELSE {0})
          /\ UNCHANGED <<rev, mode, draft, ticket, flight>>
\* A ticket represents one approved immutable invocation, not a server grant.
Approve == /\ catalog # 0 /\ ticket = 0 /\ ticket' = catalog
           /\ UNCHANGED <<rev, mode, draft, probe, catalog, flight>>
Drop == /\ ticket # 0 /\ ticket' = 0
        /\ UNCHANGED <<rev, mode, draft, probe, catalog, flight>>
Send == /\ ticket # 0 /\ flight = 0 /\ ticket = catalog
        /\ flight' = ticket /\ ticket' = 0
        /\ UNCHANGED <<rev, mode, draft, probe, catalog>>
\* Local completion includes timeout/cancel; stale payloads must be discarded.
Settle == /\ flight # 0 /\ flight' = 0
          /\ UNCHANGED <<rev, mode, draft, probe, catalog, ticket>>
Next == Open \/ Dismiss \/ External \/ Save \/ Start \/ Finish \/ Approve \/ Drop \/ Send \/ Settle
Spec == Init /\ [][Next]_vars /\ WF_vars(Settle) /\ WF_vars(Finish)

Types == /\ rev \in 1..Limit /\ mode \in Modes
         /\ {draft, probe, catalog, ticket, flight} \subseteq 0..rev
Fresh == catalog = 0 \/ (catalog = rev /\ mode = "enabled")
NoOverwrite == [][(draft # 0 /\ draft' = 0 /\ rev' # rev) => draft = rev]_vars
Authorized == [][(flight = 0 /\ flight' # 0) =>
                  (mode = "enabled" /\ ticket = rev /\ catalog = rev /\
                   flight' = rev /\ ticket' = 0)]_vars
NoBlockedStart == [][(probe = 0 /\ probe' # 0) => mode = "enabled"]_vars
Drains == ((flight # 0) ~> (flight = 0)) /\ ((probe # 0) ~> (probe = 0))
=======================================================================
