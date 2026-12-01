#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SWARM="$ROOT/target/debug/swarmcraft"
RUNTIME="$ROOT/target/debug/swarmcraft-runtime"
FABRIC_JAR="${SWARMCRAFT_FABRIC_MOD_JAR:-}"
if [[ -z "$FABRIC_JAR" ]]; then
  FABRIC_JAR="$(find "$ROOT/minecraft/fabric/build/libs" -maxdepth 1 -type f -name 'swarmcraft-fabric-*.jar' ! -name '*-sources.jar' | head -n 1)"
fi
[[ -x "$SWARM" && -x "$RUNTIME" ]] || { echo "SwarmCraft debug binaries are missing" >&2; exit 1; }
[[ -f "$FABRIC_JAR" ]] || { echo "built SwarmCraft Fabric bridge is missing" >&2; exit 1; }

JAVA_MAJOR="$(java -XshowSettings:properties -version 2>&1 | awk -F= '/java.specification.version/ {gsub(/[[:space:]]/, "", $2); print $2; exit}')"
[[ "$JAVA_MAJOR" =~ ^[0-9]+$ ]] || { echo "cannot determine Java major" >&2; exit 1; }
(( JAVA_MAJOR >= 25 )) || { echo "Java $JAVA_MAJOR is below shipped minimum 25" >&2; exit 1; }

TMP="$(mktemp -d)"
DATA="$TMP/data"
LAUNCH_LOG="$TMP/launch.log"
CHAOS_LOG="$TMP/chaos.log"
DAEMON_LOG="$TMP/daemon.log"
DAEMON_PID=""
DAEMON_GROUP=""
OLD_GROUP=""
OLD_JAVA_PID=""
EVIDENCE="${SWARMCRAFT_P0_RUNTIME_EVIDENCE:-}"
OBSERVER_PID=""
UNRELATED_PID=""
if [[ -n "$EVIDENCE" ]]; then
  mkdir -m 700 "$EVIDENCE"
  java -version >"$EVIDENCE/java-version.log" 2>&1
  sha256sum "$SWARM" "$RUNTIME" "$FABRIC_JAR" >"$EVIDENCE/binary-sha256.txt"
fi
cleanup() {
  set +e
  # Stop the evidence observer before any teardown signal: cleanup is never
  # evidence of product-enforced exit.
  if [[ -n "$OBSERVER_PID" ]]; then
    kill "$OBSERVER_PID" 2>/dev/null || true
    wait "$OBSERVER_PID" 2>/dev/null || true
  fi
  if [[ -n "$UNRELATED_PID" ]]; then
    # Only the child spawned by this shell; never part of a product kill.
    kill "$UNRELATED_PID" 2>/dev/null || true
    wait "$UNRELATED_PID" 2>/dev/null || true
  fi
  if [[ -n "$EVIDENCE" ]]; then
    for scope in orphan hung; do
      if [[ -f "$EVIDENCE/$scope/identity.json" ]]; then
        python3 scripts/ci-p0/runtime_identity.py signal "$EVIDENCE/$scope/identity.json" CONT 2>/dev/null || true
      fi
    done
    for file in "$LAUNCH_LOG" "$CHAOS_LOG" "$DAEMON_LOG" "$TMP/install.json" "$TMP/verify.json"; do
      [[ ! -f "$file" ]] || cp "$file" "$EVIDENCE/"
    done
    if [[ -n "${RUNTIME_DIR:-}" && -f "$RUNTIME_DIR/logs/latest.log" ]]; then
      cp "$RUNTIME_DIR/logs/latest.log" "$EVIDENCE/latest.log"
    fi
  else
    [[ -n "$OLD_JAVA_PID" ]] && kill -CONT "$OLD_JAVA_PID" 2>/dev/null || true
  fi
  # Teardown affects only the process groups created by this disposable
  # test, after the observer has stopped. Never use cleanup as exit evidence.
  [[ -z "$OLD_GROUP" ]] || kill -KILL -- "-$OLD_GROUP" 2>/dev/null || true
  [[ -z "$DAEMON_GROUP" ]] || kill -KILL -- "-$DAEMON_GROUP" 2>/dev/null || true
  [[ -z "$DAEMON_PID" ]] || wait "$DAEMON_PID" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

phase() {
  "$SWARM" --data-dir "$DATA" world migration-status "$WORLD" --json 2>/dev/null |
    python3 -c 'import json,sys; print(json.load(sys.stdin).get("phase", ""))' 2>/dev/null || true
}
runtime_ready() {
  "$SWARM" --data-dir "$DATA" world migration-status "$WORLD" --json 2>/dev/null |
    python3 -c 'import json,sys; print(str(json.load(sys.stdin).get("runtime_ready", False)).lower())' 2>/dev/null || true
}
wait_phase() {
  local expected="$1" limit="${2:-240}"
  for ((i=0; i<limit; i++)); do
    [[ "$(phase)" == "$expected" ]] && return 0
    sleep 1
  done
  echo "timed out waiting for migration phase $expected; current=$(phase)" >&2
  "$SWARM" --data-dir "$DATA" world migration-status "$WORLD" --json >&2 || true
  return 1
}
wait_pid_dead() {
  local pid="$1" limit="${2:-60}"
  for ((i=0; i<limit*10; i++)); do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.1
  done
  return 1
}
record_java_pid() {
  python3 - "$PROCESS_RECORD" <<'PY'
import json,sys
with open(sys.argv[1], encoding='utf-8') as f:
    value=json.load(f)
pid=value.get('java_pid')
if not isinstance(pid, int) or pid <= 0:
    raise SystemExit('runtime process record has no live java_pid')
print(pid)
PY
}

CREATE_OUT="$($SWARM --data-dir "$DATA" world create \
  --name 'Agent 6 Real Runtime' \
  --minecraft 26.1.2 \
  --fabric-loader 0.19.3 \
  --visibility private)"
WORLD="$(printf '%s\n' "$CREATE_OUT" | awk '/^World ID:/ {print $3; exit}')"
[[ "$WORLD" == scworld:* ]] || { echo "could not parse created world ID" >&2; printf '%s\n' "$CREATE_OUT" >&2; exit 1; }
WORLD_HEX="${WORLD#scworld:}"
PROCESS_RECORD="$DATA/control/$WORLD_HEX/runtime-process.json"
RUNTIME_DIR="$DATA/runtime/$WORLD_HEX"

export SWARMCRAFT_FABRIC_MOD_JAR="$FABRIC_JAR"
"$RUNTIME" --data-dir "$DATA" install "$WORLD" --accept-eula >"$TMP/install.json"
# World creation and runtime acquisition do not grant hosting consent.
# This is an explicit opt-in for the authorized disposable test world.
"$SWARM" --data-dir "$DATA" world hosting set "$WORLD" --heap-mib 512 --json >"$TMP/consent.json"
"$RUNTIME" --data-dir "$DATA" verify "$WORLD" >"$TMP/verify.json"
python3 - "$TMP/verify.json" <<'PY'
import json,sys
value=json.load(open(sys.argv[1], encoding='utf-8'))
assert value['minecraft_version'] == '26.1.2', value
assert tuple(map(int, value['fabric_loader_version'].split('.'))) >= (0,19,3), value
assert value['required_java_major'] >= 25, value
assert value['ready'] is True, value
PY

if [[ -n "$EVIDENCE" ]]; then
  python3 scripts/ci-p0/runtime_inputs.py "$DATA/runtime-components/$WORLD_HEX/runtime-lock.json" "$FABRIC_JAR" >"$EVIDENCE/artifacts.json"
fi
echo "AGENT6_RUNTIME_INSTALL=PASS world=$WORLD java=$JAVA_MAJOR fabric_bridge=$FABRIC_JAR"

# The shipped genesis is a signed quorum-of-one, not an implicit Solo
# world. Use its ordinary daemon-owned launcher and signed wake path.
start_daemon() {
  local log="$1"
  setsid "$SWARM" --data-dir "$DATA" daemon --listen /ip4/127.0.0.1/udp/0/quic-v1 >"$log" 2>&1 &
  DAEMON_PID=$!
  DAEMON_GROUP=$DAEMON_PID
}
wait_live_route() {
  local limit="${1:-240}" raw
  for ((i=0; i<limit; i++)); do
    kill -0 "$DAEMON_PID"
    "$SWARM" --data-dir "$DATA" world game-route-select "$WORLD" >/dev/null 2>&1 || true
    raw="$("$SWARM" --data-dir "$DATA" world game-route-status "$WORLD" --json 2>/dev/null || true)"
    if [[ -n "$raw" ]] && python3 -c 'import json,sys; s=json.load(sys.stdin); assert s["world_id"]==sys.argv[1] and s["state"]=="verified" and all(s[k] is True for k in ("quorum_verified","hosting_consent_verified","server_ready","route_verified"))' "$WORLD" <<<"$raw" 2>/dev/null; then
      [[ -z "$EVIDENCE" ]] || printf '%s\n' "$raw" >"$EVIDENCE/latest-route.json"
      return 0
    fi
    sleep 1
  done
  echo "no freshly verified daemon route" >&2
  return 1
}
start_daemon "$LAUNCH_LOG"
wait_phase ready 300
wait_live_route
[[ "$(runtime_ready)" == "true" ]]
JAVA_PID="$(record_java_pid)"
kill -0 "$JAVA_PID"
grep -q "SwarmCraft lifecycle bridge connected to local controller" "$RUNTIME_DIR/logs/latest.log"
"$SWARM" --data-dir "$DATA" world stop "$WORLD"
wait_phase sleeping 180
[[ ! -e "$PROCESS_RECORD" ]]
echo "AGENT6_SUPPORTED_RUNTIME=PASS world=$WORLD java=$JAVA_MAJOR phase=sleeping"

"$RUNTIME" --data-dir "$DATA" verify "$WORLD" >"$TMP/wake-verify.json"
"$SWARM" --data-dir "$DATA" world wake "$WORLD"
wait_phase ready 300
wait_live_route
OLD_JAVA_PID="$(record_java_pid)"
kill -0 "$OLD_JAVA_PID"
printf 'must-survive-old-java\n' >"$RUNTIME_DIR/agent6-no-reset-sentinel"

# Keep the same old JVM alive through a controller-only crash. Start the
# replacement daemon while the real JVM is deliberately frozen.
if [[ -n "$EVIDENCE" ]]; then
  python3 scripts/ci-p0/runtime_identity.py observe "$PROCESS_RECORD" "$EVIDENCE/orphan" --timeout 90 --fabric-log "$RUNTIME_DIR/logs/latest.log" &
  OBSERVER_PID=$!
  for ((i=0; i<100; i++)); do
    [[ -s "$EVIDENCE/orphan/identity.json" ]] && break
    kill -0 "$OBSERVER_PID"
    sleep 0.1
  done
  [[ -s "$EVIDENCE/orphan/identity.json" ]]
  python3 scripts/ci-p0/runtime_identity.py signal "$EVIDENCE/orphan/identity.json" STOP
else
  kill -STOP "$OLD_JAVA_PID"
fi
OLD_GROUP=$DAEMON_GROUP
kill -KILL "$DAEMON_PID"
wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""
start_daemon "$DAEMON_LOG"
sleep 5
kill -0 "$DAEMON_PID"
kill -0 "$OLD_JAVA_PID"
[[ -f "$PROCESS_RECORD" && -f "$RUNTIME_DIR/agent6-no-reset-sentinel" ]]
[[ "$(record_java_pid)" == "$OLD_JAVA_PID" ]]
if [[ -n "$EVIDENCE" ]]; then
  python3 scripts/ci-p0/runtime_identity.py check "$EVIDENCE/orphan/identity.json" --output "$EVIDENCE/orphan/frozen.json"
  python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))["state"] in ("T","t")' "$EVIDENCE/orphan/frozen.json"
fi
echo "AGENT6_ORPHAN_FENCE=PASS old_java_pid=$OLD_JAVA_PID daemon_pid=$DAEMON_PID sentinel=preserved"

if [[ -n "$EVIDENCE" ]]; then
  python3 scripts/ci-p0/runtime_identity.py stamp "$EVIDENCE/orphan/resume-request.json"
  python3 scripts/ci-p0/runtime_identity.py signal "$EVIDENCE/orphan/identity.json" CONT
  wait "$OBSERVER_PID"
  OBSERVER_PID=""
  [[ -s "$EVIDENCE/orphan/exit.json" ]]
  cp "$EVIDENCE/orphan/fabric.log" "$EVIDENCE/orphan-fabric.log"
  grep -Eq 'SwarmCraft (controller ownership|authority permit) lost:' "$EVIDENCE/orphan-fabric.log"
else
  kill -CONT "$OLD_JAVA_PID"
  wait_pid_dead "$OLD_JAVA_PID" 60
fi
OLD_JAVA_PID=""
# Retain the old group only for teardown on failure, not to produce exit.
OLD_GROUP=""
# Never accept the old daemon's persisted Ready as replacement evidence.
wait_live_route 300
wait_phase ready 60
NEW_JAVA_PID="$(record_java_pid)"
kill -0 "$NEW_JAVA_PID"
[[ ! -f "$RUNTIME_DIR/agent6-no-reset-sentinel" ]]
if [[ -n "$EVIDENCE" ]]; then
  python3 scripts/ci-p0/runtime_identity.py capture "$PROCESS_RECORD" "$EVIDENCE/relaunch.json"
fi
echo "AGENT6_SAFE_RELAUNCH=PASS new_java_pid=$NEW_JAVA_PID daemon_pid=$DAEMON_PID"

# A frozen JVM cannot acknowledge a shutdown barrier. The old process and
# world data must remain fenced; absence of acknowledgement is not a save.
if [[ -n "$EVIDENCE" ]]; then
  pending="$DATA/control/$WORLD_HEX/shutdown-checkpoint-pending.json"
  checkpoint() {
    "$SWARM" --data-dir "$DATA" world status "$WORLD" | grep '^Checkpoint manifest: '
  }
  checkpoint >"$EVIDENCE/hung-before.txt"
  [[ ! -e "$pending" ]]
  python3 scripts/ci-p0/runtime_identity.py observe "$PROCESS_RECORD" "$EVIDENCE/hung" --timeout 120 --fabric-log "$RUNTIME_DIR/logs/latest.log" &
  OBSERVER_PID=$!
  for ((i=0; i<100; i++)); do
    [[ -s "$EVIDENCE/hung/identity.json" ]] && break
    kill -0 "$OBSERVER_PID"
    sleep 0.1
  done
  [[ -s "$EVIDENCE/hung/identity.json" ]]
  OLD_JAVA_PID="$(record_java_pid)"
  sleep 180 &
  UNRELATED_PID=$!
  python3 scripts/ci-p0/runtime_identity.py capture-unrelated "$UNRELATED_PID" "$EVIDENCE/hung/unrelated-before.json"
  python3 scripts/ci-p0/runtime_identity.py signal "$EVIDENCE/hung/identity.json" STOP
  "$SWARM" --data-dir "$DATA" world stop "$WORLD"
  wait_phase blocked 75
  [[ -f "$pending" ]]
  python3 scripts/ci-p0/runtime_identity.py check "$EVIDENCE/hung/identity.json" --output "$EVIDENCE/hung/frozen.json"
  python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))["state"] in ("T","t")' "$EVIDENCE/hung/frozen.json"
  "$SWARM" --data-dir "$DATA" world migration-status "$WORLD" --json >"$EVIDENCE/hung/status.json"
  checkpoint >"$EVIDENCE/hung-after.txt"
  cmp "$EVIDENCE/hung-before.txt" "$EVIDENCE/hung-after.txt"
  [[ "$(runtime_ready)" == "false" ]]
  [[ ! -f "$DATA/worlds/$WORLD_HEX/metadata/sleep.postcard" ]]
  cp "$pending" "$EVIDENCE/hung/pending.json"
  echo "AGENT6_HUNG_SHUTDOWN_FENCE=PASS world=$WORLD"
  # The timeout did not confirm a save. Observe actual exit after resuming,
  # and reject a manufactured canonical checkpoint or signed sleep record.
  python3 scripts/ci-p0/runtime_identity.py stamp "$EVIDENCE/hung/resume-request.json"
  python3 scripts/ci-p0/runtime_identity.py signal "$EVIDENCE/hung/identity.json" CONT
  wait "$OBSERVER_PID"
  OBSERVER_PID=""
  OLD_JAVA_PID=""
  wait_phase blocked 90
  [[ -f "$pending" ]]
  [[ ! -f "$DATA/worlds/$WORLD_HEX/metadata/sleep.postcard" ]]
  checkpoint >"$EVIDENCE/hung-exit-checkpoint.txt"
  cmp "$EVIDENCE/hung-before.txt" "$EVIDENCE/hung-exit-checkpoint.txt"
  python3 scripts/ci-p0/runtime_identity.py check "$EVIDENCE/hung/unrelated-before.json" --output "$EVIDENCE/hung/unrelated-after.json"
  echo "AGENT6_HUNG_SHUTDOWN_UNCONFIRMED_EXIT=PASS world=$WORLD"
else
  "$SWARM" --data-dir "$DATA" world stop "$WORLD"
  wait_phase sleeping 180
fi
kill "$DAEMON_PID" 2>/dev/null || true
wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""
DAEMON_GROUP=""
echo "AGENT6_REAL_RUNTIME_ACCEPTANCE=PASS world=$WORLD"
