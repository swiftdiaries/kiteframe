# Issue tracker: local HTML board

Kiteframe uses a local browser board backed by structured JSON ticket records.
The records are authoritative; rendered HTML is only a view. Live execution
state remains under `.scratch/` and is not committed.

## Layout

Each effort has one directory:

```text
.scratch/<feature-slug>/
├── feature.json
└── tickets/
    ├── 01-<ticket-slug>.json
    └── 02-<ticket-slug>.json
```

`feature.json` contains the effort title, summary, and optional dependency-lane
presentation. Each ticket file contains its number, slug, title, end-to-end
behavior, blocking ticket numbers, lifecycle state, triage label, acceptance
criteria, comments, and verification evidence.

## Ticket lifecycle

- `open`: not currently owned; eligible for the frontier when ready and
  unblocked.
- `claimed`: an agent or human is working on it.
- `resolved`: its acceptance criteria and evidence are complete.

The executable frontier contains only `open` tickets labeled
`ready-for-agent` whose blockers are all `resolved`. Claim a frontier ticket
before implementation. Resolve it only after its acceptance evidence is
recorded.

## Agent operations

- **Publish:** create one JSON file per ticket in dependency order and set its
  triage label to `ready-for-agent`.
- **Fetch:** read `feature.json`, then the referenced ticket record and every
  blocker record.
- **Claim:** atomically change the ticket lifecycle from `open` to `claimed`.
- **Update:** check acceptance criteria and append comments or evidence; never
  rewrite prior comments or evidence.
- **Resolve:** set lifecycle to `resolved` only when all required behavior is
  implemented and verified.
- **Recompute frontier:** validate the complete graph after every update. A
  missing blocker, duplicate number, unknown label, or cycle is invalid.

Agents may edit JSON directly. Humans should use the browser board so updates
are validated and written atomically.

## Open and validate the board

From the repository root:

```bash
uv run --python 3.11 --no-project -m tools.ticket_board validate .scratch/<feature-slug>
uv run --python 3.11 --no-project -m tools.ticket_board serve .scratch/<feature-slug>
```

`--no-project` keeps this dependency-free utility isolated from any Python
project discovered above the repository. No virtual environment or package
installation step is required. The explicit Python version avoids inheriting an
older system interpreter; `uv` can provision Python 3.11 if it is unavailable.

The server binds only to `127.0.0.1` and prints its local URL. It exposes the
ticket graph plus validated updates for lifecycle, triage, acceptance checks,
comments, and evidence. Ticket text is rendered as text, never executable
markup.

## Safety

- A feature path must resolve beneath this repository's `.scratch/` directory.
- Ticket updates use a same-directory temporary file and atomic replacement.
- The browser API cannot change ticket identity, title, behavior, or blockers.
- The board is local-only and must not be deployed or exposed on another
  network interface.
