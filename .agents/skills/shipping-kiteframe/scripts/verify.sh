#!/usr/bin/env bash
# Runs CI's Rust job on this orb against the checked-out commit: formatting,
# lint, the full test suite, the Slice 4 release gate, and the Python and
# TypeScript clients against the compiled harness. Every database-backed step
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

export KITEFRAME_SOURCE_REVISION="$(git rev-parse HEAD)"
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
cargo clippy --all-targets --all-features -- -D warnings

step "cargo test (all targets, serial like CI)"
cargo test --all-targets --all-features -- --test-threads=1

step "isolated database helper"
python3 tests/ci/test_isolated_database.py

step "Slice 4 cumulative release gate"
isolated_db slice4
DATABASE_URL="$ISOLATED_URL" KITEFRAME_ISOLATED_DATABASE_TOKEN="$ISOLATED_TOKEN" \
  cargo test --all-features --test slice4_release_gate slice4_cumulative_release_gate -- --ignored --exact --test-threads=1

step "Python client against the compiled harness"
cargo build --bin kiteframe-harness
export KITEFRAME_HARNESS_PATH="$PWD/target/debug/kiteframe-harness"
isolated_db python
KITEFRAME_INTEGRATION_DATABASE_URL="$ISOLATED_URL" uv run --project clients/python pytest -q clients/python/tests
(cd clients/python && uv run ruff check src tests scripts && uv run pyright)

step "TypeScript client against the compiled harness"
isolated_db typescript
(cd clients/typescript && bun install --frozen-lockfile &&
  KITEFRAME_INTEGRATION_DATABASE_URL="$ISOLATED_URL" bun test &&
  bun run typecheck && bun run build)

step "whitespace"
git diff --check "$(git merge-base HEAD origin/main)" HEAD

echo
echo "verify: PASS $KITEFRAME_SOURCE_REVISION"
