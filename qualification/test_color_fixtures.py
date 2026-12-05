"""Fault injection must drop observations without crashing the synthetic device."""
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest

from color_fixtures import attribute, command, physical_attribute


class ColorReadFaultTests(unittest.TestCase):
    def test_missing_read_does_not_prevent_enhanced_hue_actuation(self):
        with TemporaryDirectory() as directory:
            peer = SimpleNamespace(directory=Path(directory), values={})
            fault = peer.directory / "colour-missing-state"
            fault.touch()
            # MoveTo followed by a relative Step both need the device's own
            # hue while the external read is deliberately unavailable.
            self.assertEqual(command(peer, 25, 1, 0x43, bytes([0, 44, 88, 0, 0, 0, 0])), 0)
            self.assertEqual(command(peer, 25, 1, 0x42, bytes([1, 0, 4, 0, 0, 0, 0])), 0)
            self.assertEqual(int.from_bytes(physical_attribute(peer, 25, 1, 0x4000)[1], "little"), 12288)
            self.assertIsNone(attribute(peer, 25, 1, 0x4000))
            self.assertIsNone(attribute(peer, 25, 1, 0))
            self.assertTrue(fault.exists())
            fault.unlink()
            self.assertEqual(attribute(peer, 25, 1, 0), (0x20, bytes([48])))


if __name__ == "__main__":
    unittest.main()
