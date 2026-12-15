#!/usr/bin/env python3
"""Preview bounded Zone Map maintenance and optionally repair selected ranges."""

import argparse
from collections import Counter, defaultdict
from getpass import getpass
from itertools import groupby
import json
import os
import time

import pymysql

REPAIRABLE = {"UNTRUSTED", "MISSING", "UNKNOWN", "MEMBERSHIP_MISSING"}
BUSY = {"RUNNING", "PAUSING", "PAUSED", "CANCELLING"}


def positive(value):
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return number


def quote(name):
    return "`" + name.replace("`", "``") + "`"


def inspect_storage(cursor, schema, table):
    cursor.execute(
        "SELECT table_schema,table_name,storage_id,partition_name,generation,"
        "zone_pages,heap_pages,repair_state,repair_stop_reason,rebuild_state "
        "FROM information_schema.wb_zone_map_storage "
        "WHERE table_schema=%s AND table_name=%s ORDER BY storage_id",
        (schema, table),
    )
    # I_S comparison collations can match more than the requested spelling.
    return {int(row[2]): row for row in cursor if row[:2] == (schema, table)}


def inspect_zone(cursor, schema, table, storage, zone):
    cursor.execute(
        "SELECT column_name,coverage_reason FROM information_schema.wb_zone_maps "
        "WHERE table_schema=%s AND table_name=%s AND storage_id=%s AND zone_id=%s",
        (schema, table, storage, zone),
    )
    return list(cursor)


def ranges(zones, batch):
    for _, group in groupby(enumerate(zones), lambda pair: pair[1] - pair[0]):
        contiguous = [zone for _, zone in group]
        for start in range(0, len(contiguous), batch):
            window = contiguous[start:start + batch]
            yield window[0], window[-1]


def run(cursor, schema, table, first, budget, batch, rate, apply, selected=None):
    heaps = inspect_storage(cursor, schema, table)
    if selected is not None:
        heaps = {key: row for key, row in heaps.items() if key in selected}
    if not heaps or (selected and set(heaps) != set(selected)):
        raise ValueError("No matching visible heap. Check exact names and storage IDs.")
    # One diagnostic equality probe per inspected zone. Interleave leaves
    # so a large first partition cannot consume the whole sample.
    todo = defaultdict(list)
    reasons = defaultdict(Counter)
    checked = Counter()
    deferred = {}
    active = list(heaps)
    while budget and active:
        for sid in active.copy():
            row = heaps[sid]
            zone = first + checked[sid]
            if zone * row[5] >= row[6]:
                active.remove(sid)
                continue
            if row[7] in BUSY or row[9] == "RUNNING":
                deferred[sid] = (row[7], row[8], row[9])
            evidence = inspect_zone(cursor, schema, table, sid, zone)
            if not evidence:
                raise ValueError("Zone metadata unavailable or hidden. Restart preview.")
            for name, reason in evidence:
                reasons[sid][name, reason] += 1
            if any(reason in REPAIRABLE for _, reason in evidence):
                todo[sid].append(zone)
            checked[sid] += 1
            budget -= 1
            if not budget:
                break

    order = sorted(heaps, key=lambda sid: (-len(todo[sid]), sid))
    for sid in order:
        row = heaps[sid]
        pages = sum(min(row[5], row[6] - z * row[5]) for z in todo[sid])
        print(json.dumps(dict(storage_id=sid, partition=row[3], first=first,
                              inspected=checked[sid], targets=len(todo[sid]),
                              skipped=checked[sid] - len(todo[sid]),
                              nominal_heap_pages=pages, deferred=deferred.get(sid),
                              columns=[(c, r, n) for (c, r), n in sorted(reasons[sid].items())])))
    if not apply:
        return
    until = time.monotonic()
    for sid in order:
        if sid in deferred:
            continue
        for lo, hi in ranges(todo[sid], min(batch, 64, rate)):
            time.sleep(max(0, until - time.monotonic()))
            current = inspect_storage(cursor, schema, table).get(sid)
            if (not current or current[3:7] != heaps[sid][3:7]
                    or current[7] in BUSY or current[9] == "RUNNING"):
                raise RuntimeError("Heap changed or busy. Start a fresh preview.")
            until = time.monotonic() + (hi + 1 - lo) / rate
            cursor.execute(
                f"REPAIR ZONE MAP {quote(schema)}.{quote(table)} STORAGE {sid} "
                f"ZONES {lo} TO {hi}"
            )
            result = cursor.fetchone()
            print(json.dumps(dict(repair=result)))
            if result[1] != "COMPLETE":
                raise RuntimeError("Repair stopped or deferred. Inspect STATUS before retrying.")
            # Publication may advance generation. Never resume a cursor from
            # a different connection or silently adopt a new storage identity.
            updated = inspect_storage(cursor, schema, table).get(sid)
            if not updated or updated[3] != current[3] or updated[5:7] != current[5:7]:
                raise RuntimeError("Heap changed during repair. Start a fresh preview.")
            heaps[sid] = updated


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("schema")
    parser.add_argument("table")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=positive, default=4837)
    parser.add_argument("--user", required=True)
    parser.add_argument("--storage", action="append", type=positive)
    parser.add_argument("--first", default=0, type=int)
    parser.add_argument("--max-zones", default=64, type=positive)
    parser.add_argument("--batch", default=8, type=positive)
    parser.add_argument("--zones-per-second", default=16, type=positive)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    if args.first < 0:
        parser.error("--first must be nonnegative")
    password = os.environ.get("WB_ZONE_REPAIR_PASSWORD")
    if password is None:
        password = getpass()
    with pymysql.connect(host=args.host, port=args.port, user=args.user,
                         password=password, database=args.schema, autocommit=True) as db:
        with db.cursor() as cursor:
            run(cursor, args.schema, args.table, args.first, args.max_zones,
                args.batch, args.zones_per_second, args.apply, args.storage)


if __name__ == "__main__":
    main()
