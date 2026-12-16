"""Judge one GitHub pull request goal condition with read-only requests.

`GitHubReader.observe` returns `satisfied` only after every page it needs was read in full.
Any read failure gives `unsatisfied`, with a reason code in the facts.
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any, Literal, Self
from urllib.parse import quote

import httpx

UNRESOLVED_REVIEWS = "github.unresolved_reviews.v1"
REQUIRED_CHECKS = "github.required_checks.v1"
PULL_REQUEST_STATE = "github.pull_request_state.v1"

Verdict = Literal["satisfied", "unsatisfied"]

PASSING_CONCLUSIONS = frozenset({"success", "neutral", "skipped"})
REVIEW_STATES = frozenset({"APPROVED", "CHANGES_REQUESTED", "COMMENTED", "DISMISSED", "PENDING"})
# A COMMENTED review does not clear an earlier CHANGES_REQUESTED, so only these count as a
# reviewer's latest decision.
DECIDING_REVIEW_STATES = frozenset({"APPROVED", "CHANGES_REQUESTED", "DISMISSED"})
PAGE_SIZE = 100
MAX_PAGES = 50
MAX_NAMES = 20
_SHA = re.compile(r"[0-9a-f]{40}")
_REPOSITORY = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})/[A-Za-z0-9._-]{1,100}")

THREADS_QUERY = """query ReviewThreads($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        totalCount
        pageInfo { hasNextPage endCursor }
        nodes { isResolved }
      }
    }
  }
}"""
READ_QUERIES = frozenset({THREADS_QUERY})


@dataclass(frozen=True)
class Observation:
    verdict: Verdict
    facts: dict[str, Any]
    source_digest: str


class WriteRefused(RuntimeError):
    """A request that could change GitHub reached the transport. This is a bug in this package."""


class _ReadFailure(Exception):
    def __init__(self, reason: str, status: int | None = None) -> None:
        super().__init__(reason)
        self.reason = reason
        self.status = status


def is_read_request(request: httpx.Request) -> bool:
    if request.method == "GET":
        return True
    if request.method != "POST" or request.url.path != "/graphql":
        return False
    try:
        body = json.loads(request.content)
    except ValueError:
        return False
    return isinstance(body, dict) and body.get("query") in READ_QUERIES


class _ReadOnlyTransport(httpx.AsyncBaseTransport):
    def __init__(self, inner: httpx.AsyncBaseTransport) -> None:
        self._inner = inner

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        if not is_read_request(request):
            raise WriteRefused(f"refused {request.method} {request.url.path}")
        return await self._inner.handle_async_request(request)

    async def aclose(self) -> None:
        await self._inner.aclose()


class GitHubReader:
    def __init__(
        self,
        token: str,
        *,
        transport: httpx.AsyncBaseTransport | None = None,
    ) -> None:
        self._client = httpx.AsyncClient(
            base_url="https://api.github.com",
            headers={
                "Authorization": f"Bearer {token}",
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2026-03-10",
            },
            transport=_ReadOnlyTransport(transport or httpx.AsyncHTTPTransport()),
            timeout=httpx.Timeout(30, connect=10),
            follow_redirects=False,
        )

    def __repr__(self) -> str:
        return "GitHubReader()"

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.aclose()

    async def aclose(self) -> None:
        await self._client.aclose()

    async def observe(self, repository: str, pull_request: int, evidence_type: str) -> Observation:
        judge = _JUDGES.get(evidence_type)
        if judge is None:
            raise ValueError(f"unknown evidence type: {evidence_type}")
        if not _REPOSITORY.fullmatch(repository) or repository.endswith(("/.", "/..")):
            raise ValueError("repository must be owner/name")
        if isinstance(pull_request, bool) or not isinstance(pull_request, int) or pull_request < 1:
            raise ValueError("pull_request must be a positive integer")
        owner, name = repository.split("/")
        read = _Read(self._client)
        try:
            satisfied, facts = await judge(read, owner, name, pull_request)
            facts = {"complete": True, **facts}
        except _ReadFailure as failure:
            satisfied = False
            facts = {"complete": False, "reason": failure.reason}
            if failure.status is not None:
                facts["status"] = failure.status
        return Observation("satisfied" if satisfied else "unsatisfied", facts, read.digest())


class _Read:
    """The requests of one observation, and every response body they returned."""

    def __init__(self, client: httpx.AsyncClient) -> None:
        self._client = client
        self._bodies: list[Any] = []

    def digest(self) -> str:
        canonical = json.dumps(self._bodies, sort_keys=True, separators=(",", ":"))
        return hashlib.sha256(canonical.encode()).hexdigest()

    async def get(self, path: str, params: dict[str, int] | None = None) -> tuple[Any, bool]:
        """Return the body and whether GitHub says another page follows."""
        response = await self._send(self._client.get(path, params=params))
        return self._json(response), "next" in response.links

    async def get_pages(self, path: str, key: str | None = None) -> list[Any]:
        # Pages are requested by number from the fixed base URL; a Link header only says whether
        # another page exists, so the token is never sent to a URL taken from a response.
        items: list[Any] = []
        total: object = None
        for page in range(1, MAX_PAGES + 1):
            body, more = await self.get(path, {"per_page": PAGE_SIZE, "page": page})
            if key is not None:
                body, total = _field(body, key), _field(body, "total_count")
            items.extend(_list(body))
            if not more:
                if key is not None and total != len(items):
                    raise _ReadFailure("incomplete_pages")
                return items
        raise _ReadFailure("too_many_pages")

    async def graphql(self, query: str, variables: dict[str, Any]) -> dict[str, Any]:
        response = await self._send(
            self._client.post("/graphql", json={"query": query, "variables": variables})
        )
        body = _dict(self._json(response))
        errors = body.get("errors")
        if errors:
            limited = response.headers.get("x-ratelimit-remaining") == "0" or any(
                isinstance(error, dict) and error.get("type") == "RATE_LIMITED"
                for error in _list(errors)
            )
            raise _ReadFailure("rate_limited" if limited else "graphql_error")
        return _dict(body.get("data"))

    async def _send(self, sending: Awaitable[httpx.Response]) -> httpx.Response:
        try:
            response = await sending
        except httpx.HTTPError:
            raise _ReadFailure("transport_error") from None
        status = response.status_code
        if status == 200:
            return response
        headers = response.headers
        if status in (403, 429) and (
            headers.get("x-ratelimit-remaining") == "0" or "retry-after" in headers
        ):
            raise _ReadFailure("rate_limited", status)
        if status in (401, 403):
            raise _ReadFailure("permission_denied", status)
        if status == 404:
            raise _ReadFailure("not_found", status)
        raise _ReadFailure("http_error", status)

    def _json(self, response: httpx.Response) -> Any:
        try:
            body = response.json()
        except ValueError:
            raise _ReadFailure("malformed_response") from None
        self._bodies.append(body)
        return body


def _dict(value: object) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise _ReadFailure("malformed_response")
    return value


def _list(value: object) -> list[Any]:
    if not isinstance(value, list):
        raise _ReadFailure("malformed_response")
    return value


def _field(value: object, key: str) -> Any:
    body = _dict(value)
    if key not in body:
        raise _ReadFailure("malformed_response")
    return body[key]


def _text(value: object) -> str:
    if not isinstance(value, str):
        raise _ReadFailure("malformed_response")
    return value


def _app(value: object) -> int | None:
    """An app id that a check must come from, or None for any app (GitHub's -1 also means any)."""
    if value is None or value == -1:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise _ReadFailure("malformed_response")
    return value


def _names(names: set[str]) -> list[str]:
    return sorted(names)[:MAX_NAMES]


Judgement = tuple[bool, dict[str, Any]]


async def _unresolved_reviews(read: _Read, owner: str, name: str, number: int) -> Judgement:
    resolved: list[bool] = []
    after: str | None = None
    for _ in range(MAX_PAGES):
        data = await read.graphql(
            THREADS_QUERY, {"owner": owner, "name": name, "number": number, "after": after}
        )
        repository = data.get("repository")
        pull = repository.get("pullRequest") if isinstance(repository, dict) else None
        if pull is None:
            raise _ReadFailure("not_found")
        threads = _field(pull, "reviewThreads")
        for node in _list(_field(threads, "nodes")):
            is_resolved = _field(node, "isResolved")
            if not isinstance(is_resolved, bool):
                raise _ReadFailure("malformed_response")
            resolved.append(is_resolved)
        page = _field(threads, "pageInfo")
        if _field(page, "hasNextPage") is not True:
            if _field(threads, "totalCount") != len(resolved):
                raise _ReadFailure("incomplete_pages")
            break
        after = _text(_field(page, "endCursor"))
    else:
        raise _ReadFailure("too_many_pages")

    # Reviewer key -> (login, state). Deleted users come back as null, so each such review is
    # its own reviewer rather than sharing one "ghost" whose approval clears another's request.
    latest: dict[object, tuple[str, str]] = {}
    reviews = await read.get_pages(f"/repos/{owner}/{name}/pulls/{number}/reviews")
    for review in reviews:
        state = _text(_field(review, "state"))
        if state not in REVIEW_STATES:
            raise _ReadFailure("malformed_response")
        user = _field(review, "user")
        if user is None:
            key, login = ("deleted", _field(review, "id")), "ghost"
        else:
            key = login = _text(_field(user, "login"))
        if state in DECIDING_REVIEW_STATES:
            latest[key] = (login, state)
    requesting = [login for login, state in latest.values() if state == "CHANGES_REQUESTED"]
    unresolved = resolved.count(False)
    return unresolved == 0 and not requesting, {
        "threads": len(resolved),
        "unresolved_threads": unresolved,
        "reviews": len(reviews),
        "changes_requested": len(requesting),
        "changes_requested_by": _names(set(requesting)),
    }


async def _required_checks(read: _Read, owner: str, name: str, number: int) -> Judgement:
    repo = f"/repos/{owner}/{name}"
    pull, _ = await read.get(f"{repo}/pulls/{number}")
    head_sha = _text(_field(_field(pull, "head"), "sha"))
    if not _SHA.fullmatch(head_sha):
        raise _ReadFailure("malformed_response")
    base_ref = _text(_field(_field(pull, "base"), "ref"))
    branch_path = quote(base_ref, safe="/")

    # Each required check is (context, app id); None means a result from any source counts.
    required: set[tuple[str, int | None]] = set()
    branch, _ = await read.get(f"{repo}/branches/{branch_path}")
    protected = _field(branch, "protected")
    if not isinstance(protected, bool):
        raise _ReadFailure("malformed_response")
    protection = _dict(branch.get("protection", {}))
    if "required_status_checks" in protection:
        checks = _dict(protection["required_status_checks"])
        required |= {(_text(context), None) for context in _list(checks.get("contexts", []))}
        for check in _list(checks.get("checks", [])):
            required.add((_text(_field(check, "context")), _app(check.get("app_id"))))
    elif protected:
        # The branch is protected but its checks are hidden from this token: fail closed.
        raise _ReadFailure("required_checks_unreadable")
    for rule in await read.get_pages(f"{repo}/rules/branches/{branch_path}"):
        if _field(rule, "type") == "required_status_checks":
            parameters = _field(rule, "parameters")
            for check in _list(_field(parameters, "required_status_checks")):
                required.add((_text(_field(check, "context")), _app(check.get("integration_id"))))

    runs = await read.get_pages(f"{repo}/commits/{head_sha}/check-runs", "check_runs")
    statuses = await read.get_pages(f"{repo}/commits/{head_sha}/status", "statuses")
    results: list[tuple[str, int | None, bool]] = []
    for run in runs:
        app = _dict(run).get("app")
        passed = (
            _field(run, "status") == "completed"
            and _field(run, "conclusion") in PASSING_CONCLUSIONS
        )
        app_id = _app(app.get("id")) if isinstance(app, dict) else None
        results.append((_text(_field(run, "name")), app_id, passed))
    for status in statuses:
        results.append(
            (_text(_field(status, "context")), None, _field(status, "state") == "success")
        )

    not_passed: set[str] = set()
    for context, app_id in required:
        matching = [
            passed
            for result_name, result_app, passed in results
            if result_name == context and (app_id is None or result_app == app_id)
        ]
        if not matching or not all(matching):
            not_passed.add(context)
    return not not_passed, {
        "head_sha": head_sha,
        "base_ref": base_ref,
        "required": len({context for context, _ in required}),
        "not_passed": len(not_passed),
        "not_passed_names": _names(not_passed),
    }


async def _pull_request_state(read: _Read, owner: str, name: str, number: int) -> Judgement:
    pull, _ = await read.get(f"/repos/{owner}/{name}/pulls/{number}")
    merged = _field(pull, "merged")
    state = _text(_field(pull, "state"))
    if not isinstance(merged, bool):
        raise _ReadFailure("malformed_response")
    return merged, {
        "state": state,
        "merged": merged,
        "head_sha": _text(_field(_field(pull, "head"), "sha")),
    }


_JUDGES: dict[str, Callable[[_Read, str, str, int], Awaitable[Judgement]]] = {
    UNRESOLVED_REVIEWS: _unresolved_reviews,
    REQUIRED_CHECKS: _required_checks,
    PULL_REQUEST_STATE: _pull_request_state,
}
