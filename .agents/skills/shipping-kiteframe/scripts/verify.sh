#!/usr/bin/env bash
# Runs CI's Rust job on this orb against the checked-out commit: formatting,
# lint, the full test suite, the Slice 4 release gate, and the Python and
# TypeScript clients against the compiled harness, and the connectors' lint,
# type check and tests. Every database-backed step
# gets its own isolated PostgreSQL 16 database, dropped on exit.
#
# Usage: verify.sh   (from the repository root, with a clean worktree)
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
export PATH="$HOME/.cargo/bin:$PATH" # installed by .agents/setup

if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then
  echo "verify: worktree is not clean; commit first so KITEFRAME_SOURCE_REVISION names this exact tree" >&2
  exit 1
fi

KITEFRAME_SOURCE_REVISION="$(git rev-parse HEAD)"
export KITEFRAME_SOURCE_REVISION
export DATABASE_URL="${DATABASE_URL:-postgres://postgres:postgres@127.0.0.1:5432/kiteframe}"
run_id="$(date +%s)_$$"
created=()

step() { echo; echo "==> $1 ($(date +%T))"; }

isolated_db() { # name -> sets ISOLATED_URL and ISOLATED_TOKEN
  local name="kiteframe_ship_${1}_${run_id}" out
  out="$(mktemp)"
  python3 tests/ci/isolated_database.py create \
    --database-url "$DATABASE_URL" --database-name "$name" --github-output "$out" >/dev/null
  created+=("$name")
  ISOLATED_URL="$(sed -n 's/^database_url=//p' "$out")"
  ISOLATED_TOKEN="$(sed -n 's/^isolation_token=//p' "$out")"
  rm -f "$out"
}

cleanup() {
  for name in "${created[@]}"; do
    python3 tests/ci/isolated_database.py drop --database-url "$DATABASE_URL" --database-name "$name" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

echo "verify: $(git log -1 --format='%h %s')"

step "cargo fmt"
cargo fmt --all --check

step "cargo clippy"
cargo clippy --locked --all-targets --all-features -- -D warnings

step "cargo test (all targets, serial like CI)"
# CI gives the suite a brand-new database; a persistent one keeps applied
# migrations across runs and fails strict migration checks.
isolated_db rust
DATABASE_URL="$ISOLATED_URL" cargo test --locked --all-targets --all-features -- --test-threads=1

step "cargo check without default features (testing guide)"
cargo check --locked --no-default-features --lib --bin kiteframe-harness

step "isolated database helper"
python3 tests/ci/test_isolated_database.py

step "Slice 4 cumulative release gate"
isolated_db slice4
DATABASE_URL="$ISOLATED_URL" KITEFRAME_ISOLATED_DATABASE_TOKEN="$ISOLATED_TOKEN" \
  cargo test --all-features --test slice4_release_gate slice4_cumulative_release_gate -- --ignored --exact --test-threads=1

step "Python client against the compiled harness"
cargo build --locked --bin kiteframe-harness
export KITEFRAME_HARNESS_PATH="$PWD/target/debug/kiteframe-harness"
isolated_db python
py_log="$(mktemp)"
KITEFRAME_INTEGRATION_DATABASE_URL="$ISOLATED_URL" uv run --project clients/python pytest -v -rs clients/python/tests | tee "$py_log"
# Live tests fail rather than skip without their inputs; still prove one ran and passed.
grep -q 'test_live_harness.py::test_a_started_watch_pr_sleeps_and_reads_back_typed PASSED' "$py_log" ||
  { echo "verify: the Python live harness test did not run and pass" >&2; exit 1; }
rm -f "$py_log"
(cd clients/python && uv run ruff check src tests scripts && uv run pyright)

step "connectors"
(cd connectors && uv sync --locked && uv run ruff check . && uv run pyright && uv run pytest -q)

step "TypeScript client against the compiled harness"
isolated_db typescript
ts_log="$(mktemp)"
(cd clients/typescript && bun install --frozen-lockfile &&
  KITEFRAME_INTEGRATION_DATABASE_URL="$ISOLATED_URL" bun test 2>&1) | tee "$ts_log"
# The live test is only defined when its variables are set; prove it ran.
grep -q '(pass) local client initializes the real compiled harness' "$ts_log" ||
  { echo "verify: the TypeScript local integration test did not run and pass" >&2; exit 1; }
rm -f "$ts_log"
(cd clients/typescript && bun run typecheck && bun run build)

step "whitespace"
base="$(git merge-base HEAD origin/main)" || { echo "verify: no merge base with origin/main; fetch it (unshallow if needed)" >&2; exit 1; }
git diff --check "$base" HEAD

echo
echo "verify: PASS $KITEFRAME_SOURCE_REVISION"
