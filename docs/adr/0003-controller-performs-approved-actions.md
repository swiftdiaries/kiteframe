# ADR 0003: The controller performs approved actions

## Status

Accepted 2026-12-16. Amends ADR 0001, which deferred connector actions.
[ADR 0006](0006-low-reach-actions-need-no-approval.md) amends the approval
rule: low-reach actions need no approval.

## Decision

An agent may change an external system, including merging a pull request. The
harness only proposes an action. The controller (called the kernel in ADR 0001)
checks it against the agent's permissions, gets a person's approval for that
exact action, and performs it through a connector.

A merge is bound to the commit that was observed. If the head has moved, the
action is refused.

## Consequences

The harness never holds provider credentials. Every external change has one
record of who approved it and which rule allowed it. An action whose outcome is
unknown is reconciled by observing the provider, never by repeating it blindly.
Connectors still cannot complete a goal.
