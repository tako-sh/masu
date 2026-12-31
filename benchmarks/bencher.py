"""Emit BMF and a raw artifact inside one Bencher VM, or merge a complete batch offline."""
import json
import os
import platform
import re
import subprocess
import sys
from pathlib import Path
from statistics import median

import report


def metrics(machine):
    """Validate the same samples as the GitHub suite, without changing the trial counts."""
    kind = machine["kind"]
    values = {}
    if kind == "check":
        return {"linux-preflight": [{"measures": {"latency": {"value": machine["roka_service_start_ns"]}}}]}
    if kind == "timing":
        report.timing_samples(machine["samples"], values)
        values["service-start"] = {"Roka": [machine["roka_service_start_ns"] / 1e6]}
        return {f"linux-{metric}": [
            {"parameters": {"engine": engine}, "measures": {"latency": {"median": round(median(ms) * 1e6)}}}
            for engine, ms in engines.items()
        ] for metric, engines in values.items()}
    report.memory_samples(machine["samples"], values, kind, machine["replica"])
    return {"linux-engine-memory": [
        {"parameters": {"engine": kind, "phase": phase},
         "measures": {"engine-pss-mib": {"median": row[kind][0]}}}
        for phase, row in values.items()
    ]}


def emit():
    kind = os.environ["KIND"]
    replica = int(os.environ["REPLICA"])
    versions = subprocess.check_output(
        ["dpkg-query", "-W", "docker.io", "podman", "crun", "containerd", "runc"], text=True)
    machine = {"kind": kind, "replica": replica, "batch": os.environ["BATCH"],
               "spec": os.environ["BENCH_SPEC"], "commit": os.environ["REVISION"], "arch": platform.machine(),
               "versions": [platform.release(), *versions.splitlines()]}
    if kind in ("check", "roka", "timing"):
        machine["roka_service_start_ns"] = int(Path("results/service-start-ns").read_text())
    if kind != "check":
        key = "samples" if kind == "timing" else "memory"
        machine["samples"] = [json.loads(line) for line in Path(f"results/{key}.jsonl").read_text().splitlines()]
    bmf = metrics(machine)
    Path(f"{kind}-{replica}.json").write_text(json.dumps(machine) + "\n")
    Path("metrics.json").write_text(json.dumps(bmf, allow_nan=False) + "\n")


def collect(root):
    machines = {}
    for job in report.plan("all"):
        kind, replica = job["kind"], job["replica"]
        key = f"{kind}-{replica}"
        machine = json.loads((root / f"{key}.json").read_text())
        if (machine["kind"], machine["replica"], machine["arch"]) != (kind, replica, "x86_64"):
            raise ValueError(f"Wrong Bencher artifact for {key}")
        machines[key] = machine
    identities = {(m["commit"], m["batch"], m["spec"]) for m in machines.values()}
    if len(identities) != 1:
        raise ValueError("Mixed Bencher reports")
    commit, batch, spec = identities.pop()
    if not re.fullmatch("[0-9a-f]{40}", commit) or not re.fullmatch("[0-9]+-[0-9]+", batch):
        raise ValueError("Invalid revision or batch")
    data = report.aggregate("all", machines, commit=commit, run_id=batch.split("-")[0])
    return {**data, "runner": "bencher", "spec": spec, "batch": batch}


if __name__ == "__main__":
    if sys.argv[1:] == ["emit"]:
        emit()
    elif len(sys.argv) == 3 and sys.argv[1] == "collect":
        print(json.dumps(collect(Path(sys.argv[2])), indent=2, allow_nan=False))
    else:
        sys.exit("Expected emit or collect ARTIFACT_DIRECTORY")
