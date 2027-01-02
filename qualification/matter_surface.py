"""Canonical Matter surface of a bridge, for byte-for-byte parity checks.

The snapshot is read at the TLV level, so it covers vendor clusters and does not
depend on the controller's generated cluster classes. For every endpoint it keeps
the Descriptor cluster, and for every server cluster its global attributes
(AttributeList, AcceptedCommandList, GeneratedCommandList, EventList, FeatureMap,
ClusterRevision). Attribute values are kept only where they describe what a
device is rather than what it is doing: Basic Information, Bridged Device Basic
Information except Reachable, Identify type, occupancy sensor type, and any
attribute whose generated name marks it as a fixed capability (Min*, Max*,
*Physical*, *Type, *Capabilities, ...). Live values are not read at all.

Random per-run identity (the instance hex) is replaced with a placeholder before
comparison. Copy this file unchanged between repositories; the shared Matter
crate's repository holds the reference copy.
"""
import json
import re
from pathlib import Path

GLOBAL = {0xFFF8, 0xFFF9, 0xFFFA, 0xFFFB, 0xFFFC, 0xFFFD}
DESCRIPTOR = 0x001D
BASIC = 0x0028
BRIDGED = 0x0039
IDENTIFY = 0x0003
OCCUPANCY = 0x0406
# Values that change at runtime on otherwise descriptive clusters.
VOLATILE = {
    (BASIC, 0x0011),  # Reachable
    (BRIDGED, 0x0011),  # Reachable
}
EXPLICIT = {(IDENTIFY, 0x0001), (OCCUPANCY, 0x0001), (OCCUPANCY, 0x0002)}
FIXED_NAME = re.compile(
    r"^(Min|Max|Abs(Min|Max)|NumberOf|Primary\d)|Physical|Capabilit|Tolerance|Accuracy|"
    r"(Type|TypeBitmap|Topology|Modes|SupportedModes|Sequence|Ranges)$"
)


def _attribute_name(cluster, attribute):
    try:
        from chip.clusters.Attribute import _AttributeIndex
    except ImportError:
        return None
    entry = _AttributeIndex.get((cluster, attribute))
    return entry[0].__name__ if entry else None


def gated(cluster, attribute):
    if attribute in GLOBAL or cluster == DESCRIPTOR:
        return True
    if (cluster, attribute) in VOLATILE:
        return False
    if cluster in (BASIC, BRIDGED) or (cluster, attribute) in EXPLICIT:
        return True
    name = _attribute_name(cluster, attribute)
    return bool(name and FIXED_NAME.search(name))


def canonical(value, secrets):
    """TLV-decoded value to JSON-stable form."""
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, int):
        return int(value)
    if isinstance(value, float):
        return repr(float(value))
    if isinstance(value, (bytes, bytearray)):
        return "hex:" + bytes(value).hex()
    if isinstance(value, str):
        for secret in secrets:
            value = value.replace(secret, "<instance>")
        return value
    if isinstance(value, dict):
        return {str(k): canonical(v, secrets) for k, v in sorted(value.items(), key=lambda kv: str(kv[0]))}
    if isinstance(value, (list, tuple)):
        return [canonical(v, secrets) for v in value]
    # ValueDecodeFailure or an IM status: record the kind, not the object address.
    reason = getattr(value, "Reason", None)
    status = getattr(reason, "status", None)
    return f"error:{type(value).__name__}:{status if status is not None else type(reason).__name__}"


# Random values generated once per instance: their presence is part of the
# contract, their bytes are not.
PER_INSTANCE = {(BASIC, 0x0012)}  # root UniqueID


def _order(v):
    return (0, v, "") if isinstance(v, int) and not isinstance(v, bool) else (1, 0, json.dumps(v, sort_keys=True))


def configured(surface):
    """Name bridged endpoints by their configured number.

    The node gives every endpoint a number of its own, in the order they are first
    exposed. The end of a bridged endpoint's UniqueID is its configured one, in hex.
    """
    names = {}
    for ep, clusters in surface.items():
        unique = clusters.get(f"0x{BRIDGED:04x}", {}).get("0x0012")
        if isinstance(unique, str) and (found := re.search(r"-([0-9a-f]+)$", unique)):
            names[ep] = str(int(found[1], 16))
    assert len(set(names.values())) == len(names), names
    out = {}
    for ep, clusters in surface.items():
        parts = clusters.get(f"0x{DESCRIPTOR:04x}", {})
        if isinstance(parts.get("0x0003"), list):
            parts["0x0003"] = [int(names.get(str(p), p)) for p in parts["0x0003"]]
        out[names.get(ep, ep)] = clusters
    assert len(out) == len(surface), "a configured number is also the node's"
    return out


def finish(surface):
    """Normalise a snapshot (idempotent, so it also upgrades older candidate files).

    Lists of structure attributes are sets: they are sorted numerically. Per-instance
    random values are replaced with a placeholder.
    """
    out = {}
    for ep, clusters in surface.items():
        for cl, attrs in clusters.items():
            cluster = int(cl, 16)
            for at, value in attrs.items():
                attribute = int(at, 16)
                if isinstance(value, list) and (attribute in GLOBAL or (cluster == DESCRIPTOR and attribute in (0, 1, 2, 3))):
                    value = sorted(value, key=_order)
                if (cluster, attribute) in PER_INSTANCE and value is not None and not str(value).startswith("error:"):
                    value = "<per-instance>"
                out.setdefault(ep, {}).setdefault(cl, {})[at] = value
    return out


async def _read(ctrl, node, paths):
    from chip.clusters.Attribute import AttributePath
    request = [AttributePath(EndpointId=ep, ClusterId=cl, AttributeId=at) for ep, cl, at in paths]
    return (await ctrl.Read(node, request)).tlvAttributes


async def snapshot(ctrl, node, secrets=()):
    """Return the gated canonical surface keyed endpoint -> cluster -> attribute.

    Only concrete paths are read: wildcard reads would also fetch live values,
    which on a bridge can wait on the physical device.
    """
    secrets = sorted({s for s in secrets if s}, key=len, reverse=True)
    parts = (await _read(ctrl, node, [(0, DESCRIPTOR, 3)]))[0][DESCRIPTOR][3]
    endpoints = [0] + sorted(int(p) for p in parts)
    gate = {}
    for ep in endpoints:
        servers = (await _read(ctrl, node, [(ep, DESCRIPTOR, 1)]))[ep][DESCRIPTOR][1]
        lists = await _read(ctrl, node, [(ep, int(cl), 0xFFFB) for cl in servers])
        paths = []
        for cl in servers:
            listed = lists.get(ep, {}).get(int(cl), {}).get(0xFFFB)
            if not isinstance(listed, list):
                gate.setdefault(f"{ep}", {}).setdefault(f"0x{int(cl):04x}", {})["0xfffb"] = canonical(listed, secrets)
                continue
            paths += [(ep, int(cl), int(at)) for at in listed if gated(int(cl), int(at))]
        data = {}
        for i in range(0, len(paths), 9):  # stay well inside one IM read request
            chunk = await _read(ctrl, node, paths[i:i + 9])
            for cl, attrs in chunk.get(ep, {}).items():
                data.setdefault(cl, {}).update(attrs)
        for _, cl, at in paths:
            value = data.get(cl, {}).get(at, "<absent>")
            gate.setdefault(f"{ep}", {}).setdefault(f"0x{cl:04x}", {})[f"0x{at:04x}"] = canonical(value, secrets)
    return finish(configured(gate))


def dumps(value):
    return json.dumps(value, indent=1, sort_keys=True) + "\n"


async def verify(controllers, node, trial, golden, phase, secrets=()):
    """Write this phase's snapshot to the trial directory and gate it on the golden file.

    With a `record-golden` marker in the trial directory the snapshot is written
    as the new golden candidate instead (the caller copies it into the suite).
    Every given controller (one per fabric) must see the same surface.
    """
    trial, golden = Path(trial), Path(golden)
    first = await snapshot(controllers[0], node, secrets)
    for other in controllers[1:]:
        second = await snapshot(other, node, secrets)
        assert first == second, "Matter surface differs between fabrics"
    (trial / f"matter-surface-{phase}.json").write_text(dumps(first))
    if (trial / "record-golden").exists():
        (trial / f"golden-candidate-{phase}.json").write_text(dumps(first))
        print(f"RECORD Matter surface golden candidate for {phase}: {len(first)} endpoints", flush=True)
        return
    assert golden.is_file(), f"missing golden Matter surface {golden}"
    expected = json.loads(golden.read_text())
    if first != expected:
        diff = sorted(
            f"{ep}/{cl}/{at}"
            for ep in set(first) | set(expected)
            for cl in set(first.get(ep, {})) | set(expected.get(ep, {}))
            for at in set(first.get(ep, {}).get(cl, {})) | set(expected.get(ep, {}).get(cl, {}))
            if first.get(ep, {}).get(cl, {}).get(at, "<absent>") != expected.get(ep, {}).get(cl, {}).get(at, "<absent>")
        )
        raise AssertionError(f"Matter surface differs from {golden.name} at {len(diff)} paths: {diff[:20]}")
    print(f"PASS Matter surface of {len(first)} endpoints matches {golden.name} on {len(controllers)} fabric(s) ({phase})", flush=True)


if __name__ == "__main__":
    import sys
    # python3 matter_surface.py finish FILE... normalises candidate files in place.
    assert sys.argv[1] == "finish"
    for name in sys.argv[2:]:
        path = Path(name)
        path.write_text(dumps(finish(json.loads(path.read_text()))))
