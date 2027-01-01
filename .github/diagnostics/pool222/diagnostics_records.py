"""Independent diagnostic evidence; timing is descriptive, never a pass gate."""
from collections import Counter
import re
import statistics
from records import parse_samples, require

ROLES = (
    "old", "r1", "r2", "r3",
)
BLOCKS = (
    ("old", "r1", "r3", "r2"),
    ("r1", "r2", "old", "r3"),
    ("r2", "r3", "r1", "old"),
    ("r3", "old", "r2", "r1"),
)
ORDER = tuple(role for block in BLOCKS for role in block)
EVENTS = ("checkout", "wait_calls", "wait_returns", "timeout_returns",
          "ready_publish", "notify_calls", "suppressed_notify")
COUNT = re.compile(r"diagnostic222 sample=(\d+) worker=(\d+) counts=\["
                   + ", ".join([r"(\d+)"] * 7) + r"\]")


def verify_schedule(blocks):
    require(len(blocks) == 4 and all(len(b) == 4 and set(b) == set(ROLES)
                                    for b in blocks), "role block identity")
    require(all(set(column) == set(ROLES) for column in zip(*blocks)),
            "role position imbalance")
    require(Counter((a, b) for block in blocks for a, b in zip(block, block[1:])) ==
            Counter((a, b) for a in ROLES for b in ROLES if a != b),
            "directed adjacency imbalance")


def parse_diagnostic(stderr, stdout, role):
    require(role in ROLES, "unknown role")
    lines = stderr.splitlines()
    require(len(lines) == 40, "missing or excess diagnostic observations")
    timing_lines = []
    observed = []
    for sample in range(8):
        counts = []
        for worker in range(4):
            match = COUNT.fullmatch(lines[sample * 5 + worker])
            require(match is not None, "invalid diagnostic event record")
            i, j, *values = map(int, match.groups())
            require((i, j) == (sample, worker), "unexpected sample or worker chronology")
            checkout, entered, returned, timeouts, publish, notify, suppressed = values
            require(all(v <= (1 << 64) - 1 for v in values), "counter exceeds u64")
            require(checkout == publish == 4096 and entered == returned
                    and timeouts == 0 and notify + suppressed == publish,
                    "diagnostic accounting mismatch")
            require(role == "r3" or suppressed == 0, "unexpected pre-R3 suppression")
            counts.append(dict(zip(EVENTS, values)))
        timing_lines.append(lines[sample * 5 + 4])
        observed.append(counts)
    rows = parse_samples("\n".join(timing_lines) + "\n", stdout)
    return [{**row, "events": counts} for row, counts in zip(rows, observed)]


def summarize_diagnostic(rows):
    verify_schedule(BLOCKS)
    require(len(rows) == len(ORDER) * 8, "incomplete diagnostic chronology")
    for i, row in enumerate(rows):
        require((row["sequence"], row["role"], row["sample"]) ==
                (i // 8, ORDER[i // 8], i % 8), "role/sequence/sample substituted")
    # A source notify call may wake no waiter; wait calls are not context switches,
    # nor kernel wait or wake counts. TLS instrumentation changes timing.
    result = {"scope": "diagnostic-only; instrumented timing, source-level call counts",
              "order": list(ORDER), "roles": {}}
    for role in ROLES:
        selected = [x for x in rows if x["role"] == role]
        totals = {key: sum(w[key] for x in selected for w in x["events"])
                  for key in EVENTS}
        elapsed = [x["ns"] for x in selected]
        result["roles"][role] = {
            "samples": len(selected),
            "source_event_totals": totals,
            "observational_median_ns": statistics.median(elapsed),
            "requested_allocation_calls": sum(x["calls"] for x in selected),
            "requested_allocation_bytes": sum(x["bytes"] for x in selected),
        }
    return result


def verify_receipt_roles(receipts, expected, run):
    require(tuple(receipts) == ROLES and tuple(expected) == ROLES, "role order or set drift")
    baseline = receipts["old"]
    hashes = set()
    inodes = set()
    for role, receipt in receipts.items():
        require(receipt["run"] == run and receipt["identity"] == expected[role]
                and expected[role]["role"] == role, "run or production role identity drift")
        for key in ("versions", "toolchain_files", "compile_control_sha256"):
            require(receipt[key] == baseline[key], "native toolchain or environment differs")
        for key in ("features", "profile"):
            require(receipt["compiler_record"][key] == baseline["compiler_record"][key],
                    "compiler profile/input differs")
        proof = receipt["artifact_proof"]
        h, inode = receipt["artifact_sha256"], tuple(proof["file_identity"][:2])
        require(h == proof["sha256"] and h not in hashes and inode not in inodes,
                "duplicate executable receipt")
        hashes.add(h)
        inodes.add(inode)
