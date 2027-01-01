"""Source-only negative controls; never run Cargo or fetch a registry."""
from pathlib import Path
import json
import tempfile
import unittest

from compare import ORDER, TEST, HARNESS, parse_samples, summarize, artifact


class ComparatorTests(unittest.TestCase):
    @staticmethod
    def raw():
        return "\n".join(
            f"pool222 sample={i} workers=4 slots=2 ops=16384 ns=1200 calls=2 bytes=16"
            for i in range(8)
        )

    def test_measurements_reject_wrong_shape_and_scope(self):
        raw = self.raw()
        out = "test result: ok. 1 passed; 0 failed; 0 ignored"
        self.assertEqual(len(parse_samples(raw, out)), 8)
        for changed in (raw.replace("ns=1200", "ns=12.00"),
                        raw.replace("ops=16384", "ops=1"), raw.replace("sample=0", "sample=1"),
                        raw + "\nwarning: stray", raw.split("\n", 1)[1]):
            with self.assertRaises(ValueError):
                parse_samples(changed, out)
        with self.assertRaises(ValueError):
            parse_samples(raw, "test result: ok. 0 passed; 0 failed; 1 ignored")

    def test_both_timing_gates_and_allocations_stay_binding(self):
        rows = [{"sequence": i, "role": role, "sample": j,
                 "ns": 100, "calls": 2, "bytes": 16}
                for i, role in enumerate(ORDER) for j in range(8)]
        self.assertTrue(summarize(rows)["passed"])
        for key, value in (("ns", 111), ("calls", 3), ("bytes", 17)):
            changed = [dict(row, **{key: value}) if row["role"] == "candidate" else row
                       for row in rows]
            self.assertFalse(summarize(changed)["passed"])
        swapped = [dict(row, role="candidate") if row["sequence"] == 0 else row for row in rows]
        with self.assertRaises(ValueError):
            summarize(swapped)
        # Raw median can hide a regression in adjacent pairs.
        pair_base = [10, 20, 100, 1000]
        pair_candidate = [14, 28, 102, 1000]
        changed = []
        for row in rows:
            pairs = ((0, 1), (3, 2), (5, 4), (6, 7))
            pair = next(i for i, p in enumerate(pairs) if row["sequence"] in p)
            value = (pair_base if row["role"] == "baseline" else pair_candidate)[pair]
            changed.append(dict(row, ns=value))
        result = summarize(changed)
        self.assertLessEqual(result["runtime_ratio"], 1.10)
        self.assertGreater(result["paired_median"], 1.10)
        self.assertFalse(result["passed"])

    def test_artifact_requires_exact_role_path_and_fresh_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            source = root / "source"
            source.mkdir()
            path = root / "intermediate" / "release" / "deps" / TEST
            path.parent.mkdir(parents=True)
            path.write_bytes(b"binary fixture")
            env = {"CARGO_BUILD_BUILD_DIR": str(root / "intermediate")}
            record = {"reason": "compiler-artifact", "executable": str(path), "fresh": False,
                      "profile": {"opt_level": "3", "test": True},
                      "manifest_path": str(source / "Cargo.toml"),
                      "target": {"name": TEST, "kind": ["test"], "src_path": str(source / HARNESS)}}
            self.assertEqual(artifact(json.dumps(record), source, env)[0], path)
            for changed in (dict(record, fresh=True),
                            dict(record, profile={"opt_level": "0", "test": True}),
                            dict(record, executable=str(root / "missing")),
                            dict(record, manifest_path=str(root / "Cargo.toml"))):
                with self.assertRaises((ValueError, FileNotFoundError)):
                    artifact(json.dumps(changed), source, env)
            with self.assertRaises(ValueError):
                artifact(json.dumps(record) + "\n" + json.dumps(record), source, env)


if __name__ == "__main__":
    unittest.main()
