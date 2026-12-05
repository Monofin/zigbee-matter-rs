"""Add synthetic, typed detector interviews to a private PTY qualification instance."""
import json
from pathlib import Path
import sys


def install(state):
    manifest = state / "bench.json"
    config = json.loads(manifest.read_text())
    sources = config["sources"]
    cases = [("contact", 0x0500, 0x15), ("water_leak", 0x0500, 0x2A)]
    cases.extend(({"occupancy": technology}, 0x0406, n) for n, technology in enumerate(
        ("pir", "ultrasonic", "pir_and_ultrasonic", "physical_contact")
    ))
    for endpoint, (kind, cluster, code) in enumerate(cases, 7):
        node = endpoint
        ieee = f"{0x1122334455660000 + node:016x}"
        zone = cluster == 0x0500
        name = f"detector-{endpoint}.jsonl"
        records = [
            dict(event="target", ieee=ieee, short=node, identity_source="announcement"),
            dict(event="active_endpoints", sequence=1, endpoints=[1]),
            dict(event="simple_descriptor", sequence=2, endpoint=1, descriptor=dict(
                profile=260, device=0x0402 if zone else 0x0107, version=0,
                servers=[cluster], clients=[]
            )),
            dict(event="attribute", sequence=3, endpoint=1, cluster=cluster, attribute=1,
                 result="value", data_type=0x31 if zone else 0x30,
                 bytes=list(code.to_bytes(2 if zone else 1, "little"))),
            dict(event="finished"),
        ]
        (state / name).write_text("".join(json.dumps(dict(unix_ms=0, **r)) + "\n" for r in records))
        sources.append(dict(kind=kind, endpoint=1, matter_endpoint=endpoint, ieee=ieee, interview=name))
    manifest.write_text(json.dumps(config))


if __name__ == "__main__":
    install(Path(sys.argv[1]))
