"""Run the pinned Atlas proof in a fresh interpreter at admission/completion.

No workload, registry operation, or native compilation is invoked here.
The child shares no Python modules with the native workload provider.
"""
import hashlib
import json
import subprocess
import sys

CHILD = """
import hashlib, json, sys, types
packet = json.load(sys.stdin)
raw = bytes.fromhex(packet['launcher'])
if hashlib.sha256(raw).hexdigest() != packet['sha256']:
    raise SystemExit('isolated verifier launcher digest mismatch')
ns = {'__name__': 'pinned_launcher'}
exec(compile(raw, 'pinned-launcher-proof-only', 'exec'), ns)
binding = packet['verifier']
binding['pins'] = tuple(tuple(p) for p in binding['pins'])
verifier = ns['VerifierPolicy'](**binding)
proof = ns['acquire_candidate_proof'](
    types.SimpleNamespace(verifier=verifier), packet['identity'],
    packet['tree'], packet['event_sha256'])
print(json.dumps(proof, sort_keys=True))
"""


def collect(raw, launcher_sha, verifier, identity, tree, event_sha256):
    if hashlib.sha256(raw).hexdigest() != launcher_sha:
        raise ValueError("launcher proof source digest mismatch")
    packet = dict(launcher=raw.hex(), sha256=launcher_sha, verifier=verifier._asdict(),
                  identity=identity, tree=tree, event_sha256=event_sha256)
    result = subprocess.run([sys.executable, "-I", "-S", "-B", "-c", CHILD],
                            input=json.dumps(packet).encode(), capture_output=True, timeout=180, check=True)
    if result.stderr:
        raise ValueError("isolated Atlas verifier emitted unexpected stderr")
    proof = json.loads(result.stdout)
    if type(proof) is not dict:
        raise ValueError("isolated Atlas verifier did not return a proof")
    return proof
