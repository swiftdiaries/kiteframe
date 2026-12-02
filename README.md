# Kiteframe

Kiteframe runs durable workflows and agents. You write them in `.kite` files.

The `kiteframe-harness` process compiles the files, applies policy, and runs the work.
It keeps all state in PostgreSQL.
If the process stops, it can recover the work after a restart.
Clients use the Agent Client Protocol (ACP).
The Python client and the TypeScript client do not keep durable state.

For an example, see [support.kite](examples/support.kite).

## How it works

```mermaid
flowchart LR
    client["ACP client"] --> app
    subgraph process["kiteframe-harness"]
        app["Application"] --> engine["Workflow engine"]
        app --> kernel["Agent kernel"]
        engine --> policy{"Cedar policy"}
    end
    engine --> model["Responses model"]
    policy -->|allow| mcp["MCP tools"]
    kernel --> harness["Agent harness"]
    engine <--> db[("PostgreSQL")]
    kernel <--> db
```

The workflow engine runs workflows. It applies policy before each tool call.
The agent kernel controls tasks and goals.
A harness does the agent work and gives its result to the kernel.
Only the kernel can change the durable task and goal state.

For more information, see these documents:

- [Kite language](docs/reference/kite-language.md)
- [Session policy](docs/reference/session-policy.md)
- [Authority of the kernel](docs/guides/building-on-kiteframe.md#extend-the-core-safely)
- [Runtime boundary](docs/reference/agent-runtime-and-goal-lifecycle.md#runtime-boundary)

### Task lifecycle

```mermaid
stateDiagram-v2
    [*] --> accepted
    accepted --> running: start
    running --> succeeded: root done or goal complete
    running --> failed: task failure
    accepted --> cancelled: cancel
    running --> cancelled: cancel
    succeeded --> [*]
    failed --> [*]
    cancelled --> [*]
```

A task and its goal have different states.
A task can succeed when its goal is not complete.
A pause does not change the task lifecycle.

For all states, see [Lifecycle and optimistic commands](docs/reference/user-task-and-goal-contract.md#lifecycle-and-optimistic-commands).
For goal rules, see [Evidence, completion, and blockers](docs/reference/user-task-and-goal-contract.md#evidence-completion-and-blockers).

## Run Kiteframe locally

Before you start, get these items:

- The Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml)
- A PostgreSQL database
- A model server that is compatible with the Responses API

1. Make sure that the Git tree is clean.
2. Set the variables. Replace the example values with your values.

   ```bash
   export KITEFRAME_SOURCE_REVISION="$(git rev-parse HEAD)"
   export KITEFRAME_DATABASE_URL=postgres://postgres:postgres@localhost/kiteframe
   export KITEFRAME_PRINCIPAL=local-user
   export KITEFRAME_RESPONSES_BASE_URL=https://api.example.com/v1
   export KITEFRAME_RESPONSES_API_KEY=replace-me
   export KITEFRAME_RESPONSES_MODEL=replace-me
   ```

3. Start the harness.

   ```bash
   cargo run --bin kiteframe-harness
   ```

The harness reads one ACP message on each line of standard input.
It applies the database migrations when it starts.

To write a definition, see [Kite language](docs/reference/kite-language.md).
To publish and start it, see [Build with Kiteframe today](docs/guides/building-on-kiteframe.md#build-with-kiteframe-today).

## Run Kiteframe as a server

The harness does not supply TLS. Put a TLS proxy in front of it.

1. Set the variables in the local procedure. You do not need `KITEFRAME_PRINCIPAL`.
2. Set the server variables. Replace the example secret.

   ```bash
   export KITEFRAME_BIND=127.0.0.1:8080
   export KITEFRAME_TLS_TERMINATED=true
   export KITEFRAME_BEARER_BINDINGS='[{"secret":"replace-me","principal":"service-user"}]'
   ```

3. Start the harness.

   ```bash
   cargo run --bin kiteframe-harness
   ```

The harness serves ACP at `/acp` through WebSocket and Streamable HTTP.

For the private ACP methods, see [Build with Kiteframe today](docs/guides/building-on-kiteframe.md#build-with-kiteframe-today).
To configure an external harness, see [Live ACP certification setup](docs/guides/testing-kiteframe.md#live-acp-certification-setup).

## Status

You can use these functions now:

- Workflows and their recovery after a restart ([Kite language](docs/reference/kite-language.md))
- Agent definitions, tasks, and goals ([tasks and goals](docs/reference/user-task-and-goal-contract.md))
- Three harnesses: the built-in Responses harness, and
  Codex ACP and DeepSeek Harness ACP ([developer guide](docs/guides/building-on-kiteframe.md#build-with-kiteframe-today))
- Context and event input from any provider ([context and events](docs/reference/context-and-event-ingress.md))

These functions are not available:

- Guarded local work (Slice 5)
- Connector control (Slice 6)
- GitHub connectors and editor support (Slice 7)
- The full `babysit_pr` agent (Slice 8)

For the plan, see [Current boundary and future seams](docs/guides/building-on-kiteframe.md#current-boundary-and-future-seams).

## Test a change

`DATABASE_URL` must point to a database that you can discard.
To select the correct tests, see [Choose the right test layer](docs/guides/testing-kiteframe.md#choose-the-right-test-layer).
Before you complete a change, see [Feature-work checklist](docs/guides/testing-kiteframe.md#feature-work-checklist).

1. Put `DATABASE_URL` in a `.env` file. Git ignores this file.
2. Run these commands from the repository root.

   ```bash
   set -a; source .env; set +a
   export KITEFRAME_SOURCE_REVISION="$(git rev-parse HEAD)"
   cargo fmt --all -- --check
   cargo clippy --all-targets --all-features -- -D warnings
   cargo test --all-features
   (cd clients/python && uv run ruff check . && uv run pyright && uv run pytest)
   (cd clients/typescript && bun install --frozen-lockfile && bun run typecheck && bun test && bun run build)
   ```

## Documentation

- [Developer guide](docs/guides/building-on-kiteframe.md)
- [Testing guide](docs/guides/testing-kiteframe.md)
- [Kite language](docs/reference/kite-language.md)
- [Tasks and goals](docs/reference/user-task-and-goal-contract.md)
- [Agent runtime](docs/reference/agent-runtime-and-goal-lifecycle.md)
- [Context and events](docs/reference/context-and-event-ingress.md)
- [Session policy](docs/reference/session-policy.md)
- [Architecture decision: context and events](docs/adr/0001-slice-4-kernel-owned-context-and-event-ingress.md)
- [Designs](docs/superpowers/specs) and [plans](docs/superpowers/plans)

## License

Kiteframe uses the Apache License 2.0. See [LICENSE](LICENSE).
