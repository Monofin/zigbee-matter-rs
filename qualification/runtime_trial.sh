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
# RECORD_GOLDEN=1 writes golden-candidate-*.json instead of gating on qualification/golden.
if [ "${RECORD_GOLDEN:-0}" = 1 ]; then : >record-golden; fi
cp -R "$PAA_DIR/." paa/
run_controller() {
    docker run --pull=never --rm --network "container:$(cat container.id)" --cap-drop ALL --security-opt no-new-privileges \
        --user "$(id -u):$(id -g)" --read-only --tmpfs /tmp --tmpfs /run -e HOME="$PWD" \
        -v "$PWD/controller-data:/data" -v /usr:/usr:ro -v "$CONTROLLER_VENV:$CONTROLLER_VENV:ro" \
        -v "$PWD:$PWD" -v "$suite:/suite:ro" -w "$PWD" "${CONTROLLER_BASE:-rust:1.96.0-bookworm}" \
        "$CONTROLLER_VENV/bin/python" /suite/controllers.py "$1" >"$2" 2>&1
}
case "${1:-all}" in
    all) phases="commission restore" ;;
    fabric-storage) phases="commission-only fault-recovered" ;;
    load) phases="commission-only load-only" ;;
    colour) phases="commission-only colour-only" ;;
    meter) phases="commission-only meter-commission meter-restore" ;;
    scale) phases="commission-only scale-only" ;;
    *) echo "usage: runtime_trial.sh [all|fabric-storage|load|colour|meter|scale]" >&2; exit 2 ;;
esac
for phase in $phases; do
    if ! run_controller "$phase" "$phase.log"; then
        docker logs "$(cat container.id)" > bridge.log 2>&1
        echo "Failed in $phase. Private diagnostics in $PWD" >&2
        exit 1
    fi
    grep '^PASS\|^INFO' "$phase.log"
    if [ "$phase" = commission ] || [ "$phase" = commission-only ] || [ "$phase" = meter-commission ]; then
        id=$(cat container.id)
        docker stop --time 15 "$id" >/dev/null
        backup=saved-instance
        if [ "$phase" = meter-commission ]; then backup=saved-instance-meter; fi
        mv state "$backup"
        cp -a "$backup" state
        python3 "$suite/identity_guard.py" "$PWD/state" "$BRIDGE_IMAGE"
        : >state/restored-copy
        docker start "$id" >/dev/null
        # Prove the process is mounted over the restored copy on disk. The
        # original directory remains available for an independent comparison.
        docker exec "$id" test -f /state/restored-copy
        if [ "$phase" != meter-commission ]; then test ! -e "$backup/restored-copy"; fi
        echo "PASS quiescent backup restored into a separate state directory"
    fi
done


case "${1:-all}" in load|colour|meter) exit 0 ;; esac
if [ "${1:-all}" = scale ]; then
    # Names written by a controller must survive a restart at this size.
    docker restart --time 15 "$(cat container.id)" >/dev/null
    run_controller scale-check scale-check.log || { docker logs "$(cat container.id)" > bridge.log 2>&1; echo "Failed in scale-check. Private diagnostics in $PWD" >&2; exit 1; }
    grep '^PASS\|^INFO' scale-check.log
    exit 0
fi

# Exercise both writes made by CommissioningComplete on a real third CASE fabric.
# These paths belong to the disposable instance created at the top of this script.
for key in 0111 0003; do
    pending="$PWD/state/fabrics/k_${key}.pending"
    mkdir "$pending"
    if ! run_controller fault-commission "fault-$key.log"; then
        echo "Commissioning fault test failed for key $key" >&2
        exit 1
    fi
    id=$(cat container.id)
    for attempt in $(seq 1 50); do
        test "$(docker inspect -f '{{.State.Running}}' "$id")" = false && break
        sleep .1
    done
    test "$(docker inspect -f '{{.State.ExitCode}}' "$id")" != 0
    started=$(docker inspect -f '{{.State.StartedAt}}' "$id")
    docker logs --since "$started" "$id" >fault-bridge.log 2>&1
    grep -q 'Matter storage write failed; reopen the saved instance' fault-bridge.log
    test ! -e state/fabrics/k_0003
    rmdir "$pending"
    docker start "$id" >/dev/null
    run_controller fault-recovered "recovered-$key.log"
    grep '^PASS' "recovered-$key.log"
done

# Groups and Scenes share this store. A failed commit retires the runtime, so
# inspect the last durable state from fresh CASE sessions after each rejection.
run_controller storage-prepare storage-prepare.log
for operation in rename remove-group clear-groups remove-scene clear-scenes copy store; do
    chmod 500 state/fabrics
    if ! run_controller "storage-$operation" "$operation.log"; then
        chmod 700 state/fabrics
        echo "Failed to exercise $operation" >&2
        exit 1
    fi
    chmod 700 state/fabrics
    id=$(cat container.id)
    test "$(docker inspect -f '{{.State.ExitCode}}' "$id")" != 0
    started=$(docker inspect -f '{{.State.StartedAt}}' "$id")
    docker logs --since "$started" "$id" >storage-bridge.log 2>&1
    grep -q 'Matter storage write failed; reopen the saved instance' storage-bridge.log
    docker start "$id" >/dev/null
    run_controller storage-check "$operation-recovered.log"
    echo "PASS rejected $operation and recovered original state on both fabrics"
done
