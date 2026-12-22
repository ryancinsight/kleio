SELECT id::text, amount::text,
       CASE WHEN memo IS NULL THEN 'N' ELSE 'T' || upper(encode(convert_to(memo, 'UTF8'), 'hex')) END
FROM ledger ORDER BY id;
