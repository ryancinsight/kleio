"""Compare one release harness in disposable base and PR-head checkouts."""
from collections import defaultdict
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys

CASES = ("unique", "ties", "unordered", "prefix", "point", "group", "join")
SIZES = (1024, 8192)


def build(root):
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True)
    print(root.name, sha.strip(), flush=True)
    output = subprocess.check_output([
        "cargo", "test", "--locked", "--release", "--test", "window_cost_209",
        "--no-run", "--message-format=json", "--target-dir", str(root / "target"),
    ], cwd=root, text=True)
    for line in output.splitlines():
        record = json.loads(line)
        if record.get("executable") and record["target"]["name"] == "window_cost_209":
            return record["executable"]
    raise RuntimeError("missing release executable")


def parse(output):
    samples = defaultdict(list)
    for case, n, ns, calls, size in re.findall(
            r"cost (\w+) (\d+) (\d+) (\d+) (\d+)", output):
        samples[case, int(n)].append((int(ns), int(calls), int(size)))
    if set(samples) != {(case, n) for case in CASES for n in SIZES} or any(
            len(rows) != 7 for rows in samples.values()):
        raise RuntimeError("missing or duplicate measurements")
    return {key: tuple(map(median, zip(*rows))) for key, rows in samples.items()}


def measure(executable, control):
    env = dict(os.environ)
    env.pop("KLEIO_CONTROL", None)
    if control:
        env["KLEIO_CONTROL"] = "1"
    result = subprocess.run([executable, "--ignored", "--exact", "window_cost", "--nocapture"],
                            env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(result.stdout, flush=True)
    result.check_returncode()
    if not control and "witness=[10, 20, 30]" not in result.stdout:
        raise RuntimeError("missing corrected witness")
    return parse(result.stdout)


def check(samples):
    failures = []
    for case in CASES:
        for n in SIZES:
            for i, metric in enumerate(("ns", "calls", "bytes")):
                old, new = [median(run[case, n][i] for run in side) for side in samples]
                print(case, n, metric, "base", old, "head", new)
                if new > old * (1.10 if i == 0 else 1):
                    failures.append((case, n, metric))
        small, large = [median(run[case, n][0] for run in samples[1]) for n in SIZES]
        if large > 16 * small:
            failures.append((case, "runtime scaling"))
    if failures:
        raise RuntimeError(f"window cost regressions: {failures}")


def compare(base, head):
    if base == head:
        raise ValueError("separate checkouts required")
    harness = "tests/window_cost_209.rs"
    shutil.copyfile(head / harness, base / harness)
    binaries = [build(base), build(head)]
    samples = [[], []]
    for trial in range(6):
        for side in ((0, 1) if trial % 2 == 0 else (1, 0)):
            print("trial", trial, "side", side, flush=True)
            samples[side].append(measure(binaries[side], side == 0))
    check(samples)


if __name__ == "__main__":
    compare(*(Path(arg).resolve() for arg in sys.argv[1:]))
