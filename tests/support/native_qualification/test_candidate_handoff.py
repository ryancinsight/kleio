"""Synthetic proof-process controls; no native process or registry work."""
import hashlib
import json
import subprocess
from types import SimpleNamespace
from unittest.mock import patch
import unittest

from candidate_handoff import collect
from launcher import VerifierPolicy


class Handoff(unittest.TestCase):
    def test_isolated_proof_child_and_strict_result(self):
        raw = b"source"
        digest = hashlib.sha256(raw).hexdigest()
        verifier = VerifierPolicy("a"*40, "b"*40, (("scripts/provider.py", digest),),
                                  "provider", ".github/workflows/pool-cost.yml", digest)
        identity = {"head": "c"*40}
        with patch("candidate_handoff.subprocess.run") as run:
            run.return_value = SimpleNamespace(stdout=b'{"fixture":true}', stderr=b"")
            self.assertEqual(collect(raw, digest, verifier, identity, "d"*40, digest),
                             {"fixture": True})
            args, kwargs = run.call_args
            self.assertEqual(args[0][1:5], ["-I", "-S", "-B", "-c"])
            packet = json.loads(kwargs["input"])
            self.assertEqual(bytes.fromhex(packet["launcher"]), raw)
            self.assertEqual(packet["verifier"]["commit"], verifier.commit)
            self.assertEqual(packet["identity"], identity)
            for stdout, stderr in ((b"[]", b""), (b"{}", b"unexpected")):
                run.return_value = SimpleNamespace(stdout=stdout, stderr=stderr)
                with self.assertRaises(ValueError):
                    collect(raw, digest, verifier, identity, "d"*40, digest)
            run.side_effect = subprocess.CalledProcessError(1, "proof")
            with self.assertRaises(subprocess.CalledProcessError):
                collect(raw, digest, verifier, identity, "d"*40, digest)
            with self.assertRaises(ValueError):
                collect(raw, "0"*64, verifier, identity, "d"*40, digest)


if __name__ == "__main__":
    unittest.main()
