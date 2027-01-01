"""Source-only environment and immutable pin negative controls."""
import os
import subprocess
import sys
import types
from pathlib import Path
import tempfile
from types import SimpleNamespace
from unittest.mock import patch
import unittest

from inputs import cargo_inputs, provider_modules, validate_cargo_configs, prepare_overlay, git, revision, sha, PIN


class Inputs(unittest.TestCase):
    def test_registry_and_compiler_overrides_rejected_before_output(self):
        for key in ("CARGO_BUILD_TARGET", "RUSTFLAGS", "CARGO_SOURCE_REPLACEMENT", "CC"):
            with self.subTest(key=key), patch.dict(os.environ, {key: "override"}, clear=True):
                with self.assertRaisesRegex(ValueError, "unexpected inherited"):
                    cargo_inputs(None, None, None, None)

    def test_exact_fresh_outputs_and_offline_compile_controls(self):
        class Strict:
            @staticmethod
            def _ordinary(info, directory):
                return directory

            @staticmethod
            def external_directory(root, output):
                if output.is_relative_to(root):
                    raise AssertionError("source/output alias")

        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp).resolve()
            root, role, home = (directory / x for x in ("source", "role", "home"))
            root.mkdir()
            role.mkdir()
            adapter = SimpleNamespace(compile_environment=lambda _env: {})
            with patch.dict(os.environ, {"CARGO_HOME": str(home)}, clear=True), \
                    patch("inputs.cargo_configs", return_value={"fixture": "proof"}):
                env, configs = cargo_inputs(root, role, Strict(), adapter)
                self.assertEqual(configs, {"fixture": "proof"})
                self.assertEqual(env["CARGO_NET_OFFLINE"], "true")
                self.assertEqual(env["CARGO_INCREMENTAL"], "0")
                self.assertEqual(env["GIT_NO_LAZY_FETCH"], "1")
                self.assertTrue(home.is_dir())
                self.assertEqual(env["CARGO_TARGET_DIR"], str(role / "target"))
                self.assertEqual(env["CARGO_BUILD_BUILD_DIR"], str(role / "intermediate"))
                self.assertFalse(any((role / "target").iterdir()))
                self.assertFalse(any((role / "intermediate").iterdir()))
                with self.assertRaises(FileExistsError):
                    cargo_inputs(root, role, Strict(), adapter)
            with patch("inputs.cargo_configs", return_value={"fixture": "changed"}):
                with self.assertRaisesRegex(ValueError, "Cargo config inventory"):
                    validate_cargo_configs(root, home, configs, Strict())

    def test_provider_rejects_revision_and_blob_drift_before_import(self):
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp).resolve()
            with patch("inputs.revision", return_value="foreign"):
                with self.assertRaisesRegex(ValueError, "provider revision drift"):
                    provider_modules(None, None, run, "base")
            self.assertFalse((run / "providers").exists())
            with patch("inputs.revision", return_value=PIN), \
                    patch("inputs.blob", return_value=b"foreign"):
                with self.assertRaisesRegex(ValueError, "provider content drift"):
                    provider_modules(None, None, run, "base")
            self.assertFalse(any((run / "providers").iterdir()))


    def test_runtime_provider_shadow_rejected_preimport(self):
        # Shadow detection is before executing any runtime provider module.
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp).resolve()
            with patch("inputs.revision", return_value=PIN), \
                    patch("inputs.blob", return_value=b"fixture"), \
                    patch("inputs.PROVIDERS", {"fixture.py": "same"}), \
                    patch.dict(sys.modules, {"process_tree": types.ModuleType("process_tree")}):
                # A local synthetic digest function needs to return the two
                # existing pins as the output_epoch and Windows blobs arrive.
                values = iter(("same",
                               "e185b16719dcda9c8169d8f3457e75732af5508abafa465786e6678da4d02e8e",
                               "92754f310ce14f8ed687f3ef88f378e1fc5d75b6491936463a01dc97ca0e37cd"))
                with patch("inputs.sha", side_effect=lambda _: next(values)):
                    with self.assertRaisesRegex(ValueError, "runtime provider import shadow"):
                        provider_modules(None, None, run, "base")

    def test_historical_overlay_only_reviewed_test_blobs(self):
        class Strict:
            @staticmethod
            def strict_checkout(root, commit, required):
                if revision(root) != commit or git(root, "status", "--porcelain"):
                    raise ValueError("fixture source drift")
                for name in required:
                    if not (root / name).is_file():
                        raise ValueError("required file absent")

        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp).resolve()
            candidate, baseline = path / "candidate", path / "baseline"
            subprocess.check_call(["git", "init", "-q", str(candidate)])
            for key, value in (("user.name", "Fixture"), ("user.email", "fixture@example.invalid"),
                               ("commit.gpgsign", "false"), ("core.autocrlf", "false")):
                git(candidate, "config", key, value)
            (candidate / "Cargo.toml").write_bytes(b"fixture")
            (candidate / "Cargo.lock").write_bytes(b"fixture lock")
            git(candidate, "add", ".")
            git(candidate, "commit", "-qm", "base")
            base = revision(candidate)
            subprocess.check_call(["git", "clone", "-q", "--local", str(candidate), str(baseline)])
            git(baseline, "config", "core.autocrlf", "false")
            source = "tests/fixtures/adapter.rs"
            target = "tests/case.rs"
            (candidate / source).parent.mkdir(parents=True)
            data = b"fn fixture() {}\n"
            (candidate / source).write_bytes(data)
            git(candidate, "add", source)
            git(candidate, "commit", "-qm", "test")
            head = revision(candidate)
            run = lambda files: prepare_overlay(Strict(), baseline, candidate, base, head, files,
                                                 author="Fixture", message="test overlay",
                                                 date="2027-01-01T00:00:00Z")
            for files in (((target, source, "0"*64),),
                          (("Cargo.toml", source, sha(data)),),
                          ((target, source, sha(data)), (target, source, sha(data)))):
                with self.assertRaises(ValueError):
                    run(files)
                self.assertEqual(revision(baseline), base)
                self.assertEqual(git(baseline, "status", "--porcelain"), b"")
            commit = run(((target, source, sha(data)),))
            self.assertEqual(git(baseline, "diff", "--name-status", base, commit), b"A\ttests/case.rs\n")
            self.assertEqual(git(baseline, "show", commit + ":" + target), data)
            self.assertEqual(git(baseline, "show", commit + ":Cargo.toml"), b"fixture")


if __name__ == "__main__":
    unittest.main()
