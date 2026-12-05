#!/bin/sh
# Isolated Linux qualification. Requires a native CHIP controller venv and its test PAA.
set -eu
umask 077
: "${BRIDGE_IMAGE:?Set a locally built image tag}"
: "${CONTROLLER_VENV:?Set the absolute path to the native CHIP Python venv}"
: "${PAA_DIR:?Set the absolute path to the test PAA directory}"
suite=$(CDPATH='' cd -- "$(dirname "$0")" && pwd)
trial=$(mktemp -d "${TRIAL_PARENT:-/tmp}/runtime-trial.XXXXXXXX")
cd "$trial"
net=$(basename "$PWD" | tr . -)
echo "Trial directory $trial"
cleanup() {
    if [ -s container.id ]; then docker rm -f "$(cat container.id)" >/dev/null; fi
    if [ -s network.id ]; then docker network rm "$(cat network.id)" >/dev/null; fi
    if [ -n "${fixture_pid:-}" ]; then kill "$fixture_pid" 2>/dev/null || true; fi
}
trap cleanup EXIT
trap 'exit 1' TERM INT
python3 "$suite/runtime_fixtures.py" state
python3 -u "$suite/ember_pty.py" "$PWD" > fixture.log 2>&1 &
fixture_pid=$!
for i in $(seq 1 50); do [ ! -p reports ] || break; sleep .1; done
test -p reports
docker network create --internal --ipv6 "$net" > network.id
docker run --pull=never -d --name "$net" --network "$net" --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user "$(id -u):$(id -g)" --mount "type=bind,src=$PWD/state,dst=/state" \
    --mount "type=bind,src=$(cat tty),dst=/dev/zigbee" --device-cgroup-rule 'c 136:* rw' "$BRIDGE_IMAGE" > container.id
mkdir controller-data paa
cp -R "$PAA_DIR/." paa/
for phase in commission restore; do
    if [ "$phase" = restore ]; then docker restart "$(cat container.id)" >/dev/null; fi
    if ! docker run --pull=never --rm --network "container:$(cat container.id)" --cap-drop ALL --security-opt no-new-privileges \
        --user "$(id -u):$(id -g)" --read-only --tmpfs /tmp --tmpfs /run -e HOME="$PWD" \
        -v "$PWD/controller-data:/data" -v /usr:/usr:ro -v "$CONTROLLER_VENV:$CONTROLLER_VENV:ro" \
        -v "$PWD:$PWD" -v "$suite:/suite:ro" -w "$PWD" "${CONTROLLER_BASE:-rust:1.96.0-bookworm}" \
        "$CONTROLLER_VENV/bin/python" /suite/controllers.py "$phase" >"$phase.log" 2>&1; then
        docker logs "$(cat container.id)" > bridge.log 2>&1
        echo "Failed in $phase. Private diagnostics in $PWD" >&2
        exit 1
    fi
    grep '^PASS' "$phase.log"
    if [ "$phase" = commission ]; then
        python3 "$suite/identity_guard.py" "$PWD/state" "$BRIDGE_IMAGE"
    fi
done
