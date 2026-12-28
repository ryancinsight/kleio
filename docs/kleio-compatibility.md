# PostgreSQL and MariaDB compatibility roadmap

Kleio is Atlas's intended relational database provider. Own one typed execution,
catalog, index and transaction engine. Expose versioned PostgreSQL and MariaDB
compatibility profiles over it. Report parity per version, feature and workload;
a parser accepting SQL is not proof of equivalent rows, errors, recovery or
client behavior. Full compatibility is a program goal, not an achieved claim.

| Increment | Scope | Required evidence |
|---|---|---|
| 0. Embedded | Typed rows, catalog, keys, bound parameters, statement atomicity, committed/uncommitted visibility and reopen | Known row-set oracle; repeated crash/reopen fixtures; no last-writer guessing |
| 1. Dialects | Type coercion/precision, NULL, collations, constraints, DDL/DML, indexes, optimizer and transaction profiles | Pin upstream versions and settings. Compare exact typed rows, error categories and deterministic schedules |
| 2. Open and migrate | Open an upstream connection or supported logical dump read-only; stage and verify a native Kleio database | Schema and row fidelity, sequences/AUTO_INCREMENT, constraints and unsupported/lossy object inventory; interruption and retry tests |
| 3. Clients and operations | Profile client behavior separately from SQL semantics, followed by administration features and live migration | Independent stock client scenarios and staged cutover/rollback with synchronized source and destination tallies |

Importers must never open a foreign data directory in place, execute arbitrary
dump SQL, or modify the source. Use the upstream engine/tools to open vendor
physical backups and export a consistent snapshot. Preserve upstream version,
dialect settings, object lineage, original input and validation results.
Treat direct physical readers as separate version-specific work only if demanded
and independently proven against binary fixtures. Put unsupported objects in the
preflight report before publishing any target. No silent lossy coercion.

Stream bounded typed batches into an isolated staging target, commit only
verified units, and publish only after checking schema, exact typed row counts
and canonical typed row comparisons, foreign keys/defaults/generated columns, and
sequence state. Use deterministic ordering for keyed tables and multiset
comparisons for unordered or keyless data. Preserve retry and interruption
semantics. PostgreSQL logical replication itself does not copy DDL or sequence
state, so live cutover needs explicit checks for both.

## Current milestone status

- **Increment 0 (Embedded):** Complete for leased profiles `v1`–`v4`, including
  checkpointing (`checkpoint.snap`), MVCC `SnapshotReader` /
  `AsyncSnapshotReader`, buffered decision-only WAL sync (`#124`), and
  authoritative WAL identity recovery (`#193`).
- **Increment 1 (Dialects):** Broad `v4` PG/MariaDB SQL parity implemented
  across Waves 1–2 (`#195`, `#196`), including index-backed scans, hash joins,
  delta savepoints, subqueries, window functions, views, `INFORMATION_SCHEMA`,
  JSONB/temporal/regex operators, and `FILTER` aggregates.
- **Increment 2 (Open and migrate):** `vendor_import` v1 remains intact for
  single-table PG/MariaDB CI oracles; `vendor_import_v2` (`#197`) adds bounded
  streaming multi-table JSONL import into `v4` with all `v4` types, constraints,
  foreign keys, and `SERIAL`/`IDENTITY` sequence restoration.
- **Increment 3 (Clients and operations):** Not yet started (wire protocol,
  stock client scenarios, and live cutover remain open).

## Atlas provider boundaries

- **Moirai:** Integrated via `moirai-parallel`, `moirai-async`, and
  `moirai-executor` (`default-features = false`). Root `kleio-db` has zero Tokio
  in normal, dev, or build dependencies (`#194`). `AsyncConnection`,
  `AsyncSnapshotReader`, `Scheduler`, and parallel `v4` `WHERE` filtering run
  on Moirai while Kleio retains transaction lifetime and commit ordering.
- **Mnemosyne:** backing storage for qualified arenas/scratch and buffer allocation;
  Kleio owns page identity, pinning, dirty/eviction state and durability policy.
- **Melinoe:** evaluate branded scoped ownership for temporary buffers or disjoint
  page ranges. It is not a cross-process lock or an MVCC mechanism.
- **Eunomia and existing numerical providers:** reuse matching arithmetic and
  vector kernels. Preserve SQL decimal, null, collation and index ordering
  locally. Test against independent exact or semantic oracles, not a second copy
  of the old vector loop.
- **Aequitas:** reuse quantities where a real measurement exists. Use checked
  domain types for page IDs, LSNs and transaction IDs; preserve encoded widths.
- **Consus:** delegate supported scientific file formats at the boundary; keep the
  relational catalog, WAL/recovery, pages and SQL execution in Kleio. Physical
  WAL checksums now use the provider's IEEE CRC-32 with optional codecs disabled,
  retaining the original encoded bytes. The unpublished experimental
  `kleio::core::common::crc32` module is removed: use
  `consus_compression::Crc32::compute_slice(data)` for whole slices, compare
  the resulting value to verify a checksum, or use `Crc32::new()` with
  the `Checksum` trait (`update`, `finalize`) for incremental hashing.
  The former const constructor/finalizer and Debug surface are not retained.

The [bounded DECIMAL groundwork](decimal-profile-v1.md) documents the exact value and transport preflight qualified separately for #70; SQL/catalog and importer integration remain gated.

Every provider migration needs a deletion ledger, feature graph and exact-head
tests. Report allocations per operation, peak and retained memory, I/O volume
and throughput separately. Do not use real user data in repository artifacts.

References: [pg_dump](https://www.postgresql.org/docs/current/app-pgdump.html),
[PostgreSQL replication restrictions](https://www.postgresql.org/docs/current/logical-replication-restrictions.html),
[MariaDB dump](https://mariadb.com/docs/server/clients-and-utilities/backup-restore-and-import-clients/mariadb-dump).
