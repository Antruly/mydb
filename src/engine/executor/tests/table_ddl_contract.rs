use super::support::{query_rows, result_rows};
use super::*;

#[test]
fn table_ddl_drop_modifiers_cannot_remove_persistent_objects() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    e.execute("CREATE TABLE t(id INT PRIMARY KEY, a INT, KEY ix(a))")
        .unwrap();
    e.execute("INSERT INTO t VALUES(1,2)").unwrap();
    for sql in [
        "DROP TABLE t ON unknown_name",
        "DROP TABLE t PURGE",
        "DROP TEMPORARY INDEX ix ON t",
        "CREATE INDEX newix ON t(a) LOCK=NONE LOCK=EXCLUSIVE",
        "CREATE INDEX newix ON t(a) ALGORITHM=INSTANT ALGORITHM=INPLACE",
        "ALTER TABLE t COMMENT='bad' AS SELECT * FROM absent",
        "ALTER TABLE t ORDER BY a GARBAGE",
    ] {
        assert!(e.execute(sql).is_err(), "{sql}");
        let t = e.database().table("test.t").unwrap();
        assert_eq!(t.indexes.len(), 2);
        assert!(t.comment.is_empty());
        assert_eq!(query_rows(&e, "SELECT a FROM t"), vec![vec![Value::Int(2)]]);
    }
    for suffix in [
        "AS SELECT 1",
        "ENGINE=bogus",
        "PARTITION BY HASH(id) PARTITIONS 2",
        "COMMENT='ignored'",
        "TABLESPACE ts",
        "PCTFREE=10",
    ] {
        let sql = format!("CREATE TABLE bad LIKE t {suffix}");
        assert!(e.execute(&sql).is_err(), "{sql}");
        assert!(e.database().table("test.bad").is_err());
    }
    e.execute("ALTER TABLE t RENAME KEY ix TO ix2").unwrap();
    e.execute("DROP INDEX ix2 ON t").unwrap();
}

#[test]
fn table_ddl_ordered_copy_preserves_add_default_and_intermediate_errors() {
    let dir = tempfile::tempdir().unwrap();
    let expected = vec![
        vec![Value::Int(2)],
        vec![Value::Int(6)],
        vec![Value::Int(88)],
    ];
    {
        let e = open_strict_test_engine(dir.path());
        for (n, tail) in [
            "LOCK=NONE",
            "LOCK=EXCLUSIVE",
            "ADD INDEX ix(b), ALGORITHM=COPY",
        ]
        .iter()
        .enumerate()
        {
            e.execute(&format!("CREATE TABLE t{n}(a INT)")).unwrap();
            e.execute(&format!("INSERT INTO t{n} VALUES(1),(5)"))
                .unwrap();
            e.execute(&format!("ALTER TABLE t{n} ADD b INT NOT NULL DEFAULT(a+1), ALTER COLUMN b SET DEFAULT 88, {tail}")).unwrap();
            e.execute(&format!("INSERT INTO t{n}(a) VALUES(10)"))
                .unwrap();
            assert_eq!(
                query_rows(&e, &format!("SELECT b FROM t{n} ORDER BY a")),
                expected
            );
        }
        e.execute("CREATE TABLE c(a BIGINT)").unwrap();
        e.execute("INSERT INTO c VALUES(200)").unwrap();
        assert_eq!(
            e.execute("ALTER TABLE c MODIFY a TINYINT, MODIFY a BIGINT")
                .unwrap_err()
                .code(),
            1264
        );
        assert_eq!(
            query_rows(&e, "SELECT a FROM c"),
            vec![vec![Value::Int(200)]]
        );
    }
    let e = open_strict_test_engine(dir.path());
    assert_eq!(query_rows(&e, "SELECT b FROM t2 ORDER BY a"), expected);
}

#[test]
fn table_ddl_ctas_validates_declarations_and_final_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for kind in ["", "TEMPORARY"] {
        for (def, code) in [("a INT INVISIBLE", 4028), ("a INT, A CHAR(5)", 1060)] {
            let sql = format!("CREATE {kind} TABLE bad ({def}) AS SELECT 1 AS a");
            assert_eq!(
                e.execute_with_session(&mut s, &sql).unwrap_err().code(),
                code,
                "{sql}"
            );
            assert!(!s.has_temp_table("bad"));
            assert!(e.database().table("test.bad").is_err());
        }
    }
    e.execute("CREATE TABLE good(a INT INVISIBLE) AS SELECT 1 a,2 b")
        .unwrap();
    assert_eq!(
        query_rows(&e, "SELECT * FROM good"),
        vec![vec![Value::Int(2)]]
    );
}

#[test]
fn table_ddl_partial_batch_membership_matches_online() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for lock in ["SHARED", "EXCLUSIVE", "NONE"] {
        e.execute("CREATE TABLE t(a INT,b INT)").unwrap();
        e.execute("INSERT INTO t VALUES(4,1),(4,0),(4,NULL),(NULL,1),(NULL,1)")
            .unwrap();
        e.execute(&format!(
            "ALTER TABLE t ADD UNIQUE KEY uq(a) WHERE b=1, ADD KEY ix(b), LOCK={lock}"
        ))
        .unwrap();
        assert_eq!(
            e.execute("INSERT INTO t VALUES(4,1)").unwrap_err().code(),
            1062
        );
        e.execute("INSERT INTO t VALUES(4,0)").unwrap();
        e.execute("DROP TABLE t").unwrap();
    }
}

#[test]
fn table_ddl_temp_defaults_lifecycle_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let mut run = |q: &str| e.execute_with_session(&mut s, q);
    run("CREATE TEMPORARY TABLE t(i INT)").unwrap();
    run("INSERT INTO t VALUES(1),(5)").unwrap();
    run("ALTER TABLE t ADD c INT NOT NULL DEFAULT (i+1) CHECK(c>0)").unwrap();
    assert_eq!(
        result_rows(run("SELECT c FROM t ORDER BY i").unwrap()),
        vec![vec![Value::Int(2)], vec![Value::Int(6)]]
    );
    assert_eq!(
        run("ALTER TABLE t ALTER COLUMN c SET DEFAULT (c+1)")
            .unwrap_err()
            .code(),
        3767
    );
    assert_eq!(
        run("ALTER TABLE t ALTER COLUMN c SET DEFAULT (missing+1)")
            .unwrap_err()
            .code(),
        1054
    );
    for q in [
        "ALTER TABLE t MODIFY c VARCHAR(10), ALGORITHM=INSTANT",
        "ALTER TABLE t CHANGE c d VARCHAR(10), ALGORITHM=INPLACE",
    ] {
        assert_eq!(run(q).unwrap_err().code(), 1846);
    }
    assert_eq!(
        run("ALTER TABLE t RENAME TO absent_schema.d")
            .unwrap_err()
            .code(),
        1049
    );
    run("CREATE TEMPORARY TABLE life(a INT) ON COMMIT DELETE ROWS").unwrap();
    let ddl = result_rows(run("SHOW CREATE TABLE life").unwrap())[0][1].to_display_string();
    assert!(ddl.contains("ON COMMIT DELETE ROWS"), "{ddl}");
    run("DROP TEMPORARY TABLE life").unwrap();
    run(&ddl).unwrap();
    let keys = (0..64)
        .map(|i| format!("KEY k{i}(b)"))
        .collect::<Vec<_>>()
        .join(",");
    run(&format!(
        "CREATE TEMPORARY TABLE lim(a INT NOT NULL,b INT,{keys})"
    ))
    .unwrap();
    run("ALTER TABLE lim ADD PRIMARY KEY(a)").unwrap();
    assert_eq!(
        run("CREATE INDEX extra ON lim(b)").unwrap_err().code(),
        1069
    );
}

#[test]
fn table_ddl_cross_schema_check_names_and_qualifiers() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    e.execute("CREATE DATABASE otherddl").unwrap();
    e.execute("CREATE TABLE t(i INT, CONSTRAINT ck_x CHECK(t.i>0))")
        .unwrap();
    e.execute("CREATE TABLE otherddl.o(i INT, CONSTRAINT ck_x CHECK(i<0))")
        .unwrap();
    for sql in [
        "RENAME TABLE t TO otherddl.d",
        "ALTER TABLE t ADD j INT, RENAME TO otherddl.d",
    ] {
        assert_eq!(e.execute(sql).unwrap_err().code(), 3822);
        assert!(e.database().table("test.t").is_ok());
    }
    e.execute("RENAME TABLE t TO u").unwrap();
    let ddl = query_rows(&e, "SHOW CREATE TABLE u")[0][1].to_display_string();
    assert!(!ddl.contains("`t`."), "{ddl}");
    assert_eq!(
        e.execute("INSERT INTO u VALUES(-1)").unwrap_err().code(),
        3819
    );
}

#[test]
fn table_ddl_retirement_during_rename_cannot_revive_source() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    e.execute("CREATE TABLE t(id INT PRIMARY KEY)").unwrap();
    e.execute("INSERT INTO t VALUES(7)").unwrap();
    // Run the retirement probe before the ALTER's source descriptor is unpinned.
    let db = Arc::downgrade(e.db_handle());
    e.database().set_catalog_retirement_waker(move || {
        if let Some(db) = db.upgrade() {
            std::thread::spawn(move || db.maintain_catalog_retirements_until(|| false))
                .join()
                .unwrap()
                .unwrap();
        }
    });
    e.execute("ALTER TABLE t ADD c INT DEFAULT 9, RENAME TO new_t")
        .unwrap();
    assert_eq!(e.execute("SELECT * FROM t").unwrap_err().code(), 1146);
    assert_eq!(
        query_rows(&e, "SELECT * FROM new_t"),
        vec![vec![Value::Int(7), Value::Int(9)]]
    );
    e.execute("CREATE TABLE t(k CHAR(3))").unwrap();
    assert_eq!(e.database().catalog_retirement_count_for_test(), 0);
}

#[test]
fn table_ddl_binlog_resolves_temp_like_and_suppresses_local_maintenance() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    crate::binlog::init_global(
        dir.path().into(),
        crate::binlog::BinlogConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = SessionContext::default();
    for q in [
        "CREATE TABLE src(f INT)",
        "CREATE TEMPORARY TABLE src(g VARCHAR(8))",
        "CREATE TABLE dst LIKE src",
        "CHECK TABLE dst NO_WRITE_TO_BINLOG",
        "CHECK TABLE dst LOCAL EXTENDED",
        "CHECK TABLE dst EXTENDED NO_WRITE_TO_BINLOG",
        "REPAIR TABLE dst LOCAL",
        "INSERT INTO dst VALUES ('row')",
        "REPAIR ZONE MAP dst LIMIT 1",
        "REPAIR ZONE MAP dst STATUS",
    ] {
        e.execute_with_session(&mut s, q).unwrap();
    }
    let events = result_rows(
        e.execute_with_session(&mut s, "SHOW BINLOG EVENTS")
            .unwrap(),
    );
    let sql = events
        .iter()
        .map(|row| row.last().unwrap().to_display_string())
        .collect::<Vec<_>>();
    let creates = sql
        .iter()
        .filter(|q| q.contains("CREATE TABLE") && q.contains("dst"))
        .collect::<Vec<_>>();
    assert_eq!(creates.len(), 1, "{sql:?}");
    assert!(
        creates[0].contains("`g` varchar(8)") && !creates[0].contains(" LIKE "),
        "{sql:?}"
    );
    assert!(
        !sql.iter().any(|q| q.contains("CHECK TABLE")
            || q.contains("REPAIR TABLE")
            || q.contains("REPAIR ZONE MAP")),
        "{sql:?}"
    );
}

#[test]
fn table_ddl_optimize_global_keys_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open_strict_test_engine(dir.path());
        e.execute("CREATE TABLE g(id INT NOT NULL AUTO_INCREMENT, k INT, a INT, PRIMARY KEY(id) GLOBAL, UNIQUE KEY uk(a) GLOBAL) PARTITION BY HASH(k) PARTITIONS 3").unwrap();
        e.execute("INSERT INTO g(k,a) VALUES(1,20),(2,30),(0,NULL),(2,NULL)")
            .unwrap();
        let before = e.database().table("test.g").unwrap();
        let status = query_rows(&e, "OPTIMIZE TABLE g");
        assert_eq!(status[0][3].to_display_string(), "OK", "{status:?}");
        let after = e.database().table("test.g").unwrap();
        assert_eq!(before.object_id, after.object_id);
        assert_ne!(before.storage_ids(), after.storage_ids());
        assert_eq!(
            e.execute("INSERT INTO g(k,a) VALUES(0,30)")
                .unwrap_err()
                .code(),
            1062
        );
        e.execute("INSERT INTO g(k,a) VALUES(1,40)").unwrap();
    }
    let e = open_strict_test_engine(dir.path());
    assert_eq!(
        query_rows(&e, "SELECT COUNT(*) FROM g"),
        vec![vec![Value::Int(5)]]
    );
    assert_eq!(
        query_rows(&e, "SELECT k FROM g WHERE a=30"),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        query_rows(&e, "CHECK TABLE g")[0][3].to_display_string(),
        "OK"
    );
}

#[test]
fn table_ddl_journal_version_errors_precede_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    for family in ["truncate", "drop_table", "partition_reorg"] {
        let parent = dir.path().join("ddl").join(family);
        std::fs::create_dir_all(&parent).unwrap();
        let file = parent.join("1.json");
        for value in [
            r#"{"version":"V999","table_id":1}"#,
            r#"{"table_id":1}"#,
            r#"{"version":"V1""#,
        ] {
            std::fs::write(&file, value).unwrap();
            let err = crate::storage::Database::validate_recovery_metadata(dir.path(), false)
                .unwrap_err();
            assert!(err.message().contains("DDL journal"), "{err:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), value);
        }
        std::fs::remove_file(&file).unwrap();
    }
}

#[test]
fn table_ddl_explain_is_read_only_and_describes_actual_algorithm() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_strict_test_engine(dir.path());
    e.execute("CREATE TABLE t(id INT PRIMARY KEY,v INT)")
        .unwrap();
    let mut s = SessionContext::default();
    e.execute_with_session(&mut s, "BEGIN").unwrap();
    e.execute_with_session(&mut s, "INSERT INTO t VALUES(1,2)")
        .unwrap();
    let original = e.database().table("test.t").unwrap();
    for (tail, mode) in [
        ("ADD c INT DEFAULT 3", "INSTANT"),
        ("ADD c INT DEFAULT (v+1), LOCK=NONE", "COPY"),
        ("ADD INDEX kv(v), LOCK=NONE", "INPLACE"),
        ("MODIFY v VARCHAR(20), RENAME TO x", "COPY"),
    ] {
        let q = format!("EXPLAIN ALTER TABLE t {tail}");
        let rows = result_rows(e.execute_with_session(&mut s, &q).unwrap());
        assert_eq!(rows[0][2].to_display_string(), mode, "{q}: {rows:?}");
    }
    for q in [
        "EXPLAIN ANALYZE ALTER TABLE t DROP v",
        "EXPLAIN ALTER TABLE t MODIFY v VARCHAR(20), ALGORITHM=INSTANT",
    ] {
        assert!(e.execute_with_session(&mut s, q).is_err(), "{q}");
    }
    e.execute_with_session(&mut s, "ROLLBACK").unwrap();
    assert_eq!(
        e.database().table("test.t").unwrap().schema_version,
        original.schema_version
    );
    assert!(query_rows(&e, "SELECT * FROM t").is_empty());
    assert!(query_rows(
        &e,
        "SELECT * FROM information_schema.WB_DDL_JOBS WHERE TABLE_NAME='t'"
    )
    .is_empty());
}

#[test]
fn table_ddl_index_metadata_and_rejected_column_references() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE p(id INT PRIMARY KEY)").unwrap();
    assert!(e
        .execute("CREATE TABLE child(id INT REFERENCES p(id))")
        .is_err());
    e.execute("CREATE TABLE t(id INT,a INT,flag INT)").unwrap();
    e.execute("CREATE INDEX k ON t(id) INCLUDE(a,flag) WHERE flag=1")
        .unwrap();
    let row=query_rows(&e,"SELECT PREDICATE_SQL, INCLUDED_COLUMNS_JSON FROM information_schema.WB_INDEXES WHERE TABLE_NAME='t' AND INDEX_NAME='k'");
    assert!(row[0][0].to_display_string().contains("flag"));
    assert_eq!(row[0][1].to_display_string(), r#"["a","flag"]"#);
}

#[test]
fn table_ddl_temp_metadata_needs_no_file_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let mut run = |q: &str| e.execute_with_session(&mut s, q);
    run("CREATE TEMPORARY TABLE t(i INT, v INT, KEY ix(v))").unwrap();
    run("INSERT INTO t VALUES(2,3)").unwrap();
    let previous = super::super::spill_quota::global_limit_bytes();
    super::super::spill_quota::set_global_limit_bytes(1024);
    let result = run("ALTER TABLE t ALTER COLUMN v SET DEFAULT 7, ALTER INDEX ix INVISIBLE");
    super::super::spill_quota::set_global_limit_bytes(previous);
    result.unwrap();
    assert!(run("ALTER TABLE t ALTER COLUMN v SET DEFAULT 8, ALTER COLUMN i SET INVISIBLE, ALTER COLUMN v SET INVISIBLE").is_err());
    run("INSERT INTO t(i) VALUES(3)").unwrap();
    run("ALTER TABLE t ADD n INT AS(i+v) STORED, ALGORITHM=COPY").unwrap();
    assert_eq!(
        result_rows(run("SELECT * FROM t ORDER BY i").unwrap()),
        vec![
            vec![Value::Int(2), Value::Int(3), Value::Int(5)],
            vec![Value::Int(3), Value::Int(7), Value::Int(10)]
        ]
    );
}

#[test]
fn table_ddl_preview_checks_vector_rebuild_target_without_rebuilding() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE t(id INT PRIMARY KEY, v VECTOR(2) NOT NULL)")
        .unwrap();
    e.execute("INSERT INTO t VALUES (1,'[1,2]')").unwrap();
    e.execute("CREATE INDEX vi ON t(v) USING HNSW").unwrap();
    let before = e.database().table("test.t").unwrap();
    let rows = query_rows(&e, "EXPLAIN ALTER TABLE t ALTER INDEX vi REBUILD");
    assert_eq!(rows[0][1].to_display_string(), "INDEX_BUILD");
    assert_eq!(rows[0][2].to_display_string(), "INPLACE");
    assert_eq!(rows[0][4].to_display_string(), "EXCLUSIVE");
    for target in [
        "vi REBUILD PARTITION absent",
        "missing REBUILD",
        "`PRIMARY` REBUILD",
        "vi REBUILD, LOCK=NONE",
    ] {
        let sql = format!("ALTER TABLE t ALTER INDEX {target}");
        let preview = e.execute(&format!("EXPLAIN {sql}")).unwrap_err();
        assert_eq!(preview.code(), e.execute(&sql).unwrap_err().code(), "{sql}");
    }
    assert_eq!(
        e.database().table("test.t").unwrap().schema_version,
        before.schema_version
    );
}
