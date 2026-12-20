#!/usr/bin/env bash
# Deploys the checked-out commit to this orb as a remote ACP server: a release
# harness built with --locked (as .amp/box.yaml builds it) and
# KITEFRAME_SOURCE_REVISION, a fresh PostgreSQL database, bearer-token auth,
# and TLS terminated upstream by an Amp portal. The model is the checked-in
# fake Responses fixture, so no provider credentials are needed. This deploys
# only to the orb, never to the Box.
#
# Then it smoke-tests the live deployment: /healthz and /readyz locally and
# /readyz through the portal, an unauthenticated request that must be refused,
# and the TypeScript client's remote integration suite over WebSocket.
#
# Usage: deploy.sh   (from the repository root, with a clean worktree)
# Leaves the services `kiteframe-responses` and `kiteframe-harness` running.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
export PATH="$HOME/.cargo/bin:$PATH" # installed by .agents/setup

fail() { echo "deploy: $1" >&2; exit 1; }

if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then
  fail "worktree is not clean; commit first"
fi

sha="$(git rev-parse HEAD)"
export DATABASE_URL="${DATABASE_URL:-postgres://postgres:postgres@127.0.0.1:5432/kiteframe}"
state="$HOME/.cache/kiteframe-ship"
release="$state/releases/$sha"
db=kiteframe_deploy # one database, recreated by every deploy
harness_port=38473
responses_port=38474 # fixed by tests/fixtures/responses_ready.py
mkdir -p "$release"
chmod 700 "$state"

step() { echo; echo "==> $1 ($(date +%T))"; }
listening() { [ -n "$(ss -Hltn "sport = :$1")" ]; }

step "Building the release harness at ${sha:0:12}"
KITEFRAME_SOURCE_REVISION="$sha" cargo build --locked --release --bin kiteframe-harness
# The running service may execute this path; rename over it instead of writing into it.
cp target/release/kiteframe-harness "$release/kiteframe-harness.new"
mv -f "$release/kiteframe-harness.new" "$release/kiteframe-harness"
"$release/kiteframe-harness" --version

step "Stopping the previous deployment"
amp orb service stop kiteframe-harness >/dev/null 2>&1 || true
amp orb service stop kiteframe-responses >/dev/null 2>&1 || true
for port in "$harness_port" "$responses_port"; do # stop returns before the port is released
  for _ in $(seq 1 50); do
    listening "$port" || break
    sleep 0.2
  done
  ! listening "$port" || fail "port $port is still in use after stopping the services"
done

step "Creating a fresh deployment database"
out="$(mktemp)"
python3 tests/ci/isolated_database.py drop --database-url "$DATABASE_URL" --database-name "$db" >/dev/null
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
main_pid="$(systemctl show -p MainPID --value amp-svc-kiteframe-harness)"
[ "$(readlink "/proc/$main_pid/exe")" = "$release/kiteframe-harness" ] ||
  fail "the process serving port $harness_port is not the harness built for ${sha:0:12}"

portal_output="$(amp orb portal "$harness_port" --name kiteframe-harness --title "kiteframe ${sha:0:7}" \
  --description "Remote ACP harness deployed by the ship skill; /readyz reports readiness")"
portal="$(grep -Eo 'https://[^[:space:]]+' <<<"$portal_output" | tail -1 || true)"
[ -n "$portal" ] || fail "amp orb portal printed no URL: $portal_output"

step "Smoke-testing the live deployment"
curl -fsS "$local_url/healthz" >/dev/null || fail "healthz failed"
echo "healthz: ok"
curl -fsS "$local_url/readyz" >/dev/null || fail "readyz failed"
echo "readyz: ok"
status="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$local_url/acp" -H 'content-type: application/json' -d '{}')"
if [ "$status" != 401 ] && [ "$status" != 403 ]; then
  fail "unauthenticated POST /acp returned $status, expected 401 or 403"
fi
echo "unauthenticated /acp: refused ($status)"
curl -fsS "${portal%/}/readyz" >/dev/null || fail "readyz through the portal failed"
echo "portal readyz: ok"

ts_log="$(mktemp)"
(cd clients/typescript && bun install --frozen-lockfile >/dev/null &&
  KITEFRAME_REMOTE_INTEGRATION_URL="ws://127.0.0.1:$harness_port/acp" \
  KITEFRAME_REMOTE_INTEGRATION_TOKEN="$token" \
  bun test 2>&1) | tee "$ts_log"
# The remote test is only defined when its variables are set; prove it ran.
grep -q '(pass) remote client initializes the real harness' "$ts_log" ||
  fail "the TypeScript remote integration test did not run and pass"
rm -f "$ts_log"

# Keep only this release.
find "$state/releases" -mindepth 1 -maxdepth 1 -type d ! -name "$sha" -exec rm -rf {} +

echo
echo "deploy: PASS $sha"
echo "deploy: portal $portal"
