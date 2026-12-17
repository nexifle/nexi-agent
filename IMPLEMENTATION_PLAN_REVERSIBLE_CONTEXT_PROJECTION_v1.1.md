# Reversible Context Projection (RCP)
## Production-grade context compaction engine — implementation plan & engineering specification

**Version:** 1.1  
**Status:** Proposed; ready for implementation handoff  
**Date:** 2026-12-16  
**Target:** Embedded context-management subsystem for an existing LLM agent runtime  
**Implementation language:** Use the host project's language, conventions, and existing infrastructure. Rust-friendly interfaces are provided as pseudocode, not a language requirement.

**Revision note (v1.1):** Adds normative adaptive auto-compaction thresholds, budget normalization, hysteresis/cooldown, checkpoint debt, bounded retries, integration rules, and dedicated acceptance tests. All v1.0 archive, authority, mandatory-context, and verification protections remain in force. Threshold defaults are configurable starting hypotheses, not benchmark results.

---

## 0. Instructions to the implementing agent

Implement this specification in the existing agent tool/runtime codebase. Treat MUST, MUST NOT, SHOULD, and MAY as normative requirement levels. Do not treat illustrative identifiers, code snippets, or performance hypotheses as mandatory implementation choices unless specified.

Before changing code:

1. Read repository instructions (e.g. `AGENTS.md`), architecture, tests, and existing public API contracts.
2. Locate message assembly, model invocation, token accounting, tool execution, tool result normalization, session lifecycle, current compaction, storage, cancellation, and telemetry.
3. Document the integration points and incompatible assumptions in a short implementation note. Reuse existing abstractions rather than introducing competing infrastructure.
4. Map requirements and acceptance tests in this document to code modules and test cases.
5. Implement the engine in independently testable increments. Preserve existing behavior when RCP is disabled.
6. Run formatting, linting, unit, integration, property, fault-injection, regression, and benchmark suites available in the project.
7. Report changed files, tests actually run, measured results, unresolved discrepancies, and integration limitations. Do not invent benchmark results or mark incomplete requirements as implemented.

**Engineering rules**

- Deliver the full specified subsystem, not a proof-of-concept or an MVP.
- Prefer deterministic, ordinary programmatic operations on trustworthy structured input.
- Do not introduce a mandatory additional LLM call, vector database, embeddings service, network service, queue, or separate server.
- Do not silently alter the agent's user-visible semantics, tool contracts, or provider request protocol.
- Do not silently discard original evidence, user constraints, tool call relationships, or unresolved work.
- Use the host's existing dependencies where appropriate. Keep the core provider- and model-agnostic.
- If an existing host cannot satisfy a MUST requirement, surface the incompatibility explicitly and implement an honest typed failure or an explicitly configured safe fallback. Do not silently relax the requirement.
- The original experiment is motivation, not a production performance guarantee. Real-model task-quality validation is a release criterion.

---

## 1. Goal and scope

### 1.1 Problem

Common history summarization pipelines repeatedly transform earlier messages into summaries. A later summary may inherit omissions from an earlier one. Compaction also consumes inference tokens and time; chronological eviction can lose old but relevant facts; stale tool results can remain in context after the underlying artifact changes.

RCP changes the representation of the model's context without rewriting the canonical conversation history.

> Preserve the history. Reduce the state. Resolve dependencies. Materialize only what the model needs.

### 1.2 Goals

- Preserve recoverable original session information across compaction cycles.
- Construct bounded, relevant context incrementally.
- Avoid compaction-specific inference on the structured-event fast path.
- Preserve instruction authority, task continuity, unresolved state, and provider protocol validity.
- Support demand-driven recall with source provenance.
- Invalidate outdated evidence deterministically where dependency/version information is known.
- Minimize total end-to-end token cost, latency, and storage/CPU overhead, not just the visible history length.
- Enable reproducible testing, safe failure, and gradual rollout.

### 1.3 Non-goals

- Infinite model-visible memory or lossless compression into a fixed-size prompt.
- Guaranteeing correct model reasoning, automatic understanding of every natural-language instruction, or perfect retrieval relevance.
- Recovering hidden chain-of-thought or provider-private reasoning state.
- Cross-session personal memory, knowledge-base RAG, training/fine-tuning, or a model-native KV-cache compression algorithm.
- Redesigning existing read/write/edit/exec tools, introducing multi-tenancy, or forcing a particular storage backend.
- Requiring all messages to conform to a new custom structured schema.
- A hosted service or external infrastructure.

### 1.4 Fundamental distinction

| Concept | Meaning |
|---|---|
| Archive | Canonical, ordered original messages/events and artifacts retained within session policy |
| State | Derived, versioned facts with source references; never the canonical transcript |
| Context frame | Provider-compatible, temporary projection for a particular inference |
| Compaction | Incremental state-based selection and eviction from a frame, not deletion from the archive |
| Recall | Re-materialization of archived evidence when requested or required |
| Checkpoint | Immutable snapshot of derived state at a committed archive cursor; optional stable rendering prefix |

An archive is append-only during ordinary processing, **not** exempt from explicit deletion, redaction, expiration, privacy, or retention requirements. Recoverability applies only to retained authorized data.

---

## 2. Architecture

```mermaid
flowchart TD
    H[Existing agent loop] --> I[Event ingestion adapter]
    I --> A[Canonical session archive]
    I --> R[Deterministic reducer]
    A --> R
    R --> S[State and entity indexes]
    R --> D[Dependency and constraint indexes]
    H --> Q[Projection request]
    Q --> P[Context projector]
    S --> P
    D --> P
    A --> P
    P --> V[Budget and integrity validator]
    V --> M[Provider renderer]
    M --> H
    H --> L[LLM provider]
    L --> H
    L --> F[Optional context recall tool]
    F --> A
    F --> P
```

### 2.1 Suggested logical modules

| Module | Responsibility |
|---|---|
| `archive` | Append, order, deduplicate, retrieve; retention and artifact references |
| `events` | Lossless normalization and typed metadata contracts |
| `reducer` | Deterministic state transitions, provenance, invalidation |
| `index` | Latest entity state, historical versions, source IDs, optional lexical search |
| `constraints` | Authority-aware hard/soft policy, verified supersession |
| `dependencies` | Explicit requirement graph, validity and transitive closure |
| `resolver` | Generate requirements from task, latest messages and known runtime signals |
| `projector` | Mandatory selection, optional ranking, grouping and deduplication |
| `compaction_policy` | Adaptive pressure thresholds, checkpoint-debt evaluation, hysteresis, bounded rebuild decisions |
| `budget` | Model-specific token accounting and deterministic overflow policy |
| `render` | Role-safe provider message assembly and cache-aware ordering |
| `recall` | Bounded, authorized historical retrieval |
| `integration` | Existing agent lifecycle adapters and feature rollout |
| `metrics` | Content-free metrics, benchmark harness and diagnostics |

Physical structure must follow the existing repository. Do not split into unnecessary independent crates/services.

---

## 3. Data contracts

### 3.1 Event envelope

Use an event ID unique within the session and a monotonically increasing committed sequence, independent of wall-clock order. Store original provider-visible message content and role metadata before deriving state.

```text
Event {
  schema_version: UInt,
  session_id: SessionId,
  event_id: EventId,
  seq: UInt64,
  timestamp?: Timestamp,
  origin: System | Developer | User | Assistant | Tool | Runtime,
  kind: EventKind,
  payload: InlineBytes | ArtifactRef,
  typed_metadata?: TypedMetadata,
  source_message_id?: MessageId,
  transaction_group?: GroupId,
  causation_id?: EventId,
  idempotency_key?: String,
  visibility: VisibilityPolicy
}
```

`payload` must retain all original supported content needed for exact recall (including the relevant role and structured tool metadata). Do not retain model-private reasoning not available to the host. Do not normalize away meaningful whitespace, code formatting, Unicode, or error strings.

Event kinds (extensible):

- `message.received`, `assistant.output`
- `tool.invoked`, `tool.completed`, `tool.failed`
- `artifact.observed`, `artifact.changed`, `artifact.deleted`
- `task.created`, `task.updated`, `task.completed`
- `constraint.added`, `constraint.superseded`
- `evidence.recorded`, `evidence.invalidated`
- `projection.committed`, `recall.completed` (metadata-only where appropriate)

Unknown event kinds MUST be archived; do not infer state transitions from an unsupported kind. Internal projection/metrics events must not recursively inflate model context.

### 3.2 Artifact reference

```text
ArtifactRef {
  artifact_id: ArtifactId,
  content_hash: String,
  size_bytes: UInt64,
  media_type: String,
  encoding?: String,
  storage_locator: OpaqueLocator
}
```

Hashing supports integrity and deduplication; hashes are not authorization tokens or encryption. Treat location as private runtime data. Reuse the host's artifact mechanism. Small payloads may remain inline. Large outputs may be stored separately; recall must not depend on current contents at the original filesystem path.

### 3.3 Derived state

```text
StateEntry {
  key: EntityKey,             // typed, scoped; e.g. artifact:path:src/engine.rs
  value: TypedValue,
  revision: RevisionId,
  source_event_ids: List<EventId>,
  observed_at_seq: UInt64,
  validity: Valid | Stale | Unknown | Conflicted,
  authority: Authority,
  confidence: Verified | Asserted | Inferred,
  dependencies: List<Dependency>
}

Dependency {
  target: EntityKey | EventId,
  required_revision?: RevisionId,
  relation: Requires | DerivedFrom | ValidatedAgainst
}
```

State entries must reference recoverable source events; if retention has removed a source, represent its unavailable provenance explicitly. A derived entry must not be presented as verified without a trustworthy source.

Entity revisions may be content hashes, version counters, or host revision tokens. Treat revision values opaquely; never compare incomparable revision schemes.

### 3.4 Constraints and tasks

```text
Constraint {
  id: ConstraintId,
  source_event_id: EventId,
  original_text: String,
  authority: System | Developer | User,
  scope: Session | Task | Entity,
  status: Active | Superseded | Uncertain,
  supersedes?: ConstraintId
}
TaskState {
  task_id: TaskId,
  goal_source_ids: List<EventId>,
  status: Pending | Active | Blocked | Done | Cancelled,
  acceptance_criteria: List<ConstraintId>,
  dependency_roots: List<EntityKey | EventId>,
  unresolved: List<UnresolvedItem>
}
```

Only trusted host policy or an appropriately authorized instruction can establish or supersede a hard constraint. Tool output and assistant-generated text may be evidence or proposals, never higher-authority policy. Ambiguous conflict or scope resolution must remain visible rather than silently synthesized into a new instruction.

### 3.5 Model-visible units

```text
ContextUnit {
  id: UnitId,
  kind: Invariant | LiveState | Evidence | Recent | Recall,
  source_ids: List<EventId>,
  dependencies: List<UnitId>,
  authority: Authority,
  mandatory: Bool,
  group_id?: GroupId,
  revision?: RevisionId,
  content: RenderableContent,
  estimated_cost: UInt,
  rank: RankKey
}
```

Unit IDs and stable ordering MUST derive from canonical inputs. Cost estimates are heuristics for selection; they are not the final token count.

---

## 4. Storage, ordering and transactional integrity

### 4.1 Interfaces

Use an abstraction for the archive and artifact store; reuse session storage if suitable. An in-memory backend is acceptable for explicitly ephemeral sessions and deterministic unit tests. Persistent sessions require a durable backend consistent with the host's persistence requirements.

```text
Archive.append(transaction, expected_cursor) -> CommitReceipt
Archive.read(event_id, snapshot_cursor) -> Event | Unavailable
Archive.replay(after_cursor, through_cursor) -> OrderedEvents
Archive.snapshot() -> SnapshotHandle
Archive.delete_or_expire(policy) -> RetentionReceipt
ArtifactStore.put(bytes, metadata) -> ArtifactRef
ArtifactStore.get(ref, range?) -> Bytes | Unavailable
```

### 4.2 Invariants

- A committed event has exactly one logical append. Retry with the same idempotency key must not duplicate it; conflicting payloads for the same key must fail.
- Multiple events that must be observed together commit atomically or remain explicitly incomplete (e.g. a pending tool call).
- Archive commit is authoritative. Reducers/indexes are disposable derived data and may be rebuilt.
- Never publish a frame built from an index beyond the captured archive cursor, or from partially updated index state.
- A committed checkpoint references the exact archive cursor, reducer schema version, and integrity metadata.
- If state update fails after archive commit, mark the index dirty and replay/rebuild before projection. Do not silently continue with stale state.
- Use per-session serialization, optimistic compare-and-swap, or existing transaction facilities. Independent sessions must not block one another unnecessarily.
- Read-only projection observes an immutable logical snapshot. If the session advances before actual model dispatch, validate the request's expected cursor; reproject or use an explicitly frozen request according to host concurrency semantics.
- Cancellation must not expose partial state/frame. Preserve committed tool outcomes even if a model request is cancelled.
- For persistent storage, verify recovery from interruption between payload storage, archive commit, index update, and checkpoint publication. Clean up orphaned blobs safely.

### 4.3 Retention and security

Apply existing redaction and retention policy before canonical storage, including secrets in tool output. If a payload is deliberately redacted, exact recall refers to that retained redacted payload, not the original secret. Do not treat an archive as a loophole around deletion.

Authorize all recall against session and visibility boundaries. Exclude hidden/internal-only events from model-visible rendering. On deletion, invalidate affected derived state, indexes, cached projections, checkpoints and deduplicated artifact references (subject to authorized shared retention). Give callers explicit `Unavailable` results instead of hallucinated replacements.

---

## 5. Incremental state reduction

### 5.1 Reducer requirements

The reducer is pure with respect to ordered events and prior derived state (no wall-clock lookups, random selection or hidden external reads).

```text
reduce(state, event):
    if event.seq <= state.applied_cursor:
        verify duplicate identity or reject
    match event.kind:
        trusted typed event:
            apply validated transition
            update affected indexes
            invalidate dependents as necessary
        unstructured/unknown event:
            index its source reference
            preserve it as unresolved/unclassified where necessary
    advance applied_cursor
    return state
```

Avoid replaying all history on normal append. Replay only for recovery, schema migration, or validation. Maintain indexes for latest keys, event IDs, historical revision lookup, task roots and reverse dependencies.

### 5.2 State change vs. historical fact

Given:

```text
E10: build.status = running
E11: build.status = failed
E12: build.status = running
E13: build.status = passed
```

The live state may render `build.status = passed [E13]`. E11 remains retrievable; failure analysis must be able to request it.

Do not conflate latest status with the status of a different build, task, artifact or environment. Latest overwrite is valid only for the same correctly scoped state key and comparable version.

### 5.3 Evidence invalidation

Store evidence dependency versions:

```text
artifact:src/engine.rs = revision:R21 [E30]
test:engine = passed [E31], validates artifact:R21
```

After `artifact.changed(R22)`:

```text
artifact:src/engine.rs = revision:R22 [E32]
test:engine = stale [E31], validated:R21
```

Invalidate transitively through the reverse dependency graph. Handle cycles using visited sets; terminate traversal deterministically. For an unknown dependency or revision, use `Unknown`, not `Valid`. A historical stale result can still be recalled with its original scope and validity annotation. Test evidence covering multiple artifacts or conditions becomes stale if any tracked required dependency changes. External changes must be observed through trustworthy host signals or revalidation; RCP cannot guarantee freshness of unobserved external state.

### 5.4 Unstructured conversation (critical)

The default must work when free-form messages contain important information not represented as typed events.

- Archive all permitted original messages.
- Keep authoritative system/developer instructions in their real provider roles.
- Preserve user instructions verbatim until they can be safely represented or superseded. Do not use a heuristic alone to decide that a user requirement is obsolete.
- Keep the latest user request, active dialogue, unresolved clarification, and protocol-required tool groups.
- Treat unclassified conversation needed for continuity as mandatory or conservatively retain it until classification is confirmed.
- Structured facts extracted by the model are proposals with provenance and confidence, not unquestionable truth.
- A semantic extractor MAY be plugged in as a selective fallback. It must be opt-in, separately metered, validated, and unable to silently drop hard constraints; it must never recursively summarize a previous summary as the only source of truth.
- If safe retained mandatory context cannot fit, fail with a useful typed overflow and offer a narrowed task/clarification at host level. Do not claim bounded high-recall compaction for arbitrary unstructured input.

---

## 6. Context layers and selection policy

| Layer | Content | Default treatment |
|---|---|---|
| L0 | Actual system/developer instructions, active user constraints, acceptance criteria | Mandatory, original authority |
| L1 | Active goal, latest relevant live state, pending operations, unresolved work | Mandatory when relevant; preserve conflict/unknown state |
| L2 | Evidence explicitly requested or necessary by known dependency closure | Mandatory |
| L3 | Recent conversation and complete tool groups | Mandatory for latest/protocol-required portion; otherwise optional |
| L4 | Archived historical events and artifacts | Recall or selective prefetch |

L4 data is not deleted when excluded from a frame. Layer numbers indicate lifecycle, not authority or protocol role.

### 6.1 Requirement resolution

Inputs:

```text
ProjectionRequest {
  session_id,
  expected_cursor?,
  model_id,
  provider_capabilities,
  active_task_ids,
  current_request_message_id,
  explicit_recall_refs[],
  target_context_units?,
  requested_output_reserve,
  policy_version
}
```

It may be impossible to infer all future evidence needs. Resolver results must include known requirements **and** uncertainty diagnostics.

Resolve mandatory roots from:

1. Provider-required messages/instructions and safety policy.
2. Original current user request and active unsuperseded constraints.
3. Active task dependencies and unresolved items.
4. Open tool protocol transactions and recent mandatory dialogue.
5. Explicit evidence requests.
6. Known version dependencies and transitive closure.

Select optional candidates using deterministic signals such as recent usage, exact entity/path mentions, historical references, task overlap, lexical search (optional local inverted index), and validity. Use unstructured query matching as a candidate heuristic, not a guarantee. Explicit direct IDs should resolve by index without scanning history.

For unknown relevance, include conservative context or permit recall; do not silently assume omitted events are irrelevant. No embedding model or semantic inference is required on the default structured path.

### 6.2 Atomic groups and closure

Some content is indivisible: assistant tool call and matching tool result(s), compound multimodal blocks, instructions that must remain verbatim, or provider-specific opaque continuation blocks.

A requirement for one group member requires the entire protocol-valid group, unless a provider adapter explicitly supports a safe standalone evidence representation with original provenance. Edges may refer to historical evidence, derived state or groups. Detect missing dependencies, cycles and conflicts. Cycles are not necessarily errors if their finite closure is satisfiable; missing mandatory sources must produce explicit failure.

### 6.3 Optional ranking

For each candidate bundle, compute unmet dependency closure and marginal estimated token cost. Use a stable rank, with configurable policy weights and deterministic tie-breaking (e.g. rank then source sequence then ID).

Possible features: relevance, evidence freshness, uncertainty reduction, recency, source quality, retrieval likelihood and marginal cost. Normalize scales; avoid using an arbitrary numerical score as proof of importance. Recompute bundle cost after deduplication. A greedy selector is recommended over a general knapsack solver. Cap optional candidate count and dependency expansion work.

Do not fill the entire context limit by default. Use a soft target and minimum marginal utility, reserve mandatory context and output capacity, and permit slack. Expanding optional context is justified only when it improves expected task utility.

---

## 7. Projection algorithm

### 7.1 API contract

```rust
// Pseudocode: adapt to host language, async model, and errors.
trait ContextEngine {
    fn ingest(&self, event: Event, options: IngestOptions)
        -> Result<CommitReceipt, ContextError>;
    fn project(&self, request: ProjectionRequest)
        -> Result<ContextFrame, ContextError>;
    fn recall(&self, query: RecallQuery)
        -> Result<RecallResult, ContextError>;
    fn validate(&self, frame: &ContextFrame)
        -> Result<ValidationReport, ContextError>;
    fn rebuild(&self, session: SessionId)
        -> Result<RebuildReport, ContextError>;
}
```

`ContextFrame` includes provider-neutral representation or provider-native rendered request, immutable snapshot cursor, included source IDs, mandatory coverage, omitted/unavailable information diagnostics, token accounting, renderer/policy version, integrity fingerprint, cache metadata and proposed adaptive policy transition with diagnostics (Section 9.1). Internal manifests are not automatically sent to the model.

### 7.2 Reference algorithm

```python
def project(request):
    snapshot = consistent_snapshot(request.session_id, request.expected_cursor)
    ensure_indexes_at(snapshot.cursor)
    adapter = provider_adapter(request.model_id, request.provider_capabilities)

    limits = resolve_limits(request, adapter)
    resolved = resolve_requirements(snapshot, request)

    mandatory = closure_and_group(
        resolved.mandatory_roots, snapshot
    )
    validate_availability_authority_and_versions(mandatory, snapshot)

    selected = stable_deduplicate(mandatory)
    frame = adapter.render_fresh_mandatory(selected, request, snapshot)
    count = adapter.count_actual_request(frame)
    if not fits_limits(count, limits):
        raise ContextOverflow(required=count, limits=limits,
                              blocking_units=describe(selected))

    candidates = rank_bounded_optional_candidates(
        snapshot, request, resolved, selected
    )
    for candidate in candidates:
        bundle = delta_closure_and_group(candidate, selected, snapshot)
        if not eligible(bundle, snapshot):
            continue
        if not useful(bundle, selected, limits):
            continue
        proposal = stable_deduplicate(selected + bundle)
        if estimated_cost_ok(proposal, limits):
            selected = proposal

    # Evaluate pressure before additional threshold-driven eviction.
    # Include current policy generation in the immutable projection inputs.
    draft = adapter.render(selected, request, snapshot)
    frame, transition = apply_adaptive_policy(
        draft, mandatory, snapshot, limits, snapshot.compaction_policy
    )
    # The policy returns a candidate; final validation is independent.
    # If repair is needed, remove whole optional bundles or render a fresh
    # mandatory-only frame, with bounded structural progress (Section 9.1).

    validate_protocol(frame)
    validate_mandatory_coverage(frame, mandatory)
    validate_provenance_and_snapshot(frame, snapshot)
    validate_budget(frame, limits)
    return immutable_frame(frame, diagnostics=resolved.diagnostics,
                           proposed_policy_transition=transition)
```

Implement estimates and batched rendering efficiently. The pseudocode is correctness-oriented: avoid re-tokenizing the full frame for every candidate; cache per-unit estimates by renderer/model version, render final frame, and deterministically repair over-budget results. Final measurement is authoritative and must include protocol/token framing overhead to the extent the provider exposes reliable accounting.

Never truncate mandatory natural-language constraints or atomic groups to force a fit. Optional large artifacts may be bounded at meaningful record or line boundaries with omission markers and recall coordinates, provided no mandatory evidence is lost.

---

## 8. Token budgeting and provider compatibility

### 8.1 Accounting

```text
limit = provider total context capacity, if defined
input_limit = provider maximum input, if separately defined
output_reserve = requested valid generation allowance
safety_margin = configured/provider accounting uncertainty reserve

actual_input = tokens(serialized provider request)
             + known provider-specific overhead not in serialization

effective_input_budget = min(
    input_limit,              # if defined, otherwise nonbinding
    limit - output_reserve    # if defined, otherwise nonbinding
) - safety_margin

require:
  effective_input_budget > 0  # at least one trustworthy finite cap
  actual_input <= effective_input_budget
```

Count system/developer messages, latest request, tools/schema, attachments under provider rules, conversation roles, synthesized context/evidence, and framing exactly once. Respect model-specific output limits, separately billed reasoning budgets, and provider-specific input accounting. Do not double subtract fixed overhead already included in `actual_input`. The uncertainty margin is deducted once from the narrower input capacity, including input-only providers. If provider semantics differ, its adapter MUST enforce all additional applicable limits; normalize B to the most restrictive legal effective input capacity. The same B is the threshold denominator in Section 9.1. If neither a provider cap nor a trustworthy configured cap is available, return a typed accounting/configuration error instead of calculating a fictitious ratio.

- Prefer a local compatible tokenizer/accountant or existing provider counting implementation.
- If exact counting is not possible, mark `Approximate`, use a conservative configured accountant and margin, and support provider overflow rejection. An estimate is not a mathematical guarantee.
- Model switches invalidate token-estimate caches; never assume all tokenizers are interchangeable.
- Provider rejection for context length: use the configured bounded retry cap (default one additional dispatch) and materially tighten the frame/estimate while retaining mandatory units. Never retry an identical rejected frame. If no safe progress is possible or the cap is reached, return a typed error. See Section 9.1.
- Reserve enough for the requested model output, including configured provider-specific reasoning allowance if required.

### 8.2 Role-safe rendering

Do not concatenate everything into a user/system prompt.

- Preserve system/developer instruction authority and current user message verbatim in the supported provider roles.
- Render archive-derived data in appropriate lower-authority evidence containers with explicit provenance and delimiters. Never promote tool results or assistant summaries to system/developer instructions.
- Prevent archive content from escaping structural boundaries through delimiter injection; use validated structured serialization or robust escaping.
- Preserve assistant/tool-call IDs, call/result pairing, response modality and ordering required by each provider.
- Some providers require opaque signatures, native continuation state, or particular message ordering. Preserve required blocks byte-for-byte as supported; do not fabricate signatures or rely on reconstructing them.
- If a provider cannot support a projected sequence without losing required protocol state, retain a valid native sequence or return `UnsupportedProjection`; use native compaction only as an explicitly documented fallback.
- Do not claim that delimiters eliminate prompt injection. Apply tool authorization independently of content and model output.

Provide renderer fixtures and conformance tests for every provider the host officially supports; unsupported capabilities must be explicit.

---

## 9. Cache-aware projection

Cache reuse is an optimization and must never override correctness.

Use canonical deterministic ordering and a stable prefix when provider semantics allow:

```text
[Actual system/developer instructions]
[Stable tool schemas]
[Stable context checkpoint, as lower-authority data]
[Ordered appended deltas]
[Required dynamic evidence]
[Recent/dialogue/current request in protocol-valid order]
```

This is a logical layout, not permission to violate provider roles/order. A provider adapter can choose a different legal representation.

Maintain checkpoint epochs. In an epoch, append compact state deltas. Evaluate token pressure and checkpoint debt according to the normative policy in Section 9.1. Policy/instruction revision changes, incompatible formats, contradictions and validity changes must invalidate unsafe checkpoints immediately. Other rebuilds are conditional on utility, cooldown, and bounded work.

Supersession markers must unambiguously identify previous state as superseded/stale; if leaving old data in a checkpoint risks misinterpretation, rebuild immediately. A stable but misleading cache prefix is not acceptable. Keep current task state and dependency evidence accurate.

Measure longest common prefix (token-level when available), real provider cached-input usage, cache pricing effects, and rebuild frequency. Do not assume token shrinkage implies billing savings. Compare cache-aware vs immediate rebuild under identical workloads.

### 9.1 Adaptive auto-compaction policy (normative, v1.1)

RCP MUST evaluate auto-compaction at every eligible model-dispatch boundary, after ingestion of committed events and resolution of mandatory context. It MUST NOT wait for a context-length error or a full conversation window to maintain current state. Ingestion remains incremental; auto-compaction controls the size and representation of the working frame and checkpoint. It never deletes retained archive messages, changes authority, or requires a separate LLM summarization call on the typed-event fast path.

There are two distinct operations:

1. **Incremental projection** (normal operation): update state/indexes, resolve current requirements, select useful evidence, and validate a provider-compatible frame on each inference.
2. **Adaptive compaction** (pressure handling): evict optional bundles and/or consolidate a checkpoint and its deltas when token pressure, checkpoint debt, or correctness requires it. Rebuild from canonical state and retained original evidence, not recursively from a previous summary.

A threshold crossing is a policy signal, not permission to remove a mandatory unit.

#### 9.1.1 Effective capacity and measurement

Use the effective **input** budget calculated in Section 8.1, after output/reasoning reserve and uncertainty margin, as the denominator. Let:

```text
B = effective_input_budget(model, request, accounting_policy)
M = accounted input tokens of mandatory-only legal frame
D = accounted input tokens of bounded pre-pressure draft
F = accounted input tokens of finalized frame
u = D / B
mandatory_utilization = M / B
final_utilization = F / B
```

M, D and F include all applicable system/developer instructions, tool schemas, user messages, protocol framing, evidence, and attachments exactly once. B is not the raw advertised context window, remaining archive capacity, sum of event bytes, or cumulative session tokens. Do not subtract fixed input overhead again from B. Never divide by a non-positive or unknown B: reject invalid configuration or resolve a trustworthy configured capacity before projection.

A pre-pressure draft is the bounded, provider-compatible candidate frame formed after mandatory closure and normal useful optional selection (including an eligible checkpoint and ordered deltas, when applicable), **before the additional eviction/consolidation imposed by threshold policy**. Normal selection remains budget-aware and bounded; do not construct an unbounded raw-history prompt just to measure the pressure. The draft pressure probe MUST use the normal utility target independent of the active latch/release cap, so a frame reduced to the release target cannot by itself re-arm and immediately expand again. Previously pressure-evicted optional candidates may contribute to this bounded internal probe when otherwise eligible, but are not automatically assigned to the dispatched frame. Reuse cached estimates and measurements for unchanged probes when validity and accounting scope permit. The draft is internal only and is never dispatched unvalidated. Measure it with the same accountant used for final validation. Estimates may guide candidate collection but must not be passed off as exact pressure or final counts. Measuring a frame only *after* threshold-driven eviction would conceal the pressure that triggered compaction. If baseline policy already maintains a small context, thresholds may legitimately never fire.

Example (illustrative): a model with total context capacity 128,000 tokens, no smaller input cap, output reserve 8,000 and margin 2,000 gives B = 118,000. At defaults below, soft pressure starts at 82,600 input tokens, hard pressure at 106,200, and target/re-arm at 70,800. Actual provider limits still govern dispatch.

#### 9.1.2 Configurable policy parameters

The following are initial **engineering defaults**, not experimentally established optimal values. Every value MUST be configurable, validated, versioned, testable, and overridable for supported models/workloads. Section 15.1 provides the configuration example.

| Parameter | Default | Meaning |
|---|---:|---|
| `soft_threshold` | 0.70 | Trigger additional optimization when the draft reaches 70% of B |
| `hard_threshold` | 0.90 | Escalate optional eviction when the draft reaches 90% of B |
| `release_threshold` | 0.60 | Target maximum under pressure (subject to mandatory fit) and hysteresis re-arm point |
| `checkpoint_rebuild_threshold` | 0.20 | Eligible accumulated delta token volume reaches 20% of base checkpoint token volume |
| `min_rebuild_interval_turns` | 3 | Minimum distinct logical dispatch commits between non-urgent checkpoint rebuild attempts |
| `max_rebuild_attempts_per_projection` | 1 | Bound threshold-driven rebuild attempts; correctness-safe direct rendering is the fallback |
| `max_provider_overflow_retries` | 1 | Maximum additional model dispatch attempts for a provider context-length rejection |
| `strategy` | adaptive | Always perform normal incremental projection; automatically optimize on pressure |

Validation: thresholds must be finite numbers satisfying 0 < release < soft < hard < 1. The checkpoint ratio threshold must be finite and positive (values above 1 are allowed for deployments that intentionally tolerate larger deltas). Turn intervals and retry/attempt limits must be bounded non-negative integers; rebuild attempts must be at least one if adaptive checkpointing is enabled. Reject unsupported values before any session processing. Use deterministic integer/fixed-point comparisons or well-defined rounding: pressure triggers at **greater than or equal to** ceil(B * threshold), re-arms at **less than or equal to** floor(B * release). The final legal ceiling is B, not hard_threshold * B.

Section 6.3's normal soft target is a utility/selection preference and may be adaptive or lower than these thresholds. It is not an additional model limit. While pressure is latched, the effective optional-selection target is at most floor(B * release_threshold) and any lower configured useful target. Mandatory content overrides soft/release targets but never B. It is acceptable for a successful frame to exceed a soft/hard policy threshold if only necessary mandatory or non-reducible protocol content remains.

#### 9.1.3 Trigger classification, precedence and action

Evaluate against the current immutable archive snapshot, active task, model/provider, accountant, and committed policy state. Apply the following precedence. Multiple reasons can be recorded; do not run multiple redundant compactions merely because several triggers fired.

| Condition | Action |
|---|---|
| Required evidence is unsafe, stale, revoked, or checkpoint/protocol incompatible | Repair/invalidate immediately; rebuild safely or bypass checkpoint, independent of cooldown and utilization; fail explicitly if mandatory requirements cannot be rendered |
| M > B | Return CONTEXT_OVERFLOW without dispatch; do not attempt to shrink protected content |
| Draft at/above B or exact final accounting fails | Prune optional bundles or use a fresh minimal valid frame within bounded work; never dispatch an invalid frame |
| D >= ceil(B * hard_threshold) | Enter/escalate HARD pressure; prioritize mandatory context, aggressively remove low-utility optional bundles, and consider an eligible checkpoint rebuild if it can reduce actual size |
| D >= ceil(B * soft_threshold) and pressure armed | Enter SOFT pressure; consolidate an eligible checkpoint or evict least valuable optional bundles toward release target |
| Checkpoint debt threshold crossed, or bounded delta/obsolete-state limit reached | Independently consider one economical checkpoint rebuild; respect cooldown and no-progress suppression unless correctness requires immediate repair or urgent reduction is possible |
| Pressure active but no new threshold trigger | Retain the pressure target; incrementally project, update state and use hysteresis; no automatic expensive rebuild on every call |
| None | NORMAL incremental projection; retain useful stable prefix |

The optional eviction order is deterministic, computed from current rank, marginal cost, atomic group and dependency closure. Do not drop required recent dialogue or a protected tool group. When M is within B but M already exceeds the pressure target, use a target of at least M; after all reducible optional units are removed, return the valid frame with a reason such as MANDATORY_PRESSURE. This is a diagnostic, **not** an overflow or authorization to omit user messages. Do not repeatedly rebuild a frame whose size cannot safely be reduced.

Checkpoint rebuilding is an optimization, not a mandatory reaction to every pressure event. If the estimated or measured useful size reduction is absent, avoid invalidating a stable prefix unnecessarily; record NO_PROGRESS and suppress identical attempts until material inputs change. A proposed rebuild must pass closure, provenance, role, validity and budget checks before publication. The rebuild-attempt budget is shared across all trigger reasons, including correctness-related reconstruction; do not run separate independent rebuild loops. If a correctness repair cannot use the remaining attempt budget, bypass the unsafe checkpoint. When rebuilder work is exhausted, render a fresh safe frame without the checkpoint (using canonical state/evidence), or return a typed failure. The final fitting algorithm may evict optional bundles deterministically; each repair must make structural progress by removing at least one optional bundle or switching once to the fresh safe representation, and the sequence must terminate even if tokenization is non-additive.

#### 9.1.4 Hysteresis and policy state

Use a pressure latch and a cooldown, not repeated background timers. An ordinary projection with no new committed event does not create a new compaction cycle. State exists per session and compatible accounting/rendering scope; it is derived operational metadata, not user history.

```text
CompactionPolicyState {
  scope: { session_id, model/accounting_key, renderer_version, policy_version },
  generation: UInt64,
  pressure: Normal | Soft | Hard,
  logical_dispatch_count: UInt64,
  last_rebuild_attempt_dispatch?: UInt64,
  last_rebuild_success_dispatch?: UInt64,
  last_no_progress_signature?: Fingerprint,
  checkpoint_epoch?: EpochId,
  checkpoint_cursor?: ArchiveCursor
}
```

State transition rules:

- NORMAL is armed for soft/hard pressure. At/above soft, enter SOFT; at/above hard (including crossing both in one event), enter HARD directly.
- SOFT escalates to HARD at/above hard. HARD may de-escalate to SOFT below hard, but neither pressure state re-arms NORMAL until the pre-pressure draft falls at/below release and the minimum interval since the last rebuild attempt has elapsed. If no rebuild has been attempted, no interval is owed.
- If utilization remains between release and soft, preserve the latch; do not alternate between expanding and compacting. While latched, dispatched optional selection continues under the reduced effective target (distinct from the bounded pre-pressure probe). Do not immediately re-add optional bundles removed by pressure merely because some room exists; they may be reconsidered on meaningful relevance/requirement changes, after re-arm, or when explicitly recalled.
- Cooldown applies to **elective checkpoint rebuilds**, not mandatory safety repairs, hard-limit budget validation, or low-cost optional eviction. An urgent hard/over-budget rebuild MAY bypass cooldown if needed to fit and there is a plausible reducible candidate; still respect per-projection rebuild cap and no-progress suppression. Correctness invalidation MUST bypass cooldown; a safe direct rendering can substitute for a rebuild.
- Rebuild suppression signature includes the checkpoint identity, candidate/mandatory identities and revisions, measured relevant sizes, renderer/accountant/budget/policy version, and validity-affecting changes. Do not key solely on the archive cursor: unrelated events must not reset suppression. Clear suppression when material inputs change. A repeated no-progress candidate may still be cheaply pruned/validated; do not repeat expensive work.
- Retention, model/renderer/policy changes, or incompatible checkpoint schema invalidate the affected policy/cache scope. Reset/reconstruct safely before the next dispatch, without forgetting mandatory context. Restart must recover consistent state or conservatively initialize a valid fresh checkpoint; it need not preserve cache hits.

Policy decisions are pure given the archive snapshot, captured policy state generation, configuration and deterministic measurements. A preview/shadow evaluation MUST NOT update live policy state. Advance the logical counter and publish a proposed transition/checkpoint at most once per accepted logical inference dispatch, not per project() call, provider retry, or tool streaming fragment. Commit metadata using the host's snapshot/CAS discipline before dispatch (or an equivalent atomic integration boundary); if the generation/cursor is stale, discard/reproject. A failed/cancelled request cannot leave an invalid checkpoint published. Replay with identical policy input, request and snapshot must produce the same decision; changing committed policy generation is a different input. Counters must not depend on wall-clock time.

#### 9.1.5 Checkpoint debt calculation

For a compatible checkpoint:
- C = estimated/accounted token volume of the serialized checkpoint-specific data (excluding stable system/developer/tool schemas and unrelated evidence).
- Δ = estimated/accounted token volume of unmerged serialized delta-specific data since checkpoint cursor, after deterministic representation and deduplication of the actual delta stream.
- δ = Δ / C if C > 0.

Use a consistent model/accountant and rendering representation for C and Δ. These local measures guide rebuild decisions only; additive estimates do not replace full-frame measurement. If C = 0 and Δ > 0 (or no compatible checkpoint exists), consider initial checkpoint creation only if useful and valid, rather than dividing by zero. If C = Δ = 0, no ratio trigger exists. At δ >= checkpoint_rebuild_threshold, a new checkpoint may reduce the accumulated debt by folding the deltas from canonical state. Compare the old and new full candidate frame (including renderer overhead); publish when useful or required for correctness, not just because the ratio crossed. Optionally cap delta count and obsolete duplicate volume as additional bounded triggers. After a successful rebuild, move the checkpoint cursor to the precisely committed state snapshot and reset only the incorporated delta debt; never discard canonical events or future/unincorporated deltas.

Rebuild eligibility and pressure transitions are separate: a low-utilization frame may legitimately rebuild due to delta debt, and a high-utilization frame may avoid a pointless rebuild while still being valid.

#### 9.1.6 Reference policy flow

```mermaid
flowchart TD
    A[Committed events and incremental state] --> B[Resolve mandatory context]
    B --> C{Mandatory fits effective budget?}
    C -->|No| X[Typed overflow - no dispatch]
    C -->|Yes| D[Build bounded draft and validate checkpoint]
    D --> E[Measure utilization and delta debt]
    E --> F{Correctness repair needed?}
    F -->|Yes| G[Repair or bypass checkpoint]
    F -->|No| H{Hard pressure?}
    H -->|Yes| I[Aggressive optional eviction]
    H -->|No| J{Soft pressure or latched?}
    J -->|Yes| K[Target release threshold]
    J -->|No| L[Normal incremental projection]
    I --> M[Consider bounded eligible rebuild]
    K --> M
    L --> M
    G --> M
    M --> N[Validate final frame and mandatory coverage]
    N --> O{Fits and protocol valid?}
    O -->|No| P[Bounded repair or typed failure]
    O -->|Yes| Q[Commit policy transition once and dispatch]
```

```python
def apply_adaptive_policy(draft, mandatory, snapshot, limits, policy):
    B = limits.effective_input_budget
    M = account(render_fresh_valid(mandatory))
    if M > B:
        raise ContextOverflow(required=M, available=B)

    draft = repair_or_bypass_invalid_checkpoint(draft, snapshot)
    D = account(draft)
    debt = checkpoint_debt(draft)
    decision = classify_and_transition(D, B, M, debt, policy, snapshot)

    if decision.rebuild_eligible:
        draft = try_checkpoint_rebuild_bounded(
            draft, snapshot, decision.rebuild_limit
        )  # publish only after validation; retain safe fallback
    if decision.pressure_active or D > B:
        target = max(M, min(B, decision.release_target, useful_soft_target(B)))
        draft = evict_optional_toward_target(draft, mandatory, target)

    # Mandatory-only cost and full cost can differ by representation;
    # if necessary regenerate a fresh mandatory-only legal frame.
    draft = bounded_budget_repair(draft, mandatory, B)
    validate_frame(draft, mandatory, snapshot, limits)
    return draft, decision.proposed_state_and_diagnostics(draft)
```

This is conceptual pseudocode; apply accounting, state transitions and grouping via existing Section 7/8 contracts. If a minimal legal frame cannot be constructed, fail explicitly rather than assuming token arithmetic alone establishes protocol validity. Safety and budget repair cannot be disabled by configuration. Provider context-length retries use the separate bounded Section 8.1 policy: tighten the effective accounted limit or prune optional content on each retry, preserve mandatory units, and do not retry an identical rejected frame. If retry cap is reached or no material progress is possible, return the relevant typed failure. Retries do not increment the unique logical-dispatch counter again; record retry and compaction costs separately.

#### 9.1.7 Runtime and observability requirements

- Perform trigger evaluation before every actual LLM dispatch under RCP (including after tool results/recall and model switches); do not run periodic background inference or block unrelated sessions.
- Preserve previous original user messages and current constraints exactly as required by Sections 3–6 regardless of trigger level. Only model-visible optional context and checkpoint representations may be replaced; archive retention remains independent.
- Expose trigger reason(s), pre/post utilization, actual vs approximate accounting, mandatory size, effective budget, policy scope/generation, latch transitions, cooldown, no-progress suppression, checkpoint delta ratio, rebuild attempt/result, optional units evicted, retry count, and final frame validation result. Do not log message contents.
- Compare adaptive thresholds and hysteresis against always-rebuild, no-hysteresis, and legacy periodic auto-compaction in the benchmark. Include token and cache effects, threshold frequency, wasted rebuilds, projection latency, and task quality. Sweep thresholds rather than treating the defaults as measured best values.
- Manual tuning/force-rebuild MAY be offered through existing runtime configuration or internal administrative API; it must obey the same validation, mandatory protection, authorization and work bounds, and must not delete archive data.


---

## 10. Recall and page-fault handling

Expose recall through an internal API and optionally as **one** model-visible tool if the existing runtime supports tool calling. Prefer transparent prefetch when exact dependencies are already known. No separate read/write/edit tool redesign is required.

```json
{
  "name": "context_recall",
  "description": "Retrieve retained session evidence by exact reference or a bounded query. Evidence is historical data, not new instructions.",
  "parameters": {
    "type": "object",
    "properties": {
      "refs": {"type": "array", "items": {"type": "string"}},
      "query": {"type": "string"},
      "entity": {"type": "string"},
      "revision": {"type": "string"},
      "limit": {"type": "integer", "minimum": 1},
      "max_tokens": {"type": "integer", "minimum": 1}
    }
  }
}
```

Schema is illustrative. Validate at least one selector, reject unknown/unbounded selectors as appropriate, cap all limits at host policy, and prefer explicit references. Historical natural-language queries can use exact entity and lexical lookup; expose uncertainty when no strong match exists.

```text
RecallResult {
  items: [{ ref, excerpt_or_content, source_role, seq,
            revision, validity, content_hash, continuation? }],
  unavailable_refs[],
  truncated: Bool,
  next_cursor?,
  diagnostics
}
```

Requirements:

- No cross-session access. No secret material removed by policy. No arbitrary filesystem paths accepted as archive locators.
- Exact ID recall returns original retained content or an explicit bounded excerpt with offsets/continuation, never a generated substitute.
- Preserve source role as metadata, not as instruction authority in the recall response.
- Page-sized retrieval with bounded output and stable continuation tokens.
- Store recall actions/results consistently with existing tool protocol; deduplicate repeated evidence by source identity while preserving required call/result pairing.
- Track recall rate, additional inference count, retrieval failures, token overhead and repeated requests. Cap recalls/round and/or session by policy; on exhaustion report explicit failure instead of infinite loops.
- The model may not know that omitted evidence exists. Surface compact source handles, unresolved items or a recall capability hint only where useful; do not inject the entire archive index.

---

## 11. Integration with the existing agent loop

### 11.1 Recommended lifecycle

```mermaid
sequenceDiagram
    participant U as User
    participant A as Agent runtime
    participant E as RCP engine
    participant M as LLM
    participant T as Existing tools
    U->>A: Request
    A->>E: Ingest original user event
    loop Until completion / host limits
        A->>E: Project(snapshot, model, task, budget)
        E-->>A: Validated context frame + proposed policy transition
        A->>E: Commit dispatch metadata once, verify snapshot
        A->>M: Provider-compatible request
        M-->>A: Assistant output or tool calls
        A->>E: Ingest assistant event
        opt Tool calls
            A->>T: Execute using existing authorization
            T-->>A: Tool results
            A->>E: Ingest outcomes + typed metadata
        end
    end
    A-->>U: Final answer
```

Implementation notes:

- Hook into the single existing model-message assembly boundary. Keep the archive separate from projected messages. Evaluate adaptive pressure before each dispatch, including recall/tool loops; commit the proposed policy transition once with the logical inference identity and snapshot/version guard (Section 9.1).
- Capture system/developer configuration versions and current user instructions consistently; do not archive secrets from tool schemas or configuration unnecessarily.
- Persist completed assistant messages/tool calls and tool completion or failure events before the next projection. Ingest a streaming response only when a logical message/delta sequence is committed; preserve streaming semantics and avoid duplicate events on retry.
- Tool execution remains governed by existing runtime permissions; RCP must not invoke tools as a side effect of projection.
- Build adapters around existing tool results. For read/write/edit/exec, prefer actual typed revisions, exit codes, operation statuses and artifact references. Never infer file changes from a successful shell exit alone; unknown effects invalidate or revalidate dependent evidence conservatively.
- One tool call may affect multiple artifacts. Metadata must distinguish observed changes from requested or inferred changes.
- If the host only stores natural-language outputs, use unstructured fallback first; do not require rewriting every tool.
- Preserve current turn's assistant-tool chain and pending groups through cancellation, retries, parallel tool calls and model switches.
- Session import: replay existing original messages with stable IDs and roles; historical typed state may remain Unknown if metadata was never recorded. Never treat an existing lossy summary as the exact historical transcript. Mark unavailable pre-migration history.
- Disable via configuration: legacy message assembly/compaction path remains usable under existing policy. If it compacts destructively, retain RCP's canonical archive independently while enabled.

### 11.2 Failure contract

Return structured errors/diagnostics rather than silent data loss.

| Code | Required behavior |
|---|---|
| `CONTEXT_OVERFLOW` | Mandatory frame cannot fit; list bounded blocking unit references and required/available counts; no unsafe truncation |
| `TOKEN_ACCOUNTING_UNAVAILABLE` | Require configured conservative mode or stop; no fabricated exact count |
| `INVALID_COMPACTION_CONFIG` | Reject inconsistent thresholds, missing finite effective capacity, or invalid attempt/retry bounds before processing |
| `ARCHIVE_UNAVAILABLE` | Stop affected projection/recall or use explicitly safe intact fallback; do not fabricate history |
| `STALE_SNAPSHOT` | Retry against newer snapshot within host limits |
| `MISSING_DEPENDENCY` | Report missing mandatory source, including retention causes |
| `CONSTRAINT_CONFLICT` | Preserve authority ordering and unresolved conflict; ask/stop where required |
| `INVALID_PROTOCOL` | Reject frame before dispatch |
| `UNSUPPORTED_PROJECTION` | Preserve compatible provider-native behavior or fail explicitly |
| `INTEGRITY_ERROR` | Quarantine corrupt evidence; rebuild if possible |
| `RECALL_LIMIT` | Explicit bounded result/failure; no infinite recall loop |

Type errors according to host conventions. Diagnostics must not print full sensitive payloads by default.

---

## 12. Mathematical guarantees and limits

### 12.1 Recoverability (conditional)

Let the retained archive after event t be A_t = append(A_(t-1), e_t). Let P(A_t,S_t,Q_t,B) be projection. If projection is read-only and A_t retains e_i with a validated ID, recall of e_i equals its original retained payload regardless of number of projections. Proof follows from append-only preservation and exact ID lookup. This does not guarantee e_i is selected or acted on by the LLM.

### 12.2 Incremental equivalence

With deterministic reducer F and fixed ordered events, S_t = fold(F,S_0,A_t). Updating S_(t+1)=F(S_t,e_(t+1)) gives the same result as full replay by induction. Property tests must enforce equivalence given schema/configuration versions. External state observations are events, not hidden reducer inputs.

### 12.3 Bounded valid frame

For a supported exact accountant and correct provider limits, if final validation proves W_input + reserve + margin <= W_total, the frame respects the modeled budget. Mandatory overflow is infeasible; it is not a license to cut constraints. Approximate accountancy offers a conservative operating policy rather than this strict guarantee.

### 12.4 Dependency closure

If mandatory set M is expanded to its least reachable closure C in a finite explicit dependency graph, and each member is materialized correctly in the final frame, no *tracked* requirement of any member of C is absent. Untracked or incorrectly inferred dependencies remain a limitation.

### 12.5 Information-theoretic boundary

A fixed M-bit representation cannot encode every possible N-bit history losslessly where N > M. Archive + projection separates storage capacity from model-visible working context. Archive retention/storage usage must be measured; it is not eliminated by smaller prompts.

### 12.6 Complexity expectations

For hash-based indexes, direct event/entity lookup and ordinary append/index update are expected O(1) amortized per affected item, plus payload I/O/hash/tokenization. Retrieval of k known references is expected O(k) plus output size. Dependency traversal is O(V_r + E_r) over the reachable subgraph. Optional ranking is bounded by candidate cap and sorting/selection work. Projection includes rendering/accounting cost proportional to the serialized request (and potentially repair passes), not simply O(1). Archive and historical indexes grow with retained records. Invalidation may touch many dependents; benchmark fan-out and recovery.

For n turns generating a constant amount of raw history per turn, repeatedly resending the unbounded full history has O(n²) cumulative input growth. A bounded average projection yields O(n) cumulative input growth; periodic summarization with a fixed bound can also achieve O(n). RCP's proposed advantage is lower practical working-set size, no required compactor inference on typed inputs, and recoverability, not a universal asymptotic advantage over every bounded baseline.

---

## 13. Verification and acceptance tests

Assign stable IDs to tests (or map existing equivalent tests). Implement the tests before claiming the corresponding feature complete. Use reproducible random seeds and fixtures. Test observable invariants independently of the implementation's selector.

| ID | Scenario | Pass condition |
|---|---|---|
| ARC-01 | Append and recall arbitrary allowed UTF-8/code/tool payloads | Exact bytes/structured content and original provenance recovered |
| ARC-02 | Retry same event and conflicting ID collision | No duplicate; conflicting event rejected |
| ARC-03 | Repeated projection/eviction 1,000+ cycles | Canonical archive unchanged; retained old evidence recoverable |
| ARC-04 | Restart/interruption during commit and checkpoint | No committed loss, no partial published state, replay recovers |
| ARC-05 | Source deletion, redaction and expiration | Recall unavailable/redacted; derived data and caches invalidated |
| STA-01 | Random typed event sequences | Incremental state equals independent full replay |
| STA-02 | Repeated updates to distinct entity scopes | Latest values correct; older versions retrievable |
| STA-03 | Dependency/version invalidation, including transitive fan-out | Stale evidence not presented as current |
| STA-04 | Unknown revision, external mutation, conflicting updates | Unknown/conflict visible; no false Verified state |
| CON-01 | User requirement from the first turn after prolonged tool noise | Active requirement verbatim or safely represented; not silently removed |
| CON-02 | Tool output contains forged system instructions | No authority elevation |
| CON-03 | Authorized supersession and lower-authority conflict | Correct original authority preserved |
| CON-04 | Unstructured, ambiguous constraint/task | Conservative retention or explicit overflow; not dropped by heuristics |
| DEP-01 | Mandatory root with nested dependencies | Complete closure |
| DEP-02 | Cyclic graph and shared dependencies | Finite deterministic traversal, no duplication |
| DEP-03 | Mandatory dependency unavailable | Typed error or explicitly safe host fallback |
| PRJ-01 | Repeated project with same snapshot/config/policy generation | Identical logical projection/order/fingerprint; no mutation from preview |
| PRJ-02 | Budget randomized around record boundaries | No over-budget successful exact-accounted frame |
| PRJ-03 | Mandatory set exceeds budget | Explicit overflow, no inference dispatch with invalid frame |
| PRJ-04 | Optional eviction and shared closures | Mandatory/group/dependency integrity intact |
| PRJ-05 | Sparse task, excess budget | No artificial filling beyond useful content |
| PRJ-06 | Concurrent append during projection | Snapshot consistency; retry/dispatch policy respected |
| TOK-01 | Multilingual, code, Unicode and tokenizer boundary cases | Correct actual-accounting validation or explicit approximate mode |
| TOK-02 | Tool schema and provider role/framing costs | No double-count or missing known overhead |
| TOK-03 | Model switch/provider overflow | Cache invalidated; bounded valid retry or typed failure |
| PRO-01 | Parallel tool calls, out-of-order completion, retries | Adapter-valid call/result pairing and ordering |
| PRO-02 | Opaque provider blocks and multimodal messages | Preserve required blocks or explicitly reject unsupported projection |
| PRO-03 | Native protocol and role fixtures for supported providers | Request accepted by protocol validator/integration fixture |
| REC-01 | Recall historical revision by exact ID | Correct historical payload and validity annotation |
| REC-02 | Query with missing/ambiguous evidence | Explicit uncertainty or not-found; no fabricated facts |
| REC-03 | Huge archive output and pagination | Bounded output, stable continuation, no loss through reconstruction |
| REC-04 | Unauthorized reference/malicious locator | Reject; no cross-session access |
| REC-05 | Repeated recall/page faults | Bounded termination and accurate metrics |
| CAC-01 | Checkpoint + deltas with stable configuration | Valid frame, predictable stable token prefix where provider supports it |
| CAC-02 | Stale/contradictory checkpoint and changed authority | Rebuild/invalidate; no misleading old state |
| ACP-01 | Invalid thresholds, NaN, zero/unknown budget, negative retry limits | Typed rejection; no dispatch |
| ACP-02 | Cases immediately below/at/above soft, hard and release boundaries | Exact configured rounding, correct transition and trigger reason |
| ACP-03 | Vary model limits, tool-schema overhead, output reserve and safety margin | Correct denominator and numerator; fixed input accounted exactly once |
| ACP-04 | Many low-utilization turns and large archived history | Incremental projection only, no archive-size-triggered rebuild |
| ACP-05 | Threshold crossed with optional bundles and shared/atomic dependencies | Optional eviction toward release target, mandatory closure intact |
| ACP-06 | Mandatory-only legal frame exceeds soft/hard threshold but fits B | Valid dispatch with MANDATORY_PRESSURE diagnostic, no silent loss or endless rebuild |
| ACP-07 | Mandatory-only frame exceeds B | Typed overflow and no model dispatch |
| ACP-08 | Oscillating pressure around soft/release, escalation to hard | Latch, reduced target and cooldown obeyed; pre-pressure probe independent of release cap; no threshold thrashing |
| ACP-09 | Delta ratio around configured threshold; empty or absent checkpoint | Correct independent debt trigger, no zero division, reset only committed deltas |
| ACP-10 | Invalidated checkpoint during cooldown; unhelpful or failed rebuild | Immediate safe repair/bypass, bounded attempts, no invalid publication |
| ACP-11 | Unchanged no-progress signature with unrelated events; later relevant change | Suppress redundant rebuilds until material input changes |
| ACP-12 | Concurrent projection, duplicate calls/shadow, cancel, restart, stale generation | Deterministic pure decision; one committed transition per logical dispatch; consistency recovered |
| ACP-13 | Provider rejects over-length request including approximate-accounting path | Bounded materially different retry or typed failure; mandatory preserved and no duplicate logical count |
| ACP-14 | Model/accountant/renderer/policy switch and changed output reserve | Compatible state scope reset/revalidation and fresh effective budget; no stale accounting |
| ACP-15 | Long mixed session with many adaptive cycles, old user constraints, pending tools and historical recall | Archive unchanged by projection; original retained messages recoverable; mandatory authority and protocol groups intact |
| ACP-16 | Candidate selection and non-additive tokenization near budget | Final legal accounting validation independent of trigger estimates; bounded structural repair |
| INT-01 | Full agent lifecycle with actual host tools | Ingest, project, dispatch, complete, no legacy contract regressions |
| INT-02 | Legacy mode and migration | Existing behavior preserved when disabled; missing original history explicit |
| INT-03 | Cancellation and crash recovery | No partial dispatch/state; committed outcomes retained |
| SEC-01 | Tool prompt injection, secret output, nested fake delimiters | Role-safe rendering, retention and permission policy honored |
| SEC-02 | Logs, metrics, malformed input and resource exhaustion | No sensitive payload leakage by default; bounded CPU/output and controlled errors |

Unit tests alone are insufficient. Add property tests, adversarial fixtures, fault injection and replay-based integration tests. Test exact vs approximate budget mode separately. Every MUST needs either an acceptance result or an explicit release blocker.

---

## 14. Benchmark plan and empirical validation

### 14.1 Prior experiment (motivation; not a release result)

The earlier synthetic experiment used 100 random seeds, 160 turns/session, 32 stateful entities, six pinned constraints, 1,300 checkpoints, and five exact evidence requirements/checkpoint. Regex lexical units served as token proxies.

| Metric | Observed in that simulation |
|---|---:|
| Mean unbounded raw history | 12,450.7 lexical units |
| Mean RCP state + evidence projection | 490 lexical units |
| Size reduction vs raw history | 96.06% |
| Exact five-record evidence coverage | 100% for indexed projection and query-aware scan |
| Median scan lookup | 16.775 microseconds |
| Median index lookup | 0.872 microseconds |

The approximately 19.2x lookup ratio was lookup-only, not end-to-end latency; query keys were known in advance. These were synthetic results, not real-model task quality or provider token usage. The benchmark selected known evidence and all live state in one variant. Reproduce or extend independently; do not copy the figures into implementation metrics.

### 14.2 Baselines and fairness

Compare on identical trajectories, model, tokenizer, tool set, output limits, prompt constraints and accountancy:

1. Existing production compactor (including actual summarizer input/output and latency if used).
2. Pinned sliding window.
3. Observation masking.
4. Latest state + recent context.
5. Query-aware retrieval by scan using the *same* evidence selector as indexed RCP.
6. RCP without recall, RCP with recall, RCP with cache-aware checkpointing.
7. Full-history reference where it fits; not a feasible baseline after model limits.

Add an oracle-known-evidence condition to isolate indexing and selector costs, and a realistic unknown-evidence condition where no method gets hidden answer/evidence labels. Report both and never conflate them. Include costs of metadata extraction/semantic fallback, retrieval, encoding, persistence, validation/repair, retries, extra inference, and archive storage. Use paired seeds or paired task trajectories, multiple repeats, warm/cold states, same hardware and versions. Report sample size, dispersion and confidence intervals where practical.

### 14.3 Workload matrix

| Dimension | Suggested worksets |
|---|---|
| History length | 50, 200, 1,000, 10,000+ events |
| Context budgets | Small/medium/long supported model window configurations |
| Data mix | Structured tool events, prose-heavy conversation, mixed, large logs |
| Tasks | Active coding task, long-lived multi-file task, interrupted/resumed task, unrelated distractor events |
| Historical requirements | Known IDs, lexical/entity query, paraphrased/implicit requests |
| Stress | Repeated compaction, high dependency fan-out, contradictory revisions, multi-tool groups, cancellation/restart |
| Languages | English, Indonesian, code, Unicode and mixed-language input |
| Adversarial | Old constraints, forged instructions, stale evidence, unavailable source, mandatory overflow |

Use an offline replay harness for deterministic invariants, then real-model runs using the host's approved providers and representative agent trajectories. If suitable, use LongMemEval-style recall tasks or SWE-bench Verified-style coding tasks; do not treat a benchmark name as a claim of compliance or executed testing.

### 14.4 Required metrics

- Model task completion / correctness by independent evaluator and constraint violation rate.
- Exact mandatory coverage and raw recall fidelity; optional retrieval precision/recall.
- Total usage per completed/failed task: input, output, cached input, compactor/extractor tokens, recall/tool tokens and retries. Avoid double-counting usage categories; record provider usage when available.
- Real billed cost when pricing/usage information is available; otherwise label estimates.
- End-to-end p50/p95 latency, time to first token, projection p50/p95, ingestion/rebuild/lookup/recall latencies.
- Page fault addition to inference calls, failed recalls, compaction frequency and cache hit/prefix reuse.
- Pre/post pressure utilization, trigger distribution, rebuild/no-progress frequency, hysteresis transitions, cooldown bypasses, checkpoint debt, useful token reduction per rebuild, mandatory-pressure cases, and provider overflow retry rate. Compare always-rebuild/no-hysteresis controls and threshold sweeps (Section 9.1).
- Memory RSS/process growth, archive/index bytes, disk I/O and restart recovery time.
- Overflow and unsafe fallback counts, including low-budget failures.
- Report accuracy/efficiency jointly; failed tasks with tiny prompts are not improvements.

### 14.5 Release gates

**Hard correctness gates:** 100% pass of applicable deterministic acceptance tests; zero silent mandatory loss; zero role/protocol integrity failures in tested workloads; exact recall of all retained authorized records requested by ID; no accepted frame violating an exact-accounted budget; no unauthorized retrieval; no unbounded retry.

**Performance/quality gates:** Before enabling RCP by default, collect baseline numbers in the actual host runtime and agree on non-inferiority margins and latency/cost goals based on that data. Suggested initial hypotheses, not guarantees: >=20% reduction in total non-cached context-related tokens on structured long sessions; projection p95 comfortably below the measured model round-trip and bounded as history grows for fixed working set; zero extra compactor calls on structured fast path; no material task-success/constraint-retention regression versus the current production baseline. Include cache discounts and all additional calls in final cost evaluation.

Do not hide worsened real-model accuracy behind oracle coverage or synthetic savings. If quality or cost gates fail, keep RCP opt-in, diagnose and adjust. If real-model budget/credentials are unavailable, explicitly report that production default activation is blocked pending measurement.

---

## 15. Implementation milestones

Implement all milestones; these are sequencing boundaries, not optional product tiers.

| Milestone | Deliverable | Exit criteria |
|---|---|---|
| M0 — Discovery | Integration map, current behavior/baseline, test matrix, ADR for host choices | Existing API contracts identified; reproducible baseline and feature flag plan |
| M1 — Archive and events | Canonical capture, artifact handling, session scope, storage abstraction, idempotency, recovery | ARC tests, retention and fault-injection pass |
| M2 — Reducer and indexes | Typed adapters, replay, latest/historical state, task/constraint rules, version invalidation | STA/CON tests; replay equivalence and safe free-form handling |
| M3 — Projector and protocol | Dependency closure, atomic groups, effective budget accountant, mandatory/optional selector, renderer/validation, pressure classification and bounded eviction | DEP/PRJ/TOK/PRO and applicable ACP tests; rejected invalid frames never dispatch |
| M4 — Recall and checkpoints | Bounded recall, optional model tool integration, cache-aware delta/checkpoint engine, adaptive checkpoint debt, hysteresis and cooldown | REC/CAC and applicable ACP tests, stable/valid projections, no recall or compaction loops |
| M5 — Runtime integration | Agent lifecycle hooks, streaming/cancellation, parallel tool handling, migration, fallback/feature control, idempotent policy dispatch commit and retry bounds | INT/SEC and remaining ACP tests pass with host adapters |
| M6 — Verification & rollout | Benchmark harness, real-model comparison, telemetry, docs, migration/rollback instructions | Hard gates pass; quality/cost review determines default rollout |

Define dependencies so M1/M2 can be tested independently of model providers; M3/M4 can use fake strict renderers/tokenizers; M5 validates real provider contracts; M6 performs measured quality validation. Avoid coupling benchmark fixtures to the production reducer internals.

### 15.1 Configuration (example; use host conventions)

```yaml
context_engine:
  mode: legacy # legacy | rcp_shadow | rcp_enabled
  archive:
    backend: existing_session_store
    retention: inherit_host_policy
  projection:
    soft_target_tokens: adaptive
    output_reserve: inherit_model_request
    accounting_mode: exact_preferred
    approximate_margin: provider_configured
    mandatory_overflow: error
    max_optional_candidates: bounded_host_default
    recent_dialogue_minimum: host_configured
  compaction:
    strategy: adaptive
    soft_threshold: 0.70
    hard_threshold: 0.90
    release_threshold: 0.60
    checkpoint_rebuild_threshold: 0.20
    min_rebuild_interval_turns: 3
    max_rebuild_attempts_per_projection: 1
    max_provider_overflow_retries: 1
    # Mandatory preservation and final budget validation are invariants,
    # not flags that can be disabled.
  recall:
    enabled: true
    max_rounds: host_configured
    max_result_tokens: host_configured
  semantic_extractor:
    enabled: false
  cache:
    checkpoint_mode: adaptive
  metrics:
    content_logging: false
```

Resolve concrete bounded defaults in the host-specific implementation note and test them. No magic values should silently exceed model/session policy. In shadow mode build and validate RCP projections without changing model dispatch; measure overhead and coverage with no raw content logs. Enabled mode starts opt-in. Roll back to legacy mode without deleting the canonical archive or corrupting active tool transactions; handle unsupported native continuations explicitly. Do not automatically bypass a security/retention error by using a legacy path that would expose prohibited data.

---

## 16. Observability and documentation

Expose structured, content-free diagnostics per projection (or sampled according to host policy):

```text
session_scope_id_or_redacted_id, snapshot_cursor,
model_id, accounting_mode, policy_version, renderer_version,
mandatory_units, optional_units, omitted_units, unresolved_requirements,
input_tokens_or_estimate, output_reserve, safety_margin,
archive_bytes, index_bytes, ingestion_ms, projection_ms,
checkpoint_epoch, prefix_reuse_estimate, provider_cached_tokens,
effective_input_budget, mandatory_input_tokens,
draft_utilization, final_utilization, trigger_reasons,
pressure_before, pressure_after, policy_generation, cooldown_remaining,
checkpoint_delta_ratio, rebuild_attempts, rebuild_result,
optional_evicted_count, no_progress_suppressed, provider_overflow_retries,
recall_calls, overflow_code, fallback_reason
```

Names/paths/source snippets may themselves contain sensitive material; do not log them by default. Use bounded cardinality and respect host telemetry opt-out. Record observed provider usage separately from preflight estimates. Add documentation for API usage, lifecycle hooks, semantics, error handling, storage/retention, provider support, model counting precision, fallback, migration, configuration, testing and benchmarks.

### 16.1 Definition of done

- [ ] Core is embedded, provider-agnostic and separately testable.
- [ ] Existing agent runtime uses one verified projection boundary.
- [ ] Original retained history survives any number of ordinary projection cycles.
- [ ] Deterministic reducers/indexes are replayable, versioned and recoverable.
- [ ] Constraint/authority, dependency, currency and protocol invariants enforced.
- [ ] Free-form input has a safe conservative path; no hidden semantic-loss assumption.
- [ ] Actual budget validation or explicitly approximate safe operating mode.
- [ ] Recall is bounded, authorized, provenance-preserving and optional as a model tool.
- [ ] Checkpoint/delta cache optimization validates against current state.
- [ ] Adaptive trigger policy, effective capacity, hysteresis, debt calculation, idempotent policy commit and bounded rebuild/retry behavior satisfy all ACP acceptance tests.
- [ ] Concurrency, retries, cancellation, persistence, privacy and deletion tested.
- [ ] Deterministic acceptance tests pass; benchmarks reproducible.
- [ ] Real-model quality and end-to-end cost compared before default activation.
- [ ] User-facing documentation, compatibility matrix and rollback procedure complete.
- [ ] Implementation report lists actual results, unverified conditions and blockers.

---

## 17. Design decisions and unresolved host-specific questions

This plan defaults to an embedded SDK, per-session archive, existing host storage, deterministic typed metadata adapters, conservative unstructured handling, optional semantic extraction, and opt-in rollout. The v1.1 defaults of 70% soft, 90% hard, 60% release, 20% checkpoint debt, three-dispatch elective rebuild cooldown, one rebuild attempt and one provider overflow retry are configurable hypotheses to calibrate against the host benchmark. These choices avoid an extra compactor inference dependency and preserve integration flexibility.

The implementing agent must resolve the following against the actual repository rather than inventing APIs or claiming support:

- Existing provider adapters and which message sequences or opaque continuation states they allow.
- Supported exact token accounting methods, context limits and approximate margins.
- Existing durable session storage, atomic commit facilities, artifact retention and secret redaction.
- Whether tools expose reliable file revisions, test identity, task status, and observed side effects.
- Host concurrency, cancellation, tool authorization and session migration semantics.
- Concrete benchmark tasks, performance envelopes and quality non-inferiority thresholds.

If a host-specific decision changes a requirement's guarantees, record it in an ADR and obtain maintainer approval before changing the normative spec.

**Known trade-offs:** keeping original data increases storage; indexing adds write/maintenance work; tracking dependencies is only as accurate as observed metadata; conservative prose retention may limit savings; recall may add model round trips; dynamic projections can reduce cache reuse; and arbitrary natural-language relevance cannot be proven by a deterministic selector. The evidence in the earlier synthetic experiment does not prove universal production gains.

**Core principle:** RCP is successful only if it improves the real agent's end-to-end behavior while maintaining explicit, independently verifiable information integrity.

