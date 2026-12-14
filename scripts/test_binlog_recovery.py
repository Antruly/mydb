#!/usr/bin/env python3
"""Local end-to-end tests for physical GTID bootstrap, relay and compression."""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import random
import subprocess
import tempfile
import time

from test_release_wal_audit_20261207 import Cluster


@contextmanager
def isolated(binary):
    directory = Path("/tmp/mydb/binlog-recovery")
    directory.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=directory) as root:
        cluster = Cluster(binary, Path(root))
        try:
            yield cluster
        except Exception:
            for log in Path(root).glob("node-*.log"):
                print(log.name, log.read_text(errors="replace")[-1400:])
            raise
        finally:
            cluster.close()


def launch(c, n, workers=1, **extra):
    c.launch(n, WB_SERVER_ID=9700 + n, WB_LOG_BIN=extra.pop("WB_LOG_BIN", int(n == 1)), WB_SYNC_BINLOG=1,
             WB_REPL_APPLY_WORKERS=workers, WB_REPL_RELAY_SEGMENT_BYTES=16384,
             WB_MEMORY_TARGET="768M", WB_DISK_RECOVERY_RESERVE_BYTES=2097152,
             WB_STARTUP_LOG_DETAIL="debug", **extra)


def follow(c, source=1, compression="uncompressed", tls=True, io=False):
    c.query(2, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
            f"SOURCE_PORT={c.ports[source][0]}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
            f"SOURCE_AUTO_POSITION=1, SOURCE_SSL={int(tls)}, SOURCE_HEARTBEAT_PERIOD=0.1, "
            f"SOURCE_COMPRESSION_ALGORITHMS='{compression}', SOURCE_ZSTD_COMPRESSION_LEVEL=4, "
            "SOURCE_RETRY_COUNT=2, SOURCE_CONNECT_RETRY_MS=100")
    c.query(2, "START REPLICA" + (" IO_THREAD" if io else ""))


def wait_position(c, io=False):
    tail = c.query(1, "SHOW BINARY LOG STATUS")[0]

    def caught_up():
        s = c.query(2, "SHOW REPLICA STATUS")[0]
        assert not s["Last_IO_Error"], s["Last_IO_Error"]
        assert not s["Last_SQL_Error"], s["Last_SQL_Error"]
        file, pos = (("Source_Log_File", "Read_Source_Log_Pos") if io else
                     ("Relay_Source_Log_File", "Exec_Source_Log_Pos"))
        return s[file] == tail["File"] and int(s[pos]) >= tail["Position"]

    c.until(caught_up)


def diag(c):
    return c.query(2, "SHOW RELAYLOG STATUS")[0]


def check_compression(c):
    launch(c, 1)
    launch(c, 2)
    c.query(1, "CREATE TABLE b(id INT PRIMARY KEY, v LONGBLOB)")
    data = random.Random(11).randbytes(1048613)
    with c.connect(1) as conn, conn.cursor() as cur:
        cur.execute("INSERT INTO b VALUES (1,REPEAT('a',1048576)),(2,UNHEX(%s))", (data.hex(),))
    for i, (requested, actual) in enumerate([("zstd", "zstd"), ("zlib", "zlib"),
                                            ("zstd,zlib", "zlib"), ("uncompressed", "uncompressed")]):
        if i:
            c.query(2, "STOP REPLICA")
            c.query(1, f"INSERT INTO b VALUES({i + 2},REPEAT('b',524288))")
        follow(c, compression=requested, tls=i % 2 == 0)
        wait_position(c)
        assert diag(c)["Connection_compression"] == actual, diag(c)
        assert c.query(2, "SELECT v FROM b WHERE id=2")[0]["v"] == data
        assert c.query(2, "SELECT count(*) AS n FROM b")[0]["n"] == i + 2
    c.query(2, "STOP REPLICA")
    c.stop(1)
    launch(c, 1, WB_COMPRESS_PROTOCOL="off")
    follow(c, compression="zstd")
    error = c.until(lambda: c.query(2, "SHOW REPLICA STATUS")[0]["Last_IO_Error"])
    assert "compress" in error.lower(), error
    c.query(2, "STOP REPLICA")
    follow(c, compression="zstd,uncompressed")
    c.query(1, "INSERT INTO b VALUES(6,NULL)")
    wait_position(c)
    assert diag(c)["Connection_compression"] == "uncompressed"
    print("PASS zlib, zstd, TLS, raw fallback, strict rejection and byte equality")


def check_segments(c, workers, rounds, forward):
    launch(c, 1)
    launch(c, 2, workers, WB_LOG_BIN=int(forward))
    c.query(1, "CREATE TABLE r(id INT PRIMARY KEY, u INT UNIQUE, b VARBINARY(8192))")
    follow(c, compression="zstd", io=True)
    for cycle in range(rounds):
        with c.connect(1) as conn, conn.cursor() as cur:
            for i in range(cycle * 48, (cycle + 1) * 48):
                cur.execute("INSERT INTO r VALUES(%s,%s,REPEAT(UNHEX('00ff'),2048))", (i, i + 1))
        wait_position(c, io=True)
        c.query(2, "STOP REPLICA IO_THREAD")
        window = diag(c)
        assert window["Pending_transactions"] >= 48 and window["Relay_segments"] >= 8, window
        assert c.query(2, "SHOW RELAYLOG EVENTS LIMIT 120")
        c.stop(2, crash=True)
        launch(c, 2, workers, WB_LOG_BIN=int(forward))
        c.query(2, "START REPLICA SQL_THREAD")
        wait_position(c)
        c.until(lambda: diag(c)["Relay_segments"] <= 2)
        after = diag(c)
        assert after["Reclaimed_bytes"] > window["Reclaimed_bytes"], after
        assert after["Pending_bytes"] == 0 and after["Pending_transactions"] == 0, after
        if workers > 1:
            assert 2 <= after["Max_parallel_width"] <= workers, after
            assert after["Parallel_transactions"] >= 2, after
        sql = "SELECT id,u,b FROM r ORDER BY id"
        assert c.query(1, sql) == c.query(2, sql)
        if forward:
            gtids = [c.query(node, "SHOW BINARY LOG STATUS")[0]["Executed_Gtid_Set"] for node in (1, 2)]
            assert gtids[0] == gtids[1], gtids
        print("PASS relay cycle", cycle, window["Relay_segments"], after)
        c.query(2, "STOP REPLICA")
        if cycle + 1 < rounds:
            c.query(2, "START REPLICA IO_THREAD")
    c.query(2, "RESET REPLICA ALL")
    assert not list((c.root / "2/system/replication").glob("default.relay.seg-*"))


def check_order(c):
    launch(c, 1)
    launch(c, 2, 4)
    c.query(1, "CREATE TABLE conflicts(id INT PRIMARY KEY, u INT UNIQUE)")
    follow(c)
    wait_position(c)
    c.query(2, "STOP REPLICA")
    # Inject a local duplicate on this disposable, stopped node only.
    c.query(2, "SET GLOBAL wb_replica_read_only=OFF")
    c.query(2, "INSERT INTO conflicts VALUES(99,2)")
    c.query(2, "SET GLOBAL wb_replica_read_only=ON")
    c.query(2, "START REPLICA IO_THREAD")
    for i in (1, 2, 3, 4):
        c.query(1, f"INSERT INTO conflicts VALUES({i},{i})")
    wait_position(c, True)
    c.query(2, "STOP REPLICA IO_THREAD")
    c.query(2, "START REPLICA SQL_THREAD")
    error = c.until(lambda: int(c.query(2, "SHOW REPLICA STATUS")[0]["Last_SQL_Errno"]))
    assert int(error) == 1062, error
    ids = [r["id"] for r in c.query(2, "SELECT id FROM conflicts ORDER BY id")]
    assert ids == [1, 99], ids
    assert diag(c)["Pending_transactions"] == 3, diag(c)
    c.query(2, "STOP REPLICA")
    c.stop(2, crash=True)
    launch(c, 2, 4)
    c.query(2, "STOP REPLICA")
    c.query(2, "SET GLOBAL wb_replica_read_only=OFF")
    c.query(2, "DELETE FROM conflicts WHERE id=99")
    c.query(2, "SET GLOBAL wb_replica_read_only=ON")
    c.query(2, "START REPLICA")
    wait_position(c)
    c.query(2, "STOP REPLICA SQL_THREAD")
    c.query(1, "UPDATE conflicts SET u=7 WHERE id=1")
    c.query(1, "UPDATE conflicts SET u=1 WHERE id=2")
    c.query(1, "DELETE FROM conflicts WHERE id=2")
    c.query(1, "INSERT INTO conflicts VALUES(5,1)")
    wait_position(c, True)
    previous = diag(c)["Parallel_transactions"]
    c.query(2, "START REPLICA SQL_THREAD")
    wait_position(c)
    assert diag(c)["Parallel_transactions"] == previous
    sql = "SELECT * FROM conflicts ORDER BY id"
    assert c.query(1, sql) == c.query(2, sql)
    print("PASS ordered prefix, speculative rollback, crash resume and unique-key reuse")


def check_snapshot(c):
    launch(c, 1)
    c.query(1, "CREATE TABLE seed(id INT PRIMARY KEY,v VARCHAR(20))")
    c.query(1, "INSERT INTO seed VALUES (1,'before'),(2,NULL)")
    start = c.query(1, "SHOW BINARY LOG STATUS")[0]
    repo = c.root / "backups"
    job = next(iter(c.query(1, f"BACKUP DATABASE TO '{repo.as_uri()}'")[0].values()))

    def finished():
        row = next(list(r.values()) for r in c.query(1, "SHOW WB BACKUP JOBS")
                   if next(iter(r.values())) == job)
        assert row[2] in ("RUNNING", "COMPLETED"), row
        return row[4] if row[2] == "COMPLETED" else None

    base = c.until(finished, timeout=90)
    c.query(1, "FLUSH BINARY LOGS")
    c.query(1, "INSERT INTO seed VALUES (3,'after')")
    c.query(1, "UPDATE seed SET v='changed' WHERE id=1")
    restore = [c.binary, "backup", "restore", "--repository", str(repo),
               "--base", str(base), "--data-dir", str(c.root / "2")]
    result = subprocess.run([*restore, "--writable"], capture_output=True, text=True, timeout=90)
    assert result.returncode == 0, result.stdout + result.stderr
    manifest = json.loads((c.root / "2/wodenbase-snapshot.json").read_bytes())["manifest"]
    b = manifest["binlog_baseline"]
    assert b["backup_id"] == base and b["source_lsn"] == manifest["end_lsn"], b
    assert b["file"] == start["File"] and b["position"] == start["Position"], b
    assert b["executed"] == start["Executed_Gtid_Set"], (start, b)
    launch(c, 2)
    installed = c.query(2, "SELECT @@global.gtid_executed AS g")[0]["g"]
    assert installed == b["executed"], (installed, b)
    assert c.query(2, "SELECT count(*) AS n FROM seed")[0]["n"] == 2
    launch(c, 3)
    follow(c, source=3)
    err = c.until(lambda: c.query(2, "SHOW REPLICA STATUS")[0]["Last_IO_Error"])
    assert "snapshot" in err.lower(), err
    c.query(2, "STOP REPLICA")
    follow(c)
    wait_position(c)
    c.stop(2, crash=True)
    launch(c, 2)
    c.query(1, "INSERT INTO seed VALUES (4,'restart')")
    c.query(2, "START REPLICA")
    wait_position(c)
    assert c.query(1, "SELECT * FROM seed ORDER BY id") == c.query(2, "SELECT * FROM seed ORDER BY id")
    print("PASS snapshot identity, GTID handoff, restart, no duplicate or missing rows")
    # Reinstall the same base into a different empty directory after the
    # source has removed the increment. A snapshot cannot cover later GTIDs.
    c.stop(2)
    (c.root / "2").rename(c.root / "caught-up")
    c.query(1, "FLUSH BINARY LOGS")
    current = c.query(1, "SHOW BINARY LOG STATUS")[0]["File"]
    c.query(1, f"PURGE BINARY LOGS TO '{current}'")
    expired = subprocess.run(restore, capture_output=True, text=True, timeout=90)
    assert expired.returncode == 0, expired.stdout + expired.stderr
    launch(c, 2)
    assert c.query(2, "SELECT COUNT(*) AS n FROM seed")[0]["n"] == 2
    assert c.query(2, "SELECT @@global.gtid_executed AS g")[0]["g"] == ""
    c.stop(2)
    promoted = subprocess.run([c.binary, "backup", "promote", "--data-dir", str(c.root / "2")],
                              capture_output=True, text=True, timeout=90)
    assert promoted.returncode == 0, promoted.stdout + promoted.stderr
    launch(c, 2, WB_LOG_BIN=1)
    assert c.query(2, "SELECT @@global.gtid_executed AS g")[0]["g"] == installed
    print("PASS read-only inspection installs no baseline until writable promotion")
    follow(c)
    missing = c.until(lambda: c.query(2, "SHOW REPLICA STATUS")[0]["Last_IO_Error"])
    row = c.query(2, "SHOW REPLICA STATUS")[0]
    assert int(row["Last_IO_Errno"]) == 1236 and "gtid" in missing.lower(), row
    assert c.query(2, "SELECT COUNT(*) AS n FROM seed")[0]["n"] == 2
    c.query(2, "STOP REPLICA")
    c.query(2, "RESET REPLICA ALL")
    assert c.query(2, "SELECT @@global.gtid_executed AS g")[0]["g"] == installed
    print("PASS expired snapshot refuses missing history and detach preserves imported GTIDs")
    c.query(2, "SET GLOBAL wb_replica_read_only=OFF")
    c.query(2, "RESET BINARY LOGS AND GTIDS")
    c.stop(2, crash=True)
    launch(c, 2, WB_LOG_BIN=1)
    assert c.query(2, "SELECT @@global.gtid_executed AS g")[0]["g"] == ""
    print("PASS explicit GTID reset survives restart without a second import")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--case", choices=["compression", "segments", "snapshot", "order", "all"], default="all")
    parser.add_argument("--forward", action="store_true", help="Check local binlog publication during segment replay")
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--rounds", type=int, default=2)
    args = parser.parse_args()
    for name, test in [("compression", check_compression),
                       ("segments", lambda c: check_segments(c, args.workers, args.rounds, args.forward)),
                       ("order", check_order), ("snapshot", check_snapshot)]:
        if args.case in ("all", name):
            with isolated(args.binary) as cluster:
                test(cluster)


if __name__ == "__main__":
    main()
