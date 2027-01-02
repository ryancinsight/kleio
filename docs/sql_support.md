# SQL Support in Kleio (`v4` Transactional Profile)

This document summarizes the SQL language surface, concurrency APIs, storage
profile capabilities, and remaining gaps of Kleio's leased `v4` transactional
profile (`Connection::open_sql_transactional`).

> **Note:** Kleio was formerly called Oxidb. The legacy `Connection::open`
> prototype remains for backward compatibility and is not the recommended SQL
> surface. Use `Connection::open_sql_transactional` for the `v4` parity profile,
> or `Connection::open_transactional` for the narrower `v1`/`v2`/`v3` leased
> profiles documented in [transactional-profile-v1.md](transactional-profile-v1.md).

## Identifier Rules (`v4`)

Leased `v4` tables and columns validated by `validate_profile_schema_flags`
require simple ASCII alphanumeric identifiers starting with an ASCII letter
(for example, `orders`, `orgid`, `ranknum`).

## Data Types

`v4` validates and stores typed values with strict coercion rules:

| Family | SQL Syntax |
|---|---|
| Integer | `SMALLINT`, `INT`, `INTEGER`, `BIGINT`, `SERIAL`, `SMALLSERIAL`, `BIGSERIAL` |
| Exact numeric | `DECIMAL(p, s)`, `NUMERIC(p, s)`, bare `DECIMAL` / `NUMERIC` |
| Floating point | `REAL`, `FLOAT`, `FLOAT4`, `FLOAT8`, `DOUBLE [PRECISION]` |
| Character | `TEXT`, `CLOB`, `VARCHAR(n)`, `CHAR(n)`, `CHARACTER VARYING(n)` |
| Boolean | `BOOL`, `BOOLEAN` |
| Binary | `BLOB`, `BYTEA`, `BINARY`, `VARBINARY` (hex literals `\x...`, `X'...'`) |
| Temporal | `DATE`, `TIME`, `DATETIME`, `TIMESTAMP [WITH|WITHOUT TIME ZONE]`, `TIMESTAMPTZ`, `INTERVAL` |
| Identifiers & JSON | `UUID`, `JSON`, `JSONB` |

## DDL & Constraints

- `CREATE TABLE [IF NOT EXISTS]` with column and table-level constraints:
  - `PRIMARY KEY` (single-column, non-integer, and composite)
  - `UNIQUE` (single- and multi-column; `NULL` values remain distinct)
  - `NOT NULL`
  - `CHECK (...)` (evaluated under SQL three-valued logic: `TRUE`/`NULL` pass, `FALSE` fails)
  - `DEFAULT <expr>`
  - `FOREIGN KEY (...) REFERENCES <parent> (...) [ON DELETE/UPDATE NO ACTION|RESTRICT|CASCADE|SET NULL]`
  - Column-level sequences: `SERIAL` / `BIGSERIAL` / `SMALLSERIAL` and `GENERATED {ALWAYS|BY DEFAULT} AS IDENTITY`, persisted durably under `sys:seq:<table>.<col>`
- `DROP TABLE [IF EXISTS] [RESTRICT|CASCADE]`
- `ALTER TABLE` (`ADD COLUMN`, `DROP COLUMN [IF EXISTS]`, `RENAME COLUMN`, `RENAME TO`, `ADD CONSTRAINT`, `DROP CONSTRAINT [IF EXISTS]`)
- `CREATE [UNIQUE] INDEX [IF NOT EXISTS]` and `DROP INDEX [IF EXISTS]` (persisted under `sys:index:<name>`)
- `CREATE VIEW` / `DROP VIEW` with virtual read-only `INFORMATION_SCHEMA.TABLES`, `INFORMATION_SCHEMA.COLUMNS`, and `INFORMATION_SCHEMA.VIEWS`

## DML

- `INSERT INTO ... VALUES (...), ...` (multi-row, parameterized, `DEFAULT`, `OVERRIDING SYSTEM VALUE`)
- `INSERT INTO ... SELECT ...`
- `ON CONFLICT DO NOTHING` / `ON CONFLICT DO UPDATE` and `ON DUPLICATE KEY UPDATE`
- `UPDATE ... SET ... [WHERE ...]`
- `DELETE FROM ... [WHERE ...]`
- `TRUNCATE [TABLE]`
- `RETURNING ...` projection on extended DML statements

## Query Execution (`SELECT`)

- Column projections, aliases, `DISTINCT`, `ORDER BY`, `LIMIT`, `OFFSET`
- `WHERE` with full boolean expressions (`AND`, `OR`, `NOT`, parentheses, 3VL `NULL` semantics), comparisons (including null-safe `<=>`), `IS [NOT] NULL`, `BETWEEN`, `LIKE`
- `JOIN` (`INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`) using O(N + M) canonical hash joins
- Index-backed O(1) primary-key lookups and `sys:index:`/`idx_*` seeks with zero-copy row sources
- `GROUP BY`, `HAVING`, standard aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), `STRING_AGG` / `GROUP_CONCAT`, and `FILTER (WHERE ...)`
- Set operations (`UNION [ALL]`, `INTERSECT`, `EXCEPT`)
- Common Table Expressions (`WITH` and bounded `WITH RECURSIVE`)
- Subqueries: correlated and uncorrelated `EXISTS`, `IN`, `NOT IN` (3VL), and scalar subqueries
- Window functions (`OVER (PARTITION BY ... ORDER BY ...)`): `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, and aggregate windows
- JSON/JSONB operators (`->`, `->>`, `@>`), temporal helpers (`NOW`, `CURRENT_DATE`, `EXTRACT`, `DATE_TRUNC`), and zero-dependency bounded regex matching

## Transactions & Isolation

- `BEGIN`, `COMMIT`, `ROLLBACK` backed by the append-only physical WAL with an open append handle, exact pre-allocation, and decision-only `sync_all()`
- `SAVEPOINT`, `RELEASE [SAVEPOINT]`, `ROLLBACK TO [SAVEPOINT]` with O(1) create / O(delta) rollback before-images and PostgreSQL `25P02` aborted-transaction handling
- Crash-safe `checkpoint.snap` snapshot rotation and WAL identity validation on recovery (fail-closed if reader and replay WAL paths disagree)
- MVCC read snapshots via `SnapshotReader` and `AsyncSnapshotReader`

## Concurrency & Runtime (Moirai)

- Root `kleio-db` has **zero Tokio dependencies** across normal, dev, and build dependency graphs (`#194`).
- `AsyncConnection` and `AsyncSnapshotReader` run on `moirai-async` / `moirai-executor` (`default-features = false`).
- Parallel `v4` `WHERE` filtering and scoped snapshot reads use `moirai-parallel`.
- Vector similarity batching delegates to `hermes-simd`.

## Vendor Logical Migration

- **`v1` (`migrate_vendor_logical_v1` / `migrate_vendor_logical_files_v1`)**: single-table, `Int64`/`Decimal`/`Utf8`, targets `v2` (unchanged for backward compatibility with PG/MariaDB CI oracles).
- **`v2` (`migrate_vendor_logical_v2` / `migrate_vendor_logical_files_v2`)**: multi-table streaming JSONL importer targeting `v4` with all `v4` types, single/composite `PRIMARY KEY`, `UNIQUE`, `CHECK`, `DEFAULT`, `FOREIGN KEY`, and column-level `SERIAL`/`IDENTITY` sequence restoration (`#197`).

## Honest Remaining Gaps

- No PostgreSQL or MariaDB wire protocol server or stock client drivers (`psql`/`mariadb`).
- Identifiers in `v4` parity schemas are restricted to simple ASCII alphanumeric names starting with a letter.
- Range-ordered B-tree secondary indexes (current secondary indexes support equality seeks and uniqueness).
- Standalone `CREATE SEQUENCE` / `NEXTVAL` / `SETVAL` SQL objects (sequences are column-level `SERIAL`/`IDENTITY`).
- Stored procedures, triggers, user-defined functions, and full cost-based query optimizer statistics.
- Multi-writer concurrent SQL DML (leased profiles remain exclusive single-writer with MVCC snapshot readers).
- Workspace example sub-crates (e.g., `examples/file_server`) retain their own `Cargo.toml` dependencies outside `kleio-db`.
