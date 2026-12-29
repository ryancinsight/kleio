# Explicit window frames in Kleio

The relational SELECT executor supports frames for FIRST_VALUE, LAST_VALUE and window aggregates. Rows in a partition are sorted by the window ORDER BY. A final query ORDER BY only changes presentation. Without a frame clause the frame extends from the partition start through the last peer. Without a window ordering all rows are peers.

```sql
SELECT id,
       SUM(amount) OVER (PARTITION BY account ORDER BY id ROWS 2 PRECEDING),
       COUNT(*) OVER (ORDER BY price RANGE BETWEEN 5 PRECEDING AND 5 FOLLOWING),
       LAST_VALUE(price) OVER (ORDER BY price GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING)
FROM sales ORDER BY id;
```

| Unit | What one step means | Ordering requirement |
|---|---|---|
| ROWS | A physical row | Use a unique tie-breaker for repeatable positions. |
| RANGE | A distance from the current key | Offset bounds require one numeric, date or timestamp key. CURRENT ROW includes all peers. |
| GROUPS | A group with equal ordering keys | At least one ordering key is required. |

Bounds support UNBOUNDED PRECEDING, a nonnegative offset PRECEDING, CURRENT ROW, a nonnegative offset FOLLOWING and UNBOUNDED FOLLOWING. A single bound implies an end of CURRENT ROW. Bounds in the same category can produce an empty frame. Empty frames return zero for counts and NULL for endpoint values and other aggregates. Ranking and LAG/LEAD refer to the whole partition.

Kleio accepts EXCLUDE CURRENT ROW, GROUP, TIES and NO OTHERS. TIES retains the current row only if it already belongs to the frame. MariaDB 11.4 lacks GROUPS and exclusions. Use the shared ROWS and numeric RANGE cases for portable queries. See [PostgreSQL 17](https://www.postgresql.org/docs/17/sql-expressions.html#SYNTAX-WINDOW-FUNCTIONS) and [MariaDB](https://mariadb.com/docs/server/reference/sql-functions/special-functions/window-functions/window-functions-overview).

Offsets can be literals, parameters or constant arithmetic and casts. ROWS and GROUPS require integers. Temporal RANGE accepts INTERVAL values with nonnegative components. Month shifts clip at month end. Zoned timestamps use Kleio's UTC timeline. There is no session-zone daylight-saving adjustment. Explicit intervals with mixed positive and negative components and general SQL functions in offsets are outside this implementation.

## Execution cost

After sorting, all three modes use advancing cursors. With calendar intervals, PostgreSQL 17 keeps an already advanced frame boundary even when a later month-end calculation clips to an earlier time on the same day. The temporal fixture pins this behavior. Exclusions split a frame into at most three borrowed slices. The frame traversal keeps constant auxiliary state. Keys, partitions and results still consume memory proportional to their sizes.

For unfiltered, non-distinct integer columns with no exclusion, SUM, COUNT and AVG add and remove values as endpoints advance. COUNT(*) uses slice lengths. Other cases use the existing aggregate evaluator and can scan each frame, so large overlapping frames can still take quadratic time. Moving averages use the same arithmetic as ordinary integer aggregates.

The [fixtures](../tests/fixtures/frames196/) include separate PostgreSQL and cross-vendor cases. Run `cargo test --locked --test window_frames_196` for correctness and `cargo test --locked --release --test window_frames_196_cost -- --ignored --nocapture` for runtime and calling-thread allocation checks.
