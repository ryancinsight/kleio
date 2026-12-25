# Kleio transition and Atlas admission
Status: Atlas member since 2026-12-24, for the transactional profile only
([ADR 0078](https://github.com/ryancinsight/atlas/blob/main/docs/adr/0078-kleio-relational-storage-admission.md)). Not a production database.

Kleio is the continuation of OxiDB. The repository was renamed in place with
its Git history intact. The old package and on-disk names describe the legacy
prototype, not the intended identity of the new engine.

See the [compatibility roadmap](kleio-compatibility.md) for versioned profiles and migration gates.

## Owner and boundary

Kleio owns the relational contract: schema and constraints, SQL parsing and
binding, query plans and execution, indexes, transactions and durable recovery.
Consus remains the owner of scientific file formats. Prefer existing Atlas
types and I/O where their contracts fit; use Moirai for new asynchronous work
rather than adding Tokio to the new engine. Do not duplicate allocator,
geometry, runtime, or scientific storage functionality.

The proposed first consumer is a **synthetic, offline** catalog adapter inspired
by the OpenSDT registered-workspace catalog. Use opaque IDs and revision
references, not patient data. RITK retains ownership of workspace asset formats,
revision checks and geometry. Do not introduce a Kleio dependency into a
production app for this experiment.

## Stages

1. Measure the legacy baseline. Inventory reachable commands/examples, published
   package consumers, persistence paths, file signatures and recovery semantics.
   Remove unverified readiness, ACID and compatibility claims from active docs.
2. Rename active package/library/CLI, source imports, examples, documentation
   and automation in reviewable commits. The library name is intended to be
   kleio. The package name kleio is occupied; kleio-db is a candidate only.
   Never overwrite an existing database or WAL; keep legacy data paths and byte
   identifiers unchanged until a documented migration has fixture-based tests.
3. Qualify an embedded relational slice: create tables and constraints; insert,
   select and delete a row in an explicit transaction; commit or roll back;
   reopen and verify durable state. Bound allocations and report peak memory
   separately from allocation counts. Distinguish expected SQL semantics from
   any PostgreSQL compatibility or wire protocol claim, which is out of scope
   for this slice. Move optional vector/RAG application code outside the engine
   only after identifying supported callers and migration paths.
4. Test against independently specified row sets and interruption/recovery
   invariants, and compare the supported subset with SQLite or PostgreSQL.
   Include duplicate keys, NULL, rollback, truncation/reopen, and resource
   bounds. Qualify native Linux/macOS/Windows with clean consumer evidence.
5. Done in Atlas #991 for the transactional profile. Each wider admission needs
   its own reviewed Atlas PR after the scope and first consumer are confirmed
   and the slice passes. Follow Atlas ADR 0056: update
   gitlink and .gitmodules, catalog/naming/roadmap, ownership ADR and committed
   dependency-direction and cross-package verification together.

No history rewrite, destructive data migration, or registry publication is
part of the repository rename.

## Consolidated qualification candidate

The baseline is `f83f50ebc04e`. It contains the histories of drafts #63,
#67–69, #71–74 and #76–84. Keep their ancestry when integrating the
candidate. Recheck any draft that has moved before retiring it.

| Scope | First revision in this follow-up | Evidence and limits |
| --- | --- | --- |
| Legacy SQL (#64) | `4f36d3dd33b7`, `b6807be525a6` | A cooperative exclusive lease covers the whole sidecar directory through executor teardown. Use a dedicated directory per legacy database. Test clean and abrupt commit, rollback and abandonment with exact row sets, primary and secondary keys and a fresh connection. An overlapping ordinary connection receives a conflict. |
| Leased SQL | `12f2df0c3abd`, `6f17bf8b1aa8` | Require the authoritative WAL on reopen. Reserve room for a terminal decision and reject exhausted writes. Use the receipt observer for a bounded committed view. |
| Recovery (#75) | `34de6c4e5031`, `072760986f19` | Stage disk reads and dirty victim writeback outside the manager. Revalidate ownership before publication. Redo and undo use scoped edits of existing slotted pages. Restart from analysis after an error. Exclusive recovery ownership is required. Allocation replay remains unsupported. The recovery index can grow with the log. |
| Page storage | `7625bbf251b4` | Reject incomplete tails and writes outside allocated extents before mutation. Use one coordinated allocator. No file repair or cross-process allocation is provided. |
| Synthetic consumer | `f1660581106d` | Run the offline catalog fixture with temporary data only. The separate OpenSDT test workspace exercises its own PatientStore. |

### Remaining checks

- Run the complete hosted matrix on the exact proposed merge revision. The
  Linux, macOS and Windows jobs updated in `7d20b9cbc4a2` retain the default
  suite and add all-feature workspace checks. Also verify the independent
  PostgreSQL and MariaDB fixture jobs. Local runs cannot replace those jobs.
- Review connection reset failure and panic, immediate lock conflicts,
  grant versus transaction finish, dirty writeback and the synchronized
  staged read regression. The legacy manual page API still performs
  synchronous I/O under its caller's exclusive borrow. Callers must release
  raw handles before reusing an unpinned frame.
- Review Windows aliases, resource costs and compatibility against any
  additional owner changes. Process exit tests do not simulate power loss.
  Keep production data, migration and any wider Atlas admission outside this
  candidate.
