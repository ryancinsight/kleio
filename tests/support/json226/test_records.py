"""Source-only controls: no native Rust or vendor database invocation."""
import unittest
from records import CASES, JOIN, ORDER, PAIRS, PROFILES, TRAVERSAL, parse_samples, summarize


def stdout(test):
    return ("\nrunning 1 test\n"
            f"test {CASES[test]} ... ok\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.01s\n\n")


def join_lines():
    return "\n".join(f"JOIN kind={kind} n={n} sample={sample} count={24 if n == 128 else 8} ns=100.0000 calls=10 bytes=100"
                     for kind in ("integer", "text", "json") for n in (128, 512) for sample in range(3))


def traversal_lines():
    return "\n".join(f"JSON profile={name} sample={sample} count={count} cmp_ns=20.0000 hash_ns=40.0000 cmp_calls=10 cmp_bytes=100 hash_calls=20 hash_bytes=200"
                     for name, count in PROFILES.items() for sample in range(4))


def observations():
    return [dict(row, sequence=seq, role=role)
            for seq, role in enumerate(ORDER)
            for test, raw in ((JOIN, join_lines()), (TRAVERSAL, traversal_lines()))
            for row in parse_samples(test, stdout(test), raw)]


class Records(unittest.TestCase):
    def test_complete_real_format(self):
        samples = observations()
        results = summarize(samples)
        self.assertTrue(results["passed"])
        self.assertEqual(results["timing_rows"], 400)
        self.assertEqual(len(results["scenarios"]), 14)
        self.assertEqual(results["allocation_probes"], 112)

    def test_malformed_libtest_or_metric_rejected(self):
        for changed in (
            stdout(JOIN).replace(CASES[JOIN], "wrong_case"),
            stdout(JOIN) + "test result: FAILED. 0 passed; 1 failed\n",
            stdout(JOIN).replace("running 1", "running 0"),
        ):
            with self.assertRaises(ValueError):
                parse_samples(JOIN, changed, join_lines())
        for changed in (
            join_lines().replace("100.0000", "100e5", 1),
            join_lines().replace("100.0000", "100.000", 1),
            join_lines().replace("100.0000", "0.0000", 1),
            join_lines().replace("count=24", "count=23", 1),
            join_lines().replace("sample=1", "sample=0", 1),
            "warning: " + join_lines(),
            join_lines() + "\nstray",
            traversal_lines().replace("count=200000", "count=200001", 1),
        ):
            test = TRAVERSAL if changed.startswith("JSON") else JOIN
            with self.assertRaises(ValueError):
                parse_samples(test, stdout(test), changed)

    def test_missing_duplicate_and_role_relabel_rejected(self):
        for altered in (observations()[:-1], observations() + observations()[:1],
                        observations()[::-1]):
            with self.assertRaises(ValueError):
                summarize(altered)
        altered = observations()
        altered[0]["role"] = "candidate"
        with self.assertRaises(ValueError):
            summarize(altered)

    def test_contradictory_allocation_probe_rejected(self):
        lines = join_lines().splitlines()
        lines[1] = lines[1].replace("calls=10", "calls=11")
        with self.assertRaises(ValueError):
            parse_samples(JOIN, stdout(JOIN), "\n".join(lines))
        for metric in ("cmp_calls=10", "cmp_bytes=100", "hash_calls=20", "hash_bytes=200"):
            lines = traversal_lines().splitlines()
            lines[1] = lines[1].replace(metric, metric + "0")
            with self.assertRaises(ValueError):
                parse_samples(TRAVERSAL, stdout(TRAVERSAL), "\n".join(lines))
        rows = observations()
        rows[1]["calls"] += 1
        with self.assertRaises(ValueError):
            summarize(rows)

    def test_single_process_probe_increase_rejected(self):
        rows = observations()
        one = next(x for x in rows if x["role"] == "candidate")
        same_probe = [x for x in rows if all(x[k] == one[k] for k in ("test", "scenario", "sequence"))]
        for row in same_probe:
            row["calls"] += 1
        self.assertFalse(summarize(rows)["passed"])
        for row in same_probe:
            row["calls"] -= 1
            row["bytes"] += 1
        self.assertFalse(summarize(rows)["passed"])

    def test_raw_and_paired_gates_are_independently_required(self):
        for base, candidate in (([14, 13, 2, 5], [11, 10, 14, 6]),
                                ([11, 8, 13, 4], [8, 14, 9, 7])):
            sequence_ns = {seq: time for (b, c), old, new in zip(PAIRS, base, candidate, strict=True)
                           for seq, time in ((b, old), (c, new))}
            rows = observations()
            for row in rows:
                row["ns_x10000"] = sequence_ns[row["sequence"]] * 10_000
            self.assertFalse(summarize(rows)["passed"])

    def test_runtime_limit_exact_boundary(self):
        rows = observations()
        for row in rows:
            if row["role"] == "candidate":
                row["ns_x10000"] = row["ns_x10000"] * 11 // 10
        self.assertTrue(summarize(rows)["passed"])
        for row in rows:
            if row["role"] == "candidate":
                row["ns_x10000"] += 1
        self.assertFalse(summarize(rows)["passed"])


if __name__ == "__main__":
    unittest.main()
