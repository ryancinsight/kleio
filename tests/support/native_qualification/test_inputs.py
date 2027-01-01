"""Source-only environment and immutable pin negative controls."""
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
from unittest.mock import patch
import unittest

from inputs import cargo_inputs, provider_modules, validate_cargo_configs, PIN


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


if __name__ == "__main__":
    unittest.main()
