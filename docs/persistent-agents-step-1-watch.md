# Persistent agents, step 1: Watch

> **Status: ADR 0005 is accepted; the rest is for review. This page was written before any code.** Line references are from `main` at `7fa0af3`. **(inferred)** marks a conclusion from reading that no test has proved. This page covers step 1 of [the direction](persistent-agents.md) only.

## Outcome

A user publishes a read-only agent and starts it on a real GitHub pull request. The assignment wakes on a timer and observes the PR. It shows its state and sleeps again. It survives a Kiteframe restart. It finishes by itself when a person merges the PR and every goal condition is satisfied. A person can stop it, and it stops for good. It also ends when its elapsed limit passes. Step 1 has no harness run, no model call, no approval, no action and no provider write.

## Example `.kite`

```text
agent watch_pr(repository: string, pull_request: integer) {
  goal {
    reviews: "github.unresolved_reviews.v1"
    checks:  "github.required_checks.v1"
    merged:  "github.pull_request_state.v1"
  }
  wake every 15m
  limits { elapsed: 7d }
}
```

The new form has no `->` after the inputs. The parser uses that to tell it from the old form, which always has `-> type` (`src/dsl/parser.rs:315`).

| Rule | Behaviour at publish |
|---|---|
| `goal` has 1 to 32 conditions. Each name follows the criterion-id rule. Each type is a versioned semantic name | Error if not |
| Exactly one `wake every <d>`, with `d` from 1m to 24h. Units are `s`, `m`, `h`, `d` | Error if missing or out of range |
| `limits { elapsed: <d> }` is required, from 1m to the deployment ceiling | Error if missing |
| `run`, `may`, `wake on`, `for <d>`, `when met`, and the limits `runs`, `spend`, `chain` | Error `not_yet_supported`, naming the step that adds it |
| `entry`, `task`, `events`, `context`, `wait` in a new-form agent | Error `old_form_declaration` |

Failing at publish is better than storing and refusing later. The author learns at once. No stored row carries a declaration that nothing enforces. So later steps never need to handle half-supported rows. The lexer reads `15m` as the number `15` then the identifier `m` (`src/dsl/lexer.rs:243`). The parser accepts a unit only when its span touches the number **(inferred)**.

**Subject rule.** A goal line names no subject. The subject of every observation is the assignment's whole input, here `{repository, pull_request}`. At start, each condition must resolve to exactly one current context definition that the principal owns and whose subject schema accepts the input. This reuses the routing in `current_context_definition` (`src/store/connector.rs:654`). See product decision 6.

**Goal contract.** `GoalContract::validate` needs an objective and one statement per criterion (`src/goal.rs:138`). Start derives them. The objective is "Every goal condition of `<agent>` is satisfied." Each statement is "`<condition>` is satisfied, according to `<evidence type>`." The client supplies no goal.

## Data shapes

```rust
// src/dsl/ir.rs. Stored in workflow_definitions with definition_kind 'agent', dsl_version 3.
pub struct CompiledAgent {
    pub dsl_version: u8,                              // 3
    pub name: String,
    pub source: String,
    pub definition_hash: String,                      // over source, as agents hash today
    pub inputs: BTreeMap<String, CompiledType>,
    pub goal: BTreeMap<String, GoalCondition>,        // condition name -> condition
    pub wake_every_seconds: u64,
    pub elapsed_seconds: u64,
}
pub struct GoalCondition { pub evidence_type: String } // `for` adds hold_seconds later

// src/controller.rs (new; the controller owns the outer loop)
pub enum Verdict { Satisfied, Unsatisfied }
pub struct StartAssignment { pub session_id: SessionId, pub agent: AgentSelector,
    pub input: Value, pub idempotency_key: IdempotencyKey }
pub struct RecordObservation { pub task_id: UserTaskId, pub generation: u64,
    pub condition: String, pub connector_id: ConnectorId, pub configuration_version: u64,
    pub context_role_id: String, pub verdict: Verdict, pub facts: Value,
    pub source_digest: String, pub idempotency_key: IdempotencyKey }
pub struct AssignmentView { pub execution: AgentExecutionView, pub phase: Phase,
    pub generation: u64, pub next_wake_at: OffsetDateTime, pub deadline_at: OffsetDateTime,
    pub conditions: Vec<ConditionView> }   // per condition: this generation's and the last observation
pub enum Phase { Sleeping, Observing, Met, Stopped, Expired }

impl Controller {
    pub async fn start(&self, p: &PrincipalId, r: StartAssignment) -> Result<AssignmentView, StoreError>;
    pub async fn tick(&self, limit: u32) -> Result<TickReport, StoreError>;   // wakes and expiry
    pub async fn record(&self, p: &PrincipalId, r: RecordObservation) -> Result<AssignmentView, StoreError>;
    pub async fn get(&self, p: &PrincipalId, s: SessionId, t: UserTaskId) -> Result<AssignmentView, StoreError>;
}

// _kiteframe/observation/list: the principal's open requests, ordered by (task_id, condition)
pub struct ObservationRequest { pub session_id: SessionId, pub task_id: UserTaskId,
    pub generation: u64, pub condition: String, pub evidence_type: String, pub subject: Value,
    pub connector_id: ConnectorId, pub configuration_version: u64, pub context_role_id: String }
```

Migration (the next free number; plan task 4 also claims `0028`):

```sql
CREATE TABLE assignment_wakes (            -- one row per new-form assignment; mutable
  task_id UUID PRIMARY KEY REFERENCES user_tasks(id),
  every_seconds BIGINT NOT NULL CHECK (every_seconds BETWEEN 60 AND 86400),
  deadline_at TIMESTAMPTZ NOT NULL,
  next_wake_at TIMESTAMPTZ NOT NULL,
  generation BIGINT NOT NULL DEFAULT 0 CHECK (generation >= 0));
CREATE TABLE observations (                -- immutable, like context_artifacts
  id UUID PRIMARY KEY, task_id UUID NOT NULL REFERENCES user_tasks(id),
  generation BIGINT NOT NULL CHECK (generation > 0), condition TEXT NOT NULL,
  evidence_type TEXT NOT NULL, connector_id TEXT NOT NULL, configuration_version BIGINT NOT NULL,
  context_role_id TEXT NOT NULL, verdict TEXT NOT NULL CHECK (verdict IN ('satisfied','unsatisfied')),
  facts JSONB NOT NULL, source_digest TEXT NOT NULL, observed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  idempotency_key TEXT NOT NULL, request_digest TEXT NOT NULL,
  UNIQUE (task_id, generation, condition), UNIQUE (task_id, idempotency_key),
  FOREIGN KEY (connector_id, configuration_version, context_role_id, evidence_type)
    REFERENCES context_definitions(connector_id, configuration_version, role_id, evidence_type));
CREATE FUNCTION reject_observation_mutation() RETURNS trigger AS $$
BEGIN
  RAISE EXCEPTION 'observations are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER observations_reject_update_delete
  BEFORE UPDATE OR DELETE ON observations
  FOR EACH ROW EXECUTE FUNCTION reject_observation_mutation();
-- agent_task_events.kind gains: controller.woke, observation.recorded, controller.slept, assignment.expired
```

`facts` is checked against the context definition's artifact schema and its byte limit. Sensitive keys are refused, as for artifact metadata (`src/ingress.rs:1084`). `user_tasks.target` holds `{type: "agent_input", input}`, which is plan task 8's neutral target.

## Which path new-form agents use

**Decision: keep the assignment on `user_tasks`, and give wakes and observations their own small path.** The assignment reuses `user_tasks`, `goal_contracts`, `goal_states`, `agent_task_events` and cancel. Session close skips it (product decision 3). It does not use `agent_runtime_snapshots`, `agent_transitions`, `agent_commands`, `context_artifacts` or the context-result dispatcher. These reuses hold without a snapshot row. Startup recovery only visits tasks that have commands (`src/store/agent.rs:1898`). Cancel skips an absent snapshot (`src/store/agent.rs:1704`). `get_agent_execution` returns `runtime: None` (`src/store/agent.rs:3767`). Nothing in `src/` reads `goal_criterion_assertions` or `agent_policy_decisions`, so Met can skip them.

Reasons the command path does not fit:

- **It cannot judge conditions together.** Each context reservation pins `expected_task_revision` (`src/store/connector.rs:74`). The result claim checks it (`src/store/agent.rs:604`). The first result bumps the revision and strands the other requests. So reads are serial, one per transition (plan finding, re-verified).
- **A timer wake has no place in it.** Every transition needs a source command and a snapshot with exactly one wait kind (`src/store/agent.rs:2950-2965`). The store decodes every snapshot as `kite.v1` frames (`runtime_waits`, `src/store/agent.rs:2829`). The database checks `runtime_id = 'kite.v1'` (`migrations/0013_agent_lifecycle.sql:58`).
- **An outage stalls it.** A context request accepts three "unavailable" receipts, then refuses more (`src/store/connector.rs:442`). Nothing else reads those receipts, so the command stays pending **(inferred)**.
- **It costs about four transactions per observation (inferred).** These are the receipt, the claim, the transition and the dispatch close. Each transition also locks every command the task ever had (`lock_agent_commands`, `src/store/agent.rs:2099`). A 7-day watch makes about 2,000 observations.

The rejected option would need a second runtime id at the five call sites that decode `kite.v1` in `src/store/agent.rs`, a new command kind, mixed wait kinds, and fencing that allows parallel reads. This option leaves step 2 one hard question. It must attach a run to a `user_tasks` row that has no `kite.v1` snapshot. The harness journal keys on `agent_commands` (`migrations/0014_harness_plugins.sql:15`). Step 2 must decide that join **(risk, inferred)**.

**Coexistence.** Old-form agents keep their path unchanged until they are deleted. `assignment/start` refuses a version-2 definition. `agent/start` already refuses anything but version 2 (`src/agent/kite.rs:191`). `task/submit` must also refuse version 3. Today it would accept it and leave an `accepted` task that cannot start (`src/store/postgres.rs:411`, inferred from `resolve_agent_in_tx`). Pause and resume refuse new-form assignments in step 1, because resume derives its state from a snapshot **(inferred)**.

## Assignment state machine

`Sleeping` is stored as `running` / `waiting_for_event`. `Observing` is stored as `running` / `waiting_for_context`. Reusing these two statuses avoids a CHECK change.

```mermaid
stateDiagram-v2
  [*] --> Sleeping: assignment/start (next_wake_at = now)
  Sleeping --> Observing: due wake, generation + 1
  Observing --> Observing: due wake while open, generation + 1, old one abandoned
  Observing --> Met: last observation of the generation, all satisfied, before deadline
  Observing --> Sleeping: last observation, any unsatisfied or spread too wide
  Sleeping --> Expired: deadline reached (tick)
  Observing --> Expired: deadline reached (tick)
  Sleeping --> Stopped: assignment/stop or task/cancel
  Observing --> Stopped: assignment/stop or task/cancel
  Met --> [*]
  Expired --> [*]
  Stopped --> [*]
```

| Phase | `user_tasks.state` | Goal phase | Record |
|---|---|---|---|
| Met | `succeeded` | `complete` | `goal.completed` with the observation ids |
| Expired | `failed` | `active` | failure code `elapsed_limit_reached` |
| Stopped | `cancelled` | `active` | `task.cancelled` |

## Sequence

```mermaid
sequenceDiagram
  participant U as Person
  participant K as Kiteframe controller
  participant D as PostgreSQL
  participant C as Connector host
  participant G as GitHub
  U->>K: definition/publish, assignment/start
  K->>D: user_tasks, goal_contracts, goal_states, assignment_wakes
  K->>D: each scheduler tick claims due wakes and deadlines (DB clock)
  C->>K: observation/list
  K-->>C: 3 requests (generation n, subject = input)
  C->>G: read PR, reviews, checks (read-only token)
  C->>K: observation/record x3 (verdict, facts, sourceDigest)
  K->>D: insert, then judge generation n in the same transaction
  alt all satisfied
    K->>D: Met
  else any unsatisfied
    K->>D: Sleeping until next_wake_at
  end
  U->>K: assignment/get, task/events, assignment/stop
```

## Waking, judging and stopping

**Claiming a due wake.** The tick runs in the existing scheduler loop (`src/main.rs:650`). It selects running assignments where `least(next_wake_at, deadline_at) <= now()`. It locks them `FOR UPDATE OF user_tasks SKIP LOCKED` in the existing order: task, goal state, then wake row. If the deadline has passed, it expires the assignment. Otherwise it sets `generation = generation + 1` and `next_wake_at = least(now() + every, deadline_at)`. The update checks the old generation.

| Hazard | Behaviour |
|---|---|
| Restart | All state is in PostgreSQL. The tick holds nothing in memory. The connector lists the open generation again |
| Clock skew | Only the database clock sets or compares times. Host clocks are never used |
| Two processes | The process advisory lock allows one scheduler (`src/main.rs:421`). Its loss detection lags, so the row lock and the generation check still fence the claim |
| Missed ticks | A wake 3 hours late starts one generation, not twelve |
| Overlapping refresh | A due wake supersedes an open generation. Late records for the old one fail with `stale_generation` and are not stored |

**Judging.** `observation/record` runs in one transaction. It locks the task. It checks that the task is running and observing, that the generation is current, and that `now() < deadline_at`. It checks that the caller owns the connector, that the role is the current route for the condition, and that `facts` fit the schema. Then it inserts the row. If every condition now has a row for this generation, the controller judges them. Met needs every verdict satisfied and the rows recorded within `max_observation_spread` of each other (a deployment setting, default 60 s). Anything else means Sleeping, and the next wake observes every condition again. The connector judges one condition. Only the controller completes the goal.

**Governance.** Start calls the existing `AgentLifecycleAuthorizer` with `Start` (`src/agent/kernel.rs:29`). Its reason code and policy revision go into the `agent.started` event. `agent_policy_decisions` needs a transition id, so the assignment does not use it. The `goal.completed` event names the rule `all_conditions_satisfied`, the definition hash and every observation id.

**Freshness.** Every verdict judged together belongs to one generation, and a due wake supersedes an open generation. That alone would allow verdicts up to `every` apart, for example checks read before a host crash and merged state read after it. The spread limit closes that gap, so verdicts judged together are at most 60 s apart. `observation/list` returns a generation's conditions together, so a healthy host answers them in one pass.

**`for <duration>`** is left out. It needs a decision about sampling gaps, and step 1 does not need it. The shape leaves room for it. `GoalCondition` gains `hold_seconds`. The judge then reads earlier rows of that condition by `observed_at`. No new table is needed.

**Elapsed.** `deadline_at = start + elapsed`. The tick enforces it even when the connector is down, because `next_wake_at` never passes the deadline. A record that arrives at or after the deadline does not count. Both checks use the database clock under the task lock, so a completion and an expiry cannot both win.

**Stop.** Add `_kiteframe/assignment/stop`. It takes no revision, locks the task, and reuses the cancel transition, which tolerates a missing snapshot and marks the task `cancelled`. Stopping an ended assignment returns its current view. The tick only selects running tasks, and records fail on non-running tasks, so the stop is final. `task/cancel` still works, but it compares revisions and each wake bumps the revision, so it can lose a race with a tick. A stop must never lose that race.

**Read surface.** `_kiteframe/assignment/get` takes the assignment id alone and returns `AssignmentView`: phase, generation, next wake, deadline, and for each condition its verdict, facts and `observed_at`. `_kiteframe/assignment/list` returns the principal's assignments newest first, takes an optional `phase` filter and a `before` id to page, and requires a `limit` from 1 to 100. Get, list and stop authorize by principal alone, so they work from any session of the principal or none, after the starting session closed or its retention passed. A stranger's get and an unknown id get the same `user_task_not_found`, and a stranger's list is empty. History is the existing cursor read `_kiteframe/task/events`, which gains the four new kinds. It is still session scoped.

## Failure cases

| Case | Intended behaviour |
|---|---|
| Connector host down | The generation stays open. Each due wake abandons it (`controller.woke` with `abandoned: n`). The view shows the age of each condition's last observation. The deadline still ends the assignment |
| Provider read fails or a page is missing | The host reports `unsatisfied` with a reason in `facts`. It never guesses `satisfied` |
| No route, or two routes, at start | Start fails and names the condition. Nothing is stored |
| Route removed during the assignment | The condition is not listed, so the generation never closes. The deadline ends it, and the view shows `no_source` |
| Retried or foreign record | Same key and digest return the stored view. A different digest, or a second row for a condition and generation, is `IdempotencyConflict`. Another principal gets `PrincipalMismatch` and an empty list |
| PR closed without merging | See product decision 1 |
| Session that started the assignment closed or expired | The assignment keeps running and waking. See product decision 3 |

## Reused and deleted

| Reused | For |
|---|---|
| `workflow_definitions` publish, versions and hash | Storing the new form |
| `user_tasks`, `goal_contracts`, `goal_states` | Assignment identity, principal, idempotency, lifecycle and goal phase. The contract is derived from `goal`, so no client supplies one |
| `agent_task_events`, `task/events`, `task/cancel` | History and stop |
| Connector registration, `context_definitions`, the ownership join | Routing, subject and facts schemas, byte limits |
| The principal-scoped read pattern of `pending/list` (plan task 2) | `observation/list`. Step 1 does not need `pending/list` itself, whose two kinds serve old-form agents only |
| Scheduler loop and process lock | Running the tick |

**Step 1 deletes no working code.** Old-form agents still need all of it. It does stop investment in the old path. Plan task 4 widens `goal_evidence` for context artifacts, which new-form agents never use. Do not build it. Its typed verdict lives on `observations` instead. Tasks 5 to 7 are not needed for step 1. When the old form is removed, these go with it: `KiteAgentRuntime`, agent-level `context` and `wait`, `context_command_reservations`, `context_result_dispatches`, `durable_event_waits` for agents, and the client-supplied goal on `task/submit`.

## Work items

Each item merges alone and keeps the suite green. Database tests fail rather than skip.

| # | Item | Files | Acceptance | Needs |
|---|---|---|---|---|
| 1 | **ADR 0005: connectors give verdicts, and the controller completes goals.** Amends ADR 0001, which defers "connector authority to complete a goal" | `docs/adr/0005-*.md` | Accepted. ADR 0001 links to it | none |
| 2 | **Compile the new form.** Parse it, compile it to `CompiledAgent`, and publish it. Refuse version 3 on `task/submit` | `src/dsl/*`, `src/store/postgres.rs`, `examples/watch_pr.kite`, `tests/fixtures/dsl/watch_pr.{kite,compiled.json}`, `tests/agent_{parser,compiler}.rs` | The example compiles byte-for-byte to the fixture. Each row of the publish table fails with its stated code. Old fixtures keep their hashes. Submitting a version-3 agent creates no row | none |
| 3 | **Start and read.** Add the migration, `TaskTarget::AgentInput`, `Controller::start` and `get`, and `assignment/start` and `assignment/get` | `migrations/00NN_*.sql`, `src/{task,controller}.rs`, `src/store/assignment.rs`, `src/protocol/*`, `docs/reference/agent-runtime-and-goal-lifecycle.md` (migration count), `tests/assignment_start.rs` | Start returns Sleeping with `next_wake_at <= now` and the deadline at start plus elapsed. No route or two routes fail and name the condition. A replay returns the same assignment. A changed replay conflicts. A stranger cannot read it. A version-2 agent is refused. An unauthorized start stores nothing. Updating or deleting an observation row fails | 2 |
| 4 | **Tick and stop.** Claim wakes and expire assignments in the scheduler. Add `assignment/stop` | `src/controller.rs`, `src/store/assignment.rs`, `src/protocol/*`, `src/main.rs`, `tests/controller_wakes.rs` | Two concurrent ticks start exactly one generation. A wake 100 intervals late starts one generation. An open generation is superseded and abandoned. An assignment past its deadline expires while its observations are still missing. A stop that races a tick always wins. A stopped assignment never wakes | 3 |
| 5 | **Observe and judge.** Add `observation/list`, `observation/record` and the judge | `src/controller.rs`, `src/store/assignment.rs`, `src/protocol/*` (including `logged_method`), `tests/controller_observations.rs` | After a wake, the list shows one entry per condition with the input as subject. Three satisfied records give Met with three observation ids. One unsatisfied record, or a spread over the limit, gives Sleeping. Stale generation, non-running task, records at the deadline, bad facts, sensitive keys and foreign principals are refused and change no rows | 1, 4 |
| 6 | **Connector host.** A separate read-only Python package with a GitHub reader and a fixture reader. The Python client gains the assignment and observation calls | `connectors/` (new; `python/connectors` is forbidden by `tests/repository_shape.rs:38`), `clients/python/src/kiteframe/client.py`, a CI step and its guard | Recorded GitHub JSON flips each verdict on the right field. Incomplete paging gives `unsatisfied`. No token or raw payload appears in any request. Killing the host mid-generation loses nothing. A contract test drives the real binary | 5 |
| 7 | **End-to-end test and runbook** | `tests/watch_e2e.rs`, `docs/guides/watch-a-pull-request.md` | See below | 1-6 |

**Item 7 test.** Fresh PostgreSQL 16. Drive `Application::dispatch` as two principals: owner and stranger. The connector host signs in as the owner (product decision 4). Assertions use no SQL. The test publishes and starts `watch_pr` and ticks once. The connector records one `unsatisfied`, and the assignment sleeps. The test builds a new `Application` on the same database, moves the clock through a test-only helper that sets `next_wake_at`, and ticks again. Three satisfied records then give Met. A second assignment is stopped, and later ticks and records leave it unchanged. A third expires. A `watch_rollout(service, revision)` agent with `service.*.v1` types completes through a fixture connector with no `src/` change.

**Item 7 runbook.** Use one live read-only run on a disposable repository. Run Kiteframe in remote mode, because the person and the host connect separately, both as the assignment's owner. The host's token can read pull requests and checks only. Start `watch_pr`. Read `assignment/get` across two wakes. Restart Kiteframe and confirm the next wake. Merge the PR by hand and see Met within one interval. Repeat once and stop with `assignment/stop`. Abort on any provider write.

## Product decisions

| # | Decision | Recommendation |
|---|---|---|
| 1 | A closed or force-merged PR cannot meet the goal. End early, or watch until the deadline? | Watch until the deadline in step 1. The view shows why. Add an explicit failure condition when step 3 adds merging |
| 2 | Expiry is stored as `failed` with code `elapsed_limit_reached`. Add an `exhausted` lifecycle? | Keep `failed` now. Add `exhausted` with the `runs` and `spend` limits in step 2 |
| 3 | Does closing the client session stop the assignment? The direction says an assignment replaces the session | No. The assignment belongs to its principal and outlives the session that started it. Session close skips it and still cancels the session's old-form tasks, runs, questions and permission requests. `assignment/start` still needs an active session of the principal and records it as the origin, because the start policy revision is a session's; starts without a session arrive with triggers in step 2 |
| 4 | The host must sign in as the assignment's owner (ownership join, `src/store/connector.rs:672`). It can then also start and stop assignments | Accept for step 1 only. Give connectors their own principal before step 2. Otherwise the host that performs an action could also approve it |
| 5 | `elapsed` is required, and `wake every` must be 1m to 24h | Require both. A persistent agent must end |
| 6 | The subject is the whole input, so each connector's closed subject schema must match the agent's input names | Accept for step 1. Add per-condition subjects (`reviews: "..." { repository, pull_request }`) when journey 2 needs a subset |
