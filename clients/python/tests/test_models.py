from __future__ import annotations

from datetime import UTC, datetime, timedelta
from typing import Any
from uuid import UUID

import pytest

from kiteframe import (
    ApplicationError,
    Assignment,
    CapabilityTarget,
    IdempotencyConflictError,
    OneOfPrimitive,
    PolicyRule,
    RpcError,
    Run,
    SessionPolicy,
    ToolTarget,
    TransportError,
)
from kiteframe.models import rpc_error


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


def test_assignment_reads_rust_timestamps_and_a_last_observation() -> None:
    # Rust's `time` Display: unpadded hour, 1 to 9 fraction digits, offset with seconds.
    assignment = Assignment.from_json(
        {
            "execution": {
                "id": "019ff3d8-9d86-7de0-9070-0f0185d5f415",
                "agent": {"name": "watch_pr", "version": 2},
                "target": {"type": "agent_input", "input": {"pull_request": 142}},
                "createdAt": "2026-12-29 9:05:03.5 +05:30:00",
            },
            "phase": "observing",
            "generation": 3,
            "nextWakeAt": "2026-12-29 23:59:59.123456789 -08:00:00",
            "deadlineAt": "2027-01-05 3:35:03.0 +00:00:00",
            "conditions": [
                {"condition": "checks", "evidenceType": "github.required_checks.v1",
                 "lastObservation": None},
                {
                    "condition": "merged",
                    "evidenceType": "github.pull_request_state.v1",
                    "lastObservation": {
                        "id": "019ff3d8-9d86-7de0-9070-0f0185d5f416",
                        "generation": 2,
                        "verdict": "unsatisfied",
                        "facts": {"state": "open"},
                        "observedAt": "2026-12-29 10:00:00.000001 +00:00:00",
                    },
                },
            ],
        }
    )

    assert assignment.created_at == datetime(2026, 12, 29, 3, 35, 3, 500000, tzinfo=UTC)
    assert assignment.next_wake_at == datetime(2026, 12, 30, 7, 59, 59, 123456, tzinfo=UTC)
    assert assignment.deadline_at - assignment.created_at == timedelta(days=7, microseconds=-500000)
    assert assignment.next_wake_at.utcoffset() == timedelta(hours=-8)
    checks, merged = assignment.conditions
    assert checks.last_observation is None
    observation = merged.last_observation
    assert observation is not None
    assert observation.id == UUID("019ff3d8-9d86-7de0-9070-0f0185d5f416")
    assert (observation.generation, observation.verdict) == (2, "unsatisfied")
    assert observation.facts == {"state": "open"}
    assert observation.observed_at == datetime(2026, 12, 29, 10, 0, 0, 1, tzinfo=UTC)


def _assignment_json(**changes: object) -> dict[str, object]:
    observation = {
        "id": "019ff3d8-9d86-7de0-9070-0f0185d5f416",
        "generation": 0,
        "verdict": "satisfied",
        "facts": {},
        "observedAt": "2026-12-29 10:00:00.0 +00:00:00",
    }
    value: dict[str, object] = {
        "execution": {
            "id": "019ff3d8-9d86-7de0-9070-0f0185d5f415",
            "agent": {"name": "watch_pr", "version": 1},
            "target": {"type": "agent_input", "input": {"pull_request": 142}},
            "createdAt": "2026-12-29 9:05:03.5 +00:00:00",
        },
        "phase": "sleeping",
        "generation": 0,
        "nextWakeAt": "2026-12-29 9:05:03.5 +00:00:00",
        "deadlineAt": "2027-01-05 9:05:03.5 +00:00:00",
        "conditions": [
            {"condition": "merged", "evidenceType": "e", "lastObservation": observation}
        ],
    }
    for path, replacement in changes.items():
        *parents, leaf = path.split("__")
        target: Any = value
        for parent in parents:
            target = target[int(parent)] if isinstance(target, list) else target[parent]
        if isinstance(target, list):
            target[int(leaf)] = replacement
        else:
            target[leaf] = replacement
    return value


@pytest.mark.parametrize(
    "changes",
    [
        {"phase": "paused"},
        {"conditions__0__lastObservation__verdict": "maybe"},
        {"generation": 3.9},
        {"generation": True},
        {"execution__agent__version": "1"},
        {"execution__target": "x"},
        {"execution__target__input": [["a", 1]]},
        {"conditions": "ab"},
        {"nextWakeAt": "٢٠٢٦-12-29 9:05:03.5 +00:00:00"},
        {"nextWakeAt": "2026-12-29 9:05:03.5 +00:00:00\n"},
        {"nextWakeAt": "2026-02-30 9:05:03.5 +00:00:00"},
        {"nextWakeAt": "2026-12-29 24:05:03.5 +00:00:00"},
        {"nextWakeAt": "2026-12-29 9:05:03.5 +25:00:00"},
        {"nextWakeAt": "2026-12-29 9:05:03.5 +00:99:00"},
        {"nextWakeAt": "2026-12-29 9:05:03.5 +00:00:60"},
    ],
)
def test_assignment_rejects_what_the_harness_never_sends(changes: dict[str, object]) -> None:
    assert Assignment.from_json(_assignment_json())
    with pytest.raises(TransportError):
        Assignment.from_json(_assignment_json(**changes))


def test_error_data_with_a_stable_code_raises_the_matching_error() -> None:
    plain = rpc_error(-32000, "application request failed", None)
    refused = rpc_error(-32000, "f", {"kiteframe_code": "persistent_agent_required"})
    conflict = rpc_error(-32000, "f", {"kiteframe_code": "idempotency_conflict"})

    assert type(plain) is RpcError
    assert type(refused) is ApplicationError
    assert refused.kiteframe_code == "persistent_agent_required"
    assert type(conflict) is IdempotencyConflictError
    assert isinstance(conflict, RpcError) and conflict.code == -32000
