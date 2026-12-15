#!/usr/bin/env python3
"""Generate MySQL's base UCA 9 three-level CE table from official Unicode data.

Input is Unicode UCA/9.0.0/allkeys.txt. The MySQL UCA-900 table stores at
most eight CEs for each scalar. Contractions and normalization are not used
by the base collation; algorithmic Hangul and implicit weights are runtime.
"""
import re
import struct
import sys
from pathlib import Path

source = Path(sys.argv[1]).read_text()
if '@version 9.0.0' not in source:
    raise SystemExit('Expected Unicode 9.0.0 allkeys.txt')
rows = []
for line in source.splitlines():
    line = line.split('#')[0].strip()
    if ';' not in line or line.startswith('@'):
        continue
    name, value = line.split(';')
    if len(name.split()) != 1:
        continue
    ce = [tuple(int(x, 16) for x in m) for m in re.findall(
        r'\[[.*]([0-9A-F]+)\.([0-9A-F]+)\.([0-9A-F]+)\]', value)][:8]
    rows.append((int(name, 16), ce))
# MySQL 8.0's generated final Hangul page uses tertiary weight 3 and
# includes the twelve unassigned scalar slots before Jamo Extended-B.
# Preserve that published table behavior instead of silently substituting
# the generic UCA algorithm. Verified against all scalar WEIGHT_STRINGs.
by_cp = dict(rows)
for cp in range(0xD700, 0xD7B0):
    index = cp - 0xAC00
    jamo = [0x1100 + index // 588, 0x1161 + (index % 588) // 28]
    if index % 28:
        jamo.append(0x11A7 + index % 28)
    by_cp[cp] = [(a, b, 3 if c else 0) for j in jamo for a, b, c in by_cp[j]]
rows = sorted(by_cp.items())
index = bytearray()
weights = bytearray()
for cp, ce in rows:
    index.extend(struct.pack('<IIH', cp, len(weights) // 6, len(ce)))
    for triple in ce:
        weights.extend(struct.pack('<HHH', *triple))
path = Path('crates/wodenbase-charset/src/charset_uca9_as_cs.bin')
path.write_bytes(index + weights)
print(len(rows), 'scalars;', path.stat().st_size, 'bytes')
