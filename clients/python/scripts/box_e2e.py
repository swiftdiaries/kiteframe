"""End-to-end check of a deployed kiteframe server through the Python client.

Runs two tool-free workflows on the server's real model and exits non-zero
unless each one completes:
- box_smoke: one task, one outcome.
- box_handoff: two tasks joined by goto, several outcomes, an optional field.

The client cannot read a run's output yet, so read `runs.output` from the
server's database to see the answers.

Usage, from the repository root, where KITEFRAME_TOKEN is a secret from the
server's KITEFRAME_BEARER_BINDINGS:

    KITEFRAME_TOKEN=... PYTHONPATH=clients/python/src uv run --no-project \\
        --python 3.12 --with 'httpx>=0.28,<0.29' --with 'websockets>=16,<17' \\
        python clients/python/scripts/box_e2e.py [url]

The URL defaults to the Amp Box deployment.
"""

import asyncio
import functools
import json
import os
import sys
import time
import uuid

from kiteframe import Kiteframe, SessionPolicy

print = functools.partial(print, flush=True)  # keep output if the script is killed

URL = sys.argv[1] if len(sys.argv) > 1 else "https://kiteframe--swiftdiaries.onamp.dev"
TERMINAL = {"completed", "failed", "cancelled", "outcome_unknown"}

SCENARIOS = [
    (
        "box_smoke",
        {"question": "What is the capital of France?"},
        '''workflow box_smoke(question: string) -> string {
  start answer(question: question)
  limits { steps: 10 model_turns_per_task: 3 parallel_branches: 1 active_execution_seconds: 120 }
}

task answer(question: string) -> string {
  prompt """Answer the question in one short sentence, then finish with done."""
  tools []
  on done(answer: string) { done answer }
}
''',
        ["model.completed_task", "frame.completed"],
    ),
    (
        "box_handoff",
        {"text": "The new release fixed the login bug and everyone is happy."},
        '''workflow box_handoff(text: string) -> string {
  start classify(text: text)
  limits { steps: 20 model_turns_per_task: 3 parallel_branches: 1 active_execution_seconds: 120 }
}

task classify(text: string) -> string {
  prompt """Classify the sentiment of the text. Choose positive or negative."""
  tools []
  on positive(reason: string?) { goto summarize(text: text, label: "positive") }
  on negative(reason: string) { goto summarize(text: text, label: "negative") }
}

task summarize(text: string, label: string) -> string {
  prompt """Write a summary of at most eight words that starts with the label."""
  tools []
  on summarized(summary: string) { done summary }
  on unclear(why: string) { fail "unclear" why }
}
''',
        ["model.completed_task", "frame.goto", "model.completed_task", "frame.completed"],
    ),
]


async def run_scenario(
    client: Kiteframe, name: str, inputs: dict, source: str, expected: list[str]
) -> bool:
    started = time.monotonic()
    published = await client.publish(source)
    print(f"[{name}] published v{published.version} {published.definition_hash[:12]}")
    run = await client.start(name, inputs, idempotency_key=f"box-e2e-{uuid.uuid4()}")
    print(f"[{name}] run {run.id}")
    kinds: list[str] = []
    cursor = 0
    while True:
        page = await client.events(run.id, after=cursor)
        for event in page.events:
            kinds.append(event.kind)
            print(f"  #{event.sequence} {event.kind} {json.dumps(dict(event.metadata))[:200]}")
        cursor = page.cursor
        if run.state in TERMINAL and not page.events:
            break
        run = await client.get(run.id)
        if time.monotonic() - started > 120:
            print(
                f"[{name}] FAIL: still {run.state} after 120s; cancel it so it cannot hold up the Box"
            )
            return False
        await asyncio.sleep(1)
    missing = [
        kind for kind in expected if kind not in kinds or kinds.count(kind) < expected.count(kind)
    ]
    ok = run.state == "completed" and not missing
    verdict = "ok" if ok else f"FAIL (missing events: {missing})"
    print(f"[{name}] final state={run.state} in {time.monotonic() - started:.1f}s: {verdict}")
    return ok


async def main() -> None:
    async with await Kiteframe.connect(
        URL,
        token=os.environ["KITEFRAME_TOKEN"],
        policy=SessionPolicy(version=1, rules=()),
        working_directory="/tmp",
        startup_timeout=20,
    ) as client:
        print(f"connected session={client.session_id} acp=v{client.protocol_version}")
        results = [await run_scenario(client, *scenario) for scenario in SCENARIOS]
    if not all(results):
        raise SystemExit(1)


asyncio.run(main())
