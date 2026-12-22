"""Independent Decimal order oracle (Python stdlib, exact integer inputs)."""
import decimal
import json
from pathlib import Path
import random
import sys

rng = random.Random(70)
limit = 10**38
scales = (0, 1, 4, 19, 37, 38)
pairs = [
    ((limit - 1, 0), (limit - 1, 38)),
    ((-(limit - 1), 0), (-(limit - 1), 38)),
    ((limit - 1, 38), (1, 0)),
    ((-(limit - 1), 38), (-1, 0)),
    ((limit - 1, 4), (limit - 2, 4)),
    ((-(limit - 1), 4), (-(limit - 2), 4)),
    ((0, 0), (0, 38)),
    ((1, 38), (0, 0)),
]
for _ in range(96):
    a = rng.randrange(-(limit - 1), limit)
    b = rng.randrange(-(limit - 1), limit)
    pairs.append(((a, rng.choice(scales)), (b, rng.choice(scales))))
for _ in range(24):
    a = rng.randrange(-(10**35 - 1), 10**35)
    shift = rng.randrange(1, 4)
    scale = rng.randrange(0, 38 - shift + 1)
    pairs.append(((a, scale), (a * 10**shift, scale + shift)))
    pairs.append(((a, scale), (a * 10**shift + rng.choice((-1, 1)), scale + shift)))

with decimal.localcontext() as context:
    context.prec = 100
    data = []
    for (a, sa), (b, sb) in pairs:
        av = decimal.Decimal(a).scaleb(-sa)
        bv = decimal.Decimal(b).scaleb(-sb)
        data.append([[str(a), sa], [str(b), sb], int(av > bv) - int(av < bv)])
output = json.dumps(data, separators=(",", ":"), ensure_ascii=True) + "\n"
path = Path(__file__).with_name("order.json")
if "--check" in sys.argv:
    if path.read_text(encoding="ascii") != output:
        raise SystemExit("order fixture differs")
else:
    path.write_text(output, encoding="ascii")
print(f"Python Decimal oracle: {len(data)} exact order cases")