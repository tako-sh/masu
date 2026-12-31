"""Plan independent VMs, then validate and aggregate their JSON samples."""
import json
import math
import os
import sys
from pathlib import Path
from statistics import median

from compare import ENGINES, ROUNDS
from memory import COUNTS

REPLICAS = range(1, 4)


def plan(suite):
    if suite not in ("all", "timing", "memory"):
        raise ValueError(suite)
    kinds = [] if suite == "memory" else ["timing"]
    if suite != "timing":
        kinds.extend(engine.lower() for engine in ENGINES)
    return [{"kind": key, "memory": "" if key == "timing" else key, "replica": i}
            for key in kinds for i in REPLICAS]


def timing_samples(rows, collected):
    expected = {(engine, mode, trial)
                for mode, count in ROUNDS.items() for engine in ENGINES
                for trial in range(-2, count)}
    for row in rows:
        engine, mode, trial = row["engine"], row["mode"], row["trial"]
        expected.remove((engine, mode, trial))
        metrics = row["ns"]
        keys = {"startup", "run-rm"} if mode == "run" else {mode}
        if metrics.keys() != keys or min(metrics.values()) <= 0:
            raise ValueError(row)
        if mode == "run" and metrics["startup"] > metrics["run-rm"]:
            raise ValueError(row)
        for metric, ns in metrics.items():
            if trial == -2 and mode == "run":
                metric = "first-" + metric
            elif trial < 0:
                continue
            collected.setdefault(metric, {}).setdefault(engine, []).append(ns / 1e6)
    if expected:
        raise ValueError(f"Missing timing samples: {len(expected)}")


def memory_samples(rows, collected, engine, replica):
    readings = {str(count): {} for count in (*COUNTS, "after-burst")}
    for row in rows:
        phase = row["phase"]
        samples = readings[phase]
        if row["containers"] != (COUNTS[-1] if phase == "after-burst" else int(phase)):
            raise ValueError(row)
        if (row["engine"] != engine or row["replica"] != replica
                or row["trial"] in samples
                or sum(g["pss_kib"] for g in row["groups"].values()) != row["engine_kib"]):
            raise ValueError(row)
        samples[row["trial"]] = row["engine_kib"]
    for count, samples in readings.items():
        if samples.keys() != set(range(5)):
            raise ValueError(f"Incomplete results at {count} containers")
        collected.setdefault(str(count), {}).setdefault(engine, []).append(median(samples.values()) / 1024)


def collect(suite, root):
    machines = {}
    for job in plan(suite):
        engine, replica = job["memory"], job["replica"]
        name = f'{job["kind"]}-{replica}'
        folder = root / f"samples-{name}"
        samples = folder / ("memory.jsonl" if engine else "samples.jsonl")
        rows = [json.loads(line) for line in samples.read_text().splitlines()]
        machine = {"versions": (folder / "versions.txt").read_text().splitlines(), "samples": rows}
        if not engine or engine == "roka":
            machine["roka_service_start_ns"] = int((folder / "service-start-ns").read_text())
        machines[name] = machine
    return aggregate(suite, machines, commit=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"])


def aggregate(suite, machines, *, commit, run_id):
    timing, memory = {}, {}
    for job in plan(suite):
        engine, replica = job["memory"], job["replica"]
        machine = machines[f'{job["kind"]}-{replica}']
        rows = machine["samples"]
        if engine:
            memory_samples(rows, memory, engine, replica)
        else:
            timing_samples(rows, timing)
            timing.setdefault("service-start", {}).setdefault("Roka", []).append(
                machine["roka_service_start_ns"] / 1e6)

    for engines in timing.values():
        for engine, values in engines.items():
            engines[engine] = {"median": median(values), "samples": len(values),
                               "p95": sorted(values)[math.ceil(len(values) * .95) - 1]}
    for engines in memory.values():
        for engine, values in engines.items():
            engines[engine] = {"median": median(values), "vm_medians": values}

    return {"platform": "linux-amd64", "commit": commit, "run_id": run_id,
            "suite": suite, "timing_ms": timing, "engine_pss_mib": memory, "machines": machines}


def summary(report):
    for key, label in [("timing_ms", "Time in ms"), ("engine_pss_mib", "Engine PSS in MiB")]:
        if not report[key]:
            continue
        print(f"### Linux · {label} (medians)\n")
        print("| Metric | " + " | ".join(ENGINES) + " |")
        print("|---|" + "---:|" * len(ENGINES))
        for metric, engines in report[key].items():
            cells = []
            for name in ENGINES:
                data = engines.get(name) or engines.get(name.lower())
                cells.append(f'{data["median"]:.2f}' if data else "—")
            print(f"| {metric} | " + " | ".join(cells) + " |")
        print()


if __name__ == "__main__":
    action, suite = sys.argv[1:]
    if action == "plan":
        print(json.dumps({"include": plan(suite)}))
    elif action == "collect":
        report = collect(suite, Path("results"))
        Path("benchmarks.json").write_text(json.dumps(report, indent=2) + "\n")
        summary(report)
    else:
        sys.exit("Expected plan or collect")
