import pathlib
import tempfile
import types
import unittest

import typed_meter_fixtures as meter


class TypedMeterPeer(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = pathlib.Path(self.scratch.name)
        self.peer = types.SimpleNamespace(directory=self.root)
        self.values = meter.baseline()
        meter.save(self.root, self.values)

    def read(self, attrs):
        body = b"".join(attr.to_bytes(2, "little") for attr in attrs)
        return meter.read(self.peer, meter.SHORT, 1, meter.POWER, 7, body)

    def test_signed_power_and_independent_units(self):
        expected = meter.expected(self.values)
        self.assertEqual({key: value for key, value in expected.items() if key[0] == 0x90},
                         {(0x90, 8): -1851000, (0x90, 9): 517500, (0x90, 10): 3333000,
                          (0x90, 11): 230100, (0x90, 12): 1234, (0x90, 14): 49990, (0x90, 17): -9000})
        self.assertGreater(expected[0x91, 2], expected[0x91, 1])
        self.assertEqual(meter.encode(0x29, -1234), bytes.fromhex("292efb"))

    def test_power_factor_has_no_unrelated_scale(self):
        result = self.read([0x0510])
        self.assertEqual(result[0][24:], bytes.fromhex("18070110050028a6"))
        self.assertEqual(meter.expected(self.values, "b")[0x90, 17], 8500)
        self.assertEqual(meter.expected(self.values, "c")[0x90, 17], -7000)

    def test_read_contains_the_requested_ratio_and_sample(self):
        result = self.read([0x604, 0x605, 0x50b])
        expected = bytes.fromhex("1807010406002103000506002102000b0500292efb")
        self.assertEqual(len(result), 1)
        self.assertEqual(result[0][24:], expected)

    def test_phases_remain_separate_and_do_not_invent_totals_or_per_phase_energy(self):
        self.assertEqual(meter.expected(self.values, "b")[0x90, 8], -300000)
        self.assertEqual(meter.expected(self.values, "c")[0x90, 8], -450000)
        self.assertEqual(meter.expected(self.values, "b")[0x90, 11], 231000)
        self.assertEqual(meter.expected(self.values, "c")[0x90, 11], 228000)
        for phase in ("b", "c"):
            self.assertEqual(set(meter.expected(self.values, phase)),
                             {(0x90, 8), (0x90, 9), (0x90, 10), (0x90, 11), (0x90, 12), (0x90, 17)})

    def test_missing_duplicate_and_lost_responses_are_independent_faults(self):
        attrs = [0x604, 0x605, 0x50b]
        normal = self.read(attrs)[0]
        meter.save(self.root, self.values, omit=[f"{meter.POWER}/{0x605}"])
        self.assertEqual(len(self.read(attrs)[0]), len(normal) - 6)
        meter.save(self.root, self.values, duplicate=[f"{meter.POWER}/{0x605}"])
        self.assertEqual(len(self.read(attrs)[0]), len(normal) + 6)
        meter.save(self.root, self.values, drop=[meter.POWER])
        self.assertEqual(self.read(attrs), [])


if __name__ == "__main__":
    unittest.main()
