#!/usr/bin/env python3
"""Exercise production admission and the wire error using PyMySQL and a local binary."""

import argparse
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

import pymysql


def run(binary, root):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("WB_")}
    env.update(WB_DATA_DIR=str(root / "data"), WB_ROOT_PASSWORD="root",
               WB_MAX_ALLOWED_PACKET="512M", WB_IDLE_MEMORY_RECLAIM="OFF")
    config = root / "server.cnf"
    config.write_text("[wodenbase]\nmemory_target=64M\nmemory_limit=256M\n")
    command = [str(binary), "--config", str(config), "--host", "127.0.0.1", "--port", str(port)]
    for invalid in ("0", "1K", "18446744073709551615T"):
        failed = subprocess.run(command, cwd=root, env=dict(env, WB_MEMORY_LIMIT=invalid),
                                capture_output=True, timeout=15)
        assert failed.returncode == 2 and b"memory_limit" in failed.stderr, failed
    # 32,768 pages require 512 MiB before any per-frame overhead.
    failed = subprocess.run(command, cwd=root, env=dict(env, WB_BUFFER_POOL_PAGES="32768"),
                            capture_output=True, timeout=30)
    assert failed.returncode and b"configured buffer pool" in failed.stderr, failed
    with (root / "server.log").open("wb") as log:
        server = subprocess.Popen(command, cwd=root, env=env, stdout=log, stderr=log)
    try:
        deadline = time.monotonic() + 60
        while True:
            try:
                conn = pymysql.connect(host="127.0.0.1", port=port, user="root", password="root",
                                       database="test", autocommit=True, read_timeout=30)
                break
            except pymysql.Error:
                if server.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError((root / "server.log").read_text())
                time.sleep(.1)
        with conn, conn.cursor() as cur:
            def metrics():
                cur.execute("SELECT metric_name, metric_value FROM information_schema.WB_ENGINE_STATUS"
                            " WHERE metric_name IN ('memory_limit_configured_bytes',"
                            " 'dynamic_memory_capacity_bytes','sql_memory_hard_limit_bytes',"
                            " 'process_memory_hard_limit_bytes','memory_sample_age_ms',"
                            " 'memory_sample_count','memory_sample_errors','memory_target_bytes','memory_available_bytes')")
                return {k: int(v) for k, v in cur.fetchall()}

            first = metrics()
            assert first["memory_limit_configured_bytes"] == 256 << 20, first
            assert first["memory_target_bytes"] == 64 << 20, first
            capacity = first["dynamic_memory_capacity_bytes"]
            assert first["sql_memory_hard_limit_bytes"] == min(256 << 20, capacity * 8 // 10), first
            assert first["process_memory_hard_limit_bytes"] == min(288 << 20, capacity * 9 // 10), first
            cur.execute("SELECT metric_value FROM information_schema.WB_ENGINE_STATUS"
                        " WHERE metric_name='memory_limit_source'")
            assert cur.fetchone()[0] == "memory_limit"
            started = time.monotonic()
            time.sleep(1.25)
            second = metrics()
            sampled = second["memory_sample_count"] - first["memory_sample_count"]
            # Permit an extra on-demand sample or two. A 50 ms polling loop
            # would produce around 25 samples during this idle interval.
            assert 1 <= sampled <= 3 + int(time.monotonic() - started), (first, second)
            assert second["memory_sample_age_ms"] < 1100 and second["memory_sample_errors"] == 0, second
            cur.execute("SELECT MASK_INNER('ab界cd',1,1,'🎵'), MASK_OUTER('ab界cd',1,1,'星'),"
                        " MASK_PAN('1234'), MASK_PAN_RELAXED('12345678901'), MASK_INNER(NULL,0,1)")
            assert cur.fetchone() == ('a🎵🎵🎵d', '星b界c星', '1234', '123456X8901', None)
            cur.execute("SELECT JSON_LENGTH(JSON_ARRAY(NULL,1,'a',true)),"
                        " JSON_LENGTH(JSON_OBJECT('a',1,'b',NULL))")
            assert cur.fetchone() == (4, 2)
            started = time.monotonic()
            for _ in range(100):
                cur.execute("SELECT 1")
                assert cur.fetchone() == (1,)
            after = metrics()
            assert after["memory_sample_count"] - second["memory_sample_count"] <= (
                5 + int(time.monotonic() - started)
            ), (second, after)
            cur.execute("CREATE TABLE sample(id INT PRIMARY KEY, v INT, KEY(v))")
            cur.execute("INSERT INTO sample VALUES (1,1),(2,2)")
            cur.execute("START TRANSACTION")
            cur.execute("UPDATE sample SET v=3 WHERE id=1")
            cur.execute("SAVEPOINT s")
            cur.execute("UPDATE sample SET v=4 WHERE id=2")
            try:
                cur.execute("SELECT LENGTH(REPEAT('a', 300000000))")
            except pymysql.Error as error:
                assert error.args[0] == 1037, error
            else:
                raise AssertionError("oversized query was admitted")
            # The input alone fits. Expanding a 64 MiB ASCII input to a
            # four-byte mask exceeds the cap with the input still live.
            try:
                cur.execute("SELECT LENGTH(MASK_INNER(REPEAT('a',67108864),0,0,'🎵'))")
            except pymysql.Error as error:
                assert error.args[0] == 1037, error
            else:
                raise AssertionError("oversized UTF-8 mask was admitted")
            cur.execute("SELECT LENGTH(MASK_OUTER(REPEAT('a',100003),50000,50000,'界'))")
            assert cur.fetchone() == (300003,)
            cur.execute("ROLLBACK TO s")
            cur.execute("SELECT id FROM sample WHERE v=2")
            assert cur.fetchall() == ((2,),)
            cur.execute("ROLLBACK")
            cur.execute("SELECT id,v FROM sample ORDER BY id")
            assert cur.fetchall() == ((1, 1), (2, 2))
            # The per-query watermark must still spill when the instance has
            # physical headroom. Verify order, payload and temporary-file cleanup.
            cur.execute("CREATE TABLE spillrows (i INT PRIMARY KEY, t VARCHAR(512))")
            for low in range(0, 4096, 128):
                batch = ",".join(f"({i},repeat('a',512))" for i in range(low, low + 128))
                cur.execute("INSERT INTO spillrows VALUES " + batch)
            cur.execute("SET GLOBAL wb_query_mem_limit_mb = 1")
            cur.execute("SELECT i,t FROM spillrows ORDER BY t, -i")
            got = cur.fetchall()
            assert len(got) == 4096
            assert all(row == (4095 - i, 'a' * 512) for i, row in enumerate(got))
            cur.execute("SELECT metric_name,metric_value FROM information_schema.WB_ENGINE_STATUS"
                        " WHERE metric_name IN ('sort_spill_count','active_spill_files','orphan_spill_bytes')")
            spill = {k: int(v) for k, v in cur.fetchall()}
            assert spill["sort_spill_count"] > 0, spill
            assert spill["active_spill_files"] == spill["orphan_spill_bytes"] == 0, spill
            print("PASS: configured ceiling, sample refresh, 1037, same-session rollback, sort spill", second, spill)
    finally:
        if server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=15)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    base = Path("/tmp/mydb/memory-admission") if os.name != "nt" else Path(tempfile.gettempdir())
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as directory:
        run(args.binary.resolve(), Path(directory))
