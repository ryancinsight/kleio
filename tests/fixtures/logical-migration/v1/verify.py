import csv
from decimal import Decimal
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parent
EXPECTED = json.loads((ROOT / 'expected.json').read_text(encoding='utf-8'))
DIAG = json.loads((ROOT / 'diagnostics.json').read_text(encoding='utf-8'))


def typed_rows(lines):
    rows = []
    for line, cols in enumerate(csv.reader(lines, delimiter='\t', quoting=csv.QUOTE_NONE), 1):
        if len(cols) != 3:
            raise ValueError(f'line {line}: expected three tab-separated fields')
        key, amount, encoded = cols
        if not re.fullmatch(r'(?:0|-?[1-9][0-9]*)', key) or not -(2**63) <= int(key) < 2**63:
            raise ValueError(f'line {line}: invalid signed int64')
        if not re.fullmatch(r'-?(?:0|[1-9][0-9]{0,15})\.[0-9]{4}', amount):
            raise ValueError(f'line {line}: expected canonical exact decimal(20,4)')
        if encoded == 'N':
            memo = None
        elif re.fullmatch(r'T(?:[0-9A-F]{2})*', encoded):
            memo = bytes.fromhex(encoded[1:]).decode('utf-8', errors='strict')
        else:
            raise ValueError(f'line {line}: invalid nullable text encoding')
        rows.append([key, amount, memo])
    return rows


def self_test():
    assert EXPECTED['format_version'] == DIAG['format_version'] == 1
    assert DIAG['phase'] == 'preflight' and DIAG['destination_mutation'] is False
    assert all(c['code'] == 'unsupported_object.' + c['kind'] and c['action'] == 'reject'
               for c in DIAG['cases'])
    fixture = ['1\t-0.0100\tN\n', '2\t9999999999999999.9999\tT\n',
               '9007199254740993\t0.0000\tT4E554C4C\n',
               '9007199254740994\t1234.5678\tTCEB2\n',
               '9007199254740995\t9999999999999999.9998\tTF09F9A80\n']
    rows = typed_rows(fixture)
    assert rows == EXPECTED['rows']
    boundary = {key: amount for key, amount, _ in rows}
    high, adjacent = boundary['2'], boundary['9007199254740995']
    assert Decimal(high) - Decimal(adjacent) == Decimal('0.0001')
    assert float(high) == float(adjacent), 'fixture must detect a binary64 round trip'
    for damaged in ['9223372036854775808\t0.0000\tN', '1\t1\tN', '1\t1.0000\tTFF']:
        try:
            typed_rows([damaged])
        except ValueError:
            continue
        raise AssertionError(f'incorrectly accepted {damaged!r}')
    print('Static fixture and three negative verifier checks passed; upstream SQL not executed.')


if __name__ == '__main__':
    if len(sys.argv) != 2:
        raise SystemExit('usage: python verify.py --self-test | projection.tsv')
    if sys.argv[1] == '--self-test':
        self_test()
    else:
        with Path(sys.argv[1]).open(encoding='utf-8', newline='') as f:
            actual = typed_rows(f)
        if actual != EXPECTED['rows']:
            raise SystemExit(f'rows differ: expected {EXPECTED["rows"]!r}, got {actual!r}')
        print(f'Verified {len(actual)} source rows against typed oracle.')
