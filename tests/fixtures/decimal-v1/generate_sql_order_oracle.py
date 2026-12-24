"""Independent exact ordering oracle; PostgreSQL default NULL placement.

No Kleio implementation is used. PostgreSQL 19 docs §7.5 define NULL as
larger than non-NULL by default and independent column directions.
"""
from decimal import Decimal
from functools import cmp_to_key

rows = [(5, "9999999999999999.9999"), (2, "-0.0100"),
        (6, "9999999999999999.9998"), (4, "1.0000"),
        (1, "-9999999999999999.9999"), (7, "1.0000"), (3, "0.0000"),
        (9, None), (8, None)]
typed = [(key, None if value is None else Decimal(value)) for key,value in rows]

def compare(a, b, desc=False, tie_desc=False):
    if a[1] is None:
        cmp = 0 if b[1] is None else 1
    elif b[1] is None:
        cmp = -1
    else:
        cmp = (a[1] > b[1]) - (a[1] < b[1])
    if cmp:
        return -cmp if desc else cmp
    cmp = (a[0] > b[0]) - (a[0] < b[0])
    return -cmp if tie_desc else cmp

for desc, tie_desc, expected in [
    (False,False,[1,2,3,4,7,6,5,8,9]),
    (False,True,[1,2,3,7,4,6,5,9,8]),
    (True,False,[8,9,5,6,4,7,3,2,1]),
]:
    actual = [key for key,_ in sorted(typed,key=cmp_to_key(lambda a,b:compare(a,b,desc,tie_desc)))]
    assert actual == expected
    print(actual)
