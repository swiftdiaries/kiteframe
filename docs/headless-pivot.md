# Headless Kiteframe: proposed pivot

> **Status: direction and three decisions agreed 2026-12-28. The rest is proposed.** This page extends [the persistent-agents direction](persistent-agents.md); it does not replace it. Nothing here has been run. It comes from reading [bb](https://github.com/get-bb/bb) at its `main` of 2026-12-28, the [Agent Substrate](https://ate.dev/) docs, and Kiteframe at `2601a89`. The `.kite` text below is a target and does not compile today. Accepted ADRs win over this page.

Kiteframe should become a headless controller that coding agents operate through a CLI and a skill, with every run executed in an Agent Substrate actor. The persistent-agents direction already covers most of this. The pivot adds three things (triggers, an operator surface, a sandbox port) and removes the IDE path.

The reason to pivot is that Kiteframe is still shaped like a tool a client holds open. The session that started the work owns it, and closing the session cancels it (`src/store/session_close.rs`). The harness runs inside the Kiteframe process or as its child on the same machine (`HarnessTransport` is `Builtin` or `AcpStdio`). The journeys below start from an event with nobody attached and run for days. bb shows how to let an agent operate such a system, and Agent Substrate can enforce two things Kiteframe already asks for: that the harness never holds provider credentials ([ADR 0003](adr/0003-controller-performs-approved-actions.md)), and the isolated worktree and restricted network that the persistent-agents page proposes.

## Take bb's operator surface, not its IDE

bb's useful idea is one sentence in its vision: users and agents are both first-class operators, and the CLI, HTTP API and SDK expose the same core. Each capability ships a skill and a `--json` command, so an agent can run `bb automation create` to schedule agent work, or `bb machine create --provider modal-sandbox` to get a sandbox. Environments are providers behind one contract (git worktree, Modal sandbox with idle suspension and snapshots), and Codex, Claude Code and Pi are reached through ACP bridges. bb also guards against recursion: a thread that an automation started cannot create automations.

Four of those carry over. Kiteframe gets a `kite` CLI and one skill over the same API as today's `_kiteframe/*` methods. Agent definitions and their triggers live in the repository under `.kite/`, the way bb reads `.bb/workflows/<name>.js`. Sandboxes sit behind one provider contract. A run can never publish a definition or declare a trigger; it can only start what its own file names with `then start`.

bb's automations are the part not to copy. An automation is a prompt on a cron schedule with a permission mode. It has no goal, so nothing decides when the work is finished, and no per-action policy. Kiteframe's controller-decided completion and `may` block are what make an unattended agent safe to leave running, and they stay.

## Three additions make it headless

A **trigger** is a new word here. A trigger starts a new assignment when an event arrives. A wake makes an existing assignment look again. The words table on the persistent-agents page lists "trigger" as an old name for a wake; this page gives it the narrower meaning.

| Addition | Today | Change |
|---|---|---|
| Trigger | Only a client can submit work (`src/protocol/application.rs`) | A standing rule owned by a service principal: an event starts an assignment. It is declared in a `.kite/` file beside its agent, with a filter, a concurrency limit and a daily budget |
| Operator surface | Private ACP methods inside a session; the assignment dies with the session | Assignments belong to a principal. `kite assignment start/list/get/stop` and `kite trigger list/pause`, all with `--json`, plus a skill that teaches them. Publishing is not an operator command: the merge to the default branch publishes `.kite/` (decision 2) |
| Sandbox port | The harness runs inside the Kiteframe process or as its child, in the session's working directory | A `Sandbox` port with create, run, suspend and delete. The child process stays as the local implementation. Substrate is the first remote one |

On Substrate, each assignment gets one actor built from an image that holds the harness, git and the toolchain. The controller reaches it with ACP over HTTP through Substrate's router, which resumes the actor on the request, and the controller calls `SuspendActor` when the run ends. The actor's worktree survives in its snapshot, so the next push to the same pull request does not clone or build again. The controller and PostgreSQL run as an ordinary Deployment, not as an actor, so there is still exactly one durable authority.

## Substrate enforces the boundary Kiteframe already draws

The actor never holds a credential. The controller reads and writes GitHub, and the egress gateway adds the model key. One adversarial review of a new pull request:

```mermaid
sequenceDiagram
  participant G as GitHub
  participant K as Kiteframe controller
  participant A as Substrate actor
  participant E as Egress gateway
  G->>K: pull request opened (a trigger starts the assignment)
  K->>G: read facts and judge the goal (connector, read-only token)
  K->>A: resume through the router, send the ACP prompt
  A->>E: model call with a placeholder key
  Note over E: replaces the placeholder with the real key
  A->>K: typed proposal: submit a review on the observed commit
  K->>G: check may, then post the review (connector, write token)
  K->>A: SuspendActor, the worktree stays in the snapshot
```

ADR 0003 says the harness never holds provider credentials. The persistent-agents page adds an isolated worktree and a restricted network, because the controller cannot check what a harness does without asking, so the boundary is what the harness can reach. Substrate makes that boundary real instead of a convention.

| Kiteframe rule | Substrate mechanism |
|---|---|
| The harness never holds provider credentials | Egress credential injection: the actor sends a placeholder header and the gateway replaces it from a secret store |
| Restricted network | An `EgressPolicy` per actor lists the hosts it may call |
| Isolated worktree | Each actor runs in its own gVisor or microVM sandbox |
| Every assignment acts for one principal | One atespace per principal, and a workload identity per actor |
| Most wakes cost nothing | A suspended actor holds no worker; observing happens in the controller |

The Substrate pages read for this proposal describe no timers or schedules. That fits: the `assignment_wakes` table holds them, claiming a due wake is step 1 below, and a wake that finds the goal met never touches a sandbox.

## The three journeys are three agents that hand off

These are developer journeys for the headless deployment. They sit beside the three journeys on the persistent-agents page and reuse its agent language. Journey 1 in the target language, where the `trigger` line is new syntax. It sits outside the agent, so the agent still declares only its goal, wakes, permissions and limits ([ADR 0004](adr/0004-kite-declares-the-outer-loop.md)):

```text
agent adversarial_review(repository: string, pull_request: integer) {
  goal {
    reviewed: "github.agent_review_current.v1"
    closed:   "github.pull_request_closed.v1"
  }
  wake on "github.pull_request.changed.v1"
  wake every 1h

  run reasoning """Try to break this change. Report only defects you can show
  with a failing test, a trace or a cited line."""

  may {
    allow workspace.edit, workspace.test
    allow github.review.submit
  }
  limits { elapsed: 14d  runs: 20  spend: 10usd }
}

trigger "github.pull_request.opened.v1" start adversarial_review(repository, pull_request)
```

| Journey | Started by | Goal | A run happens when | Actions |
|---|---|---|---|---|
| Adversarial review | Pull request opened | A review by this agent exists for the head commit, until the pull request closes | The head commit moves | Submit a review that does not approve, unattended |
| Ship and verify | Pull request opened | Merged, that revision deployed, post-deploy tests passed on it, healthy for a set period | A condition turns unsatisfied, such as a failed post-deploy test. A healthy rollout needs no run at all | Dispatch the test workflow, comment, open a draft revert. Merging asks a person |
| Sentry fixer | A new Sentry issue that passes the trigger's filter | A fix pull request is open, then the issue is resolved | The issue is new, or it regresses after the fix | Comment on the issue, open a draft pull request. Nothing merges unattended |

The Sentry fixer's pull request fires the first two triggers, so its fix is reviewed adversarially and then watched into production with no further setup. Each trigger's daily budget is what bounds that loop. The `chain` limit from the persistent-agents page counts only assignments that a parent starts, so it must also count an assignment that a trigger starts because of an agent's own action. That rule is not designed yet. "Auto resolve" here means the agent works out the fix by itself, and Sentry marks the issue resolved when the fix ships. The agent does not close issues itself.

Pull request text and Sentry payloads are written by outsiders, so a run will read hostile instructions. The defence is structural. The run holds no credential, reaches only the hosts in its policy, and can change the outside world only by proposing a typed action that the controller checks against `may`.

## Build it in five steps, each one watchable

1. **Headless watch.** An assignment wakes on a timer, a connector host records observations, and a read-only `watch_pr` finishes by itself when a person merges. The assignment outlives the session that started it, and its principal can read and stop it from any connection. This is [step 1 of the persistent-agents direction](persistent-agents-step-1-watch.md) without the session. At `2601a89` the controller can only start and read an assignment (`src/controller.rs`), and the GitHub reader does not talk to Kiteframe yet. Starting an assignment still needs a session until triggers arrive in step 2. Outliving the session reverses product decision 3 of that page, and the step 1 work updates it.
2. **Operator surface and triggers.** The `kite` CLI, the skill, `.kite/` published on merge, and the pull-request-opened trigger. A coding agent sets up the watcher by opening a pull request that adds a `.kite/` file. `tests/repository_shape.rs` forbids `crates/kiteframe-cli`, so where the CLI lives is decided in this step.
3. **Sandboxed runs.** The `Sandbox` port, its Substrate implementation, ACP over HTTP, an egress policy and the first unattended action. Journey 1 is complete.
4. **Deployment and post-deploy observations, and workflow dispatch.** Journey 2 is complete.
5. **Sentry events and the draft pull request action.** Journey 3 is complete and the three chain.

Step 1 is that page's step 1 without the session. Steps 2 to 5 come before that page's repair, merge, follow and improve steps, which need the sandbox port and the actions that step 3 adds here.

The pivot also removes work. The IDE worker offers, leases and fencing of Slice 5 and the editor half of Slice 7 exist to deliver work to a developer's machine, and a sandbox replaces them. The session-bound lifecycle goes with them. Approvals and uncertain-outcome recovery, also in Slice 5, stay: ADR 0003 and ADR 0006 need both.

Substrate is the main risk. Its docs ask for a Kubernetes 1.37 cluster with gVisor or KVM nodes and object storage, which is a lot to operate for a first deployment. Two things are unproven and should be spiked at the start of step 3: that a streaming ACP session passes through the router, and that the harness's HTTP client trusts the gateway's certificate authority, which HTTPS injection requires. If either fails, the port lets a simpler sandbox such as Modal go first while steps 1 and 2 are unaffected.

## Decisions

| # | Question | Answer | State |
|---|---|---|---|
| 1 | May an agent act without a person? | Yes, for exactly four low-reach action types listed under `allow`: a review that does not approve, a comment, a draft pull request, and a workflow the definition names. Everything else asks, including merge, approval and anything that deploys. The connector declares each action's reach, publishing a file that allows an ask-only action fails, and the controller checks reach again when it acts. See [ADR 0006](adr/0006-low-reach-actions-need-no-approval.md) | Agreed |
| 2 | Where do definitions live? | In the repository under `.kite/`, published on merge. A person then approves an agent-written `may` block as a diff, which is the one place a configuring agent could otherwise grant itself too much. Until Kiteframe enforces this, a definition with an action under `allow` cannot be published (ADR 0006). No ADR of its own records this yet | Agreed |
| 3 | Does the IDE path stay in V1? | No. IDE delivery (the worker offers, leases and fencing of Slice 5) and the editor half of Slice 7 leave V1. Approvals and uncertain-outcome recovery stay. No ADR records this yet, and the README and `docs/guides/building-on-kiteframe.md` still list both slices in full | Agreed |
