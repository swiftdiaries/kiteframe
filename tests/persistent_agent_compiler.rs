use kiteframe::dsl::{
    CompiledAgent, CompiledSource, DefinitionAst, DefinitionKind, Limits, ParseLimits, compile,
    compile_report, compile_source, parse_report,
};
use std::collections::BTreeSet;

use kiteframe::{
    CatalogTool, ClosedSchema, EffectKind, RecoverySupport, SessionId, ToolCatalogSnapshot,
    canonical_sha256,
};
use serde_json::json;
use uuid::Uuid;

const FIXTURE: &str = include_str!("fixtures/dsl/watch_pr.compiled.json");
const OLD_FORM_AGENT: &str = include_str!("fixtures/dsl/agent_babysit_pr.kite");

fn catalog() -> ToolCatalogSnapshot {
    ToolCatalogSnapshot::new(SessionId::new(Uuid::nil()), Uuid::from_u128(7), []).unwrap()
}

fn compile_agent(source: &str, ceilings: &Limits) -> Result<CompiledAgent, Vec<String>> {
    match compile_source(source, &catalog(), ceilings) {
        Ok(CompiledSource::Agent(agent)) => Ok(agent),
        Ok(CompiledSource::Definition(_)) => panic!("expected an agent without `->`"),
        Err(diagnostics) => Err(diagnostics
            .into_iter()
            .map(|diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message))
            .collect()),
    }
}

fn codes(source: &str) -> Vec<String> {
    compile_agent(source, &Limits::default())
        .expect_err("source must fail at publish")
        .into_iter()
        .map(|diagnostic| diagnostic.split(':').next().unwrap().to_owned())
        .collect()
}

fn first_code(source: &str) -> String {
    codes(source).remove(0)
}

fn agent(goal: &str, body: &str) -> String {
    format!("agent watch(repository: string) {{\n  goal {{ {goal} }}\n{body}\n}}\n")
}

fn with_body(body: &str) -> String {
    agent(r#"merged: "github.pull_request_state.v1""#, body)
}

fn with_wake(duration: &str) -> String {
    with_body(&format!(
        "  wake every {duration}\n  limits {{ elapsed: 7d }}"
    ))
}

fn with_elapsed(duration: &str) -> String {
    with_body(&format!(
        "  wake every 15m\n  limits {{ elapsed: {duration} }}"
    ))
}

#[test]
fn example_compiles_byte_for_byte_to_its_fixture() {
    let source = std::fs::read_to_string("examples/watch_pr.kite").expect("example exists");
    let agent = compile_agent(&source, &Limits::default()).expect("example compiles");

    let rendered = serde_json::to_string_pretty(&agent).unwrap() + "\n";
    assert_eq!(rendered, FIXTURE);
    assert_eq!(
        serde_json::from_str::<CompiledAgent>(FIXTURE).unwrap(),
        agent
    );
    assert_eq!(agent.dsl_version, 3);
    assert_eq!(agent.wake_every_seconds, 15 * 60);
    assert_eq!(agent.elapsed_seconds, 7 * 86_400);
    assert_eq!(
        agent.goal.keys().collect::<Vec<_>>(),
        ["checks", "merged", "reviews"]
    );
}

#[test]
fn definition_hash_covers_version_kind_and_source() {
    let source = std::fs::read_to_string("examples/watch_pr.kite").unwrap();
    let agent = compile_agent(&source, &Limits::default()).unwrap();
    let identity = json!({"dsl_version": 3, "definition_kind": "agent", "source": source});

    assert_eq!(agent.definition_hash, canonical_sha256(&identity).unwrap());
    let changed = compile_agent(&source.replace("15m", "16m"), &Limits::default()).unwrap();
    assert_ne!(changed.definition_hash, agent.definition_hash);
}

#[test]
fn compile_report_refuses_the_new_form_instead_of_guessing() {
    let source = std::fs::read_to_string("examples/watch_pr.kite").unwrap();
    let errors = compile_report(&source, &catalog(), &Limits::default()).unwrap_err();
    assert_eq!(errors[0].code, "persistent_agent_form");
}

#[test]
fn old_form_agent_still_parses_and_compiles_to_the_same_definition() {
    let limits = ParseLimits {
        max_source_bytes: 32 * 1024,
        max_tokens: 4_096,
        max_identifier_bytes: 128,
        max_nesting: 32,
        max_diagnostics: 8,
    };
    let parsed = parse_report(OLD_FORM_AGENT, limits).expect("old form parses");
    assert!(matches!(parsed.source.definition, DefinitionAst::Agent(_)));

    let tool = CatalogTool::new(
        "github/context",
        "github",
        "A visible test tool.",
        ClosedSchema::object("input", Default::default()),
        ClosedSchema::object("output", Default::default()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let catalog =
        ToolCatalogSnapshot::new(SessionId::new(Uuid::nil()), Uuid::from_u128(7), [tool]).unwrap();
    let Ok(CompiledSource::Definition(compilation)) =
        compile_source(OLD_FORM_AGENT, &catalog, &Limits::default())
    else {
        panic!("old form compiles to a definition");
    };
    let direct = compile(OLD_FORM_AGENT, &catalog, &Limits::default()).unwrap();
    assert_eq!(compilation.definition.dsl_version, 2);
    assert_eq!(
        compilation.definition.definition_kind,
        DefinitionKind::Agent
    );
    assert_eq!(
        compilation.definition.definition_hash,
        direct.definition_hash
    );
}

#[test]
fn goal_rules_fail_at_publish() {
    let conditions = |count: usize| {
        (0..count)
            .map(|index| format!("c{index}: \"github.check.v1\""))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let body = "  wake every 15m\n  limits { elapsed: 7d }";

    assert_eq!(first_code(&agent("", body)), "goal_condition_count");
    assert_eq!(
        first_code(&agent(&conditions(33), body)),
        "goal_condition_count"
    );
    assert_eq!(
        compile_agent(&agent(&conditions(32), body), &Limits::default())
            .unwrap()
            .goal
            .len(),
        32
    );
    assert_eq!(
        first_code(&agent(r#"Merged: "github.pull_request_state.v1""#, body)),
        "invalid_goal_condition"
    );
    assert_eq!(
        first_code(&agent(r#"merged: "github.pull_request_state""#, body)),
        "invalid_evidence_type"
    );
    assert_eq!(
        first_code(&agent(
            r#"merged: "github.a.v1" merged: "github.b.v1""#,
            body
        )),
        "duplicate_goal_condition"
    );
    assert_eq!(
        first_code(&format!(
            "agent watch() {{\n  goal {{ a: \"x.y.v1\" }}\n  goal {{ b: \"x.y.v1\" }}\n{body}\n}}"
        )),
        "duplicate_goal"
    );
    assert_eq!(
        first_code(&format!("agent watch() {{\n{body}\n}}")),
        "missing_goal"
    );
}

#[test]
fn evidence_types_that_start_would_refuse_fail_at_publish() {
    let body = "  wake every 15m\n  limits { elapsed: 7d }";
    let goal = |evidence_type: &str| agent(&format!("merged: \"{evidence_type}\""), body);
    let sized = |length: usize| format!("github.{}.v1", "a".repeat(length - "github..v1".len()));

    assert_eq!(
        first_code(&goal("github.required-checks.v1")),
        "invalid_evidence_type"
    );
    assert_eq!(first_code(&goal(&sized(129))), "invalid_evidence_type");
    assert_eq!(
        compile_agent(&goal(&sized(128)), &Limits::default())
            .unwrap()
            .goal["merged"]
            .evidence_type,
        sized(128)
    );
}

#[test]
fn wake_rules_fail_at_publish() {
    assert_eq!(
        first_code(&with_body("  limits { elapsed: 7d }")),
        "missing_wake"
    );
    assert_eq!(
        first_code(&with_body(
            "  wake every 15m\n  wake every 30m\n  limits { elapsed: 7d }"
        )),
        "duplicate_wake"
    );
    for out_of_range in ["59s", "86401s", "25h", "2d"] {
        assert_eq!(
            first_code(&with_wake(out_of_range)),
            "wake_out_of_range",
            "{out_of_range}"
        );
    }
    for (bound, seconds) in [("1m", 60), ("60s", 60), ("24h", 86_400), ("1d", 86_400)] {
        let agent = compile_agent(&with_wake(bound), &Limits::default()).unwrap();
        assert_eq!(agent.wake_every_seconds, seconds, "{bound}");
    }
}

#[test]
fn elapsed_rules_fail_at_publish() {
    assert_eq!(
        first_code(&with_body("  wake every 15m")),
        "missing_elapsed_limit"
    );
    assert_eq!(
        first_code(&with_body("  wake every 15m\n  limits { }")),
        "missing_elapsed_limit"
    );
    assert_eq!(first_code(&with_elapsed("59s")), "elapsed_out_of_range");
    assert_eq!(
        first_code(&with_body(
            "  wake every 15m\n  limits { elapsed: 1d elapsed: 2d }"
        )),
        "duplicate_agent_limit"
    );

    let ceilings = Limits {
        elapsed_seconds: 7 * 86_400,
        ..Limits::default()
    };
    assert_eq!(
        compile_agent(&with_elapsed("7d"), &ceilings)
            .unwrap()
            .elapsed_seconds,
        604_800
    );
    let over = compile_agent(&with_elapsed("169h"), &ceilings).unwrap_err();
    assert!(over[0].starts_with("elapsed_out_of_range"), "{over:?}");

    assert!(compile_agent(&with_elapsed("365d"), &Limits::default()).is_ok());
    assert_eq!(first_code(&with_elapsed("366d")), "elapsed_out_of_range");
}

#[test]
fn malformed_durations_are_refused() {
    let cases = [
        ("0m", "zero"),
        ("0s", "zero seconds"),
        ("99999999999999999999d", "count overflows u64"),
        ("213503982334602d", "seconds overflow u64"),
        ("15 m", "space before the unit"),
        ("15w", "unknown unit"),
        ("15ms", "unknown unit"),
        ("15", "missing unit"),
        ("1.5h", "fraction"),
        ("-5m", "negative"),
        ("m", "missing number"),
    ];
    for (duration, case) in cases {
        assert_eq!(
            first_code(&with_wake(duration)),
            "invalid_duration",
            "{case}"
        );
        assert_eq!(
            first_code(&with_elapsed(duration)),
            "invalid_duration",
            "{case}"
        );
    }
}

#[test]
fn later_declarations_fail_as_not_yet_supported_and_name_their_step() {
    let cases = [
        (r#"  run coding """Fix it.""""#, "step 2"),
        (
            "  may {\n    allow workspace.edit, workspace.test\n    ask github.merge when reviews, checks\n  }",
            "step 2",
        ),
        (r#"  wake on "github.pull_request.changed.v1""#, "no step"),
        (
            "  when met start watch_service(repository = repository, revision = merged.revision)",
            "step 4",
        ),
    ];
    for (declaration, step) in cases {
        let source = with_body(&format!(
            "{declaration}\n  wake every 15m\n  limits {{ elapsed: 7d }}"
        ));
        let errors = compile_agent(&source, &Limits::default()).unwrap_err();
        assert_eq!(errors.len(), 1, "{declaration}: {errors:?}");
        assert!(errors[0].starts_with("not_yet_supported"), "{errors:?}");
        assert!(errors[0].contains(step), "{errors:?}");
    }

    for (limit, step) in [
        ("runs: 40", "step 2"),
        ("spend: 20usd", "step 2"),
        ("chain: 6", "step 4"),
    ] {
        let source = with_body(&format!(
            "  wake every 15m\n  limits {{ elapsed: 7d {limit} }}"
        ));
        let errors = compile_agent(&source, &Limits::default()).unwrap_err();
        assert_eq!(errors.len(), 1, "{limit}: {errors:?}");
        assert!(errors[0].starts_with("not_yet_supported"), "{errors:?}");
        assert!(errors[0].contains(step), "{errors:?}");
    }

    for hold in ["for 48h", "for 200 traces"] {
        let source = agent(
            &format!(
                "healthy: \"service.slo.burn_rate.v1\" {hold}\n deployed: \"service.deployed_revision.v1\""
            ),
            "  wake every 15m\n  limits { elapsed: 7d }",
        );
        let errors = compile_agent(&source, &Limits::default()).unwrap_err();
        assert_eq!(errors.len(), 1, "{hold}: {errors:?}");
        assert!(errors[0].starts_with("not_yet_supported"), "{errors:?}");
        assert!(errors[0].contains("step 4"), "{errors:?}");
    }
}

#[test]
fn the_three_journey_agents_fail_only_as_not_yet_supported() {
    let journeys = [
        r#"agent babysit_pr(repository: string, pull_request: integer) {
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
}"#,
        r#"agent watch_service(repository: string, revision: string) {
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
}"#,
        r#"agent improve_agent(repository: string, target: string) {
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
}"#,
    ];
    for source in journeys {
        let found = codes(source);
        assert!(!found.is_empty());
        assert!(
            found.iter().all(|code| code == "not_yet_supported"),
            "{found:?}"
        );
    }
}

#[test]
fn old_form_declarations_in_the_new_form_are_refused() {
    let tail = "  wake every 15m\n  limits { elapsed: 7d }";
    for declaration in [
        "  entry inspect(repository = repository)",
        "  task inspect(repository: string) -> string {\n    model reasoning\n    prompt \"\"\"x\"\"\"\n    tools []\n    on ok(summary: string) { done summary }\n  }",
        "  events [\"github.pull_request.changed.v1\"]",
        "  context pr { evidence_type: \"github.pull_request.v1\" subject: { repository: repository } }",
        "  wait approval { event_type: \"github.review.v1\" correlation: { repository: repository } approval: \"x\" }",
    ] {
        let errors = compile_agent(
            &with_body(&format!("{declaration}\n{tail}")),
            &Limits::default(),
        )
        .unwrap_err();
        assert_eq!(errors.len(), 1, "{declaration}: {errors:?}");
        assert!(errors[0].starts_with("old_form_declaration"), "{errors:?}");
    }

    assert_eq!(
        first_code(&with_body(
            "  wake every 15m\n  limits { elapsed: 7d steps: 3 }"
        )),
        "old_form_declaration"
    );
    assert_eq!(
        first_code(&format!(
            "{}task inspect() -> string {{ prompt \"\"\"x\"\"\" tools [] on ok(a: string) {{ done a }} }}\n",
            with_wake("15m")
        )),
        "old_form_declaration"
    );
}

#[test]
fn inputs_must_be_plain_and_unique() {
    let body = "  goal { merged: \"github.pull_request_state.v1\" }\n  wake every 15m\n  limits { elapsed: 7d }";
    assert_eq!(
        first_code(&format!("agent watch(pr: Pull) {{\n{body}\n}}")),
        "unsupported_input_type"
    );
    assert_eq!(
        first_code(&format!(
            "type Pull {{ number: integer }}\nagent watch(pr: integer) {{\n{body}\n}}"
        )),
        "unsupported_type_declaration"
    );
    assert_eq!(
        first_code(&format!(
            "agent watch(pr: integer, pr: string) {{\n{body}\n}}"
        )),
        "duplicate_agent_input"
    );
    let agent = compile_agent(
        &format!("agent watch(labels: [string], note: string?) {{\n{body}\n}}"),
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&agent.inputs).unwrap(),
        json!({
            "labels": {"kind": "list", "item": {"kind": "string"}},
            "note": {"kind": "optional", "item": {"kind": "string"}}
        })
    );
}

#[test]
fn a_stray_dot_still_fails_old_form_sources() {
    let old_agent = OLD_FORM_AGENT.replacen("entry inspect_pr(", "entry .inspect_pr(", 1);
    let workflow = "workflow w() -> string { start t.x() } task t() -> string { prompt \"\"\"x\"\"\" tools [] on ok(a: string) { done a } }";
    for source in [old_agent.as_str(), workflow] {
        let errors = compile_source(source, &catalog(), &Limits::default()).unwrap_err();
        assert!(!errors.is_empty(), "{source}");
        assert!(
            errors
                .iter()
                .all(|error| error.code != "unexpected_character")
        );
    }
}
