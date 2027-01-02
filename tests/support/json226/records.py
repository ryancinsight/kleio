"""Strict parser and fixed comparison gates for the reviewed #160/#226 workloads."""
from decimal import Decimal
from fractions import Fraction
import re
import statistics

BASE, CANDIDATE = "baseline", "candidate"
ORDER = (BASE, CANDIDATE, CANDIDATE, BASE, CANDIDATE, BASE, BASE, CANDIDATE)
PAIRS = ((0, 1), (3, 2), (5, 4), (6, 7))
JOIN = "json_join_cost_226"
TRAVERSAL = "json_structural_allocation"
CASES = {JOIN: "paired_join_cost", TRAVERSAL: "paired_json_traversal"}
PROFILES = {"scalar": 200_000, "wide": 4096, "objects": 512, "deep": 2048}
NUMBER = r"(0|[1-9][0-9]{0,19})"
DURATION = r"(0|[1-9][0-9]{0,19})\.([0-9]{4})"
JOIN_LINE = re.compile(
    rf"JOIN kind=(integer|text|json) n=(128|512) sample=([0-2]) count=(24|8) "
    rf"ns={DURATION} calls={NUMBER} bytes={NUMBER}"
)
TRAVERSAL_LINE = re.compile(
    rf"JSON profile=(scalar|wide|objects|deep) sample=([0-3]) count={NUMBER} "
    rf"cmp_ns={DURATION} hash_ns={DURATION} cmp_calls={NUMBER} cmp_bytes={NUMBER} "
    rf"hash_calls={NUMBER} hash_bytes={NUMBER}"
)
SUMMARY = re.compile(
    r"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; "
    r"[0-9]+ filtered out; finished in [0-9]+\.[0-9]+s"
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def duration(whole, fraction):
    # Preserve the original four decimal digits without float truncation.
    scaled = int(whole) * 10_000 + int(fraction)
    require(scaled > 0, "nonpositive benchmark duration")
    return scaled


def libtest_contract(test, stdout):
    lines = [line for line in stdout.splitlines() if line]
    require(test in CASES and len(lines) == 3 and lines[0] == "running 1 test"
            and lines[1] == f"test {CASES[test]} ... ok"
            and SUMMARY.fullmatch(lines[2]) is not None, "invalid exact libtest envelope")


def parse_samples(test, stdout, stderr):
    libtest_contract(test, stdout)
    rows = []
    if test == JOIN:
        expected = [(kind, n, sample) for kind in ("integer", "text", "json")
                    for n in (128, 512) for sample in range(3)]
        lines = stderr.splitlines()
        require(len(lines) == len(expected), "join sample count differs")
        for line, identity in zip(lines, expected, strict=True):
            match = JOIN_LINE.fullmatch(line)
            require(match is not None, "invalid join observation")
            kind, n, sample, count, whole, fraction, calls, size = match.groups()
            n, sample, count = int(n), int(sample), int(count)
            require((kind, n, sample) == identity and count == (24 if n == 128 else 8),
                    "join sample identity/workload drift")
            rows.append(dict(test=test, scenario=f"{kind}/{n}", sample=sample,
                             ns_x10000=duration(whole, fraction), calls=int(calls), bytes=int(size)))
    else:
        expected = [(profile, sample) for profile in PROFILES for sample in range(4)]
        lines = stderr.splitlines()
        require(len(lines) == len(expected), "traversal sample count differs")
        for line, identity in zip(lines, expected, strict=True):
            match = TRAVERSAL_LINE.fullmatch(line)
            require(match is not None, "invalid traversal observation")
            profile, sample, count, cmp_whole, cmp_fraction, hash_whole, hash_fraction, cc, cb, hc, hb = match.groups()
            sample = int(sample)
            require((profile, sample) == identity and int(count) == PROFILES[profile],
                    "traversal sample identity/workload drift")
            for operation, whole, fraction, calls, size in (
                ("compare", cmp_whole, cmp_fraction, cc, cb),
                ("hash", hash_whole, hash_fraction, hc, hb),
            ):
                rows.append(dict(test=test, scenario=f"{profile}/{operation}", sample=sample,
                                 ns_x10000=duration(whole, fraction), calls=int(calls), bytes=int(size)))
    allocation_probes(rows, by_sequence=False)
    return rows


def allocation_probes(rows, *, by_sequence):
    # Each native process warms once and measures allocation once per scenario
    # and operation, outside timed loops. Every timing row repeats that result.
    probes = {}
    for row in rows:
        key = (row['test'], row['scenario'])
        if by_sequence:
            key += (row['sequence'],)
        metric = (row['calls'], row['bytes'])
        require(probes.setdefault(key, metric) == metric, 'contradictory repeated allocation probe')
    return probes


def expected_scenarios():
    return {JOIN: {f"{kind}/{n}": 3 for kind in ("integer", "text", "json") for n in (128, 512)},
            TRAVERSAL: {f"{profile}/{op}": 4 for profile in PROFILES for op in ("compare", "hash")}}


def summarize(rows):
    """Reject any omitted, relabeled, duplicated or allocation-regressing comparable pair."""
    expected_order = [
        (test, scenario, seq, sample)
        for seq in range(len(ORDER))
        for test, samples in (
            (JOIN, ((f"{kind}/{n}", sample) for kind in ("integer", "text", "json")
                    for n in (128, 512) for sample in range(3))),
            (TRAVERSAL, ((f"{profile}/{op}", sample) for profile in PROFILES
                         for sample in range(4) for op in ("compare", "hash"))),
        )
        for scenario, sample in samples
    ]
    expected = set(expected_order)
    actual = {}
    fields = {"test", "scenario", "sequence", "role", "sample", "ns_x10000", "calls", "bytes"}
    for row in rows:
        require(set(row) == fields and type(row["sample"]) is int, "malformed observation fields")
        require(type(row["sequence"]) is int and 0 <= row["sequence"] < len(ORDER),
                "invalid sequence")
        seq = row["sequence"]
        require(row["role"] == ORDER[seq], "role and sequence differ")
        key = (row["test"], row["scenario"], seq, row["sample"])
        require(key in expected and key not in actual, "duplicate/foreign observation")
        require(all(type(row[field]) is int and row[field] >= 0
                    for field in ("ns_x10000", "calls", "bytes"))
                and row["ns_x10000"] > 0 and row["calls"] < 2**64 and row["bytes"] < 2**64, "invalid metrics")
        actual[key] = row
    require(set(actual) == expected, "missing observations")
    require(list(actual) == expected_order, "sequence-major execution record not in capture order")
    probes = allocation_probes(rows, by_sequence=True)
    summary = []
    for test, scenarios in expected_scenarios().items():
        for scenario, count in sorted(scenarios.items()):
            def values(seq, field):
                return [actual[test, scenario, seq, sample][field] for sample in range(count)]

            def median(seq, field):
                return statistics.median(Fraction(value) for value in values(seq, field))

            pooled = {role: statistics.median(
                Fraction(x) for seq, r in enumerate(ORDER) if r == role for x in values(seq, "ns_x10000")
            ) for role in (BASE, CANDIDATE)}
            raw = pooled[CANDIDATE] / pooled[BASE]
            paired = [median(c, "ns_x10000") / median(b, "ns_x10000") for b, c in PAIRS]
            allocation_pairs = [
                {"baseline_sequence": b, "candidate_sequence": c,
                 "baseline_calls": probes[test, scenario, b][0],
                 "candidate_calls": probes[test, scenario, c][0],
                 "baseline_bytes": probes[test, scenario, b][1],
                 "candidate_bytes": probes[test, scenario, c][1],
                 "calls_increase": probes[test, scenario, c][0] > probes[test, scenario, b][0],
                 "bytes_increase": probes[test, scenario, c][1] > probes[test, scenario, b][1]}
                for b, c in PAIRS
            ]
            pair_median = statistics.median(paired)
            passed = (raw <= Fraction(11, 10) and pair_median <= Fraction(11, 10)
                      and not any(x["calls_increase"] or x["bytes_increase"] for x in allocation_pairs))
            summary.append(dict(test=test, scenario=scenario, raw_ratio=str(raw),
                                median_paired_ratio=str(pair_median),
                                paired_ratios=list(map(str, paired)), allocation_pairs=allocation_pairs,
                                median_ns={role: str(Decimal(value.numerator) / Decimal(value.denominator * 10_000))
                                           for role, value in pooled.items()},
                                passed=passed))
    return {"timing_rows": len(rows), "allocation_probes": len(probes),
            "allocation_contract": "one warmed probe per scenario and native process, repeated in timing rows",
            "scenarios": summary, "passed": all(x["passed"] for x in summary)}
