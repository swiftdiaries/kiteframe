# ADR 0005: Connectors judge conditions and the controller completes goals

## Status

Accepted 2026-12-16. Amends ADR 0001, which deferred any connector authority to
complete a goal.

## Decision

A connector returns a verdict, satisfied or unsatisfied, for one goal condition
at a time. The controller judges all conditions together and alone decides that
the goal is met. A model never supplies a verdict.

Verdicts judged together come from the same wake and are recorded close
together. A connector that cannot read the provider fully reports unsatisfied.

## Consequences

The provider's rules, such as which checks are required, live in the connector.
A faulty connector can therefore report a false verdict, so each observation
keeps its facts, source digest and connector version for audit.
