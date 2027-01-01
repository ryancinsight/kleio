"""Explicit vendor equality/outer join observations; never infer Kleio typed equality from them."""
import argparse
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parent
KINDS = ("INNER", "LEFT", "RIGHT", "FULL")
PREDICATE = "l.k = r.k AND l.grp = r.grp"
# MariaDB documents JSON_EQUALS(NULL, ...) as SQL NULL, but 11.4.14
# Item_func_json_equals::val_bool returns true with null_value set. The hosted
# a1b6e76 oracle observed spurious SQL-NULL matches in all three join kinds.
# See MariaDB/server tag mariadb-11.4.14, sql/item_jsonfunc.cc:633,
# and retained failure artifact 18388952767 (run 53107639566).
# Guard the structural comparator explicitly; raw text equality stays unguarded.
STRUCTURAL = ("l.k IS NOT NULL AND r.k IS NOT NULL AND "
              "JSON_EQUALS(l.k, r.k) AND l.grp = r.grp")
VENDORS = ("postgresql", "mariadb")


def setup(vendor):
    return (ROOT / "rows.sql").read_text().replace(
        "JSON_TYPE", "JSONB" if vendor == "postgresql" else "JSON"
    )


def select(label, join):
    # Positive IDs in the fixture make zero an unambiguous unmatched row marker.
    return (f"SELECT '{label}', COALESCE(l.lid,0), COALESCE(r.rid,0) FROM {join} "
            "ORDER BY COALESCE(l.lid,0), COALESCE(r.rid,0);")


def queries(vendor):
    result = [setup(vendor)]
    for kind in KINDS:
        if vendor == "mariadb" and kind == "FULL":
            # MariaDB 11.4 has no native FULL OUTER JOIN. Do not silently report
            # UNION emulation as native full join equivalence.
            continue
        result.extend([
            select(f"on-{kind}", f"l {kind} JOIN r ON {PREDICATE}"),
            select(f"nested-{kind}", f"l {kind} JOIN r ON ({PREDICATE}) OR FALSE"),
            select(f"using-{kind}", f"l {kind} JOIN r USING (k, grp)"),
            select(f"natural-{kind}", f"l NATURAL {kind} JOIN r"),
        ])
        if vendor == "mariadb":
            result.append(select(f"structural-{kind}", f"l {kind} JOIN r ON {STRUCTURAL}"))
    return "\n".join(result) + "\n"


def expected(vendor):
    out = []
    structural_match = [(1, 10), (1, 11), (4, 40), (5, 50)]
    structural_left = [(2, 0), (3, 0)]
    structural_right = [(0, 20), (0, 30)]
    raw_match = [(1, 11), (4, 40)]
    raw_left = [(2, 0), (3, 0), (5, 0)]
    raw_right = [(0, 10), (0, 20), (0, 30), (0, 50)]

    def emit(label, kind, structural):
        pairs = (structural_match if structural else raw_match).copy()
        if kind in ("LEFT", "FULL"):
            pairs += structural_left if structural else raw_left
        if kind in ("RIGHT", "FULL"):
            pairs += structural_right if structural else raw_right
        out.extend(f"{label}-{kind}\t{l}\t{r}" for l, r in sorted(pairs))

    for kind in KINDS:
        if vendor == "mariadb" and kind == "FULL":
            continue
        for label in ("on", "nested", "using", "natural"):
            emit(label, kind, vendor == "postgresql")
        if vendor == "mariadb":
            emit("structural", kind, True)
    return "\n".join(out) + "\n"


def verify(vendor, actual):
    want = expected(vendor)
    if actual != want:
        import difflib
        raise ValueError("vendor observations differ from documented hypothesis:\n" +
                         "".join(difflib.unified_diff(want.splitlines(True), actual.splitlines(True),
                                                     fromfile="expected", tofile="actual")))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("vendor", choices=VENDORS)
    parser.add_argument("mode", choices=("sql", "expected", "verify"))
    args = parser.parse_args()
    if args.mode == "sql":
        print(queries(args.vendor), end="")
    elif args.mode == "expected":
        print(expected(args.vendor), end="")
    else:
        verify(args.vendor, sys.stdin.read())
        print(f"{args.vendor}: {len(expected(args.vendor).splitlines())} observations verified")


if __name__ == "__main__":
    main()
