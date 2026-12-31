"""Refresh README charts from an all-suite benchmarks.json. No network calls."""
import json
import math
import re
import sys
from pathlib import Path

from charts import chart
from compare import ENGINES, ROUNDS
from report import REPLICAS


def refresh(report):
    sha, run_id = report["commit"], report["run_id"]
    if (report["platform"] != "linux-amd64" or report["suite"] != "all" or not re.fullmatch("[0-9a-f]{40,64}", sha)
            or not str(run_id).isdigit()):
        raise ValueError("Expected a complete GitHub benchmark report")
    times = report["timing_ms"]
    ram = report["engine_pss_mib"]

    def column(metric, memory=False):
        values = []
        for engine in ENGINES:
            row = ram[metric][engine.lower()] if memory else times[metric][engine]
            value = row["median"]
            if not math.isfinite(value) or value <= 0:
                raise ValueError(f"Invalid {engine} {metric}")
            if memory:
                if len(row["vm_medians"]) != len(REPLICAS):
                    raise ValueError("Incomplete memory report")
            elif row["samples"] != len(REPLICAS) * ROUNDS["run" if metric in ("startup", "run-rm") else metric]:
                raise ValueError("Incomplete timing report")
            values.append(value)
        return values

    speed = [("Startup", column("startup")), ("run --rm", column("run-rm")), ("exec", column("exec"))]
    builds = [("Cached", column("cached")), ("Uncached", column("rebuild")), ("8,192 files", column("tree"))]
    memory = [(f"{n} container" + ("" if n == "1" else "s"), column(n, True)) for n in ("1", "10", "50")]
    for group, measurements in [
        ("speed", speed),
        ("build", builds),
        ("memory", memory),
    ]:
        for suffix in ("", "-mobile"):
            Path(f"assets/benchmark-{group}{suffix}.svg").write_text(
                chart(measurements, ENGINES, "MiB" if group == "memory" else "ms", bool(suffix)))

    print(f"[Run at `{sha[:7]}`](https://github.com/tako-sh/roka/actions/runs/{run_id})")


if __name__ == "__main__":
    refresh(json.loads(Path(sys.argv[1]).read_text()))
