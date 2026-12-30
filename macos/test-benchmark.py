"""Test the host benchmark without requiring nested virtualization."""
import json
from pathlib import Path
import socket
import struct
import tempfile
from threading import Thread
import unittest
from unittest.mock import patch

import benchmark


class CopyTest(unittest.TestCase):
    def test_edited_tree(self):
        with tempfile.TemporaryDirectory() as root:
            project = Path(root) / "tree"
            metrics = []
            versions = []

            def run(*args, metric=None):
                self.assertEqual(args[:2], ("build", str(project)))
                if metric:
                    metrics.append(metric)
                file = project / "src/32/0"
                versions.append((file.stat().st_mtime_ns, file.read_bytes()))
                return versions[-1][1]

            benchmark.measure_copy_tree(project, run, rounds=2)
            self.assertEqual(metrics, ["cached_copy_4096_files", "edited_copy_4096_files"] * 2)
            self.assertEqual(len({stamp for stamp, _ in versions}), 1)
            self.assertEqual([int(v) for _, v in versions], [0, 0, 1, 1, 2, 2])
            self.assertEqual(len(list(project.glob("src/*/*"))), 4096)

    def test_unchanged_id_after_edit_fails(self):
        with tempfile.TemporaryDirectory() as root, self.assertRaisesRegex(ValueError, "reused"):
            benchmark.measure_copy_tree(Path(root) / "tree", lambda *a, **kw: b"stale", rounds=1)


class MemoryTest(unittest.TestCase):
    def read(self, count, extra):
        with tempfile.TemporaryDirectory(dir="/tmp") as root, socket.socket(socket.AF_UNIX) as server:
            home = Path(root)
            (home / ".masu").mkdir()
            server.bind(str(home / ".masu/control.sock"))
            server.listen()

            def reply():
                with server.accept()[0] as client:
                    if client.recv(1) != b"\x03":
                        return
                    body = json.dumps([4, 5, {"total_kib": 2048, "available_kib": 1536}, count]).encode()
                    client.sendall(struct.pack(">I", len(body)) + body)

            worker = Thread(target=reply, daemon=True)
            worker.start()
            processes = {4: (2048, "masu"), 5: (1024, "masu-vm")}
            for pid in extra:
                processes[pid] = (4096, "com.apple.Virtualization.VirtualMachine")
            with patch.object(benchmark, "processes", return_value=processes):
                result = benchmark.sample_memory(home, {1}, 10)
            worker.join(2)
            return result

    def test_separate_vm_and_host(self):
        data = self.read(10, [1, 2])
        self.assertEqual(data, {"guest_total": 2, "guest_used": 0.5, "masu_host_rss": 3, "vm_service_rss": 4})
        self.assertNotIn("vm_service_rss", self.read(10, [1, 2, 3]))

    def test_wrong_number_of_containers(self):
        with self.assertRaises(ValueError):
            self.read(9, [1])

    def test_summary(self):
        stats = benchmark.summary(list(range(1, 21)))
        self.assertEqual((stats["median"], stats["p95"]), (10.5, 19))


if __name__ == "__main__":
    unittest.main()
