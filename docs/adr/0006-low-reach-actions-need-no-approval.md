# ADR 0006: An agent may perform low-reach actions without approval

## Status

Accepted 2026-12-28. Amends ADR 0003, which required a person's approval for
every action.

## Decision

A `.kite` file lists each action under `allow` or `ask`. The controller performs
an `allow` action without asking a person. It asks a person before each `ask`
action, as ADR 0003 describes. `workspace.*` entries and reads, such as
`service.logs.read`, are not actions, and this decision does not change them.

An action is low-reach when a person can ignore or undo it and it changes
nothing that ships. Exactly four action types are low-reach, and only they may
be listed under `allow`:

- submitting a review that does not approve;
- posting a comment;
- opening a draft pull request;
- dispatching a workflow that the definition names, run from the default
  branch. Its inputs are fixed by the definition, or are a commit SHA or a
  number from an observation. They are never text that a run or an outsider
  wrote.

Every other action type is ask-only. That includes merging (a revert too),
approving, marking a pull request ready, enabling auto-merge, closing, pushing
to an existing branch, resolving an issue and deploying. Adding a low-reach
type takes an ADR.

The connector that performs an action type declares which of the four it is, if
any. A type with no declared reach is ask-only. Publishing a definition that
lists an ask-only action under `allow` fails. The controller checks reach again
when it performs the action. It refuses an action that fails its type's
condition, such as an approving review. It asks a person when a connector
version no longer declares the type low-reach.

The rest of ADR 0003 stands. The harness only proposes. The controller checks
every action against the agent's permissions and performs it through a
connector. A merge stays bound to the commit that was observed, and a review is
bound the same way: it names that commit and is refused if the head has moved.

## Why

These agents run with no person attached: a review on every new pull request, a
watch that lasts days. Asking for approval on every comment would stall them, or
train people to approve without reading.

## Consequences

An agent can post something wrong, or something a hostile pull request talked
it into, with no person in between. A comment can also disclose what the run
read, such as logs or an error payload, and that cannot be undone. The harm is
bounded by the four types, by the agent's `limits`, and by stop.

ADR 0003 gives every external change one record of who approved it and which
rule allowed it. An unattended action has no approver. Its one record names the
rule that allowed it and the connector version that declared its reach, and
says that no person approved it.

The person's check moves from each action to the definition. Whoever may publish
a `.kite` file decides what its agent does unattended, so the `may` block must
be reviewed at publication. The [headless pivot](../headless-pivot.md) decides
how: a definition is published only from a commit merged to the default branch.
Until Kiteframe enforces that, publishing a definition with an action under
`allow` fails. A workflow dispatch is only as low-reach as the workflow it
starts. The definition names that workflow, and its reviewer decides. A workflow
that deploys or writes to a default branch must be listed under `ask`.

A connector's reach declaration is trusted, so installing a connector version is
a reviewed change.

Three things stay open and need a rule before a connector first performs an
unattended action. A comment or review body can command other automation, such
as `/merge` or `bors r+`. A draft pull request can change workflow files or
`.kite/` files on its branch. An `ask` in an assignment that a trigger started
has no named person to go to.
