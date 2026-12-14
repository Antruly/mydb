//! Cross-backend SQL contracts for vector access, reporting and maintenance.
use super::support::query_rows;
use super::vector_type::HnswEnv;
use super::*;

fn fixture() -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE vtest(id INT PRIMARY KEY, flag INT, v VECTOR(2) NOT NULL)")
        .unwrap();
    engine
        .execute(
            "INSERT INTO vtest VALUES (1,1,'[0,0]'),(2,1,'[1,0]'),(3,1,'[2,0]'),(4,1,'[10,0]')",
        )
        .unwrap();
    (dir, engine)
}

fn session_rows(
    engine: &StorageQueryEngine,
    session: &mut SessionContext,
    sql: &str,
) -> Vec<Vec<Value>> {
    let response = engine
        .execute_with_session(session, sql)
        .unwrap()
        .materialize()
        .unwrap();
    match response {
        QueryResponse::ResultSet(rs) => rs.rows,
        _ => panic!("rows expected for {sql}"),
    }
}

#[test]
fn explain_never_evaluates_an_effectful_probe() {
    let (_dir, engine) = fixture();
    engine
        .execute("CREATE INDEX h ON vtest(v) USING HNSW")
        .unwrap();
    engine
        .execute("CREATE INDEX i ON vtest(v) USING IVF WITH(nlist=2)")
        .unwrap();
    let mut session = SessionContext::default();
    for hint in ["HNSW_EF(64)", "IVF_NPROBE(2)", "NO_VECTOR_INDEX"] {
        for filter in ["", "WHERE flag=1"] {
            engine
                .execute_with_session(&mut session, "SET @counter=0")
                .unwrap();
            let sql=format!("SELECT /*+ {hint} */ id FROM vtest {filter} ORDER BY L2_DISTANCE(v, IF((@counter:=@counter+1)>2,'[10,0]','[5,0]')) LIMIT 1");
            session_rows(&engine, &mut session, &format!("EXPLAIN FORMAT=TREE {sql}"));
            assert_eq!(
                session_rows(&engine, &mut session, "SELECT @counter")[0][0].to_display_string(),
                "0",
                "{sql}"
            );
            let actual = session_rows(&engine, &mut session, &sql);
            assert_eq!(actual, vec![vec![Value::Int(4)]], "{sql}");
            assert_eq!(
                session_rows(&engine, &mut session, "SELECT @counter")[0][0].to_display_string(),
                "4"
            );
        }
    }
}

#[test]
fn null_probe_survives_projection_pruning_and_rebinding() {
    let (_dir, engine) = fixture();
    engine
        .execute("CREATE INDEX h ON vtest(v) USING HNSW")
        .unwrap();
    engine
        .execute("CREATE INDEX i ON vtest(v) USING IVF WITH(nlist=2)")
        .unwrap();
    let mut session = SessionContext::default();
    for hint in ["HNSW_EF(64)", "IVF_NPROBE(2)", "NO_VECTOR_INDEX"] {
        for filter in ["", "WHERE flag=1"] {
            let sql = format!(
                "SELECT /*+ {hint} */ id FROM vtest {filter} ORDER BY L2_DISTANCE(v,?) LIMIT 2"
            );
            engine
                .execute_with_session(&mut session, &format!("PREPARE kn FROM '{sql}'"))
                .unwrap();
            for (value, id) in [("'[0,0]'", Some(1)), ("NULL", None), ("'[10,0]'", Some(4))] {
                engine
                    .execute_with_session(&mut session, &format!("SET @q={value}"))
                    .unwrap();
                let rows = session_rows(&engine, &mut session, "EXECUTE kn USING @q");
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 1);
                assert_ne!(rows[0], rows[1]);
                if let Some(id) = id {
                    assert_eq!(rows[0][0], Value::Int(id));
                }
            }
            engine
                .execute_with_session(&mut session, "DEALLOCATE PREPARE kn")
                .unwrap();
        }
    }
}

#[test]
fn explicit_secondary_order_keeps_the_entire_distance_boundary() {
    for datatype in ["FLOAT32", "BINARY"] {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let engine = open_test_engine(dir.path());
        engine.execute(&format!("CREATE TABLE vt(id INT PRIMARY KEY,v VECTOR(2,{datatype}) NOT NULL) PARTITION BY HASH(id) PARTITIONS 2")).unwrap();
        let vals = (1..=160)
            .map(|id| format!("({id},'[0,0]')"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO vt VALUES {vals}"))
            .unwrap();
        engine
            .execute("CREATE INDEX hi ON vt(v) USING HNSW")
            .unwrap();
        engine
            .execute("CREATE INDEX ii ON vt(v) USING IVF WITH(nlist=1)")
            .unwrap();
        for hint in ["IVF_NPROBE(1)", "HNSW_EF(256)"] {
            for filter in ["", "WHERE id>12"] {
                let sql=format!("SELECT /*+ {hint} */ id FROM vt {filter} ORDER BY DISTANCE(v,'[0,0]'),id DESC LIMIT 2 OFFSET 1");
                assert_eq!(
                    query_rows(&engine, &sql),
                    vec![vec![Value::Int(159)], vec![Value::Int(158)]],
                    "{sql}"
                );
            }
        }
    }
}

#[test]
fn filtered_probe_width_is_independent_of_row_budget() {
    let (_dir, engine) = fixture();
    engine
        .execute("CREATE INDEX ii ON vtest(v) USING IVF WITH(nlist=2)")
        .unwrap();
    let mut session = SessionContext::default();
    engine
        .execute_with_session(
            &mut session,
            "SET wb_ivf_max_scan_tuples=1, wb_ivf_iterative_scan='off'",
        )
        .unwrap();
    let sql="SELECT /*+ IVF_NPROBE(2) */ id FROM vtest WHERE flag=1 ORDER BY L2_DISTANCE(v,'[5.8,0]') LIMIT 1";
    let explain = session_rows(&engine, &mut session, &format!("EXPLAIN ANALYZE {sql}"))[0][0]
        .to_display_string();
    assert!(explain.contains("vector_navigation_visits=4"), "{explain}");
    assert_eq!(
        session_rows(&engine, &mut session, sql),
        vec![vec![Value::Int(3)]]
    );
}

#[test]
fn pending_pq_forces_exact_even_when_pinned_and_iteration_disabled() {
    for (algo, hint, opts) in [
        ("IVF", "IVF_NPROBE(1)", "nlist=2"),
        ("HNSW", "HNSW_EF(1)", "m=2"),
    ] {
        let (_dir, engine) = fixture();
        engine
            .execute(&format!(
                "CREATE INDEX ix ON vtest(v) USING {algo} WITH(quantization=pq,pq_bits=4,{opts})"
            ))
            .unwrap();
        let mut session = SessionContext::default();
        engine
            .execute_with_session(
                &mut session,
                "SET wb_ivf_iterative_scan='off', wb_hnsw_iterative_scan='off'",
            )
            .unwrap();
        for filter in ["", "WHERE flag=1"] {
            let sql=format!("SELECT /*+ {hint} */ id FROM vtest {filter} ORDER BY L2_DISTANCE(v,'[5.8,0]') LIMIT 1");
            assert_eq!(
                session_rows(&engine, &mut session, &sql),
                vec![vec![Value::Int(3)]],
                "{sql}"
            );
        }
        let stats=query_rows(&engine,"SELECT EXACT_FALLBACKS,CANDIDATES_RETURNED FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'");
        assert_eq!(stats, vec![vec![Value::Int(2), Value::Int(0)]], "{algo}");
    }
}

#[test]
fn vector_ddl_rejects_non_covering_and_descending_definitions() {
    let (_dir, engine) = fixture();
    for algo in ["HNSW", "IVF"] {
        for part in ["(v) INCLUDE(flag)", "(v DESC)"] {
            for sql in [format!("CREATE INDEX bad ON vtest{part} USING {algo}"),format!("ALTER TABLE vtest ADD INDEX bad{part} USING {algo}"),format!("CREATE TABLE invalid_v(flag INT,v VECTOR(2) NOT NULL,KEY bad{part} USING {algo})")] {
                assert!(engine.execute(&sql).is_err(),"{sql}");
            }
        }
    }
    assert!(query_rows(
        &engine,
        "SELECT INDEX_NAME FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'"
    )
    .is_empty());
}

#[test]
fn ivf_list_statistics_follow_writes_and_algorithm_labels() {
    let (_dir, engine) = fixture();
    engine
        .execute("CREATE INDEX ii ON vtest(v) USING IVF WITH(nlist=2)")
        .unwrap();
    let query="SELECT NLIST,LIST_MAX_ENTRIES,LIST_P95_ENTRIES,INSERTS_SINCE_TRAINING FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'";
    assert_eq!(query_rows(&engine, query)[0], [2, 3, 3, 0].map(Value::Int));
    engine
        .execute("INSERT INTO vtest VALUES(5,1,'[0,0]')")
        .unwrap();
    assert_eq!(query_rows(&engine, query)[0], [2, 4, 4, 1].map(Value::Int));
    engine.execute("DELETE FROM vtest WHERE id=5").unwrap();
    assert_eq!(query_rows(&engine, query)[0], [2, 3, 3, 1].map(Value::Int));
    let metrics=query_rows(&engine,"SELECT METRIC_NAME FROM information_schema.WB_ENGINE_STATUS WHERE METRIC_NAME LIKE '%.test.vtest.ii'");
    assert_eq!(metrics[0][0].to_display_string(), "ivf.test.vtest.ii");
}

#[test]
fn vector_filtered_counters_and_actual_effort_are_visible() {
    for (algo, hint, opts) in [
        ("IVF", "IVF_NPROBE(555)", "nlist=2"),
        ("HNSW", "HNSW_EF(555)", "m=2"),
    ] {
        let (_dir, engine) = fixture();
        engine
            .execute(&format!(
                "CREATE INDEX ix ON vtest(v) USING {algo} WITH(quantization=sq8,{opts})"
            ))
            .unwrap();
        for filter in ["WHERE flag=1", ""] {
            let sql=format!("SELECT /*+ {hint} */ id FROM vtest {filter} ORDER BY L2_DISTANCE(v,'[1,0]') LIMIT 1");
            let plan = explain_analyze_tree(&engine, &sql);
            let stats=query_rows(&engine,"SELECT CANDIDATES_RETURNED,HEAP_RERANKS FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'");
            let expected = if filter.is_empty() { 8 } else { 4 };
            assert_eq!(
                stats[0],
                [Value::Int(expected), Value::Int(expected)],
                "{plan}"
            );
            assert!(plan.contains("vector_ann_candidates=4"), "{plan}");
            if algo == "IVF" {
                assert!(plan.contains("vector_lists_probed=2"), "{plan}");
            }
        }
    }
}

#[test]
fn exception_growth_survives_checkpoint_and_reopen() {
    for mode in ["paged", "memory"] {
        let _env = HnswEnv::set(&[("WB_VECTOR_STORAGE", mode)]);
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE vtest(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
            .unwrap();
        engine
            .execute("INSERT INTO vtest VALUES(1,'[0,0]'),(2,'[1,1]')")
            .unwrap();
        engine
            .execute("CREATE INDEX h ON vtest(v) USING HNSW WITH(quantization=sq8)")
            .unwrap();
        engine
            .execute("CREATE INDEX i ON vtest(v) USING IVF WITH(quantization=sq4,nlist=1)")
            .unwrap();
        let vals = (3..=65)
            .map(|id| format!("({id},'[{id},{id}]')"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO vtest VALUES {vals}"))
            .unwrap();
        let stats="SELECT QUANTIZATION_EXCEPTIONS FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'";
        assert_eq!(query_rows(&engine, stats), vec![vec![Value::Int(63)]; 2]);
        engine.checkpoint().unwrap();
        drop(engine);
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("INSERT INTO vtest VALUES (66,'[66,66]')")
            .unwrap();
        assert_eq!(query_rows(&engine, stats), vec![vec![Value::Int(64)]; 2]);
        engine.database().run_vector_maintenance_for_test();
        assert_eq!(
            query_rows(&engine, stats),
            vec![vec![Value::Int(0)]; 2],
            "{mode}"
        );
    }
}

#[test]
fn paged_first_load_recodes_raw_rows_and_trained_ivf_grows() {
    let _env = HnswEnv::set(&[("WB_VECTOR_STORAGE", "paged")]);
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine
        .execute("CREATE TABLE vtest(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    engine
        .execute("CREATE INDEX h ON vtest(v) USING HNSW WITH(quantization=sq8)")
        .unwrap();
    engine
        .execute("CREATE INDEX i ON vtest(v) USING IVF WITH(quantization=sq8,nlist=1)")
        .unwrap();
    let vals = (1..=100)
        .map(|id| format!("({id},'[{id},{id}]')"))
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO vtest VALUES {vals}"))
        .unwrap();
    engine
        .execute("CREATE TABLE growing(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    engine
        .execute("INSERT INTO growing SELECT id,v FROM vtest WHERE id=1")
        .unwrap();
    engine
        .execute("CREATE INDEX a ON growing(v) USING IVF WITH(nlist=0)")
        .unwrap();
    engine
        .execute("INSERT INTO growing SELECT id,v FROM vtest WHERE id>1")
        .unwrap();
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = open_strict_test_engine(dir.path());
    engine.database().warm_all_vector_graphs().unwrap();
    engine.database().run_vector_maintenance_for_test();
    assert_eq!(query_rows(&engine,"SELECT NLIST,INSERTS_SINCE_TRAINING FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='growing'")[0],[Value::Int(10),Value::Int(0)]);
    let stats="SELECT QUANTIZATION_EXCEPTIONS, LIVE_NODES FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='vtest'";
    assert_eq!(
        query_rows(&engine, stats),
        vec![vec![Value::Int(0), Value::Int(100)]; 2]
    );
    for hint in ["HNSW_EF(128)", "IVF_NPROBE(1)"] {
        assert_eq!(
            query_rows(
                &engine,
                &format!(
                    "SELECT /*+ {hint} */ id FROM vtest ORDER BY L2_DISTANCE(v,'[85,85]') LIMIT 1"
                )
            )[0][0],
            Value::Int(85)
        );
    }
}

#[test]
fn rebuild_only_the_named_vector_leaf_and_keep_the_old_generation_on_failure() {
    for mode in ["paged", "memory"] {
        let _env = HnswEnv::set(&[("WB_VECTOR_STORAGE", mode)]);
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine.execute("CREATE TABLE vr(id INT PRIMARY KEY,v VECTOR(2) NOT NULL) PARTITION BY RANGE(id) (PARTITION lowp VALUES LESS THAN (5),PARTITION highp VALUES LESS THAN MAXVALUE)").unwrap();
        engine
            .execute("INSERT INTO vr VALUES (1,'[2,1]'),(2,'[3,1]'),(5,'[5,1]'),(6,'[6,1]')")
            .unwrap();
        engine
            .execute("CREATE INDEX hi ON vr(v) USING HNSW WITH(quantization=sq8)")
            .unwrap();
        engine
            .execute("CREATE INDEX ii ON vr(v) USING IVF WITH(nlist=2)")
            .unwrap();
        let db = engine.database();
        let table = db.table("vr").unwrap();
        let ids = table.storage_ids();
        let lineage = |name: &str, sid| {
            let index = table.indexes.iter().find(|i| i.name == name).unwrap();
            db.vector_graph_get_or_build_for_partition(&table, index, sid)
                .unwrap()
                .identity_lineage()
        };
        let before = [
            lineage("hi", ids[0]),
            lineage("hi", ids[1]),
            lineage("ii", ids[0]),
            lineage("ii", ids[1]),
        ];
        for bad in [
            "ALTER TABLE vr ALTER INDEX hi REBUILD",
            "ALTER TABLE vr ALTER INDEX ii REBUILD PARTITION nope",
            "ALTER TABLE vr ALTER INDEX ii REBUILD PARTITION lowp, DROP COLUMN v",
            "ALTER TABLE vr ALTER INDEX ii REBUILD PARTITION lowp, ALGORITHM=COPY",
            "ALTER TABLE vr ALTER INDEX ii REBUILD PARTITION lowp, LOCK=NONE",
        ] {
            assert!(engine.execute(bad).is_err(), "{bad}");
        }
        let rebuild = "ALTER TABLE vr ALTER INDEX `hi` REBUILD PARTITION `lowp`";
        db.inject_vector_persist_failure_for_test(7);
        let failure = engine.execute(rebuild).unwrap_err();
        assert!(failure.message().contains("stage 7"), "{failure:?}");
        assert_eq!(lineage("hi", ids[0]), before[0]);
        engine.execute("INSERT INTO vr VALUES (3,'[1,1]')").unwrap();
        engine.execute(rebuild).unwrap();
        assert_ne!(lineage("hi", ids[0]), before[0]);
        assert_eq!(lineage("hi", ids[1]), before[1]);
        assert_eq!(lineage("ii", ids[0]), before[2]);
        assert_eq!(lineage("ii", ids[1]), before[3]);
        engine
            .execute("ALTER TABLE vr ALTER INDEX ii REBUILD PARTITION highp")
            .unwrap();
        assert_ne!(lineage("ii", ids[1]), before[3]);
        engine.checkpoint().unwrap();
        drop(engine);
        let engine = open_strict_test_engine(dir.path());
        for hint in ["HNSW_EF(32)", "IVF_NPROBE(2)"] {
            let sql =
                format!("SELECT /*+ {hint} */ id FROM vr ORDER BY L2_DISTANCE(v,'[1,1]') LIMIT 2");
            assert_eq!(
                query_rows(&engine, &sql),
                vec![vec![Value::Int(3)], vec![Value::Int(1)]]
            );
        }
    }
}

#[test]
fn interrupted_first_training_resumes_without_another_user_write() {
    if let Ok(dir) = std::env::var("WB_TEST_VECTOR_TRAINING_CRASH") {
        let engine = open_strict_test_engine(std::path::Path::new(&dir));
        let phase = std::env::var("WB_TEST_VECTOR_TRAINING_PHASE")
            .unwrap()
            .parse()
            .unwrap();
        engine.database().set_vector_crash_phase_for_test(phase);
        engine
            .execute("INSERT INTO training VALUES(16,'[16,1]')")
            .unwrap();
        panic!("expected a crash before model publication");
    }
    for mode in ["memory", "paged"] {
        for phase in ["1", "2"] {
            let _env = HnswEnv::set(&[("WB_VECTOR_STORAGE", mode)]);
            let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
            let engine = open_strict_test_engine(dir.path());
            engine
                .execute("CREATE TABLE training(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
                .unwrap();
            let rows = (1..16)
                .map(|i| format!("({i},'[{i},1]')"))
                .collect::<Vec<_>>()
                .join(",");
            engine
                .execute(&format!("INSERT INTO training VALUES{rows}"))
                .unwrap();
            engine
                .execute("CREATE INDEX h ON training(v) USING HNSW WITH(quantization=pq,pq_bits=4)")
                .unwrap();
            engine.execute("CREATE INDEX i ON training(v) USING IVF WITH(quantization=pq,pq_bits=4,nlist=1)").unwrap();
            engine.checkpoint().unwrap();
            drop(engine);
            let out=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","engine::executor::tests::vector_index_contract::interrupted_first_training_resumes_without_another_user_write","--nocapture"])
                .env("WB_TEST_VECTOR_TRAINING_CRASH",dir.path())
                .env("WB_VECTOR_STORAGE",mode)
                .env("WB_TEST_VECTOR_TRAINING_PHASE",phase)
                .output().unwrap();
            assert_eq!(
                out.status.code(),
                Some(86),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let engine = open_strict_test_engine(dir.path());
            engine.database().warm_all_vector_graphs().unwrap();
            engine.database().maintain_vector_indexes(|| false).unwrap();
            let state=query_rows(&engine,"SELECT QUANTIZATION_STATE,LIVE_NODES FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='training'");
            assert_eq!(state.len(), 2);
            for row in state {
                assert_eq!(row[0].to_display_string(), "READY", "{phase}/{mode}");
                assert_eq!(row[1], Value::Int(16));
            }
            engine.checkpoint().unwrap();
            drop(engine);
            let engine = open_strict_test_engine(dir.path());
            for hint in ["HNSW_EF(32)", "IVF_NPROBE(1)"] {
                assert_eq!(query_rows(&engine,&format!("SELECT /*+ {hint} */ id FROM training ORDER BY L2_DISTANCE(v,'[16,1]') LIMIT 1"))[0][0],Value::Int(16));
            }
        }
    }
}

#[test]
fn ivf_auto_cost_and_dot_partitioning_track_the_coarse_model() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE price(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    let rows = (1..=100)
        .map(|i| format!("({i},'[{i},{i}]')"))
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO price VALUES {rows}"))
        .unwrap();
    engine
        .execute("CREATE INDEX automatic ON price(v) USING IVF WITH(nlist=0)")
        .unwrap();
    engine
        .execute("CREATE INDEX fixed ON price(v) USING IVF WITH(nlist=10)")
        .unwrap();
    engine
        .execute("CREATE INDEX innerp ON price(v) USING IVF WITH(metric=dot,nlist=10)")
        .unwrap();
    engine.execute("ANALYZE TABLE price").unwrap();
    for ix in ["automatic", "fixed"] {
        let plan=query_rows(&engine,&format!("EXPLAIN SELECT /*+ IVF_NPROBE(1) */ id FROM price FORCE INDEX({ix}) ORDER BY L2_DISTANCE(v,'[1,1]') LIMIT 1"));
        assert_eq!(plan[0][6].to_display_string(), ix);
        assert_eq!(plan[0][9].to_display_string(), "10");
    }
    engine
        .execute("INSERT INTO price VALUES (101,'[101,101]')")
        .unwrap();
    let max=query_rows(&engine,"SELECT LIST_MAX_ENTRIES FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='price' AND INDEX_NAME='innerp'")[0][0].to_display_string().parse::<usize>().unwrap();
    assert!(
        (1..50).contains(&max),
        "single posting list contains {max} rows"
    );
    for q in ["[1,1]", "[-1,-1]"] {
        let sql=format!("SELECT /*+ IVF_NPROBE(1) */ id FROM price ORDER BY MAX_INNER_PRODUCT_DISTANCE(v,'{q}') LIMIT 1");
        assert_eq!(
            query_rows(&engine, &sql),
            query_rows(&engine, &sql.replace("IVF_NPROBE(1)", "NO_VECTOR_INDEX"))
        );
    }
    engine
        .execute("ALTER TABLE price ALTER INDEX innerp REBUILD")
        .unwrap();
    assert!(engine
        .execute("ALTER TABLE price ALTER INDEX innerp REBUILD PARTITION p0")
        .is_err());
    assert!(engine
        .execute("ALTER TABLE price ALTER INDEX `PRIMARY` REBUILD")
        .is_err());
}

#[test]
fn partial_build_and_diagnostics_follow_only_member_rows() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE members(id INT PRIMARY KEY,body LONGBLOB,active INT,v VECTOR(2) NOT NULL)").unwrap();
    engine.execute("INSERT INTO members VALUES(1,REPEAT('a',20000),1,'[0,0]'),(2,NULL,NULL,'[1,1]'),(3,NULL,0,'[2,2]'),(4,NULL,1,'[3,3]')").unwrap();
    engine
        .execute(
            "CREATE INDEX ix ON members(v) USING IVF WITH(nlist=2,quantization=sq8) WHERE active=1",
        )
        .unwrap();
    let stats="SELECT LIVE_NODES,PARTITIONS_TOTAL,LISTS_LOADED,NONEMPTY_LISTS,INCREMENTAL_EXCEPTIONS,RETRAIN_REQUESTED FROM information_schema.WB_VECTOR_INDEXES WHERE TABLE_NAME='members'";
    assert_eq!(
        query_rows(&engine, stats)[0],
        [2, 1, 2, 2, 0, 0].map(Value::Int)
    );
    engine
        .execute("UPDATE members SET active=1,v='[8,8]' WHERE id=3")
        .unwrap();
    assert_eq!(
        query_rows(&engine, stats)[0],
        [3, 1, 2, 2, 1, 0].map(Value::Int)
    );
    let sql="SELECT /*+ IVF_NPROBE(10) */ id FROM members WHERE active=1 ORDER BY L2_DISTANCE(v,'[8,8]') LIMIT 1";
    assert_eq!(query_rows(&engine, sql)[0][0], Value::Int(3));
    let json = query_rows(&engine, &format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))[0][0]
        .to_display_string();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let normalized = parsed.to_string();
    for part in [
        r#""vector_settings""#,
        r#""nprobe":10"#,
        r#""lists_probed":2"#,
    ] {
        assert!(normalized.contains(part), "{part} missing in {normalized}");
    }
}
