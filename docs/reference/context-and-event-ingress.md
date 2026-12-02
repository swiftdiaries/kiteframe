# Context and event ingress

Slice 4 adds provider-neutral external input to the existing Rust-owned agent
lifecycle. This reference is normative for the terms and authority split used
by its registration, event, wait, and context-delivery interfaces.

## Vocabulary

| Term | Meaning | Avoid |
|---|---|---|
| **connector configuration** | An immutable, authenticated registration, owned by the principal that created it, that declares one or more roles and limits. | plugin configuration, provider configuration |
| **Channel role** | The connector role that authenticates a delivery and normalizes it into a semantic event. | webhook, event source |
| **Context role** | The connector role that resolves a pending context request into an immutable artifact. | context provider, fetcher |
| **semantic event** | A versioned, schema-closed, provider-neutral statement of fact accepted by the kernel. | webhook payload, provider event |
| **event definition** | The immutable schema and limits for one semantic event type and version. | event schema without a version |
| **binding** | An immutable deployment mapping from a semantic event definition to its correlation and task-start behavior. | route, trigger |
| **event cursor** | The kernel-assigned, monotonically ordered identity of an accepted semantic event. | provider sequence number |
| **durable wait** | A cursor-bounded, version-pinned `WaitForEvent` command owned by one task revision. | subscription, listener |
| **context artifact** | An immutable metadata record for resolved evidence, including provenance, classification, schema, digest, and opaque storage reference. | raw connector payload, cached context |
| **ContextBundle** | The bounded, authorized materialization of context artifacts delivered to a harness invocation. | connector session, credential bundle |

Provider names, endpoints, OAuth material, secrets, raw provider payloads, and
connector-managed storage credentials are never `.kite` vocabulary and never
enter durable task, goal, snapshot, command, or ACP request state.

## Authority and dispatch topology

The Rust kernel owns connector-configuration registration, semantic-event
acceptance, deduplication, correlation, task revision compare-and-set,
artifact metadata, and every task/goal transition. An authenticated connector
can propose a normalized semantic event or an artifact result; it cannot
advance a task directly, create evidence outside the kernel, or complete a
goal.

The existing harness dispatcher remains responsible only for `InvokeHarness`.
Slice 4 evolves `RequestContext` and `WaitForEvent` through dedicated context
and event dispatch paths. They may share the kernel's durable command-claim
and revision rules, but they must not become cases in a provider-neutral
"all external commands" dispatcher. `RequestApproval` has no dedicated path, so
the harness dispatcher fails it closed with `runtime_command_unavailable`.

The scheduler does not list a `RequestContext` or a `WaitForEvent`, so these
commands never use a place in its dispatch window. A `RequestContext` stays
`pending` until a receipt resolves it. If no receipt arrives, the task waits
until its owner cancels it or its session closes. The same is true of a pending
`RequestContext` that has no reservation. If a receipt commits but its dispatch
fails, an exact replay of the receipt or a restart resumes the dispatch. If the task revision changes first, for example by a pause
and a resume, the receipt dispatch becomes `late` and the command stays
`pending`.

The shipped binary installs no artifact content loader, so an `InvokeHarness`
that needs a `ContextBundle` fails there.

An earlier release could claim a `RequestContext` as `harness-dispatcher-v1`
and stop before it failed the command. The scheduler still lists such a claim
and fails the task with `runtime_command_unavailable`. The claim changed the
command revision that the reservation pins, so a receipt cannot complete the
command. Its dispatch becomes `late`.

`RequestContext { evidenceType, subject }` and
`WaitForEvent { eventType, correlation }` retain their existing canonical
runtime-command shape. Slice 4 attaches versioned definitions and durable
resolution state outside the pure `kite.v1` runtime rather than expanding the
runtime input or snapshot protocol. This preserves published definitions,
snapshot digests, recovery without replay, and existing command ceilings.

## Connector ownership

A connector serves only tasks that have the same owner. The kernel compares
the connector's registered owner with the principal on the durable task row.
It never takes the principal from caller input for this comparison.

- **Selection:** Only connectors that the task owner registered are candidates
  for `RequestContext` and `WaitForEvent`. Another principal's connector
  cannot be selected, and it cannot make the owner's selection ambiguous. If
  the owner has no matching connector, the error is the same whether or not
  another principal has one.
- **Acceptance:** The kernel applies the rule again to a context receipt, a
  plugin-unavailable report, an event match, a resumption, and a
  `ContextBundle` read. This covers rows that were pinned to another
  principal's connector before the rule existed.

Rows that were pinned to another principal's connector converge as follows:

| Row | Result |
|---|---|
| Context reservation without an artifact | Receipts and plugin-unavailable reports fail as if the reservation is absent. A `pending` command waits until the task owner cancels the task. A command that an earlier release claimed as `harness-dispatcher-v1` fails with `runtime_command_unavailable`. |
| Reserved context dispatch | The dispatch becomes `late`. The command gets no completion and no late audit. A `pending` command, or a command that the context dispatcher claimed, waits until the task owner cancels the task. A command that an earlier release claimed as `harness-dispatcher-v1` fails as in the row above. |
| Active event wait | The wait never matches, and the delivered event becomes `unmatched`. The task waits until its owner cancels it. |
| Reserved event match | The dispatch becomes `stale`. The command gets no completion and no late audit. The task waits until its owner cancels it. |
| Artifact that a task already consumed | The artifact cannot be materialized or sent to a harness. |

## Session close and recovery

A context receipt for a session that is not active fails with `SessionClosed`
and inserts nothing. An exact replay of an earlier receipt still returns the
stored artifact. If the session closes after the receipt, the context dispatch
becomes `late` with one audit on the cancelled command. If the command was
completed before the close, the dispatch becomes `completed`.

The context and event dispatchers read every unfinished dispatch in pages at
startup.
A row that cannot resume because of its own stored state is logged, counted as
skipped, and left for inspection. Rows after it are still recovered. A database
failure stops startup. Agent-command recovery runs before these dispatchers and
still stops startup on a corrupt command of a running task.

## Compatibility and recovery constraints

- ACP v1 and feature-gated ACP v2 receive equivalent Slice 4 behavior; neither
  weakens an existing private application method.
- All accepted inputs are normalized and persisted before acknowledgement.
  Duplicate normalized content is idempotent; reuse of a delivery identity
  with different normalized content conflicts.
- A connector re-registration creates a new immutable version. A pending wait
  or context request remains pinned to the version it was created against.
- Recovery reads committed events, waits, artifact metadata, and command state;
  it never replays a connector delivery or re-runs a context resolver merely
  to reconstruct kernel state.
- A harness receives only a bounded `ContextBundle`; it never receives a
  connector credential, opaque storage credential, or authority to resolve an
  artifact itself.

## Provider-neutral conformance

The same ingress interface must accept a GitHub-shaped review fixture and a
synthetic SLO fixture. The fixtures may differ in registered definitions and
normalized fields, but authentication, schema validation, durable acceptance,
deduplication, correlation, cursor assignment, and expected-revision task
advancement are identical.

## Slice 5 through Slice 8 handoff

Slice 4 is complete. Later slices consume its immutable boundaries rather than
renaming or bypassing them:

- Slice 5 work delivery consumes kernel-owned task revisions and semantic
  evidence; it does not let a worker, lease, or approval complete a goal.
- Slice 6 connector governance pins connector configuration versions and keeps
  secrets outside semantic events, context artifacts, and `ContextBundle`s.
- Slice 7 provider integrations and editors consume the portable harness
  envelope and bounded `ContextBundle`; provider-specific optimizations remain
  profile-negotiated and cannot introduce `.kite` provider vocabulary.
- Slice 8 end-to-end product behavior composes these kernel-owned receipts and
  explicit goal authority; it does not turn a provider callback or harness
  completion into goal completion.

These are dependency handoffs, not detailed delivery plans. They preserve
version pinning, bounded context, kernel authority, and provider neutrality.
