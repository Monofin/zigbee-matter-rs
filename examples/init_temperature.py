"""Create a private starter manifest for an existing Ember network."""
import argparse
import json
import os
from pathlib import Path
import secrets


def setup_pin():
    while True:
        pin = secrets.randbelow(99_999_998) + 1
        if len(set(f"{pin:08d}")) > 1 and pin not in (12345678, 87654321):
            return pin


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    directory = parser.parse_args().directory
    os.umask(0o077)
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if directory.stat().st_mode & 0o077:
        parser.error("use a private directory (mode 0700)")

    manifest = {
        "port": "/dev/zigbee", "baud": 115200, "hardware_flow": False,
        "channel": 20, "pan": 4660, "extended_pan": list(range(1, 9)),
        "sources": [{"ieee": "1122334455660001", "endpoint": 1,
                     "matter_endpoint": 2, "kind": "temperature"}],
        "instance_id": secrets.token_hex(16), "matter_port": 5540,
        "passcode": setup_pin(), "discriminator": secrets.randbelow(4096),
        "freshness_seconds": 3600,
    }
    path = directory / "bench.json"
    try:
        with path.open("x") as stream:
            json.dump(manifest, stream, indent=2)
            stream.write("\n")
    except FileExistsError:
        parser.exit(1, f"Existing manifest preserved: {path}\n")
    print(f"Created {path}. Set the radio, network and sensor values before startup.")


if __name__ == "__main__":
    main()
