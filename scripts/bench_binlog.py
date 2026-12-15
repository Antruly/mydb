#!/usr/bin/env python3
"""Compare two local server builds with durable binlog writes and relay catch-up.

Print one JSON object per sample. Requires PyMySQL and POSIX ps. The sample
directory is separate from all existing deployments and is removed on exit.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import math
import os
import re
import shutil
from pathlib import Path
import subprocess
import tempfile
from threading import Barrier, Event, Thread
import time

from test_release_wal_audit_20261207 import Cluster


def process_sample(pid):
    rss, cpu = subprocess.check_output(
        ["ps", "-o", "rss=,time=", "-p", str(pid)], text=True
    ).split()
    seconds = 0.0
    for field in cpu.split(":"):
        seconds = seconds * 60 + float(field)
    return int(rss), seconds


@contextmanager
def monitor(pid, result):
    peak, start = process_sample(pid)
    stop = Event()

    def sample():
        nonlocal peak
        while not stop.wait(0.05):
            peak = max(peak, process_sample(pid)[0])

    worker = Thread(target=sample)
    worker.start()
    try:
        yield
    finally:
        stop.set()
        worker.join()
        rss, seconds = process_sample(pid)
        result.update(peak_mib=round(max(peak, rss) / 1024, 2), cpu_s=round(seconds - start, 3))


@contextmanager
def isolated(binary):
    parent = Path("/tmp/mydb/bench-binlog")
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=parent) as root:
        cluster = Cluster(binary, Path(root))
        try:
            launch(cluster, 1)
            yield cluster
        finally:
            cluster.close()


def launch(cluster, node, **options):
    cluster.launch(
        node,
        WB_SERVER_ID=node + 1180,
        WB_STARTUP_LOG_DETAIL="debug",
        WB_LOG_BIN=int(node == 1),
        WB_SYNC_BINLOG=1,
        WB_MEMORY_TARGET="768M",
        WB_DISK_RECOVERY_RESERVE_BYTES=2097152,
        **options,
    )


def query(conn, sql, params=None):
    with conn.cursor() as cursor:
        cursor.execute(sql, params)
        return cursor.fetchall()


def counters(conn):
    names = {"Wb_binlog_group_sync_batches", "Wb_binlog_sync_total_us", "Wb_binlog_write_bytes",
             "Wb_binlog_sync_max_us", "Wb_binlog_preframed_bytes"}
    names.update(f"Wb_binlog_{name}_{suffix}"
                 for name in ("prepare", "commit_gate_wait", "commit_gate_hold")
                 for suffix in ("ns", "buckets"))
    return {
        row["Variable_name"]: (list(map(int, row["Value"].split(",")))
                               if row["Variable_name"].endswith("_buckets") else int(row["Value"]))
        for row in query(conn, "SHOW GLOBAL STATUS LIKE 'Wb_binlog_%'")
        if row["Variable_name"] in names
    }


def source(cluster, result, clients, count, mixed):
    with cluster.connect(1) as admin:
        query(admin, "CREATE TABLE w(id INT PRIMARY KEY, k INT, b LONGBLOB, INDEX ix(k))")
        for i in range(64):
            query(admin, "INSERT INTO w VALUES(%s,0,REPEAT('y',256))", (-i - 1,))
        before = counters(admin)
        gate = Barrier(clients + 1, timeout=30)
        done = Barrier(clients + 1, timeout=120)

        def write(index):
            times = []
            try:
                with cluster.connect(1) as conn, conn.cursor() as cursor:
                    gate.wait()
                    for key in range(index, count, clients):
                        size = 262144 if mixed and key % 32 == 0 else 256
                        start = time.perf_counter()
                        cursor.execute(
                            "INSERT INTO w VALUES(%s,%s,REPEAT('z',%s))", (key, key % 31, size)
                        )
                        times.append((time.perf_counter() - start) * 1000)
                    done.wait()
            except Exception:
                gate.abort()
                done.abort()
                raise
            return times

        with ThreadPoolExecutor(clients) as pool:
            tasks = [pool.submit(write, i) for i in range(clients)]
            # Release all workers only after the last connection is ready.
            deadline = time.monotonic() + 30
            while gate.n_waiting < clients and not gate.broken and time.monotonic() < deadline:
                time.sleep(0.001)
            with monitor(cluster.nodes[1].pid, result):
                start = time.perf_counter()
                gate.wait()
                done.wait()
                elapsed = time.perf_counter() - start
            samples = [task.result() for task in tasks]
            times = sorted(t for batch in samples for t in batch)
        if mixed:
            # Derive payload classes outside the measured section. Small
            # requests share the server with a writer issuing large inserts.
            light, heavy = [], []
            for index, batch in enumerate(samples):
                for key, ms in zip(range(index, count, clients), batch, strict=True):
                    (heavy if key % 32 == 0 else light).append(ms)
            assert len(heavy) == (count + 31) // 32
            for label, batch in (("light", light), ("heavy", heavy)):
                result[f"{label}_n"] = len(batch)
                result[f"{label}_p99_ms"] = round(sorted(batch)[math.ceil(len(batch) * 0.99) - 1], 3)
        after = counters(admin)
        for key, value in before.items():
            if key == "Wb_binlog_sync_max_us":
                # A high-water mark includes warm-up. Only a new high
                # identifies a specific maximum inside the measured interval.
                result[key + "_before"] = value
                result[key] = after[key]
            elif isinstance(value, list):
                counts = [a - b for a, b in zip(after[key], value, strict=True)]
                assert sum(counts) == count, (key, counts, count)
                result[key] = counts
            else:
                result[key] = after[key] - value
        row = query(admin, "SELECT COUNT(*) AS n, SUM(OCTET_LENGTH(b)) AS b FROM w WHERE id>=0")[0]
        expected = count * 256 + (((count + 31) // 32) * (262144 - 256) if mixed else 0)
        assert row["n"] == len(times) == count and row["b"] == expected, row
        result.update(mode="mixed" if mixed else "small", clients=clients, n=count,
                      seconds=round(elapsed, 4), tps=round(count / elapsed, 1))
        for p in (50, 95, 99):
            result[f"p{p}_ms"] = round(times[math.ceil(count * p / 100) - 1], 3)
        # A single stalled sync can block every writer while remaining
        # invisible at p99. Derive the tail outside the measured interval.
        result.update(p999_ms=round(times[math.ceil(count * 0.999) - 1], 3),
                      max_ms=round(times[-1], 3),
                      over_10ms=sum(t >= 10 for t in times),
                      over_100ms=sum(t >= 100 for t in times))


def until(replica, tail, file_key, position_key, interval=0.005):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        status = query(replica, "SHOW REPLICA STATUS")[0]
        if status["Last_IO_Error"] or status["Last_SQL_Error"]:
            raise RuntimeError(status["Last_IO_Error"] or status["Last_SQL_Error"])
        if status[file_key] == tail["File"] and int(status[position_key]) == tail["Position"]:
            return
        time.sleep(interval)
    raise TimeoutError(position_key)


def relay(cluster, result):
    with cluster.connect(1) as source_conn:
        query(source_conn, "CREATE TABLE r(id INT PRIMARY KEY,b LONGBLOB)")
        for i in range(96):
            query(source_conn, "INSERT INTO r VALUES(%s,REPEAT(UNHEX(%s),262144))",
                  (i, ("ff", "00", "04", "7a")[i % 4]))
        for i in range(4):
            query(source_conn, "BEGIN")
            for j in range(100):
                query(source_conn, "INSERT INTO r VALUES(%s,REPEAT('r',128))", (1000 + i * 100 + j,))
            query(source_conn, "COMMIT")
        tail = query(source_conn, "SHOW BINARY LOG STATUS")[0]
    launch(cluster, 2)
    with cluster.connect(2) as replica:
        with monitor(cluster.nodes[2].pid, result):
            start = time.perf_counter()
            query(replica, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
                  f"SOURCE_PORT={cluster.ports[1][0]}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
                  "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1")
            query(replica, "START REPLICA IO_THREAD")
            until(replica, tail, "Source_Log_File", "Read_Source_Log_Pos")
            received = time.perf_counter() - start
            query(replica, "STOP REPLICA IO_THREAD")
            size = sum(f.stat().st_size for f in (cluster.root / "2/system/replication").glob("default.relay.*")
                       if f.suffix == ".jsonl" or f.suffix.startswith(".seg-"))
            start = time.perf_counter()
            query(replica, "START REPLICA SQL_THREAD")
            until(replica, tail, "Relay_Source_Log_File", "Exec_Source_Log_Pos")
            applied = time.perf_counter() - start
        row = query(replica, "SELECT COUNT(*) AS n,SUM(OCTET_LENGTH(b)) AS b FROM r")[0]
        assert row["n"] == 496 and row["b"] == 96 * 262144 + 400 * 128, row
        query(replica, "STOP REPLICA")
        result.update(mode="relay", source_bytes=tail["Position"] - 4, relay_bytes=size,
                      receive_s=round(received, 4), apply_s=round(applied, 4))


def history(cluster, result, files):
    """Time file rotation, source crash recovery, automatic resume and purge."""
    with cluster.connect(1) as source_conn:
        query(source_conn, "CREATE TABLE h(id INT PRIMARY KEY)")
        started = time.perf_counter()
        for key in range(files):
            if key:
                query(source_conn, "FLUSH BINARY LOGS")
            query(source_conn, "INSERT INTO h VALUES(%s)", (key,))
        fill = time.perf_counter() - started
        tail = query(source_conn, "SHOW BINARY LOG STATUS")[0]
        assert len(query(source_conn, "SHOW BINARY LOGS")) == files
    launch(cluster, 2)
    with cluster.connect(2) as replica:
        query(replica, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
              f"SOURCE_PORT={cluster.ports[1][0]}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
              "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1")
        query(replica, "START REPLICA")
        until(replica, tail, "Relay_Source_Log_File", "Exec_Source_Log_Pos")
        query(replica, "STOP REPLICA")
        assert query(replica, "SELECT COUNT(*) AS n FROM h")[0]["n"] == files
        cluster.stop(1, crash=True)
        started = time.perf_counter()
        launch(cluster, 1)
        reopen = time.perf_counter() - started
        startup = (cluster.root / "node-1.log").read_text(errors="replace")
        result["reused"] = "reused validated startup history" in startup
        for label in ("binlog_init", "pre_checkpoint_us"):
            times = re.findall(rf"{label}=(\d+)", startup)
            if times:
                result[label] = int(times[-1])
        with cluster.connect(1) as source_conn:
            assert query(source_conn, "SHOW BINARY LOG STATUS")[0]["Executed_Gtid_Set"] == tail["Executed_Gtid_Set"]
            query(source_conn, "INSERT INTO h VALUES(%s)", (files,))
            tail = query(source_conn, "SHOW BINARY LOG STATUS")[0]
            started = time.perf_counter()
            query(replica, "START REPLICA")
            until(replica, tail, "Relay_Source_Log_File", "Exec_Source_Log_Pos", 0.001)
            resume = time.perf_counter() - started
            query(replica, "STOP REPLICA")
            expected = list(range(files + 1))
            for conn in (source_conn, replica):
                assert [row["id"] for row in query(conn, "SELECT id FROM h ORDER BY id")] == expected
            logs = query(source_conn, "SHOW BINARY LOGS")
            assert len(logs) == files, len(logs)
            purge = None
            if files > 1:
                started = time.perf_counter()
                query(source_conn, "PURGE BINARY LOGS TO %s", (tail["File"],))
                purge = round(1000 * (time.perf_counter() - started), 3)
                assert query(source_conn, "SHOW BINARY LOGS") == logs[-1:]
        result.update(mode="history", files=files, fill_ms=round(1000 * fill, 3),
                      reopen_ms=round(1000 * reopen, 3), resume_ms=round(1000 * resume, 3),
                      purge_ms=purge)


def repeat_recovery(variants, rotations, rounds):
    """Alternate launches on identical fresh copies of one crashed directory."""
    with isolated(variants[0][1]) as source:
        with source.connect(1) as conn:
            query(conn, "CREATE TABLE recovery_probe(id INT PRIMARY KEY)")
            for key in range(rotations):
                if key:
                    query(conn, "FLUSH BINARY LOGS")
                query(conn, "INSERT INTO recovery_probe VALUES(%s)", (key,))
            tail = query(conn, "SHOW BINARY LOG STATUS")[0]
            assert len(query(conn, "SHOW BINARY LOGS")) == rotations
        source.stop(1, crash=True)
        for run in range(1, rounds + 1):
            for variant, path in variants:
                with tempfile.TemporaryDirectory(dir=source.root) as directory:
                    root = Path(directory)
                    shutil.copytree(source.root / "1", root / "1")
                    local = Cluster(path, root)
                    try:
                        result = dict(mode="recovery", files=rotations, variant=variant,
                                      run=run, load1=round(os.getloadavg()[0], 2))
                        started = time.perf_counter()
                        launch(local, 1)
                        result["reopen_ms"] = round(1000 * (time.perf_counter() - started), 3)
                        recovered = local.query(1, "SHOW BINARY LOG STATUS")[0]
                        assert recovered == tail, (tail, recovered)
                        rows = local.query(1, "SELECT id FROM recovery_probe ORDER BY id")
                        assert [r["id"] for r in rows] == list(range(rotations))
                        if rotations > 1:
                            with local.connect(1) as conn:
                                purge_start = time.perf_counter()
                                query(conn, "PURGE BINARY LOGS TO %s", (tail["File"],))
                                result["purge_ms"] = round(1000 * (time.perf_counter() - purge_start), 3)
                                retained = query(conn, "SHOW BINARY LOGS")
                                assert len(retained) == 1 and retained[0]["Log_name"] == tail["File"]
                        startup = (root / "node-1.log").read_text(errors="replace")
                        result["reused"] = "reused validated startup history" in startup
                        for name in ("binlog_init", "pre_checkpoint_us"):
                            matches = re.findall(rf"{name}=(\d+)", startup)
                            if matches:
                                result[name] = int(matches[-1])
                        print(json.dumps(result, sort_keys=True), flush=True)
                    finally:
                        local.close()
            variants.reverse()


def worker_sample(cluster, result, workers, rows_per_txn):
    """Measure draining the same independent transactions from a durable backlog."""
    transactions = 128
    with cluster.connect(1) as writer:
        query(writer, "CREATE TABLE p(id INT PRIMARY KEY, k INT UNIQUE, v VARBINARY(64))")
        for group in range(transactions):
            first = group * rows_per_txn
            rows = ",".join(f"({i},{i * 3},REPEAT('a',64))"
                            for i in range(first, first + rows_per_txn))
            query(writer, f"INSERT INTO p VALUES {rows}")
        tail = query(writer, "SHOW BINARY LOG STATUS")[0]
    launch(cluster, 2, WB_REPL_APPLY_WORKERS=workers)
    with cluster.connect(2) as replica:
        query(replica, "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', "
              f"SOURCE_PORT={cluster.ports[1][0]}, SOURCE_USER='root', SOURCE_PASSWORD='root', "
              "SOURCE_AUTO_POSITION=1, SOURCE_SSL=1")
        query(replica, "START REPLICA IO_THREAD")
        until(replica, tail, "Source_Log_File", "Read_Source_Log_Pos")
        query(replica, "STOP REPLICA IO_THREAD")
        with monitor(cluster.nodes[2].pid, result):
            start = time.perf_counter()
            query(replica, "START REPLICA SQL_THREAD")
            until(replica, tail, "Relay_Source_Log_File", "Exec_Source_Log_Pos", 0.001)
            elapsed = time.perf_counter() - start
        # The last position can be visible before the coordinator finishes
        # accounting its wave. Join the SQL thread before reading counters.
        query(replica, "STOP REPLICA")
        diag = query(replica, "SHOW RELAYLOG STATUS")[0]
        assert diag["Pending_transactions"] == 0
        assert diag["Max_parallel_width"] <= workers
        n = transactions * rows_per_txn
        rows = query(replica, "SELECT id,k,v FROM p ORDER BY id")
        assert len(rows) == n
        assert all(r["id"] == i and r["k"] == i * 3 and r["v"] == b"a" * 64
                   for i, r in enumerate(rows))
        result.update(mode="workers", workers=workers, rows=n, txn_rows=rows_per_txn,
                      apply_s=round(elapsed, 5), rows_s=round(n / elapsed),
                      width=diag["Max_parallel_width"], parallel=diag["Parallel_transactions"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--worker-counts", type=int, nargs="+",
                        help="Compare worker limits on the candidate only, e.g. --worker-counts 1 4")
    parser.add_argument("--recovery-files", type=int,
                        help="Repeat reopen on identical copies of one stopped source data directory")
    parser.add_argument("--history-files", type=int, nargs="+",
                        help="Run only the history benchmark, e.g. --history-files 1 100 1000")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("rounds must be positive")
    if args.recovery_files is not None:
        if not args.baseline or args.history_files or args.worker_counts or args.recovery_files < 1:
            parser.error("--recovery-files needs a baseline, positive count and no other cases")
        repeat_recovery([("baseline", args.baseline), ("candidate", args.candidate)],
                        args.recovery_files, args.rounds)
        return
    if args.worker_counts:
        if args.history_files or not all(1 <= n <= 16 for n in args.worker_counts):
            parser.error("worker limits must be 1..16, without --history-files")
        for run in range(1, args.rounds + 1):
            for width in (1, 256):
                for workers in args.worker_counts:
                    result = {"variant": "candidate", "run": run, "load1": round(os.getloadavg()[0], 2)}
                    with isolated(args.candidate) as cluster:
                        worker_sample(cluster, result, workers, width)
                    print(json.dumps(result, sort_keys=True), flush=True)
            args.worker_counts.reverse()
        return
    if args.baseline is None:
        parser.error("--baseline is required unless measuring --worker-counts")
    cases = [(1, 2048, False), (8, 8192, False), (32, 8192, False), (8, 4096, True), None]
    if args.history_files:
        if min(args.history_files) < 1:
            parser.error("history file counts must be positive")
        cases = args.history_files
    variants = [("baseline", args.baseline), ("candidate", args.candidate)]
    for run in range(1, args.rounds + 1):
        for name, binary in variants:
            for case in cases:
                result = {"variant": name, "run": run, "load1": round(os.getloadavg()[0], 2)}
                with isolated(binary) as cluster:
                    if args.history_files:
                        history(cluster, result, case)
                    elif case is None:
                        relay(cluster, result)
                    else:
                        source(cluster, result, *case)
                print(json.dumps(result, sort_keys=True), flush=True)
        variants.reverse()


if __name__ == "__main__":
    main()
