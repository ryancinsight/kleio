# Experimental transactional profile v1

`Connection::open_transactional(directory)` is an opt-in, append-only physical
WAL profile for synthetic/local qualification. It is not an automatic upgrade
of `Connection::open`, a PostgreSQL/MariaDB compatibility claim, or approval
for clinical or production data. Existing legacy database files remain outside
this profile; the explicit reviewed-snapshot migration below creates a separate leased profile.
Of everything in Kleio, Atlas admits only `Connection::open_transactional`, not
the migration or the snapshot observer below, under
[ADR 0078](https://github.com/ryancinsight/atlas/blob/main/docs/adr/0078-kleio-relational-storage-admission.md).

- A version marker and an exclusive OS file lease identify one writer. Unknown
  directories, foreign files, symbolic links and unsupported versions are
  rejected before admission. Recovery does not write over a legacy snapshot.
  The legacy connection API rejects established profile directories and their
  descendants, including existing path aliases, before opening a store. This
  checks the profile manifest namespace, not the database filename. It does not
  protect against concurrent path replacement, hard links, or simultaneous first
  initialization, and the lower-level caller-owned storage API remains separate.
- The physical WAL alone supplies durable decisions. All writes in implicit or
  explicit SQL transactions use nonzero transaction IDs. The in-memory
  transaction manager publishes a decision only after the WAL append/sync
  succeeds; uncertainty poisons the connection.
- The full WAL is retained even after clean close and explicit persist. This
  preserves transaction/LSN high watermarks and prevents abandoned transactions
  from publishing on close.
- A process that dies while it appends leaves an unfinished last record. Its
  transaction was never acknowledged, so the next open removes that record,
  under the writer lease and after every row has been validated.
  `Connection::removed_log_bytes` reports how much was removed. The log is cut
  only if the remaining bytes can be the start of the next record, by its type,
  LSN, transaction ID, lengths and text, and hold no complete record.
- Any other corrupt or contradictory WAL history is rejected and left as it is.
  That includes an end that reads back as zeros after a power failure: nothing
  is lost, but the profile stays closed until it is repaired by hand. Two limits
  remain. Damage to several bytes at the very end can, rarely, look like an
  unfinished record. A log that a bad copy or restore cut short opens as the
  older database it then is. No power-loss or disk-full guarantee beyond the
  sync contract is asserted.
- Supported initial SQL subset: simple alphanumeric identifiers, one integer
  primary key, integer/text payloads, typed INSERT (including multi-row batch
  validation), CREATE TABLE, SELECT of all rows or primary-key equality,
  UPDATE of non-key columns by primary-key equality, DELETE by primary-key
  equality, and
  BEGIN/COMMIT/ROLLBACK. Text primary keys, generated keys, unique secondary
  columns, complex predicates, ordering, limits, DROP, VACUUM, and similarity
  search are outside the profile. Preflight rejections do not mutate an active
  transaction. Execution failure aborts the transaction when the physical
  decision can be durably recorded.
- Primary indexes are derived rather than authoritative, rebuilt from canonical
  typed rows on reopen/rollback, with no persisted index output. Read-only
  implicit queries do not append WAL records. No general throughput, bounded
  memory, or storage-space claim: replay and full index reconstruction still
  scale with retained data and history; future work needs bounded checkpoint
  format/retirement, shared Atlas allocation/scheduling infrastructure and
  same-runner benchmarks.

Native qualification uses `tests/sql_durable_subprocess_oracle.rs` with
separate writer/reader processes. Tests compare independently specified row
sets including abrupt process termination, normal close, explicit decisions,
abandonment, index reconstruction, deletion, competing writer exclusion,
unknown files, torn WAL and ordered transaction/LSN recovery. Hosted Linux and
macOS qualification, migration, independent final review, and legacy engine
defects remain separate gates. The default legacy API is not promoted by this
profile.

## Explicit migration from a reviewed legacy snapshot

Use the legacy application only to select and close the intended source. Its
main snapshot does not prove historical transaction correctness. Copy that
reviewed immutable main file into an isolated directory without its physical
or logical WAL, temporary state, or old index files. Do not use this procedure
to recover a live or interrupted legacy database.

`Connection::migrate_reviewed_legacy_snapshot(source, destination_root)`
read-only preflights the standalone snapshot (64 MiB initial limit) and
rejects malformed lengths, duplicate keys/fields, unknown schema metadata,
unsupported types and ambiguous locators. The destination root must not exist.
It imports all supported rows in one transaction in the separate staging
profile, closes and independently reopens it, compares declared schema
constraints/types, typed table scans and exact primary-key query results, then
publishes the verified child directory as `destination_root/profile`. Any
staging failure remains unpublished for inspection. The source file and legacy
indexes are never opened for writing or moved. This assumes exclusive control
of the destination root and a detached, immutable reviewed source; legacy
writers do not honor the new profile's file lease. This is not automatic WAL
recovery, live migration, or a reconstruction of historical transaction intent.

The native migration fixture creates actual legacy SQL output with two
schemas, a non-first integer primary key, a value above 2^53, NULL, signed values
and Unicode text. It verifies preservation and subsequent unique insertion in
a reopened migrated profile. Malformed/foreign inputs must not create a
destination root.
## Legacy explicit transactions

The transitional default API preserves the legacy zero-transaction
autocommit records and snapshot format. Explicit nonzero DML writes and
decisions now share the physical WAL; rollback restores the preceding rows
and derived index entries. Explicit legacy CREATE/DROP and persistent index
writes during an active transaction are rejected rather than producing an
unrecoverable partial change. This is not a general legacy recovery upgrade:
historical
autocommit/secondary-index persistence is not proven to be authoritative.
Use the detached reviewed-snapshot migration for the narrowly qualified
leased profile. Do not read a concurrently written legacy database.
At the raw legacy store boundary, transaction zero is an always-visible
autocommit barrier. A successful PUT replaces all previous row history, and
a DELETE removes that history even if the current physically committed state
is already absent. DELETE's Boolean result uses that current state, not an
older caller-supplied read snapshot. Both mutations reject undecided row
events using physical commit authority before changing the WAL or in-memory
state. Readers may still supply older or nonprefix commit sets; they cannot
see through the transaction-zero barrier. WAL replay applies the same
barrier in record order. The leased profile still rejects transaction zero.

### Raw row visibility and mutation admission

The volatile and physical stores share ordered PUT/DELETE events. Point
lookup, presence and visible scans take an own transaction ID and an
arbitrary valid subset of committed IDs within the retained reader horizon;
the subset need not be a chronological prefix. The latest visible event in
append order determines the value or its absence. A visible DELETE masks
all earlier values, while an invisible DELETE does not. An empty byte value
is a present row, distinct from a delete. Replay applies the same events
after deciding which transaction cohorts survived; rollback removes only
the aborted cohort. The physical WAL and current-row checkpoint formats
are unchanged.

Nonzero PUT retains the legacy overlapping-writer admission. Nonzero
DELETE requires every retained foreign row event's creator to have an
actual physical commit and to be included in the supplied mutation view;
it may also see its own transaction and transaction zero. This rejects
stale or forged mutation sets, including omitted older row decisions that
happen to be masked in the current view. The narrower *mutation* admission
does not restrict arbitrary valid read subsets. A DELETE of retained
history appends a tombstone even when the current row is absent. If there
is no retained history, a tombstone need not be materialized: there is no
earlier eligible value to mask, and any later PUT comes after the DELETE.
The physical DELETE record is still appended. Checkpoint admission tracks
outstanding nonzero data records independently of retained row events,
including unresolved no-history DELETEs. Once all such transactions have
physically synced terminal decisions, legacy checkpointing may retire the
WAL. Recovery instead retires abandoned IDs from the retained prefix.
Failed or uncertain WAL writes poison the live handle and retain the WAL;
leased storage never removes its authoritative WAL during checkpointing.
After a quiescent collection,
earlier live views are no longer eligible; WAL-only recovery may reconstruct
coherent older views until the next collection. These are low-level
visibility and checkpoint rules, not general concurrent legacy SQL isolation.
## Default legacy reopen and constraints (canonical integer catalog)

The transitional default API now rebuilds in-memory primary and secondary
UNIQUE indexes from transaction-visible rows rather than loading potentially
stale SQL index bytes. Reopening a canonical catalog is qualified for one
non-null integer primary key, integer/text columns without auto-increment,
simple ASCII identifiers (underscores allowed except the historical
"_pk_" delimiter), exact row locators and noncolliding index names. Empty
SQL catalogs and non-SQL stores retain their existing raw-store route.

A legacy file whose SQL schema or stored rows cannot prove this contract
is rejected on reopen; it is not silently converted, and the failed admission
does not checkpoint the source or remove its retained WAL. Unknown files
under the legacy index directory or symlinks are also rejected. Matching old
index files are not trusted or rewritten by recovery itself. A successful
explicit persist may regenerate those derived files using the existing
legacy persistence API.

Text primary keys remain usable for newly opened/live legacy sessions where
the old locator is not already occupied. The historical text codec can alias
different strings, so text-key reopen is deliberately rejected, even where
the original session had no observed collision. Keep the source unchanged;
review/export typed content using the originating application, then import it
under a new verified canonical integer-key schema. The bounded
reviewed-snapshot migration rejects such text-key sources; there is no
automatic conversion or proof of historical record ownership.

Constraint validation checks the visible canonical row set; duplicate INSERT
rows, duplicate/unknown column assignments, and multi-target UPDATEs that
would assign one non-null UNIQUE value to several rows fail before data/index
mutation. NULL remains admissible more than once in nullable UNIQUE columns.
This does not make legacy transaction-zero implicit writes failure-atomic
under I/O failure, qualify secondary uniqueness outside the documented typed
subset, repair arbitrary historical formats, or assert general database
parity. Legacy SQL connections take a nonblocking OS file lock on
`.kleio-legacy.lock` in the canonical parent directory through final checkpoint.
Keep this empty file in place. A second ordinary connection, including a reader
or another filename sharing the logical WAL and indexes, gets `LockConflict`.
Use a separate private directory per database. Closing or exiting releases the
lease. Older binaries, raw storage APIs, external file replacement and hard
links are outside this cooperative contract. Use the leased profile for its explicitly qualified
physical transaction and migration boundaries.

Canonical INTEGER/TEXT payload types are checked before either implicit or
explicit INSERT/UPDATE can acknowledge a row. The "_pk_" delimiter is
reserved in both table and column names. Composite legacy primary keys are
rejected before a schema is written. Existing pending checkpoint staging
(".tmp", even if parseable) blocks legacy SQL connection admission before
the loader promotes or removes anything. Duplicate checkpoint keys and
symlink/nonregular checkpoint or physical WAL paths are also rejected.
Preserve all candidates for a reviewed recovery decision; no automatic
promotion is authorized by this SQL route. The low-level historical
SimpleFileKvStore::new recovery contract is unchanged and is not the
qualified SQL admission route.
SQL row mutations use the same legacy canonical locator encoder and typed
ownership validator as indexed reads. Ambiguous raw text locators and
multiple reserved delimiters are rejected; valid text-key live sessions
retain the historical codec, not a new migration format. DELETE validates
all selected row locators before deleting, preserves the stored before-image
for undo, and rejects missing or foreign indexed locators. DROP TABLE
checks exact owned rows and required indexes before mutation; explicit
legacy DROP remains unsupported. This guards ordinary ownership and
validation failures, not implicit transaction-zero I/O atomicity.
### Cooperative committed-prefix observer (experimental)

An established leased v1, v2 or v3 writer may issue a bounded
authenticated receipt using `Connection::committed_snapshot_receipt`.
A separate process holding the receipt and the caller's trusted
32-byte session key can call `CommittedSnapshot::open(profile, receipt,
key)` while the original writer retains its exclusive lease. The observer
does not open a mutable Connection, create a WAL, checkpoint, acquire
the writer lock, or restore any indexes. Its immutable tables have
canonical names, schema-order typed cells, and signed integer PK order,
including empty-table schema, NULL and exact Decimal coefficient/scale.
It is not a SQL read connection or a general concurrent isolation mode.

The dedicated trusted IPC session key should be securely generated and
exchanged separately from receipt bytes; no key is persisted by this API.
The versioned receipt is HMAC-SHA256 authenticated and contains the
canonical profile path, writer-known committed decision and next LSN,
WAL prefix length, SHA-256 of its exact bytes, and file identity.
Anyone given the shared key can mint receipts, so this is authentication
within the cooperating trusted session, not a signature against that
participant. No general hostile-peer, adversarial path-race, or
power-loss guarantee is claimed. Stable Windows Rust supplies file
creation time but not file index/volume serial; Unix also binds device
and inode. On Windows a replacement with *identical* bytes and identity
timestamp cannot be distinguished, though the authenticated content is
the same. Changed-byte replacements and shorter files reject.

A valid CRC commit record can be readable while its original writer is
still in `sync_all`, or after an uncertain sync failure. Consequently
the observer never guesses a latest committed revision directly from
readable WAL bytes. At issuance the healthy leased writer resolves its
existing file, opens it without create/truncate, syncs the same handle
and captures the exact prefix; strict replay must agree with the
acknowledged transaction manager and physical store's committed IDs,
next LSN, and visible key/value bytes. A failed sync does not issue a
receipt or leave that store writable. A complete physical marker found
after recovery is only a recovered decision, not retrospective
acknowledgement of the old failed call; successful resync and
validation can issue a new receipt from the recovered current state.
A receipt issued earlier continues to represent that historical
boundary after later appends, rollback, abandonment, or uncertainty.
New profiles sync the empty WAL before writing the manifest.
Established profiles require that WAL, including historical v1/v2 directories
that might have been empty. Restore a known original WAL or use a separate,
reviewed export. Never substitute an empty log. A directory containing
`writer.lock` and any of `rows.db.wal`, `checkpoint.snap`,
`checkpoint.snap.tmp`, or `rows.db.wal.next` is reserved against legacy
admission and nested imports even if the manifest or active WAL is
damaged or missing. The guard does not restore or reinterpret an artifact.
These checks cannot detect replacement by a valid shorter WAL. An offline
observer also requires a previously issued receipt; it cannot certify
arbitrary disk bytes.

The observer captures exactly the authenticated same-file prefix once
and reuses the existing CRC parser and chronological two-pass decisions
over that immutable buffer. Bad or incomplete records *within* the
boundary fail closed; newer suffix bytes are not part of this snapshot.
Bounds are 16 KiB receipt, 4 KiB UTF-8 canonical path, 16 MiB WAL prefix,
1 MiB individual WAL field, 100,000 records, 10,000 visible row/schema/
catalog entries, 256 tables and 64 columns per table. These cap the
initial observer workload, not all writer histories or exact peak
memory: the prefix capture, version replay, typed rows, schema and
derived v3 catalog each allocate. The snapshot is read-only and no
database file contents/paths change, although OS access timestamps
may change on file reads.

### Storage garbage-collection horizon

The experimental low-level `KeyValueStore::gc` now takes a `GcHorizon`,
not a numeric oldest-transaction ID. Transaction start order does not establish
commit visibility: a reader started with an earlier writer still pending may
continue to exclude that writer after its commit. A numeric cutoff could
incorrectly remove the reader's historical version.

- `ReadersMayBeActive` is the conservative default for callers without
  proof of snapshot quiescence. An earlier event may be reclaimed when
  a later event from its same authoritatively committed transaction must
  mask it in every eligible view. Different-transaction tombstones remain
  until quiescence; pending cohorts are not inferred dead from their age.
- `Quiescent` requires the exclusive caller to establish that all earlier
  readers have finished and that future readers include the current
  committed set. The current internal maintenance handler checks the actual
  transaction manager's active set and outstanding shared store handles;
  it does not infer quiescence from the next transaction ID. A pre-reclamation frozen snapshot must not be used
  after declaring quiescence. For a row whose event creators are all
  committed in both the store and supplied view, the latest event determines
  the current value or absence; retain that value or remove the row.
  Pending or mismatched decisions do not authorize this compaction.

Both modes require authoritative terminal decisions as well as the supplied
current committed set for nonzero transactions. Unresolved events are
retained until actual commit/rollback; age alone never establishes an abort. Reclamation changes only in-memory version ownership,
not the WAL, SQL indexes, or legacy on-disk format.

This is an intentional source-level API change in the unpublished Kleio
development crate. It does not register external low-level readers, establish
ordinary concurrent independent SQL readers, or leased SQL maintenance. Those requirements remain separate.
File-store reclamation does not truncate the append-only physical WAL or
retire transaction IDs; opening that retained WAL may reconstruct historical
version metadata until the next eligible collection.

### Bare legacy SQL VACUUM

`VACUUM` (or `VACUUM;`) is a database-wide in-memory maintenance command for
legacy file-backed connections and the volatile QueryExecutor. It requires
an idle transaction manager and healthy storage decision authority. It does
not start or finish a transaction, advance the LSN, update indexes, write
or shrink either WAL, create a checkpoint, or compact files. Outstanding
strong or weak store handles retain the conservative reader horizon; a
held read guard produces a lock error rather than blocking maintenance.
Table-specific, FULL and parameterized targets are not admitted. A
parameterized execution of the bare statement accepts exactly zero values.

This SQL command is not admitted by leased profiles v1, v2 or v3.

## SQL parity profile `v4`

`Connection::open_sql_transactional(directory)` opens the opt-in leased `v4`
profile, extending the single-writer physical-WAL contract of `v1`–`v3` with:

- **Expanded SQL surface:** full PG/MariaDB column types, `UNIQUE`, `CHECK`
  (3VL), `DEFAULT`, `FOREIGN KEY`, composite PKs, column-level
  `SERIAL`/`IDENTITY` sequences (`sys:seq:<table>.<col>`), views and
  `INFORMATION_SCHEMA`, subqueries, window functions, CTEs, extended DML
  (`INSERT ... SELECT`, `ON CONFLICT` / `ON DUPLICATE KEY`, `RETURNING`,
  `TRUNCATE`), JSONB/temporal/regex operators, and `FILTER` aggregates. See
  [sql_support.md](sql_support.md).
- **Checkpointing (`checkpoint.snap`):** crash-safe snapshot creation and WAL
  rotation via `Connection::checkpoint` returning `CheckpointReceipt`.
- **MVCC snapshot readers:** `SnapshotReader` and Moirai-backed
  `AsyncSnapshotReader` (`AsyncConnection::async_snapshot_reader`) expose
  consistent read views without blocking the writer.
- **Execution & savepoints:** zero-copy `RowSource` scans with O(1) PK lookups
  and secondary index seeks, O(N + M) canonical hash joins, and O(1) create /
  O(delta) rollback `SAVEPOINT` before-images with PostgreSQL `25P02` semantics.
- **Buffered WAL & authoritative recovery:** the physical WAL keeps its append
  handle open with exact pre-allocation and calls `sync_all()` only on deciding
  records (`#124`). `RecoveryManager` verifies that `WalReader` and replay
  target the same canonical WAL identity and fails closed before mutating state
  if they disagree (`#193`).
- **Moirai concurrency:** `kleio-db` embeds with zero Tokio dependencies
  (normal, dev, or build). Async wrappers and parallel `WHERE` scans execute on
  `moirai-async`, `moirai-executor`, and `moirai-parallel` (`#194`).
