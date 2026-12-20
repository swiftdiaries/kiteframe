# Rust style

Read this before you write or review Rust in `src/` or `tests/`. Each rule
names code that already follows it. Copy the shape, not the names. Grep for
the symbol; line numbers drift.

The rule behind all of them: **if a rule matters, make the compiler, a type,
or a test enforce it.** A comment or a review habit is the last resort.

Where a rule says "no example yet", the rule still applies to new code.

## 1. Design rules

Some existing code still breaks these rules; do not copy it.

- **Deep modules, small interfaces.** A module hides a lot of behaviour behind
  a few entry points. `PersistedAuthorizer` exposes `new` and `authorize`, and
  hides the policy cache, recompilation, and the store reads behind them
  (`src/policy/authorize.rs`).
- **SQL lives only in `src/store`.** Other production modules call a
  `PostgresStore` method; they never write `sqlx::query*` or reach for
  `store.pool()`. Tests may read rows directly to assert durable state.
- **No trait without a second adapter.** A trait earns its place when two
  types implement it. A test fake counts as the second adapter. `HarnessPlugin`
  has `BuiltinHarnessPlugin` and `AcpHarnessPlugin`; `ProtocolAdapter` has
  `V1Adapter` and `V2Adapter`; `AuthenticatedMcpPeer` has `RmcpPeer` and the
  `FakePeer` in `tests/mcp_catalog.rs`. With one implementation, use a struct.
- **One concept per file.** Split a file when it holds two concepts, not when
  it gets long. `src/harness/acp/permissions.rs` holds ACP permission mapping
  and nothing else.
- **No boolean parameters that switch behaviour.** Use an enum so the call
  site says what it does. `Parser::call` takes `DefinitionSyntax::Workflow` or
  `DefinitionSyntax::Agent` (`crates/kiteframe-dsl/src/parser.rs`).
- **Delete replaced code.** When a new path replaces an old one, migrate the
  callers and delete the old path in the same change. No shims, no
  re-exports kept "for compatibility", and no `dead_code` kept for a later
  slice. No example yet.
- **Persisted strings and lock and statement order are contracts.**
  - A string written to PostgreSQL is a wire format. Map it in one place, as
    `HarnessInvocationState::as_str` and `HarnessInvocationState::parse` do
    (`src/store/models.rs`). Name a stored constant once, as
    `HARNESS_DISPATCHER_CLAIMANT` is (`src/store/agent.rs`); tests pin its
    literal value, so renaming it is a migration.
  - Row-lock order is documented in
    `docs/reference/agent-runtime-and-goal-lifecycle.md` and pinned by
    `tests/postgres_lock_order.rs`. A change to the order changes the reference
    and the test together.
  - Statement order inside a transaction is a contract too. The lock-order
    tests pin the order of the locking statements; nothing pins the rest yet.
    State the order in a comment where it is load-bearing.

For decisions behind these rules, read [`docs/adr/`](../adr/). For which layer
proves which behaviour, read
[`docs/guides/testing-kiteframe.md`](../guides/testing-kiteframe.md).

## 2. Fail closed by construction

- **Unknown input is an error, not a default.**
  `Capability::from_deployment_tag` (`src/domain.rs`) and
  `HarnessInvocationState::parse` reject any string they do not name.
- **The default implementation denies.** `AgentKernel::with_harness_registry_routes`
  (`src/engine/harness.rs`) installs `DenyContextArtifactContentLoader`
  (`src/context_bundle.rs`); content loading has to be turned on, not off.
- **An unknown outcome is not a success.** When the harness lifecycle closes
  without a terminal, `invoke_registered_managed_from_sequence_with_acceptance_barrier`
  (`src/harness/registry.rs`) records `HarnessTerminal::OutcomeUnknown`.
- **A value that cannot be compared is not treated as absent.**
  `CedarAuthorizer::decide` (`src/policy/authorize.rs`) passes
  `Argument::Uncomparable` pointers to the policy as their own list, so a
  permit that allows a missing argument does not allow an uncomparable one
  (`compile` in `src/policy/compile.rs`).
- **No `_` arm on a decision enum, and no `unreachable!()` on a request path.**
  Match every variant, as both `PermissionChoice` matches in
  `Engine::resolve_permission` (`src/engine/mod.rs`) do. If a variant
  cannot legally appear, return an error that names the broken contract.

## 3. Types carry the invariant

- **Parse, don't validate.** Turn flat configuration into a type where the
  bad combination cannot be written. `HarnessConfig::from_values`
  (`src/config.rs`) parses `KITEFRAME_BIND` into `HarnessMode::Server { bind }`
  or `HarnessMode::Stdio`, so no code holds a server mode without an address.
  Data that belongs to one mode belongs in its variant; `HarnessConfig` still
  keeps `local_principal` beside `mode`, which only the parser keeps
  consistent.
- **`Deserialize` goes through the constructor.** `HarnessProfileId`
  (`src/harness/types.rs`) implements `Deserialize` by calling
  `HarnessProfileId::new`. Do not derive `Deserialize` on a type whose `new`
  validates.
- **Brand identifiers.** IDs are newtypes, not bare `Uuid` or `String`:
  `SessionId`, `RunId`, `FrameId` (`src/domain.rs`).
- **Closed wire types.** Serialized inputs use
  `#[serde(deny_unknown_fields)]`, as `KiteFrameState` does
  (`src/agent/kite.rs`).
- **Capabilities by visibility.** `bind_tool` is the only way to make a
  `BoundTool`, so every call passes through `ValidatedBoundTool`'s target
  check (`src/tools/bound.rs`). Copy the private constructor, not the sealed
  trait: `BoundTool` has one implementation, which §1 forbids.
- **Name a test-only surface.** Items that tests need are public only under
  the `test-support` feature, as `AgentRuntime` is (`src/agent/runtime.rs`).

## 4. Secrets

- **A secret is a `Secret`, never a `String`.** `Secret` (`src/domain.rs`)
  has no printable form and must be unwrapped with `expose`.
- **Write `Debug` by hand on any type that holds one.** `BearerBinding` and
  `HarnessConfig` (`src/config.rs`) redact their secret fields;
  `AcpChildEnvironment` prints only its keys. The test
  `debug_output_redacts_database_model_and_bearer_secrets` proves it.
- **Errors say where, never what.** `parse_external_harness` maps a serde
  error to `ConfigError::InvalidExternalHarnessCommand`, which names the
  variable, not its value.
- **Compare tokens in constant time.** `BearerAuthenticator::authenticate`
  (`src/protocol/transport.rs`) hashes the candidate, compares it with
  `ct_eq` against every binding, and does not exit early.
- **Child processes get an explicit environment.** `AcpStdioClient::spawn_inner`
  (`src/harness/acp/client.rs`) calls `env_clear()` before it sets the
  configured variables.

`Secret` holds a plain `String`; it is not zeroed on drop. No code yet keeps
secrets out of freed memory.

## 5. Async and lifecycle

- **Pin one generation per request.** `PersistedAuthorizer::pinned`
  (`src/policy/authorize.rs`) takes the compiled policy and its revision from
  one store read, and `PolicyEvaluation` returns the decision with the
  revision that made it.
- **Never hold a sync lock across an await.** Say so where the lock is taken,
  as `PersistedAuthorizer::compiled` does.
- **Every wait races cancellation.** Put the cancel branch first in a
  `biased` select, as `AcpHarnessPlugin::run` does
  (`src/harness/acp/adapter.rs`).
- **Ownership is lifetime.** Dropping a handle stops its work:
  `ManagedHarnessInvocation` and `LifecycleTask` abort their tasks, and
  `ActiveInvocationGuard` removes its registry entry (`src/harness/registry.rs`).
- **Field order is drop order.** If teardown order matters, say so on the
  struct. No example yet.
- **Fakes, not mocks.** Inject through small traits such as `SessionAuthorizer`
  and `ModelClient`, and write fake structs inline in the test, as
  `tests/sequential_runtime.rs` does.

## 6. Errors

- **Messages name the fix.** `ConfigError::TlsTerminationRequired` says
  "remote mode requires KITEFRAME_TLS_TERMINATED=true" (`src/config.rs`).
- **A denial is a value; only a failure is an error.**
  `SessionAuthorizer::authorize` returns `Ok` with `PolicyDecision::Forbid`
  or `PolicyDecision::NeedsPermission`, and keeps `PolicyError` for an
  authorizer that could not decide (`src/policy/authorize.rs`).
- **Keep transport out of domain modules.** `src/agent`, `src/engine`,
  `src/policy`, and `src/store` import neither `axum` nor the ACP crate.
  Protocol code maps their errors at the edge.
- **Don't over-validate what another component owns.** Refuse only what no
  valid input could be. No example yet.

## 7. Lints and tooling

What is configured:

- `unsafe_code = "forbid"` in `Cargo.toml`. There is no unsafe code and no
  FFI; do not add any.
- CI runs `cargo fmt --all --check` and
  `cargo clippy --all-targets --all-features -- -D warnings` with Clippy's
  default lint set. No extra Clippy groups, `clippy.toml`, `rustfmt.toml`, or
  dependency policy file is configured.

Review rules, not enforced by a tool:

- For a new lint exception, write `#[expect(lint, reason = "...")]`, so the
  exception fails when it goes stale. Existing code uses `#[allow]`; do not
  copy it.
- Do not add `unwrap()`, `expect()`, or `panic!` on a request path. Return an
  error, or recover where the comment proves it safe, as
  `PersistedAuthorizer::compiled` does with a poisoned lock. Tests may unwrap.

## 8. Tests

[`docs/guides/testing-kiteframe.md`](../guides/testing-kiteframe.md) owns the
test layers, race tests, durable fixtures, and the release gates. In addition:

- **No sleeps for readiness.** Poll a named condition under a timeout and fail
  with a message, as `wait_for_blocked_connections` does
  (`tests/postgres_lock_order.rs`).
- **Pin contracts to their documents.** `include_str!` the reference or
  fixture and assert on it: `frozen_runtime_reference_pins_global_postgres_lock_order`
  (`tests/postgres_lock_order.rs`) and the fixtures in
  `tests/acp_conformance.rs`.
- **Never edit an observed expectation to make new code pass.** A changed
  fixture is a changed contract; say so in the change. No example yet.
- **Gate test-only behaviour** with `#![cfg(feature = "test-support")]`, as
  `tests/postgres_lock_order.rs` does.

## 9. Comments

Say what breaks without the code, or what it stops. Name what is not covered.

- Good: "The lock is never held across an await, and a panic while holding it
  cannot leave the map half-written, so a poisoned lock is still usable."
  (`PersistedAuthorizer::compiled`)
- Bad: restating the line below it, or a comment that claims a check the code
  does not make.

Doc comments on public items state the contract and the failure mode, not the
implementation.

## Review checklist

1. Can an error or unknown value become an allow or a success? Is there a `_`
   arm on a decision enum, or an `unreachable!()` on a request path?
2. Can a half-configured state be built? Does `Deserialize` skip the
   constructor?
3. Does any `Debug`, error, or log path see secret bytes?
4. Is any sync lock held across an await? Does every wait race cancellation?
5. Is there SQL outside `src/store`, a trait with one implementation, or a
   `bool` parameter that switches behaviour?
6. Does a change touch a persisted string or a lock order? Are the reference
   and the pinning test changed with it?
7. Is replaced code deleted, with no shim left?
8. Does each test fail for the behaviour it names, without a fixed sleep?
