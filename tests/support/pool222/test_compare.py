"""Source-only negative controls; never run Cargo or fetch a registry."""
from pathlib import Path
import hashlib
import subprocess
import types
import json
import os
import tempfile
import unittest
from unittest.mock import patch

from compare import PIN, blob, revision, cargo_inputs, cargo_configs, validate_cargo_configs, ensure_cargo_home
from records import (
    ORDER, TEST, CASE, HARNESS, HOSTS, PROFILE, artifact, binary_proof,
    parse_samples, parse_warm, summarize, validate_toolchain,
)
from evidence import Evidence


def stdout():
    return (f"\nrunning 1 test\ntest {CASE} ... ok\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; "
            "finished in 0.13s\n\n")


STRICT_RELATIVE = ".github/actions/crate-release-identity/strict_checkout.py"
STRICT_SHA = "b940c7f106d8b9cf576523eeea202eeb5410bbfc5deff30f705a937e06cb550e"


def committed_provider(atlas, pin, expected):
    if revision(atlas) != pin:
        raise ValueError("strict provider revision drift")
    data = blob(atlas, pin, STRICT_RELATIVE)
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError("strict provider committed bytes drift")
    return data


def load_strict():
    path = Path(os.environ.get(
        "ATLAS_PROVIDER_TEST_PATH", "../atlas-provider/" + STRICT_RELATIVE,
    )).resolve(strict=True)
    atlas = path.parents[3]
    # Git may materialize CRLF on Windows. Use the same exact committed
    # provider bytes as production, not the platform-dependent working file.
    data = committed_provider(atlas, PIN, STRICT_SHA)
    module = types.ModuleType("strict_fixture")
    exec(compile(data, str(path), "exec"), module.__dict__)
    return module


class ComparatorTests(unittest.TestCase):
    @staticmethod
    def raw():
        return "\n".join(
            f"pool222 sample={i} workers=4 slots=2 ops=16384 ns=1200 calls=2 bytes=16 "
            "w0=1:8 w1=1:8 w2=0:0 w3=0:0" for i in range(8)
        )

    def test_provider_controls_use_exact_git_blob_not_worktree_line_endings(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            subprocess.check_call(["git", "init", "-q", str(root)])
            path = root / STRICT_RELATIVE
            path.parent.mkdir(parents=True)
            exact = b"fixture = True\n"
            path.write_bytes(exact)
            subprocess.check_call(["git", "-C", str(root), "-c", "core.autocrlf=false",
                                   "add", STRICT_RELATIVE])
            subprocess.check_call(["git", "-C", str(root), "-c", "core.hooksPath=/dev/null",
                                   "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                                   "commit", "-qm", "provider fixture"])
            pin = revision(root)
            digest = hashlib.sha256(exact).hexdigest()
            path.write_bytes(exact.replace(b"\n", b"\r\n"))
            self.assertNotEqual(path.read_bytes(), exact)
            self.assertEqual(committed_provider(root, pin, digest), exact)
            with self.assertRaises(ValueError):
                committed_provider(root, pin, "0" * 64)
            with self.assertRaises(ValueError):
                committed_provider(root, "0" * 40, digest)

    def test_fresh_cargo_home_is_created_before_config_binding_without_aliases(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            home = root / "fresh-cargo"
            self.assertFalse(home.exists())
            self.assertEqual(ensure_cargo_home(home, strict), home)
            self.assertTrue(home.is_dir())
            self.assertEqual(ensure_cargo_home(home, strict), home)
            with self.assertRaises(FileNotFoundError):
                ensure_cargo_home(root / "missing-parent" / "cargo", strict)
            if os.name != "nt":
                alias = root / "dangling"
                alias.symlink_to(root / "not-created", target_is_directory=True)
                with self.assertRaises((ValueError, FileNotFoundError)):
                    ensure_cargo_home(alias, strict)
                self.assertFalse((root / "not-created").exists())
                alias.unlink()
                alias.symlink_to(home, target_is_directory=True)
                with self.assertRaises(ValueError):
                    ensure_cargo_home(alias, strict)

    def test_measurement_envelope_and_worker_totals(self):
        raw = self.raw()
        out = stdout()
        self.assertEqual(len(parse_samples(raw, out)), 8)
        for changed in (raw.replace("ns=1200", "ns=12.00"),
                        raw.replace("ops=16384", "ops=1"), raw.replace("sample=0", "sample=1"),
                        raw + "\nwarning: stray", raw.split("\n", 1)[1],
                        raw.replace("w0=1:8", "w0=1:80"), raw.replace("w3=0:0", "w3=1:0")):
            with self.assertRaises(ValueError):
                parse_samples(changed, out)
        for changed in (out.replace(CASE, "another_test"), out.replace("running 1", "running 0"),
                        "1 passed; 0 failed; 0 ignored", out + out,
                        out + "test result: FAILED. 0 passed; 1 failed", out.replace("1 passed", "0 passed")):
            with self.assertRaises(ValueError):
                parse_samples(raw, changed)

    def test_no_individual_or_paired_allocation_regression_can_hide_in_median(self):
        rows = [{"sequence": sequence, "role": role, "sample": sample,
                 "ns": 100, "calls": 2, "bytes": 16,
                 "workers": [{"calls": 1, "bytes": 8}, {"calls": 1, "bytes": 8},
                             {"calls": 0, "bytes": 0}, {"calls": 0, "bytes": 0}]}
                for sequence, role in enumerate(ORDER) for sample in range(8)]
        self.assertTrue(summarize(rows)["passed"])
        changed = [dict(row, ns=111) if row["role"] == "candidate" else row for row in rows]
        self.assertFalse(summarize(changed)["passed"])
        changed = [dict(row) for row in rows]
        index = 8
        changed[index] = dict(changed[index], calls=102, bytes=1_000_000_016,
                              workers=[{"calls": 101, "bytes": 1_000_000_008},
                                       *changed[index]["workers"][1:]])
        result = summarize(changed)
        self.assertEqual(result["medians"]["candidate"]["calls"], 2)
        self.assertFalse(result["passed"])
        # Equal aggregate, but one worker's allocation increases.
        changed[index] = dict(rows[index], workers=[{"calls": 2, "bytes": 16},
                                *[{"calls": 0, "bytes": 0} for _ in range(3)]])
        self.assertFalse(summarize(changed)["passed"])
        # Worker labels may permute under OS scheduling without hiding a cost.
        changed[index] = dict(rows[index], workers=list(reversed(rows[index]["workers"])))
        self.assertTrue(summarize(changed)["passed"])
        swapped = [dict(row, role="candidate") if row["sequence"] == 0 else row for row in rows]
        with self.assertRaises(ValueError):
            summarize(swapped)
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

    def test_actual_cargo_format_exact_native_profile_and_binary(self):
        host = HOSTS[2] if os.name == "nt" else HOSTS[1] if __import__("sys").platform == "darwin" else HOSTS[0]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            source = root / "source"
            source.mkdir()
            (source / "Cargo.toml").write_text("fixture")
            (source / HARNESS).parent.mkdir(parents=True)
            (source / HARNESS).write_text("fixture")
            name = TEST + "-0123456789abcdef" + (".exe" if os.name == "nt" else "")
            path = root / "intermediate" / "release" / "deps" / name
            path.parent.mkdir(parents=True)
            if host == HOSTS[0]:
                header = bytearray(64)
                header[:6] = b"\x7fELF\x02\x01"
                header[18:20] = b"\x3e\x00"
            elif host == HOSTS[1]:
                header = b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01" + bytes(56)
            else:
                header = bytearray(70)
                header[:2] = b"MZ"
                header[60:64] = (64).to_bytes(4, "little")
                header[64:70] = b"PE\x00\x00\x64\x86"
            path.write_bytes(header)
            path.chmod(0o755)
            env = {"CARGO_BUILD_BUILD_DIR": str(root / "intermediate")}
            record = {"reason": "compiler-artifact", "executable": str(path), "fresh": False,
                      "profile": PROFILE, "features": [],
                      "package_id": "path+" + source.as_uri() + "#kleio-db@0.1.0",
                      "manifest_path": str(source / "Cargo.toml"),
                      "target": {"name": TEST, "kind": ["test"], "crate_types": ["bin"],
                                 "edition": "2021", "doc": False, "doctest": False, "test": True,
                                 "src_path": str(source / HARNESS)}}
            finished = '\n{"reason":"build-finished","success":true}'
            self.assertEqual(artifact(json.dumps(record) + finished, source, env, host)[0], path)
            strict = load_strict()
            proof = binary_proof(path, host, strict, root)
            self.assertEqual(proof["sha256"], hashlib.sha256(header).hexdigest())
            for changed in (dict(record, fresh=True), dict(record, features=["default"]),
                            dict(record, profile=dict(PROFILE, debug_assertions=True, overflow_checks=True, debuginfo=2)),
                            dict(record, package_id="foreign@9.0.0"),
                            dict(record, executable=str(root / "missing")),
                            dict(record, manifest_path=str(root / "Cargo.toml"))):
                with self.assertRaises((ValueError, FileNotFoundError)):
                    artifact(json.dumps(changed) + finished, source, env, host)
            for changed in (json.dumps(record), json.dumps(record) + "\n" + json.dumps(record) + finished,
                            json.dumps(record) + finished + "\n" + json.dumps(record),
                            json.dumps(record) + '\n{"reason":"build-finished","success":false}'):
                with self.assertRaises(ValueError):
                    artifact(changed, source, env, host)
            path.write_bytes(bytes(64))
            with self.assertRaises(ValueError):
                binary_proof(path, host, strict, root)
            # Metadata must use the exact path, not merely a resolving alias.
            lexical_alias = source / ".." / "source"
            for changed in (dict(record, manifest_path=str(lexical_alias / "Cargo.toml")),
                            dict(record, target=dict(record["target"], src_path=str(lexical_alias / HARNESS)))):
                with self.assertRaises(ValueError):
                    artifact(json.dumps(changed) + finished, source, env, host)
            if os.name != "nt":
                alias = root / "foreign"
                alias.symlink_to(source, target_is_directory=True)
                for changed in (dict(record, manifest_path=str(alias / "Cargo.toml")),
                                dict(record, target=dict(record["target"], src_path=str(alias / HARNESS)))):
                    with self.assertRaises(ValueError):
                        artifact(json.dumps(changed) + finished, source, env, host)

    def test_warm_parser_rejects_foreign_or_contradictory_results(self):
        cold = ("test cold_factory_grant_and_warm_checkout_have_no_calling_thread_allocations "
                "... initial metadata lock: (1, 64)\nok\n")
        shrink = "test thread_alloc::nested_shrink_charges_the_full_target_once ... ok\n"
        summary = ("\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; "
                   "0 filtered out; finished in 0.00s\n\n")
        out = "\nrunning 2 tests\n" + cold + shrink + summary
        parse_warm(out)
        parse_warm("\nrunning 2 tests\n" + shrink + cold + summary)
        for changed in (out.replace(shrink, "test foreign ... FAILED\n"),
                        out.replace(shrink, "test foreign ... ok\n"),
                        out.replace("running 2", "running 0"), out + out,
                        out + "test result: FAILED. 0 passed; 2 failed",
                        out.replace("2 passed", "0 passed")):
            with self.assertRaises(ValueError):
                parse_warm(changed)

    def test_retained_evidence_rejects_same_byte_replacement_rebind_and_aliases(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            evidence = Evidence(strict, root)
            first = root / "first.json"
            second = root / "second.log"
            first_receipt = evidence.write(first, b"equal")
            second_receipt = evidence.write(second, b"equal")
            self.assertNotEqual(first_receipt["file_identity"], second_receipt["file_identity"])
            self.assertEqual(evidence.read(first), b"equal")
            # Identical content under the wrong retained role cannot substitute.
            first.rename(root / "old")
            second.rename(first)
            with self.assertRaises(ValueError):
                evidence.read(first)
            evidence2 = Evidence(strict, root)
            third = root / "third.log"
            evidence2.write(third, b"exact")
            third.rename(root / "old-third")
            third.write_bytes(b"exact")
            with self.assertRaises(ValueError):
                evidence2.verify_all()
            evidence3 = Evidence(strict, root)
            fourth = root / "fourth.log"
            evidence3.write(fourth, b"exact")
            os.link(fourth, root / "extra-hardlink")
            with self.assertRaises(ValueError):
                evidence3.read(fourth)
            with self.assertRaises(ValueError):
                evidence3.write(root / ".." / "unsafe-fixture", b"do not create")
            if os.name != "nt":
                evidence4 = Evidence(strict, root)
                fifth = root / "fifth.log"
                evidence4.write(fifth, b"exact")
                fifth.rename(root / "old-fifth")
                fifth.symlink_to(root / "old-fifth")
                with self.assertRaises(ValueError):
                    evidence4.read(fifth)
                directory = root / "aliased-dir"
                directory.symlink_to(root, target_is_directory=True)
                with self.assertRaises(ValueError):
                    evidence4.write(directory / "never-create", b"unsafe")
                self.assertFalse((root / "never-create").exists())

    def test_native_host_declaration(self):
        version = "rustc 1.97.0 (2d8144b78 2026-07-07)\nhost: " + HOSTS[0] + "\nrelease: 1.97.0\n"
        validate_toolchain("rustc", version, HOSTS[0])
        for changed in (version.replace(HOSTS[0], HOSTS[1]), version.replace("1.97.0", "1.96.0"),
                        version + "host: " + HOSTS[0], ""):
            with self.assertRaises(ValueError):
                validate_toolchain("rustc", changed, HOSTS[0])

    def test_compiler_overrides_and_dangling_config_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            source, role, home = (root / n for n in ("source", "role", "home"))
            for p in (source, role, home):
                p.mkdir()
            for key in ("CC", "CXX", "AR", "LD", "CARGO_PROFILE_RELEASE_DEBUG", "CARGO_TARGET_DIR"):
                with patch.dict(os.environ, {"CARGO_HOME": str(home), key: "untrusted"}, clear=True):
                    with self.assertRaises(ValueError):
                        cargo_inputs(source, role, None, None)
            strict = load_strict()
            config = source / ".cargo" / "config.toml"
            config.parent.mkdir()
            # Windows runners may deny symlink creation to an ordinary user;
            # preserve the same dangling-entry oracle without a privileged action.
            if os.name == "nt":
                exists = os.path.lexists
                with patch("compare.os.path.lexists", side_effect=lambda p: p == config or exists(p)):
                    with patch.dict(os.environ, {"CARGO_HOME": str(home)}, clear=True):
                        with self.assertRaises((ValueError, FileNotFoundError)):
                            cargo_inputs(source, role, strict, None)
            else:
                config.symlink_to(root / "missing")
                with patch.dict(os.environ, {"CARGO_HOME": str(home)}, clear=True):
                    with self.assertRaises((ValueError, FileNotFoundError)):
                        cargo_inputs(source, role, strict, None)

    def test_external_config_inventory_detects_add_remove_replace_change_and_alias(self):
        strict = load_strict()
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            home, source = root / "cargo-home", root / "parent" / "source"
            home.mkdir()
            source.mkdir(parents=True)
            ancestor = source.parent / ".cargo"
            ancestor.mkdir()
            config = ancestor / "config.toml"
            home_config = home / "config"
            config.write_text("[net]\nretry = 2\n")
            baseline = cargo_configs(source, home, strict)
            self.assertIn(str(config), baseline)
            validate_cargo_configs(source, home, baseline, strict)
            home_config.write_text("[net]\nretry = 1\n")
            with self.assertRaises(ValueError):
                validate_cargo_configs(source, home, baseline, strict)
            home_config.unlink()
            validate_cargo_configs(source, home, baseline, strict)
            config.write_text("[net]\nretry = 3\n")
            current = cargo_configs(source, home, strict)
            self.assertNotEqual(current, baseline)
            with self.assertRaises(ValueError):
                validate_cargo_configs(source, home, baseline, strict)
            config.rename(ancestor / "retired")
            config.write_text("[net]\nretry = 3\n")
            with self.assertRaises(ValueError):
                validate_cargo_configs(source, home, current, strict)
            config.unlink()
            self.assertNotIn(str(config), cargo_configs(source, home, strict))
            with self.assertRaises(ValueError):
                validate_cargo_configs(source, home, current, strict)
            config.write_text("[build]\nrustflags = ['-Copt-level=0']\n")
            with self.assertRaises(ValueError):
                cargo_configs(source, home, strict)
            config.write_text('include = ["unreviewed.toml"]\n')
            with self.assertRaises(ValueError):
                cargo_configs(source, home, strict)
            config.unlink()
            if os.name != "nt":
                config.symlink_to(root / "missing")
                with self.assertRaises((ValueError, FileNotFoundError)):
                    cargo_configs(source, home, strict)
                config.unlink()
                config.symlink_to(ancestor / "retired")
                with self.assertRaises(ValueError):
                    cargo_configs(source, home, strict)
                config.unlink()
                (source / ".cargo").symlink_to(root / "missing-directory", target_is_directory=True)
                with self.assertRaises((ValueError, FileNotFoundError)):
                    cargo_configs(source, home, strict)
            else:
                original = os.path.lexists
                with patch("compare.os.path.lexists", side_effect=lambda p: p == config or original(p)):
                    with self.assertRaises((ValueError, FileNotFoundError)):
                        cargo_configs(source, home, strict)


if __name__ == "__main__":
    unittest.main()
