"""Capture public mysql/sys column attributes from a clean MySQL 8.0.46 socket."""
import argparse
import json
from pathlib import Path

import pymysql


def wire_shapes(cur, rows):
    """Read field definitions only. No object contents enter this fixture."""
    root = Path(__file__).resolve().parents[1]
    objects = {row[:2] for row in rows}
    for schema, key in [("information_schema", "name"), ("performance_schema", "table_name")]:
        fixture = root / "tests/fixtures/mysql80" / f"mysql80-{schema.replace('_', '-')}-8.0.46.json"
        for obj in json.loads(fixture.read_text())["tables"]:
            if obj[key] not in {"RESOURCE_GROUPS", "TABLESPACES", "TABLESPACES_EXTENSIONS"}:
                objects.add((schema, obj[key]))
    lines = []
    count = 0
    for schema, table in sorted(objects):
        shapes = []
        for charset in ("NULL", "latin1", "utf8mb4"):
            cur.execute(f"SET character_set_results={charset}")
            cur.execute(f"SELECT * FROM `{schema}`.`{table}` LIMIT 0")
            shapes.append(cur._result.fields)
        fields = [schema, table]
        if len(set(map(len, shapes))) != 1:
            raise ValueError(f'Column count changed for {table}')
        for native, single, wide in zip(*shapes):
            if not native.name == single.name == wide.name:
                raise ValueError(f"Unstable column list for {table}")
            if wide.length != single.length and wide.length != min(2**32 - 1, single.length * 4):
                raise ValueError(f"Unexpected length conversion for {table}.{native.name}")
            # One token per field in ordinal order. The name guards stale fixtures.
            fields.append(":".join(map(str, (
                native.name, native.type_code, native.length, single.length,
                native.scale, native.charsetnr, native.flags & 33,
            ))))
            count += 1
        lines.append("\t".join(fields))
    if len(lines) != 326 or count != 3530:
        raise ValueError("Unexpected shared wire schema shape")
    (root / "src/engine/mysql80_system_wire.tsv").write_bytes(("\n".join(lines) + "\n").encode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    args = parser.parse_args()
    with pymysql.connect(unix_socket=args.socket, user="root") as conn, conn.cursor() as cur:
        cur.execute("SELECT VERSION()")
        if cur.fetchone()[0] != "8.0.46":
            raise ValueError("Expected MySQL Community 8.0.46")
        cur.execute("""
            SELECT TABLE_SCHEMA,TABLE_NAME,COLUMN_NAME,COLUMN_DEFAULT,CHARACTER_SET_NAME,
                   COLLATION_NAME,COLUMN_KEY,EXTRA,COLUMN_COMMENT,GENERATION_EXPRESSION,
                   CHARACTER_MAXIMUM_LENGTH,CHARACTER_OCTET_LENGTH,NUMERIC_PRECISION
              FROM information_schema.columns
             WHERE table_schema IN ('mysql','sys')
             ORDER BY BINARY TABLE_SCHEMA,BINARY TABLE_NAME,ORDINAL_POSITION
        """)
        rows = cur.fetchall()
        wire_shapes(cur, rows)
    if len(rows) != 1323:
        raise ValueError("Unexpected system column count")
    output = []
    for row in rows:
        fields = [str(x) if x is not None else r"\N" for x in row]
        if any(set(x) & set("\t\r\n") for x in fields):
            raise ValueError(f"Non-TSV column {row[:3]}")
        output.append("\t".join(fields))
    path = Path(__file__).resolve().parents[1] / "src/engine/mysql80_system_columns.tsv"
    data = ("\n".join(output) + "\n").encode("utf-8")
    if not path.exists() or path.read_bytes() != data:
        path.write_bytes(data)


if __name__ == "__main__":
    main()
