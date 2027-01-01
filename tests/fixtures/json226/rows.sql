CREATE TABLE l (lid INTEGER PRIMARY KEY, k JSON_TYPE, group_id INTEGER);
CREATE TABLE r (rid INTEGER PRIMARY KEY, k JSON_TYPE, group_id INTEGER);
INSERT INTO l VALUES
  (1, '{"z":[0.0],"a":true}', 7),
  (2, '{"z":[0.0],"a":true}', 8),
  (3, NULL, 7), (4, 'null', 7), (5, '[1]', 7);
INSERT INTO r VALUES
  (10, '{"a":true,"z":[-0.0]}', 7),
  (11, '{"z":[0.0],"a":true}', 7),
  (20, '{"z":[0.0],"a":true}', 9),
  (30, NULL, 7), (40, 'null', 7), (50, '[1.0]', 7);
