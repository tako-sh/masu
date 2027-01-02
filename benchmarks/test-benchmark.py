"""Unit tests for the benchmark harness without starting containers."""
import io
import json
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import compare
import network
import report


class StreamTest(unittest.TestCase):
    def test_stdout_count_is_validated(self):
        class Proc:
            def __init__(self, data, code=0):
                self.stdout = io.BytesIO(data)
                self.stderr = io.BytesIO(b"")
                self.code = code

            def poll(self):
                return self.code

            def wait(self, timeout=None):
                return self.code

            def kill(self):
                self.code = -9

        with patch.object(compare, "STDOUT_BYTES", 4), \
                patch.object(compare.subprocess, "Popen", return_value=Proc(b"abcd")):
            result = compare.stream_run("roka")
        self.assertEqual(set(result), {"stdout"})
        self.assertGreater(result["stdout"], 0)

        with patch.object(compare, "STDOUT_BYTES", 4), \
                patch.object(compare.subprocess, "Popen", return_value=Proc(b"abc")), \
                self.assertRaisesRegex(RuntimeError, "3 of 4 bytes"):
            compare.stream_run("roka")
        with patch.object(compare, "STDOUT_BYTES", 4), \
                patch.object(compare.subprocess, "Popen", return_value=Proc(b"abcd", 1)), \
                self.assertRaisesRegex(RuntimeError, "exit 1"):
            compare.stream_run("roka")


class VolumeTest(unittest.TestCase):
    def test_volume_commands_and_byte_validation(self):
        dd = f"{compare.STORAGE_BYTES} bytes (512.0MB) copied, 0.1 s\n".encode()
        completed = subprocess.CompletedProcess([], 0, stdout=b"", stderr=dd)
        with patch.object(compare.subprocess, "run", return_value=completed) as run:
            result = compare.volume_run("roka", "volume-write")
        self.assertEqual(set(result), {"volume-write"})
        args = run.call_args.args[0]
        self.assertEqual(args[:7], [
            "roka", "run", "--rm", "-v", "bench-volume-roka:/d", compare.PROBE, compare.BUSYBOX])
        self.assertIn("conv=fsync", args)
        self.assertIn(f"count={compare.STORAGE_MIB}", args)

        with patch.object(compare.subprocess, "run", return_value=completed) as run:
            compare.volume_run("podman", "volume-read")
        bas = run.call_args.args[0]
        self.assertEqual(bas[bas.index("dd"):], ["dd", "if=/d/f", "of=/dev/null", "bs=1M"])

        bad = subprocess.CompletedProcess([], 0, stdout=b"10 bytes", stderr=b"")
        with patch.object(compare.subprocess, "run", return_value=bad), \
                self.assertRaises(ValueError):
            compare.volume_run("roka", "volume-write")
        records = subprocess.CompletedProcess([], 0, stdout=b"", stderr=b"512+0 records in\n512+0 records out\n")
        with patch.object(compare.subprocess, "run", return_value=records):
            self.assertIn("volume-write", compare.volume_run("roka", "volume-write"))
        short = subprocess.CompletedProcess([], 0, stdout=b"", stderr=b"511+0 records out\n")
        with patch.object(compare.subprocess, "run", return_value=short), \
                self.assertRaises(ValueError):
            compare.volume_run("roka", "volume-write")
        failed = subprocess.CompletedProcess([], 1, stdout=b"", stderr=b"failed")
        with patch.object(compare.subprocess, "run", return_value=failed), \
                self.assertRaisesRegex(RuntimeError, "volume-write failed"):
            compare.volume_run("roka", "volume-write")


class NetworkTest(unittest.TestCase):
    def test_iperf_and_http_values(self):
        data = json.dumps({"end": {"sum_received": {"bits_per_second": 2.5e9}}}).encode()
        self.assertEqual(network.iperf_gbps(data), 2.5)
        with self.assertRaises(ValueError):
            network.iperf_gbps(b'{"end": {"sum_received": {"bits_per_second": 0}}}')
        self.assertEqual(network.mapping("Roka", 8000, 80), "8000:80")
        self.assertEqual(network.mapping("Docker", 8000, 80), "127.0.0.1:8000:80")

    def test_network_samples_require_every_trial(self):
        rows = [{"engine": "Roka", "metric": "iperf-single", "trial": trial, "value": 2.5}
                for trial in (-1, 0)]
        collected = {}
        with patch.object(report, "NETWORK_METRICS", ("iperf-single",)), \
                patch.object(report, "NETWORK_TRIALS", 1), \
                patch.object(report, "ENGINES", ("Roka",)):
            report.network_samples(rows, collected)
        self.assertEqual(collected, {"iperf-single": {"Roka": [2.5]}})
        with patch.object(report, "NETWORK_METRICS", ("iperf-single",)), \
                patch.object(report, "NETWORK_TRIALS", 1), \
                patch.object(report, "ENGINES", ("Roka",)), \
                self.assertRaisesRegex(ValueError, "Missing network samples"):
            report.network_samples(rows[:1], {})


class ReportTest(unittest.TestCase):
    def test_new_timing_modes_collect_like_other_modes(self):
        self.assertTrue({"stdout", "volume-write", "volume-read", "density"} <= set(compare.ROUNDS))
        rows = [
            {"engine": "Roka", "mode": "volume-write", "trial": trial, "ns": {"volume-write": (trial + 3) * 1_000_000}}
            for trial in (-2, -1, 0, 1)
        ]
        collected = {}
        with patch.object(report, "ROUNDS", {"volume-write": 2}), \
                patch.object(report, "ENGINES", ("Roka",)):
            report.timing_samples(rows, collected)
        self.assertEqual(collected, {"volume-write": {"Roka": [3.0, 4.0]}})

    def test_missing_new_timing_sample_is_rejected(self):
        rows = [{"engine": "Roka", "mode": "density", "trial": trial, "ns": {"density": 1_000_000}}
                for trial in (-2, -1, 0)]
        with patch.object(report, "ROUNDS", {"density": 2}), \
                patch.object(report, "ENGINES", ("Roka",)), \
                self.assertRaisesRegex(ValueError, "Missing timing samples"):
            report.timing_samples(rows, {})


if __name__ == "__main__":
    unittest.main()
