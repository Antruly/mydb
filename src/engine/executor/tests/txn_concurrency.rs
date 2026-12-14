mod protocol;

use super::*;

fn fixture() -> (tempfile::TempDir, Arc<StorageQueryEngine>) {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let db = Arc::new(engine_with_lock_wait_ms(dir.path(), 100));
    for t in ["ta", "tb"] {
        db.execute(&format!(
            "CREATE TABLE {t}(id INT PRIMARY KEY,v INT,k INT UNIQUE,KEY kv(v))"
        ))
        .unwrap();
        db.execute(&format!(
            "INSERT INTO {t} VALUES(1,10,100),(2,20,200),(3,30,300)"
        ))
        .unwrap();
    }
    (dir, db)
}

fn client(id: u32) -> SessionContext {
    let mut s = short_lock_wait_session();
    s.connection_id = id;
    s
}

fn run(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    match db
        .execute_with_session(s, sql)
        .and_then(QueryResponse::materialize)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        QueryResponse::ResultSet(r) => r.rows,
        _ => vec![],
    }
}

fn reject(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str, code: u16) {
    let err = db
        .execute_with_session(s, sql)
        .and_then(QueryResponse::materialize)
        .unwrap_err();
    assert_eq!(err.code(), code, "{sql}: {err:?}");
}

#[test]
fn materialized_cte_has_one_statement_view() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    for (iso, expected) in [("READ COMMITTED", 11), ("REPEATABLE READ", 10)] {
        for start in ["BEGIN", "START TRANSACTION READ ONLY"] {
            run(&db, &mut b, "UPDATE ta SET v=10 WHERE id=1");
            run(
                &db,
                &mut a,
                &format!("SET SESSION TRANSACTION ISOLATION LEVEL {iso}"),
            );
            run(&db, &mut a, start);
            run(&db, &mut a, "SELECT v FROM tb WHERE id=1");
            run(&db, &mut b, "UPDATE ta SET v=11 WHERE id=1");
            let rows=run(&db,&mut a,"WITH z AS (SELECT id,v FROM ta) SELECT x.v,y.v,t.v FROM z x JOIN z y ON x.id=y.id JOIN ta t ON t.id=x.id WHERE x.id=1");
            assert_eq!(rows, vec![vec![Value::Int(expected); 3]], "{iso} {start}");
            run(&db, &mut a, "ROLLBACK");
        }
    }
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    );
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT * FROM ta");
    run(&db, &mut b, "UPDATE ta SET v=19 WHERE id=1");
    run(&db,&mut a,"WITH z AS (SELECT v FROM ta WHERE id=1 LIMIT 1) UPDATE tb SET v=(SELECT v FROM z) WHERE id=1");
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(19)]]
    );
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(db.db.active_snapshot_count(), 0);
}

#[test]
fn serializable_protects_sources_and_empty_predicates() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    for sql in [
        "WITH z AS (SELECT id,v FROM ta) SELECT x.v FROM z x JOIN z y ON x.id=y.id",
        "INSERT INTO tb VALUES(4,(SELECT v FROM ta WHERE id=1),400)",
        "SELECT id FROM ta WHERE v=999 FOR UPDATE",
        "SELECT id FROM ta WHERE v=999 FOR SHARE",
        "DELETE FROM ta WHERE v=999",
        "UPDATE ta SET v=1 WHERE v=999",
        "SELECT id FROM ta WHERE id=999 FOR UPDATE",
    ] {
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, sql);
        reject(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
            3572,
        );
        run(&db, &mut a, "ROLLBACK");
        run(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
        );
    }
}

#[test]
fn insert_values_holds_source_metadata_until_completion() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "INSERT INTO tb VALUES(4,NULL,400),(5,(SELECT v FROM ta WHERE id=1),500)",
    );
    reject(&db, &mut b, "DROP TABLE ta", 1205);
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "DROP TABLE ta");
}

#[test]
fn locking_subqueries_keep_wait_policy_across_plans() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    for hint in ["", "IGNORE INDEX(PRIMARY)"] {
        let outer = format!("SELECT id FROM tb {hint} WHERE id IN");
        for mode in ["UPDATE", "SHARE"] {
            reject(
                &db,
                &mut a,
                &format!("{outer} (SELECT id FROM ta WHERE id=1 FOR {mode} NOWAIT)"),
                3572,
            );
            assert!(run(
                &db,
                &mut a,
                &format!("{outer} (SELECT id FROM ta WHERE id=1 FOR {mode} SKIP LOCKED)")
            )
            .is_empty());
        }
    }
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn exists_in_dml_checks_locks_before_changing_rows() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE tb SET v=42 WHERE id=1");
    for dml in ["UPDATE tb SET v=0", "DELETE FROM tb"] {
        reject(
            &db,
            &mut a,
            &format!("{dml} WHERE EXISTS(SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT)"),
            3572,
        );
        run(
            &db,
            &mut a,
            &format!("{dml} WHERE EXISTS(SELECT id FROM ta WHERE id=1 FOR UPDATE SKIP LOCKED)"),
        );
    }
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb ORDER BY id"),
        vec![
            vec![Value::Int(42)],
            vec![Value::Int(20)],
            vec![Value::Int(30)]
        ]
    );
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn self_join_page_keeps_physical_rows_across_aliases() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    assert_eq!(run(&db,&mut a,"SELECT x.id,y.id FROM ta x JOIN ta y ON x.id=y.id+1 ORDER BY x.id LIMIT 1 OFFSET 1 FOR UPDATE SKIP LOCKED"),vec![vec![Value::Int(3),Value::Int(2)]]);
    for id in [2, 3] {
        reject(
            &db,
            &mut b,
            &format!("SELECT id FROM ta WHERE id={id} FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(
        &db,
        &mut b,
        "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
    );
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn aggregate_locks_inputs_before_limit() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "UPDATE ta SET v=32 WHERE id=3");
    for expr in ["SUM(v)", "COUNT(*)", "MAX(v)"] {
        for mode in ["UPDATE", "SHARE"] {
            reject(
                &db,
                &mut a,
                &format!("SELECT {expr} FROM ta LIMIT 1 FOR {mode} NOWAIT"),
                3572,
            );
        }
    }
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn capacity_counts_new_resources_across_grant_paths() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    crate::util::env::with_vars(&[("WB_MAX_LOCKS", Some("2"))], || {
        for mode in [
            "FOR UPDATE",
            "FOR SHARE",
            "FOR UPDATE NOWAIT",
            "FOR UPDATE SKIP LOCKED",
        ] {
            run(&db, &mut a, "BEGIN");
            for i in [1, 2, 1] {
                run(
                    &db,
                    &mut a,
                    &format!("SELECT id FROM ta WHERE id={i} {mode}"),
                );
            }
            reject(
                &db,
                &mut a,
                &format!("SELECT id FROM ta WHERE id=3 {mode}"),
                1206,
            );
            run(&db, &mut a, "ROLLBACK");
        }
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, "UPDATE ta SET v=4 WHERE id=1");
        run(&db, &mut a, "UPDATE ta SET v=4 WHERE id=2");
        reject(&db, &mut a, "UPDATE ta SET v=4 WHERE id=3", 1206);
        run(&db, &mut a, "ROLLBACK");
    });
}

#[test]
fn lock_counters_and_unique_reservations_are_distinct() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let before = db.db.storage_status();
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=1 FOR SHARE");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=2 FOR UPDATE NOWAIT");
    let after = db.db.storage_status();
    assert!(after.row_s_lock_acquires > before.row_s_lock_acquires);
    assert!(after.row_x_lock_acquires > before.row_x_lock_acquires);
    assert!(after.lock_upgrades > before.lock_upgrades);
    assert!(after.table_lock_acquires > before.table_lock_acquires);
    run(
        &db,
        &mut a,
        "INSERT INTO ta VALUES(4,NULL,400),(5,NULL,500),(6,NULL,600)",
    );
    let keys: std::collections::HashSet<_> = db
        .db
        .data_lock_snapshot()
        .into_iter()
        .filter(|r| r.index_name.as_deref() == Some("k"))
        .map(|r| r.engine_lock_id)
        .collect();
    assert_eq!(keys.len(), 3);
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn durability_setting_is_read_only() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    reject(
        &db,
        &mut a,
        "SET GLOBAL innodb_flush_log_at_trx_commit=2",
        1238,
    );
}

#[test]
fn queue_page_and_point_join_retain_only_returned_rows() {
    let (_dir, db) = fixture();
    let mut holder = client(11);
    let mut reader = client(12);
    let mut other = client(13);
    run(&db, &mut holder, "CREATE INDEX queue_idx ON ta(v,id)");
    run(&db, &mut holder, "UPDATE ta SET v=7");
    run(&db, &mut holder, "BEGIN");
    run(&db, &mut holder, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut reader, "BEGIN");
    assert_eq!(
        run(
            &db,
            &mut reader,
            "SELECT id FROM ta WHERE v=7 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
        ),
        vec![vec![Value::Int(2)]]
    );
    reject(
        &db,
        &mut other,
        "SELECT id FROM ta WHERE id=2 FOR UPDATE NOWAIT",
        3572,
    );
    run(
        &db,
        &mut other,
        "SELECT id FROM ta WHERE id=3 FOR UPDATE NOWAIT",
    );
    run(&db, &mut holder, "ROLLBACK");
    run(&db, &mut reader, "ROLLBACK");
    run(&db, &mut reader, "BEGIN");
    assert_eq!(
        run(
            &db,
            &mut reader,
            "SELECT x.id FROM ta x JOIN tb y ON x.id=y.id WHERE x.id=1 FOR UPDATE"
        ),
        vec![vec![Value::Int(1)]]
    );
    for t in ["ta", "tb"] {
        reject(
            &db,
            &mut other,
            &format!("SELECT id FROM {t} WHERE id=1 FOR UPDATE NOWAIT"),
            3572,
        );
        run(
            &db,
            &mut other,
            &format!("SELECT id FROM {t} WHERE id=2 FOR UPDATE NOWAIT"),
        );
    }
    run(&db, &mut reader, "ROLLBACK");
}

#[test]
fn budget_counts_unique_and_shared_resources_once() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    crate::util::env::with_vars(&[("WB_MAX_LOCKS", Some("4"))], || {
        run(&db, &mut a, "BEGIN");
        run(&db, &mut b, "BEGIN");
        run(&db, &mut a, "SELECT id FROM ta WHERE id=1 FOR SHARE");
        run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR SHARE");
        run(&db, &mut a, "INSERT INTO tb VALUES(4,NULL,400)");
        reject(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=2 FOR UPDATE NOWAIT",
            1206,
        );
        run(&db, &mut a, "ROLLBACK");
        run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
        run(&db, &mut b, "INSERT INTO tb VALUES(4,NULL,400)");
        run(&db, &mut b, "COMMIT");
    });
}

#[test]
fn explain_reports_lock_intent_and_analyze_owns_the_rows() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    let sql = "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT";
    let rows = run(&db, &mut a, &format!("EXPLAIN FORMAT=JSON {sql}"));
    let Value::String(plan) = &rows[0][0] else {
        panic!("expected JSON plan");
    };
    let plan: serde_json::Value = serde_json::from_str(plan).unwrap();
    let request = &plan["query_block"]["locking_reads"][0];
    assert_eq!(request["row_mode"], "X");
    assert_eq!(request["wait"], "NOWAIT");
    assert_eq!(request["table_intent"], "IX");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, sql);
    reject(&db, &mut a, &format!("EXPLAIN ANALYZE {sql}"), 3572);
    run(&db, &mut b, "ROLLBACK");
    let rows = run(&db, &mut a, &format!("EXPLAIN ANALYZE {sql}"));
    let Value::String(tree) = &rows[0][0] else {
        panic!("expected tree");
    };
    assert!(tree.contains("intent=IX wait=NOWAIT"), "{tree}");
    reject(&db, &mut b, sql, 3572);
    run(&db, &mut a, "COMMIT");
    run(&db, &mut b, sql);
}

#[test]
fn grouped_locking_read_skips_before_aggregation_and_honors_zero_limit() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    let mut c = client(13);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT * FROM ta WHERE id=2 FOR UPDATE");
    assert!(run(
        &db,
        &mut a,
        "SELECT COUNT(*) FROM ta LIMIT 0 FOR UPDATE NOWAIT"
    )
    .is_empty());
    run(
        &db,
        &mut c,
        "SELECT id FROM ta WHERE id=3 FOR UPDATE NOWAIT",
    );
    let rows = run(
        &db,
        &mut a,
        "SELECT COUNT(*) FROM ta LIMIT 1 FOR SHARE SKIP LOCKED",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(value_to_string(&rows[0][0]), "2");
    for i in [1, 3] {
        reject(
            &db,
            &mut c,
            &format!("SELECT id FROM ta WHERE id={i} FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn fulltext_locking_point_join_and_serializable_score_assignment() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE docs(id INT PRIMARY KEY,body TEXT,score DOUBLE DEFAULT 0,FULLTEXT ft(body))",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO docs(id,body) VALUES(1,'alpha beta'),(2,'beta'),(3,'alpha')",
    );
    let expected = run(
        &db,
        &mut a,
        "SELECT MATCH(body) AGAINST('alpha') FROM docs WHERE id=1",
    );
    assert!(matches!(expected[0][0], Value::Double(v) if v > 0.0));
    run(&db, &mut a, "BEGIN");
    let locked = run(
        &db,
        &mut a,
        "SELECT MATCH(d.body) AGAINST('alpha') FROM docs d JOIN tb t ON d.id=t.id WHERE d.id=1 FOR UPDATE",
    );
    assert_eq!(locked, expected);
    for table in ["docs", "tb"] {
        reject(
            &db,
            &mut b,
            &format!("SELECT id FROM {table} WHERE id=1 FOR UPDATE NOWAIT"),
            3572,
        );
        run(
            &db,
            &mut b,
            &format!("SELECT id FROM {table} WHERE id=2 FOR UPDATE NOWAIT"),
        );
    }
    run(&db, &mut a, "ROLLBACK");
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "UPDATE docs SET score=MATCH(body) AGAINST('alpha') WHERE id=99",
    );
    assert!(run(&db, &mut a, "SELECT id FROM docs WHERE score<>0").is_empty());
    run(
        &db,
        &mut a,
        "UPDATE docs SET score=MATCH(body) AGAINST('alpha') WHERE id=1",
    );
    assert_eq!(
        run(&db, &mut a, "SELECT score FROM docs WHERE id=1"),
        expected
    );
    run(&db, &mut a, "ROLLBACK");
    assert!(run(&db, &mut b, "SELECT id FROM docs WHERE score<>0").is_empty());
}
