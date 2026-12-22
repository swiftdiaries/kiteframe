#!/usr/bin/env bash
# Runs `tools/check full` (everything CI's rust, python, and typescript jobs
# run, each database step on its own isolated PostgreSQL 16 database) on the
# checked-out commit, plus a whitespace check against origin/main.
#
# Usage: verify.sh   (from the repository root, with a clean worktree)
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then
  echo "verify: worktree is not clean; commit first so KITEFRAME_SOURCE_REVISION names this exact tree" >&2
  exit 1
fi

KITEFRAME_SOURCE_REVISION="$(git rev-parse HEAD)" tools/check full

echo
echo "==> whitespace ($(date +%T))"
base="$(git merge-base HEAD origin/main)" || { echo "verify: no merge base with origin/main; fetch it (unshallow if needed)" >&2; exit 1; }
git diff --check "$base" HEAD

echo
echo "verify: PASS $(git rev-parse HEAD)"
