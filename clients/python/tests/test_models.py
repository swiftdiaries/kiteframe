from __future__ import annotations

from kiteframe import (
    CapabilityTarget,
    OneOfPrimitive,
    PolicyRule,
    Run,
    SessionPolicy,
    ToolTarget,
)


def test_policy_serializes_to_the_rust_tagged_dto() -> None:
    policy = SessionPolicy(
        version=1,
        rules=(
            PolicyRule(
                rule_id="allow-reads",
                effect="permit",
                target=CapabilityTarget(names=("read_data",)),
            ),
            PolicyRule(
                rule_id="deny-shell-outside-project",
                effect="forbid",
                target=ToolTarget(names=("workspace/run_shell",)),
                input={"/root": OneOfPrimitive(("src", "tests", 3, True, None))},
            ),
        ),
    )

    assert policy.to_json() == {
        "version": 1,
        "rules": [
            {
                "rule_id": "allow-reads",
                "effect": "permit",
                "target": {"type": "capability", "names": ["read_data"]},
                "input": {},
            },
            {
                "rule_id": "deny-shell-outside-project",
                "effect": "forbid",
                "target": {"type": "tool", "names": ["workspace/run_shell"]},
                "input": {"/root": ["src", "tests", 3, True, None]},
            },
        ],
    }


def test_run_reads_the_output_of_a_completed_run_and_the_failure_of_a_failed_run() -> None:
    view = {
        "id": "019ff3d8-9d86-7de0-9070-0f0185d5f415",
        "sessionId": "019ff3d8-9d86-7de0-9070-0f0185d5f413",
        "workflowName": "support",
        "version": 7,
    }

    completed = Run.from_json(
        {
            **view,
            "state": "completed",
            "revision": 3,
            "output": "The refund was issued.",
            "failure": None,
        }
    )
    failed = Run.from_json(
        {
            **view,
            "state": "failed",
            "revision": 1,
            "output": None,
            "failure": {"code": "model_turn_limit_exceeded"},
        }
    )

    assert (completed.output, completed.failure) == ("The refund was issued.", None)
    assert (failed.output, failed.failure) == (None, {"code": "model_turn_limit_exceeded"})
