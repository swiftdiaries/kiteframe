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

## Normative Language

The key words **MUST**, **MUST NOT**, **REQUIRED**, **SHOULD**, **SHOULD NOT**,
and **MAY** are normative. This specification fixes the tracer's observable
delivery contract through Slice 8. It does not select internal schemas or state
representations that an active-slice spec has left unresolved.

## Stable Scenario

The scenario identity and fixture vocabulary remain stable across all slices:

> A review event arrives, Kiteframe loads the review context, proposes one bounded
> repair, waits while the worker is offline, obtains approval, executes one
> deterministic local change, handles one later review with a second bounded repair,
> receives updated merge evidence, and completes the goal through the kernel.

The scenario may only observe behavior provided by the current slice. Later steps
remain absent, not mocked into successful results.

## Slice Checkpoints

| Slice | Tracer advances through | Expected durable checkpoint |
|---|---|---|
| 1 | Submit the published agent and immutable goal | `IntentFrozen`: exact task, agent version, definition digest, and `GoalContract` are frozen without execution state. |
| 2 | Start the runtime and propose typed transitions | `RuntimeActive`: kernel-owned active task/goal state with revisioned runtime command intent. |
| 3 | Invoke a deterministic harness adapter | `HarnessEvidenceCommitted`: normalized invocation evidence is committed; harness success does not complete the goal. |
| 4 | Resolve bounded context, accept the review event, match the durable wait, and resume it | `ReviewEventResumedExactRevision`: the event resumes exactly the pinned task revision, then stops before worker delivery. |
| 5 | Queue offline, authorize, lease/fence, execute, record uncertainty, and reconcile local work | `LocalRepairReconciled`: one bounded repair result is committed without post-effect reassignment or goal completion. |
| 6 | Apply identity, policy, secret references, classification, profiles, and budgets to the same repair | `GovernedRepairAuthorized`: the successful path has complete authorization/reservation receipts and one denied/waiting variant fails closed. |
| 7 | Replace synthetic connector and worker edges with supported GitHub/editor adapters | `ProductRepairEvidenceCommitted`: the product path returns the first repair evidence, refreshes resolved reviews/passing checks, and waits while the PR remains open. |
| 8 | Accept a later review, perform a second bounded repair, refresh, and observe merge evidence | `GoalCompletedFromMergeEvidence`: the kernel validates current evidence for every criterion and commits `CompleteGoal`. |

An expected checkpoint is part of the contract. Reaching a later state before its
owning slice is implemented is a failure, not extra coverage.

## Canonical Fixture Timeline

The fixture describes one pull request, one task, two ordered bounded repairs, and a
fixed provider-evidence timeline. Stable logical names appear in assertions and
release evidence; database-generated UUIDs remain opaque receipts returned by public
APIs.

### Task and goal

| Field | Stable fixture value |
|---|---|
| Scenario | `babysit-pr-golden-thread-v1` |
| Principal | authenticated user `user_456` |
| Repository | `acme/payments` |
| Pull request | `142` |
| Agent | published `babysit_pr`, version pinned at submission |
| Harness role | `coding` |
| Submission key | `submit-babysit-pr-142` |
| Goal | Resolve actionable reviews, pass required checks, and observe the pull request merged. |
| Constraints | Never merge the pull request; never bypass required checks; require approval for repository mutation. |

The source fixture is `tests/fixtures/dsl/agent_babysit_pr.kite`, and the task
envelope begins from `tests/fixtures/task/babysit_pr.submit.json`. A slice may evolve
those checked-in fixtures only when the owning normative agent/task contract changes.
The scenario identity and goal criterion ids remain stable.

### Disposable workspace

The workspace begins at revision `workspace-r1` with two ordered, deliberately
bounded repairs. Repair A is activated by `review-17`/`review-23` and produces
`workspace-r2`. Repair B is activated only by the later Slice 8 review and produces
`workspace-r3`. Each repair fixture MUST be:

- deterministic and local;
- small enough to identify the exact changed file and test;
- incapable of contacting a network or merging a pull request;
- idempotent when the same accepted invocation is replayed; and
- observable through the worker/harness result rather than direct tracer inspection
  of internal worker state.

Each deterministic repair produces one changed-file receipt, one passing-test receipt,
and one commit-or-equivalent workspace identity. Repair B MUST depend on the committed
Repair A state without rewriting its receipts. The exact disposable source language
is test-fixture detail, not a product contract.

### Provider evidence sequence

| Stage | Delivery | Context returned after the delivery | Required runtime consequence |
|---|---|---|---|
| G0 | Initial task start | PR open; actionable threads `review-17` and `review-23`; required check pending; not merged. | Request immutable context and propose one bounded repair. |
| G1 | `github.review.submitted.v1`, delivery `review-delivery-1` | Same actionable threads and current PR head. | Resume the exact pinned wait/task revision and pursue the repair path. |
| G2 | `github.required_checks.changed.v1`, delivery `checks-delivery-1` | Threads `review-17`/`review-23` resolved; required checks pass; PR still open. | Slice 7 refreshes evidence, preserves the active goal, and waits for another relevant event. |
| G2a | `github.review.submitted.v1`, delivery `review-delivery-2` | New actionable thread `review-31`; prior threads and receipts unchanged; PR open. | Slice 8 creates a second bounded repair without reopening Repair A history. |
| G2b | `github.required_checks.changed.v1`, delivery `checks-delivery-2` | All three threads resolved; required checks pass; PR still open. | Refresh current evidence and wait for the merge event. |
| G3 | `github.pull_request.changed.v1`, delivery `pr-delivery-merged-1` | All threads resolved; checks pass; PR reports merged. | Propose evidence-backed `CompleteGoal`; kernel validates and commits completion. |

All context artifacts include connector configuration/binding versions, collection
time, expiry, classification, closed schema version, normalized content digest,
owner, and opaque storage reference. Later refreshes create new immutable artifacts;
they never rewrite G0/G1 evidence.

The provider fixture MUST reject changed content under a reused delivery identity.
Two different delivery identities with identical normalized content MUST remain
distinct accepted deliveries.

### Offline, approval, mutation, and reconciliation sequence

When Slice 5 becomes active, the same scenario additionally performs this sequence:

1. persist the bounded repair intent before notification;
2. observe the eligible local worker as offline and commit the ordinary durable
   offline checkpoint;
3. connect the deterministic worker and redeliver the same work identity;
4. collect the exact mutation authorization required by the active Slice 5 spec;
5. accept a current lease/fence and begin one immutable harness invocation;
6. durably cross the mutation/effect barrier before prompt bytes can cause the
   disposable workspace repair;
7. inject one post-barrier process-loss case, commit an honest uncertain outcome,
   and prove that no second worker receives the mutation;
8. submit bounded reconciliation evidence through the public application seam;
9. resolve the uncertainty using the authority selected by the approved Slice 5
   spec; and
10. return one normalized repair result without granting goal-completion authority.

This sequence constrains behavior but does not pre-decide the unresolved Slice 5
questions about record names, invocation generations, approval decomposition, or
reconciliation UI. The Slice 5 spec MUST choose those before implementation.

## Checkpoint Oracle

The tracer has one test-only checkpoint vocabulary. It describes public observations
and MUST NOT control production behavior:

```text
IntentFrozen
RuntimeActive
HarnessEvidenceCommitted
ReviewEventResumedExactRevision
LocalRepairReconciled
GovernedRepairAuthorized
ProductRepairEvidenceCommitted
GoalCompletedFromMergeEvidence
```

Only the checkpoint owned by the current cumulative slice is expected at the end of
the run. Intermediate checkpoints from earlier slices remain asserted as ordered
milestones. Future checkpoint variants may exist in test code as expectation values,
but their adapters and production messages MUST remain unavailable until their owning
slice lands.

The tracer MUST fail if:

- a milestone is absent, reordered, duplicated, or replaced;
- an earlier immutable receipt changes after restart or later progress;
- the system advances past the active slice's expected checkpoint;
- a plugin, connector, worker, harness, or test fixture commits goal state;
- PostgreSQL or required deterministic adapters were skipped; or
- the final observed source revision differs from the revision under test.

## Slice-by-Slice Golden-Thread Contract

### Slice 1 — Authoring and durable intent

**Starting inputs:** the canonical `.kite` fixture, authenticated task submission,
published agent reference, and immutable goal contract.

**Required traversal:** authenticate the principal, resolve and pin the exact agent
version/definition digest, validate the target and goal, and atomically accept the
user task without creating execution state.

**New receipts:** task id, principal, target identity, accepted submission
idempotency receipt, pinned agent version, definition digest, and goal-contract
identity/digest.

**Expected checkpoint:** `IntentFrozen`.

**Crash boundary:** restart immediately before and after atomic task/goal acceptance.
Before commit, exact resubmission may perform the acceptance. After commit, exact
resubmission returns the original identities; changed content conflicts.

**Negative assertions:** no runtime snapshot, command, harness invocation, context
request, worker item, budget reservation, evidence assertion, or goal completion
exists.

### Slice 2 — Authoritative lifecycle and runtime

**Starting checkpoint:** `IntentFrozen` with every Slice 1 receipt unchanged.

**Required traversal:** start the accepted task, create the initial runtime snapshot,
run the `.kite` runtime behind the kernel transition contract, and persist its first
typed command intent under exact task/goal/command revisions.

**New receipts:** execution/snapshot identity and digest, task and goal revisions,
runtime command identity, command revision, and transition idempotency receipt.

**Expected checkpoint:** `RuntimeActive` at the first honest unavailable external
boundary selected by the canonical program. The active goal remains kernel-owned.

**Crash boundary:** restart before and after snapshot/command persistence and prove
recovery from committed state without rerunning an already committed transition.

**Negative assertions:** no runtime or direct-loop verdict completes the goal; no
unversioned prompt/history state becomes recovery authority; the immutable
`GoalContract` is unchanged.

### Slice 3 — Replaceable harness and plugin boundary

**Starting checkpoint:** `RuntimeActive` with the exact Slice 2 command correspondence.

**Required traversal:** route one bounded non-product harness invocation through the
versioned harness contract and deterministic ACP adapter, normalize its events, and
commit its terminal evidence under kernel CAS. The invocation demonstrates the
harness seam needed by the later repair without claiming GitHub/editor delivery.

**New receipts:** harness profile/capability digest, request payload digest, immutable
invocation identity, ordered event identities, terminal identity, files/tests/result
evidence references, and command settlement receipt.

**Expected checkpoint:** `HarnessEvidenceCommitted`.

**Crash boundary:** cover process loss before prompt acceptance as safely
redeliverable and after prompt acceptance as `harness_outcome_unknown`. The golden
path records normalized evidence; focused suites exhaust both recovery branches.

**Negative assertions:** harness success completes only the bounded command; it does
not complete the task's goal, manufacture provider evidence, or treat ACP session
state as durable authority.

### Slice 4 — Context and semantic-event ingress

**Starting checkpoint:** all Slice 1–3 receipts, plus the canonical G0/G1 provider
fixtures registered through authenticated provider-neutral contracts.

**Required traversal:** persist and pin the `RequestContext` binding at command
creation, resolve immutable G1 context, materialize a bounded authorized
`ContextBundle`, register a cursor-bounded wait, accept `review-delivery-1`, match it
exactly once, and resume only the task revision pinned by the wait.

The tracer follows the production application, dispatcher, runtime, connector, and
harness-envelope seams. It does not call a store to make the transition.

**New receipts:** connector configuration and binding versions, context request and
artifact identities/digests, bundle receipt, durable wait identity and `after_cursor`,
accepted provider delivery identity and event cursor, matched reservation, resumed
command revision, and resumed task revision.

**Expected checkpoint:** `ReviewEventResumedExactRevision`. The next unavailable
capability remains unexecuted. `waiting_for_worker` is not asserted or fabricated.

**Crash boundary:** restart before and after context resolution, event acceptance,
wait reservation, and exact task-revision resume. Accepted-but-unreserved events are
recoverable without connector replay; reserved events resume once; stale task
revisions cannot advance.

**Negative assertions:** raw context bytes, connector credentials, and storage
credentials remain outside durable task/goal/command state; same-content distinct
deliveries remain distinct; configuration drift fails closed; no worker or approval
state exists.

### Slice 5 — Guarded local work delivery

**Starting checkpoint:** `ReviewEventResumedExactRevision`, its bounded
`ContextBundle`, and one kernel-derived repair intent for `review-17` and `review-23`.

**Required traversal:** perform the complete offline, authorization, leased execution,
post-effect uncertainty, non-reassignment, and reconciliation sequence defined above
through a deterministic out-of-process worker and deterministic ACP harness.

**New receipts:** durable work identity/revision, required-capability and workspace
digests, offline/offer receipt, authorization receipt(s), lease/fence receipt,
immutable invocation/effect-barrier identities, uncertain terminal, reconciliation
case/evidence/resolution, normalized repair result, `workspace-r2`, changed-file
receipt, passing-test receipt, and parent command settlement.

**Expected checkpoint:** `LocalRepairReconciled`. The parent task is active and ready
to refresh external evidence; worker/harness success has not completed the goal.

**Crash boundary:** restart before and after work persistence, offer/lease grant,
authorization, invocation start, effect barrier, terminal, uncertain-case creation,
and reconciliation resolution. Exactly one authoritative successor path may win.

**Negative assertions:** offline work does not fail; post-effect lease loss does not
requeue; stale fences cannot progress work; late results are audit/reconciliation
input only; no worker or harness resolves its own uncertainty or completes the goal.

### Slice 6 — Governed connector and harness control plane

**Starting checkpoint:** the same repair path and receipts through Slice 5, now with
deployment-owned identity, classification, policy, profile, secret-reference, and
budget fixtures.

**Required traversal:** authenticate every principal/workload, select the pinned
approved harness profile, authorize workspace/capabilities/residency/classification,
resolve only opaque secret references at the owning process boundary, atomically
reserve every applicable budget before billable dispatch, execute the deterministic
repair, settle reported usage exactly once, and release unused reservation.

The primary golden path uses sufficient deterministic budget and approved policy so
it advances. The same cumulative gate also observes one fail-closed pre-dispatch
variant—such as exhausted budget or denied capability—without running the harness;
focused suites cover the full policy matrix.

**New receipts:** authenticated deployment/principal/profile identities, policy
revision and decision digest, classification/residency decision, opaque credential
profile reference, applicable budget-set digest, reservation identities, settlement
identity, metering guarantee, and authorization result.

**Expected checkpoint:** `GovernedRepairAuthorized` after the successful deterministic
repair, with the denied/waiting variant independently proven fail-closed.

**Crash boundary:** restart before and after policy decision persistence, multi-budget
reservation, dispatch authorization, usage settlement, and unused-capacity release.
No crash creates unreserved dispatch or double settlement.

**Negative assertions:** secrets never appear in source, protocol messages, context
artifacts, work state, audit, logs, or tracer output; estimates never satisfy an exact
cost budget; denial, budget wait, or identity mismatch cannot fall back to another
profile.

### Slice 7 — GitHub, coding harnesses, and editor path

**Starting checkpoint:** all governed receipts through Slice 6 and the production
adapter contracts selected for V1.

**Required traversal:** replace the synthetic Channel/Context edge with the official
GitHub connector for PR/review/check evidence, replace the reference worker edge with
the VS Code extension's editor-neutral worker core, derive the current PR/workspace
without pasted identifiers, obtain mutation approval in the extension, and execute
the same bounded `workspace-r1` to `workspace-r2` repair using each required approved
ACP harness profile in the profile conformance matrix.

The deterministic golden gate still uses hermetic GitHub/editor fakes at their public
adapter boundary. Separate live smoke tests validate real credentials and processes
when available; they do not replace the deterministic gate.

**New receipts:** GitHub connection/configuration identity, authenticated webhook or
poll-repair delivery identity, editor session/workspace-trust identity, approval UI
receipt, selected harness-profile identity, normalized branch/commit evidence, and
updated PR evidence reference.

**Expected checkpoint:** `ProductRepairEvidenceCommitted`. The real product path has
returned one approved repair result, then refreshed to G2: reviews resolved, required
checks pass, PR still open. The task waits durably for G3.

**Crash boundary:** restart/disconnect before and after webhook acceptance, poll
repair, editor offer/lease, approval response, ACP launch, mutation barrier, normalized
result, and G2 wait registration. Reconnect/replay preserves identities and does not
repeat the repository mutation.

**Negative assertions:** Cursor-only APIs are not execution dependencies; extension
or connector does not merge; live network/credentials are unnecessary for the
deterministic gate; provider-specific payloads do not enter `.kite` or kernel runtime
state; full coding transcripts do not return by default.

### Slice 8 — Repeated repair loop and goal completion

**Starting checkpoint:** `ProductRepairEvidenceCommitted`, current G2 artifacts, and
one durable wait for the next PR change.

**Required traversal:** accept G3, resume the exact wait/task revision, resolve fresh
immutable PR/review/check context, and let the runtime propose `CompleteGoal` with
criterion-by-criterion current evidence. The kernel validates evidence ownership,
schema, subject, freshness, task and goal revisions, and all three immutable goal
criteria before committing completion.

The full scenario MUST also prove the Repair B cycle, not merely Repair A:

1. after the first repair, accept G2a with its distinct delivery identity;
2. create and authorize one new bounded repair while preserving prior receipts;
3. return new normalized repair evidence without reopening terminal history;
4. accept G2b and refresh checks/review evidence; and
5. accept the final G3 merged-state delivery.

**New receipts:** second-cycle event/context/wait/work/invocation evidence, refreshed
criterion evidence identities, `CompleteGoal` proposal identity, exact expected goal
revision, and kernel goal-completion receipt.

**Expected checkpoint:** `GoalCompletedFromMergeEvidence`, with task lifecycle
finished and goal phase completed.

**Crash boundary:** restart before and after new-review correlation, second repair
settlement, final context refresh, completion proposal persistence, evidence
validation, and goal CAS. Exact replay returns the same terminal goal receipt; stale
or partial evidence cannot complete.

**Negative assertions:** neither adapter merges the PR; review resolution or passing
checks alone are insufficient; old evidence cannot satisfy a newer subject/revision;
duplicate G3 delivery creates no duplicate transition; late post-completion events
are audited/ignored according to the public contract and do not reopen the goal.

## Adapter Evolution by Slice

| Adapter | First legal use | Evolution rule |
|---|---|---|
| Canonical task/agent fixture | Slice 1 | Stable scenario and goal ids; evolve only with the owning source/task contract. |
| Deterministic runtime driver | Slice 2 | Uses the production runtime transition interface; never writes state. |
| Deterministic ACP harness | Slice 3 | Remains the hermetic harness edge through Slice 8 and shares conformance with required live profiles. |
| GitHub-shaped Channel/Context fixture | Slice 4 | Uses provider-neutral authenticated connector contracts; replaced, not bypassed, by the Slice 7 product adapter. |
| Deterministic out-of-process worker | Slice 5 | Exercises the versioned worker contract; Slice 7 editor worker must pass the same required core. |
| Deterministic policy/profile/budget fixtures | Slice 6 | Supply deployment-owned inputs and receipts; never secrets. |
| Hermetic GitHub and editor product adapters | Slice 7 | Exercise the official production adapter boundaries without live services. |
| Repeated provider timeline | Slice 8 | Adds a second review/repair cycle and final merge evidence without changing earlier fixture identities. |

## Public Observation Contract

The tracer may assert only values available through authenticated application
responses, task/event subscriptions, public task/goal read models, connector/harness
receipts returned to callers, and observable disposable-workspace outcomes. The
tracer records opaque receipt identities and compares them across replay/restart.

Focused suites MAY inspect row/revision fingerprints to prove SQL invariants. Those
fingerprints are verification evidence, not input to the golden-thread oracle.

The public observation at every checkpoint includes:

- task lifecycle and operational status;
- goal phase and revision;
- current runtime command kind/state/revision where publicly exposed;
- owned evidence references and stable failure/wait reason;
- the checkpoint's newly returned receipts; and
- absence of receipts belonging to future slices.

## Golden-Thread Release Evidence

Every slice records one machine-readable or strictly structured evidence block with:

```text
scenario: babysit-pr-golden-thread-v1
source_revision: <exact git revision>
database: PostgreSQL 16 fresh migration
previous_checkpoint: <checkpoint or none>
expected_checkpoint: <checkpoint>
observed_checkpoint: <checkpoint>
preserved_receipts: <count and digest>
new_receipts: <typed identity list>
crash_points: <before/after points exercised>
focused_gate: <command and result>
cumulative_gate: <command and result>
skips: none
```

Any required skip, source-revision mismatch, receipt-digest drift, or checkpoint
mismatch makes the slice gate red.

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
- a disposable repository workspace containing two ordered bounded repairs; and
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
