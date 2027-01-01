# Historical #225 paired qualification

This one-time current-base qualification is scoped to PR #227 and is part of
all three existing required Rust CI checks. The comparator binds the checked
PR head, exact reviewed engine tree, original base, locked registry inputs,
and exact Atlas provider pin. It rejects production drift from that reviewed
engine except the explicitly pinned no-window range refinement and its
regression, keeps the baseline engine and lock unchanged, and adds exactly six
candidate test files in a **separately committed measurement-only overlay**.

Each native platform uses freshly separated external role targets and build
intermediates. Cargo reports release test executables in the verified role
intermediate/release/deps directory, never an arbitrary target/other role.
The Windows runner selects the actual VS 2022 x64 Microsoft linker and SDK
environment, not Git Bash link.exe; the explicit linker fingerprint is part
of both build receipts. Fetch is permitted only after the exact registry-only lock has
been checked for a service-held dependency; builds and metadata are then
locked and offline. Cargo metadata itself may initialize the private
intermediate directory. Preserve both preflight directories in separate role-
scoped archives, record bounded no-follow inventories and directory identities,
and create new empty directories at the same exact metadata-proven paths
before compilation. No preflight output is deleted or reused. The role receipt binds the actual toolchain/version,
environment and configuration fingerprint, effective Cargo paths, fresh
executable identity and build logs. Distinct regular single-link files and
source/copy checksums are verified before measuring.

ABBA/BAAB order uses the same output-verifying scenarios in both roles:
Tyche/Hermes vector dispatch, sequence drop, extended INSERT, materialized
INSERT SELECT/trigger, compact posting, window matrix, and window grouping.
The ordinary allocation counter control passes on each binary before any
measurement. Both pooled median and median paired runtime ratios must remain
at or below 1.10; allocation attempts and requested bytes may not increase.
No failure is tolerated by skip, averaging away a regression, or manifest
pinning. These are calling-thread allocation requests, not retained memory,
RSS or cache-hit measurements.

Current normal Rust tests, window comparison, PostgreSQL and MariaDB source
oracles, and independently required release/ratchet gates are not replaced.
Linux also compiles the all-feature package for wasm32. If the one-time
historical qualifier is removed following qualification, preserve the
ordinary regression tests, WASM check, and strict current-base required
checks; recheck exact final production/lock identity before merging.


Following the original primary-point timing failure, the unchanged window
comparator runs first. Its original +10% and allocation gates still determine
its verdict. The additional same-runner diagnostic builds exact baseline,
provider-only b652240 and candidate roles in independent targets. Identical
2048-query batches assert every point result, with warmup and balanced role
triplets. It reports each triplet and pooled medians; diagnostic evidence does
not override a failed original comparison.
