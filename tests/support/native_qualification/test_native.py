"""Source-only controls; no compiler, network or remote operations."""
from dataclasses import FrozenInstanceError, replace
from pathlib import PurePosixPath
import json
import unittest

from native import TestDescriptor, PROFILE, compiler_artifact, HOSTS, source_uri

POOL = TestDescriptor("kleio-db", "0.1.0", "connection_pool_contention_222",
                      "tests/connection_pool_contention_222.rs",
                      "warm_four_worker_two_slot_contention", 1)
SOURCE = PurePosixPath("/private/source")
OUTPUT = "/private/evidence/intermediate"


def good(test=POOL):
    target = {"name": test.target, "kind": ["test"], "crate_types": ["bin"],
              "edition": test.edition, "doc": False, "doctest": False, "test": True,
              "src_path": str(SOURCE / test.harness)}
    return {"reason": "compiler-artifact", "fresh": False, "profile": dict(PROFILE),
            "features": list(test.features), "target": target,
            "package_id": f"path+{source_uri(SOURCE, HOSTS[0])}#{test.package}@{test.version}",
            "manifest_path": str(SOURCE / test.manifest),
            "executable": OUTPUT + "/release/deps/" + test.target + "-0123456789abcdef"}


def log(*records):
    return "\n".join(json.dumps(r) for r in (*records, {"reason": "build-finished", "success": True}))


class Native(unittest.TestCase):
    def verify(self, records, test=POOL):
        return compiler_artifact(records, SOURCE, OUTPUT, HOSTS[0], test)

    def test_descriptor_is_frozen_and_exact_command(self):
        with self.assertRaises(FrozenInstanceError):
            POOL.target = "foreign"
        self.assertEqual(POOL.command(), ["cargo", "test", "--locked", "--offline", "--release",
                         "-p", "kleio-db", "--test", POOL.target, "--no-default-features",
                         "--no-run", "--message-format=json"])
        for override in ({"harness": "../foreign.rs"}, {"target": "../foreign"},
                         {"filtered": True}, {"features": ("b", "a")},
                         {"profile": (("test", True),)}):
            with self.subTest(override=override), self.assertRaises(ValueError):
                replace(POOL, **override)

    def test_single_exact_artifact(self):
        r = good()
        path, actual = self.verify(log(r))
        self.assertEqual(str(path), r["executable"])
        self.assertEqual(actual, r)
        with self.assertRaises(ValueError):
            self.verify(log(r, r))
        with self.assertRaises(ValueError):
            self.verify(json.dumps(r))
        with self.assertRaises(ValueError):
            self.verify(log(r) + "\n" + json.dumps(r))
        with self.assertRaises(ValueError):
            self.verify(log(r).replace('"success": true', '"success": false'))
        with self.assertRaises(ValueError):
            self.verify(log(r).replace('"fresh": false', '"fresh": false, "fresh": false'))

    def test_different_source_target_and_output_are_not_interchangeable(self):
        for key, value in (("manifest_path", "/other/Cargo.toml"), ("fresh", True),
                           ("features", ["unexpected"]), ("package_id", "path+file:///other#kleio-db@0.1.0"),
                           ("executable", "/other/release/deps/" + POOL.target + "-0123456789abcdef")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.verify(log({**good(), key: value}))
        for key, value in (("src_path", "/foreign/tests/source.rs"), ("name", "other"),
                           ("edition", "2024"), ("test", False)):
            r = good()
            r["target"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.verify(log(r))
        r = good()
        r["profile"]["debug_assertions"] = 0
        with self.assertRaises(ValueError):
            self.verify(log(r))

    def test_second_descriptor_cannot_accept_first_artifact(self):
        other = replace(POOL, target="json_join_cost_226", harness="tests/json_join_cost_226.rs",
                        case="paired_join_cost", filtered=0)
        self.assertEqual(self.verify(log(good(other)), other)[1], good(other))
        with self.assertRaises(ValueError):
            self.verify(log(good()), other)
        with self.assertRaises(ValueError):
            self.verify(log(good(other)), POOL)
        traversal = replace(POOL, target="json_structural_allocation",
                            harness="tests/json_structural_allocation.rs",
                            case="paired_json_traversal", filtered=1)
        for test in (other, traversal):
            out = (f"\nrunning 1 test\ntest {test.case} ... ok\n\n"
                   "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                   f"{test.filtered} filtered out; finished in 0.01s\n\n")
            test.check_libtest(out)
            with self.assertRaises(ValueError):
                test.check_libtest(out.replace(f"{test.filtered} filtered", f"{test.filtered + 1} filtered"))

    def test_libtest_exact_filter(self):
        line = ("\nrunning 1 test\ntest " + POOL.case + " ... ok\n\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                "1 filtered out; finished in 0.03s\n\n")
        POOL.check_libtest(line)
        for replacement in (("1 filtered", "2 filtered"), ("1 passed", "2 passed"),
                            (POOL.case, "unrelated"), ("... ok", "... ignored")):
            with self.subTest(replacement=replacement), self.assertRaises(ValueError):
                POOL.check_libtest(line.replace(*replacement))


if __name__ == "__main__":
    unittest.main()
