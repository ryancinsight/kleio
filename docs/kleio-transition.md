# Kleio transition and Atlas admission
Status: proposed; not an Atlas member or a production database.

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
5. Submit a separate reviewed Atlas admission PR after the scope and first
   consumer are confirmed and the slice passes. Follow Atlas ADR 0056: update
   gitlink and .gitmodules, catalog/naming/roadmap, ownership ADR and committed
   dependency-direction and cross-package verification together.

No history rewrite, destructive data migration, or registry publication is
part of the repository rename.
