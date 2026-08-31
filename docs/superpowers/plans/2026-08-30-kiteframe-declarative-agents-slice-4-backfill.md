# Kiteframe Declarative Agents Slice 4 Backfill Implementation Plan

> Baseline: `c406c668aa8fd4d39747b3c5ad1e1bfd98ef3867`. Execute through the validated local ticket graph at `.scratch/slice-4-context-event-ingress-backfill/`; claim blockers-first, use one red-green slice at a time, and record preflight and verification evidence continuously.

**Goal:** Close the seven blocking Slice 4 defects without changing the frozen `kite.v1` command/snapshot shape or allowing connectors, harnesses, or recovery helpers to become durable task/goal authorities.

**Architecture:** Keep version selection, reservations, revisions, command completion, recovery, and task advancement in PostgreSQL-backed Rust kernel paths. Add creation-time durable context reservations beside commands, a dedicated context dispatcher that consumes resolved artifacts through `RuntimeEvent::ContextResolved`, and a kernel-local content-loading seam that materializes an authorized bounded `ContextBundle` only when building the real harness request. Make accepted event delivery recoverably matchable without replay, derive semantic identity from accepted delivery identity, and carry the reserved task revision through recovery. The final gate is executable PostgreSQL-backed behavior, not documentary inspection.

**Normative sources:** `docs/adr/0001-slice-4-kernel-owned-context-and-event-ingress.md`; `docs/reference/context-and-event-ingress.md`; `docs/reference/agent-runtime-and-goal-lifecycle.md`; `docs/superpowers/specs/2026-08-17-kiteframe-declarative-agents-and-plugin-runtime-design.md`.

## Frozen constraints

- Preserve the exact `RequestContext { evidenceType, subject }`, `WaitForEvent { eventType, correlation }`, runtime snapshot, and `HarnessRequestEnvelope` wire shapes.
- Dedicated context/event paths may call normal kernel command/runtime APIs; they must not become a provider-neutral external-command super-dispatcher and must not move authority into `AgentCommandDispatcher`.
- Persist only artifact metadata, schema, digests, provenance, expiry, owner, and opaque storage reference. Transient content is obtained through trusted kernel-local code, owner/schema/digest/size checked, and present only in `ContextBundle`.
- Pin connector configuration/version/role and expected task/command revisions when the command is created. A result may identify the pinned reservation but cannot select a different version.
- Preserve global lock order: session -> user task -> goal state -> frozen definition -> runtime snapshot -> command rows; evidence in ID order. Do not introduce a binding-cursor/task-lock inversion.
- Exact provider delivery replay is idempotent; same delivery identity with different normalized content conflicts; different delivery identities with equal normalized content remain distinct.
- Recovery reads committed current state and never replays connector side effects. A reservation from revision N cannot advance N+1 or later.
- Do not add Slice 5 workers, work items, leases, fencing, approvals, connector governance, provider integrations, or goal-completion authority.
- Missing `DATABASE_URL` is a release-gate failure. Final evidence must use a fresh isolated PostgreSQL 16 database.

## Phase 0: audited allowed APIs and patterns

- Copy command insertion hooks from `src/store/agent.rs` and creation-time version pinning from `src/store/event_wait.rs::register_event_waits_for_transition`; do not add fields to runtime commands.
- Copy the dedicated completion/recovery orchestration shape from `src/event_wait.rs::EventWaitDispatcher`; completion must re-enter `AgentKernel` through the persisted command and canonical runtime event.
- Reuse `PostgresStore::materialize_context_bundle`, `HarnessRequestEnvelope::with_context_bundle`, and the existing plugin registry invocation path; do not construct a test-only envelope as acceptance proof.
- Reuse accepted delivery components already held by `AcceptedSemanticEvent`; derive a bounded canonical semantic ID from connector/configuration/binding/provider-delivery identity, not `event_digest`.
- Reuse `EventWaitDispatcherTestFault` and database row/revision fingerprints in `tests/event_waits.rs`; add the missing post-accept/pre-reservation fault.
- Reuse `tests/ci/isolated_database.py` and hard prerequisite patterns in database-required tests. Optional focused suites may still skip for developer ergonomics, but the cumulative release entrypoint must fail closed.

## Ticket 1: Build shared proof fixtures and record preflight contracts

**Files:** `tests/support/` or focused test modules; `.scratch/...` ticket evidence only for preflight records.

1. Record a Task Preflight Card for each durable lane: owners and frozen inputs; state/CAS/lock table; effect/recovery boundary; replay matrix; migration invariant; deterministic/live proof; downstream contract; explicit no-Slice-5 assertion.
2. Add reusable row/revision fingerprint helpers and a fresh-database cumulative fixture where existing helpers cannot express the seven failures.
3. Verify the fixture itself fails closed when its database prerequisite is absent.

**Guard:** No production behavior in this ticket.

## Ticket 10: Add the explicit Slice 4 DSL and runtime sequence

**Files:** reviewed DSL/ingress/test delta selectively mined from `/Users/adhita/.codex/worktrees/3854/kiteframe`; reimplemented `src/agent/kite.rs` state transitions; runtime tests. Do not copy the duplicate worktree's partial runtime implementation wholesale.

1. Port optional typed provider-neutral `context` and `wait` declarations with closed IR, bounded scalar input maps, shared semantic-name validation, distinct bindings, and bounded literal approval text. Legacy definitions omit the fields and preserve compiled serialization/digest.
2. Re-establish RED: the declared definition currently emits `InvokeHarness` first but must emit `RequestContext`.
3. Implement exactly `RequestContext -> InvokeHarness -> WaitForEvent -> RequestApproval`, consuming matching `ContextResolved`, deterministic `HarnessResult`, and `SemanticEvent` commands/revisions. Leave the approval pending and unexecuted.
4. Preserve every legal runtime disposition rule; do not emit zero-command `Running`, worker/lease/fence/mutation state, or goal authority.

**Guard:** The duplicate worktree's reviewed DSL changes are a source to reconcile; its interrupted `kite.rs`/`lib.rs` edits are evidence only. Adding optional public `CompiledDefinition` declaration fields changes direct struct-literal callers; preserve legacy wire serialization/digests and treat any broader API-compatibility remedy as follow-up work.

## Ticket 2: Make authenticated array artifact schemas reachable (P7)

**Files:** `src/ingress.rs`; `tests/connector_registration.rs`; `tests/acp_conformance.rs`; focused `ContextBundle` composition test.

1. RED: public authenticated registration rejects the top-level array artifact schema that structured projection consumes.
2. Extend closed registration parsing minimally to supported arrays; retain exact-key, recursive closed-schema, replay, and structural-limit checks.
3. GREEN: the publicly parsed/persisted schema reaches projection; malformed, open, extra-keyword, or unsupported schemas still fail closed, with content bounded by existing registered input/output byte limits.

**Guard:** No arbitrary JSON Schema expansion and no context-reservation/runtime changes.

## Ticket 3: Pin context resolution at RequestContext creation (P5)

**Files:** `migrations/0024_context_command_reservations.sql`; `src/store/agent.rs`; `src/store/connector.rs`; focused context-reservation module; `tests/context_resolution.rs`.

1. RED: create under configuration N, register N+1, and show resolution can currently select N+1.
2. Persist exactly one connector/configuration/role plus expected task/command revisions in the command transaction; zero or ambiguous matches roll back.
3. Validate resolution/unavailable receipts against the pinned reservation; exact replay stays idempotent and mismatched caller fields conflict.

**Guard:** Preserve frozen `RequestContext`; no dispatcher or bundle work.

## Ticket 4: Complete and recover RequestContext (P1 command path)

**Files:** `migrations/0026_context_result_reservations.sql`; dedicated context dispatcher/store result-reservation module; `src/protocol/application.rs`; `src/store/connector.rs`; context resolution/recovery tests.

1. RED: a real pinned resolution leaves its command pending and task waiting.
2. Persist a recoverable result reservation before acknowledgement, then claim the exact command/revision and call `AgentKernel` with `RuntimeEvent::ContextResolved` once.
3. Cover artifact-commit, command-claim, replay, cancellation, late-result, and restart fingerprints.

**Guard:** No transient byte loading, harness envelope construction, or goal authority.

## Ticket 5: Load transient context and deliver the production bundle (P1 composition)

**Files:** kernel-local content-loader boundary; `src/store/context_bundle.rs`; `src/engine/harness.rs`; `src/harness/registry.rs`; built-in/ACP production-path integration tests.

1. RED: the post-context production invocation receives no bundle.
2. Authorize the exact predecessor artifact/task/owner first, load transient content by opaque reference only, recheck authorization after I/O, materialize bounds/schema/digest/expiry/sensitivity, and attach `.with_context_bundle(...)` in the real registry path. The default production loader fails closed until a trusted deployment integration supplies retrieval.
3. Prove built-in/ACP equivalence and fail-closed missing/invalid content.

**Guard:** Loader exposes no credentials, connector selection, persistence, command, envelope, or goal authority.

## Ticket 6: Derive semantic identity from accepted delivery identity (P4)

**Files:** `src/event_ingress.rs`; `src/event_wait.rs`; `src/store/event_wait.rs`; focused ingress/wait tests.

1. RED: distinct provider delivery IDs with identical content collapse to one semantic/transition ID.
2. Derive a bounded canonical ID from connector/configuration/binding/provider-delivery identity; keep `event_digest` only for content replay/conflict.
3. Ensure normal and recovery derivation match exactly; prove distinct delivery and exact replay cases.

**Guard:** No reservation/recovery transaction changes.

## Ticket 7: Recover accepted deliveries before reservation (P2)

**Files:** `migrations/0025_durable_event_dispatches.sql`; `src/store/event_ingress.rs`; `src/store/event_wait.rs`; `src/event_wait.rs`; crash/race tests.

1. RED: crash after accepted-delivery commit and before match strands the event.
2. Insert `unreserved` dispatch state in the acceptance transaction. Match/recover it without holding the binding cursor while acquiring task locks.
3. Prove exactly-once reservation/resume, no connector replay, and lock-order-safe concurrent delivery/wait registration.

**Guard:** Kernel command transition remains the only task-advance authority.

## Ticket 8: Fence matched-wait recovery by reserved task revision (P3)

**Files:** `migrations/0027_fence_matched_event_wait_recovery.sql`; `src/event_wait.rs`; `src/store/event_wait.rs`; stale-recovery tests.

1. RED: reserve at revision N, crash, pause/resume, and demonstrate later-revision advancement.
2. Carry/validate `expected_task_revision` under locks before claim/transition.
3. Reconcile stale work to an explicit durable late/stale audit state; never filter forever or retry against current revision.

## Ticket 9: Replace the documentary Slice 4 release gate (P6)

**Files:** `tests/slice4_release_gate.rs` as the single ignored executable gate; retire `tests/slice4_proof_live.rs`; retain shared fingerprints in `tests/support/slice4_proof.rs` and pure support tests in `tests/slice4_proof_support.rs`; `.github/workflows/ci.yml`; `tests/repository_shape.rs`; `docs/guides/testing-kiteframe.md`.

1. Delete documentary string assertions as release evidence.
2. Make the gate fail immediately unless both helper-issued `DATABASE_URL` and `KITEFRAME_ISOLATED_DATABASE_TOKEN` are present and the pre-migration database is marked, empty PostgreSQL 16; then execute the real cumulative context/event path.
3. The cumulative behavior must include authenticated GitHub and synthetic SLO ingress; exact and conflicting replay; distinct same-content delivery identity; post-accept crash recovery; revision-fenced stale recovery; context version drift; authenticated array schema; RequestContext resolution/resume; real harness envelope bundle; cancellation/late result; restart fingerprints.
4. Run the gate through a newly created PostgreSQL 16 database, then applicable full regressions, `cargo fmt --all -- --check`, `cargo clippy --all-features --all-targets -- -D warnings`, `git diff --check`, and staged diff checks.
5. Update testing guidance to name the exact executable gate and state that missing prerequisites block release.

**Guard:** The gate owns proof, not production shortcuts or test-only authority.

## Independent review and completion boundary

- After each implementation ticket, run a fresh verification subagent and a focused anti-pattern review before resolving it.
- At the join, run the two-axis code review from fixed point `c406c66`: Standards (repo docs plus smell baseline) and Spec (this plan plus seven findings). Fix every Critical/Important or P1/P2 finding and re-run affected evidence.
- Commit only named Slice 4 backfill paths after all ticket criteria and evidence are complete. Do not merge or push.
