# Shared native qualification evidence (source-only)

This provider is not wired into an active workflow. It extracts the ordinary-file
and retained evidence checks, registry/config/compiler environment validation,
strict release-test Cargo output and native machine/executable proofs from the
reviewed two-role pool qualifier. Source lock admission, isolated source overlays,
exact trusted launcher/provider pins and workload-specific rules remain the
caller's responsibility. No build, run, network or release is triggered here.

Use a frozen `TestDescriptor` supplied by reviewed source, never by user input,
Cargo records, receipt JSON or workflow parameters. The live process must use
`artifact` **and** `binary_proof`; `compiler_artifact` alone checks only retained
records and lexical paths. The descriptor captures package/version/manifest,
target/harness, libtest case/filter count, release profile and features. Current
provider intentionally accepts a workspace-root package manifest and hosted
Windows drive paths only. Keep source and environment pinned by reviewed
immutable launcher, provider-source and private checkout checks.

A `ReceiptRoster` is keyed by (role, test). Construct it from exact predeclared
roles/tests, exact run identity, trusted host and immutable evidence root.
Provide a frozen `SourceBinding` per role/test from independently reviewed
source roots, Git identity and expected digest inventory. Common lock,
allocator and toolchain must match across roles; each shared test harness
must also match. Its `verify_inputs` callback is mandatory and must independently reverify source
identity, role-specific configuration, fresh output epoch and toolchain proofs
before any capture and explicitly return `True`; mutation or another return
is rejected. No-op hooks are only for isolated synthetic tests. The exact
reviewed capture schedule is declared in advance, and each capture binds
role/test, sequence, actual invocation, case/filter count, raw stdout/stderr
proof, expected source, and artifact/receipt proof. `replay_captures` repeats
these checks before returning raw data; workload adapters parse exact samples
and apply their original pass rules. A receipt cannot establish the actual
command executed by an untrusted caller: the pinned private launcher must
provide the actual process invocation and retained streams. Do not replace
an existing pass rule with a receipt check.

Future incremental wiring order:
1. Independently inspect this provider and replay historical compiler records.
2. In a separate patch, wire pool #228 against the same exact two-role workload,
   command, selected libtest envelope, all original raw/paired runtime and
   allocation rules and mandatory warm postflight. Requalify all native hosts.
3. Independently wire #229 with two descriptors and two exact target receipts
   per role: JSON join cost (paired_join_cost, zero filtered tests) and JSON structural
   allocation (paired_json_traversal, one filtered test). Preserve existing
   vendor and allocation controls. Use 16 process captures, 400 timing rows,
   112 distinct probes, exact scenario/role/sequence and rational gates.
4. Only then use the shared provider in phase-only diagnostic launch. Never
   treat instrumented timing as production qualification.

No existing pool or JSON sources, workflow, gate or release settings are
changed by this provider-only stage. Hosted/live/native proof remains pending.

The optional `WorkloadRun` adapter extracts the existing native compilation,
receipt and process-capture loop without assigning workload verdicts. Use one
fixed descriptor for pool #228 or two fixed JSON descriptors for #229. All
role/test directories are independently prepared before Cargo, with separate
fresh output epochs for multiple tests. The constructor retains the six pinned
runtime-provider copy proofs; each protected operation verifies exact inventory,
directory/file identity, digest, and exact live module objects (including both
eagerly loaded process siblings) and origin. This is drift
detection at trusted process boundaries, not a hostile-code sandbox. Reviewed
source identity callback must enforce the appropriate registry-only lock prior
to Cargo fetch, and the launch callback must explicitly return True only after
its exact private source inventory checks. Workload parsers and postflight
callbacks are mandatory: retained replay and original exact verdict must pass.
The shared receipt roster requires the exact ABBA/BAAB role order crossed with
the fixed one- or two-test order (8 or 16 captures); truncated, reordered or
imbalanced schedules are rejected. This is a subsequent provider-only source slice, not activation in either
consumer until separately reviewed and exact hosted checks pass.

The private launcher accepts an immutable per-workload policy, not an
alternate coordinator. The workflow must first digest-check the regular
committed launcher itself; `bootstrap` then checks the policy blob before
executing it. The policy binds the historical control and reviewed provider
tree, exact source inventory and private test roster. Only the declared
Python files are staged; source and live module identity are rechecked at
protected boundaries. The adapter still supplies the exact workload
descriptors, pre/postflight contracts and historical overlay recipe.
`prepare_overlay` admits only pinned Rust test files, checks the resulting
Git diff and bytes, and optionally requires a fixed overlay tree/commit.
This is a private trusted-source boundary, not a sandbox for hostile code.

The provider base condition is tree equivalence plus event-base ancestry;
it does not require the reviewed provider commit itself to be an ancestor
(an equivalent squash merge can land the same tree). Candidate admission
also requires a separately qualified Atlas verifier pinned to an exact
commit, tree and private source inventory. The verifier must use Atlas's
ordered-parent candidate acquisition and strict checkout providers, verify
the live base at admission, exact merge/head trees, and actual workflow
commit/path/bytes. It returns the exact proof fields checked by
`verify_candidate_proof`. A missing verifier is a hard HOLD; declarations
and synthetic proof fixtures are not actual hosted or merge qualification.
Current base freshness must still be enforced when a merge is attempted.
The JSON overlay adapter must pin its deterministic tree and commit; a
pool baseline uses a run-local commit but still checks its exact additions
and bytes. Neither adapter may change historical production files.

Admission and completion reacquire the Atlas proof in separate fresh
isolated Python interpreters so no native runtime-provider module can
shadow the verifier. They require the exact PR-number workflow merge ref
and Git workflow commit/blob. Protected boundaries recheck the trusted
event/workflow/run environment, event bytes and merge/head/workflow
identity. The completion proof must equal the admission proof, including
the current-base witness. This does not replace strict freshness at the
eventual GitHub merge or authorize an unqualified verifier.

A workload may nominate a verifier but cannot authorize one. The trusted
bootstrap must transport an independent exact `VerifierPolicy` binding,
which is required to equal the nomination. An ordinary candidate-controlled
workflow edit cannot grant this authority. Until an independently
protected Atlas route supplies that binding, the policy remains HOLD.
