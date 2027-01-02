"""Exercise operator approval and a real multi-block OTA exchange on the isolated PTY.
Run on Linux with BRIDGE_IMAGE set to the candidate container. No RF hardware.
"""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time

from runtime_fixtures import install

SUITE = Path(__file__).resolve().parent
IEEE = "1122334455660014"
KEY = struct.pack("<HHI", 0x1234, 1, 7)
QUERY = bytes.fromhex("0134120100020000000300")


def make_image():
    body = bytes(range(127))
    header = struct.pack("<IHHHHHIH32sIHH", 0x0BEEF11E, 0x100, 60, 4,
                         0x1234, 1, 7, 2, b"qualification", len(body) + 66, 3, 5)
    return header + struct.pack("<HI", 0, len(body)) + body


def run(root, image):
    state = root / "state"
    install(state)
    payload = make_image()
    (state / "test.ota").write_bytes(payload)
    catalogue = dict(images=[dict(id="fixture", file="test.ota",
                                  source="https://example.invalid/publisher/test.ota",
                                  sha256=hashlib.sha256(payload).hexdigest())])
    (state / "images.json").write_text(json.dumps(catalogue))
    config = json.loads((state / "bench.json").read_text())
    config["ota_catalogue"] = "images.json"
    (state / "bench.json").write_text(json.dumps(config))
    common = ["--user", f"{os.getuid()}:{os.getgid()}", "--read-only", "--cap-drop", "ALL",
              "-v", f"{state}:/state"]

    def docker(*args, check=True):
        return subprocess.run(["docker", *args], check=check, capture_output=True, text=True, timeout=40)

    def admin(*args, check=True):
        return docker("run", "--rm", "--pull=never", "--network", "none", *common,
                      image, *args, "/state", check=check)

    def until(probe, label, seconds=10):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            value = probe()
            if value:
                return value
            time.sleep(.025)
        raise AssertionError(label)

    seq = 0

    def request(short, command, data):
        nonlocal seq
        seq += 1
        trace = root / "unicast.jsonl"
        offset = trace.stat().st_size if trace.exists() else 0
        frame = bytes([0x11, seq, command]) + data
        (root / "reports").write_text(f"zcl {short} 25 {frame.hex()}\n")

        def response():
            if trace.exists():
                with trace.open() as packets:
                    packets.seek(offset)
                    for line in packets:
                        if not line.endswith("\n"):
                            break
                        row = json.loads(line)
                        wire = bytes.fromhex(row["zcl"])
                        if row["short"] == short and row["cluster"] == 25 and wire[1] == seq:
                            return wire
        return until(response, f"timeout on command {command} for {short}")

    def block(offset, size=23):
        return bytes([0]) + KEY + struct.pack("<IB", offset, size)

    def data(offset):
        wire = request(20, 3, block(offset))
        expected = payload[offset:offset + 23]
        assert wire[2:] == bytes([5, 0]) + KEY + struct.pack("<IB", offset, len(expected)) + expected
        return wire[17:]

    with contextlib.ExitStack() as cleanup:
        admin("--ota-schedule", IEEE, "fixture", "3600")
        peer = subprocess.Popen([sys.executable, str(SUITE / "ember_pty.py"), str(root)])
        def terminate():
            peer.terminate()
            peer.wait(timeout=5)
        cleanup.callback(terminate)
        until(lambda: (root / "reports").is_fifo(), "fixture did not open")
        net = root.name
        docker("network", "create", "--internal", "--ipv6", net)
        cleanup.callback(docker, "network", "rm", net)
        container = docker("run", "-d", "--pull=never", "--network", net, *common,
                           "--device-cgroup-rule", "c 136:* rw",
                           "-v", f"{(root / 'tty').read_text()}:/dev/zigbee", image).stdout.strip()
        cleanup.callback(docker, "rm", "-f", container)
        def ready():
            started = docker("inspect", "-f", "{{.State.StartedAt}}", container).stdout.strip()
            return "Verified EZSP" in docker("logs", "--since", started, container).stderr
        def restart():
            docker("restart", "-t", "5", container)
            until(ready, "coordinator failed to resume")

        def serving():
            # A bridge that exits leaves its state unlocked, and every later
            # step fails for that alone: show why it exited instead.
            log = docker("logs", container)
            running = docker("inspect", "-f", "{{.State.Running}}", container).stdout.strip()
            assert running == "true", f"bridge exited:\n{log.stdout}{log.stderr}"
            return "Matter endpoints (bridge -> node)" in log.stdout + log.stderr

        until(ready, "coordinator failed to start")
        until(serving, "Matter failed to start")
        assert admin("--ota-cancel", IEEE, check=False).returncode != 0
        assert request(21, 1, QUERY)[2:] == bytes.fromhex("0298")
        assert request(20, 1, QUERY[:-2] + bytes.fromhex("0600"))[2:] == bytes.fromhex("0298")
        assert request(20, 3, block(0))[2:] == bytes.fromhex("0595")
        offer = bytes([2, 0]) + KEY + struct.pack("<I", len(payload))
        assert request(20, 1, QUERY)[2:] == offer
        assert request(21, 3, block(0))[2:] == bytes.fromhex("0595")
        partial = data(0)
        assert partial == data(0)
        restart()
        assert request(20, 3, block(len(partial)))[2:] == bytes.fromhex("0595")
        assert request(20, 1, QUERY)[2:] == offer
        while len(partial) < len(payload):
            partial += data(len(partial))
        assert partial == payload
        assert request(20, 3, block(len(payload)))[2:] == bytes.fromhex("0595")
        finish = bytes([7]) + KEY + bytes(8)
        assert request(20, 6, bytes([0]) + KEY)[2:] == finish
        restart()
        assert request(20, 6, bytes([0]) + KEY)[2:] == finish
        assert request(20, 1, QUERY)[2:] == bytes.fromhex("0298")
        docker("stop", "-t", "5", container)
        admin("--ota-cancel", IEEE)
        (state / "test.ota").write_bytes(payload[:-1] + b"!")
        assert admin("--check-config", check=False).returncode != 0
    print(f"PASS OTA: {len(payload)} exact bytes; isolated peer, hardware and grant checks, repeat block, "
          "restart from offset, final receipt after restart, spent grant, checksum rejection")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="ota-trial-", dir=os.environ.get("TRIAL_PARENT")) as name:
        run(Path(name).resolve(), os.environ["BRIDGE_IMAGE"])
