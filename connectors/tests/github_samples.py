"""Hand-written GitHub responses and a fake GitHub for the reader tests.

Nothing here was recorded from GitHub. The shapes follow GitHub's public REST and GraphQL
documentation and keep only the fields the reader uses, plus a few that it must ignore.
Every owner, repository, login and check name is invented.
"""

from __future__ import annotations

import json
from typing import Any
from urllib.parse import parse_qs

import httpx

OWNER = "example-org"
NAME = "widget"
REPOSITORY = f"{OWNER}/{NAME}"
NUMBER = 7
HEAD_SHA = "a" * 40
BASE = "main"
REPO_PATH = f"/repos/{OWNER}/{NAME}"

Page = Any  # a JSON body, or an httpx.Response to return as is


def pull(*, merged: bool = False, state: str = "open") -> dict[str, Any]:
    return {
        "number": NUMBER,
        "state": state,
        "merged": merged,
        "title": "Add the widget",
        "head": {"sha": HEAD_SHA, "ref": "feature/widget"},
        "base": {"sha": "b" * 40, "ref": BASE},
    }


def threads(resolved: list[bool], *, after: str | None = None, total: int | None = None) -> Any:
    return {
        "data": {
            "repository": {
                "pullRequest": {
                    "reviewThreads": {
                        "totalCount": len(resolved) if total is None else total,
                        "pageInfo": {"hasNextPage": after is not None, "endCursor": after},
                        "nodes": [{"isResolved": value} for value in resolved],
                    }
                }
            }
        }
    }


def review(
    login: str | None, state: str, body: str = "Looks fine.", *, id: int = 1
) -> dict[str, Any]:
    return {
        "id": id,
        "user": None if login is None else {"login": login, "type": "User"},
        "state": state,
        "body": body,
        "commit_id": HEAD_SHA,
    }


def branch(contexts: list[str] | None, *, protected: bool = True) -> dict[str, Any]:
    body: dict[str, Any] = {"name": BASE, "protected": protected, "protection": {}}
    if contexts is not None:
        body["protection"] = {
            "enabled": protected,
            "required_status_checks": {
                "enforcement_level": "everyone" if protected else "off",
                "contexts": contexts,
                "checks": [{"context": context, "app_id": None} for context in contexts],
            },
        }
    return body


def ruleset_checks(checks: list[tuple[str, int | None]]) -> dict[str, Any]:
    return {
        "type": "required_status_checks",
        "parameters": {
            "strict_required_status_checks_policy": False,
            "required_status_checks": [
                {"context": context} if app is None else {"context": context, "integration_id": app}
                for context, app in checks
            ],
        },
    }


def check_run(name: str, conclusion: str | None = "success", *, app: int = 15) -> dict[str, Any]:
    return {
        "name": name,
        "head_sha": HEAD_SHA,
        "status": "in_progress" if conclusion is None else "completed",
        "conclusion": conclusion,
        "app": {"id": app, "slug": "example-ci"},
        "output": {"summary": "All good."},
    }


def check_runs(runs: list[dict[str, Any]], *, total: int | None = None) -> dict[str, Any]:
    return {"total_count": len(runs) if total is None else total, "check_runs": runs}


def combined_status(states: dict[str, str], *, total: int | None = None) -> dict[str, Any]:
    statuses = [
        {"context": context, "state": state, "description": "Build finished."}
        for context, state in states.items()
    ]
    total_count = len(statuses) if total is None else total
    return {"state": "success", "sha": HEAD_SHA, "total_count": total_count, "statuses": statuses}


def satisfied_routes() -> dict[str, list[Page]]:
    """Responses under which every evidence type is satisfied."""
    return {
        "/graphql": [threads([True, True])],
        f"{REPO_PATH}/pulls/{NUMBER}": [pull(merged=True, state="closed")],
        f"{REPO_PATH}/pulls/{NUMBER}/reviews": [
            [review("reviewer-one", "CHANGES_REQUESTED"), review("reviewer-one", "APPROVED")]
        ],
        f"{REPO_PATH}/branches/{BASE}": [branch(["build"])],
        f"{REPO_PATH}/rules/branches/{BASE}": [[ruleset_checks([("lint", None)])]],
        f"{REPO_PATH}/commits/{HEAD_SHA}/check-runs": [
            check_runs([check_run("build"), check_run("lint", "skipped")])
        ],
        f"{REPO_PATH}/commits/{HEAD_SHA}/status": [combined_status({"deploy-preview": "success"})],
    }


class FakeGitHub:
    """Serves `routes[path][n]` for REST page n+1, or for the GraphQL request after cursor n."""

    def __init__(self, routes: dict[str, list[Page]]) -> None:
        self.routes = routes
        self.requests: list[httpx.Request] = []

    def transport(self) -> httpx.MockTransport:
        return httpx.MockTransport(self._handle)

    def _handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        pages = self.routes.get(request.url.path)
        if pages is None:
            return httpx.Response(404, json={"message": "Not Found"})
        if request.url.path == "/graphql":
            after = json.loads(request.content)["variables"]["after"]
            index = 0 if after is None else int(after.removeprefix("cursor-"))
        else:
            index = int(parse_qs(request.url.query.decode()).get("page", ["1"])[0]) - 1
        if index >= len(pages):
            return httpx.Response(404, json={"message": "Not Found"})
        page = pages[index]
        if isinstance(page, httpx.Response):
            return page
        headers = {}
        if request.url.path != "/graphql" and index + 1 < len(pages):
            next_url = request.url.copy_merge_params({"page": index + 2})
            headers["link"] = f'<{next_url}>; rel="next"'
        return httpx.Response(200, json=page, headers=headers)
