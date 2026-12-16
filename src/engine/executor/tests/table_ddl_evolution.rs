use super::*;

fn run(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    let r = e
        .execute_with_session(s, sql)
        .and_then(|r| r.materialize())
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"));
    match r {
        QueryResponse::ResultSet(set) => set.rows,
        _ => vec![],
    }
}

fn reject(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str, code: u16) {
    assert_eq!(
        e.execute_with_session(s, sql).unwrap_err().code(),
        code,
        "{sql}"
    );
}

fn setup() -> (tempfile::TempDir, StorageQueryEngine, SessionContext) {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    (dir, e, SessionContext::default())
}

fn reuse(e: &StorageQueryEngine, s: &mut SessionContext) {
    for sql in [
        "CREATE TABLE t(id INT,v INT)",
        "ALTER TABLE t DROP v",
        "ALTER TABLE t ADD v VARCHAR(8)",
        "INSERT INTO t VALUES(1,'0007'),(2,'0100'),(3,'0020'),(4,NULL)",
    ] {
        run(e, s, sql);
    }
}

#[test]
fn zone_uses_live_id_across_reopen() {
    let (dir, e, mut s) = setup();
    for sql in [
        "CREATE TABLE z(id INT,v INT)",
        "INSERT INTO z VALUES(1,100)",
        "ALTER TABLE z DROP v",
        "ALTER TABLE z ADD v INT DEFAULT 7",
        "INSERT INTO z VALUES(2,7),(3,NULL)",
        "ANALYZE TABLE z",
    ] {
        run(&e, &mut s, sql);
    }
    let verify = |e: &StorageQueryEngine| {
        let mut s = SessionContext::default();
        for pred in [
            "v=7",
            "v IN (7,9)",
            "v BETWEEN 6 AND 8",
            "v IS NULL",
            "v IS NOT NULL",
        ] {
            let scan = run(
                e,
                &mut s,
                &format!("SELECT /*+ NO_ZONE_MAP(z) */ id FROM z WHERE {pred} ORDER BY id"),
            );
            assert!(!scan.is_empty());
            assert_eq!(
                run(
                    e,
                    &mut s,
                    &format!("SELECT id FROM z WHERE {pred} ORDER BY id")
                ),
                scan,
                "{pred}"
            );
        }
    };
    verify(&e);
    drop(s);
    drop(e);
    verify(&open_strict_test_engine(dir.path()));
}

#[test]
fn ctas_uses_live_type_and_default_expression() {
    let (_dir, e, mut s) = setup();
    reuse(&e, &mut s);
    for sql in [
        "CREATE TABLE c AS SELECT v FROM t",
        "CREATE TEMPORARY TABLE ct AS SELECT v FROM t",
        "CREATE TABLE empty AS SELECT id FROM t WHERE v='abc'",
    ] {
        run(&e, &mut s, sql);
    }
    for t in ["c", "ct"] {
        assert_eq!(
            run(&e, &mut s, &format!("SELECT v FROM {t} ORDER BY v")),
            run(&e, &mut s, "SELECT v FROM t ORDER BY v")
        );
    }
    run(&e, &mut s, "CREATE TABLE exp(a INT,b INT DEFAULT(a+1))");
    run(&e, &mut s, "CREATE TABLE ec AS SELECT a,b FROM exp");
    run(&e, &mut s, "INSERT INTO ec(a) VALUES(5)");
    assert_eq!(
        run(&e, &mut s, "SELECT b FROM ec"),
        vec![vec![Value::Int(6)]]
    );
}

#[test]
fn primary_key_does_not_bind_dropped_column() {
    let (dir, e, mut s) = setup();
    for sql in [
        "CREATE TEMPORARY TABLE t(id INT,v INT)",
        "ALTER TABLE t DROP v",
        "ALTER TABLE t ADD v VARCHAR(8)",
        "INSERT INTO t VALUES(1,NULL)",
    ] {
        run(&e, &mut s, sql);
    }
    reject(&e, &mut s, "ALTER TABLE t ADD PRIMARY KEY(v,id)", 1138);
    for sql in [
        "UPDATE t SET v='a'",
        "ALTER TABLE t ADD PRIMARY KEY(v,id)",
        "CREATE TABLE p LIKE t",
    ] {
        run(&e, &mut s, sql);
    }
    for name in ["t", "p"] {
        reject(
            &e,
            &mut s,
            &format!("INSERT INTO {name} VALUES(2,NULL)"),
            1048,
        );
    }
    drop(s);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    reject(
        &e,
        &mut SessionContext::default(),
        "INSERT INTO p VALUES(2,NULL)",
        1048,
    );
}

#[test]
fn range_and_list_bounds_use_live_type() {
    let range = "RANGE COLUMNS(v) (PARTITION p0 VALUES LESS THAN ('0010'), \
                 PARTITION p1 VALUES LESS THAN (MAXVALUE))";
    let list = "LIST COLUMNS(v) (PARTITION p0 VALUES IN ('0007'), \
                PARTITION p1 VALUES IN ('0100','0020'))";
    for clause in [range, list] {
        let (_dir, e, mut s) = setup();
        reuse(&e, &mut s);
        run(&e, &mut s, "DELETE FROM t WHERE id=4");
        run(&e, &mut s, &format!("ALTER TABLE t PARTITION BY {clause}"));
        assert_eq!(
            run(&e, &mut s, "SELECT id FROM t PARTITION(p0)"),
            vec![vec![Value::Int(1)]]
        );
        assert_eq!(
            run(&e, &mut s, "SELECT id FROM t WHERE v='0007'"),
            vec![vec![Value::Int(1)]]
        );
        assert_eq!(
            run(&e, &mut s, "CHECK TABLE t EXTENDED")[0][3],
            Value::String("OK".into())
        );
    }
}

#[test]
fn index_encodings_follow_column_identity() {
    let (_dir, e, mut s) = setup();
    reuse(&e, &mut s);
    run(&e, &mut s, "CREATE INDEX ix ON t(v)");
    assert_eq!(
        run(
            &e,
            &mut s,
            "SELECT COUNT(DISTINCT v) FROM t FORCE INDEX(ix)"
        ),
        run(
            &e,
            &mut s,
            "SELECT COUNT(DISTINCT v) FROM t IGNORE INDEX(ix)"
        )
    );
    for sql in [
        "CREATE TABLE vecs(id INT,v INT,w VECTOR(3) NOT NULL)",
        "ALTER TABLE vecs DROP v",
        "ALTER TABLE vecs RENAME COLUMN w TO v",
        "CREATE INDEX vx ON vecs(v) USING HNSW",
    ] {
        run(&e, &mut s, sql);
    }
}

#[test]
fn implicit_commit_precedes_ddl_execution_errors_and_log_truncation() {
    let (_dir, e, mut s) = setup();
    let mut other = SessionContext::default();
    other.connection_id = s.connection_id + 1;
    run(&e, &mut s, "CREATE TABLE t(i INT)");
    for (i, (sql, code)) in [
        ("ALTER TABLE t ADD n INT, ALGORITHM=INSTANT,LOCK=NONE", 1221),
        ("CREATE INDEX ix ON t(i) ALGORITHM=INSTANT", 1846),
        (
            "TRUNCATE TABLE performance_schema.events_statements_history",
            0,
        ),
        ("TRUNCATE TABLE mysql.general_log", 0),
        ("TRUNCATE TABLE mysql.slow_log", 0),
    ]
    .into_iter()
    .enumerate()
    {
        run(&e, &mut s, "BEGIN");
        run(&e, &mut s, &format!("INSERT INTO t VALUES({i})"));
        if code == 0 {
            run(&e, &mut s, sql);
        } else {
            reject(&e, &mut s, sql, code);
        }
        assert_eq!(run(&e, &mut other, "SELECT i FROM t").len(), i + 1, "{sql}");
        run(&e, &mut s, "ROLLBACK");
    }
}

#[test]
fn explain_and_execution_share_static_checks() {
    let (_dir, e, mut s) = setup();
    run(&e, &mut s, "CREATE TABLE t(id INT NOT NULL,body TEXT)");
    for (action, code) in [
        ("ADD INDEX i(id) GLOBAL", 1235),
        ("ORDER BY missing", 1054),
        (
            "ADD COLUMN body INT, PARTITION BY HASH(id) PARTITIONS 2",
            1060,
        ),
    ] {
        for prefix in ["EXPLAIN ", ""] {
            reject(&e, &mut s, &format!("{prefix}ALTER TABLE t {action}"), code);
        }
    }
    let sql = "ALTER TABLE t ADD PRIMARY KEY(id), ADD FULLTEXT INDEX f(body), LOCK=NONE";
    run(&e, &mut s, &format!("EXPLAIN {sql}"));
    run(&e, &mut s, sql);
    reject(&e, &mut s, "INSERT INTO t VALUES(NULL,'x')", 1048);
}

#[test]
fn skipped_create_resolves_relations_without_executing_the_query() {
    let (_dir, e, mut s) = setup();
    for kind in ["TABLE", "TEMPORARY TABLE"] {
        run(&e, &mut s, &format!("CREATE {kind} dst(i INT)"));
        let create = format!("CREATE {kind} IF NOT EXISTS dst");
        for source in [
            "LIKE missing",
            "AS SELECT * FROM missing",
            "AS SELECT * FROM (SELECT * FROM missing) d",
        ] {
            reject(&e, &mut s, &format!("{create} {source}"), 1146);
        }
        run(&e, &mut s, "SET @v=0");
        run(&e, &mut s, &format!("{create} AS SELECT @v:=1 AS x"));
        assert_eq!(run(&e, &mut s, "SELECT @v"), vec![vec![Value::Int(0)]]);
        run(
            &e,
            &mut s,
            &format!("{create} AS WITH c AS (SELECT 1 AS i) SELECT * FROM c"),
        );
        assert!(run(&e, &mut s, "SELECT i FROM dst").is_empty());
    }
}

#[test]
fn temporary_algorithms_identity_and_key_retirement() {
    let (_dir, e, mut s) = setup();
    run(&e, &mut s, "CREATE TABLE t(id INT)");
    run(&e, &mut s, "INSERT INTO t VALUES(7)");
    run(&e, &mut s, "BEGIN");
    run(
        &e,
        &mut s,
        "CREATE TEMPORARY TABLE t(id INT) ON COMMIT DROP",
    );
    let err = e
        .execute_with_session(&mut s, "TRUNCATE TABLE t")
        .unwrap_err();
    assert_eq!(err.code(), 1146);
    assert!(!err.message().contains("__wb_temp"));
    assert_eq!(
        run(&e, &mut s, "SELECT id FROM t"),
        vec![vec![Value::Int(7)]]
    );
    run(
        &e,
        &mut s,
        "CREATE TEMPORARY TABLE t(id INT AUTO_INCREMENT PRIMARY KEY,n INT)",
    );
    for sql in [
        "CREATE INDEX ix ON t(n) LOCK=NONE",
        "ALTER TABLE t ADD INDEX ix(n), LOCK=NONE",
        "EXPLAIN ALTER TABLE t ADD COLUMN k INT, ALGORITHM=COPY",
        "ALTER TABLE t ADD COLUMN k INT, ALGORITHM=COPY",
    ] {
        reject(&e, &mut s, sql, 1846);
    }
    reject(&e, &mut s, "ALTER TABLE t ADD PRIMARY KEY(n)", 1068);
    reject(&e, &mut s, "ALTER TABLE t DROP PRIMARY KEY", 1075);
    run(&e, &mut s, "ALTER TABLE t ADD KEY ix(id)");
    run(&e, &mut s, "ALTER TABLE t DROP PRIMARY KEY");
    reject(&e, &mut s, "ALTER TABLE t DROP PRIMARY KEY", 1091);
    reject(&e, &mut s, "ALTER TABLE t DROP INDEX ix", 1075);
    run(&e, &mut s, "INSERT INTO t(n) VALUES (7),(8)");
    assert_eq!(
        run(&e, &mut s, "SELECT id FROM t ORDER BY id"),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
}

#[test]
fn temporary_rename_and_rebuild_preserve_dependencies_and_atomicity() {
    let (_dir, e, mut s) = setup();
    for sql in [
        "CREATE TEMPORARY TABLE t(a INT,b INT AS (a+1) STORED,CHECK (a>0), KEY ix(a))",
        "INSERT INTO t(a) VALUES(1)",
        "ALTER TABLE t RENAME COLUMN a TO c",
        "ALTER TABLE t ENGINE=InnoDB",
        "ALTER TABLE t FORCE",
        "INSERT INTO t(c) VALUES(2)",
    ] {
        run(&e, &mut s, sql);
    }
    reject(&e, &mut s, "ALTER TABLE t RENAME COLUMN c TO b", 1060);
    reject(&e, &mut s, "INSERT INTO t(c) VALUES(-1)", 3819);
    assert_eq!(
        run(
            &e,
            &mut s,
            "SELECT b FROM t FORCE INDEX(ix) WHERE c>0 ORDER BY b"
        ),
        vec![vec![Value::Int(2)], vec![Value::Int(3)]]
    );
    run(
        &e,
        &mut s,
        "CREATE TEMPORARY TABLE u(s VARCHAR(12) COLLATE utf8mb4_bin UNIQUE)",
    );
    run(&e, &mut s, "INSERT INTO u VALUES('a'),('A')");
    let convert = "ALTER TABLE u CONVERT TO CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci";
    reject(&e, &mut s, convert, 1062);
    assert_eq!(
        run(&e, &mut s, "SELECT s FROM u WHERE s='a'"),
        vec![vec![Value::String("a".into())]]
    );
    run(&e, &mut s, "DELETE FROM u WHERE s='A'");
    run(&e, &mut s, convert);
    reject(&e, &mut s, "INSERT INTO u VALUES('A')", 1062);
}

#[test]
fn index_names_and_invisible_primary_roundtrip() {
    let (dir, e, mut s) = setup();
    let long = "列".repeat(64);
    for kind in ["TABLE", "TEMPORARY TABLE"] {
        run(&e,&mut s,&format!("CREATE {kind} t(id INT PRIMARY KEY INVISIBLE, a INT, b INT, `{long}` INT, KEY(a), KEY a(b), KEY(`{long}`))"));
        run(
            &e,
            &mut s,
            &format!("ALTER TABLE t ADD KEY (`{long}`), ADD KEY ((a+1))"),
        );
        let rows = run(&e, &mut s, "SHOW CREATE TABLE t");
        let Value::String(create) = &rows[0][1] else {
            panic!()
        };
        for key in [
            "a_2".to_string(),
            format!("{}_2", "列".repeat(61)),
            "functional_index".to_string(),
        ] {
            assert!(create.contains(&format!("`{key}`")), "{create}");
        }
        run(&e, &mut s, &create.replacen("`t`", "`copy_t`", 1));
        run(&e, &mut s, "INSERT INTO copy_t(id,a) VALUES(1,2)");
        assert_eq!(run(&e, &mut s, "SELECT * FROM copy_t")[0].len(), 3);
        reject(&e, &mut s, "INSERT INTO copy_t(id) VALUES(1)", 1062);
    }
    drop(s);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    assert_eq!(
        run(&e, &mut SessionContext::default(), "SELECT id FROM copy_t"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn numeric_options_and_like_warnings_follow_effective_definition() {
    let (_dir, e, mut s) = setup();
    run(
        &e,
        &mut s,
        "CREATE TABLE t(i INT, v INT ZEROFILL) STATS_SAMPLE_PAGES=1",
    );
    for option in [
        "STATS_SAMPLE_PAGES=0",
        "STATS_SAMPLE_PAGES=65536",
        "KEY_BLOCK_SIZE=5",
    ] {
        let code = if option.starts_with("KEY") {
            1031
        } else {
            1064
        };
        reject(
            &e,
            &mut s,
            &format!("CREATE TABLE bad(i INT) {option}"),
            code,
        );
        reject(&e, &mut s, &format!("ALTER TABLE t {option}"), code);
    }
    for sql in [
        "ALTER TABLE t STATS_SAMPLE_PAGES=65535",
        "ALTER TABLE t STATS_SAMPLE_PAGES=DEFAULT",
        "ALTER TABLE t DROP v",
        "CREATE TABLE copy_t LIKE t",
    ] {
        run(&e, &mut s, sql);
    }
    assert!(run(&e, &mut s, "SHOW WARNINGS").is_empty());
}

#[test]
fn extended_check_detects_legacy_definition_mismatches_without_repair() {
    use crate::storage::partitioning::{PartitionBounds, PartitionLiteral};
    let (_dir, e, mut s) = setup();
    run(&e,&mut s,"CREATE TABLE t(v VARCHAR(8) PRIMARY KEY) PARTITION BY RANGE COLUMNS(v) (PARTITION p0 VALUES LESS THAN ('0010'),PARTITION p1 VALUES LESS THAN (MAXVALUE))");
    let db = e.database();
    let table = db.table("test.t").unwrap();
    let check = |candidate: &crate::storage::TableSchema, expected: &str| {
        let errors = db.check_table_index_integrity(candidate, true);
        assert!(
            errors.iter().any(|err| err.contains(expected)),
            "{errors:?}"
        );
    };
    let mut candidate = table.as_ref().clone();
    candidate.columns[0].nullable = true;
    check(&candidate, "PRIMARY KEY column 'v' is nullable");
    candidate.columns[0].nullable = false;
    let part = &mut candidate.partitioning.as_mut().unwrap().partitions[0];
    part.bounds = PartitionBounds::RangeLessThan(vec![PartitionLiteral::Value(Value::Int(10))]);
    check(&candidate, "partition 'p0' bound type");
    assert_eq!(
        run(&e, &mut s, "CHECK TABLE t EXTENDED")[0][3],
        Value::String("OK".into())
    );
}

#[test]
fn mixed_build_validates_unique_keys_and_publishes_all_or_none() {
    let (_dir, e, mut s) = setup();
    run(
        &e,
        &mut s,
        "CREATE TABLE t(id INT NOT NULL,n INT,body TEXT)",
    );
    run(
        &e,
        &mut s,
        "INSERT INTO t VALUES(1,3,'first word'),(2,3,'second word')",
    );
    let sql="ALTER TABLE t ADD PRIMARY KEY(id),ADD UNIQUE KEY un(n),ADD FULLTEXT KEY ft(body),LOCK=NONE";
    reject(&e, &mut s, sql, 1062);
    assert!(run(&e, &mut s, "SHOW INDEX FROM t").is_empty());
    run(&e, &mut s, "UPDATE t SET n=4 WHERE id=2");
    run(&e, &mut s, sql);
    assert_eq!(
        run(&e, &mut s, "SELECT id FROM t FORCE INDEX(un) WHERE n=4"),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        run(
            &e,
            &mut s,
            "SELECT id FROM t WHERE MATCH(body) AGAINST ('first')"
        ),
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        run(&e, &mut s, "CHECK TABLE t EXTENDED")[0][3],
        Value::String("OK".into())
    );
}

#[test]
fn extended_preview_is_read_only_and_job_counters_are_queryable() {
    let (_dir, e, mut s) = setup();
    run(
        &e,
        &mut s,
        "CREATE TABLE t(a INT,b INT) PARTITION BY HASH(a) PARTITIONS 2",
    );
    run(&e, &mut s, "BEGIN");
    run(&e, &mut s, "INSERT INTO t VALUES(1,1)");
    let sql = "ALTER TABLE t ADD INDEX ix(b),LOCK=NONE";
    let plain = run(&e, &mut s, &format!("EXPLAIN {sql}"));
    let json = run(&e, &mut s, &format!("EXPLAIN FORMAT=JSON {sql}"));
    assert_eq!(plain[0].len(), 9);
    assert_eq!(json[0].len(), 1);
    let v: serde_json::Value = serde_json::from_str(&json[0][0].to_display_string()).unwrap();
    assert_eq!(v["algorithm"], plain[0][2].to_display_string());
    assert_eq!(v["source_leaves"], 2);
    assert_eq!(v["affected_source_leaves"], 2);
    let subset = run(
        &e,
        &mut s,
        "EXPLAIN FORMAT=JSON ALTER TABLE t TRUNCATE PARTITION p0",
    );
    let subset: serde_json::Value =
        serde_json::from_str(&subset[0][0].to_display_string()).unwrap();
    assert_eq!(subset["affected_source_leaves"], 1);
    assert_eq!(v["add_indexes"][0], "ix");
    assert!(v["temporary_space_bytes"].is_null());
    run(&e, &mut s, "ROLLBACK");
    assert!(run(&e, &mut s, "SELECT * FROM t").is_empty());
    let jobs="SELECT CAPTURE_SPILL_BYTES, REPLAY_US, BARRIER_WAIT_US, CATCH_UP_PASSES FROM information_schema.WB_DDL_JOBS WHERE table_name='t'";
    assert!(run(&e, &mut s, jobs).is_empty());
    run(&e, &mut s, sql);
    let history = run(&e, &mut s, jobs);
    assert!(
        history.iter().any(|r| matches!(r[3],Value::Int(n) if n>0)),
        "{history:?}"
    );
}

#[test]
fn global_ctas_validates_across_leaves_and_reopens() {
    let (dir, e, mut s) = setup();
    for sql in ["CREATE TABLE src(p INT,k INT)","INSERT INTO src VALUES(1,11),(2,12)",
        "CREATE TABLE dst (UNIQUE KEY uk(k) GLOBAL) PARTITION BY HASH(p) PARTITIONS 2 AS SELECT * FROM src",
        "INSERT INTO src VALUES (2,11)"] {run(&e,&mut s,sql);}
    reject(&e,&mut s,"CREATE TABLE bad (p INT,k INT,UNIQUE KEY uk(k) GLOBAL) PARTITION BY HASH(p) PARTITIONS 2 AS SELECT * FROM src",1062);
    reject(&e, &mut s, "SELECT * FROM bad", 1146);
    reject(&e, &mut s, "INSERT INTO dst VALUES(2,11)", 1062);
    drop(s);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut s = SessionContext::default();
    assert_eq!(
        run(&e, &mut s, "SELECT p FROM dst FORCE INDEX(uk) WHERE k=11"),
        vec![vec![Value::Int(1)]]
    );
    reject(&e, &mut s, "INSERT INTO dst VALUES(1,12)", 1062);
    reject(&e, &mut s, "SELECT * FROM bad", 1146);
    assert_eq!(
        run(&e, &mut s, "CHECK TABLE dst EXTENDED")[0][3],
        Value::String("OK".into())
    );
}

#[test]
fn unique_payload_and_array_enforce_every_logical_key() {
    let (dir, e, mut s) = setup();
    for sql in [
        "CREATE TABLE t(id INT PRIMARY KEY,k INT, v INT, a JSON, UNIQUE KEY uk(k) INCLUDE(v), UNIQUE KEY ua((CAST(a AS UNSIGNED ARRAY))))",
        "INSERT INTO t VALUES (1,10,NULL,'[1,2,2]'),(2,20,4,'[4,5]'),(3,NULL,2,'[]'),(4,NULL,2,NULL)",
        "UPDATE t SET v=99 WHERE id=1",
    ] {run(&e,&mut s,sql);}
    for sql in [
        "INSERT INTO t VALUES(5,10,5,'[]')",
        "INSERT INTO t VALUES(5,NULL,5,'[6,2]')",
        "INSERT INTO t VALUES(5,30,5,'[6,8]'),(6,40,7,'[10,8]')",
        "INSERT INTO t VALUES(5,30,NULL,'[]'),(6,30,7,NULL)",
        "UPDATE t SET a='[4,2]' WHERE id=2",
        "UPDATE t SET k=10 WHERE id=2",
        "UPDATE t SET a='[7,8]' WHERE id IN (1,2)",
    ] {
        reject(&e, &mut s, sql, 1062);
    }
    run(
        &e,
        &mut s,
        "INSERT INTO t VALUES(5,10,7,'[]') ON DUPLICATE KEY UPDATE v=42",
    );
    run(
        &e,
        &mut s,
        "INSERT INTO t VALUES(6,31,1,'[9,5]') ON DUPLICATE KEY UPDATE v=43",
    );
    assert_eq!(
        run(&e, &mut s, "SELECT v FROM t FORCE INDEX(uk) WHERE k=10"),
        vec![vec![Value::Int(42)]]
    );
    assert_eq!(
        run(&e, &mut s, "SELECT v FROM t WHERE k=20"),
        vec![vec![Value::Int(43)]]
    );
    run(&e, &mut s, "BEGIN");
    run(&e, &mut s, "UPDATE t SET a='[2,7]' WHERE id=1");
    run(&e, &mut s, "INSERT INTO t VALUES(5,31,5,'[1]')");
    run(&e, &mut s, "ROLLBACK");
    reject(&e, &mut s, "INSERT INTO t VALUES(5,31,5,'[1]')", 1062);
    drop(s);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut s = SessionContext::default();
    reject(&e, &mut s, "INSERT INTO t VALUES(5,20,5,'[11]')", 1062);
    reject(&e, &mut s, "INSERT INTO t VALUES(5,31,5,'[10,2]')", 1062);
    assert_eq!(
        run(&e, &mut s, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Int(4)]]
    );
    assert_eq!(
        run(&e, &mut s, "CHECK TABLE t EXTENDED")[0][3],
        Value::String("OK".into())
    );
}

#[test]
fn unique_build_rejects_existing_payload_and_element_conflicts() {
    for kind in ["TABLE", "TEMPORARY TABLE"] {
        let (_dir, e, mut s) = setup();
        run(
            &e,
            &mut s,
            &format!("CREATE {kind} t(id INT PRIMARY KEY,k INT,v INT,a JSON)"),
        );
        run(
            &e,
            &mut s,
            "INSERT INTO t VALUES(1,3,NULL,'[4,5]'),(2,3,2,'[6,5]')",
        );
        let indexes = [
            "CREATE UNIQUE INDEX uk ON t(k) INCLUDE(v)",
            "ALTER TABLE t ADD UNIQUE INDEX ua((CAST(a AS UNSIGNED ARRAY)))",
        ];
        for sql in indexes {
            reject(&e, &mut s, sql, 1062);
        }
        run(&e, &mut s, "DELETE FROM t WHERE id=2");
        for sql in indexes {
            run(&e, &mut s, sql);
        }
        reject(&e, &mut s, "INSERT INTO t VALUES(2,3,10,'[]')", 1062);
        reject(&e, &mut s, "INSERT INTO t VALUES(2,7,10,'[6,5]')", 1062);
    }
}

#[test]
fn temporary_copy_chunks_reject_late_duplicates_and_restore_after_compound_failure() {
    let (_dir, e, mut s) = setup();
    run(&e,&mut s,"CREATE TEMPORARY TABLE t(id INT AUTO_INCREMENT PRIMARY KEY,k VARCHAR(16) COLLATE utf8mb4_bin UNIQUE, v TEXT)");
    for start in (0..1200).step_by(100) {
        let rows = (start..start + 100)
            .map(|i| format!("('a{i}',REPEAT('b',256))"))
            .collect::<Vec<_>>()
            .join(",");
        run(&e, &mut s, &format!("INSERT INTO t(k,v) VALUES {rows}"));
    }
    run(&e, &mut s, "INSERT INTO t(k) VALUES('A0')");
    let convert = "ALTER TABLE t CONVERT TO CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci";
    reject(&e, &mut s, convert, 1062);
    assert_eq!(
        run(&e, &mut s, "SELECT id FROM t WHERE k='A0'"),
        vec![vec![Value::Int(1201)]]
    );
    run(&e, &mut s, "DELETE FROM t WHERE k='A0'");
    run(&e, &mut s, convert);
    run(&e, &mut s, "ALTER TABLE t FORCE");
    reject(
        &e,
        &mut s,
        "ALTER TABLE t MODIFY v LONGTEXT, ADD UNIQUE KEY dup(v(3))",
        1062,
    );
    run(&e, &mut s, "INSERT INTO t(k) VALUES('new')");
    assert_eq!(
        run(&e, &mut s, "SELECT id FROM t WHERE k='new'"),
        vec![vec![Value::Int(1202)]]
    );
    assert_eq!(
        run(&e, &mut s, "SELECT COUNT(*) FROM t WHERE LENGTH(v)=256"),
        vec![vec![Value::Int(1200)]]
    );
}

#[test]
fn online_unique_payload_drains_oversized_spilled_tail_before_admission() {
    use crate::storage::online_index_cutover_test_hook;
    let (dir, engine, mut s) = setup();
    let e = std::sync::Arc::new(engine);
    run(&e, &mut s, "CREATE TABLE t(id INT PRIMARY KEY,k INT,v INT)");
    let writer = e.clone();
    online_index_cutover_test_hook::BEFORE_BARRIER.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            std::thread::spawn(move || {
                writer
                    .database()
                    .set_online_index_log_limit_for_test("test.t", 4096);
                for start in (0..4500).step_by(500) {
                    let values = (start..start + 500)
                        .map(|i| format!("({i},{i},NULL)"))
                        .collect::<Vec<_>>()
                        .join(",");
                    writer
                        .execute(&format!("INSERT INTO t VALUES {values}"))
                        .unwrap();
                }
            })
            .join()
            .unwrap();
        }));
    });
    run(
        &e,
        &mut s,
        "ALTER TABLE t ADD UNIQUE KEY uk(k) INCLUDE(v), LOCK=NONE",
    );
    let stats=run(&e,&mut s,"SELECT captured_entries,replayed_rows,capture_spill_bytes,catch_up_passes,cutover_retries FROM information_schema.wb_ddl_jobs WHERE table_name='t'");
    assert!(stats.iter().any(|r| matches!(r.as_slice(),[Value::Int(4500),Value::Int(4500),Value::Int(spill),Value::Int(passes),Value::Int(0)] if *spill>0 && *passes>=3)), "{stats:?}");
    reject(&e, &mut s, "INSERT INTO t VALUES(5000,4499,1)", 1062);
    drop(e);
    let reopened = open_strict_test_engine(dir.path());
    assert_eq!(
        run(
            &reopened,
            &mut SessionContext::default(),
            "SELECT id FROM t FORCE INDEX(uk) WHERE k=4499"
        ),
        vec![vec![Value::Int(4499)]]
    );
}

#[test]
fn temporary_copy_quota_charges_both_generations_and_one_table_slot() {
    for (limit, success) in [(32768, false), (65536, true)] {
        let (_dir, e, mut s) = setup();
        // Committed undo owns its reservation until purge, independently
        // of the lifetime of the physical file and session table slot.
        e.database().set_undo_retention_ms(0).unwrap();
        let purge = || {
            for _ in 0..4 {
                e.database().purge_obsolete_undo();
            }
        };
        s.temp_quota = std::sync::Arc::new(crate::storage::temp_quota::SessionTempQuota::new(
            1, limit, 1048576,
        ));
        run(&e, &mut s, "CREATE TEMPORARY TABLE t(n INT)");
        run(&e, &mut s, "INSERT INTO t VALUES(42)");
        purge();
        let before = s.temp_quota.usage();
        assert_eq!(before.1, 32768);
        for _ in 0..2 {
            if success {
                run(&e, &mut s, "ALTER TABLE t FORCE");
            } else {
                reject(&e, &mut s, "ALTER TABLE t FORCE", 1114);
            }
            purge();
            assert_eq!(s.temp_quota.usage(), before);
            assert_eq!(
                run(&e, &mut s, "SELECT n FROM t"),
                vec![vec![Value::Int(42)]]
            );
        }
        run(&e, &mut s, "DROP TEMPORARY TABLE t");
        let (tables, storage, _) = s.temp_quota.usage();
        assert_eq!((tables, storage), (0, 0));
        purge();
        assert_eq!(s.temp_quota.usage(), (0, 0, 0));
    }
}

#[test]
fn load_data_unique_payload_and_array_reject_late_conflict_atomically() {
    for (key, extra) in [
        ("UNIQUE KEY uk(k) INCLUDE(v)", "5000\t2\t999\t[5000]\n"),
        (
            "UNIQUE KEY uk((CAST(a AS UNSIGNED ARRAY)))",
            "5000\t5000\t99\t[5000,2]\n",
        ),
    ] {
        let (dir, e, mut s) = setup();
        run(
            &e,
            &mut s,
            &format!("CREATE TABLE t(id INT PRIMARY KEY,k INT,v INT,a JSON,{key})"),
        );
        let path = dir.path().join("load.tsv");
        let rows = (0..5000)
            .map(|i| format!("{i}\t{i}\t{i}\t[{i}]\n"))
            .collect::<String>();
        let sql=format!("LOAD DATA /*+ PARALLEL(2) */ INFILE '{}' INTO TABLE t FIELDS TERMINATED BY '\\t' LINES TERMINATED BY '\\n'",crate::util::file::sql_path(&path));
        std::fs::write(&path, format!("{rows}{extra}")).unwrap();
        reject(&e, &mut s, &sql, 1062);
        assert_eq!(
            run(&e, &mut s, "SELECT COUNT(*) FROM t"),
            vec![vec![Value::Int(0)]]
        );
        std::fs::write(&path, rows).unwrap();
        run(&e, &mut s, &sql);
        assert_eq!(
            run(&e, &mut s, "SELECT COUNT(*) FROM t"),
            vec![vec![Value::Int(5000)]]
        );
        assert_eq!(
            run(&e, &mut s, "CHECK TABLE t EXTENDED")[0][3],
            Value::String("OK".into())
        );
    }
}
