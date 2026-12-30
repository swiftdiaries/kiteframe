"""Tests against the compiled harness and PostgreSQL. They fail without either: CI's rust job
and verify.sh provide both, and the python job deselects them with ``-m "not live"``."""

from __future__ import annotations

import os
from collections.abc import AsyncIterator
from dataclasses import replace
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest

import kiteframe.client as client_module
from kiteframe import (
    ApplicationError,
    Assignment,
    HarnessConfig,
    IdempotencyConflictError,
    Kiteframe,
    SessionPolicy,
)
from kiteframe.binary import HarnessBinary

pytestmark = pytest.mark.live

REPOSITORY_ROOT = Path(__file__).resolve().parents[3]
CONDITIONS = (
    ("checks", "github.required_checks.v1"),
    ("merged", "github.pull_request_state.v1"),
    ("reviews", "github.unresolved_reviews.v1"),
)
PULL_REQUEST = {"repository": "acme/payments", "pull_request": 142}


def _required(name: str) -> str:
    value = os.getenv(name)
    if not value:
        pytest.fail(f"{name} must be set; live tests never skip")
    return value


@pytest.fixture
async def client(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> AsyncIterator[Kiteframe]:
    database_url = _required("KITEFRAME_INTEGRATION_DATABASE_URL")
    harness_path = _required("KITEFRAME_HARNESS_PATH")
    monkeypatch.setattr(
        client_module, "resolve_harness", lambda: HarnessBinary((harness_path,))
    )
    client = await Kiteframe.local(
        config=HarnessConfig(
            database_url=database_url,
            principal=f"python-live-{uuid4()}",
            responses_base_url="http://127.0.0.1:9/v1",
            responses_api_key="unused-live-key",
            responses_model="test-model",
            working_directory=tmp_path,
        ),
        policy=SessionPolicy(version=1, rules=()),
    )
    try:
        yield client
    finally:
        await client.close()


async def _publish_agent(client: Kiteframe, source: str) -> None:
    # The client publishes only workflows; agents go through definition/publish.
    published = await client._transport.request(  # pyright: ignore[reportPrivateUsage]
        "_kiteframe/definition/publish", {"source": source}
    )
    assert published["kind"] == "agent"


async def _register_routes(client: Kiteframe) -> None:
    """Registers one context route per goal condition, as the connector host will."""
    subject = {"pull_request": {"type": "integer"}, "repository": {"type": "string"}}
    definitions = [
        {
            "evidenceType": evidence_type,
            "subjectSchema": {
                "type": "object",
                "additionalProperties": False,
                "required": sorted(subject),
                "properties": subject,
            },
            "artifactSchema": {
                "type": "object",
                "additionalProperties": False,
                "required": ["state"],
                "properties": {"state": {"type": "string"}},
            },
        }
        for _, evidence_type in CONDITIONS
    ]
    await client._transport.request(  # pyright: ignore[reportPrivateUsage]
        "_kiteframe/connector/register",
        {
            "connectorId": f"github-reader-{uuid4().hex}",
            "idempotencyKey": "register",
            "configuration": {
                "schemaVersion": 1,
                "limits": {
                    "maxNormalizedEventBytes": 65536,
                    "maxRejectedMetadataBytes": 4096,
                    "maxContextRequestBytes": 16384,
                    "maxArtifactMetadataBytes": 16384,
                    "maxContextBundleBytes": 65536,
                },
                "roles": [
                    {
                        "kind": "context",
                        "roleId": "github-context",
                        "contextDefinitions": definitions,
                    }
                ],
                "bindings": [],
            },
        },
    )


async def _routed_watch_pr(client: Kiteframe) -> str:
    agent = f"watch_pr_{uuid4().hex}"
    source = (REPOSITORY_ROOT / "examples/watch_pr.kite").read_text(encoding="utf-8")
    await _publish_agent(client, source.replace("agent watch_pr(", f"agent {agent}(", 1))
    await _register_routes(client)
    return agent


def _assert_unchanged_or_first_wake(read: Assignment, started: Assignment) -> None:
    """The harness's scheduler wakes a due assignment within about 50 ms, so a later read
    sees the assignment as started or after its first wake, which opens generation 1 and
    moves the next wake 15 minutes (`wake every 15m`) past the wake."""
    if read.generation == 0:
        assert read == started
        return
    woken = replace(
        started,
        phase="observing",
        generation=1,
        next_wake_at=read.next_wake_at,
    )
    assert read == woken
    wake_delay = read.next_wake_at - started.created_at
    assert timedelta(minutes=15) <= wake_delay < timedelta(minutes=16)


async def test_local_client_initializes_a_real_harness(client: Kiteframe) -> None:
    assert client.protocol_version == 1
    assert client.session_id


async def test_a_started_watch_pr_sleeps_and_reads_back_typed(client: Kiteframe) -> None:
    agent = await _routed_watch_pr(client)

    started = await client.start_assignment(agent, PULL_REQUEST, idempotency_key="start")

    assert started.phase == "sleeping"
    assert started.generation == 0
    assert started.agent_name == agent
    assert started.agent_version == 1
    assert dict(started.input) == PULL_REQUEST
    assert [(c.condition, c.evidence_type) for c in started.conditions] == list(CONDITIONS)
    assert all(c.last_observation is None for c in started.conditions)
    # The first wake is due at start, and `limits { elapsed: 7d }` sets the deadline.
    assert started.next_wake_at.utcoffset() == timedelta(0)
    assert started.next_wake_at == started.created_at
    assert started.deadline_at - started.created_at == timedelta(days=7)

    _assert_unchanged_or_first_wake(await client.get_assignment(started.id), started)


async def test_an_exact_replay_returns_the_assignment_and_a_changed_one_conflicts(
    client: Kiteframe,
) -> None:
    agent = await _routed_watch_pr(client)
    first = await client.start_assignment(agent, PULL_REQUEST, idempotency_key="replay")

    replay = await client.start_assignment(agent, PULL_REQUEST, idempotency_key="replay")
    _assert_unchanged_or_first_wake(replay, first)

    with pytest.raises(IdempotencyConflictError) as conflict:
        await client.start_assignment(
            agent, {**PULL_REQUEST, "pull_request": 143}, idempotency_key="replay"
        )
    assert conflict.value.kiteframe_code == "idempotency_conflict"


async def test_starting_an_agent_declared_with_an_arrow_is_refused(client: Kiteframe) -> None:
    agent = f"babysit_{uuid4().hex}"
    await _publish_agent(
        client,
        f'''agent {agent}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository)
  events ["github.pull_request.changed.v1"]
  limits {{ steps: 20 active_execution_seconds: 30 elapsed_seconds: 60 }}
  task inspect(repository: string) -> string {{
    model reasoning
    prompt """Inspect the pull request."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}''',
    )
    await _register_routes(client)

    with pytest.raises(ApplicationError) as refused:
        await client.start_assignment(agent, PULL_REQUEST, idempotency_key="scripted")
    assert refused.value.kiteframe_code == "persistent_agent_required"
    assert not isinstance(refused.value, IdempotencyConflictError)
