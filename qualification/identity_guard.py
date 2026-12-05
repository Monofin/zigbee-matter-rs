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
    shutil.copytree(state, copy)
    os.chmod(copy, 0o700)
    manifest = copy / "bench.json"
    original = json.loads(manifest.read_text())
    ledger = (copy / "endpoint-identities.json").read_bytes()

    def run(flag, expected=None):
        command = ["docker", "run", "--rm", "--network", "none", "--read-only",
                   "--user", f"{os.getuid()}:{os.getgid()}",
                   "-v", f"{copy}:/state", image, flag, "/state"]
        result = subprocess.run(command, capture_output=True, text=True, timeout=20)
        if expected is None:
            assert result.returncode == 0, result.stderr
        else:
            assert result.returncode != 0 and expected in result.stderr, result.stderr

    run("--check-config")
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
