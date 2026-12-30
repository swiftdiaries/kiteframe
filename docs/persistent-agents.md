# Kiteframe persistent agents: proposed direction

> **Status: direction agreed 2026-12-16 (decisions 1 to 4, and the name "controller"), and decision 8 agreed 2026-12-28. The rest is proposed.** This page proposes what Kiteframe is for and which words to use. Once the words are approved, they move to a root `CONTEXT.md`; until then, keep using the names in the code. The `.kite` files below are targets: they do not compile today. [Where we are](#where-we-are) lists what the code does at `7fa0af3`. Accepted ADRs win over this page until they are replaced.

The [headless pivot](headless-pivot.md) extends this direction with triggers, an operator surface and a sandbox port.

## What it is

**Kiteframe keeps an agent working on a goal until evidence shows the goal is met, and never lets it do anything its file does not allow.**

There are two loops, and each has one owner.

| Loop | Owner | Decides |
|---|---|---|
| **Outer:** wake, observe, run, act, sleep | The Kiteframe controller, from the `.kite` file | When to wake, what is true, what is allowed, when to stop |
| **Inner:** read, think, edit, test | An existing harness over ACP (Codex, DeepSeek Harness) | How to make progress in this run |

Two rules follow:

1. **A `.kite` file does not script the inner loop.** It states the goal, the wake-ups, the permissions and the limits.
2. **A model never decides that a goal is met.** The controller decides, from current observations.

## Proposed words

| Word | Meaning | Would replace |
|---|---|---|
| **Agent** | A versioned `.kite` definition: goal, wakes, permissions, limits | workflow |
| **Target agent** | The agent being improved in journey 3, built with any framework. Kiteframe does not run it | the agent |
| **Controller** | The part of Kiteframe that owns the outer loop. It compares observations with the goal and acts on the difference | kernel |
| **Goal** | Conditions that observations must satisfy, at once or for a period | task success, root `done` |
| **Assignment** | One agent version working on one input for one principal. It lives until its goal is met, or it is stopped or exhausted | `UserTask`, session |
| **Observation** | A dated fact from a connector, with a verdict: satisfied or unsatisfied | context artifact, evidence record |
| **Wake** | A reason to look again: an event, a timer, or a time the agent chose | trigger, event wait |
| **Run** | One harness invocation. Most wakes do not need one | invocation, turn, legacy run |
| **Action** | An effect outside the run's worktree, such as a push or a merge. The controller performs it | tool call |
| **Approval** | A person's answer to one exact action | permission, ask |
| **Note** | Something one run leaves for later runs. Notes inform; they never grant permission | history, memory |

### What happens on a wake

1. The controller refreshes the observations. This costs no model tokens.
2. If the goal is met, the assignment ends.
3. If an observation changed since the last run and at least one is unsatisfied, the controller starts a run. It also starts one at a time the agent chose.
4. Otherwise the agent sleeps again.

So `wake every 10m` with `runs: 30` can watch a healthy service for days. A failed run is retried a fixed number of times, then the assignment stops and tells its principal.

## The three journeys

### 1. Babysit this PR and merge it

```text
agent babysit_pr(repository: string, pull_request: integer) {
  goal {
    reviews: "github.unresolved_reviews.v1"
    checks:  "github.required_checks.v1"
    merged:  "github.pull_request_state.v1"
  }

  wake on "github.pull_request.changed.v1"
  wake every 15m

  run coding """Move this pull request toward its goal. Fix only what reviews and checks ask for."""

  may {
    allow workspace.edit, workspace.test
    ask   github.push
    ask   github.merge when reviews, checks
  }

  limits { elapsed: 7d  runs: 40  spend: 20usd  chain: 6 }

  when met start watch_service(repository = repository, revision = merged.revision)
}
```

`github.merge` is bound to the commit that was observed. If the head moves, the action is refused and the agent looks again.

### 2. Monitor the service after the merge and fix regressions

```text
agent watch_service(repository: string, revision: string) {
  goal {
    deployed: "service.deployed_revision.v1"
    healthy:  "service.slo.burn_rate.v1" for 48h
  }

  wake on "service.slo.burn_rate_exceeded.v1"
  wake every 10m

  run coding """Find whether this revision caused the regression. If it did, prepare the smallest fix or a revert."""

  may {
    allow workspace.edit, workspace.test, service.logs.read
    ask   github.open_pull_request then start babysit_pr
  }

  limits { elapsed: 14d  runs: 30  spend: 30usd  chain: 6 }
}
```

`for 48h` restarts when `healthy` becomes unsatisfied. A fix returns to journey 1, so the two agents can form a cycle. A child therefore spends from what its parent has left, and the first agent's `chain` limits how many assignments can follow from it.

### 3. Address issues in the agent

The agent here is one your team built with a framework such as Deep Agents, LangGraph or ADK. Kiteframe does not run it. We call it the **target agent**. Kiteframe reads its traces and eval results, and changes its repository through PRs.

```text
agent improve_agent(repository: string, target: string) {
  goal {
    evals:     "agent.evals_passed.v1"
    recovered: "agent.failure_class_absent.v1" for 200 traces
  }

  wake on "agent.trace.failed.v1"
  wake every 1d

  run coding """Group the target agent's recent failures by cause. Fix the most common one in its prompts, tools or code, and add an eval that reproduces it."""

  may {
    allow workspace.edit, workspace.test, agent.traces.read
    ask   github.open_pull_request then start babysit_pr
  }

  limits { elapsed: 30d  runs: 30  spend: 20usd  chain: 3 }
}
```

- **The framework stays outside Kiteframe.** Traces and eval results arrive through a connector as plain observations, so `.kite` files do not mention Deep Agents, LangGraph or ADK.
- **The fixer cannot lower the bar.** `evals` uses the eval set from the base branch. A PR that changes or removes an existing eval says so in its approval request.

## Governance

Any action not listed in `may` is denied. The controller checks every action outside the prompt. `workspace.*` entries are not actions: the sandbox enforces them by what the run can read, write and execute.

| Question | Answer |
|---|---|
| Which agents exist? | Published definitions and their live assignments |
| Who is it acting for? | The assignment's principal. A child gets the same principal and never more permission than its parent |
| What may it do? | `may`, compiled to Cedar and checked again when the action is performed |
| How do we stop it? | One stop ends the current run, refuses pending actions, cancels future wakes, and stops child assignments |
| What did it do? | One record per observation, run, approval and action, with the rule that applied |

**The controller cannot check what a harness does without asking.** The boundary is therefore what the harness can reach: an isolated worktree, restricted network, and no provider credentials. The harness asks for an action, and the controller checks `may` and performs it.

How it asks depends on the harness. MCP tools served by the controller are the natural fit, but the portable ACP core does not include MCP. Our Codex profile lists it as optional and our DeepSeek profile does not list it. The portable form is a typed proposal in the run's final result, so start with that and add MCP where a profile supports it.

## Where we are

Durability is the strong part: restart recovery, frozen definitions, the command journal and connector deduplication exist. The outer loop does not. **No journey can finish today.**

| Needed | Today | Evidence | Journey |
|---|---|---|---|
| Wake on a timer | No timer, schedule or self-chosen wake | none in `src/` or `migrations/` | 1, 2, 3 |
| Wake repeatedly on events | One wait per agent, then an approval nothing can answer | `src/agent/kite.rs:413`, `src/engine/harness.rs:1760` | 1, 2, 3 |
| Observations that satisfy a goal | Only harness results count | `src/goal.rs:45` | 1, 2, 3 |
| Approvals | `RequestApproval` fails as unavailable | `src/engine/harness.rs:556` | 1, 2, 3 |
| Actions | The built-in harness rejects tool calls. ACP sessions get no MCP servers. Permission requests are refused | `src/harness/builtin.rs:151`, `src/harness/acp/client.rs:569`, `src/main.rs:279` | 1, 2, 3 |
| Use real coding harnesses | Any ACP update that is not text fails the run | `src/harness/acp/adapter.rs:640-670` | 1, 2, 3 |
| Isolated worktree per run | The harness runs in the session's own `working_directory` | `src/engine/harness.rs:783` | 1, 2, 3 |
| Spend limit | No metering or limit on the agent path | none in `src/agent/` or `src/harness/` | 1, 2, 3 |
| Cedar on agents | Only on the workflow engine. Agents check ownership and ignore the action | `src/main.rs:228`, `src/agent/kernel.rs:50` | 1, 2, 3 |
| Assignment time limit | `elapsed_seconds` is compiled, never enforced | `src/dsl/compiler.rs:872` | 1, 2, 3 |
| Work on something other than a PR | A GitHub PR is the only target | `src/task.rs:87` | 2, 3 |
| Goal comes from the `.kite` file | The client supplies the goal with each task | `src/task.rs:121` | 1, 2, 3 |
| Assignment outlives the client session | Closing the session cancels it | `src/store/session_close.rs:28` | 2, 3 |
| Start follow-on work | Only a client can submit work | `src/protocol/application.rs:243` | 1, 2, 3 |
| Traces and eval results of a target agent | No connector supplies them | none in `src/` | 3 |
| Notes across assignments | None | trace of `src/agent/kite.rs` | 3 |

These come from reading the code, not from running the journeys.

## Order of work

Each step ends in something a user can watch happen. Governance is part of every step.

1. **Watch.** An assignment wakes on a timer, observes a real PR, and finishes when a person merges it with every goal condition satisfied. See the [step 1 design](persistent-agents-step-1-watch.md). No writes. This proves timers, observations as evidence, controller-decided completion, elapsed limits and stop.
2. **Repair.** It fixes a review comment in a worktree through ACP, asks, then pushes. This proves approvals, actions and Cedar on agents.
3. **Merge.** It asks, then merges the observed commit. Journey 1 is complete.
4. **Follow.** The merge starts `watch_service`, and an injected regression produces a fix PR. Journey 2 is complete.
5. **Improve.** A seeded failure in a small Deep Agents project produces a PR that fixes it. A second framework then works by changing only the connector. Journey 3 is complete.

Start with timers. An agent that looks again every 15 minutes is correct without webhooks, and a missed event costs time, not correctness. Events then make it faster.

## What to remove

- **`complete goal` and `block goal` in `.kite`.** The controller decides from observations. This also removes the proposed `complete ... else`.
- **Per-outcome scripting in agents** (`on repair`, `on refresh`, `fork`). The harness does this. One typed result stays: the run's summary plus any proposed actions.
- **Four approval mechanisms.** Keep one.
- **`events [...]` on agents.** It only validates `wait`; `wake on` replaces both.
- **The separate workflow engine, last.** Move Cedar and MCP tools to agents first, then decide whether workflows still have a user.

From the 2026-12-02 plan, task 1 is merged. Keep neutral input (task 8) and, for step 2, approval answers (task 3). Tasks 2 and 4 serve only the old agent form, so do not build on them. Keep task 10's connector host, and widen it to perform approved actions. Redo tasks 5 to 7, 9 and 11 against this page.

## Decisions

| # | Question | Answer | State |
|---|---|---|---|
| 1 | May the agent merge? | Yes, with a person's approval each time, and only the observed commit. See [ADR 0003](adr/0003-controller-performs-approved-actions.md) | Agreed |
| 2 | Where do traces and eval results come from? | LangSmith first. Later a store of our own, such as an agent lake or SmithDB, fed by OpenTelemetry. Both sit behind the same observation types, so `.kite` files do not change | Agreed |
| 3 | Who decides a goal is met? | The controller, from observations alone. See [ADR 0005](adr/0005-connectors-judge-conditions-controller-completes-goals.md) | Agreed |
| 4 | Do agents stop scripting steps (`task`, `on`, `fork`)? | Yes. See [ADR 0004](adr/0004-kite-declares-the-outer-loop.md) | Agreed |
| 5 | Who owns notes? | The controller: versioned, readable, and removable by a person | Proposed |
| 6 | Is the built-in Responses harness a product feature? | No. Keep it for tests, and use ACP for agents | Proposed |
| 7 | Do workflows remain a public feature? | Not for new work. Decide on deletion after step 3 | Proposed |
| 8 | May an agent act without a person? | Yes, for exactly four low-reach action types listed under `allow`: a review that does not approve, a comment, a draft pull request, and a workflow the definition names. Everything else still asks, including merge, approval and deploy. See [ADR 0006](adr/0006-low-reach-actions-need-no-approval.md) | Agreed |
