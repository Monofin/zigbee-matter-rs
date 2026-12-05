#!/bin/sh
# Consume native qualification evidence in an existing HA image, with no network.
set -eu
: "${1:?Pass a ha-standard-commission.json or ha-standard-restore.json capture}"
suite=$(CDPATH='' cd -- "$(dirname "$0")" && pwd)
evidence=$(CDPATH='' cd -- "$(dirname "$1")" && pwd)
capture=$(basename "$1")
image=${HA_IMAGE:-ghcr.io/home-assistant/home-assistant:2026.11.3}
version=${HA_VERSION:-2026.11.3}
identity=$(docker image inspect "$image" --format '{{.Id}}')
docker run --pull=never --rm --network none --read-only --tmpfs /tmp \
    --user "$(id -u):$(id -g)" --cap-drop ALL --security-opt no-new-privileges \
    -e PYTHONDONTWRITEBYTECODE=1 -e "QUALIFICATION_IMAGE_ID=$identity" \
    --entrypoint python3 -v "$suite:/suite:ro" -v "$evidence:/evidence:ro" \
    "$image" /suite/ha_standard_mappings.py "/evidence/$capture" --expected-version "$version"
