#!/usr/bin/env bash
# Deploys the checked-out commit to this orb as a remote ACP server, the way
# a production deployment runs it: a release harness built with
# KITEFRAME_SOURCE_REVISION, a fresh PostgreSQL database, bearer-token auth,
# and TLS terminated upstream by an Amp portal. The model is the checked-in
# fake Responses fixture, so no provider credentials are needed.
#
# Then it smoke-tests the live deployment: /healthz and /readyz through the
# portal, an unauthenticated request that must be refused, and the TypeScript
# client's remote integration suite over WebSocket.
#
# Usage: deploy.sh   (from the repository root, with a clean worktree)
# Leaves the services `kiteframe-responses` and `kiteframe-harness` running.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
export PATH="$HOME/.cargo/bin:$PATH" # installed by .agents/setup

if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then
  echo "deploy: worktree is not clean; commit first" >&2
  exit 1
fi

sha="$(git rev-parse HEAD)"
export DATABASE_URL="${DATABASE_URL:-postgres://postgres:postgres@127.0.0.1:5432/kiteframe}"
state="$HOME/.cache/kiteframe-ship"
release="$state/releases/$sha"
harness_port=38473
responses_port=38474 # fixed by tests/fixtures/responses_ready.py
mkdir -p "$release"
chmod 700 "$state"

step() { echo; echo "==> $1 ($(date +%T))"; }

step "Building the release harness at ${sha:0:12}"
KITEFRAME_SOURCE_REVISION="$sha" cargo build --release --bin kiteframe-harness
cp target/release/kiteframe-harness "$release/kiteframe-harness"
"$release/kiteframe-harness" --version

step "Creating a fresh deployment database"
db="kiteframe_deploy_${sha:0:12}"
out="$(mktemp)"
python3 tests/ci/isolated_database.py drop --database-url "$DATABASE_URL" --database-name "$db" >/dev/null 2>&1 || true
python3 tests/ci/isolated_database.py create --database-url "$DATABASE_URL" --database-name "$db" --github-output "$out" >/dev/null
db_url="$(sed -n 's/^database_url=//p' "$out")"
rm -f "$out"

token="$(openssl rand -hex 24)"
umask 077
# The service sources this file with bash, so %q escapes every value.
printf '%s=%q\n' \
  KITEFRAME_DATABASE_URL "$db_url" \
  KITEFRAME_BIND "127.0.0.1:$harness_port" \
  KITEFRAME_TLS_TERMINATED true \
  KITEFRAME_BEARER_BINDINGS "[{\"secret\":\"$token\",\"principal\":\"ship-smoke\"}]" \
  KITEFRAME_RESPONSES_BASE_URL "http://127.0.0.1:$responses_port/v1" \
  KITEFRAME_RESPONSES_API_KEY fake-responses-key \
  KITEFRAME_RESPONSES_MODEL test-model >"$release/env"
umask 022

step "Starting services"
amp orb service stop kiteframe-harness >/dev/null 2>&1 || true
amp orb service stop kiteframe-responses >/dev/null 2>&1 || true
for port in "$harness_port" "$responses_port"; do # stop returns before the port is released
  for _ in $(seq 1 50); do
    ss -ltn "sport = :$port" | grep -q LISTEN || break
    sleep 0.2
  done
done
amp orb service start kiteframe-responses --port "$responses_port" \
  --command "exec python3 $PWD/tests/fixtures/responses_ready.py"
# No --portal here: it waits for the port forever when the harness crashes.
amp orb service start kiteframe-harness --port "$harness_port" \
  --command "set -a; . '$release/env'; set +a; exec '$release/kiteframe-harness'"

local_url="http://127.0.0.1:$harness_port"
ready=""
for _ in $(seq 1 150); do
  if curl -fsS "$local_url/readyz" >/dev/null 2>&1; then ready=1; break; fi
  sleep 0.2
done
if [ -z "$ready" ]; then
  echo "deploy: harness not ready after 30s; its log follows" >&2
  amp orb service logs kiteframe-harness 2>&1 | tail -20 >&2
  exit 1
fi

portal="$(amp orb portal "$harness_port" --name kiteframe-harness --title "kiteframe ${sha:0:7}" \
  --description "Remote ACP harness deployed by the ship skill; /readyz reports readiness" |
  grep -Eo 'https://[^[:space:]]+' | tail -1)"

step "Smoke-testing the live deployment"
curl -fsS "$local_url/healthz" >/dev/null && echo "healthz: ok"
curl -fsS "$local_url/readyz" >/dev/null && echo "readyz: ok"
status="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$local_url/acp" -H 'content-type: application/json' -d '{}')"
if [ "$status" != 401 ] && [ "$status" != 403 ]; then
  echo "deploy: unauthenticated POST /acp returned $status, expected 401 or 403" >&2
  exit 1
fi
echo "unauthenticated /acp: refused ($status)"

curl -fsS "${portal%/}/readyz" >/dev/null && echo "portal readyz: ok"

(cd clients/typescript && bun install --frozen-lockfile >/dev/null &&
  KITEFRAME_REMOTE_INTEGRATION_URL="ws://127.0.0.1:$harness_port/acp" \
  KITEFRAME_REMOTE_INTEGRATION_TOKEN="$token" \
  bun test)

echo
echo "deploy: PASS $sha"
echo "deploy: portal $portal"
