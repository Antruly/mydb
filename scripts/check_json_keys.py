#!/usr/bin/env python3
"""Read-only preflight for JSON keys that exceed the ROW binary log limit."""

import argparse
import json
import os
import sys

import pymysql


def identifier(name):
    return "`" + name.replace("`", "``") + "`"


def oversized_key(document):
    if isinstance(document, dict):
        for key, value in document.items():
            size = len(key.encode("utf-8"))
            if size > 65535:
                return size
            nested = oversized_key(value)
            if nested:
                return nested
    elif isinstance(document, list):
        for value in document:
            nested = oversized_key(value)
            if nested:
                return nested
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database")
    parser.add_argument("table")
    parser.add_argument("column")
    parser.add_argument("--id", required=True, help="row identifier column")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=4837)
    parser.add_argument("--user", required=True)
    args = parser.parse_args()
    table, key, column = map(identifier, (args.table, args.id, args.column))
    checked = invalid = 0
    with pymysql.connect(
        host=args.host, port=args.port, user=args.user, database=args.database,
        password=os.environ.get("WB_PASSWORD", ""), charset="utf8mb4",
        cursorclass=pymysql.cursors.SSCursor, autocommit=True,
    ) as connection, connection.cursor() as cursor:
        cursor.execute(f"SELECT {key}, {column} FROM {table} WHERE {column} IS NOT NULL")
        for row_id, text in cursor:
            checked += 1
            size = oversized_key(json.loads(text, parse_int=str, parse_float=str))
            if size:
                invalid += 1
                print(json.dumps({"id": row_id, "key_bytes": size}, default=str))
    print(f"checked={checked} invalid={invalid}", file=sys.stderr)
    return int(invalid != 0)


if __name__ == "__main__":
    sys.exit(main())
