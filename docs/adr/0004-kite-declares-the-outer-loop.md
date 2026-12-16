# ADR 0004: `.kite` declares the outer loop and does not script steps

## Status

Accepted 2026-12-16.

## Decision

An agent's `.kite` file declares its goal, wakes, permissions and limits. It
does not script steps or outcomes (`task`, `on`, `fork`). An existing harness,
reached over ACP, decides how to make progress within a run.

## Why

Scripted steps repeat what a coding harness already does well, and they hide the
parts only Kiteframe can own: when to wake, what is true, what is allowed and
when to stop. The cost is that authors can no longer fix the order of work inside
a run. They constrain it through permissions and the goal instead.

## Consequences

Most of the current agent language is replaced. The workflow language is not
affected by this decision.
