# ADR 0001: Keep Slice 4 context and event ingress kernel-owned

## Status

Accepted for Slice 4. [ADR 0003](0003-controller-performs-approved-actions.md)
amends the deferral of connector actions, and
[ADR 0005](0005-connectors-judge-conditions-controller-completes-goals.md)
amends the deferral of connector authority over goals.

## Decision

Kiteframe adds immutable connector configurations with Channel and Context
roles. Connectors authenticate and normalize input, but the Rust kernel owns
registration, schema validation, persistence, event cursors, deduplication,
correlation, command claims, artifact metadata, and task/goal transitions.

Event and context work use dedicated dispatch paths. The established harness
dispatcher remains responsible for harness commands and continues to fail
unsupported runtime commands closed until their dedicated Slice 4 dispatcher
is installed. The existing `RequestContext` and `WaitForEvent` runtime-command
payloads remain compatible; Slice 4 state is durable kernel state rather than
a new runtime snapshot protocol.

## Consequences

The system keeps exactly one durable authority and can recover without
replaying connector side effects. Provider identity, credentials, raw payloads,
and storage credentials stay outside `.kite`, ACP request state, and durable
task/goal/snapshot/command records. A `ContextBundle` is bounded materialized
content, not a connector capability.

This deliberately defers Action-role registration, connector secrets and
profile governance, provider mutations, worker delivery, and any connector
authority to complete a goal. Those belong to later slices.
