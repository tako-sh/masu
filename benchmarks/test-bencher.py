"""Offline tests for a complete Bencher comparison and rejected incomplete batches."""
import json
import tempfile
import unittest
from pathlib import Path

import bencher
import report


def machine(job):
    kind = job["kind"]
    rows = []
    if kind == "timing":
        for mode, count in report.ROUNDS.items():
            for trial in range(-2, count):
                for engine in report.ENGINES:
                    ns = {"startup": 2000, "run-rm": 4000} if mode == "run" else {mode: 1000}
                    rows.append({"trial": trial, "mode": mode, "engine": engine, "ns": ns})
    else:
        for phase in (*report.COUNTS, "after-burst"):
            for trial in range(5):
                kib = job["replica"] * 1024 + trial
                rows.append({"trial": trial, "phase": str(phase), "engine": kind, "replica": job["replica"],
                             "containers": 50 if phase == "after-burst" else phase,
                             "engine_kib": kib, "groups": {"test": {"pss_kib": kib}}})
    return {"kind": kind, "replica": job["replica"], "batch": "17-1", "spec": "test", "arch": "x86_64",
            "commit": "a" * 40, "samples": rows, "roka_service_start_ns": 123456}


class BencherTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        for job in report.plan("all"):
            path = self.root / f"{job['kind']}-{job['replica']}.json"
            path.write_text(json.dumps(machine(job)))

    def test_merge_and_units(self):
        data = bencher.collect(self.root)
        self.assertEqual(len(data["machines"]), 12)
        self.assertEqual(data["timing_ms"]["startup"]["Roka"]["samples"], 72)
        self.assertEqual(data["timing_ms"]["startup"]["Docker"]["median"], 0.002)
        self.assertEqual(data["engine_pss_mib"]["50"]["podman"]["median"], 2 + 2 / 1024)
        times = bencher.metrics(data["machines"]["timing-1"])
        self.assertEqual(times["linux-startup"][0]["measures"]["latency"]["median"], 2000)
        pss = bencher.metrics(data["machines"]["docker-3"])
        self.assertEqual(pss["linux-engine-memory"][0]["measures"]["engine-pss-mib"]["median"], 3 + 2 / 1024)

    def test_reject_mixed_runs(self):
        p = self.root / "docker-2.json"
        original = json.loads(p.read_text())
        for key, value in [("commit", "b" * 40), ("spec", "other"), ("batch", "17-2"),
                           ("replica", 3), ("arch", "aarch64"), ("samples", [])]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                p.write_text(json.dumps({**original, key: value}))
                bencher.collect(self.root)
        p.unlink()
        with self.assertRaises(FileNotFoundError):
            bencher.collect(self.root)

    def test_reject_incomplete_timing_before_emitting_metrics(self):
        job = machine(report.plan("timing")[0])
        job["samples"].pop()
        with self.assertRaises(ValueError):
            bencher.metrics(job)


if __name__ == "__main__":
    unittest.main()
