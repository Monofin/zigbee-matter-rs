"""Exercise offline migration guards with a copy of the synthetic commissioned state."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

state, image = Path(sys.argv[1]), sys.argv[2]
with tempfile.TemporaryDirectory(prefix="identity-check-") as temporary:
    copy = Path(temporary) / "state"
    # The live-pairing socket left by the stopped bridge is not state.
    shutil.copytree(state, copy, ignore=shutil.ignore_patterns("pairing.sock"))
    os.chmod(copy, 0o700)
    manifest = copy / "bench.json"
    original = json.loads(manifest.read_text())
    ledger = (copy / "endpoint-identities.json").read_bytes()

    def run(flag, expected=None):
        command = ["docker", "run", "--rm", "--network", "none", "--read-only",
                   "--user", f"{os.getuid()}:{os.getgid()}",
                   "-v", f"{copy}:/state" + (":ro" if flag == "--check-restore" else ""), image, flag, "/state"]
        result = subprocess.run(command, capture_output=True, text=True, timeout=20)
        if expected is None:
            assert result.returncode == 0, result.stderr
        else:
            assert result.returncode != 0 and expected in result.stderr, result.stderr

    run("--check-config")
    run("--check-restore")
    # The validator takes only a shared lock and cannot open a serial device.
    # A damaged or misfiled credential must never turn into a fresh empty node.
    manifest.write_text(json.dumps(dict(original, port="/dev/does-not-exist")))
    run("--check-restore")
    identities = copy / "endpoint-identities.json"
    partial = json.loads(ledger)
    del partial["endpoints"]["2"]
    identities.write_text(json.dumps(partial))
    run("--check-restore", "missing an active endpoint identity")
    identities.write_bytes(ledger)
    zones = copy / "ias-zones.json"
    original_zones = zones.read_bytes()
    damaged = json.loads(original_zones)
    damaged["scope"]["extended_pan"] = [1] * 8
    zones.write_text(json.dumps(damaged))
    run("--check-restore", "IAS backup belongs to another network")
    zones.write_bytes(original_zones)
    fabric = copy / "fabrics" / "k_0002"
    saved = fabric.read_bytes()
    fabric.write_bytes(b"truncated")
    run("--check-restore", "Error")
    assert fabric.read_bytes() == b"truncated"
    fabric.write_bytes((fabric.parent / "k_0001").read_bytes())
    run("--check-restore", "Error")
    fabric.write_bytes(saved)
    run("--check-restore")
    # All startup decoders run over a read-only mount, including scene owner
    # reconciliation. A syntactically valid fabric alone cannot qualify a copy.
    # Basic settings, UTC floor, time source, fan settings, scene ownership, label page zero,
    # then endpoint 20's scene partition in this fixture's collision-free map.
    for name in ("k_0100", "k_0105", "k_0106", "k_1002", "k_1004", "k_1100", "k_2114"):
        path = copy / "fabrics" / name
        content = path.read_bytes() if path.exists() else None
        path.write_bytes(b"truncated")
        run("--check-restore", "Error")
        assert path.read_bytes() == b"truncated"
        if content is None:
            path.unlink()
        else:
            path.write_bytes(content)
    run("--check-restore")
    changed = dict(original, sensor_ieee="112233445566ffff")
    manifest.write_text(json.dumps(changed))
    run("--check-config", "Matter endpoint 2 belongs to another physical device")
    assert (copy / "endpoint-identities.json").read_bytes() == ledger
    changed = dict(original, instance_id="f" * 32)
    manifest.write_text(json.dumps(changed))
    run("--check-config", "instance identity differs")
    manifest.write_text(json.dumps(dict(original, port="/dev/does-not-exist")))
    (copy / "endpoint-identities.json").unlink()
    run("--check-config", "existing Matter state has no endpoint ledger")
    run("--adopt-identity")
    run("--check-config")
    print("PASS offline identity guard: reassignment and identity change rejected, legacy adoption works without radio", flush=True)
