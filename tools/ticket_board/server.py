from __future__ import annotations

import copy
import json
import os
import re
import tempfile
from datetime import UTC, datetime
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlparse


TRIAGE_LABELS = {
    "needs-triage",
    "needs-info",
    "ready-for-agent",
    "ready-for-human",
    "wontfix",
}
LIFECYCLE_STATES = {"open", "claimed", "resolved"}
UPDATE_FIELDS = {"state", "triage", "acceptance", "comment", "evidence"}
TICKET_ROUTE = re.compile(r"^/api/tickets/([1-9][0-9]*)$")
MAX_REQUEST_BYTES = 64 * 1024
STATIC_ROOT = Path(__file__).with_name("static")
STATIC_FILES = {
    "/": ("index.html", "text/html; charset=utf-8"),
    "/app.js": ("app.js", "text/javascript; charset=utf-8"),
    "/styles.css": ("styles.css", "text/css; charset=utf-8"),
}


class TicketBoardError(ValueError):
    """The ticket board contains invalid or unsafe data."""


def resolve_feature_dir(repo_root: Path, feature_path: str | Path) -> Path:
    repo_root = repo_root.resolve()
    scratch_root = (repo_root / ".scratch").resolve()
    candidate = (repo_root / feature_path).resolve()
    if candidate == scratch_root or scratch_root not in candidate.parents:
        raise TicketBoardError(
            "feature directory must be inside the repository .scratch directory"
        )
    return candidate


def _load_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise TicketBoardError(
            f"cannot read valid JSON from {path.name}: {error}"
        ) from error


def _require_text(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise TicketBoardError(f"{field} must be a non-empty string")
    return value


def _validate_ticket(ticket: Any, path: Path) -> dict[str, Any]:
    if not isinstance(ticket, dict):
        raise TicketBoardError(f"{path.name} must contain one JSON object")
    required = {
        "number",
        "slug",
        "title",
        "whatToBuild",
        "blockedBy",
        "state",
        "triage",
        "acceptanceCriteria",
        "comments",
        "evidence",
    }
    if set(ticket) != required:
        raise TicketBoardError(f"{path.name} fields must be exactly {sorted(required)}")

    number = ticket["number"]
    slug = ticket["slug"]
    if not isinstance(number, int) or isinstance(number, bool) or number < 1:
        raise TicketBoardError(f"{path.name} number must be a positive integer")
    if (
        not isinstance(slug, str)
        or re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", slug) is None
    ):
        raise TicketBoardError(f"{path.name} slug is invalid")
    if path.name != f"{number:02d}-{slug}.json":
        raise TicketBoardError(f"{path.name} does not match ticket number and slug")
    _require_text(ticket["title"], "title")
    _require_text(ticket["whatToBuild"], "whatToBuild")

    blockers = ticket["blockedBy"]
    if (
        not isinstance(blockers, list)
        or any(
            not isinstance(item, int) or isinstance(item, bool) or item < 1
            for item in blockers
        )
        or len(blockers) != len(set(blockers))
        or number in blockers
    ):
        raise TicketBoardError(
            f"{path.name} blockedBy must contain unique positive ticket numbers"
        )
    if ticket["state"] not in LIFECYCLE_STATES:
        raise TicketBoardError(f"{path.name} has an unknown lifecycle state")
    if ticket["triage"] not in TRIAGE_LABELS:
        raise TicketBoardError(f"{path.name} has an unknown triage label")

    criteria = ticket["acceptanceCriteria"]
    if not isinstance(criteria, list) or not criteria:
        raise TicketBoardError(f"{path.name} must have acceptance criteria")
    criterion_ids: set[str] = set()
    for criterion in criteria:
        if not isinstance(criterion, dict) or set(criterion) != {
            "id",
            "text",
            "checked",
        }:
            raise TicketBoardError(f"{path.name} has an invalid acceptance criterion")
        criterion_id = _require_text(criterion["id"], "acceptance criterion id")
        _require_text(criterion["text"], "acceptance criterion text")
        if not isinstance(criterion["checked"], bool) or criterion_id in criterion_ids:
            raise TicketBoardError(
                f"{path.name} has an invalid or duplicate acceptance criterion"
            )
        criterion_ids.add(criterion_id)

    for collection_name in ("comments", "evidence"):
        if not isinstance(ticket[collection_name], list):
            raise TicketBoardError(f"{path.name} {collection_name} must be an array")
    return ticket


def _assert_acyclic(tickets_by_number: dict[int, dict[str, Any]]) -> None:
    visiting: set[int] = set()
    visited: set[int] = set()

    def visit(number: int) -> None:
        if number in visiting:
            raise TicketBoardError("ticket blockers contain a cycle")
        if number in visited:
            return
        visiting.add(number)
        for blocker in tickets_by_number[number]["blockedBy"]:
            visit(blocker)
        visiting.remove(number)
        visited.add(number)

    for number in tickets_by_number:
        visit(number)


def load_feature(feature_dir: Path) -> dict[str, Any]:
    feature_dir = feature_dir.resolve()
    feature = _load_json(feature_dir / "feature.json")
    required_feature_fields = {"slug", "title", "summary"}
    optional_feature_fields = {"lanes"}
    if (
        not isinstance(feature, dict)
        or not required_feature_fields <= set(feature)
        or not set(feature) <= required_feature_fields | optional_feature_fields
    ):
        raise TicketBoardError(
            "feature.json must contain slug, title, summary, and optional lanes"
        )
    _require_text(feature["slug"], "feature slug")
    _require_text(feature["title"], "feature title")
    _require_text(feature["summary"], "feature summary")

    tickets_by_number: dict[int, dict[str, Any]] = {}
    ticket_paths: dict[int, Path] = {}
    for path in sorted((feature_dir / "tickets").glob("*.json")):
        ticket = _validate_ticket(_load_json(path), path)
        number = ticket["number"]
        if number in tickets_by_number:
            raise TicketBoardError(f"duplicate ticket number {number}")
        tickets_by_number[number] = ticket
        ticket_paths[number] = path
    if not tickets_by_number:
        raise TicketBoardError("feature must contain at least one ticket")

    numbers = set(tickets_by_number)
    for ticket in tickets_by_number.values():
        missing = set(ticket["blockedBy"]) - numbers
        if missing:
            ticket_number = ticket["number"]
            raise TicketBoardError(
                f"ticket {ticket_number} references missing blockers {sorted(missing)}"
            )
    _assert_acyclic(tickets_by_number)

    if "lanes" in feature:
        lanes = feature["lanes"]
        if not isinstance(lanes, list) or not lanes:
            raise TicketBoardError("feature lanes must be a non-empty array")
        lane_ids: set[str] = set()
        lane_tickets: list[int] = []
        for lane in lanes:
            if not isinstance(lane, dict) or set(lane) != {
                "id",
                "title",
                "description",
                "ticketNumbers",
            }:
                raise TicketBoardError(
                    "each lane must contain id, title, description, and ticketNumbers"
                )
            lane_id = _require_text(lane["id"], "lane id")
            _require_text(lane["title"], "lane title")
            _require_text(lane["description"], "lane description")
            if (
                re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", lane_id) is None
                or lane_id in lane_ids
            ):
                raise TicketBoardError("lane ids must be unique slugs")
            if not isinstance(lane["ticketNumbers"], list) or any(
                not isinstance(number, int) or number not in numbers
                for number in lane["ticketNumbers"]
            ):
                raise TicketBoardError(
                    "lane ticketNumbers must reference existing tickets"
                )
            lane_ids.add(lane_id)
            lane_tickets.extend(lane["ticketNumbers"])
        if sorted(lane_tickets) != sorted(numbers) or len(lane_tickets) != len(
            set(lane_tickets)
        ):
            raise TicketBoardError("lanes must include every ticket exactly once")

    frontier = [
        number
        for number, ticket in sorted(tickets_by_number.items())
        if ticket["state"] == "open"
        and ticket["triage"] == "ready-for-agent"
        and all(
            tickets_by_number[blocker]["state"] == "resolved"
            for blocker in ticket["blockedBy"]
        )
    ]
    return {
        **feature,
        "tickets": [tickets_by_number[number] for number in sorted(tickets_by_number)],
        "frontier": frontier,
        "_paths": ticket_paths,
    }


def _atomic_write_json(path: Path, value: dict[str, Any]) -> None:
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{path.stem}-", suffix=".tmp", dir=path.parent
    )
    temporary_path = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            json.dump(value, handle, indent=2, ensure_ascii=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary_path, path)
    finally:
        temporary_path.unlink(missing_ok=True)


def _timestamp() -> str:
    return datetime.now(UTC).isoformat().replace("+00:00", "Z")


def update_ticket(feature_dir: Path, number: int, update: Any) -> dict[str, Any]:
    if not isinstance(update, dict) or not update or not set(update) <= UPDATE_FIELDS:
        raise TicketBoardError(
            f"update fields must be a non-empty subset of {sorted(UPDATE_FIELDS)}"
        )
    feature = load_feature(feature_dir)
    tickets = {ticket["number"]: ticket for ticket in feature["tickets"]}
    if number not in tickets:
        raise TicketBoardError(f"ticket {number} does not exist")
    ticket = copy.deepcopy(tickets[number])
    original_state = ticket["state"]

    if "state" in update:
        if update["state"] not in LIFECYCLE_STATES:
            raise TicketBoardError("unknown lifecycle state")
        requested_state = update["state"]
        if requested_state != original_state:
            transition = (original_state, requested_state)
            if transition == ("open", "claimed"):
                if number not in feature["frontier"]:
                    raise TicketBoardError("only a frontier ticket can be claimed")
            elif transition == ("claimed", "open"):
                pass
            elif transition != ("claimed", "resolved"):
                transition_label = f"{original_state} -> {requested_state}"
                raise TicketBoardError(
                    f"lifecycle transition {transition_label} is not allowed"
                )
        ticket["state"] = requested_state
    if "triage" in update:
        if update["triage"] not in TRIAGE_LABELS:
            raise TicketBoardError("unknown triage label")
        ticket["triage"] = update["triage"]
    if "acceptance" in update:
        acceptance = update["acceptance"]
        if not isinstance(acceptance, dict) or any(
            not isinstance(value, bool) for value in acceptance.values()
        ):
            raise TicketBoardError("acceptance must map criterion ids to booleans")
        known_ids = {criterion["id"] for criterion in ticket["acceptanceCriteria"]}
        if not set(acceptance) <= known_ids:
            raise TicketBoardError("acceptance update references an unknown criterion")
        for criterion in ticket["acceptanceCriteria"]:
            if criterion["id"] in acceptance:
                criterion["checked"] = acceptance[criterion["id"]]
    if "comment" in update:
        comment = update["comment"]
        if not isinstance(comment, dict) or set(comment) != {"author", "body"}:
            raise TicketBoardError("comment must contain author and body")
        ticket["comments"].append(
            {
                "author": _require_text(comment["author"], "comment author"),
                "body": _require_text(comment["body"], "comment body"),
                "createdAt": _timestamp(),
            }
        )
    if "evidence" in update:
        evidence = update["evidence"]
        if not isinstance(evidence, dict) or set(evidence) != {"kind", "ref", "note"}:
            raise TicketBoardError("evidence must contain kind, ref, and note")
        ticket["evidence"].append(
            {
                "kind": _require_text(evidence["kind"], "evidence kind"),
                "ref": _require_text(evidence["ref"], "evidence ref"),
                "note": _require_text(evidence["note"], "evidence note"),
                "createdAt": _timestamp(),
            }
        )

    if ticket["state"] == "resolved":
        if not all(criterion["checked"] for criterion in ticket["acceptanceCriteria"]):
            raise TicketBoardError(
                "all acceptance criteria must be checked before resolution"
            )
        if not ticket["evidence"]:
            raise TicketBoardError(
                "verification evidence is required before resolution"
            )

    path = feature["_paths"][number]
    _validate_ticket(ticket, path)
    _atomic_write_json(path, ticket)
    return _public_feature(load_feature(feature_dir))


def _public_feature(feature: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in feature.items() if not key.startswith("_")}


class TicketBoardServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(
        self,
        address: tuple[str, int],
        handler: type[BaseHTTPRequestHandler],
        *,
        repo_root: Path,
        feature_dir: Path,
    ):
        super().__init__(address, handler)
        self.repo_root = repo_root
        self.feature_dir = feature_dir


class TicketBoardHandler(BaseHTTPRequestHandler):
    server: TicketBoardServer

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        path = urlparse(self.path).path
        if path == "/api/feature":
            try:
                self._json(
                    HTTPStatus.OK,
                    _public_feature(load_feature(self.server.feature_dir)),
                )
            except TicketBoardError as error:
                self._json(HTTPStatus.BAD_REQUEST, {"error": str(error)})
            return
        if path in STATIC_FILES:
            filename, content_type = STATIC_FILES[path]
            try:
                body = (STATIC_ROOT / filename).read_bytes()
            except OSError:
                self._json(
                    HTTPStatus.INTERNAL_SERVER_ERROR,
                    {"error": "board asset is unavailable"},
                )
                return
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'self'; script-src 'self'; style-src 'self'; "
                "connect-src 'self'; img-src 'none'; object-src 'none'; "
                "base-uri 'none'; frame-ancestors 'none'",
            )
            self.send_header("X-Content-Type-Options", "nosniff")
            self.end_headers()
            self.wfile.write(body)
            return
        self._json(HTTPStatus.NOT_FOUND, {"error": "not found"})

    def do_PATCH(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        match = TICKET_ROUTE.fullmatch(urlparse(self.path).path)
        if match is None:
            self._json(HTTPStatus.NOT_FOUND, {"error": "not found"})
            return
        try:
            payload = self._request_json()
            feature = update_ticket(
                self.server.feature_dir, int(match.group(1)), payload
            )
            self._json(HTTPStatus.OK, feature)
        except TicketBoardError as error:
            self._json(HTTPStatus.BAD_REQUEST, {"error": str(error)})

    def _request_json(self) -> Any:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError as error:
            raise TicketBoardError("invalid Content-Length") from error
        if length < 1 or length > MAX_REQUEST_BYTES:
            raise TicketBoardError("request body size is invalid")
        try:
            return json.loads(self.rfile.read(length))
        except json.JSONDecodeError as error:
            raise TicketBoardError("request body is not valid JSON") from error

    def _json(self, status: HTTPStatus, payload: Any) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        return


def create_server(
    repo_root: Path, feature_dir: Path, *, port: int = 8765
) -> TicketBoardServer:
    return TicketBoardServer(
        ("127.0.0.1", port),
        TicketBoardHandler,
        repo_root=repo_root.resolve(),
        feature_dir=feature_dir.resolve(),
    )
