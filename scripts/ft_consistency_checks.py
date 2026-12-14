#!/usr/bin/env python3
"""Compare FULLTEXT result paths on a dedicated local wodenbase instance.

Requires PyMySQL and MYSQL_PWD. Use --port to specify the loopback listener.
The baseline projects every score before filtering in Python. The other
queries exercise WHERE, ranking, partial predicates and unordered LIMIT.
Use ft_transaction_checks.py for independent score and concurrency oracles.
"""

import argparse
import math
import os
import random
import uuid

import pymysql


VOCABULARY = (
    "alpha", "alpine", "beta", "gamma", "delta", "the", "ok", "écho",
    "Echo", "热词汇", "alpha", "Bravo", "algae",
)
TERMS = (
    "alpha", "alpha beta", "alpha alpha", "热词汇", "écho", "the",
    "+alpha +beta", "+beta alpha", "+al* -beta", "al*", '"alpha the"',
    '"alpha ok"', '"alpha beta"', '+"alpha beta" -gamma', "alpha ~alpha",
    "~gamma", ">alpha <gamma", "+(alpha beta) -gamma", "+alpha +(gamma beta) -delta",
    '"alpha alpha"@5', '"beta alpha"@3', '"beta the"@2', 'alpha -"beta gamma"@6',
    "(+alpha +beta) (>gamma <delta)", "-alpha -beta", "alpha ~gamma",
    '"écho alpha"@3', "alpha.beta", "alpha beta gamma", "br* del*",
)
TABLES = (
    ("fullidx", "", 0),
    ("part4", "", 4),
    ("part32", "", 32),
    ("filtered", " WHERE v=1", 0),
    ("nopos", " WITH (positions=0)", 0),
    ("partial4", " WHERE v=2", 4),
)


def verify(connection):
    rng = random.Random(20261212)

    def words():
        if rng.randrange(13) == 0:
            return None
        return " ".join(rng.choices(VOCABULARY, k=rng.randrange(9)))

    def query(sql):
        with connection.cursor() as cursor:
            cursor.execute(sql)
            return cursor.fetchall() if cursor.description else cursor.rowcount

    def compare(actual, expected, sql):
        if len(actual) != len(expected):
            raise AssertionError((sql, len(actual), len(expected)))
        for (key, score), (wanted_key, wanted_score) in zip(actual, expected):
            if key != wanted_key or not math.isclose(
                score, wanted_score, abs_tol=1e-12, rel_tol=1e-11
            ):
                raise AssertionError((sql, key, score, wanted_key, wanted_score))

    values = ",".join(
        f"({i},{connection.escape(words())},{connection.escape(words())},{i % 3})"
        for i in range(1, 308)
    )
    expressions = [(term, " IN BOOLEAN MODE") for term in TERMS]
    expressions.extend((term, "") for term in TERMS[:6])
    expressions.extend(
        (term, " WITH QUERY EXPANSION")
        for term in ("alpine", "neverfound", "alpha", "热词汇")
    )
    for table, options, partitions in TABLES:
        part = f" PARTITION BY HASH(id) PARTITIONS {partitions}" if partitions else ""
        query(
            f"CREATE TABLE {table}(id INT PRIMARY KEY,a TEXT,b TEXT,v INT,"
            f"FULLTEXT ft(a,b){options}){part}"
        )
        query(f"INSERT INTO {table} VALUES {values}")
        query(f"ANALYZE TABLE {table}")

    checks = 0
    for changed in (False, True):
        for table, _, _ in TABLES:
            if changed:
                query(
                    f"UPDATE {table} SET a='bravo alpha the',b='beta gamma',v=1 "
                    "WHERE id BETWEEN 75 AND 105"
                )
                query(f"DELETE FROM {table} WHERE id BETWEEN 251 AND 273")
                query(f"UPDATE {table} SET id=id+1001 WHERE id<12")
            result = query(f"CHECK TABLE {table} EXTENDED")
            if not result or any(row[2:] != ("status", "OK") for row in result):
                raise AssertionError((table, result))
            checks += 1
        allowed = {row[0] for row in query("SELECT id FROM fullidx WHERE v=1")}
        for term, mode in expressions:
            expr = f"MATCH(a,b) AGAINST({connection.escape(term)}{mode})"
            base = query(f"SELECT id,{expr} FROM fullidx ORDER BY id")
            expected = [(key, score) for key, score in base if score != 0]
            ids = {key for key, _ in expected}
            for table, _, _ in TABLES:
                sql = f"SELECT id,{expr} FROM {table} WHERE {expr}"
                compare(query(sql + " ORDER BY id"), expected, sql)
                limited = query(f"SELECT id FROM {table} WHERE {expr} LIMIT 7 OFFSET 2")
                if not (
                    len(limited) == len(set(limited)) == len(expected[2:9])
                    and all(row[0] in ids for row in limited)
                ):
                    raise AssertionError((sql, limited, len(expected)))
                sql += " AND v=1 ORDER BY id"
                compare(query(sql), [row for row in expected if row[0] in allowed], sql)
                checks += 3
    print(f"Passed {checks} FULLTEXT comparisons")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--user", default="root")
    args = parser.parse_args()
    name = "ft_cross_" + uuid.uuid4().hex
    with pymysql.connect(
        host="127.0.0.1", port=args.port, user=args.user,
        password=os.environ["MYSQL_PWD"], charset="utf8mb4", autocommit=True,
    ) as connection:
        with connection.cursor() as cursor:
            cursor.execute("SELECT VERSION()")
            if "wodenbase" not in cursor.fetchone()[0].lower():
                raise RuntimeError("Expected a dedicated local wodenbase instance")
            cursor.execute(f"CREATE DATABASE {name}")
            try:
                cursor.execute(f"USE {name}")
                verify(connection)
            finally:
                cursor.execute(f"DROP DATABASE {name}")


if __name__ == "__main__":
    main()
