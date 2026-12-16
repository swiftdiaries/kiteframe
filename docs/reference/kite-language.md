# Kite language reference

This reference freezes the concrete Slice 2 source spelling for authoring
tools and the parser. It is a grammar and compile-time contract. Runtime
execution remains behind the validated `AgentRuntime` boundary.

## Definitions

```text
source              = { record-definition }, definition ;
definition          = workflow-definition | agent-definition |
                      persistent-agent-definition ;
agent-definition    = "agent", identifier, fields, "->", type, "{",
                      entry, [ events ], [ limits ], task-definition,
                      { task-definition }, "}" ;
entry               = "entry", invocation ;
events              = "events", "[", string, { [ "," ], string }, "]" ;
task-definition     = "task", identifier, fields, "->", type, "{",
                      model-role, prompt, tools, outcome,
                      { outcome }, "}" ;
model-role          = "model", ( "reasoning" | "coding" ) ;
call-statement      = identifier, "=", "call", invocation,
                      [ context-mode ] ;
return-statement    = "return", invocation, [ context-mode ] ;
fork-statement      = "fork", "{", call-statement,
                      { call-statement }, "}", "join" ;
context-mode        = "context", ( "isolated" | "kept" ) ;
workflow-definition = (* existing grammar; deprecated *) ;
persistent-agent-definition = (* see "Persistent agents" *) ;
```

The existing productions used above retain their current meanings. The
`workflow-definition (deprecated)` production remains accepted for
compatibility:

```text
record-definition = "type", identifier, "{", { field }, "}" ;
fields            = "(", [ field, { [ "," ], field } ], ")" ;
field             = identifier, ":", type ;
invocation        = identifier, "(", [ argument, { [ "," ], argument } ], ")" ;
argument          = identifier, "=", value ;
prompt            = "prompt", triple-string ;
tools             = "tools", "[", { [ "," ], identifier }, "]" ;
agent-outcome     = "on", identifier, fields, "{", agent-statement,
                    { agent-statement }, "}" ;
agent-statement   = call-statement | return-statement | fork-statement |
                    "done", value | "fail", value, value |
                    identifier, "=", "ask", type, value |
                    complete-goal | block-goal ;
complete-goal     = "complete", "goal", "{", criterion-evidence,
                    { criterion-evidence }, "}" ;
criterion-evidence = criterion-id, ":", string-value ;
block-goal        = "block", "goal", "when", u16, "{",
                    block-field, { block-field }, "}" ;
block-field       = "code", ":", string-value |
                    "explanation", ":", string-value |
                    "evidence", ":", "[", string-value,
                    { ",", string-value }, "]" |
                    "unlock", ":", "[", string-value,
                    { ",", string-value }, "]" ;
string-value      = string | string-binding ;
workflow-outcome  = (* existing workflow outcome grammar *) ;
```

In an `agent-definition`, the `outcome` reference in `task-definition` means
`agent-outcome`; legacy workflow tasks use `workflow-outcome`.

`workflow-definition` retains the pre-Slice 1 top-level-task form. It is
deprecated for new authoring but remains supported for publication and
execution. In a workflow, `start`, `goto`, and `parallel` retain their current
spellings and semantics. `return`, `fork ... join`, call context modes, event
declarations, and model roles are agent-only and are excluded from workflow
definitions and workflow tasks. `complete goal` and `block goal` are also
agent-only and terminal. A statement after either operation is invalid.

## Names, words, and punctuation

Identifiers use the existing identifier rule: they begin with an ASCII letter
or underscore and continue with ASCII letters, digits, or underscores. Agent
names and task names use that same rule. The built-in scalar type names are
`string`, `integer`, `number`, and `boolean`.

The reserved language words are `agent`, `workflow`, `type`, `task`, `entry`,
`events`, `limits`, `model`, `reasoning`, `coding`, `prompt`, `tools`, `on`,
`call`, `return`, `fork`, `join`, `context`, `isolated`, `kept`, `done`,
`fail`, `ask`, `start`, `goto`, and `parallel`. `true`, `false`, and `null`
remain literal values rather than user bindings. Reserved compiler names remain
unavailable to source authors.

`complete` and `block` are contextual terminal-operation words at the start of
an outcome statement and therefore cannot be used as result bindings there.
`goal`, `when`, `code`, `explanation`, `evidence`, and `unlock` are contextual
inside those operations rather than general-purpose identifier extensions.

Goal criterion ids match `^[a-z][a-z0-9_]{0,63}$`. Hyphenated text such as
`Bad-ID` is tokenized only so the parser can emit `invalid_goal_criterion`; it
does not become a valid identifier anywhere else. `current_evidence` is an
immutable kernel-supplied `string` binding synthesized only inside an agent
outcome handler. Definition inputs, task inputs, and outcome fields cannot use
that name, and ordinary source/model bindings cannot shadow it.

Commas remain optional where the current grammar already permits them: fields,
invocation arguments, tool lists, record fields, and event strings. Whitespace
separates adjacent items when a comma is omitted.

Completion criteria and block fields are whitespace-separated and reject
commas. The `evidence` and `unlock` lists use commas between multiple values.

## Agent structure and validation

This section covers agents declared with `->`. An agent declared without
`->` follows the rules in [Persistent agents](#persistent-agents).

Each source contains exactly one definition after any record definitions. An
agent contains exactly one `entry`, optional single `events` and `limits`
blocks, and one or more nested tasks. Agent tasks occur only inside the agent
body; top-level tasks belong only to a legacy workflow. Agent tasks require one
`model`, one `prompt`, one `tools` declaration, and at least one outcome.

`events` accepts semantic event-name strings matching
`^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+\.v[1-9][0-9]*$`. Event names are
unique within an agent. Agent limits additionally admit `elapsed_seconds`;
workflow limits do not.

`context kept` retains a call's context, while `context isolated` starts the
target call with isolated context. When an agent call or return omits the
optional context mode, it defaults to `context isolated`. A `fork` contains one
or more bound call statements and ends with `join`. `done`, `fail`, and `ask`
retain their existing outcome semantics in both definition kinds.

`complete goal` maps one or more criterion ids to string evidence-id bindings.
The compiler normalizes this mapping into a `BTreeMap`; source order is not
semantic. `block goal when N` selects one immutable `blockedWhen[N]` condition
and requires exactly one each of `code`, `explanation`, `evidence`, and
`unlock`. Evidence and unlock list order is retained. Every goal-authority
value compiles against `CompiledType::String`. The compiler does not inspect a
`GoalContract`; the Rust kernel validates criteria, evidence identities, and
the blocked-condition index when it accepts the command.

The compiled IR shapes are exact:

```rust
CompleteGoal {
    criterion_evidence: BTreeMap<String, CompiledValue>,
}
BlockGoal {
    blocked_when_index: u16,
    reason_code: CompiledValue,
    explanation: CompiledValue,
    evidence: Vec<CompiledValue>,
    unlock_conditions: Vec<CompiledValue>,
}
```

## Diagnostics and publication boundary

Diagnostics use stable snake-case codes and include a source span. A valid
legacy workflow produces the bounded warning code `deprecated_workflow`.
Both definition kinds retain their established versions: a workflow has
`dsl_version = 1` and an agent with `->` has `dsl_version = 2`. A persistent
agent has `dsl_version = 3`.
Agents are immutable and publishable. Legacy `StartRun` still rejects agents
with `agent_runtime_unavailable`; Slice 2 execution of agents with `->` uses
`StartAgent` and the separate validated runtime contract. Corrupt legacy IR containing either
goal-authority statement fails closed rather than gaining workflow semantics.

Goal-authority diagnostics are stable:

| Code | Condition |
|---|---|
| `complete_goal_requires_agent` | completion appears outside an agent |
| `empty_goal_completion` | no criterion is asserted |
| `duplicate_goal_criterion` | a criterion id appears twice |
| `invalid_goal_criterion` | a criterion id violates its closed pattern |
| `block_goal_requires_agent` | blocking appears outside an agent |
| `invalid_blocked_when_index` | the index is not unsigned decimal `u16` |
| `duplicate_block_goal_field` | a block field appears twice |
| `missing_block_goal_field` | a required field is missing or unknown |
| `empty_block_evidence` | the evidence list is empty |
| `empty_unlock_conditions` | the unlock list is empty |
| `goal_authority_value_must_be_string` | a literal is not a string |
| `reserved_current_evidence_binding` | source tries to declare the kernel binding |

Warnings and errors consume the same configured diagnostic budget. Existing
source-size, token, identifier, and type-nesting limits remain in force.

Compiled definition identity includes definition kind, normalized agent
metadata, exact source, and immutable tool descriptors. Compiled agents with
`->` are available to authoring, compile-time tooling, immutable publication,
and the separate `StartAgent` execution path; legacy workflows remain
publishable and executable with unchanged bytes and runtime semantics.

The reviewed [babysit PR example](../../examples/babysit_pr.kite) remains an
authoring/compiler/runtime fixture. The built-in runtime, revisioned durable
state and command journal, evidence-backed goal authority, principal lifecycle
actions, restart recovery, and private lifecycle/read methods are implemented
in Slice 2. The direct harness receives the complete immutable semantic goal:
objective; criterion id, statement, and evidence type; constraints; and
blocked conditions. Its `complete_task` operation completes only one bounded
harness invocation and yields `harness.invocation_result` evidence. It cannot
complete or block the durable goal; only the Rust runtime can emit
`CompleteGoal` or `BlockGoal` for kernel validation.

The example's GitHub-typed completion criteria cannot be satisfied end to end
by Slice 2's harness-only evidence. Canonical context/event resolution,
plugins, external runtime/provider transports, semantic channels, workers and
leases, budgets/profiles, connectors, secrets, Codex, Cursor, and VS Code
integration remain later-slice work. The example therefore does not claim an
operational GitHub product loop.

Generic definition publication currently uses the private Kiteframe ACP
extension method `_kiteframe/definition/publish`. It is an application method,
not a stable plugin protocol. Agent execution and control likewise use the
private `_kiteframe/agent/start`, `_kiteframe/agent/get`,
`_kiteframe/task/pause`, `_kiteframe/task/resume`,
`_kiteframe/task/cancel`, and `_kiteframe/task/events` methods.

## Persistent agents

An agent declared without `->` is a persistent agent. It declares a goal, how
often it wakes, and how long it may run. The
[step 1 design](../persistent-agents-step-1-watch.md) explains how it is meant
to run. This section describes what the compiler accepts today.

```kite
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

This is [examples/watch_pr.kite](../../examples/watch_pr.kite).

### How the form is recognized

The parser reads `agent`, the name and the inputs. If `{` comes next, the
agent is persistent. If `->` comes next, it is an agent with a result type, as
described above. Nothing else marks the form.

| | Agent with `->` | Persistent agent |
|---|---|---|
| After the inputs | `-> type {` | `{` |
| Body | `entry`, tasks, optional `events` and `limits` | `goal`, `wake every`, `limits { elapsed }` |
| `type` declarations in the source | allowed | refused |
| Compiles to | `CompiledDefinition` | `CompiledAgent` |
| `dsl_version` | 2 | 3 |
| Runs | through `_kiteframe/agent/start` | not yet; see [Running](#running) |

Use `compile_source` to compile a persistent agent. `compile` and
`compile_report` refuse it with `persistent_agent_form`, because they return
`CompiledDefinition` only.

The definition hash covers `dsl_version`, the definition kind and the exact
source. Any change to the source, even whitespace, gives a new hash.

### Grammar

```text
persistent-agent-definition = "agent", identifier, fields, "{",
                              { persistent-declaration }, "}" ;
persistent-declaration      = goal | wake | elapsed-limits ;
goal                        = "goal", "{", { goal-condition, [ "," ] }, "}" ;
goal-condition              = identifier, ":", string ;
wake                        = "wake", "every", duration ;
elapsed-limits              = "limits", "{", "elapsed", ":", duration,
                              [ "," ], "}" ;
duration                    = digits, unit ;  (* no space between them *)
unit                        = "s" | "m" | "h" | "d" ;
```

The body needs exactly one `goal`, one `wake every` and one `limits` block,
in any order. `fields` is the shared production above.

### Inputs

Inputs use the usual field syntax. Each input type is built from `string`,
`integer`, `number` and `boolean`. A list `[T]` and an optional `T?` of those
types are also allowed, and they nest, as in `[[string]]` or `[integer]?`.

Record types are refused. An input of a named type fails with
`unsupported_input_type`. A `type` declaration anywhere in the source fails
with `unsupported_type_declaration`. A repeated input name fails with
`duplicate_agent_input`. Input names follow the identifier rule. This form
does not reserve `current_evidence` or the language words as input names.

### `goal`

`goal` holds 1 to 32 conditions. Each condition is a name, a colon and an
evidence type in quotes. Commas between conditions are optional. The order is
not kept: the compiled goal is sorted by name.

A condition name follows the goal criterion id rule:
`^[a-z][a-z0-9_]{0,63}$`. An uppercase letter fails with
`invalid_goal_condition`. A `-` fails earlier, with `unexpected_character`,
because `-` cannot appear in an identifier. Names are unique within a goal.

An evidence type is a dotted name such as `github.required_checks.v1`:

- It has at least one part before the version part.
- Each of those parts starts with a lowercase letter and continues with
  lowercase letters, digits or `_`. A `-` is not allowed.
- The last part is `v` and a positive whole number with no leading zero,
  such as `v1` or `v12`.
- The whole name is at most 128 bytes.

The compiler does not check that any connector supplies the type.

### `wake every`

`wake every` sets how often the agent wakes. A duration is a whole number with
a unit directly after it: `s`, `m`, `h` or `d`. `15m` and `90s` are valid.
`15 m`, `1.5h` and `15ms` are not. The value must be from 1m to 24h,
inclusive.

### `limits { elapsed }`

`limits` holds one key, `elapsed`, and it is required. It sets how long the
agent may run before it ends. It uses the same duration syntax as
`wake every`. The value must be from 1m to 365d, inclusive.

A deployment can lower the maximum through the compiler's
`Limits::elapsed_seconds` ceiling. The maximum is then that ceiling, in
seconds. `_kiteframe/definition/publish` sets no lower ceiling today, so 365d
applies there.

The compiler does not compare `wake every` with `elapsed`. An agent that
wakes every hour with a 30-minute limit compiles.

### Declarations not yet supported

Some declarations belong to later steps. They fail at publish rather than
being stored and ignored. The message names the step that adds each one.

| Declaration | Code | Supported by |
|---|---|---|
| `run` | `not_yet_supported` | step 2 (Repair) |
| `may { ... }` | `not_yet_supported` | step 2 (Repair) |
| limits `runs` and `spend` | `not_yet_supported` | step 2 (Repair) |
| `for <duration>` after a goal condition | `not_yet_supported` | step 4 (Follow) |
| `when met` | `not_yet_supported` | step 4 (Follow) |
| limit `chain` | `not_yet_supported` | step 4 (Follow) |
| `wake on` | `not_yet_supported` | no step yet |
| `entry`, `task`, `events`, `context`, `wait` | `old_form_declaration` | agents with `->` only |
| a top-level `task` after the agent | `old_form_declaration` | agents with `->` only |
| limits `steps`, `model_turns_per_task`, `tool_calls_per_response`, `parallel_branches`, `response_item_bytes`, `active_execution_seconds`, `elapsed_seconds` | `old_form_declaration` | agents with `->` only |

```kite
agent repair_pr(repository: string) {
  goal { merged: "github.pull_request_state.v1" }
  wake every 15m
  run coding """Fix what the checks ask for."""
  limits { elapsed: 7d }
}
```

This source fails with one `not_yet_supported` error that names step 2.

### Diagnostics

Syntax errors stop compilation. The range and type checks (goal size,
`wake every`, `elapsed` and inputs) run only once the source parses. So fixing
one error can reveal another.

```kite
agent watch_pr(repository: string) {
  goal { merged: "github.pull_request_state.v1" }
  wake every 30s
  limits { elapsed: 7d }
}
```

This source fails with `wake_out_of_range`. Use `1m` or more.

| Code | Cause | What to do |
|---|---|---|
| `missing_goal` | no `goal` block | Add `goal { name: "type.v1" }` |
| `duplicate_goal` | two `goal` blocks | Merge them into one |
| `goal_condition_count` | `goal` is empty or has more than 32 conditions | Keep 1 to 32 conditions |
| `invalid_goal_condition` | a condition name breaks the name rule | Use lowercase letters, digits and `_`, starting with a letter, up to 64 bytes |
| `duplicate_goal_condition` | a condition name appears twice | Rename or remove one |
| `invalid_evidence_type` | an evidence type breaks the type rule | Use a dotted lowercase name ending in `.v1` or another version |
| `missing_wake` | no `wake every` | Add `wake every 15m` or another duration |
| `duplicate_wake` | more than one `wake every` | Keep one |
| `invalid_wake` | `wake` is followed by something other than `every` or `on` | Write `wake every <duration>` |
| `wake_out_of_range` | `wake every` is under 1m or over 24h | Use 1m to 24h |
| `missing_elapsed_limit` | no `limits` block, or one without `elapsed` | Add `limits { elapsed: 7d }` or another duration |
| `duplicate_agent_limits` | two `limits` blocks | Merge them into one |
| `duplicate_agent_limit` | `elapsed` appears twice | Keep one |
| `elapsed_out_of_range` | `elapsed` is under 1m or over the maximum | Use 1m to 365d, or to the deployment ceiling if lower |
| `unsupported_agent_limit` | a limit key the language does not know | Remove it |
| `expected_positive_integer` | an unsupported limit has no number after its colon | Remove the limit |
| `invalid_duration` | a duration is zero, has no unit, has a space before the unit, has an unknown unit, is not a whole number, or overflows | Write a whole number then `s`, `m`, `h` or `d`, such as `15m` |
| `unsupported_input_type` | an input has a record type | Use `string`, `integer`, `number` or `boolean`, optionally in a list or optional |
| `duplicate_agent_input` | an input name appears twice | Rename or remove one |
| `unsupported_type_declaration` | the source has a `type` declaration | Remove it |
| `invalid_agent_body` | the body has something other than a known declaration | Remove it |
| `nested_agent_not_allowed` | an `agent` inside the body | Move it to its own source |
| `not_yet_supported` | a declaration a later step adds | Remove it; see the table above |
| `old_form_declaration` | a declaration of an agent with `->` | Remove it, or write an agent with `->` instead |
| `persistent_agent_form` | `compile` or `compile_report` received a persistent agent | Call `compile_source` |
| `compiler_error` | the definition hash could not be computed | Report it; this is a bug, not a source error |

The form also shares the general syntax codes with every other source.
`expected_token`, `expected_identifier`, `expected_string` and
`expected_field_separator` mean a brace, colon, name, quoted string or
separator is missing. `definition_count` means the source declares more than
one definition, and `expected_top_level_declaration` means stray text outside
it. Text after the agent is read as another top-level declaration, so a stray
`workflow`, `task` or `agent` can also report that declaration's own codes,
such as `workflow_definition_count` or `missing_agent_entry`. The lexer
reports `unexpected_character`, `unterminated_string`,
`invalid_string_escape`, `unterminated_string_escape`,
`unterminated_triple_quoted_prompt` and `missing_decimal_digits`. The size
limits report `source_byte_limit`, `token_count_limit`,
`identifier_byte_limit` and `type_nesting_limit`.

The compiler returns each diagnostic with its code, message and source span.
`_kiteframe/definition/publish` returns only the messages, joined by `; `.

### Running

Nothing runs a persistent agent yet. Publishing stores it with
`definition_kind = agent` and `dsl_version = 3`. `_kiteframe/task/submit` and
`_kiteframe/agent/start` refuse it with `persistent_agent_unsupported`.
`task/submit` stores no task, goal or goal state for it.
