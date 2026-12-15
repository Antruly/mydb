"""Verify FULLTEXT MVCC, current reads and BM25 on a dedicated local instance.

Install PyMySQL and set MYSQL_PWD before running with --port. The test
owns one random schema. It uses three independent connections to observe
lock waits and drops only its own schema on completion.
"""

import argparse
import json
import math
import os
import time
import uuid
from concurrent.futures import ThreadPoolExecutor

import pymysql

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--port", required=True, type=int)
parser.add_argument("--user", default="root")
options = parser.parse_args()
schema = "ft_check_" + uuid.uuid4().hex
failures = []
total = 0


def connect():
    return pymysql.connect(
        host="127.0.0.1",
        port=options.port,
        user=options.user,
        password=os.environ["MYSQL_PWD"],
        charset="utf8mb4",
        autocommit=True,
        read_timeout=15,
        write_timeout=15,
    )


def sql(c, stmt):
    with c.cursor() as cur:
        count = cur.execute(stmt)
        return cur.fetchall() if cur.description else count


def check(label, got, want):
    global total
    total += 1
    ok = (
        math.isclose(got, want, rel_tol=1e-10, abs_tol=1e-12)
        if isinstance(want, float) and isinstance(got, (float, int))
        else got == want
    )
    print("PASS" if ok else "FAIL", label, "actual", repr(got), "expected", repr(want))
    if not ok:
        failures.append(label)


def run(a, b, monitor):
    def q(stmt):
        return sql(a, stmt)

    def create(t, suffix=""):
        q(
            f"CREATE TABLE {t}(id INT PRIMARY KEY,b VARCHAR(128),v INT DEFAULT 0,"
            f"FULLTEXT ft(b)) {suffix}"
        )

    match = "MATCH(b) AGAINST('alpha')"
    create("mv")
    q("INSERT INTO mv(id,b) VALUES(1,NULL),(2,'other')")
    sql(b, "BEGIN")
    sql(b, "UPDATE mv SET b='alpha beta' WHERE id=1")
    check("RC.heap", q("SELECT b FROM mv WHERE id=1"), ((None,),))
    check("RC.member", q(f"SELECT id,b FROM mv WHERE {match}"), ())
    check(
        "RC.phrase",
        q("""SELECT id,b FROM mv WHERE
          MATCH(b) AGAINST('"alpha beta"' IN BOOLEAN MODE)"""),
        (),
    )
    check(
        "RC.stream",
        q("SELECT id FROM mv WHERE MATCH(b) AGAINST('al*' IN BOOLEAN MODE) LIMIT 5"),
        (),
    )
    check("RC.exact.limit", q(f"SELECT id FROM mv WHERE {match} LIMIT 1"), ())
    for query in ("+alpha", "+alpha +beta", "+al*"):
        predicate = f"MATCH(b) AGAINST('{query}' IN BOOLEAN MODE)"
        check("RC.boolean." + query, q(f"SELECT id FROM mv WHERE {predicate}"), ())
    sql(b, "ROLLBACK")
    check("RC.rollback", q(f"SELECT id FROM mv WHERE {match}"), ())
    q("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
    q("BEGIN")
    q("SELECT * FROM mv")
    sql(b, "UPDATE mv SET b='alpha beta' WHERE id=1")
    check("RR.member", q(f"SELECT id,b FROM mv WHERE {match}"), ())
    check("RR.exact.limit", q(f"SELECT id FROM mv WHERE {match} LIMIT 1"), ())
    check("RR.current", q(f"SELECT id FROM mv WHERE {match} FOR UPDATE"), ((1,),))
    q("COMMIT")
    q("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")

    # Replacing only one prefix expansion can leave the adjacent terms
    # physically unchanged. A retired entry cannot shadow the entire RowId.
    for table, partition in (("keys_flat", ""), ("keys_parts", "PARTITION BY HASH(id) PARTITIONS 2")):
        create(table, partition)
        q(f"INSERT INTO {table}(id,b) VALUES(1,'alpha alpine'),(2,'other'),(3,NULL)")
        prefix = "MATCH(b) AGAINST('al*' IN BOOLEAN MODE)"
        select = f"SELECT id,{prefix} FROM {table} WHERE {prefix} ORDER BY id"
        before = q(select)
        check(table + ".before.ids", tuple(row[0] for row in before), (1,))
        check(table + ".before.score", before[0][1], 2 * math.log(8 / 3) * 2.2 / (2.2 + 0.9))
        sql(b, "BEGIN")
        sql(b, f"UPDATE {table} SET b='alpha river' WHERE id=1")
        sql(b, f"UPDATE {table} SET b='alpine' WHERE id=3")
        check(table + ".inflight", q(select), before)
        check(table + ".inflight.limit", q(f"SELECT id FROM {table} WHERE {prefix} LIMIT 1"), ((1,),))
        sql(b, "ROLLBACK")
        check(table + ".rollback", q(select), before)
        q("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        q("BEGIN")
        check(table + ".pinned", q(select), before)
        sql(b, f"UPDATE {table} SET b='alpha river' WHERE id=1")
        check(table + ".after_commit", q(select), before)
        q("COMMIT")
        q("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        check(table + ".new_score", q(select)[0][1], before[0][1] / 2)

    create("stats")
    create("empty_view")
    q("INSERT INTO stats(id,b) VALUES(1,'alpha'),(2,'bravo')")
    score = f"SELECT {match} FROM stats WHERE id=1"
    check("RC.before", q(score)[0][0], math.log(2))
    sql(b, "BEGIN")
    sql(b, "INSERT INTO stats(id,b) VALUES(3,'alpha'),(4,'alpha'),(5,'alpha'),(6,'alpha')")
    sql(b, "INSERT INTO empty_view(id,b) VALUES(1,'alpha')")
    check("RC.count", q("SELECT COUNT(*) FROM stats"), ((2,),))
    check("RC.score", q(score)[0][0], math.log(2))
    try:
        empty = q(f"SELECT id,{match} FROM empty_view WHERE {match}")
    except pymysql.MySQLError as exc:
        empty = exc.args
    check("RC.empty", empty, ())
    sql(b, "ROLLBACK")
    check("RC.restored", q(score)[0][0], math.log(2))

    create("ordinary")
    q("INSERT INTO ordinary(id,b) VALUES(1,'alpha beta'),(2,'al'),(3,NULL)")
    q("BEGIN")
    check("scalar.select", q("SELECT id FROM ordinary WHERE b='alpha beta'"), ((1,),))
    check(
        "scalar.lock", q("SELECT id FROM ordinary WHERE b='alpha beta' FOR UPDATE"), ((1,),)
    )
    check("scalar.update", q("UPDATE ordinary SET v=1 WHERE b='alpha beta'"), 1)
    check("scalar.delete", q("DELETE FROM ordinary WHERE b IS NULL"), 1)
    check("scalar.prefix", q("UPDATE ordinary SET v=2 WHERE b LIKE 'al%'"), 2)
    q("ROLLBACK")

    create("wait_row")
    q("INSERT INTO wait_row(id,b) VALUES(1,'alpha')")
    with ThreadPoolExecutor(max_workers=1) as pool:
        for name, verb, tail, finish, expected in (
            ("update", "UPDATE wait_row SET v=1", "", "COMMIT", 0),
            ("delete", "DELETE FROM wait_row", "", "COMMIT", 0),
            ("update.rollback", "UPDATE wait_row SET v=1", "", "ROLLBACK", 1),
            ("delete.rollback", "DELETE FROM wait_row", "", "ROLLBACK", 1),
            ("ordered.update", "UPDATE wait_row SET v=1", f" ORDER BY {match} DESC LIMIT 1", "COMMIT", 1),
            ("ordered.delete", "DELETE FROM wait_row", f" ORDER BY {match} DESC LIMIT 1", "COMMIT", 1),
        ):
            q("UPDATE wait_row SET b='alpha',v=0 WHERE id=1")
            if tail:
                q("INSERT INTO wait_row(id,b) VALUES (2,'alpha beta gamma')")
            q("BEGIN")
            sql(b, "BEGIN")
            sql(b, "UPDATE wait_row SET b='bravo' WHERE id=1")
            future = pool.submit(q, f"{verb} WHERE {match}{tail}")
            deadline = time.monotonic() + 5
            observed = False
            try:
                while not future.done() and time.monotonic() < deadline:
                    if sql(monitor, "SELECT * FROM information_schema.INNODB_LOCK_WAITS"):
                        observed = True
                        break
                    time.sleep(0.01)
            finally:
                sql(b, finish)
            check(name + ".wait_observed", observed, True)
            check(name + ".affected", future.result(), expected)
            if finish == "COMMIT":
                first = (("bravo", 0),)
            else:
                first = () if name.startswith("delete") else (("alpha", 1),)
            check(name + ".current", q("SELECT b,v FROM wait_row WHERE id=1"), first)
            if tail:
                second = () if name.endswith("delete") else ((1,),)
                check(name + ".refill", q("SELECT v FROM wait_row WHERE id=2"), second)
            q("ROLLBACK")
            q("DELETE FROM wait_row WHERE id=2")

    create("join_docs")
    q("INSERT INTO join_docs(id,b) VALUES(1,'alpha'),(2,'alpha extra')")
    join_sql = (
        "SELECT d.id FROM join_docs d JOIN ordinary o ON d.id=o.id "
        "WHERE MATCH(d.b) AGAINST('alpha') "
        "ORDER BY MATCH(d.b) AGAINST('alpha') DESC, d.id LIMIT 1 FOR UPDATE"
    )
    with ThreadPoolExecutor(max_workers=1) as pool:
        for finish, expected in (("ROLLBACK", 1), ("COMMIT", 2)):
            q("BEGIN")
            sql(b, "BEGIN")
            sql(b, "UPDATE join_docs SET b='bravo' WHERE id=1")
            future = pool.submit(q, join_sql)
            deadline = time.monotonic() + 5
            observed = False
            try:
                while not future.done() and time.monotonic() < deadline:
                    if sql(monitor, "SELECT * FROM information_schema.INNODB_LOCK_WAITS"):
                        observed = True
                        break
                    time.sleep(0.01)
            finally:
                sql(b, finish)
            check("join." + finish + ".wait", observed, True)
            check("join." + finish + ".recheck", future.result(), ((expected,),))
            q("ROLLBACK")

    q(
        "CREATE TABLE segmented(id INT PRIMARY KEY,b LONGTEXT,FULLTEXT ft(b)) "
        "PARTITION BY HASH(id) PARTITIONS 2"
    )
    q(
        "INSERT INTO segmented VALUES (1,CONCAT(REPEAT('alpha ',70000),'omega')),"
        "(2,CONCAT(REPEAT('alpha ',17000),'omega'))"
    )
    phrase = """SELECT id FROM segmented
                WHERE MATCH(b) AGAINST('"alpha omega"' IN BOOLEAN MODE) ORDER BY id"""
    check("segments.before", q(phrase), ((1,), (2,)))
    q("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
    q("BEGIN")
    check("segments.pin", q(phrase), ((1,), (2,)))
    for finish in ("ROLLBACK", "COMMIT"):
        sql(b, "BEGIN")
        sql(b, "UPDATE segmented SET b=CONCAT(REPEAT('alpha ',70000),'other omega') WHERE id=1")
        sql(b, "DELETE FROM segmented WHERE id=2")
        check("segments.own", sql(b, phrase), ())
        check("segments.inflight", q(phrase), ((1,), (2,)))
        sql(b, finish)
        check("segments." + finish, q(phrase), ((1,), (2,)))
    q("COMMIT")
    q("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    check("segments.fresh", q(phrase), ())
    check("segments.extended", q("CHECK TABLE segmented EXTENDED")[0][3], "OK")
    check("segments.repair", q("REPAIR TABLE segmented")[0][3], "OK")
    check("segments.after_repair", q(phrase), ())

    q(
        "CREATE TABLE mixed_ft(id INT PRIMARY KEY,title TEXT,body TEXT,"
        "FULLTEXT ft(title,body) WITH PARSER mixed WITH (ngram_size=2, min_token_size=2))"
    )
    q("INSERT INTO mixed_ft VALUES (1,'Rust','Rust数据库<&>'),(2,'abc','数据库'),(3,NULL,NULL)")
    for row_id, expected in [(1, ["Rust", "数据", "据库"]), (2, ["数据", "据库"]), (1, ["Rust", "数据", "据库"])]:
        # Numeric literals take the text protocol auto-parameterization path.
        preview = q(f"SELECT FT_TOKENS(body) FROM mixed_ft WHERE id={row_id}")[0][0]
        check("fields.point." + str(row_id), [t["text"] for t in json.loads(preview)], expected)
    rank = "SELECT id,BM25F('Rust 数据库',title,2,body,1) AS s FROM mixed_ft ORDER BY s DESC,id"
    before = q(rank)
    check("fields.order", tuple(row[0] for row in before), (1, 2, 3))
    check("fields.null", before[-1][1], 0.0)
    check(
        "highlight.escaped",
        q("SELECT FT_HIGHLIGHT(body,'数据库') FROM mixed_ft WHERE id=1")[0][0],
        "Rust<mark>数据库</mark>&lt;&amp;&gt;",
    )
    q("BEGIN")
    sql(b, "BEGIN")
    sql(b, "UPDATE mixed_ft SET title='Rust' WHERE id=3")
    check("fields.inflight", q(rank), before)
    check("fields.own", sql(b, rank) != before, True)
    sql(b, "ROLLBACK")
    q("ROLLBACK")
    q("PREPARE ft_plan FROM 'SELECT FT_EXPLAIN(title,body,?),MATCH(title,body) AGAINST(?) FROM mixed_ft WHERE id=1'")
    for search in ("Rust", "数据库", "absent"):
        q(f"SET @ft_q='{search}'")
        detail, score = q("EXECUTE ft_plan USING @ft_q,@ft_q")[0]
        check("fields.explain." + search, json.loads(detail)["score"], float(score))
    q("DEALLOCATE PREPARE ft_plan")

    create("short_docs")
    q("INSERT INTO short_docs(id,b) VALUES(1,'alpha'),(2,NULL),(3,''),(4,'the')")
    check(
        "bm25.mean",
        q(f"SELECT {match} FROM short_docs WHERE id=1")[0][0],
        math.log(10 / 3) * 2.2 / (1 + 1.2 * (0.25 + 0.75 * 4)),
    )
    create("pt", "PARTITION BY HASH(id) PARTITIONS 2")
    q("INSERT INTO pt(id,b) VALUES(1,'alpha'),(2,'alpha'),(3,'alpha'),(4,'beta')")
    window = f"SELECT id FROM pt PARTITION(p0) WHERE {match} ORDER BY id"
    check("partition.select", q(window), ((2,),))
    check("partition.lock", q(window + " FOR UPDATE"), ((2,),))

    q(
        "CREATE TABLE long_term(id INT PRIMARY KEY,b TEXT COLLATE utf8mb4_0900_ai_ci,FULLTEXT ft(b))"
    )
    q("SET SESSION sql_mode='STRICT_TRANS_TABLES'")
    try:
        strict = q("INSERT INTO long_term VALUES(1,REPEAT('文',65))")
    except pymysql.MySQLError as exc:
        strict = exc.args
    check("term.strict", strict, 1)
    q(
        "CREATE TABLE pair_df(id INT PRIMARY KEY,b TEXT COLLATE utf8mb4_0900_ai_ci,FULLTEXT ft(b))"
    )
    q("SET SESSION sql_mode=''")
    q("INSERT INTO pair_df VALUES(1,REPEAT('文',65))")
    check("term.warnings", q("SHOW WARNINGS"), ())
    q("INSERT INTO pair_df VALUES(2,REPEAT('文',64))")
    for num in [64, 65]:
        term = "文" * num
        check(
            f"term.df{num}",
            q(
                f"SELECT MATCH(b) AGAINST('{term}') FROM pair_df "
                f"WHERE MATCH(b) AGAINST('{term}')"
            )[0][0],
            math.log(2),
        )


with connect() as client_a, connect() as client_b, connect() as watcher:
    version = sql(client_a, "SELECT VERSION()")[0][0]
    if "wodenbase" not in version.lower():
        raise RuntimeError("Expected a dedicated wodenbase instance")
    print(version, schema)
    sql(client_a, f"CREATE DATABASE {schema}")
    try:
        for client in (client_a, client_b, watcher):
            sql(client, f"USE {schema}")
        run(client_a, client_b, watcher)
    finally:
        for client in (client_a, client_b):
            client.rollback()
        sql(watcher, f"DROP DATABASE {schema}")

print("checks", total, "failed", len(failures))
raise SystemExit(int(bool(failures)))
