from __future__ import annotations

import json
import tempfile
import threading
import unittest
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from tools.ticket_board.server import (
    TicketBoardError,
    create_server,
    load_feature,
    resolve_feature_dir,
)


def ticket(
    number: int,
    slug: str,
    *,
    blocked_by: list[int] | None = None,
    state: str = "open",
    triage: str = "ready-for-agent",
) -> dict[str, object]:
    return {
        "number": number,
        "slug": slug,
        "title": f"Ticket {number}",
        "whatToBuild": f"Deliver behavior {number}.",
        "blockedBy": blocked_by or [],
        "state": state,
        "triage": triage,
        "acceptanceCriteria": [
            {
                "id": f"{number:02d}-ac-01",
                "text": "Observable behavior passes.",
                "checked": False,
            }
        ],
        "comments": [],
        "evidence": [],
    }


class TicketBoardTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory()
        self.repo = Path(self.temporary_directory.name)
        self.feature = self.repo / ".scratch" / "slice-4"
        self.tickets = self.feature / "tickets"
        self.tickets.mkdir(parents=True)
        (self.feature / "feature.json").write_text(
            json.dumps(
                {
                    "slug": "slice-4",
                    "title": "Slice 4",
                    "summary": "Context and event ingress.",
                }
            ),
            encoding="utf-8",
        )

    def tearDown(self) -> None:
        self.temporary_directory.cleanup()

    def write_ticket(
        self, value: dict[str, object], filename: str | None = None
    ) -> None:
        number = int(value["number"])
        slug = str(value["slug"])
        path = self.tickets / (filename or f"{number:02d}-{slug}.json")
        path.write_text(json.dumps(value), encoding="utf-8")

    def test_loads_valid_graph_and_computes_only_unblocked_ready_frontier(self) -> None:
        self.write_ticket(ticket(1, "foundation"))
        self.write_ticket(ticket(2, "event-lane", blocked_by=[1]))
        self.write_ticket(
            ticket(3, "context-lane", blocked_by=[1], triage="needs-info")
        )

        feature = load_feature(self.feature)

        self.assertEqual([item["number"] for item in feature["tickets"]], [1, 2, 3])
        self.assertEqual(feature["frontier"], [1])

    def test_rejects_missing_blocker_cycle_duplicate_number_and_unknown_label(
        self,
    ) -> None:
        cases = {
            "missing blocker": [ticket(1, "one", blocked_by=[9])],
            "cycle": [
                ticket(1, "one", blocked_by=[2]),
                ticket(2, "two", blocked_by=[1]),
            ],
            "duplicate number": [
                ticket(1, "one"),
                ticket(1, "another"),
            ],
            "unknown label": [ticket(1, "one", triage="ship-it")],
        }

        for label, values in cases.items():
            with self.subTest(label=label):
                for path in self.tickets.glob("*.json"):
                    path.unlink()
                for index, value in enumerate(values):
                    self.write_ticket(value, f"{index + 1:02d}-{value['slug']}.json")
                with self.assertRaises(TicketBoardError):
                    load_feature(self.feature)

    def test_resolve_feature_dir_rejects_paths_outside_repo_scratch(self) -> None:
        resolved = resolve_feature_dir(self.repo, ".scratch/slice-4")
        self.assertEqual(resolved, self.feature.resolve())

        with self.assertRaises(TicketBoardError):
            resolve_feature_dir(self.repo, "../elsewhere")

    def test_api_updates_ticket_atomically_and_recomputes_frontier(self) -> None:
        self.write_ticket(ticket(1, "foundation"))
        self.write_ticket(ticket(2, "next", blocked_by=[1]))
        server = create_server(self.repo, self.feature, port=0)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        port = server.server_address[1]

        claim = Request(
            f"http://127.0.0.1:{port}/api/tickets/1",
            data=json.dumps({"state": "claimed"}).encode(),
            headers={"Content-Type": "application/json"},
            method="PATCH",
        )
        with urlopen(claim) as response:
            claimed = json.load(response)
        self.assertEqual(claimed["frontier"], [])

        update = {
            "state": "resolved",
            "acceptance": {"01-ac-01": True},
            "comment": {"author": "reviewer", "body": "Ready for the next ticket."},
            "evidence": {"kind": "test", "ref": "cargo test", "note": "Passed."},
        }
        request = Request(
            f"http://127.0.0.1:{port}/api/tickets/1",
            data=json.dumps(update).encode(),
            headers={"Content-Type": "application/json"},
            method="PATCH",
        )
        with urlopen(request) as response:
            payload = json.load(response)

        self.assertEqual(payload["frontier"], [2])
        saved = json.loads((self.tickets / "01-foundation.json").read_text())
        self.assertEqual(saved["state"], "resolved")
        self.assertTrue(saved["acceptanceCriteria"][0]["checked"])
        self.assertEqual(saved["comments"][0]["author"], "reviewer")
        self.assertEqual(saved["evidence"][0]["kind"], "test")
        self.assertEqual(list(self.tickets.glob("*.tmp")), [])

    def test_api_rejects_claiming_a_blocked_ticket_and_resolving_incomplete_work(
        self,
    ) -> None:
        self.write_ticket(ticket(1, "foundation"))
        self.write_ticket(ticket(2, "blocked", blocked_by=[1]))
        server = create_server(self.repo, self.feature, port=0)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        port = server.server_address[1]

        def rejected(number: int, update: dict[str, object]) -> int:
            request = Request(
                f"http://127.0.0.1:{port}/api/tickets/{number}",
                data=json.dumps(update).encode(),
                headers={"Content-Type": "application/json"},
                method="PATCH",
            )
            with self.assertRaises(HTTPError) as context:
                urlopen(request)
            status = context.exception.code
            context.exception.close()
            return status

        self.assertEqual(rejected(2, {"state": "claimed"}), 400)

        claim = Request(
            f"http://127.0.0.1:{port}/api/tickets/1",
            data=json.dumps({"state": "claimed"}).encode(),
            headers={"Content-Type": "application/json"},
            method="PATCH",
        )
        with urlopen(claim):
            pass
        self.assertEqual(rejected(1, {"state": "resolved"}), 400)

        feature = load_feature(self.feature)
        self.assertEqual(feature["tickets"][0]["state"], "claimed")
        self.assertEqual(feature["tickets"][1]["state"], "open")

    def test_api_rejects_unknown_updates_without_modifying_ticket(self) -> None:
        self.write_ticket(ticket(1, "foundation"))
        original = (self.tickets / "01-foundation.json").read_text()
        server = create_server(self.repo, self.feature, port=0)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        port = server.server_address[1]

        request = Request(
            f"http://127.0.0.1:{port}/api/tickets/1",
            data=json.dumps({"title": "Injected mutation"}).encode(),
            headers={"Content-Type": "application/json"},
            method="PATCH",
        )
        with self.assertRaises(HTTPError) as context:
            urlopen(request)

        self.assertEqual(context.exception.code, 400)
        context.exception.close()
        self.assertEqual((self.tickets / "01-foundation.json").read_text(), original)

    def test_server_exposes_static_board_without_embedding_ticket_markup(self) -> None:
        malicious = ticket(1, "foundation")
        malicious["title"] = '<img src=x onerror="alert(1)">'
        self.write_ticket(malicious)
        server = create_server(self.repo, self.feature, port=0)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        port = server.server_address[1]

        with urlopen(f"http://127.0.0.1:{port}/") as response:
            html = response.read().decode()
        with urlopen(f"http://127.0.0.1:{port}/app.js") as response:
            script = response.read().decode()

        self.assertIn("Slice 4 execution board", html)
        self.assertNotIn("<img src=x", html)
        self.assertIn("textContent", script)
        self.assertNotIn("innerHTML", script)


if __name__ == "__main__":
    unittest.main()
