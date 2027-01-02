"""Mode and explicit Cargo-home controls for the CPython Windows evidence path."""
from pathlib import Path
import os
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from compare import cargo_inputs
from evidence import Evidence, file_proof, same_open_file
from test_compare import load_strict


def replace(info, **changes):
    fields = ("st_mode", "st_ino", "st_dev", "st_nlink", "st_size",
              "st_mtime_ns", "st_ctime_ns", "st_file_attributes", "st_reparse_tag")
    return SimpleNamespace(**{name: changes.get(name, getattr(info, name, 0)) for name in fields})


class WindowsIdentity(unittest.TestCase):
    def test_exact_windows_name_derived_execute_mode_only(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            path = root / "tool.exe"
            path.write_bytes(b"synthetic")
            info = replace(path.lstat(), st_mode=0o100777)
            opened = replace(info, st_mode=0o100666)
            self.assertTrue(same_open_file(strict, path, info, opened, windows=True))
            for suffix in ("exe", "EXE", "bat", "cmd", "com"):
                self.assertTrue(same_open_file(strict, root / f"tool.{suffix}", info, opened, windows=True))
            for changed in (
                replace(opened, st_mode=0o100644), replace(opened, st_mode=0o100776),
                replace(opened, st_mode=0o040666), replace(opened, st_ino=info.st_ino+1),
                replace(opened, st_dev=info.st_dev+1), replace(opened, st_nlink=2),
                replace(opened, st_size=info.st_size+1), replace(opened, st_mtime_ns=info.st_mtime_ns+1),
                replace(opened, st_ctime_ns=info.st_ctime_ns+1),
                replace(opened, st_file_attributes=info.st_file_attributes ^ 0x2),
                replace(opened, st_reparse_tag=1),
            ):
                self.assertFalse(same_open_file(strict, path, info, changed, windows=True))
            self.assertFalse(same_open_file(strict, path, opened, info, windows=True))
            self.assertFalse(same_open_file(strict, root / "tool.txt", info, opened, windows=True))
            self.assertFalse(same_open_file(strict, path, info, opened, windows=False))
            # Actual provider ordinary-file proof still governs reparse/link controls.
            if os.name == "nt":
                self.assertFalse(same_open_file(strict, path, info,
                    replace(opened, st_file_attributes=0x400), windows=True))
                proof, _ = file_proof(strict, root, path)
                self.assertEqual(proof["file_identity"][2], path.lstat().st_mode)

    def test_executable_retained_digest_not_just_name_and_mode(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            evidence = Evidence(strict, root)
            path = root / "tool.exe"
            evidence.write(path, b"exact payload")
            path.write_bytes(b"other payload")
            with self.assertRaises(ValueError):
                evidence.proof(path)

    def test_explicit_home_never_evaluates_userprofile_fallback(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            source, role, home = (root / n for n in ("source", "role", "home"))
            for directory in (source, role, home):
                directory.mkdir()

            class NoWindowsEnv:
                @staticmethod
                def compile_environment(env):
                    return {}

            with patch.dict(os.environ, {"CARGO_HOME": str(home)}, clear=True):
                with patch("compare.Path.home", side_effect=AssertionError("must not evaluate fallback")):
                    env, configs = cargo_inputs(source, role, strict, NoWindowsEnv)
            self.assertEqual(env["CARGO_HOME"], str(home))
            self.assertEqual(configs, {})


if __name__ == "__main__":
    unittest.main()
