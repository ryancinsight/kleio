CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);
INSERT INTO t (id, v) VALUES (1, 10), (2, 20), (3, 30);
SELECT id, LAST_VALUE(v) OVER (ORDER BY id) AS lv FROM t ORDER BY id;
SELECT id, LAST_VALUE(v) OVER (ORDER BY id DESC) AS lv,
       FIRST_VALUE(v) OVER (ORDER BY id DESC) AS fv,
       LAST_VALUE(v + 1) OVER (ORDER BY id) AS plus_one
FROM t ORDER BY id;
CREATE TABLE win209 (id INTEGER PRIMARY KEY, grp INTEGER, k INTEGER, v INTEGER);
INSERT INTO win209 (id, grp, k, v) VALUES
    (1, 1, NULL, 40), (2, 1, 2, 20), (3, 2, 2, 90), (4, 1, 2, 20),
    (5, 1, 1, NULL), (6, 2, 1, 80), (7, 1, NULL, 40), (8, 3, 1, 50);
SELECT id,
       LAST_VALUE(v) OVER (PARTITION BY grp ORDER BY (k IS NULL), k) AS lv,
       COUNT(*) OVER (PARTITION BY grp ORDER BY (k IS NULL), k) AS peers_end,
       LAST_VALUE(v) OVER (PARTITION BY grp ORDER BY (k IS NULL) DESC, k DESC) AS rev,
       COUNT(*) OVER (PARTITION BY grp ORDER BY (k IS NULL) DESC, k DESC) AS rev_end,
       LAST_VALUE(grp) OVER (PARTITION BY grp) AS whole_grp,
       COUNT(*) OVER (PARTITION BY grp) AS grp_size,
       LAST_VALUE(id) OVER (PARTITION BY grp ORDER BY (k IS NULL), k, id DESC) AS split_ties
FROM win209 ORDER BY id;
SELECT id, LAST_VALUE(v) OVER () AS lv FROM t WHERE id < 0;
