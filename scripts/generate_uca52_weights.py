#!/usr/bin/env python3
"""Generate MySQL UCA 5.2 primary weights from Unicode's licensed DUCET.

Usage: python3 scripts/generate_uca52_weights.py /path/to/allkeys-5.2.0.txt
Source: https://www.unicode.org/Public/UCA/5.2.0/allkeys.txt
The input is local; generation is deterministic and performs no network I/O.
"""
from pathlib import Path
import re
import struct
import sys

source = Path(sys.argv[1]).read_text()
if "@version 5.2.0" not in source:
    raise SystemExit("Expected Unicode 5.2.0 allkeys")
entries = []
for line in source.splitlines():
    line = line.split("#", 1)[0].strip()
    if ";" not in line or line.startswith("@"):
        continue
    points, weights = line.split(";", 1)
    points = points.split()
    # MySQL's base UCA 5.2 collations do not install DUCET contractions.
    if len(points) != 1:
        continue
    primary = [int(w, 16) for w in re.findall(r"\[[.*]([0-9A-F]+)\.", weights)]
    # MySQL's legacy UCA tables retain at most eight primary elements.
    entries.append((int(points[0], 16), [w for w in primary if w][:8]))
entries.sort()
packed = bytearray()
weights = []
for point, primary in entries:
    packed.extend(struct.pack("<IIH", point, len(weights), len(primary)))
    weights.extend(primary)
packed.extend(b"".join(struct.pack("<H", w) for w in weights))
root = Path(__file__).resolve().parent.parent
(root / "crates/wodenbase-charset/src/charset_uca52_primary.bin").write_bytes(packed)
module = root / "crates/wodenbase-charset/src/charset_uca52.rs"
module.write_text(re.sub(r"const COUNT: usize = \d+;", f"const COUNT: usize = {len(entries)};", module.read_text()))
