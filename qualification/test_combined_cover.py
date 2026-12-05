import pathlib
import tempfile
import types
import unittest

import combined_cover_fixtures as cover


class CombinedCoverPeer(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = pathlib.Path(self.scratch.name)
        self.peer = types.SimpleNamespace(directory=self.root, values={})
        cover.store(self.root, lift=31, tilt=67, status=1)

    def test_an_ack_does_not_fabricate_an_arrival(self):
        result = cover.command(self.peer, cover.SHORT, 1, 9, 8, bytes([43]))
        self.assertEqual(len(result), 1)
        self.assertTrue(result[0].endswith(bytes([0x18, 9, 11, 8, 0])))
        self.assertEqual(cover.values(self.root), dict(lift=31, tilt=67, status=3))
        self.assertEqual(cover.attribute(self.peer, cover.SHORT, 1, cover.CLUSTER, 9), (0x20, bytes([67])))

    def test_lost_ack_can_still_have_an_independent_axis_arrival(self):
        (self.root / "combined-cover-response").write_text("arrive-without-ack")
        result = cover.command(self.peer, cover.SHORT, 1, 9, 5, bytes([43]))
        self.assertEqual(len(result), 2)
        self.assertEqual(cover.values(self.root), dict(lift=43, tilt=67, status=1))
        self.assertTrue(all(frame[24 + 2] == 10 for frame in result))

    def test_a_refusal_changes_neither_axis_nor_motion(self):
        (self.root / "combined-cover-response").write_text("refuse")
        result = cover.command(self.peer, cover.SHORT, 1, 9, 0, b"")
        self.assertTrue(result[0].endswith(bytes([0x18, 9, 11, 0, 1])))
        self.assertEqual(cover.values(self.root), dict(lift=31, tilt=67, status=1))


if __name__ == "__main__":
    unittest.main()
