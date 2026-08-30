# Cumulative `babysit_pr` Golden-Thread Design

## Status

Proposed for review. The cross-slice approach and the Slice 4 checkpoint were
approved in conversation on 2026-08-30. Implementation plans must not treat this
document as execution authorization until the written design is reviewed.

## Problem

Kiteframe's eight declarative-agent slices are cumulative, but their existing
release gates do not share one realistic delivery scenario. A slice can therefore
pass focused tests while the receipts produced by earlier slices fail to compose
through the production application and kernel seams.

Adding a second vertical implementation would make the test green by duplicating
or bypassing the architecture. Waiting until Slice 8 would postpone composition
evidence until every boundary is expensive to change.

## Decision

Kiteframe will maintain one cumulative golden-thread tracer for `babysit_pr`. The
tracer always begins at authenticated task submission and advances through the real
kernel/application path as far as the currently implemented slice honestly permits.
It then asserts one expected durable checkpoint.

Every later slice extends the same scenario. It removes exactly one earlier stop,
preserves all previously authoritative receipts and invariants, adds crash/restart
proof around its new durable boundary, and records the next honest checkpoint.

The tracer is a composition gate, not a substitute for each slice's focused
conformance, invalid-transition, race, replay, and recovery suites.

## Stable Scenario

The scenario identity and fixture vocabulary remain stable across all slices:

> A review event arrives, Kiteframe loads the review context, proposes one bounded
> repair, waits while the worker is offline, obtains approval, executes one
> deterministic local change, receives updated merge evidence, and completes the
> goal through the kernel.

The scenario may only observe behavior provided by the current slice. Later steps
remain absent, not mocked into successful results.

## Slice Checkpoints

| Slice | Tracer advances through | Expected durable checkpoint |
|---|---|---|
| 1 | Submit the published agent and immutable goal | Exact task, agent version, definition digest, and `GoalContract` are frozen without execution state. |
| 2 | Start the runtime and propose typed transitions | Kernel-owned active task/goal state with revisioned runtime command intent. |
| 3 | Invoke a deterministic harness adapter | Normalized invocation evidence is committed; harness success does not complete the goal. |
| 4 | Resolve bounded context, accept the review event, match the durable wait, and resume it | The semantic event resumes exactly the task revision pinned by the wait. The next unavailable capability is left unexecuted. Slice 4 does **not** claim `waiting_for_worker`. |
| 5 | Turn the bounded repair into guarded local work, including offline delivery, approval, lease/fence, execution, and uncertainty handling | Either a safe durable offline queue or one reconciled mutation outcome; no post-effect reassignment without reconciliation. |
| 6 | Apply worker and harness identity, deployment policy, secret references, classification, and budgets | Authorized dispatch or an explicit fail-closed operational wait with no secret leakage. |
| 7 | Replace synthetic connector and worker edges with the supported GitHub/editor path | Real review evidence produces one approved local repair and normalized evidence through the same kernel contracts. |
| 8 | Repeat review, repair, refresh, and wait until merge evidence satisfies every criterion | The Rust kernel alone validates current evidence and commits `CompleteGoal`. |

An expected checkpoint is part of the contract. Reaching a later state before its
owning slice is implemented is a failure, not extra coverage.

## Production Seam

The tracer drives the same authenticated application and kernel entry points used
by production adapters. It may use public read models to assert lifecycle,
operational status, revisions, evidence references, and stable failures.

The tracer does not query or mutate PostgreSQL tables directly, call internal store
helpers as an orchestration API, write goal/task state, or introduce a parallel
workflow driver. Row and revision fingerprints remain appropriate inside focused
store/recovery tests, not as the golden thread's product-level observation seam.

## Deterministic Edges

Only external effects are deterministic adapters:

- a GitHub-shaped Channel/Context fixture using the registered provider-neutral
  connector contracts;
- a deterministic out-of-process worker once Slice 5 owns that contract;
- a deterministic ACP harness using the portable harness envelope;
- a disposable repository workspace containing one bounded, observable repair; and
- a fresh isolated PostgreSQL 16 database.

An adapter returns only messages and evidence legal for its slice. It never writes
kernel-owned state or resolves a goal.

## Durable Receipt Ledger

The tracer keeps one scenario-level ledger of public identities and receipts. Each
slice adds its new receipts without renaming or replacing earlier ones. At minimum,
the ledger carries, when available:

- scenario identity, authenticated principal, task id, pinned agent version, and
  definition digest;
- immutable goal-contract identity and task/goal revisions;
- runtime command identity, command revision, and idempotency receipt;
- harness invocation identity and normalized evidence references;
- connector configuration/binding versions, context artifact identities/digests,
  durable wait identity, event delivery identity/cursor, and resumed task revision;
- work-item, authorization, offer, lease/fence, invocation generation, effect
  barrier, terminal, and reconciliation receipts;
- policy/profile/budget decisions without credentials or secret material; and
- refreshed merge-evidence identities and final goal-completion receipt.

Exact replay returns the same receipt. Reuse of an identity or idempotency key with
changed normalized content conflicts. A later slice may add fields but may not
weaken an earlier receipt's meaning.

## Per-Slice Plan Obligation

Every active-slice implementation plan ends with one golden-thread ticket that:

1. starts from the stable scenario and previous slice checkpoint;
2. makes the test red because the new capability is genuinely unavailable;
3. implements only the active slice's production boundary;
4. removes exactly the previous expected stop;
5. preserves every earlier receipt and authority assertion;
6. adds before/after crash and restart proof around the new durable commit;
7. asserts the new expected checkpoint through public behavior;
8. runs against fresh PostgreSQL and fails if database evidence is unavailable;
9. records the exact source revision and checkpoint in release evidence; and
10. runs alongside, rather than instead of, the slice-specific deep suite.

If the previous checkpoint cannot be reproduced, the active slice is blocked. Its
implementation may not repair that predecessor implicitly; the owning backfill must
close it first.

## Test Structure

The cumulative test is conceptually `tests/babysit_pr_tracer.rs`. Supporting fixture
code may live under a focused `tests/support/babysit_pr_tracer/` module when needed,
but the public scenario remains one test entry point and one vocabulary.

The tracer should expose a small checkpoint oracle such as a slice/checkpoint enum
rather than eight copied test bodies. The oracle describes only public expected
outcomes; it does not condition production behavior or enable unavailable features.

Crash/restart coverage may use narrow existing dispatcher fault barriers to stop
immediately before or after the active slice's durable commit. Production code must
not gain a general fake runtime, configurable authority, or test-only orchestration
interface.

## Two Required Gates

Each slice has two independently blocking gates:

1. **Focused conformance gate:** exhaustive invalid transitions, identity conflicts,
   concurrency, cancellation, lock order, replay, and recovery windows for the new
   boundary.
2. **Cumulative golden-thread gate:** one realistic scenario proves that all receipts
   through the new checkpoint compose through production seams.

The golden thread proves breadth and composition. The focused suite proves depth.
Neither gate can waive the other.

## PostgreSQL and Skip Policy

The golden thread runs against a fresh isolated PostgreSQL 16 database with the exact
migration set under review. The gate must fail before running assertions when the
database is unavailable, migrations fail, or the test cannot prove it used the
expected source revision.

Optional live GitHub, editor, Codex, or DeepSeek smoke tests may skip when their
external environment is absent. The deterministic golden thread may not skip.

## Slice 4 Backfill Entry Gate

The current Slice 4 backfill must establish the tracer at the Slice 4 checkpoint
before Slice 5 planning becomes execution-ready. That backfill therefore must:

- make `RequestContext` resolve and deliver its bounded `ContextBundle` through the
  production harness envelope;
- recover accepted events across the acceptance/reservation crash window;
- carry and enforce the wait's pinned task revision during live and recovered resume;
- preserve distinct provider-delivery identity for same-content events;
- pin context configuration at command creation;
- make registered schemas and structured projection reachable through the same
  authenticated contract; and
- replace the documentary/skip-tolerant release test with the executable cumulative
  golden thread plus focused PostgreSQL suites.

The Slice 4 assertion stops immediately after the review event resumes the exact
pinned task revision. It neither fabricates a work item nor asserts
`waiting_for_worker`.

## Out of Scope

- A second vertical `babysit_pr` implementation outside the kernel/runtime/plugin
  architecture.
- SQL-table assertions or store calls as the tracer's product interface.
- Successful mocks for capabilities owned by future slices.
- Replacing focused conformance suites with the golden thread.
- Production GitHub/editor adapters before Slice 7.
- Goal completion before Slice 8 supplies current criterion-by-criterion evidence.

## Acceptance Criteria

The design is implemented when:

1. one stable `babysit_pr` tracer starts at authenticated task submission;
2. its external edges are deterministic and its durable authority is real kernel plus
   fresh PostgreSQL;
3. every slice asserts the checkpoint listed above and cannot observe later behavior;
4. every slice's plan contains a final golden-thread ticket with crash/restart proof;
5. previous receipts remain observable and unchanged as the checkpoint advances;
6. database absence makes the cumulative gate fail; and
7. Slice 8 alone reaches kernel-committed `CompleteGoal`.
