# SQL parity scope for the v4 connection

Use `Connection::open_sql_transactional` for this SQL surface. Statements use
the recursive-descent cursor in `src/core/query/sql/parser/cursor.rs`.
The SELECT, expression, DML and DDL modules implement productions on the
same cursor or consume it by reference. SQL savepoints also retain a fast
path for simple names. The legacy command AST and the earlier leased
storage profiles keep their compatibility contracts.

## Supported forms and limits

| Area | Scope |
| --- | --- |
| Joins | USING and NATURAL expose each common column once for unqualified reads. Qualified references keep the original values. LATERAL accepts a derived table on the right of comma, CROSS, INNER or LEFT joins. Correlated sources run per left row. |
| Aggregates | GROUPING SETS, ROLLUP, WITH ROLLUP, CUBE and GROUPING use column keys. CUBE expands up to 4,096 sets. ARRAY_AGG uses a JSON array, preserves NULL elements and consumes input order. Use an ordered subquery for deterministic input. |
| Expressions | DATE_PART, month-end clipping and the existing UTC temporal representation apply. SIMILAR TO uses the bounded regex engine and SQL wildcards. |
| Catalog | CREATE SCHEMA qualifies v4 table names. The public namespace is the default. The pg_catalog surface includes projections of pg_tables, pg_views and pg_matviews. |
| Views | Materialized rows are stored with the view definition. REFRESH replaces the snapshot in a transaction. Creation and refresh require memory for the result. |
| Tables | CREATE TABLE AS infers types from non-null values. Empty and all-null columns lack type evidence. ALTER supports default, nullability, adding a primary key and guarded type conversions. Changing indexed or referenced key types is unsupported. |
| Session tables | CREATE TEMP[ORARY] TABLE accepts simple columns or AS SELECT. INSERT, SELECT, DROP, transaction rollback and savepoint rollback operate on session data. Names cannot shadow persistent relations. Session tables are excluded from committed snapshot readers. |
| Constraints | DEFERRABLE INITIALLY DEFERRED foreign keys with NO ACTION are checked against the transaction-visible state before durable commit. RESTRICT and cascading actions retain immediate behavior. SET CONSTRAINTS is outside this subset. |
| Planning | PREPARE and EXECUTE bind SELECT or WITH statements on each execution. DEALLOCATE releases the parsed query. EXPLAIN describes logical operations. ANALYZE executes the read and adds a row count. |
| Functions | CREATE FUNCTION with named, typed arguments supports scalar SQL RETURN expressions and LANGUAGE SQL AS 'SELECT expression'. Direct SELECT calls resolve a stored definition during parsing. No procedural languages, recursion, overloads or external code. |
| Triggers | AFTER INSERT FOR EACH ROW can project NEW fields into another table. Both writes share a transaction. Each table can participate in one projection. Drop the trigger before changing either table. |

## Reproduction

The shared SQL fixture has one ROLLUP spelling translation in the PostgreSQL
job. The PostgreSQL and MariaDB fixtures cover dialect-specific syntax.
The vendor jobs and the native test compare against the same checked-in
rows. The native suite additionally exercises rollback, reopen and rejection.

```sh
cargo test --locked -p kleio-db --test sql_frontend_196
cargo test --locked --release -p kleio-db --test sql_frontend_196_cost -- --ignored --nocapture --test-threads=1
```

The paired release workflow compiles one identical harness against the
base and candidate. It alternates run order and compares per-workload
median latency, allocation attempts and requested bytes. The separate
candidate scaling test exercises USING, ROLLUP and prepared reads.
Allocation totals cover the calling thread, including result construction.
They exclude worker threads and do not measure retained heap or peak RSS.
