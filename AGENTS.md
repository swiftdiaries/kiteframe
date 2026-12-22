## Agent skills

### Issue tracker

Issues live in a local HTML board backed by structured ticket records under
`.scratch/<feature-slug>/`. For every tracker validation or server launch, use
the `uv` workflow in `docs/agents/issue-tracker.md`.

### Triage labels

Use the canonical local labels documented in `docs/agents/triage-labels.md`.

### Domain docs

This is a single-context repository with `CONTEXT.md` and system ADRs under
`docs/adr/`. See `docs/agents/domain.md`.

### Rust style

Before writing or reviewing Rust, read `docs/agents/rust-style.md`. It covers
the design rules for this refactor and a review checklist.

### Verifying your work

Run `tools/check` before reporting a change done. It runs fmt, clippy, unit
tests, the `tests/*.rs` files your branch changed, and the checks for any
client you touched, in about 10 seconds once the build is warm. Name the test
targets that cover a `src/` change: `tools/check task_store recovery`.

Run `tools/check full` when the change touches `src/store`, `migrations/`, or
a client, and when `tools/check` says to. It runs everything CI's rust,
python, and typescript jobs run, against isolated PostgreSQL 16 databases.
Don't wait for CI to find out whether your change works.
