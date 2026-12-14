#!/usr/bin/env python3
"""Export or restore one logical property graph on a local MySQL connection."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import tempfile

FORMAT = "wodenbase.property-graph"
VERSION = 2
COLLECTIONS = ("nodes", "edges", "indexes", "edge_indexes", "projections", "ranges")


def encoded(obj):
    return json.dumps(obj, ensure_ascii=False, allow_nan=False, sort_keys=True,
                      separators=(",", ":")).encode("utf-8")


def require(test, message):
    if not test:
        raise ValueError(message)


def identifier(name):
    require(isinstance(name, str) and name and "\0" not in name, "invalid identifier")
    return "`" + name.replace("`", "``") + "`"


def graph_name(name):
    require(isinstance(name, str) and re.fullmatch("[a-zA-Z0-9_]{1,51}", name), "invalid graph name")
    return identifier(name)


def no_duplicates(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON field")
    return obj


def index_columns(prop, kind):
    if kind in ("INT64", "STRING"):
        return identifier(prop) + " " + kind
    require(isinstance(prop, str) and isinstance(kind, str), "invalid graph index columns")
    names, types = json.loads(prop), json.loads(kind)
    require(isinstance(names, list) and isinstance(types, list)
            and 2 <= len(names) == len(types) <= 8
            and all(t in ("INT64", "STRING") for t in types), "invalid graph index columns")
    parts = [identifier(n) + " " + t for n, t in zip(names, types)]
    require(len(set(names)) == len(parts), "duplicate graph index columns")
    return ", ".join(parts)


def validate(data):
    require(isinstance(data, dict) and data.get("format") == FORMAT
            and type(data.get("version")) is int and data["version"] == VERSION,
            "unsupported graph archive format or version")
    require(set(data) == {"format", "version", "graph", *COLLECTIONS},
            "invalid graph archive fields")
    graph_name(data["graph"])
    for key in COLLECTIONS:
        require(isinstance(data[key], list), "invalid " + key)
    nodes, seen = set(), set()
    for kind in ("nodes", "edges"):
        keys = {"id", "properties", "labels"}
        if kind == "edges":
            keys.update(("source", "destination", "directed"))
        for item in data[kind]:
            require(isinstance(item, dict) and set(item) == keys, "invalid element fields")
            eid = item["id"]
            require(isinstance(eid, str) and eid and eid not in seen, "invalid or duplicate element ID")
            seen.add(eid)
            if kind == "nodes":
                nodes.add(eid)
            else:
                require(type(item["directed"]) is bool and item["source"] in nodes and
                        item["destination"] in nodes, "invalid edge or missing endpoint")
            labels = item["labels"]
            require(isinstance(labels, list) and len(labels) == len(set(labels)), "invalid labels")
            for label in labels:
                identifier(label)
            require(isinstance(item["properties"], dict), "invalid properties")
            for field, value in item["properties"].items():
                identifier(field)
                require(value is None or isinstance(value, (bool, str)) or
                        type(value) is int and -(2**63) <= value < 2**64 or
                        type(value) is float and math.isfinite(value), "invalid graph scalar")
    indexes = set()
    for collection in ("indexes", "edge_indexes"):
        for obj in data[collection]:
            require(isinstance(obj, list) and len(obj) == 5
                    and type(obj[4]) is int and obj[4] in (0, 1), "invalid property index")
            require(collection == "indexes" or obj[4] == 1, "edge index must be unique")
            index_columns(obj[2], obj[3])
            for name in obj[:2]:
                identifier(name)
            require(obj[0] not in indexes, "duplicate property index")
            indexes.add(obj[0])
    seen_ranges = set()
    for obj in data["ranges"]:
        require(isinstance(obj, list) and len(obj) == 2 and obj[0] in ("IN", "OUT"),
                "invalid edge range")
        identifier(obj[1])
        require(tuple(obj) not in seen_ranges, "duplicate edge range")
        seen_ranges.add(tuple(obj))
    for obj in data["projections"]:
        require(isinstance(obj, list) and len(obj) == 4 and obj[1] in ("NODE", "EDGE")
                and isinstance(obj[3], list) and obj[3], "invalid property projection")
        for name in [obj[0], obj[2], *obj[3]]:
            identifier(name)


def pack(data):
    validate(data)
    counts = {k: len(data[k]) for k in COLLECTIONS}
    return {"sha256": hashlib.sha256(encoded(data)).hexdigest(), "counts": counts, "data": data}


def load(path, limit):
    with path.open("rb") as source:
        raw = source.read(limit + 1)
    require(len(raw) <= limit, "archive exceeds --max-mib")
    archive = json.loads(raw, object_pairs_hook=no_duplicates)
    require(isinstance(archive, dict) and set(archive) == {"sha256", "data", "counts"}, "invalid archive")
    require(isinstance(archive["counts"], dict) and
            all(type(v) is int for v in archive["counts"].values()), "invalid archive counts")
    require(pack(archive["data"]) == archive, "graph archive checksum mismatch")
    return archive


def publish(path, archive, limit):
    raw = encoded(archive) + b"\n"
    require(len(raw) <= limit, "archive exceeds --max-mib")
    # Link only a complete, private file. An existing path is never replaced.
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".graph-") as f:
        f.write(raw)
        f.flush()
        os.fsync(f.fileno())
        os.link(f.name, path)


def snapshot(db, name, limit):
    graph = graph_name(name)
    data = dict(format=FORMAT, version=VERSION, graph=name, nodes=[], edges=[])
    with db.cursor() as cur:
        cur.execute("SESSION SET GRAPH " + graph)
        cur.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        cur.execute("START TRANSACTION READ ONLY")
        try:
            cur.execute("SHOW GRAPH INDEXES ON " + graph)
            data["indexes"] = [list(row) for row in cur.fetchall()]
            cur.execute("SHOW GRAPH EDGE INDEXES ON " + graph)
            data["edge_indexes"] = [list(row) for row in cur.fetchall()]
            cur.execute("SHOW GRAPH RANGE INDEXES ON " + graph)
            data["ranges"] = [list(row) for row in cur.fetchall()]
            cur.execute("SHOW GRAPH PROJECTIONS ON " + graph)
            data["projections"] = [[n, kind, label, json.loads(fields)]
                                   for n, kind, label, fields in cur.fetchall()]
            size = len(encoded(data))
            undirected = {}
            for key, sql in (("nodes", "MATCH (n) RETURN n"),
                             ("edges", "MATCH ()-[e]->() RETURN e"),
                             ("edges", "MATCH ()~[e]~() RETURN e")):
                cur.execute(sql)
                for (raw,) in cur:
                    item = json.loads(raw, object_pairs_hook=no_duplicates)
                    if item.get("directed") is False:
                        old = undirected.setdefault(item["id"], item)
                        if old is not item:
                            require(old == item, "inconsistent undirected edge")
                            continue
                    size += len(encoded(item)) + 1
                    require(size <= limit, "archive exceeds --max-mib")
                    data[key].append(item)
            db.commit()
        except Exception:
            if db.unread_result:
                db.consume_results()
            db.rollback()
            raise
    for kind in ("nodes", "edges"):
        data[kind].sort(key=lambda x: x["id"])
    return pack(data)


def pattern(item, args):
    labels = " & ".join(map(identifier, item["labels"]))
    props = []
    for index, (key, value) in enumerate(item["properties"].items()):
        field = "p" + str(index)
        args[field] = value
        props.append(identifier(key) + ":input." + field)
    return (":" + labels if labels else "") + (" {" + ",".join(props) + "}" if props else "")


def restore(db, name, data):
    graph = graph_name(name)
    validate(data)
    with db.cursor() as cur:
        cur.execute("CREATE GRAPH " + graph + " ANY PROPERTY GRAPH")
        cur.execute("SESSION SET GRAPH " + graph)
        # DDL requires autocommit. Define constraints on the new empty graph
        # before starting the single data transaction.
        for collection, element in (("indexes", "NODE"), ("edge_indexes", "EDGE")):
            for key, label, prop, kind, unique in data[collection]:
                cur.execute("CREATE " + ("UNIQUE " if unique else "") + "GRAPH INDEX " +
                            identifier(key) + " ON " + graph + " " + element + " LABEL " +
                            identifier(label) + " (" + index_columns(prop, kind) + ")")
        for direction, prop in data["ranges"]:
            cur.execute("CREATE GRAPH RANGE INDEX ON " + graph + " EDGE " + direction +
                        " (" + identifier(prop) + ")")
        for key, kind, label, fields in data["projections"]:
            cur.execute("CREATE GRAPH PROJECTION " + identifier(key) + " ON " + graph + " " +
                        kind + " LABEL " + identifier(label) + " (" +
                        ",".join(map(identifier, fields)) + ")")
        cur.execute("START TRANSACTION")
    mapping = {}
    try:
        with db.cursor(prepared=True) as stmt:
            for node in data["nodes"]:
                args = {}
                sql = ("FOR input IN JSON(%s) INSERT (n" + pattern(node, args) +
                       ") RETURN ELEMENT_ID(n)")
                stmt.execute(sql, (encoded([args]).decode(),))
                rows = stmt.fetchall()
                require(len(rows) == 1, "node insert did not return one ID")
                mapping[node["id"]] = rows[0][0]
            for edge in data["edges"]:
                args = {"a": mapping[edge["source"]], "b": mapping[edge["destination"]]}
                part = "[e" + pattern(edge, args) + "]"
                link = "-" + part + "->" if edge["directed"] else "~" + part + "~"
                sql = ("FOR input IN JSON(%s) MATCH (a) WHERE ELEMENT_ID(a)=input.a "
                       "MATCH (b) WHERE ELEMENT_ID(b)=input.b INSERT (a)" + link +
                       "(b) RETURN ELEMENT_ID(e)")
                stmt.execute(sql, (encoded([args]).decode(),))
                require(len(stmt.fetchall()) == 1, "edge did not resolve to one endpoint pair")
        db.commit()
    except Exception:
        db.rollback()
        raise


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("operation", choices=["export", "verify", "restore"])
    p.add_argument("archive", type=Path)
    p.add_argument("--graph", help="source graph for export, new graph for restore")
    p.add_argument("--database", default="test")
    p.add_argument("--port", type=int, default=4837)
    p.add_argument("--max-mib", type=int, default=64)
    args = p.parse_args()
    if args.max_mib <= 0 or (args.operation != "verify" and not args.graph):
        p.error("use a positive --max-mib and specify --graph for export or restore")
    limit = args.max_mib * 1024 * 1024
    archive = None
    if args.operation != "export":
        archive = load(args.archive, limit)
    if args.operation != "verify":
        import mysql.connector
        try:
            run_connected(mysql.connector, args, limit, archive)
        except mysql.connector.Error as exc:
            raise SystemExit(f"graph snapshot failed: {exc}") from exc
        return
    report(args, archive)


def run_connected(connector, args, limit, archive):
    with connector.connect(host="127.0.0.1", port=args.port, database=args.database,
                           user=os.environ.get("MYSQL_USER", "root"),
                           password=os.environ.get("MYSQL_PASSWORD", "root"),
                           use_pure=True, autocommit=True) as db:
        if args.operation == "export":
            archive = snapshot(db, args.graph, limit)
            publish(args.archive, archive, limit)
        else:
            restore(db, args.graph, archive["data"])
    report(args, archive)


def report(args, archive):
    print(json.dumps({"sha256": archive["sha256"], "nodes": len(archive["data"]["nodes"]),
                      "edges": len(archive["data"]["edges"]), "operation": args.operation}))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError) as exc:
        raise SystemExit(f"graph snapshot failed: {exc}") from exc
