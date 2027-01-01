"""Receipt key mutation controls; mock only file/native proof seams."""
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch
import copy
import hashlib
import unittest

from receipts import ReceiptRoster, SourceBinding
from test_native import POOL

OTHER = replace(POOL, target="json_join_cost_226", harness="tests/json_join_cost_226.rs",
                case="paired_join_cost", filtered=0)
ROLES = ("baseline", "candidate")
TESTS = (POOL, OTHER)
ORDER = tuple((role, test.target) for role in ("baseline", "candidate", "candidate", "baseline",
                                               "candidate", "baseline", "baseline", "candidate")
              for test in TESTS)
FIXTURE = Path(Path.cwd().anchor) / "kleio-receipt-fixture"
RUN = FIXTURE / "run"


def sources():
    return tuple(SourceBinding(role, test.target, FIXTURE / role,
                               c * 40, c * 40, c * 40, "1" * 64, "2" * 64, "3" * 64,
                               h * 64)
                 for role, c in zip(ROLES, "ab") for test, h in zip(TESTS, "45"))


class EvidenceFixture:
    def __init__(self):
        self.data = {}
        self.raw = {}

    def proof(self, path):
        path = Path(path)
        return {"sha256": hashlib.sha256(self.raw.get(path, str(path).encode())).hexdigest()}

    def read(self, path):
        return self.raw.get(path, b"compiler fixture")

    def write_json(self, path, value):
        if path in self.data:
            raise ValueError("duplicate evidence path")
        self.data[path] = copy.deepcopy(value)

    def read_json(self, path):
        return self.data[path]

    def verify_all(self):
        pass


class Receipts(unittest.TestCase):
    def setUp(self):
        self.evidence = EvidenceFixture()
        self.run = {"nonce": "fixture"}
        self.roster = self.new_roster()
        self.bindings = {}
        self.mock = patch("receipts.artifact", side_effect=self.artifact)
        self.proof = patch("receipts.binary_proof", side_effect=self.binary_proof)
        self.mock.start()
        self.proof.start()
        self.addCleanup(self.mock.stop)
        self.addCleanup(self.proof.stop)

    def new_roster(self, expected=None, callback=lambda *args: True, order=ORDER):
        return ReceiptRoster(self.evidence, object(), RUN, self.run,
                             "fixture-host", ROLES, TESTS, sources() if expected is None else expected,
                             order, callback)

    def artifact(self, lines, root, env, host, test):
        path = root / test.target
        return path, {"profile": {"test": True}, "features": []}

    def binary_proof(self, path, host, strict, run):
        return {"sha256": str(path), "file_identity": [str(path), 1]}

    def add(self, role, test, mutate=lambda value: None, override_root=None):
        root = FIXTURE / role if override_root is None else override_root
        env = {"CARGO_TARGET_DIR": str(root / "target"),
               "CARGO_BUILD_BUILD_DIR": str(root / "intermediate")}
        log = root / test.target / "build.jsonl"
        receipt_path = root / test.target / "receipt.json"
        artifact, record = self.artifact("", root, env, "", test)
        proof = self.binary_proof(artifact, "", "", "")
        identity = next(s.identity() for s in sources() if (s.role, s.target) == (role, test.target))
        receipt = {"run": self.run, "identity": identity, "command": test.command(),
                   "output": env, "build_proof": self.evidence.proof(log),
                   "build_stderr_proof": self.evidence.proof(log.with_suffix(".jsonl.stderr")),
                   "artifact": str(artifact), "artifact_proof": proof,
                   "artifact_sha256": proof["sha256"], "compiler_record": record,
                   "versions": {}, "toolchain_files": {}, "compile_control_sha256": {}}
        mutate(receipt)
        self.roster.add(role, test, root, env, log, receipt_path, receipt)
        self.bindings[role, test.target] = receipt_path

    def populate(self):
        for role in self.roster.roles:
            for test in self.roster.tests.values():
                self.add(role, test)

    def raw(self, seq, role, test):
        out = RUN / f"{seq}.stdout"
        err = RUN / f"{seq}.stderr"
        self.evidence.raw[out] = (
            f"\nrunning 1 test\ntest {test.case} ... ok\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
            f"{test.filtered} filtered out; finished in 0.01s\n\n").encode()
        self.evidence.raw[err] = b"raw fixture"
        return test.invocation(FIXTURE / role / test.target), out, err

    def capture(self, seq, role, test):
        cmd, out, err = self.raw(seq, role, test)
        return self.roster.record_capture(seq, role, test, cmd, out, err,
                                          RUN / f"{seq}.receipt.json")

    def test_incomplete_duplicate_and_valid_captures(self):
        self.add("baseline", POOL)
        with self.assertRaises(ValueError):
            self.roster.verify_all()
        with self.assertRaises(ValueError):
            self.add("baseline", POOL)
        self.add("baseline", OTHER)
        self.add("candidate", POOL)
        self.add("candidate", OTHER)
        self.assertEqual(len(self.roster.verify_all()), 4)
        cmd, out, err = self.raw(1, "baseline", OTHER)
        receipt = self.roster.capture_binding(1, "baseline", OTHER, cmd, out, err)
        self.assertEqual(receipt["test"], OTHER.target)
        with self.assertRaises(ValueError):
            self.roster.capture_binding(1, "baseline", replace(OTHER, case="different"), cmd, out, err)
        with self.assertRaises(ValueError):
            self.roster.capture_binding(1, "foreign", OTHER, cmd, out, err)

    def test_wrong_run_role_command_and_source(self):
        for mutate in (
            lambda r: r.update(run={"nonce": "foreign"}),
            lambda r: r["identity"].update(role="candidate"),
            lambda r: r.update(command=OTHER.command()),
            lambda r: r.update(artifact_sha256="substitution"),
            lambda r: r["identity"].update(commit="f" * 40),
            lambda r: r["identity"].update(harness="0" * 64),
            lambda r: r["identity"].update(lock="0" * 64),
        ):
            with self.assertRaises(ValueError):
                self.add("baseline", POOL, mutate)
        with self.assertRaises(ValueError):
            self.add("baseline", POOL, override_root=FIXTURE / "substitute")

    def test_retained_receipt_changed(self):
        self.populate()
        path = self.bindings["baseline", POOL.target]
        self.evidence.data[path]["identity"]["lock"] = "changed"
        with self.assertRaises(ValueError):
            self.roster.verify_all()

    def test_expected_roster_common_invariants(self):
        expected = sources()
        for field, value in (("lock", "a" * 64), ("allocator", "a" * 64),
                             ("toolchain", "a" * 64), ("harness", "a" * 64),
                             ("root", FIXTURE / "foreign"), ("tree", "d" * 40)):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.new_roster(expected=expected[:-1] + (replace(expected[-1], **{field: value}),))
        with self.assertRaises(ValueError):
            self.new_roster(expected=expected[:-1])
        with self.assertRaises(ValueError):
            self.new_roster(expected=expected + (expected[0],))
        with self.assertRaises(ValueError):
            self.new_roster(order=ORDER[:-1])
        for order in (ORDER[:4], ORDER[:-2], tuple(reversed(ORDER)),
                      ORDER[:2] + ORDER[:2] + ORDER[4:],
                      tuple((role, target) for role, target in ORDER if role == "baseline")):
            with self.subTest(order=order), self.assertRaises(ValueError):
                self.new_roster(order=order)

    def test_callback_false_unexpected_or_state_mutation_rejected(self):
        def mutate_env(role, test, root, env, receipt):
            env["CARGO_TARGET_DIR"] = "/foreign"
            return True

        def mutate_receipt(role, test, root, env, receipt):
            receipt["identity"]["lock"] = "changed"
            return True

        for callback in (lambda *args: False, lambda *args: None, lambda *args: 1,
                         mutate_env, mutate_receipt):
            with self.subTest(callback=callback):
                self.roster = self.new_roster(callback=callback)
                with self.assertRaises(ValueError):
                    self.add("baseline", POOL)
                self.assertFalse(self.roster.records)

    def test_callback_changes_native_or_retained_build(self):
        # Existing patch object is live; use a nested proof seam only for the
        # single test. The first read has original identity, the second does not.
        calls = []

        def proof(path, host, strict, run):
            calls.append(path)
            if len(calls) > 1:
                return {"sha256": "changed", "file_identity": [2, 3]}
            return self.binary_proof(path, host, strict, run)

        with patch("receipts.binary_proof", side_effect=proof), self.assertRaises(ValueError):
            self.add("baseline", POOL)
        self.assertFalse(self.roster.records)

        def mutate_build(role, test, root, env, receipt):
            self.evidence.raw[root / test.target / "build.jsonl"] = b"changed"
            return True

        self.roster = self.new_roster(callback=mutate_build)
        with self.assertRaises(ValueError):
            self.add("baseline", POOL)
        self.assertFalse(self.roster.records)

    def test_capture_invocation_sequence_filter_and_raw_replay(self):
        self.populate()
        cmd, out, err = self.raw(0, "baseline", POOL)
        with self.assertRaises(ValueError):
            self.roster.capture_binding(0, "baseline", POOL, cmd + ["--skip", "x"], out, err)
        with self.assertRaises(ValueError):
            self.roster.record_capture(1, "baseline", OTHER, *self.raw(1, "baseline", OTHER),
                                       RUN / "1.receipt.json")
        self.evidence.raw[out] = self.evidence.raw[out].replace(b"1 filtered", b"2 filtered")
        with self.assertRaises(ValueError):
            self.roster.capture_binding(0, "baseline", POOL, cmd, out, err)
        self.capture(0, "baseline", POOL)
        with self.assertRaises(ValueError):
            self.roster.replay_captures()
        for seq, (role, target) in enumerate(ORDER[1:], 1):
            self.capture(seq, role, self.roster.tests[target])
        replay = self.roster.replay_captures()
        self.assertEqual(len(replay), len(ORDER))
        self.assertEqual(replay[0][0]["invocation"], cmd)
        self.assertEqual(replay[0][0]["case"], POOL.case)
        self.assertEqual(replay[0][0]["filtered"], POOL.filtered)
        self.evidence.raw[err] = b"tampered raw"
        with self.assertRaises(ValueError):
            self.roster.replay_captures()


if __name__ == "__main__":
    unittest.main()
