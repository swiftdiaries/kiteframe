from __future__ import annotations

import json
import logging
import re
from collections.abc import Callable
from pathlib import Path
from typing import Any

import httpx
import pytest
from github_samples import (
    BASE,
    HEAD_SHA,
    NUMBER,
    REPO_PATH,
    REPOSITORY,
    FakeGitHub,
    Page,
    branch,
    check_run,
    check_runs,
    combined_status,
    pull,
    review,
    ruleset_checks,
    satisfied_routes,
    threads,
)

from kiteframe_connectors import github
from kiteframe_connectors.github import (
    PULL_REQUEST_STATE,
    REQUIRED_CHECKS,
    UNRESOLVED_REVIEWS,
    GitHubReader,
    Observation,
    WriteRefused,
)

EVIDENCE_TYPES = [UNRESOLVED_REVIEWS, REQUIRED_CHECKS, PULL_REQUEST_STATE]
TOKEN = "ghs_SENTINELTOKEN0000"
PAYLOAD = "SENTINEL-PAYLOAD-TEXT"

PULL = f"{REPO_PATH}/pulls/{NUMBER}"
REVIEWS = f"{PULL}/reviews"
BRANCH = f"{REPO_PATH}/branches/{BASE}"
RULES = f"{REPO_PATH}/rules/branches/{BASE}"
RUNS = f"{REPO_PATH}/commits/{HEAD_SHA}/check-runs"
STATUS = f"{REPO_PATH}/commits/{HEAD_SHA}/status"


@pytest.fixture(autouse=True)
def no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    async def refuse(*_: object) -> httpx.Response:
        raise AssertionError("a test tried to reach the network")

    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", refuse)


async def observe(
    evidence_type: str, change: Callable[[dict[str, list[Page]]], None] = lambda _: None
) -> tuple[Observation, FakeGitHub]:
    routes = satisfied_routes()
    change(routes)
    fake = FakeGitHub(routes)
    async with GitHubReader(TOKEN, transport=fake.transport()) as reader:
        return await reader.observe(REPOSITORY, NUMBER, evidence_type), fake


def failure(status: int, headers: dict[str, str] | None = None) -> httpx.Response:
    return httpx.Response(status, headers=headers, json={"message": f"{PAYLOAD} {TOKEN}"})


@pytest.mark.parametrize("evidence_type", EVIDENCE_TYPES)
async def test_sample_responses_satisfy_every_evidence_type(evidence_type: str) -> None:
    observation, _ = await observe(evidence_type)

    assert observation.verdict == "satisfied"
    assert observation.facts["complete"] is True
    assert re.fullmatch(r"[0-9a-f]{64}", observation.source_digest)


FLIPS: dict[str, tuple[str, Callable[[dict[str, list[Page]]], None], dict[str, Any]]] = {
    "unresolved thread": (
        UNRESOLVED_REVIEWS,
        lambda r: r.update({"/graphql": [threads([True, False])]}),
        {"unresolved_threads": 1},
    ),
    "latest review requests changes": (
        UNRESOLVED_REVIEWS,
        lambda r: r[REVIEWS][0].append(review("reviewer-one", "CHANGES_REQUESTED")),
        {"changes_requested_by": ["reviewer-one"]},
    ),
    "a comment does not clear requested changes": (
        UNRESOLVED_REVIEWS,
        lambda r: r[REVIEWS][0].extend(
            [review("reviewer-two", "CHANGES_REQUESTED"), review("reviewer-two", "COMMENTED")]
        ),
        {"changes_requested_by": ["reviewer-two"]},
    ),
    "a deleted reviewer requests changes": (
        UNRESOLVED_REVIEWS,
        lambda r: r[REVIEWS][0].append(review(None, "CHANGES_REQUESTED")),
        {"changes_requested_by": ["ghost"]},
    ),
    "one deleted reviewer's approval does not clear another's request": (
        UNRESOLVED_REVIEWS,
        lambda r: r[REVIEWS][0].extend(
            [review(None, "CHANGES_REQUESTED", id=11), review(None, "APPROVED", id=12)]
        ),
        {"changes_requested": 1, "changes_requested_by": ["ghost"]},
    ),
    "a required check run fails": (
        REQUIRED_CHECKS,
        lambda r: r.update(
            {RUNS: [check_runs([check_run("build", "failure"), check_run("lint")])]}
        ),
        {"not_passed_names": ["build"]},
    ),
    "a required check run is still running": (
        REQUIRED_CHECKS,
        lambda r: r.update({RUNS: [check_runs([check_run("build", None), check_run("lint")])]}),
        {"not_passed_names": ["build"]},
    ),
    "a required check never reported": (
        REQUIRED_CHECKS,
        lambda r: r.update({RUNS: [check_runs([check_run("lint")])]}),
        {"not_passed_names": ["build"]},
    ),
    "a required commit status fails": (
        REQUIRED_CHECKS,
        lambda r: r.update(
            {
                BRANCH: [branch(["build", "deploy-preview"])],
                STATUS: [combined_status({"deploy-preview": "failure"})],
            }
        ),
        {"not_passed_names": ["deploy-preview"]},
    ),
    "a ruleset requires a check from another app": (
        REQUIRED_CHECKS,
        lambda r: r.update({RULES: [[ruleset_checks([("lint", 99)])]]}),
        {"not_passed_names": ["lint"]},
    ),
    "pull request is open": (
        PULL_REQUEST_STATE,
        lambda r: r.update({PULL: [pull(merged=False, state="open")]}),
        {"merged": False, "state": "open"},
    ),
    "pull request closed without merging": (
        PULL_REQUEST_STATE,
        lambda r: r.update({PULL: [pull(merged=False, state="closed")]}),
        {"merged": False, "state": "closed"},
    ),
}


@pytest.mark.parametrize("case", FLIPS)
async def test_changing_the_field_that_matters_flips_the_verdict(case: str) -> None:
    evidence_type, change, expected = FLIPS[case]

    observation, _ = await observe(evidence_type, change)

    assert observation.verdict == "unsatisfied"
    assert observation.facts["complete"] is True
    assert expected.items() <= observation.facts.items()


async def test_required_checks_facts_name_the_head_commit_and_both_sources() -> None:
    observation, _ = await observe(REQUIRED_CHECKS)

    assert observation.facts == {
        "complete": True,
        "head_sha": HEAD_SHA,
        "base_ref": BASE,
        "required": 2,
        "not_passed": 0,
        "not_passed_names": [],
    }


async def test_a_branch_with_no_required_checks_is_satisfied() -> None:
    observation, _ = await observe(
        REQUIRED_CHECKS,
        lambda r: r.update({BRANCH: [branch(None, protected=False)], RULES: [[]]}),
    )

    assert observation.verdict == "satisfied"
    assert observation.facts["required"] == 0


async def test_an_app_id_of_minus_one_accepts_a_check_from_any_app() -> None:
    observation, _ = await observe(
        REQUIRED_CHECKS, lambda r: r.update({RULES: [[ruleset_checks([("lint", -1)])]]})
    )

    assert observation.verdict == "satisfied"


@pytest.mark.parametrize(
    ("path", "pages"),
    [
        (RUNS, [check_runs(["build", check_run("lint")])]),  # type: ignore[list-item]
        (RULES, [[ruleset_checks([("lint", [15])])]]),  # type: ignore[list-item]
        (REVIEWS, [[review("reviewer-one", "SUPERSEDED")]]),
        (PULL, [{**pull(), "merged": "yes"}]),
    ],
)
async def test_a_malformed_body_is_unsatisfied(path: str, pages: list[Page]) -> None:
    evidence_type = {REVIEWS: UNRESOLVED_REVIEWS, PULL: PULL_REQUEST_STATE}.get(
        path, REQUIRED_CHECKS
    )

    observation, _ = await observe(evidence_type, lambda r: r.update({path: pages}))

    assert observation.facts == {"complete": False, "reason": "malformed_response"}


async def test_a_protected_branch_whose_checks_are_hidden_is_unsatisfied() -> None:
    observation, _ = await observe(REQUIRED_CHECKS, lambda r: r.update({BRANCH: [branch(None)]}))

    assert observation.verdict == "unsatisfied"
    assert observation.facts == {"complete": False, "reason": "required_checks_unreadable"}


PAGED = {
    "threads": (
        UNRESOLVED_REVIEWS,
        "/graphql",
        [threads([True] * 100, after="cursor-1", total=101), threads([True], total=101)],
        threads([False], total=101),
    ),
    "reviews": (
        UNRESOLVED_REVIEWS,
        REVIEWS,
        [[review("reviewer-one", "CHANGES_REQUESTED")] * 100, [review("reviewer-one", "APPROVED")]],
        [review("reviewer-one", "CHANGES_REQUESTED")],
    ),
    "check runs": (
        REQUIRED_CHECKS,
        RUNS,
        [
            check_runs(
                [check_run(f"extra-{n}") for n in range(99)] + [check_run("build")], total=101
            ),
            check_runs([check_run("lint")], total=101),
        ],
        check_runs([check_run("lint", "timed_out")], total=101),
    ),
}


@pytest.mark.parametrize("source", PAGED)
async def test_every_page_is_read(source: str) -> None:
    evidence_type, path, pages, bad_last_page = PAGED[source]

    observation, fake = await observe(evidence_type, lambda r: r.update({path: pages}))
    flipped, _ = await observe(evidence_type, lambda r: r.update({path: [pages[0], bad_last_page]}))

    assert observation.verdict == "satisfied"
    assert sum(request.url.path == path for request in fake.requests) == 2
    assert flipped.verdict == "unsatisfied"
    assert flipped.facts["complete"] is True


@pytest.mark.parametrize("source", PAGED)
@pytest.mark.parametrize(
    ("response", "reason"),
    [
        (failure(500), "http_error"),
        (failure(404), "not_found"),
        (failure(403), "permission_denied"),
        (failure(403, {"x-ratelimit-remaining": "0"}), "rate_limited"),
        (failure(429, {"retry-after": "60"}), "rate_limited"),
    ],
)
async def test_a_failed_later_page_is_unsatisfied(
    source: str, response: httpx.Response, reason: str
) -> None:
    evidence_type, path, pages, _ = PAGED[source]

    observation, _ = await observe(evidence_type, lambda r: r.update({path: [pages[0], response]}))

    assert observation.verdict == "unsatisfied"
    assert observation.facts["complete"] is False
    assert observation.facts["reason"] == reason
    assert observation.facts["status"] == response.status_code


@pytest.mark.parametrize(
    ("body", "reason"),
    [
        ({"errors": [{"type": "RATE_LIMITED", "message": PAYLOAD}]}, "rate_limited"),
        ({"errors": [{"type": "FORBIDDEN", "message": PAYLOAD}], "data": None}, "graphql_error"),
        ({"data": {"repository": {"pullRequest": None}}}, "not_found"),
    ],
)
async def test_graphql_errors_on_a_later_page_are_unsatisfied(
    body: dict[str, Any], reason: str
) -> None:
    first = threads([True] * 100, after="cursor-1", total=101)

    observation, _ = await observe(
        UNRESOLVED_REVIEWS, lambda r: r.update({"/graphql": [first, body]})
    )

    assert observation.verdict == "unsatisfied"
    assert observation.facts == {"complete": False, "reason": reason}


@pytest.mark.parametrize(
    ("path", "pages"),
    [
        ("/graphql", [threads([True], total=2)]),
        (RUNS, [check_runs([check_run("build"), check_run("lint")], total=3)]),
        (STATUS, [combined_status({}, total=1)]),
    ],
)
async def test_a_count_that_does_not_match_the_pages_read_is_unsatisfied(
    path: str, pages: list[Page]
) -> None:
    evidence_type = UNRESOLVED_REVIEWS if path == "/graphql" else REQUIRED_CHECKS

    observation, _ = await observe(evidence_type, lambda r: r.update({path: pages}))

    assert observation.facts == {"complete": False, "reason": "incomplete_pages"}


async def test_the_digest_follows_the_source_data() -> None:
    first, _ = await observe(PULL_REQUEST_STATE)
    again, _ = await observe(PULL_REQUEST_STATE)
    changed, _ = await observe(
        PULL_REQUEST_STATE, lambda r: r.update({PULL: [{**pull(merged=True), "title": "Renamed"}]})
    )

    assert first.source_digest == again.source_digest
    assert changed.source_digest != first.source_digest


def leaky_routes(routes: dict[str, list[Page]]) -> None:
    routes[REVIEWS] = [[review("reviewer-one", "APPROVED", body=f"{PAYLOAD} {TOKEN}")]]
    routes[RUNS] = [failure(500)]
    routes[PULL] = [{**pull(merged=True), "body": PAYLOAD}]


def raise_with_secret(request: httpx.Request) -> httpx.Response:
    raise httpx.ConnectError(f"cannot reach {request.url} with {TOKEN} {PAYLOAD}")


async def test_the_token_and_payload_never_leak(caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    outputs: list[str] = []
    for transport in [None, httpx.MockTransport(raise_with_secret)]:
        routes = satisfied_routes()
        leaky_routes(routes)
        fake = FakeGitHub(routes)
        async with GitHubReader(TOKEN, transport=transport or fake.transport()) as reader:
            outputs.append(repr(reader))
            for evidence_type in EVIDENCE_TYPES:
                observation = await reader.observe(REPOSITORY, NUMBER, evidence_type)
                outputs += [repr(observation), json.dumps(observation.facts)]
        if transport is None:
            assert all(r.headers["authorization"] == f"Bearer {TOKEN}" for r in fake.requests)

    for text in [*outputs, caplog.text]:
        assert TOKEN not in text
        assert PAYLOAD not in text
    assert "transport_error" in " ".join(outputs)
    assert "http_error" in " ".join(outputs)


async def test_every_request_is_a_read() -> None:
    requests: list[httpx.Request] = []
    for change in [lambda _: None, leaky_routes]:
        for evidence_type in EVIDENCE_TYPES:
            _, fake = await observe(evidence_type, change)
            requests += fake.requests

    assert {request.method for request in requests} == {"GET", "POST"}
    for request in requests:
        if request.method == "POST":
            assert request.url.path == "/graphql"
            document = json.loads(request.content)["query"]
            assert document.split(maxsplit=1)[0] == "query"


def graphql_request(document: str) -> httpx.Request:
    return httpx.Request(
        "POST", "https://api.github.com/graphql", json={"query": document, "variables": {}}
    )


@pytest.mark.parametrize(
    "request_",
    [
        httpx.Request("POST", f"https://api.github.com{PULL}/reviews", json={"event": "APPROVE"}),
        httpx.Request("PATCH", f"https://api.github.com{PULL}", json={"state": "closed"}),
        httpx.Request("PUT", f"https://api.github.com{PULL}/merge"),
        httpx.Request("DELETE", f"https://api.github.com{REPO_PATH}/git/refs/heads/{BASE}"),
        graphql_request(
            'mutation { resolveReviewThread(input: {threadId: "T1"}) { clientMutationId } }'
        ),
        graphql_request(
            "query Q { viewer { login } } mutation M { addStar(input: {}) { clientMutationId } }"
        ),
        graphql_request("query { viewer { login } }"),
    ],
)
async def test_the_transport_refuses_anything_but_the_reader_own_reads(
    request_: httpx.Request,
) -> None:
    sent: list[httpx.Request] = []

    def send(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(200)

    guard = github._ReadOnlyTransport(httpx.MockTransport(send))

    with pytest.raises(WriteRefused):
        await guard.handle_async_request(request_)
    assert sent == []


def test_the_package_source_holds_no_write_operation() -> None:
    sources = [path.read_text() for path in Path(github.__file__).parent.rglob("*.py")]

    assert len(sources) >= 2
    for source in sources:
        assert "mutation" not in source
        assert not re.search(r"\.(put|patch|delete|request|stream|send)\(", source)
    assert sum(source.count(".post(") for source in sources) == 1


@pytest.mark.parametrize(
    ("repository", "number", "evidence_type"),
    [
        ("example-org/widget/../other", NUMBER, PULL_REQUEST_STATE),
        ("widget", NUMBER, PULL_REQUEST_STATE),
        (REPOSITORY, 0, PULL_REQUEST_STATE),
        (REPOSITORY, NUMBER, "github.unknown.v1"),
    ],
)
async def test_bad_arguments_are_refused_before_any_request(
    repository: str, number: int, evidence_type: str
) -> None:
    fake = FakeGitHub(satisfied_routes())
    async with GitHubReader(TOKEN, transport=fake.transport()) as reader:
        with pytest.raises(ValueError):
            await reader.observe(repository, number, evidence_type)

    assert fake.requests == []
