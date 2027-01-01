"""Receipt key mutation controls; mock only file/native proof seams."""
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch
import copy
import unittest

from receipts import ReceiptRoster
from test_native import POOL

OTHER = replace(POOL, target="json_join_cost_226", harness="tests/json_join_cost_226.rs",
                case="paired_join_cost", filtered=1)


class EvidenceFixture:
    def __init__(self):
        self.data = {}

    def proof(self, path):
        return {"sha256": str(path)}

    def read(self, path):
        return b"compiler fixture"

    def write_json(self, path, value):
        self.data[path] = copy.deepcopy(value)

    def read_json(self, path):
        return self.data[path]

    def verify_all(self):
        pass


class Receipts(unittest.TestCase):
    def setUp(self):
        self.evidence = EvidenceFixture()
        self.run = {"nonce": "fixture"}
        self.roster = ReceiptRoster(self.evidence, object(), Path("/run"), self.run,
                                    "fixture-host", ("baseline", "candidate"),
                                    (POOL, OTHER), lambda *args: None)
        self.bindings = {}
        self.mock = patch("receipts.artifact", side_effect=self.artifact)
        self.proof = patch("receipts.binary_proof", side_effect=self.binary_proof)
        self.mock.start()
        self.proof.start()
        self.addCleanup(self.mock.stop)
        self.addCleanup(self.proof.stop)

    def artifact(self, lines, root, env, host, test):
        path = root / test.target
        return path, {"profile": {"test": True}, "features": []}

    def binary_proof(self, path, host, strict, run):
        return {"sha256": str(path), "file_identity": [str(path), 1]}

    def add(self, role, test, mutate=lambda value: None):
        root = Path("/") / role
        env = {"CARGO_TARGET_DIR": str(root / "target"),
               "CARGO_BUILD_BUILD_DIR": str(root / "intermediate")}
        log = root / test.target / "build.jsonl"
        receipt_path = root / test.target / "receipt.json"
        artifact, record = self.artifact("", root, env, "", test)
        proof = self.binary_proof(artifact, "", "", "")
        identity = {k: role for k in ("commit", "production", "tree",
                                      "lock", "allocator", "toolchain", "role")}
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
        receipt = self.roster.capture_binding("candidate", OTHER)
        self.assertEqual(receipt["test"], OTHER.target)
        with self.assertRaises(ValueError):
            self.roster.capture_binding("candidate", replace(OTHER, case="different"))
        with self.assertRaises(ValueError):
            self.roster.capture_binding("foreign", OTHER)

    def test_wrong_run_role_and_command(self):
        for mutate in (
            lambda r: r.update(run={"nonce": "foreign"}),
            lambda r: r["identity"].update(role="candidate"),
            lambda r: r.update(command=OTHER.command()),
            lambda r: r.update(artifact_sha256="substitution"),
        ):
            with self.assertRaises(ValueError):
                self.add("baseline", POOL, mutate)

    def test_retained_receipt_changed(self):
        self.populate()
        path = self.bindings["baseline", POOL.target]
        self.evidence.data[path]["identity"]["lock"] = "changed"
        with self.assertRaises(ValueError):
            self.roster.verify_all()

    def test_same_role_lock_drift(self):
        self.add("baseline", POOL)
        self.add("baseline", OTHER, lambda r: r["identity"].update(lock="foreign"))
        self.add("candidate", POOL)
        self.add("candidate", OTHER)
        with self.assertRaises(ValueError):
            self.roster.verify_all()


if __name__ == "__main__":
    unittest.main()
