"""Reconcile physical settings once per mains peer, including after restart."""
import asyncio
import json
from collections import Counter


# Simulate physical configuration changes while the bridge is down. The adapter
# applies this once before its first query response, not to later control writes.
RESTORED_SETTINGS = {90: {14: 0, 16: 0, 101: 1}, 93: {14: 1, 16: 0}, 96: {14: 1, 16: 1}}


def install(state):
    # One missing reply must not kill startup, invent a setting, or provoke a
    # query loop. Later interactive commands can still reach this physical peer.
    (state.parent / "tuya-drop-startup-query").write_text("96")


def finish(root):
    """Call at the end of the phase, after all other control qualification."""
    ledger = root / "unicast.jsonl"
    (root / "tuya-startup-offset").write_text(str(len(ledger.read_text().splitlines())))
    (root / "tuya-query-overrides.json").write_text(json.dumps(RESTORED_SETTINGS))


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.Attribute import ValueDecodeFailure
    from tuya_fixtures import MAINS_DATA
    marker = root / "tuya-startup-offset"
    offset = int(marker.read_text()) if marker.exists() else 0

    def traffic():
        lines = (root / "unicast.jsonl").read_text().splitlines()
        return [row for row in map(json.loads, lines[offset:]) if row["cluster"] == 0xef00]

    async with asyncio.timeout(5):
        while len(traffic()) < 5:
            await asyncio.sleep(0.025)
    # Curtain motors (94, 95) are asked for their position too.
    expected_counts = Counter({90: 1, 93: 1, 94: 1, 95: 1, 96: 1})

    def queries_only_once():
        rows = traffic()
        assert Counter(r["short"] for r in rows) == expected_counts, rows
        assert all(bytes.fromhex(r["zcl"])[::2] == bytes([0x11, 3]) and len(bytes.fromhex(r["zcl"])) == 3 for r in rows), rows

    async def settings():
        # No application reports are injected here. These values must come from
        # the physical read-all responses, not defaults or persisted host state.
        for short, ep, dp in [(90, 141, 14), (90, 142, 101), (90, 143, 16), (93, 144, 14), (93, 145, 16), (96, 146, 14), (96, 147, 16)]:
            for ctrl in controllers:
                attr = C.ModeSelect.Attributes.CurrentMode
                value = (await ctrl.ReadAttribute(node, [(ep, attr)]))[ep][C.ModeSelect][attr]
                if phase == "commission" and short == 96:
                    assert isinstance(value, ValueDecodeFailure), value
                else:
                    expected = RESTORED_SETTINGS[short][dp] if phase == "restore" else MAINS_DATA[short][dp][1]
                    assert value == expected, (short, dp, value, expected)

    queries_only_once()
    await settings()
    config = json.loads((root / "state" / "bench.json").read_text())
    await asyncio.sleep(config["freshness_seconds"] + 0.5)
    await settings()
    queries_only_once()
    print(f"PASS {phase} Tuya startup: one read-all per mains peer, settings restored from physical replies, retained across sample expiry, dropped reply isolated, no sleepy query or periodic retry", flush=True)
