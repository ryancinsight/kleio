"""Synthetic launcher controls; neither native tools nor the registry are invoked."""
from pathlib import Path
import sys
import tempfile
import types
from unittest.mock import patch
import unittest

from launcher import (LaunchPolicy, VerifierPolicy, ENV_KEYS, SHARED, acquire_candidate_proof, authorize_verifier, event_identity, private_inventory, sha,
                      stage, validate_policy, verify_adapter_inventory, verify_imports,
                      verify_source_identity, verify_candidate_proof, verify_merge_identity, verify_trusted_environment)

ZERO = "0" * 64
PROVIDER = tuple((SHARED + name + ".py", ZERO)
                 for name in ("candidate_handoff", "evidence", "inputs", "native", "receipts", "workload"))


def fixture():
    return LaunchPolicy("ryancinsight/kleio", "main", "a" * 40, "b" * 40, "c" * 40,
                        "tests/support/pool222/", "tests/support/pool222/launch.py",
                        PROVIDER + (("tests/support/pool222/compare.py", ZERO),
                                    ("tests/support/pool222/test_compare.py", ZERO)),
                        ("test_compare",), 1, "compare", "kleio222-private-")


class Launcher(unittest.TestCase):
    def test_policy_controls(self):
        p = fixture()
        self.assertEqual(len(validate_policy(p, ZERO, ZERO)), 10)
        for changed in (
            p._replace(pins=p.pins + (p.pins[-1],)),
            p._replace(pins=p.pins + (("tests/support/pool222/workload.py", ZERO),)),
            p._replace(pins=p.pins + (("tests/support/pool222/../shadow.py", ZERO),)),
            p._replace(pins=p.pins[1:]), p._replace(tests=("absent",)),
            p._replace(expected_tests=0), p._replace(prefix="../unsafe"),
        ):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                validate_policy(changed, ZERO, ZERO)

    def test_event_provenance(self):
        head, base = "d" * 40, "b" * 40
        env = dict(GITHUB_EVENT_NAME="pull_request", EXPECTED_HEAD=head, EXPECTED_BASE=base,
                   GITHUB_REPOSITORY="ryancinsight/kleio", GITHUB_SHA="c" * 40,
                   GITHUB_WORKFLOW_SHA="d" * 40, GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="1",
                   EXPECTED_TARGET="fixture", RUNNER_OS="fixture")
        event = {"repository": {"full_name": "ryancinsight/kleio"}, "number": 228,
                 "pull_request": {"head": {"sha": head}, "base": {"sha": base, "ref": "main"}}}
        self.assertEqual(event_identity(env, event, fixture())["head"], head)
        for field, wrong in (("EXPECTED_BASE", "f" * 40), ("GITHUB_RUN_ATTEMPT", "0"),
                             ("GITHUB_EVENT_NAME", "pull_request_target"),
                             ("GITHUB_REPOSITORY", "foreign/kleio")):
            with self.subTest(field=field), self.assertRaises(ValueError):
                event_identity({**env, field: wrong}, event, fixture())

    def test_candidate_proof_missing_unqualified_verifier_holds(self):
        with self.assertRaisesRegex(ValueError, "not qualified or pinned"):
            acquire_candidate_proof(fixture(), {}, "c"*40, ZERO)

    def test_candidate_policy_cannot_authorize_its_own_verifier(self):
        verifier = VerifierPolicy("1"*40, "2"*40, (), "adapter",
                                  ".github/workflows/pool-cost.yml", ZERO)
        with self.assertRaisesRegex(ValueError, "not independently authorized"):
            authorize_verifier(fixture()._replace(verifier=verifier), None)
        with self.assertRaises(ValueError):
            authorize_verifier(fixture()._replace(verifier=verifier),
                               verifier._replace(commit="0"*40))
        authorize_verifier(fixture()._replace(verifier=verifier), verifier)

    def test_candidate_proof_binds_event_workflow_and_hidden_source_receipts(self):
        verifier = VerifierPolicy("1"*40, "2"*40,
                                  (("scripts/atlas_guard_candidate.py", ZERO),
                                   (".github/actions/strict_checkout.py", ZERO),
                                   ("scripts/qualification_adapter.py", ZERO)),
                                  "qualification_adapter", ".github/workflows/pool-cost.yml", ZERO)
        base, head, tree, merge, workflow = ("a"*40, "b"*40, "c"*40, "d"*40, "e"*40)
        identity = {"repository": "ryancinsight/kleio", "pr": 228, "event": "pull_request",
                    "run_id": "1", "attempt": "2", "head": head, "pr_base": base,
                    "event_sha": merge, "workflow_sha": workflow}
        ref = "ryancinsight/kleio/.github/workflows/pool-cost.yml@refs/pull/228/merge"
        env = {"GITHUB_WORKFLOW_REF": ref}
        proof = {"repository": "ryancinsight/kleio", "pr": 228, "event": "pull_request",
                 "run_id": "1", "attempt": "2", "event_sha256": ZERO, "head": head,
                 "base": base, "current_base": base, "merge": merge, "parents": [base, head],
                 "merge_tree": tree, "head_tree": tree, "workflow_sha": workflow,
                 "workflow_ref": ref, "workflow_sha256": ZERO, "verifier_commit": "1"*40,
                 "verifier_tree": "2"*40, "verifier_source_sha256": dict(verifier.pins),
                 "strict_head_checkout": True, "strict_merge_checkout": True}
        self.assertEqual(verify_candidate_proof(proof, identity, tree, verifier, env, ZERO), proof)
        for suffix in ("refs/pull/229/merge", "refs/heads/main", "refs/pull/228/head"):
            with self.assertRaises(ValueError):
                verify_candidate_proof(proof, identity, tree, verifier,
                                       {"GITHUB_WORKFLOW_REF": ref.split("@")[0]+"@"+suffix}, ZERO)
        mutations = {"repository": "another/kleio", "pr": 229, "event": "pull_request_target",
                     "run_id": "2", "attempt": "1", "event_sha256": "1"*64, "head": "0"*40,
                     "base": "0"*40, "current_base": head, "merge": head, "parents": [head, base],
                     "merge_tree": "0"*40, "head_tree": "0"*40, "workflow_sha": merge,
                     "workflow_ref": "other/workflow", "workflow_sha256": "1"*64,
                     "verifier_commit": "0"*40, "verifier_tree": "0"*40,
                     "verifier_source_sha256": {}, "strict_head_checkout": False,
                     "strict_merge_checkout": 1}
        for field, wrong in mutations.items():
            with self.subTest(field=field), self.assertRaises(ValueError):
                verify_candidate_proof({**proof, field: wrong}, identity, tree, verifier, env, ZERO)
        for field in proof:
            with self.subTest(missing=field), self.assertRaises(ValueError):
                verify_candidate_proof({key: value for key, value in proof.items() if key != field},
                                       identity, tree, verifier, env, ZERO)

    def test_trusted_environment_exactly_rechecked(self):
        captured = {key: "original-" + key for key in ENV_KEYS}
        verify_trusted_environment(dict(captured), captured)
        for key in captured:
            with self.subTest(key=key), self.assertRaises(ValueError):
                verify_trusted_environment({**captured, key: "mutated"}, captured)
            with self.assertRaises(ValueError):
                verify_trusted_environment({k: v for k, v in captured.items() if k != key}, captured)

    def test_merge_workflow_identity_at_each_boundary(self):
        raw = b"exact workflow source"
        verifier = VerifierPolicy("1"*40, "2"*40, (), "adapter",
                                  ".github/workflows/pool-cost.yml", sha(raw))
        tree, merge, workflow = "a"*40, "b"*40, "c"*40
        identity = {"event_sha": merge, "workflow_sha": workflow}
        revisions = {"HEAD": merge, "HEAD^{tree}": tree, workflow+"^{commit}": workflow}
        with patch("launcher.revision", side_effect=lambda _, spec: revisions[spec]), \
                patch("launcher.committed", return_value=raw) as blob:
            verify_merge_identity(None, identity, tree, verifier)
            for key in revisions:
                original = revisions[key]
                revisions[key] = "0"*40
                with self.assertRaises(ValueError):
                    verify_merge_identity(None, identity, tree, verifier)
                revisions[key] = original
            blob.return_value = b"mutated workflow source"
            with self.assertRaises(ValueError):
                verify_merge_identity(None, identity, tree, verifier)

    def test_provider_base_ancestry_and_tree(self):
        p = fixture()
        head = "d" * 40
        base = "e" * 40
        tree = "f" * 40
        identity = {"head": head, "pr_base": base}
        revisions = {"HEAD": head, base + "^{tree}": p.provider_tree,
                     p.provider_commit + "^{tree}": p.provider_tree, "HEAD^{tree}": tree}
        merges = {(base, head): base, (p.historical, base): p.historical}
        def read_revision(_, spec):
            return revisions[spec]
        def read_git(_, cmd, *args):
            self.assertEqual(cmd, "merge-base")
            return (merges[args] + "\n").encode()
        with patch("launcher.revision", side_effect=read_revision), patch("launcher.git", side_effect=read_git):
            self.assertEqual(verify_source_identity(None, identity, p), tree)
            for key in ("HEAD", base + "^{tree}", p.provider_commit + "^{tree}"):
                saved = revisions[key]
                revisions[key] = "0" * 40
                with self.assertRaises(ValueError):
                    verify_source_identity(None, identity, p)
                revisions[key] = saved
            merges[(base, head)] = "0" * 40
            with self.assertRaises(ValueError):
                verify_source_identity(None, identity, p)

    def test_inventory_and_pinned_bytes(self):
        p = fixture()
        pins = validate_policy(p, ZERO, ZERO)
        entries = [b"100644 blob " + b"1" * 40 + b"\t" + path.encode()
                   for path in pins if path.startswith(p.adapter_prefix)]
        with patch("launcher.git", return_value=b"\0".join(entries) + b"\0"):
            verify_adapter_inventory(None, "", p, pins)
        for changed in (entries[:-1], entries + [entries[0]],
                        entries + [b"100644 blob " + b"1" * 40 + b"\t"
                                   + (p.adapter_prefix + "foreign.py").encode()]):
            with patch("launcher.git", return_value=b"\0".join(changed) + b"\0"):
                with self.assertRaises(ValueError):
                    verify_adapter_inventory(None, "", p, pins)
        with tempfile.TemporaryDirectory() as temp:
            private = Path(temp).resolve()
            data = b"fixture = True\n"
            with patch("launcher.committed", return_value=data):
                with self.assertRaises(ValueError):
                    stage(private, None, "", {"path/fixture.py": ZERO})
                expected = stage(private, None, "", {"path/fixture.py": sha(data)})
            snapshot = private_inventory(private, expected)
            replacement = private / "replacement.py"
            replacement.write_bytes(data)
            replacement.replace(private / "fixture.py")
            self.assertNotEqual(private_inventory(private, expected), snapshot)
            (private / "__pycache__").mkdir()
            with self.assertRaises(ValueError):
                private_inventory(private, expected)
            (private / "__pycache__").rmdir()
            (private / "fixture.py").write_bytes(b"changed")
            with self.assertRaises(ValueError):
                private_inventory(private, expected)

    def test_imports_require_original_live_module(self):
        name = "launcher_fixture"
        private = Path("/private-source")
        original = types.ModuleType(name)
        original.__file__ = str(private / (name + ".py"))
        replacement = types.ModuleType(name)
        replacement.__file__ = original.__file__
        loaded = {}
        with patch.dict(sys.modules, {name: original}):
            verify_imports(private, (name,), loaded)
            sys.modules[name] = replacement
            with self.assertRaises(ValueError):
                verify_imports(private, (name,), loaded)
            del sys.modules[name]
            with self.assertRaises(ValueError):
                verify_imports(private, (name,), loaded)
        with patch.dict(sys.modules, {name: replacement}):
            replacement.__file__ = "foreign.py"
            with self.assertRaises(ValueError):
                verify_imports(private, (name,), {})


if __name__ == "__main__":
    unittest.main()
