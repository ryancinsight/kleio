"""Generate uncommitted, exact-role diagnostic-only source overlays; never native or remote."""
from collections import Counter
import difflib
import hashlib
from pathlib import Path
import subprocess
import sys

ROLES = {
    "old": "7669c3ee305534de1f63faa80aaf825188e8b755",
    "r1": "6c45749660104924329579b15a579c4308a120ca",
    "r2": "0a893d9223ad4a90109f892964e03275d6ae5159",
    "r3": "5182c222ee0cf0f9aa02323b562f4076d50b51cd",
}
SCHEDULE = (
    ("old", "r1", "r3", "r2"),
    ("r1", "r2", "old", "r3"),
    ("r2", "r3", "r1", "old"),
    ("r3", "old", "r2", "r1"),
)
ROOT = "src/core/connection/pool"
HARNESS = "tests/connection_pool_contention_222.rs"
ADAPTER = "tests/fixtures/pool222/candidate.rs"
BASE_ADAPTER = "tests/fixtures/pool222/baseline.rs"
MODULE = """//! Diagnostic-only overlay; never included in production gate builds.
use std::cell::Cell;
pub const CHECKOUT: usize = 0;
pub const WAIT_ENTER: usize = 1;
pub const WAIT_RETURN: usize = 2;
pub const WAIT_TIMEOUT: usize = 3;
pub const READY_PUBLISH: usize = 4;
pub const READY_NOTIFY: usize = 5;
pub const READY_SUPPRESSED: usize = 6;
std::thread_local! {
    static COUNTS: Cell<[u64; 7]> = const { Cell::new([0; 7]) };
}
pub(super) fn bump(event: usize) {
    COUNTS.with(|counts| {
        let mut value = counts.get();
        value[event] = value[event].checked_add(1).expect("diagnostic counter overflow");
        counts.set(value);
    });
}
pub fn reset() { COUNTS.with(|counts| counts.set([0; 7])); }
pub fn snapshot() -> [u64; 7] { COUNTS.with(Cell::get) }
"""


def require(ok, msg):
    if not ok:
        raise ValueError(msg)


def git(root, *args):
    return subprocess.check_output(["git", "--no-replace-objects", "-C", str(root), *args],
                                   timeout=20, env={**__import__("os").environ, "GIT_NO_LAZY_FETCH": "1"})


def blob(root, ref, name):
    return git(root, "show", f"{ref}:{name}").decode()


def only(text, old, new):
    require(text.count(old) == 1, "diagnostic source anchor absent or not unique: " + old)
    return text.replace(old, new, 1)


def bump(prefix, event):
    return prefix + f"diagnostic::bump(diagnostic::{event});\n"


def checkout(source, role):
    # Exact one call site. The additional event observations are TLS only and
    # exist exclusively in these overlays, never in the ordinary gate source.
    if role == "old":
        anchor = "        let start_time = Instant::now();\n"
        source = only(source, anchor, bump("        ", "CHECKOUT") + anchor)
    else:
        source = only(source, "        let started = Instant::now();\n",
                      bump("        ", "CHECKOUT") + "        let started = Instant::now();\n")
        source = "use super::diagnostic;\n" + source if not source.startswith("//!") else only(
            source, "\n\nuse super::{", "\n\nuse super::diagnostic;\nuse super::{")
    anchor = "            let (guard, timeout_result) = self"
    source = only(source, anchor, bump("            ", "WAIT_ENTER") + anchor)
    anchor = "            if timeout_result.timed_out() {\n"
    source = only(source, anchor, bump("            ", "WAIT_RETURN") + anchor +
                  bump("                ", "WAIT_TIMEOUT"))
    return source


def pool(source, role):
    source = source + "\n#[doc(hidden)]\npub mod diagnostic;\n"
    if role == "old":
        anchor = "            if published {\n                available.notify_one();"
        source = only(source, anchor, "            if published {\n" +
                      bump("                ", "READY_PUBLISH") + bump("                ", "READY_NOTIFY") +
                      "                available.notify_one();")
        return checkout(source, role)
    if role == "r1":
        anchor = "        if let Some(available) = self.available {\n            available.notify_one();\n"
        return only(source, anchor, bump("        ", "READY_PUBLISH") + anchor.replace(
            "            available.notify_one();", bump("            ", "READY_NOTIFY") +
            "            available.notify_one();").replace("\n\n", "\n"))
    if role == "r2":
        anchor = "        drop(inner);\n        self.inner.connection_available.notify_one();\n"
        return only(source, anchor, "        drop(inner);\n" + bump("        ", "READY_PUBLISH") +
                    bump("        ", "READY_NOTIFY") + "        self.inner.connection_available.notify_one();\n")
    anchor = "        if waiting {\n            self.inner.notify_ready_waiter();\n        }"
    return only(source, anchor, bump("        ", "READY_PUBLISH") + "        if waiting {\n" +
                bump("            ", "READY_NOTIFY") + "            self.inner.notify_ready_waiter();\n" +
                "        } else {\n" + bump("            ", "READY_SUPPRESSED") + "        }")


def harness(source):
    source = only(source, "use kleio::core::{common::OxidbError,", "use kleio::core::connection::pool::diagnostic;\nuse kleio::core::{common::OxidbError,")
    source = only(source, "                        start.wait();\n                        let (_, attempts)",
                  "                        start.wait();\n                        diagnostic::reset();\n                        let (_, attempts)")
    source = only(source, "                        attempts\n", "                        (attempts, diagnostic::snapshot())\n")
    source = only(source, "        let (ns, workers) = thread::scope(", "        let (ns, workers, counts) = thread::scope(")
    source = only(source, "            let mut attempts = [(0usize, 0usize); WORKERS];",
                  "            let mut attempts = [(0usize, 0usize); WORKERS];\n            let mut counts = [[0u64; 7]; WORKERS];")
    source = only(source, "                attempts[index] = worker.join().unwrap();",
                  "                (attempts[index], counts[index]) = worker.join().unwrap();")
    source = only(source, "            (started.elapsed().as_nanos(), attempts)",
                  "            (started.elapsed().as_nanos(), attempts, counts)")
    return only(source, "        let allocations = workers.iter().try_fold",
                """        // Diagnostics report event counts, not performance gate timings.
        for (worker, counters) in counts.iter().enumerate() {
            assert_eq!(counters[diagnostic::CHECKOUT], PER_WORKER as u64);
            assert_eq!(counters[diagnostic::READY_PUBLISH], PER_WORKER as u64);
            assert_eq!(counters[diagnostic::WAIT_ENTER], counters[diagnostic::WAIT_RETURN]);
            assert_eq!(counters[diagnostic::WAIT_TIMEOUT], 0);
            assert_eq!(
                counters[diagnostic::READY_NOTIFY] + counters[diagnostic::READY_SUPPRESSED],
                PER_WORKER as u64
            );
            eprintln!("diagnostic222 sample={sample} worker={worker} counts={counters:?}");
        }
        let allocations = workers.iter().try_fold""")


def overlay(root, role):
    ref = ROLES[role]
    files = {}
    original = blob(root, ref, ROOT + ".rs")
    files[ROOT + ".rs"] = (original, pool(original, role))
    if role != "old":
        name = ROOT + "/checkout.rs"
        original = blob(root, ref, name)
        files[name] = (original, checkout(original, role))
    files[ROOT + "/diagnostic.rs"] = (None, MODULE)
    name = HARNESS
    shared_harness = blob(root, ROLES["r3"], name)
    files[name] = (None if role == "old" else blob(root, ref, name), harness(shared_harness))
    if role == "old":
        files[ADAPTER] = (None, blob(root, ROLES["r3"], BASE_ADAPTER))
    return files


def patch(files):
    chunks = []
    for name, (before, after) in sorted(files.items()):
        require(before != after, "empty diagnostic edit")
        chunks.extend(difflib.unified_diff((before or "").splitlines(True), after.splitlines(True),
                     "/dev/null" if before is None else "a/" + name, "b/" + name))
    return "".join(chunks)


def main():
    root, out = map(Path, sys.argv[1:])
    require(Counter((a, b) for row in SCHEDULE for a, b in zip(row, row[1:])) ==
            Counter((a, b) for a in ROLES for b in ROLES if a != b), "unbalanced directed adjacency")
    require(all(set(row) == set(ROLES) for row in SCHEDULE), "schedule omits role")
    require(all(set(column) == set(ROLES) for column in zip(*SCHEDULE)), "unbalanced position")
    for role in ROLES:
        data = patch(overlay(root, role)).encode()
        path = out / (role + ".patch")
        with path.open("xb") as stream:
            stream.write(data)
        print(role, ROLES[role], hashlib.sha256(data).hexdigest())


if __name__ == "__main__":
    main()
