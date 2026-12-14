#!/usr/bin/env python3
"""Local logical replication regression. Requires PyMySQL and a built server."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import tempfile
import time

import pymysql

from test_release_wal_audit_20261207 import Cluster, available_port


def start(cluster, node):
    cluster.launch(
        node,
        WB_SERVER_ID=970 + node,
        WB_LOG_BIN=int(node != 3),
        WB_SYNC_BINLOG=1,
        WB_BINLOG_ROTATE_BYTES=4096 if node == 2 else 1048576,
        WB_REPL_APPLY_BATCH_TXNS=16,
        WB_MEMORY_TARGET="768M",
        WB_DISK_RECOVERY_RESERVE_BYTES=2097152,
    )


def execute(connection, sql):
    with connection.cursor() as cursor:
        cursor.execute(sql)
        return cursor.fetchall()


def check(cluster):
    for node in (1, 2, 3):
        start(cluster, node)
    query = cluster.query

    def scalar(node, sql):
        return next(iter(query(node, sql)[0].values()))

    def status(node):
        return query(node, "SHOW REPLICA STATUS")[0]

    def follow(node, source, io_only=False):
        port = cluster.ports[source][0]
        query(node, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
              f"SOURCE_PORT={port}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
              "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1, SOURCE_HEARTBEAT_PERIOD=0.05, "
              "SOURCE_RETRY_COUNT=2, SOURCE_CONNECT_RETRY_MS=100")
        query(node, "START REPLICA" + (" IO_THREAD" if io_only else ""))
        assert int(status(node)["Source_Retry_Count"]) == 2

    def wait(node, source):
        tail = query(source, "SHOW BINARY LOG STATUS")[0]
        f, p = tail["File"], int(tail["Position"])
        assert scalar(node, f"SELECT SOURCE_POS_WAIT('{f}',{p},10)") not in (None, -1), status(node)
        gtids = tail["Executed_Gtid_Set"]
        assert scalar(node, f"SELECT WAIT_FOR_EXECUTED_GTID_SET('{gtids}',2)") == 0, status(node)
        return gtids

    query(1, "CREATE TABLE t(id INT PRIMARY KEY, n INT, b VARBINARY(2048))")
    for i in range(1, 12):
        query(1, f"INSERT INTO t VALUES({i}, {i}, REPEAT('v',1024))")
    query(1, "CREATE TABLE copies AS SELECT id,n FROM t")
    query(1, "CREATE TABLE empty_copies AS SELECT id,n FROM t WHERE 1=0")
    query(1, "CREATE TABLE keyless(v INT)")
    query(1, "INSERT INTO keyless VALUES(41)")
    tail = query(1, "SHOW BINARY LOG STATUS")[0]
    follow(2, 1, io_only=True)
    cluster.until(lambda: int(status(2)["Read_Source_Log_Pos"]) >= int(tail["Position"]))
    # The receiver can reach the source position before the group sync.
    # Check the final transaction count only after its bytes are durable.
    def synced_backlog():
        row = query(2, "SHOW  RELAYLOG STATUS FOR CHANNEL ''")[0]
        if row["Received_bytes"] == row["Durable_bytes"] and row["Received_bytes"] > 0:
            return row
        return None

    backlog = cluster.until(synced_backlog, timeout=10)
    assert backlog["Pending_transactions"] == 16 and backlog["Applied_bytes"] == 0, backlog
    assert backlog["Received_bytes"] >= backlog["Durable_bytes"] == backlog["Pending_bytes"] > 0, backlog
    assert backlog["Oldest_pending_seconds"] is not None
    assert scalar(2, "SELECT WAIT_FOR_EXECUTED_GTID_SET('%s',0.05)" % tail["Executed_Gtid_Set"]) == 1
    assert scalar(2, "SELECT SOURCE_POS_WAIT('wodenbase-bin.000001',4,1)") is None
    query(2, "START REPLICA SQL_THREAD")
    before = wait(2, 1)
    done = query(2, "SHOW RELAYLOG STATUS")[0]
    assert done["Pending_transactions"] == done["Pending_bytes"] == 0, done
    assert done["Applied_bytes"] == done["Durable_bytes"] and done["Oldest_pending_seconds"] is None, done
    assert before == query(2, "SHOW BINARY LOG STATUS")[0]["Executed_Gtid_Set"]
    history = query(2, "SHOW BINLOG HISTORY VERIFY")
    assert len(history) > 1 and all(r["Verification"] == "OK" for r in history), history
    logs = query(2, "SHOW BINARY LOGS")
    preview = query(2, f"SHOW BINLOG HISTORY TO '{logs[-1]['Log_name']}'")
    assert preview[0]["Purge_action"] == "PURGE" and preview[-1]["Purge_action"] == "ACTIVE"
    assert query(2, "SHOW BINARY LOGS") == logs
    events = []
    for log in logs:
        rows = query(2, "SHOW   BINLOG EVENTS IN '%s'" % log["Log_name"])
        assert {r["Log_name"] for r in rows} == {log["Log_name"]}
        events.extend(rows)
    assert sum(r["Event_type"] == "Gtid" for r in events) == 16
    follow(3, 2)
    wait(3, 2)
    assert scalar(3, "SELECT COUNT(*) FROM copies") == 11
    assert scalar(3, "SELECT COUNT(*) FROM empty_copies") == 0
    print("PASS grouped apply, rotation, waits, history, atomic CTAS and empty CTAS")

    # Force a duplicate delivery via a second channel and file position.
    # A GTID-only reconnect might suppress duplicates at the sender instead.
    port = cluster.ports[1][0]
    query(3, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
          f"SOURCE_PORT={port}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
          "SOURCE_AUTO_POSITION=0, SOURCE_LOG_FILE='wodenbase-bin.000001', "
          "SOURCE_LOG_POS=4, SOURCE_SSL=1 FOR CHANNEL 'duplicate'")
    query(3, "START REPLICA FOR CHANNEL 'duplicate'")
    assert scalar(3, f"SELECT SOURCE_POS_WAIT('{tail['File']}',{tail['Position']},10,'duplicate')") not in (None, -1), query(3, "SHOW REPLICA STATUS")
    assert scalar(3, "SELECT COUNT(*) FROM keyless") == 1
    assert scalar(3, "SELECT COUNT(*) FROM copies") == 11
    query(3, "STOP REPLICA FOR CHANNEL 'duplicate'")
    query(3, "RESET REPLICA ALL FOR CHANNEL 'duplicate'")
    print("PASS file-position redelivery, cross-channel GTID suppression and keyless insert")

    # Acquire the test lock before starting replication. The live receiver
    # correctly rejects local SELECT FOR UPDATE once its guard is active.
    query(2, "STOP REPLICA")
    query(2, "SET GLOBAL wb_replica_read_only=OFF")
    with cluster.connect(2) as block, cluster.connect(1) as writer:
        execute(block, "BEGIN")
        execute(block, "SELECT id FROM t WHERE id=2 FOR UPDATE")
        query(2, "START REPLICA")
        for sql in ["BEGIN", "INSERT INTO t VALUES(12,12,NULL)", "UPDATE t SET n=42 WHERE id=2", "COMMIT"]:
            execute(writer, sql)
        cluster.until(lambda: status(2)["Replica_SQL_Running_State"] == "applying relay transaction")
        time.sleep(0.15)
        query(2, "SET GLOBAL log_replica_updates=OFF")
        execute(block, "ROLLBACK")
    wait(2, 1)
    wait(3, 2)
    expected = query(1, "SELECT id,n FROM t ORDER BY id")
    assert query(3, "SELECT id,n FROM t ORDER BY id") == expected
    query(3, "STOP REPLICA")
    query(3, "RESET REPLICA ALL")
    follow(3, 1)
    query(1, "INSERT INTO t VALUES(13,13,NULL)")
    wait(3, 1)
    wait(2, 1)
    assert scalar(3, "SELECT COUNT(*) FROM t") == 13
    assert scalar(3, "SELECT COUNT(*) FROM keyless") == 1
    query(3, "STOP REPLICA")
    query(3, "RESET REPLICA ALL")
    query(2, "STOP REPLICA")
    print("PASS mid-transaction toggle and switch to original source")

    uuid = scalar(3, "SELECT @@global.server_uuid")
    cluster.stop(3, crash=True)
    start(cluster, 3)
    assert scalar(3, "SELECT @@global.server_uuid") == uuid
    assert scalar(3, "SELECT COUNT(*) FROM t") == 13
    query(1, "INSERT INTO t VALUES(14,14,NULL)")
    query(2, "START REPLICA")
    wait(2, 1)
    follow(3, 2)
    cluster.until(lambda: int(status(3)["Last_IO_Errno"]) == 1236)
    assert "missing history" in status(3)["Last_IO_Error"], status(3)
    query(3, "STOP REPLICA")
    query(3, "RESET REPLICA ALL")
    print("PASS persisted identity, retired GTID history and unavailable source interval")

    with ThreadPoolExecutor(1) as worker, cluster.connect(3) as client:
        cid = execute(client, "SELECT CONNECTION_ID() AS id")[0]["id"]
        future = worker.submit(execute, client, "SELECT WAIT_FOR_EXECUTED_GTID_SET('aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee:9999',0)")
        time.sleep(0.15)
        assert not future.done()
        query(3, f"KILL QUERY {cid}")
        try:
            future.result(3)
        except pymysql.MySQLError as err:
            assert err.args[0] == 1317, err
        else:
            raise AssertionError("uncancelled GTID wait")
        assert execute(client, "SELECT 1 AS n")[0]["n"] == 1
    port = available_port()
    query(3, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
          f"SOURCE_PORT={port}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
          "SOURCE_AUTO_POSITION=1, SOURCE_RETRY_COUNT=1, SOURCE_CONNECT_RETRY_MS=100")
    query(3, "START REPLICA IO_THREAD")
    cluster.until(lambda: status(3)["Replica_IO_State"] == "source retry count exhausted", timeout=6)
    assert status(3)["Replica_IO_Running"] == "No"
    print("PASS KILL QUERY, connection reuse and bounded reconnects")

    # Reset deletes the GTIDs but keeps the rows. Automatic position must
    # never reconnect with an empty set and replay the original CREATEs.
    query(2, "STOP REPLICA")
    query(2, "SET GLOBAL wb_replica_read_only=OFF")
    tail = query(1, "SHOW BINARY LOG STATUS")[0]
    query(2, "RESET BINARY LOGS AND GTIDS")
    for _ in range(2):
        cluster.stop(2, crash=True)
        start(cluster, 2)
        channel = status(2)
        assert channel["Replica_IO_Running"] == channel["Replica_SQL_Running"] == "No", channel
        assert int(channel["Last_IO_Errno"]) == 1236 and "baseline" in channel["Last_IO_Error"], channel
        assert scalar(2, "SELECT @@global.gtid_executed") == ""
        assert scalar(2, "SELECT COUNT(*) FROM t") == 14
        assert scalar(2, "SELECT COUNT(*) FROM keyless") == 1
        try:
            query(2, "START REPLICA")
        except pymysql.MySQLError as err:
            assert err.args[0] == 1236 and "baseline" in err.args[1], err
        else:
            raise AssertionError("automatic position accepted without a baseline")
    # The data and source are still at the matching, quiescent snapshot.
    query(2, "CHANGE REPLICATION SOURCE TO SOURCE_AUTO_POSITION=0, "
          f"SOURCE_LOG_FILE='{tail['File']}', SOURCE_LOG_POS={tail['Position']}")
    query(2, "START REPLICA")
    query(1, "INSERT INTO t VALUES(15,15,NULL)")
    cluster.until(lambda: scalar(2, "SELECT COUNT(*) FROM t") == 15)
    assert scalar(2, "SELECT COUNT(*) FROM keyless") == 1
    print("PASS GTID reset blocks automatic replay and resumes at a verified file position")


def check_interrupted_reset(cluster):
    """Exercise the redo path with imported, retired and current GTID history."""
    query = cluster.query
    start(cluster, 1)
    start(cluster, 2)
    imported = "12345678-1234-4321-aabb-0123456789ab:1-3"
    query(2, f"SET GLOBAL gtid_purged='{imported}'")
    query(1, "CREATE TABLE plain(v INT)")
    for n in (1, 2):
        query(2, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
              f"SOURCE_PORT={cluster.ports[1][0]}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
              "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1")
        query(2, "START REPLICA")
        query(1, f"INSERT INTO plain VALUES({n})")
        tail = query(1, "SHOW BINARY LOG STATUS")[0]["Executed_Gtid_Set"]
        assert query(2, f"SELECT WAIT_FOR_EXECUTED_GTID_SET('{tail}',10) AS done")[0]["done"] == 0
        assert query(2, "SELECT COUNT(*) AS n FROM plain")[0]["n"] == n
        query(2, "STOP REPLICA")
        if n == 1:
            query(2, "RESET REPLICA ALL")
    query(2, "SET GLOBAL wb_replica_read_only=OFF")
    executed = query(2, "SELECT @@global.gtid_executed AS g")[0]["g"]
    assert imported in executed and tail in executed, executed

    # The reset intent is durable when installation of the cutoff fails.
    cutoff = cluster.root / "2" / "binlog" / "reset-cutoff"
    cutoff.mkdir()
    try:
        query(2, "RESET BINARY LOGS AND GTIDS")
    except pymysql.MySQLError as err:
        assert err.args[0] == 1026, err
    else:
        raise AssertionError("reset succeeded without a durable cutoff")
    cluster.stop(2, crash=True)
    cutoff.rmdir()
    for _ in range(2):
        start(cluster, 2)
        row = query(2, "SHOW REPLICA STATUS")[0]
        assert row["Replica_IO_Running"] == row["Replica_SQL_Running"] == "No", row
        assert int(row["Last_IO_Errno"]) == 1236 and "baseline" in row["Last_IO_Error"], row
        assert not row["Executed_Gtid_Set"], row
        state = query(2, "SELECT @@global.gtid_executed AS g,@@global.gtid_purged AS p")[0]
        assert state == {"g": "", "p": ""}, state
        for suffix in ("", " IO_THREAD", " SQL_THREAD"):
            try:
                query(2, "START REPLICA" + suffix)
            except pymysql.MySQLError as err:
                assert err.args[0] == 1236 and "baseline" in err.args[1], err
            else:
                raise AssertionError("missing baseline accepted for START REPLICA" + suffix)
        assert list(query(2, "SELECT v FROM plain ORDER BY v")) == [{"v": 1}, {"v": 2}]
        cluster.stop(2, crash=True)
    print("PASS interrupted RESET recovery, retained keyless rows and blocked channel restart")


def check_history_and_spill(cluster):
    """Recover a large transaction and seek from a purged multi-file history."""
    query = cluster.query
    start(cluster, 1)
    start(cluster, 3)
    query(1, "CREATE TABLE serials(x INT)")
    query(1, "CREATE TABLE blobs(id INT PRIMARY KEY, payload LONGBLOB)")

    def rotate(lo, hi):
        with cluster.connect(1) as connection:
            for i in range(lo, hi):
                execute(connection, f"INSERT INTO serials VALUES({i})")
                execute(connection, "FLUSH BINARY LOGS")

    def follow(node):
        port = cluster.ports[1][0]
        query(node, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
              f"SOURCE_PORT={port}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
              "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1")
        query(node, "START REPLICA")

    def wait(count):
        gtids = query(1, "SHOW BINARY LOG STATUS")[0]["Executed_Gtid_Set"]
        cluster.until(lambda: query(3, "SELECT COUNT(*) AS n FROM serials")[0]["n"] == count)
        row = query(3, f"SELECT WAIT_FOR_EXECUTED_GTID_SET('{gtids}',10) AS n")[0]
        assert row["n"] == 0, query(3, "SHOW REPLICA STATUS")
        rows = query(3, "SELECT x FROM serials ORDER BY x")
        assert [r["x"] for r in rows] == list(range(count))

    rotate(0, 64)
    follow(3)
    wait(64)
    query(3, "STOP REPLICA")
    rotate(64, 128)
    cluster.stop(1, crash=True)
    start(cluster, 1)
    logs = query(1, "SHOW BINLOG HISTORY VERIFY")
    assert len(logs) == 129 and all(r["Verification"] == "OK" for r in logs)
    target = logs[56]["Log_name"]
    preview = query(1, f"SHOW BINLOG HISTORY TO '{target}'")
    assert sum(r["Purge_action"] == "PURGE" for r in preview) == 56
    query(1, f"PURGE BINARY LOGS TO '{target}'")
    cluster.stop(1, crash=True)
    start(cluster, 1)
    assert len(query(1, "SHOW BINLOG HISTORY VERIFY")) == 73
    query(3, "START REPLICA")
    wait(128)
    start(cluster, 2)
    follow(2)
    cluster.until(lambda: int(query(2, "SHOW REPLICA STATUS")[0]["Last_IO_Errno"]) == 1236)
    query(2, "STOP REPLICA")
    query(3, "STOP REPLICA")
    print("PASS cold GTID seek and restart after purging 56 of 129 files")

    with cluster.connect(1) as connection:
        execute(connection, "BEGIN")
        for i in range(10):
            if i == 5:
                execute(connection, "SAVEPOINT keep")
                execute(connection, "INSERT INTO blobs VALUES(100,REPEAT(UNHEX('ab'),1048576))")
                execute(connection, "ROLLBACK TO SAVEPOINT keep")
            value = "ff" if i < 5 else "ee"
            execute(connection, f"INSERT INTO blobs VALUES({i},REPEAT(UNHEX('{value}'),1048576))")
        execute(connection, "COMMIT")
    name = query(1, "SHOW BINARY LOG STATUS")[0]["File"]
    events = query(1, f"SHOW BINLOG EVENTS IN '{name}'")
    assert sum(e["Event_type"] == "Gtid" for e in events) == 1
    assert sum(e["Event_type"] == "Xid" for e in events) == 1
    query(1, "FLUSH BINARY LOGS")
    cluster.stop(1, crash=True)
    start(cluster, 1)
    query(1, "SHOW BINLOG HISTORY VERIFY")
    query(3, "START REPLICA")
    cluster.until(lambda: query(3, "SELECT COUNT(*) AS n FROM blobs")[0]["n"] == 10)
    query(3, "STOP REPLICA")
    cluster.stop(3, crash=True)
    start(cluster, 3)
    for node in (1, 3):
        rows = query(node, "SELECT id,OCTET_LENGTH(payload) AS n,HEX(LEFT(payload,1)) AS a,"
                     "HEX(RIGHT(payload,1)) AS b FROM blobs ORDER BY id")
        assert len(rows) == 10
        for i, row in enumerate(rows):
            value = "FF" if i < 5 else "EE"
            assert row == {"id": i, "n": 1048576, "a": value, "b": value}, row
    print("PASS 10 MiB row transaction, savepoint, single XID, crash recovery and cold dump")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/debug/wodenbase")
    parser.add_argument("--extended", action="store_true", help="Also test interrupted RESET, 129 files and a 10 MiB transaction.")
    args = parser.parse_args()
    root = Path("/tmp/mydb/binlog-history")
    root.mkdir(parents=True, exist_ok=True)
    checks = [check, check_interrupted_reset, check_history_and_spill] if args.extended else [check]
    for run in checks:
        with tempfile.TemporaryDirectory(dir=root) as d:
            cluster = Cluster(args.binary, Path(d))
            try:
                run(cluster)
            finally:
                cluster.close()


if __name__ == "__main__":
    main()
