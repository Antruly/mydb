use super::*;

#[test]
fn graph_serializable_current_reads_do_not_share_snapshot_entries() {
    let (_dir, e, mut a) = fixture();
    let mut b = SessionContext::default();
    b.connection_id = 102;
    query(&e, &mut b, "SESSION SET GRAPH kg");
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX by_key ON kg NODE LABEL N(k INT64)",
    );
    query(
        &e,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    let lookup =
        "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N {k:1}) COLUMNS(CAST(n.k AS INT64) AS k)) g";
    let degree = "SELECT c FROM GRAPH_TABLE(kg MATCH (n:N {k:3})->() RETURN COUNT(*) AS c) g";
    query(&e, &mut a, "START TRANSACTION READ ONLY");
    assert_eq!(
        sql_graph_rows(&e, &mut a, lookup).rows,
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        sql_graph_rows(&e, &mut a, degree).rows,
        vec![vec![Value::Int(0)]]
    );
    query(&e, &mut a, "COMMIT");
    query(&e, &mut b, "MATCH (n:N {k:1}) SET n.k=4");
    query(
        &e,
        &mut b,
        "MATCH (a:N {k:3}),(b:N {k:4}) INSERT (a)-[:R]->(b)",
    );
    query(&e, &mut a, "START TRANSACTION READ ONLY");
    assert!(sql_graph_rows(&e, &mut a, lookup).rows.is_empty());
    assert_eq!(
        sql_graph_rows(&e, &mut a, degree).rows,
        vec![vec![Value::Int(1)]]
    );
    query(&e, &mut a, "COMMIT");
}

#[test]
fn graph_serializable_sql_locks_before_delivering_a_stream() {
    let (_dir, e, mut a) = fixture();
    query(&e, &mut a, "BEGIN");
    query(&e, &mut a, "MATCH (n:N {k:1}) SET n.v=42");
    let result = concurrent(
        &e,
        &mut a,
        "SELECT v FROM GRAPH_TABLE(kg MATCH (n:N {k:1}) COLUMNS(CAST(n.v AS INT64) AS v)) g",
        "COMMIT",
        true,
    )
    .unwrap();
    let QueryResponse::ResultSet(rs) = result.materialize().unwrap() else {
        panic!()
    };
    assert_eq!(rs.rows, vec![vec![Value::Int(42)]]);
}

#[test]
fn graph_sparse_key_unknown_preserves_errors_and_statement_atomicity() {
    let (_dir, e, mut s) = fixture();
    query(&e, &mut s, "INSERT (:N {v:'bad'}),(:N {k:NULL,v:'bad'})");
    for unique in ["", "UNIQUE"] {
        let ddl = format!("CREATE {unique} GRAPH INDEX by_key ON kg NODE LABEL N(k INT64)");
        query(&e, &mut s, &ddl);
        query(&e, &mut s, "BEGIN");
        for prefix in [
            "MATCH (n:N) WHERE n.k=1 AND CAST(n.v AS INT64)>0",
            "MATCH (n:N WHERE 1=n.k AND CAST(n.v AS INT64)>0)",
        ] {
            for suffix in ["RETURN COUNT(*)", "SET n.ok=1", "DETACH DELETE n"] {
                assert_eq!(
                    e.execute_with_session(&mut s, &format!("{prefix} {suffix}"))
                        .unwrap_err()
                        .code(),
                    1210
                );
            }
        }
        assert_eq!(
            rows(&e, &mut s, "MATCH (n:N {k:1}) RETURN CAST(n.ok AS INT64)"),
            vec![vec![Value::Null]]
        );
        query(&e, &mut s, "ROLLBACK");
        query(&e, &mut s, "DROP GRAPH INDEX by_key ON kg");
    }
}

#[test]
fn graph_shortest_checks_path_and_group_before_pruning() {
    let (_dir, e, mut s) = fixture();
    query(
        &e,
        &mut s,
        "INSERT (a:P {k:1}), (b:P {k:2}), (a)-[:E]->(b), (a)-[:E & X]->(b)",
    );
    for selector in [
        "WALK",
        "ANY SHORTEST",
        "SHORTEST 1",
        "SHORTEST 2",
        "ANY SHORTEST TRAIL",
    ] {
        for body in [
            format!("MATCH (a:P {{k:1}})-[x:X]->{{1}}(b) MATCH p={selector} (a)-[g:E]->{{1}}(b WHERE g=x)"),
            format!("MATCH p=(a:P {{k:1}})-[:X]->(b) MATCH p={selector} (a)-[:E]->{{1,2}}(b)") ] {
            assert_eq!(rows(&e,&mut s,&format!("{body} RETURN PATH_LENGTH(p)")),vec![vec![Value::Int(1)]],"{body}");
        }
    }
}

#[test]
fn graph_cheapest_mixed_numeric_ranking_is_prefix_consistent() {
    let (_dir, e, mut s) = fixture();
    query(&e,&mut s,"INSERT (a:V {k:1}),(b:V {k:2}),(c:V {k:3}),(a)-[:E {w:9007199254740993}]->(b),(a)-[:E {w:9007199254740993}]->(c),(c)-[:E {w:0.0}]->(b)");
    for selector in ["ANY CHEAPEST", "CHEAPEST 1", "CHEAPEST 2"] {
        let q=format!("MATCH p={selector} BY w (:V {{k:1}})-[:E]->{{1,2}}(:V {{k:2}}) RETURN PATH_LENGTH(p) AS h, PATH_COST(p) AS c ORDER BY c,h");
        let result = rows(&e, &mut s, &q);
        assert_eq!(result[0][0], Value::Int(2), "{selector}");
    }
}

#[test]
fn graph_invalid_aggregate_order_rejected_even_for_empty_inputs() {
    let (_dir, e, mut s) = fixture();
    for label in ["N", "Missing"] {
        let q = format!("MATCH (n:{label}) RETURN n.k AS k ORDER BY COUNT(*)");
        assert_eq!(e.execute_with_session(&mut s, &q).unwrap_err().code(), 1064);
    }
}

#[test]
fn graph_table_seed_obeys_cte_and_view_scopes() {
    let (_dir, e, mut s) = fixture();
    for q in [
        "CREATE TABLE req(k INT PRIMARY KEY)",
        "INSERT INTO req VALUES(1),(2)",
        "CREATE TABLE seeds(k INT)",
        "INSERT INTO seeds VALUES(3)",
        "CREATE VIEW chosen AS SELECT k FROM req WHERE k=2",
    ] {
        query(&e, &mut s, q);
    }
    let lookup = |src: &str| {
        format!("SELECT k FROM GRAPH_TABLE(kg FOR s IN TABLE(SELECT k FROM {src}) MATCH (n:N {{k:s.k}}) COLUMNS(CAST(n.k AS INT64) AS k)) g ORDER BY k")
    };
    for (prefix, source, want) in [
        ("WITH seeds AS (SELECT k FROM req) ", "seeds", vec![1, 2]),
        ("WITH seeds AS (SELECT k FROM req) ", "test.seeds", vec![3]),
        ("", "chosen", vec![2]),
    ] {
        let actual = sql_graph_rows(&e, &mut s, &format!("{prefix}{}", lookup(source))).rows;
        assert_eq!(
            actual,
            want.into_iter()
                .map(|k| vec![Value::Int(k)])
                .collect::<Vec<_>>(),
            "{source}"
        );
    }
}

#[test]
fn graph_for_charges_new_values_in_either_order() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    let (_dir, e, mut s) = fixture();
    let budget = Arc::new(MemBudget::new(1024 * 1024));
    let small = format!(
        "FOR i IN [{}]",
        (0..512)
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let large = format!("FOR y IN ['{}']", "x".repeat(4096));
    for q in [format!("{small} {large}"), format!("{large} {small}")] {
        let error = with_query_budget(budget.clone(), || {
            e.execute_with_session(&mut s, &format!("{q} RETURN COUNT(y)"))
                .unwrap_err()
        });
        assert_eq!(error.code(), 1037);
        assert_eq!(budget.used(), 0);
    }
}

fn trace(e: &StorageQueryEngine, s: &mut SessionContext, q: &str) -> serde_json::Value {
    fn find(v: &serde_json::Value) -> Option<&serde_json::Value> {
        if let Some(graph) = v.get("graph_runtime") {
            return Some(graph);
        }
        match v {
            serde_json::Value::Object(m) => m.values().find_map(find),
            serde_json::Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let result = sql_graph_rows(e, s, &format!("EXPLAIN ANALYZE FORMAT=JSON {q}"));
    let plan: serde_json::Value =
        serde_json::from_str(&result.rows[0][0].to_display_string()).unwrap();
    find(&plan).unwrap().clone()
}

#[test]
fn graph_in_and_row_goals_check_keys_types_and_offsets() {
    let (_dir, e, mut s) = fixture();
    query(
        &e,
        &mut s,
        "CREATE UNIQUE GRAPH INDEX keys ON kg NODE LABEL N(k INT64)",
    );
    let id = rows(
        &e,
        &mut s,
        "MATCH (:N {k:1})-[r:R]->(n) RETURN ELEMENT_ID(n) LIMIT 1",
    )[0][0]
        .to_display_string();
    let by_id=format!("SELECT * FROM GRAPH_TABLE(kg MATCH (n:N WHERE ELEMENT_ID(n) IN ['{id}',NULL,'{id}']) COLUMNS(ELEMENT_ID(n) AS id)) g");
    assert_eq!(
        sql_graph_rows(&e, &mut s, &by_id).rows,
        vec![vec![Value::String(id)]]
    );
    assert_eq!(trace(&e, &mut s, &by_id)["id_probes"], 1);
    let bad_weight = "MATCH p=CHEAPEST 1 BY w (a:N)-[:R]->(b) WHERE a.k=3 RETURN PATH_COST(p)";
    assert_eq!(
        e.execute_with_session(&mut s, bad_weight)
            .unwrap_err()
            .code(),
        1210
    );
    let base = "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) COLUMNS(CAST(n.k AS INT64) AS k)) g";
    for q in [
        format!("{base} WHERE k IN (3,1,1) ORDER BY k"),
        format!(
            "{} ORDER BY k",
            base.replace("n:N", "n:N WHERE n.k IN [NULL,1,3,1]")
        ),
    ] {
        assert_eq!(
            sql_graph_rows(&e, &mut s, &q).rows,
            vec![vec![Value::Int(1)], vec![Value::Int(3)]]
        );
        let t = trace(&e, &mut s, &q);
        assert_eq!(t["index_probes"], 2, "{t}");
        assert_eq!(t["label_scans"], 0);
    }
    assert_eq!(
        trace(&e, &mut s, &format!("{base} LIMIT 1"))["source_rows"],
        1
    );
    assert_eq!(
        sql_graph_rows(&e, &mut s, &format!("{base} LIMIT 1 OFFSET 1")).rows,
        vec![vec![Value::Int(2)]]
    );
    let edge="SELECT id FROM GRAPH_TABLE(kg MATCH (:N {k:1})-[:R]->(n) COLUMNS(ELEMENT_ID(n) AS id)) g LIMIT 1";
    let t = trace(&e, &mut s, edge);
    assert_eq!(t["source_rows"], 1);
    assert_eq!(t["edges_examined"], 1);
    query(&e, &mut s, "MATCH (n:N {k:3}) SET n:Last");
    let labeled = edge.replace("->(n)", "->(n:Last)");
    assert_eq!(trace(&e, &mut s, &labeled)["edges_examined"], 2);
    assert_eq!(
        sql_graph_rows(&e, &mut s, &labeled).rows,
        rows(&e, &mut s, "MATCH (n:Last) RETURN ELEMENT_ID(n)")
    );
    query(&e, &mut s, "INSERT (:M {k:1}),(:M {k:'bad'})");
    let bad = format!("{} LIMIT 1", base.replace("n:N", "n:M"));
    let err = e
        .execute_with_session(&mut s, &bad)
        .and_then(|r| r.materialize())
        .unwrap_err();
    assert_eq!(err.code(), 1210);
}

#[test]
fn graph_bounded_seeds_and_ordered_target_probes_are_counted() {
    let (_dir, e, mut s) = fixture();
    let t=trace(&e,&mut s,"SELECT * FROM GRAPH_TABLE(kg FOR v IN [1,2] MATCH (n:N {k:1}) RETURN CAST(v AS INT64) AS v LIMIT 2) g");
    assert_eq!(t["bounded_scans"], 1);
    assert_eq!(t["seed_rows"], 2);
    query(
        &e,
        &mut s,
        "CREATE UNIQUE GRAPH INDEX roots ON kg NODE LABEL N(k INT64)",
    );
    query(
        &e,
        &mut s,
        "CREATE GRAPH INDEX times ON kg NODE LABEL N(v INT64)",
    );
    let t=trace(&e,&mut s,"SELECT * FROM GRAPH_TABLE(kg FOR v IN [1,2] MATCH (r:N {k:v})-[:R]->(i:N WHERE i.v<=4) RETURN CAST(r.k AS INT64) AS rk, CAST(i.v AS INT64) AS it ORDER BY i.v DESC,r.k LIMIT 2) g");
    assert_eq!(t["indexes"], serde_json::json!(["roots", "times"]));
    assert_eq!(t["index_probes"], 3);
}

#[test]
fn graph_seed_projection_and_per_input_top_k_keep_duplicate_positions() {
    let (_dir, e, mut s) = fixture();
    let graph="MATCH (a:N {k:x})-[:R]->(b:N) RETURN CAST(x AS INT64) AS x,CAST(b.k AS INT64) AS k ORDER BY k DESC LIMIT 1 PER INPUT";
    for seed in ["FOR x IN [1,2,1]", "FOR x IN JSON('[1,2,1]')"] {
        let q = format!("{seed} {graph}");
        let expected = vec![
            vec![Value::Int(1), Value::Int(3)],
            vec![Value::Int(2), Value::Int(3)],
            vec![Value::Int(1), Value::Int(3)],
        ];
        assert_eq!(rows(&e, &mut s, &q), expected);
        assert_eq!(
            sql_graph_rows(&e, &mut s, &format!("SELECT * FROM GRAPH_TABLE(kg {q}) g")).rows,
            expected
        );
    }
    let q="SELECT * FROM GRAPH_TABLE(kg FOR s IN TABLE(SELECT DATE '2024-10-10' AS d, CAST(1234567890123456.75 AS DECIMAL(20,2)) AS value) COLUMNS(CAST(s.d AS STRING) AS d,CAST(s.value AS STRING) AS v)) gt";
    assert_eq!(
        sql_graph_rows(&e, &mut s, q).rows,
        vec![vec![
            Value::String("2024-10-10".into()),
            Value::String("1234567890123456.75".into())
        ]]
    );
    assert!(e.execute_with_session(&mut s,"SELECT * FROM GRAPH_TABLE(kg FOR s IN TABLE(SELECT 1 AS k LIMIT 0) COLUMNS(s.typo)) gt").is_err());
    assert_eq!(rows(&e,&mut s,"FOR x IN [1,2,NULL] MATCH (a:N {k:1}) WHERE x NOT IN [2] RETURN CAST(COALESCE(x,CAST('bad' AS INT64)) AS INT64)"),vec![vec![Value::Int(1)]]);
}

#[test]
fn graph_whole_path_ranking_and_positions_span_quantified_steps() {
    let (_dir, e, mut s) = fixture();
    query(&e,&mut s,"INSERT (a:A {k:1}),(b:A {k:2}),(c:A {k:3}),(a)-[:X {w:4}]->(b),(a)-[:X {w:2}]->(b),(b)-[:Y {w:1}]->(c),(b)-[:Y {w:0}]->(a)");
    let body = "MATCH p=CHEAPEST 2 BY w ACYCLIC PATH (a:A {k:1})-[:X]->{0,1}(b)-[:Y]->(c)";
    let q=format!("{body} RETURN CAST(PATH_COST(p) AS INT64) AS cost,PATH_LENGTH(p) AS h, PATH_NODE_ID(p,0)=ELEMENT_ID(a) AS first_node,PATH_NODE_ID(p,-1)=ELEMENT_ID(c) AS last_node, PATH_EDGE_ID(p,2) AS outside ORDER BY cost");
    let result = rows(&e, &mut s, &q);
    assert_eq!(result.len(), 2);
    for (row, cost) in result.iter().zip([3, 5]) {
        assert_eq!(&row[..2], &[Value::Int(cost), Value::Int(2)]);
        assert_eq!(row[2].to_display_string(), "1");
        assert_eq!(row[3].to_display_string(), "1");
        assert_eq!(row[4], Value::Null);
    }
    let q = "MATCH p=SHORTEST 1 TRAIL PATH (:A {k:1})-[:X]->(b)-[:Y]->(c) RETURN PATH_LENGTH(p)";
    assert_eq!(rows(&e, &mut s, q), vec![vec![Value::Int(2)]; 2]);
    let empty = "MATCH p=(:A {k:1})-[:X]->{0}() RETURN PATH_EDGE_ID(p,0),PATH_NODE_ID(p,-2)";
    assert_eq!(
        rows(&e, &mut s, empty),
        vec![vec![Value::Null, Value::Null]]
    );
}

#[test]
fn graph_edge_unique_merge_backfill_mutation_and_recovery() {
    let (dir, e, mut s) = fixture();
    let insert = "MATCH (a:N {k:1}), (b:N {k:2}) INSERT (a)-[:R {key:'A',term:1}]->(b)";
    query(&e, &mut s, insert);
    query(
        &e,
        &mut s,
        "CREATE UNIQUE GRAPH INDEX scope ON kg EDGE LABEL R(term INT64,key STRING)",
    );
    assert_eq!(rows(&e, &mut s, "SHOW GRAPH EDGE INDEXES ON kg").len(), 1);
    assert!(rows(&e, &mut s, "SHOW GRAPH INDEXES ON kg").is_empty());
    let merge="MATCH (a:N {k:1}),(b:N {k:2}) MERGE (a)-[r:R {key:'A',term:1}]->(b) SET r.v=7 RETURN ELEMENT_ID(r)";
    let lookup = "MATCH (:N {k:1})-[r:R {key:'A',term:1}]->(:N {k:2}) RETURN ELEMENT_ID(r)";
    let original = rows(&e, &mut s, lookup);
    assert_eq!(original.len(), 1);
    assert_eq!(rows(&e, &mut s, merge), original);
    assert_eq!(
        rows(
            &e,
            &mut s,
            &merge.replace("(a)-[", "(b)<-[").replace("]->(b)", "]-(a)")
        ),
        original
    );
    assert_eq!(
        e.execute_with_session(&mut s, insert).unwrap_err().code(),
        1062
    );
    query(&e, &mut s, &insert.replace("k:2", "k:3"));
    query(&e, &mut s, &insert.replace("'A'", "'B'"));
    assert_eq!(
        e.execute_with_session(&mut s, "MATCH ()-[r:R {key:'B'}]->() SET r.key='A'")
            .unwrap_err()
            .code(),
        1062
    );
    query(&e, &mut s, "BEGIN");
    query(
        &e,
        &mut s,
        "MATCH (:N {k:1})-[r:R {key:'A'}]->(:N {k:2}) REMOVE r:R",
    );
    assert_ne!(rows(&e, &mut s, merge), original);
    query(&e, &mut s, "ROLLBACK");
    assert_eq!(rows(&e, &mut s, merge), original);
    let undirected = merge.replace("(a)-[", "(a)~[").replace("]->(b)", "]~(b)");
    let other = rows(&e, &mut s, &undirected);
    assert_ne!(other, original);
    assert_eq!(
        rows(
            &e,
            &mut s,
            &undirected.replace("(a)~", "(b)~").replace("~(b)", "~(a)")
        ),
        other
    );
    for q in [
        merge.replace("term:1", "term:NULL"),
        merge.replace(",term:1", ""),
        merge.replace("SET r.v", "SET r.key"),
        merge.replace("(a)-", "(unbound)-"),
        merge.replace("SET r.v", "SET a.v"),
    ] {
        assert!(e.execute_with_session(&mut s, &q).is_err(), "{q}");
    }
    drop(s);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut s = SessionContext::default();
    query(&e, &mut s, "SESSION SET GRAPH kg");
    assert_eq!(rows(&e, &mut s, merge), original);
    assert_eq!(
        e.execute_with_session(&mut s, insert).unwrap_err().code(),
        1062
    );
    query(
        &e,
        &mut s,
        "MATCH (:N {k:1})-[r:R {key:'A'}]->(:N {k:2}) DELETE r",
    );
    assert_ne!(rows(&e, &mut s, merge), original);
    query(&e, &mut s, "MATCH (n:N {k:2}) DETACH DELETE n");
    assert!(rows(&e, &mut s, lookup).is_empty());
}

#[test]
fn graph_edge_index_validates_existing_duplicates_and_serializes_live_keys() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "MATCH (a:N {k:1}),(b:N {k:2}) INSERT (a)-[:F {k:2}]->(b),(a)-[:F {k:2}]->(b)",
    );
    let build = "CREATE UNIQUE GRAPH INDEX e ON kg EDGE LABEL F(k INT64)";
    assert_eq!(
        e.execute_with_session(&mut a, build).unwrap_err().code(),
        1062
    );
    query(&e, &mut a, "MATCH ()-[e:F]->() DELETE e");
    query(&e, &mut a, build);
    let merge = "MATCH (a:N {k:1}),(b:N {k:2}) MERGE (a)-[r:F {k:3}]->(b) RETURN ELEMENT_ID(r)";
    query(&e, &mut a, "BEGIN");
    let first = rows(&e, &mut a, merge);
    // A unique-key conflict can be retried without a persistent row-wait
    // sample. Keep the blocker open and require the SQL lock timeout.
    let mut b = SessionContext::default();
    b.connection_id = 102;
    query(&e, &mut b, "SESSION SET GRAPH kg");
    query(&e, &mut b, "SET innodb_lock_wait_timeout=1");
    assert!(rows(&e, &mut b, "MATCH ()-[r:F]->() RETURN ELEMENT_ID(r)").is_empty());
    assert_eq!(
        e.execute_with_session(&mut b, merge).unwrap_err().code(),
        1205
    );
    query(&e, &mut a, "COMMIT");
    assert_eq!(rows(&e, &mut b, merge), first);
    assert_eq!(rows(&e, &mut a, merge), first);
    assert_eq!(
        rows(&e, &mut a, "MATCH ()-[r:F]->() RETURN COUNT(*)"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn graph_runtime_describes_selected_algorithms_and_retirement_wait() {
    let (_dir, e, mut s) = fixture();
    let cross = "SELECT * FROM GRAPH_TABLE(kg MATCH (a:N),(b:N {v:1}) RETURN COUNT(*) AS n) gt";
    assert_eq!(
        sql_graph_rows(&e, &mut s, cross).rows,
        vec![vec![Value::Int(9)]]
    );
    assert!(trace(&e, &mut s, cross)["algorithms"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("independent_count")));
    assert_eq!(
        rows(&e, &mut s, "MATCH (a:N),(a:N) RETURN COUNT(*)"),
        vec![vec![Value::Int(3)]]
    );
    assert_eq!(
        rows(&e, &mut s, "MATCH (a:N),(b:N {k:a.k}) RETURN COUNT(*)"),
        vec![vec![Value::Int(3)]]
    );
    let limited =
        "SELECT * FROM GRAPH_TABLE(kg MATCH (a:N) COLUMNS(ELEMENT_ID(a) AS id)) g LIMIT 1 OFFSET 1";
    let t = trace(&e, &mut s, limited);
    assert_eq!(t["row_goal"], 2);
    assert_eq!(t["algorithms"], serde_json::json!(["bounded"]));
    query(
        &e,
        &mut s,
        "CREATE UNIQUE GRAPH INDEX k ON kg NODE LABEL N(k INT64)",
    );
    let db = e.database();
    let snap = db.begin_read_only_txn().unwrap();
    let (_view, guard) = db.session_statement_view_with_guard(
        snap.txn_id,
        crate::storage::IsolationLevel::RepeatableRead,
        None,
        true,
    );
    query(&e, &mut s, "DROP GRAPH INDEX k ON kg");
    let show = "SHOW GRAPH RETIREMENTS ON kg";
    let waiting = rows(&e, &mut s, show);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0][2].to_display_string(), "WAITING_FOR_SNAPSHOT");
    drop(guard);
    db.rollback_txn(snap.txn_id).unwrap();
    for _ in 0..8 {
        crate::engine::executor::graph::purge_retired(db);
    }
    assert!(rows(&e, &mut s, show).is_empty());
}

#[test]
fn graph_group_keys_normalize_numbers_and_preserve_distinct_types() {
    let (_dir, e, mut s) = fixture();
    let q = "FOR x IN JSON('[1,1.0,true,null,\"1\",null]') MATCH (:N {k:1}) RETURN x,COUNT(*) AS n";
    let json = rows(&e, &mut s, q);
    assert_eq!(json.len(), 4);
    assert_eq!(
        json.iter().map(|r| r[1].clone()).collect::<Vec<_>>(),
        vec![Value::Int(2), Value::Int(1), Value::Int(2), Value::Int(1)]
    );
    query(&e, &mut s, "CREATE TABLE points(p POINT)");
    for tail in ["", " LIMIT 0"] {
        let sql=format!("SELECT * FROM GRAPH_TABLE(kg FOR x IN TABLE(SELECT p FROM points{tail}) COLUMNS(x.p AS p)) g");
        let err = e
            .execute_with_session(&mut s, &sql)
            .and_then(|r| r.materialize())
            .unwrap_err();
        assert!(err.message().contains("seed column 'p'"), "{err:?}");
    }
}

#[test]
fn graph_edge_online_build_replays_concurrent_key_changes() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "MATCH (a:N {k:1}),(b:N {k:2}) INSERT (a)-[:F {k:7}]->(b)",
    );
    let hook = e.database().install_ddl_backfill_test_hook();
    let other = e.clone();
    let job = std::thread::spawn(move || {
        let mut s = SessionContext::default();
        s.connection_id = 105;
        other.execute_with_session(
            &mut s,
            "CREATE UNIQUE GRAPH INDEX changes ON kg EDGE LABEL F(k INT64)",
        )
    });
    let reached = hook.wait_until_reached(Duration::from_secs(5));
    let change = e.execute_with_session(&mut a, "MATCH ()-[r:F]->() SET r.k=8");
    hook.release();
    job.join().unwrap().unwrap();
    assert!(reached);
    change.unwrap();
    let insert = "MATCH (a:N {k:1}),(b:N {k:2}) INSERT (a)-[:F {k:8}]->(b)";
    assert_eq!(
        e.execute_with_session(&mut a, insert).unwrap_err().code(),
        1062
    );
    query(&e, &mut a, &insert.replace("k:8", "k:7"));
    assert_eq!(
        rows(
            &e,
            &mut a,
            "MATCH ()-[r:F]->() RETURN CAST(r.k AS INT64) AS k ORDER BY k"
        ),
        vec![vec![Value::Int(7)], vec![Value::Int(8)]]
    );
}

#[test]
fn graph_integer_top_k_alias_expression_and_nulls_match_full_order() {
    let (_dir, e, mut s) = fixture();
    query(
        &e,
        &mut s,
        "FOR v IN [9,1,1,0,-1,NULL,9,8,4,7,2,5] INSERT (:Score {v:v})",
    );
    for direction in ["ASC", "DESC"] {
        let base = "MATCH (n:Score) RETURN CAST(n.v AS INT64) AS score";
        let reference = rows(&e, &mut s, &format!("{base} ORDER BY score {direction}"));
        assert_eq!(reference.len(), 12);
        if direction == "DESC" {
            assert_eq!(reference[0][0], Value::Null);
        }
        for n in [0, 1, 3, 6, 11, 14] {
            for key in ["score", "CAST(n.v AS INT64)"] {
                let q = format!("{base} ORDER BY {key} {direction} LIMIT {n}");
                assert_eq!(
                    rows(&e, &mut s, &q),
                    reference[..n.min(reference.len())],
                    "{q}"
                );
            }
        }
    }
    query(&e, &mut s, "INSERT (:Score {v:'bad'})");
    for key in ["score", "CAST(n.v AS INT64)"] {
        let q =
            format!("MATCH (n:Score) RETURN CAST(n.v AS INT64) AS score ORDER BY {key} LIMIT 1");
        assert_eq!(e.execute_with_session(&mut s, &q).unwrap_err().code(), 1210);
    }
}
