"""Test the host benchmark without requiring nested virtualization."""
import io
import json
import socket
import struct
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from threading import Thread
from unittest.mock import patch

import benchmark


class HelpersTest(unittest.TestCase):
    def test_dd_and_iperf_parsing(self):
        self.assertEqual(benchmark.dd_bytes(b"536870912 bytes (512.0MB) copied, 0.1 s"), 536870912)
        self.assertIsNone(benchmark.dd_bytes(b"unexpected output"))
        data = json.dumps({"end": {"sum_received": {"bits_per_second": 2.5e9}}}).encode()
        self.assertEqual(benchmark.iperf_gbps(data), 2.5)
        with self.assertRaises(ValueError):
            benchmark.iperf_gbps(b'{"end": {"sum_received": {"bits_per_second": 0}}}')

    def test_stream_run_validates_byte_count_and_exit(self):
        command = [sys.executable, "-c", "import sys; sys.stdout.write('x' * 8)"]
        self.assertGreater(benchmark.stream_run(command, benchmark.os.environ, 8), 0)
        with self.assertRaisesRegex(ValueError, "9 bytes"):
            benchmark.stream_run(command, benchmark.os.environ, 9)
        with self.assertRaisesRegex(ValueError, "exit 3"):
            benchmark.stream_run([sys.executable, "-c", "raise SystemExit(3)"], benchmark.os.environ, 0)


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

    def test_fresh_time_edits_have_distinct_timestamps(self):
        with tempfile.TemporaryDirectory() as root:
            project = Path(root) / "tree"
            stamps = []

            def run(*args, metric=None):
                target = project / "src/32/0"
                if metric:
                    self.assertTrue(metric.endswith("_fresh_mtime"))
                stamps.append(target.stat().st_mtime_ns)
                return target.read_bytes()

            benchmark.measure_copy_tree(project, run, rounds=1, preserve_time=False, marker=b"deadbeef")
            self.assertEqual((project / "src/0/0").read_bytes(), b"deadbeef")
            self.assertEqual(stamps, [stamps[0], stamps[0], stamps[0] + 10**9, stamps[0] + 10**9])


class DockerEngineTest(unittest.TestCase):
    def setup_engine(self, key="orbstack", other=False):
        desktop = key == "docker"
        context = "desktop-linux" if desktop else "orbstack"
        folder = ".docker" if desktop else ".orbstack"
        digest = "sha256:" + "a" * 64
        index = {"manifests": [
            {"platform": {"os": "linux", "architecture": "amd64"}, "digest": "sha256:" + "b" * 64},
            {"platform": {"os": "linux", "architecture": "arm64", "variant": "v8"}, "digest": digest},
        ]}
        info = {
            "OperatingSystem": "Docker Desktop" if desktop != other else "OrbStack",
            "OSType": "linux", "Architecture": "aarch64", "ServerVersion": "28",
            "KernelVersion": "6", "NCPU": 8, "ContainersRunning": 0,
        }
        env = patch.dict(benchmark.os.environ, DOCKER_HOST="tcp://unused", BUILDX_BUILDER="other")
        replies = [
            f"unix://{Path.home()}/{folder}/run/docker.sock\n".encode(),
            json.dumps(info).encode(), json.dumps(index).encode(),
        ]
        with env, patch.object(benchmark.subprocess, "check_output", side_effect=replies) as call:
            engine = benchmark.DockerEngine(key)
            for args, kwargs in call.call_args_list:
                self.assertEqual(args[0][:3], ["docker", "--context", context])
                self.assertNotIn("DOCKER_HOST", kwargs["env"])
                self.assertNotIn("BUILDX_BUILDER", kwargs["env"])
        self.assertEqual(engine.image, "docker.io/library/alpine@" + digest)
        return engine

    def test_desktop_and_orbstack_must_be_distinct(self):
        engine = self.setup_engine("docker")
        self.assertEqual(engine.build("/work")[:4], ["buildx", "build", "--builder", "desktop-linux"])
        for key in ["docker", "orbstack"]:
            with self.assertRaisesRegex(ValueError, "does not point to"):
                self.setup_engine(key, other=True)

    def test_rejects_remote_context_before_contacting_engine(self):
        with patch.object(benchmark.subprocess, "check_output", return_value=b"tcp://remote") as call:
            with self.assertRaisesRegex(ValueError, "local OrbStack"):
                benchmark.DockerEngine("orbstack")
            self.assertEqual(call.call_count, 1)
            self.assertEqual(call.call_args.args[0][3:5], ["context", "inspect"])

    def test_builder_and_cleanup_are_scoped(self):
        engine = self.setup_engine()
        args = engine.build("/work", "-t", "tree-bench", "--no-cache")
        self.assertEqual(args[:5], ["buildx", "build", "--builder", "orbstack", "--load"])
        self.assertIn("--no-cache", args)
        tag = engine.tags[0]
        self.assertIn(tag, args)
        engine.build("/work", "-t", "tree-bench")  # Failed before producing a tag
        with patch.object(engine, "call", side_effect=[
                b"abc", b"", (tag + "\nother:latest").encode(), b""]) as call:
            engine.cleanup()
            self.assertEqual([entry.args for entry in call.call_args_list], [
                ("ps", "-aq", "--filter", "label=" + engine.label),
                ("rm", "-f", "abc"),
                ("image", "ls", "--format", "{{.Repository}}:{{.Tag}}", engine.name),
                ("image", "rm", "--no-prune", tag),
            ])

    def test_check_loaded_bytes_and_remove_probe(self):
        engine = self.setup_engine()
        engine.build("/tree", "-t", "tree-bench")
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode="w") as tree:
            for index in range(4096):
                item = tarfile.TarInfo(f"src/{index // 64}/{index % 64}")
                item.size = 8
                tree.addfile(item, io.BytesIO(b"00000000"))
        with tempfile.TemporaryDirectory() as root:
            target = Path(root) / "src/32/0"
            target.parent.mkdir(parents=True)
            target.write_bytes(b"00000000")
            with patch.object(benchmark.subprocess, "check_output",
                              side_effect=[b"abc", archive.getvalue(), b""] * 2) as call:
                self.assertEqual(engine.tree_value(root), b"00000000")
                target.write_bytes(b"00000001")
                with self.assertRaises(benchmark.StaleCopy):
                    engine.tree_value(root)
                self.assertEqual(call.call_args.args[0], [*engine.command, "rm", "abc"])

    def test_only_shared_measurements_are_compared(self):
        one, two = benchmark.summary([1]), benchmark.summary([2])
        roka = {
            "timing_ms": {"exec": one, "boot": one, "edited_copy_4096_files": one},
            "memory_mib": {"0": {"guest_used": one}, "1": {"visible_used": one}},
        }
        orb = {"timing_ms": {"exec": two}, "memory_mib": {"1": {"visible_used": two}}}
        result = benchmark.comparison(roka, {"orbstack": orb})
        self.assertEqual(set(result["timing_ms"]), {"exec"})
        self.assertEqual(set(result["container_visible_used_mib"]), {"1"})
        self.assertEqual(result["timing_ms"]["exec"]["median"], {"roka": 1, "orbstack": 2})
        self.assertEqual(result["container_visible_used_mib"]["1"]["p95"], {"roka": 1, "orbstack": 2})

        desktop = {"timing_ms": {"exec": benchmark.summary([3])}, "memory_mib": {}}
        result = benchmark.comparison(roka, {"orbstack": orb, "docker": desktop})
        self.assertEqual(result["timing_ms"]["exec"]["median"], {"roka": 1, "orbstack": 2, "docker": 3})
        self.assertEqual(result["container_visible_used_mib"], {})

    def test_only_shared_network_measurements_are_compared(self):
        one, two = benchmark.summary([1]), benchmark.summary([2])
        roka = {"timing_ms": {}, "memory_mib": {},
                "network": {"iperf_single_gbps": one, "http_connections_s": one}}
        orb = {"timing_ms": {}, "memory_mib": {},
               "network": {"iperf_single_gbps": two}}
        result = benchmark.comparison(roka, {"orbstack": orb})
        self.assertEqual(set(result["network"]), {"iperf_single_gbps"})
        self.assertEqual(result["network"]["iperf_single_gbps"]["median"], {"roka": 1, "orbstack": 2})
        self.assertEqual(result["network"]["iperf_single_gbps"]["p95"], {"roka": 1, "orbstack": 2})

    def test_visible_memory(self):
        data = benchmark.visible_memory(b"MemTotal: 4096 kB\nMemFree: 150 kB\nMemAvailable: 1024 kB")
        self.assertEqual(data, {"visible_total": 4, "visible_used": 3})
        for invalid in (b"", b"MemTotal: 10 kB\nMemAvailable: 11 kB", b"MemTotal: 42 MB"):
            with self.assertRaises(ValueError):
                benchmark.visible_memory(invalid)


class MemoryTest(unittest.TestCase):
    def read(self, count, extra):
        with tempfile.TemporaryDirectory(dir="/tmp") as root, socket.socket(socket.AF_UNIX) as server:
            home = Path(root)
            (home / ".roka").mkdir()
            server.bind(str(home / ".roka/control.sock"))
            server.listen()

            def reply():
                with server.accept()[0] as client:
                    if client.recv(1) != b"\x03":
                        return
                    body = json.dumps([4, 5, {"total_kib": 2048, "available_kib": 1536}, count]).encode()
                    client.sendall(struct.pack(">I", len(body)) + body)

            worker = Thread(target=reply, daemon=True)
            worker.start()
            processes = {4: (2048, "roka"), 5: (1024, "roka-vm")}
            for pid in extra:
                processes[pid] = (4096, "com.apple.Virtualization.VirtualMachine")
            with patch.object(benchmark, "processes", return_value=processes):
                result = benchmark.sample_memory(home, {1}, 10)
            worker.join(2)
            return result

    def test_separate_vm_and_host(self):
        data = self.read(10, [1, 2])
        self.assertEqual(data, {"guest_total": 2, "guest_used": 0.5, "roka_host_rss": 3, "vm_service_rss": 4})
        self.assertNotIn("vm_service_rss", self.read(10, [1, 2, 3]))

    def test_wrong_number_of_containers(self):
        with self.assertRaises(ValueError):
            self.read(9, [1])

    def test_summary(self):
        stats = benchmark.summary(list(range(1, 21)))
        self.assertEqual((stats["median"], stats["p95"]), (10.5, 19))


if __name__ == "__main__":
    unittest.main()
