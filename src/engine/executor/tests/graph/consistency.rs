use super::*;
use std::time::{Duration, Instant};

fn fixture() -> (tempfile::TempDir, Arc<StorageQueryEngine>, SessionContext) {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = Arc::new(open_strict_test_engine(dir.path()));
    let mut s = SessionContext::default();
    s.connection_id = 101;
    open_graph(&engine, &mut s);
    query(&engine, &mut s, "INSERT (a:N {k:1,v:1}), (b:N {k:2,v:1}), (c:N {k:3,v:1}), (a)-[:R]->(c), (a)-[:R]->(b), (b)-[:R]->(c)");
    (dir, engine, s)
}

fn concurrent(
    e: &Arc<StorageQueryEngine>,
    a: &mut SessionContext,
    sql: &'static str,
    finish: &str,
    serial: bool,
) -> Result<QueryResponse, QueryError> {
    let db = Arc::clone(e);
    let worker = std::thread::spawn(move || {
        let mut b = SessionContext::default();
        b.connection_id = 102;
        query(&db, &mut b, "SESSION SET GRAPH kg");
        query(&db, &mut b, "SET innodb_lock_wait_timeout=10");
        if serial {
            query(
                &db,
                &mut b,
                "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            );
            query(&db, &mut b, "BEGIN");
        }
        let result = db.execute_with_session(&mut b, sql);
        if serial {
            query(&db, &mut b, "COMMIT");
        }
        result
    });
    let started = Instant::now();
    while e.db.storage_status().active_lock_waits == 0
        && !worker.is_finished()
        && started.elapsed() < Duration::from_secs(5)
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    let waited = e.db.storage_status().active_lock_waits > 0;
    query(e, a, finish);
    let result = worker.join().unwrap();
    assert!(waited, "expected a data lock wait for {sql}: {result:?}");
    result
}

#[test]
fn graph_rc_rechecks_after_lock() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX k ON kg NODE LABEL N(k INT64)",
    );
    for (hold, wait, finish, affected, expected) in [
        (
            "MATCH (n:N {k:1}) SET n.v=2",
            "MATCH (n:N {k:1}) WHERE n.v=1 SET n.v=3",
            "COMMIT",
            0,
            2,
        ),
        (
            "MATCH (n:N {k:1}) SET n.v=1",
            "MATCH (n:N {k:1,v:2}) DETACH DELETE n",
            "COMMIT",
            0,
            1,
        ),
        (
            "MATCH (n:N {k:1}) SET n.v=2",
            "MATCH (n:N {k:1}) SET n.copy=n.v",
            "COMMIT",
            1,
            2,
        ),
        (
            "MATCH (n:N {k:1}) SET n.v=2",
            "MATCH (n:N {k:1,v:1}) SET n.v=5",
            "ROLLBACK",
            1,
            5,
        ),
        (
            "MATCH (n:N {k:1}) REMOVE n:N",
            "MATCH (n:N {k:1}) DETACH DELETE n",
            "COMMIT",
            0,
            5,
        ),
    ] {
        query(&e, &mut a, "BEGIN");
        query(&e, &mut a, hold);
        let result = concurrent(&e, &mut a, wait, finish, false).unwrap();
        assert!(
            matches!(result, QueryResponse::OkAffected{affected_rows} if affected_rows==affected),
            "{result:?}"
        );
        if wait.contains("copy") {
            assert_eq!(
                rows(&e, &mut a, "MATCH (n:N {k:1}) RETURN CAST(n.copy AS INT64)"),
                vec![vec![Value::Int(2)]]
            );
            query(&e, &mut a, "MATCH (n:N {k:1}) SET n.v=1");
            continue;
        }
        assert_eq!(
            rows(&e, &mut a, "MATCH (n {k:1}) RETURN CAST(n.v AS INT64)"),
            vec![vec![Value::Int(expected)]]
        );
    }
}

#[test]
fn graph_serializable_combined_match_protects_read_set() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    for indexed in [false, true] {
        if indexed {
            query(
                &e,
                &mut a,
                "CREATE UNIQUE GRAPH INDEX k ON kg NODE LABEL N(k INT64)",
            );
        }
        query(&e, &mut a, "MATCH (n:N) SET n.v=1");
        query(&e, &mut a, "BEGIN");
        query(
            &e,
            &mut a,
            "MATCH (x:N {k:1,v:1}),(y:N {k:2,v:1}) SET x.v=0",
        );
        let result = concurrent(
            &e,
            &mut a,
            "MATCH (x:N {k:1,v:1}),(y:N {k:2,v:1}) SET y.v=0",
            "COMMIT",
            true,
        )
        .unwrap();
        assert!(matches!(
            result,
            QueryResponse::OkAffected { affected_rows: 0 }
        ));
        assert_eq!(
            rows(
                &e,
                &mut a,
                "MATCH (n:N) WHERE n.k<3 RETURN CAST(n.v AS INT64) ORDER BY n.k"
            ),
            vec![vec![Value::Int(0)], vec![Value::Int(1)]]
        );
    }
}

#[test]
fn graph_shortest_filters_only_selected_paths() {
    let (_dir, e, mut a) = fixture();
    for path in [
        "TRAIL (:N {k:1})-[:R]->{1,2}(:N {k:3})",
        "ACYCLIC (:N {k:1})-[:R]->{1,2}(:N {k:3})",
        "WALK (:N {k:1})-[:R]->{0,1}()-[:R]->(:N {k:3})",
    ] {
        let m = format!("MATCH p = ANY SHORTEST {path}");
        assert_eq!(
            rows(&e, &mut a, &format!("{m} RETURN PATH_LENGTH(p)")),
            vec![vec![Value::Int(1)]]
        );
        assert!(rows(
            &e,
            &mut a,
            &format!("{m} WHERE PATH_LENGTH(p)=2 RETURN PATH_LENGTH(p)")
        )
        .is_empty());
        assert!(sql_graph_rows(&e,&mut a,&format!("SELECT h FROM GRAPH_TABLE(kg {m} WHERE PATH_LENGTH(p)=2 COLUMNS(PATH_LENGTH(p) AS h)) g")).rows.is_empty());
    }
}

#[test]
fn graph_deleted_bindings_cannot_be_reused() {
    let (_dir, e, mut a) = fixture();
    query(&e, &mut a, "BEGIN");
    assert_eq!(rows(&e,&mut a,"MATCH (x:N {k:1}), (y:N {k:1}) DETACH DELETE x RETURN COUNT(x),COUNT(y),COUNT(ELEMENT_ID(x))"),vec![vec![Value::Int(0);3]]);
    query(&e, &mut a, "ROLLBACK");
    query(&e, &mut a, "BEGIN");
    query(
        &e,
        &mut a,
        "MATCH (x:N {k:1}) DETACH DELETE x MATCH (x) INSERT (:Log)",
    );
    assert_eq!(
        rows(&e, &mut a, "MATCH (l:Log) RETURN COUNT(*)"),
        vec![vec![Value::Int(0)]]
    );
    query(&e, &mut a, "ROLLBACK");
    assert_eq!(rows(&e,&mut a,"MATCH p=(x:N {k:1})-[es:R]->{1,1}(b:N {k:2}) DETACH DELETE x RETURN COUNT(p),COUNT(es),COUNT(b)"),vec![vec![Value::Int(0),Value::Int(0),Value::Int(1)]]);
}

#[test]
fn graph_scope_and_short_circuit() {
    let (_dir, e, mut a) = fixture();
    for predicate in [
        "FALSE AND n.k=CAST('x' AS INT64)",
        "NOT (TRUE OR n.k=CAST('x' AS INT64))",
    ] {
        assert!(rows(
            &e,
            &mut a,
            &format!("MATCH (n:N) WHERE {predicate} RETURN n.k")
        )
        .is_empty());
    }
    assert!(e
        .execute_with_session(
            &mut a,
            "MATCH (n:N) WHERE TRUE AND n.k=CAST('x' AS INT64) RETURN n.k"
        )
        .is_err());
    assert_eq!(
        rows(
            &e,
            &mut a,
            "MATCH (:N {k:1})-[es:R]->{0,1}(b:N WHERE es IS NOT NULL) RETURN COUNT(*)"
        ),
        vec![vec![Value::Int(3)]]
    );
    assert!(crate::parser::parse_statement(
        "INSERT (x:N {k:10})-[e:R]->(y:N {k:ELEMENT_ID(e)}) RETURN y.k"
    )
    .is_err());
    assert_eq!(
        rows(&e, &mut a, "MATCH (x:N {k:10}) RETURN COUNT(*)"),
        vec![vec![Value::Int(0)]]
    );
}

#[test]
fn graph_grouped_projection_references() {
    let (_dir, e, mut a) = fixture();
    for (expr, alias) in [
        ("COUNT(*)", "c"),
        ("COUNT(DISTINCT n.k)", "d"),
        ("n.k=1", "f"),
    ] {
        let stmt = "MATCH (n:N) RETURN n.k=1 AS f,COUNT(*) AS c,COUNT(DISTINCT n.k) AS d ORDER BY";
        assert_eq!(
            rows(&e, &mut a, &format!("{stmt} {expr}")),
            rows(&e, &mut a, &format!("{stmt} {alias}"))
        );
    }
    assert!(e
        .execute_with_session(&mut a, "MATCH (n:N) RETURN n.k=1, COUNT(*) ORDER BY n.k=2")
        .is_err());
}

#[test]
fn graph_name_length_is_shared() {
    let (_dir, e, mut a) = fixture();
    for size in 51..=54 {
        let name = "g".repeat(size);
        for sql in [
            format!("CREATE GRAPH {name} ANY PROPERTY GRAPH"),
            format!("SESSION SET GRAPH {name}"),
            format!("SELECT * FROM GRAPH_TABLE({name} MATCH (n) COLUMNS(n.k)) g"),
        ] {
            assert_eq!(
                e.execute_with_session(&mut a, &sql).is_ok(),
                size == 51,
                "{sql}"
            );
        }
    }
}

#[test]
fn graph_complex_stale_target_reports_conflict() {
    let (_dir, e, mut a) = fixture();
    query(&e, &mut a, "BEGIN");
    query(&e, &mut a, "MATCH (:N {k:1})-[r:R]->(:N {k:3}) SET r.v=4");
    let result = concurrent(
        &e,
        &mut a,
        "MATCH (:N {k:1})-[r:R]->(:N {k:3}) WHERE r.v IS NULL SET r.v=9",
        "COMMIT",
        false,
    );
    assert_eq!(result.unwrap_err().code(), 1020);
    assert_eq!(
        rows(
            &e,
            &mut a,
            "MATCH (:N {k:1})-[r:R]->(:N {k:3}) RETURN CAST(r.v AS INT64)"
        ),
        vec![vec![Value::Int(4)]]
    );
}

#[test]
fn graph_access_directory_tracks_publication_and_drop() {
    let (_dir, e, mut a) = fixture();
    assert_eq!(
        rows(&e, &mut a, "SHOW GRAPHS"),
        vec![vec![Value::String("kg".into())]]
    );
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX keys ON kg NODE LABEL N(k INT64)",
    );
    query(
        &e,
        &mut a,
        "CREATE GRAPH PROJECTION props ON kg EDGE LABEL R(w)",
    );
    assert_eq!(
        rows(&e, &mut a, "SHOW GRAPH INDEXES ON kg"),
        vec![vec![
            Value::String("keys".into()),
            Value::String("N".into()),
            Value::String("k".into()),
            Value::String("INT64".into()),
            Value::Int(1)
        ]]
    );
    let p = rows(&e, &mut a, "SHOW GRAPH PROJECTIONS ON kg");
    assert_eq!(p[0][0], Value::String("props".into()));
    assert_eq!(p[0][1], Value::String("EDGE".into()));
    assert_eq!(
        p[0][3],
        Value::Json(crate::engine::json::from_serde(&serde_json::json!(["w"])))
    );
    query(&e, &mut a, "DROP GRAPH INDEX keys ON kg");
    query(&e, &mut a, "DROP GRAPH PROJECTION props ON kg");
    assert!(rows(&e, &mut a, "SHOW GRAPH INDEXES ON kg").is_empty());
    assert!(rows(&e, &mut a, "SHOW GRAPH PROJECTIONS ON kg").is_empty());
}

#[test]
fn graph_reductions_and_json_seed_bags() {
    let (_dir, e, mut a) = fixture();
    let json = |v| Value::Json(crate::engine::json::from_serde(&v));
    let r=rows(&e,&mut a,"FOR s IN JSON('[{\"k\":1},{\"k\":1},{\"k\":2}]') MATCH (n:N {k:s.k}) RETURN SUM(n.k),MIN(n.k),MAX(n.k),AVG(n.k),COUNT(*)");
    assert_eq!(
        r,
        vec![vec![
            json(serde_json::json!(4)),
            json(serde_json::json!(1)),
            json(serde_json::json!(2)),
            Value::Double(4.0 / 3.0),
            Value::Int(3)
        ]]
    );
    let r=rows(&e,&mut a,"MATCH (n:N) OPTIONAL MATCH (n)-[:R]->(m:N) RETURN CAST(n.k AS INT64), COUNT(m), AVG(m.k) AS mean ORDER BY AVG(m.k)");
    assert_eq!(
        r,
        vec![
            vec![Value::Int(1), Value::Int(2), Value::Double(2.5)],
            vec![Value::Int(2), Value::Int(1), Value::Double(3.)],
            vec![Value::Int(3), Value::Int(0), Value::Null]
        ]
    );
    assert_eq!(
        rows(
            &e,
            &mut a,
            "FOR x IN JSON('[]') RETURN AVG(x),MIN(x),MAX(x),SUM(x)"
        ),
        vec![vec![Value::Null; 4]]
    );
    for sql in [
        "FOR x IN JSON('[[]]') RETURN x",
        "FOR x IN JSON('bad') RETURN x",
        "FOR x IN [1,'a'] RETURN MAX(x)",
        "FOR x IN [1,TRUE] RETURN SUM(x)",
        "FOR x IN [18446744073709551615,1] RETURN SUM(x)",
        "FOR x IN [1e308,1e308] RETURN SUM(x)",
    ] {
        assert!(e.execute_with_session(&mut a, sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(
            &e,
            &mut a,
            "FOR x IN [NULL,9007199254740993,1] RETURN SUM(x)"
        ),
        vec![vec![json(serde_json::json!(9007199254740994i64))]]
    );
}

#[test]
fn graph_index_selection_and_bounded_input_respect_budget() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    let (_dir, e, mut a) = fixture();
    let keys = (4..=600)
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(",");
    query(
        &e,
        &mut a,
        &format!("FOR i IN [{keys}] INSERT (:N {{k:i,v:1}})"),
    );
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX keys ON kg NODE LABEL N(k INT64)",
    );
    let budget = Arc::new(MemBudget::new(96 * 1024));
    for q in ["MATCH (n:N {v:1,k:422.0}) RETURN CAST(n.k AS INT64)",
        "MATCH (n:N) WHERE n.v=1 AND n.k=422 RETURN CAST(n.k AS INT64)",
        "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) COLUMNS(CAST(n.k AS INT64) AS k)) g WHERE k=422",
        "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) COLUMNS(CAST(n.k AS INT64) AS k)) g WHERE 422=g.k"] {
        let r=with_query_budget(budget.clone(),||sql_graph_rows(&e,&mut a,q));
        assert_eq!(r.rows,vec![vec![Value::Int(422)]]);
        drop(r);
        assert_eq!(budget.used(),0);
    }
    let stmt = format!("FOR a IN [{keys}] FOR b IN [{keys}] MATCH (n:N {{k:3}})");
    for q in [
        format!("{stmt} RETURN n.k LIMIT 2"),
        format!("SELECT k FROM GRAPH_TABLE(kg {stmt} COLUMNS(n.k)) g LIMIT 2"),
    ] {
        let r = with_query_budget(budget.clone(), || sql_graph_rows(&e, &mut a, &q));
        assert_eq!(r.rows.len(), 2);
        drop(r);
        assert_eq!(budget.used(), 0);
    }
    assert_eq!(rows(&e,&mut a,"FOR x IN [1,2] FOR y IN [4,5] MATCH (n:N {k:2}) RETURN CAST(x AS INT64),CAST(y AS INT64) LIMIT 3"),vec![
        vec![Value::Int(1),Value::Int(4)],vec![Value::Int(1),Value::Int(5)],vec![Value::Int(2),Value::Int(4)]]);
    for (limit, offset) in [(2, 0), (3, 4), (1, 2), (0, 1)] {
        let q=format!("SELECT x FROM GRAPH_TABLE(kg FOR i IN [1,2,3,4,5,6,7,8] MATCH (n:N {{k:2}}) COLUMNS(CAST(i AS INT64) AS x)) g LIMIT {limit} OFFSET {offset}");
        assert_eq!(
            sql_graph_rows(&e, &mut a, &q).rows,
            (offset + 1..=offset + limit)
                .map(|k| vec![Value::Int(k)])
                .collect::<Vec<_>>()
        );
    }
    query(&e, &mut a, "INSERT (:M {k:1.9})");
    assert_eq!(sql_graph_rows(&e,&mut a,"SELECT k FROM GRAPH_TABLE(kg MATCH (n:M) COLUMNS(CAST(n.k AS INT64) AS k)) g WHERE k=1").rows,vec![vec![Value::Int(1)]]);
    assert!(sql_graph_rows(&e,&mut a,"SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) RETURN CAST(n.k AS INT64) AS k ORDER BY k LIMIT 1) g WHERE k=422").rows.is_empty());
}

#[test]
fn graph_optional_count_extreme_multiplicity_within_budget() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    let (_dir, e, mut a) = fixture();
    let keys = (0..256)
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(",");
    for (src, dst, label) in [(1, 2, "L"), (2, 3, "T")] {
        query(&e,&mut a,&format!("FOR i IN [{keys}] MATCH (a:N {{k:{src}}}),(b:N {{k:{dst}}}) INSERT (a)-[:{label}]->(b)"));
    }
    let budget = Arc::new(MemBudget::new(1024 * 1024));
    for (label, expected) in [("N", [524288, 524288]), ("Absent", [0, 8])] {
        let q=format!("FOR i IN [1,2,3,4,5,6,7,8] MATCH (a:N {{k:1}}),(b:N {{k:3}}) OPTIONAL MATCH (a)-[:L]->(m:{label})-[:T]->(b) RETURN COUNT(m), COUNT(*)");
        let actual = with_query_budget(budget.clone(), || rows(&e, &mut a, &q));
        assert_eq!(actual, vec![expected.map(Value::Int).to_vec()]);
        assert_eq!(budget.used(), 0);
    }
}

#[test]
fn graph_runtime_metrics_are_actual_and_scoped_to_scan() {
    let (_dir, e, mut s) = fixture();
    query(
        &e,
        &mut s,
        "CREATE UNIQUE GRAPH INDEX key_idx ON kg NODE LABEL N(k INT64)",
    );
    let base="SELECT dst FROM GRAPH_TABLE(kg MATCH (a:N {k:1})-[:R]->(b:N)-[:R]->(c:N) COLUMNS(CAST(c.k AS INT64) AS dst)) g";
    let plan = |s: &mut SessionContext, format: &str, query: &str| {
        let r = sql_graph_rows(&e, s, &format!("EXPLAIN {format} {query}"));
        r.rows
            .into_iter()
            .map(|row| match &row[0] {
                Value::String(v) => v.to_string(),
                Value::Json(v) => crate::engine::json::to_serde(v).unwrap().to_string(),
                v => panic!("plan: {v:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(!plan(&mut s, "FORMAT=JSON", base).contains("graph_runtime"));
    let tree = plan(&mut s, "ANALYZE FORMAT=TREE", base);
    for marker in ["key_idx", "hop=1.1:1->2", "hop=2.1:2->1", "graph rows=1"] {
        assert!(tree.contains(marker), "{marker}: {tree}");
    }
    let text = plan(
        &mut s,
        "ANALYZE FORMAT=JSON",
        "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) COLUMNS(CAST(n.k AS INT64) AS k)) g WHERE k=3",
    );
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    fn trace(v: &serde_json::Value) -> Option<&serde_json::Value> {
        if let Some(t) = v.get("graph_runtime") {
            return Some(t);
        }
        match v {
            serde_json::Value::Object(m) => m.values().find_map(trace),
            serde_json::Value::Array(a) => a.iter().find_map(trace),
            _ => None,
        }
    }
    let t = trace(&value).unwrap_or_else(|| panic!("{text}"));
    assert_eq!(t["indexes"], serde_json::json!(["key_idx"]));
    assert_eq!(t["sql_filter_seeks"], 1);
    assert_eq!(t["index_probes"], 1);
    assert_eq!(t["source_rows"], 1);
    assert_eq!(t["edges_examined"], 0);
}

#[test]
fn graph_ranked_paths_cost_and_hop_semantics() {
    let (_dir, e, mut s) = fixture();
    query(&e, &mut s, "MATCH ()-[e:R]->() SET e.w=2");
    query(&e, &mut s, "MATCH (:N {k:1})-[e:R]->(:N {k:3}) SET e.w=8");
    query(
        &e,
        &mut s,
        "MATCH (a:N {k:1}),(b:N {k:2}) INSERT (a)-[:R {w:1}]->(b),(a)-[:R {w:0}]->(a)",
    );
    let get = |s: &mut SessionContext, mode: &str, tail: &str| {
        rows(&e,s,&format!(
        "MATCH p = {mode} (:N {{k:1}})-[:R]->{{1,3}}(:N {{k:3}}) {tail} RETURN CAST(PATH_COST(p) AS INT64) AS cost, PATH_LENGTH(p) AS hops ORDER BY cost,hops"))
    };
    let pair = |c, h| vec![Value::Int(c), Value::Int(h)];
    assert_eq!(get(&mut s, "ANY CHEAPEST BY w TRAIL", ""), vec![pair(3, 2)]);
    assert_eq!(
        get(&mut s, "CHEAPEST 3 BY w ACYCLIC", ""),
        vec![pair(3, 2), pair(4, 2), pair(8, 1)]
    );
    assert_eq!(
        get(&mut s, "CHEAPEST 3 BY w WALK", ""),
        vec![pair(3, 2), pair(3, 3), pair(4, 2)]
    );
    assert_eq!(
        get(&mut s, "SHORTEST 2 ACYCLIC", ""),
        vec![pair(1, 1), pair(2, 2)]
    );
    assert!(get(&mut s, "ANY CHEAPEST BY w WALK", "WHERE PATH_LENGTH(p)=1").is_empty());
    assert_eq!(rows(&e,&mut s,"MATCH p = ANY CHEAPEST BY w (:N {k:3})-[:R]->{0,3}(:N {k:3}) RETURN PATH_LENGTH(p), CAST(PATH_COST(p) AS INT64)"),vec![pair(0,0)]);
    assert_eq!(sql_graph_rows(&e,&mut s,"SELECT c FROM GRAPH_TABLE(kg MATCH p = CHEAPEST 2 BY w TRAIL (:N {k:1})-[es:R]->{1,2}(:N {k:3}) COLUMNS(CAST(PATH_COST(p) AS INT64) AS c)) g ORDER BY c").rows,vec![vec![Value::Int(3)],vec![Value::Int(4)]]);
    assert_eq!(rows(&e,&mut s,"MATCH (n:N {k:3}) OPTIONAL MATCH p = ANY CHEAPEST BY w (n)-[:R]->{1,2}() RETURN PATH_COST(p)"),vec![vec![Value::Null]]);
}

#[test]
fn graph_ranked_paths_validate_costs_and_release_budget() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    let (_dir, e, mut s) = fixture();
    let q = "MATCH p = ANY CHEAPEST BY w (:N {k:1})-[:R]->{1,2}(:N {k:3}) RETURN PATH_COST(p)";
    for v in [
        "-1",
        "NULL",
        "'bad'",
        "TRUE",
        "1e308",
        "18446744073709551615",
    ] {
        query(&e, &mut s, &format!("MATCH ()-[e:R]->() SET e.w={v}"));
        assert!(e.execute_with_session(&mut s, q).is_err(), "{v}");
    }
    query(&e, &mut s, "MATCH ()-[e:R]->() SET e.w=0.5");
    assert_eq!(
        rows(
            &e,
            &mut s,
            &q.replace(
                "RETURN PATH_COST(p)",
                "RETURN CAST(PATH_COST(p) AS FLOAT64)"
            )
        ),
        vec![vec![Value::Double(0.5)]]
    );
    for mode in [
        "CHEAPEST 0 BY w",
        "SHORTEST 65",
        "CHEAPEST 1 BY w TRAIL ()-[:R]->",
    ] {
        assert!(e
            .execute_with_session(&mut s, &q.replace("ANY CHEAPEST BY w", mode))
            .is_err());
    }
    query(
        &e,
        &mut s,
        "FOR i IN [1,2,3,4,5,6] MATCH (a:N {k:1}) INSERT (a)-[:R {w:1}]->(a)",
    );
    let budget = Arc::new(MemBudget::new(64 * 1024));
    let err = with_query_budget(budget.clone(), || {
        e.execute_with_session(
            &mut s,
            "MATCH p = CHEAPEST 64 BY w TRAIL (:N {k:1})-[e:R]->{1,8}() RETURN PATH_COST(p)",
        )
    })
    .unwrap_err();
    assert_eq!(err.code(), 1037);
    assert_eq!(budget.used(), 0);
}

#[test]
fn graph_relational_seed_preserves_bindings_nulls_and_snapshot() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "CREATE TABLE seed_inputs (pos INT, id INT, score INT)",
    );
    query(
        &e,
        &mut a,
        "INSERT INTO seed_inputs VALUES (1,1,NULL),(2,1,42),(3,NULL,12),(4,2,5)",
    );
    let sql="SELECT pos,score FROM GRAPH_TABLE(kg FOR s IN TABLE(SELECT pos,id AS k,score FROM seed_inputs ORDER BY pos LIMIT 3) MATCH (n:N {k:s.k}) COLUMNS(CAST(s.pos AS INT64) AS pos, CAST(s.score AS INT64) AS score)) g ORDER BY pos";
    query(&e, &mut a, "BEGIN");
    assert_eq!(
        sql_graph_rows(&e, &mut a, sql).rows,
        vec![
            vec![Value::Int(1), Value::Null],
            vec![Value::Int(2), Value::Int(42)]
        ]
    );
    query(&e, &mut a, "DELETE FROM seed_inputs");
    assert!(sql_graph_rows(&e, &mut a, sql).rows.is_empty());
    query(&e, &mut a, "ROLLBACK");
    assert_eq!(sql_graph_rows(&e, &mut a, sql).rows.len(), 2);
    for invalid in ["*", "id AS k,id AS k", "unknown_col", "42"] {
        assert!(
            e.execute_with_session(&mut a, &sql.replace("pos,id AS k,score", invalid))
                .is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn graph_composite_unique_merge_and_recovery() {
    let (dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX pairs ON kg NODE LABEL N(v INT64,k INT64)",
    );
    let lookup = "MATCH (n:N) WHERE n.k=4 AND n.v=1 RETURN ELEMENT_ID(n)";
    let upsert = "MERGE (n:N {k:4,v:1}) RETURN ELEMENT_ID(n)";
    let original = rows(&e, &mut a, upsert);
    assert_eq!(original.len(), 1);
    assert_eq!(rows(&e, &mut a, upsert), original);
    assert_eq!(rows(&e, &mut a, lookup), original);
    assert_eq!(
        e.execute_with_session(&mut a, "INSERT (:N {k:4,v:1})")
            .unwrap_err()
            .code(),
        1062
    );
    query(
        &e,
        &mut a,
        "INSERT (:N {v:1}),(:N {v:1,k:NULL}),(:N {v:2,k:4})",
    );
    query(&e, &mut a, "BEGIN");
    query(&e, &mut a, "MATCH (n:N {k:4,v:1}) SET n.k=8");
    assert!(rows(&e, &mut a, lookup).is_empty());
    assert_eq!(rows(&e, &mut a, &lookup.replace("k=4", "k=8")), original);
    query(&e, &mut a, "ROLLBACK");
    assert_eq!(rows(&e, &mut a, lookup), original);
    for bad in [
        "MERGE (:N {k:4})",
        "MERGE (:N {k:4,v:NULL})",
        "MERGE (:N {k:'4',v:1})",
        "INSERT (:N {v:3,k:'bad'})",
        "CREATE GRAPH INDEX duplicate ON kg NODE LABEL N(k INT64,k INT64)",
        "SELECT * FROM GRAPH_TABLE(kg MERGE (n:N {k:4,v:1}) COLUMNS(n.k)) g",
    ] {
        assert!(e.execute_with_session(&mut a, bad).is_err(), "{bad}");
    }
    query(
        &e,
        &mut a,
        "CREATE GRAPH INDEX groups ON kg NODE LABEL N(v INT64,tag STRING)",
    );
    query(&e, &mut a, "MATCH (n:N) SET n.tag='x'");
    assert_eq!(
        rows(&e, &mut a, "MATCH (n:N {tag:'x',v:1}) RETURN ELEMENT_ID(n)").len(),
        6
    );
    drop(a);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut s = SessionContext::default();
    query(&e, &mut s, "SESSION SET GRAPH kg");
    assert_eq!(rows(&e, &mut s, upsert), original);
    assert_eq!(rows(&e, &mut s, lookup), original);
    let sql="EXPLAIN ANALYZE FORMAT=TREE SELECT * FROM GRAPH_TABLE(kg MATCH (n:N {k:4,v:1}) COLUMNS(n.k)) g";
    assert!(format!("{:?}", sql_graph_rows(&e, &mut s, sql).rows).contains("pairs"));
}

#[test]
fn graph_merge_string_boundaries_and_atomicity() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX names ON kg NODE LABEL T(a STRING,b STRING)",
    );
    query(
        &e,
        &mut a,
        "INSERT (:T {a:'ab',b:'c'}),(:T {a:'a',b:'bc'}),(:T {a:'',b:'abc'})",
    );
    let batch="FOR s IN JSON('[{\"a\":\"abc\",\"b\":\"\"},{\"a\":\"abc\",\"b\":\"\"}]') MERGE (n:T {a:s.a,b:s.b}) SET n.v=1 RETURN ELEMENT_ID(n)";
    let got = rows(&e, &mut a, batch);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0], got[1]);
    assert_eq!(rows(&e, &mut a, batch), got);
    query(
        &e,
        &mut a,
        "CREATE UNIQUE GRAPH INDEX simple ON kg NODE LABEL N(k INT64)",
    );
    assert!(e
        .execute_with_session(&mut a, "FOR i IN [8,NULL] MERGE (n:N {k:i})")
        .is_err());
    assert!(rows(&e, &mut a, "MATCH (n:N {k:8}) RETURN n").is_empty());
    assert_eq!(
        rows(&e, &mut a, "MERGE (n:N {k:3}) RETURN CAST(n.v AS INT64)"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn graph_analyze_degrees_and_expired_statistics() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "MATCH (a:N {k:1}),(b:N {k:2}) INSERT (a)-[:R]->(a),(a)~[:R]~(b),(a)~[:R]~(a)",
    );
    let data = rows(&e, &mut a, "ANALYZE GRAPH kg");
    let Value::Json(v) = &data[0][0] else {
        panic!("missing statistics")
    };
    let v = crate::engine::json::to_serde(v).unwrap();
    let n = &v["labels"]["N"];
    assert_eq!(v["directed_edges"], 4);
    assert_eq!(v["undirected_edges"], 2);
    assert_eq!(n["nodes"], 3);
    assert_eq!(n["outgoing"]["maximum"], 3);
    assert_eq!(n["either"]["total"], 10);
    assert_eq!(n["properties"]["k"]["distinct"], 3);
    assert_eq!(n["properties"]["v"]["max_frequency"], 3);
    let sql = "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N) COLUMNS(CAST(n.k AS INT64) AS k)) g";
    let plan = sql_graph_rows(&e, &mut a, &format!("EXPLAIN FORMAT=TREE {sql}"));
    assert!(format!("{:?}", plan.rows).contains("rows=3"), "{plan:?}");
    query(&e, &mut a, "INSERT (:N {k:4})");
    assert_eq!(sql_graph_rows(&e, &mut a, sql).rows.len(), 4);
    query(&e, &mut a, "BEGIN");
    assert!(e.execute_with_session(&mut a, "ANALYZE GRAPH kg").is_err());
    query(&e, &mut a, "ROLLBACK");
    query(&e, &mut a, "DROP GRAPH kg");
    open_graph(&e, &mut a);
    assert!(sql_graph_rows(&e, &mut a, sql).rows.is_empty());
}

#[test]
fn graph_statistics_cost_skew_without_pruning() {
    let (_dir, e, mut a) = fixture();
    query(
        &e,
        &mut a,
        "FOR i IN [10,11,12,13,14,15,16] INSERT (:N {k:i,v:1})",
    );
    query(&e, &mut a, "MATCH (n:N {k:2}) SET n.v=2");
    let sql = "SELECT k FROM GRAPH_TABLE(kg MATCH (n:N {v:2}) COLUMNS(CAST(n.k AS INT64) AS k)) g";
    query(&e, &mut a, "ANALYZE GRAPH kg");
    for (value, want) in [(1, 9), (2, 1)] {
        let statement = sql.replace("v:2", &format!("v:{value}"));
        let plan = sql_graph_rows(&e, &mut a, &format!("EXPLAIN FORMAT=TREE {statement}"));
        assert!(
            format!("{:?}", plan.rows).contains(&format!("rows={want})")),
            "{plan:?}"
        );
        assert_eq!(sql_graph_rows(&e, &mut a, &statement).rows.len(), want);
    }
    query(&e, &mut a, "MATCH (n:N) SET n.v=2");
    assert_eq!(sql_graph_rows(&e, &mut a, sql).rows.len(), 10);
}

#[test]
fn graph_range_create_drop_rebuild_and_recover() {
    let (dir, e, mut a) = fixture();
    query(&e, &mut a, "MATCH ()-[e:R]->() SET e.w=9007199254740993");
    let out = "MATCH (:N {k:1})-[e:R WHERE e.w>9007199254740992]->(n:N) RETURN COUNT(e)";
    let incoming = "MATCH (:N {k:3})<-[e:R WHERE e.w>9007199254740992]-(n:N) RETURN COUNT(e)";
    let initial = vec![vec![Value::Int(2)]];
    assert_eq!(rows(&e, &mut a, out), initial);
    for dir in ["IN", "OUT"] {
        let ddl = format!("CREATE GRAPH RANGE INDEX ON kg EDGE {dir} (w)");
        query(&e, &mut a, &ddl);
        assert!(e.execute_with_session(&mut a, &ddl).is_err());
    }
    assert_eq!(rows(&e, &mut a, "SHOW GRAPH RANGE INDEXES ON kg").len(), 2);
    assert_eq!(rows(&e, &mut a, out), initial);
    assert_eq!(rows(&e, &mut a, incoming), initial);
    query(&e, &mut a, "BEGIN");
    query(&e, &mut a, "MATCH ()-[e:R]->() SET e.w=0");
    assert_eq!(rows(&e, &mut a, out), vec![vec![Value::Int(0)]]);
    query(&e, &mut a, "ROLLBACK");
    assert_eq!(rows(&e, &mut a, out), initial);
    query(&e, &mut a, "DROP GRAPH RANGE INDEX ON kg EDGE IN (w)");
    assert_eq!(rows(&e, &mut a, incoming), initial);
    assert!(e
        .execute_with_session(&mut a, "DROP GRAPH RANGE INDEX ON kg EDGE IN (w)")
        .is_err());
    query(&e, &mut a, "CREATE GRAPH RANGE INDEX ON kg EDGE IN (w)");
    assert!(e
        .execute_with_session(&mut a, "CREATE INDEX exposed ON __wb_graph_kg (g_id)")
        .is_err());
    drop(a);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut a = SessionContext::default();
    query(&e, &mut a, "SESSION SET GRAPH kg");
    assert_eq!(rows(&e, &mut a, "SHOW GRAPH RANGE INDEXES ON kg").len(), 2);
    assert_eq!(rows(&e, &mut a, incoming), initial);
    assert_eq!(rows(&e, &mut a, out), initial);
}

#[test]
fn graph_retirement_honors_snapshot_name_reuse_and_restart() {
    let (dir, e, mut a) = fixture();
    let create = "CREATE UNIQUE GRAPH INDEX keys ON kg NODE LABEL N(k INT64)";
    let projection = "CREATE GRAPH PROJECTION fields ON kg NODE LABEL N(v)";
    query(&e, &mut a, create);
    query(&e, &mut a, projection);
    let db = e.database();
    let count = |role| {
        let snap = db.begin_read_only_txn().unwrap();
        let n = db
            .scan_rows_with_storage("test.__wb_graph_kg", snap)
            .unwrap()
            .into_iter()
            .filter(|(_, r)| r.values[1] == Value::UInt(role))
            .count();
        db.rollback_txn(snap.txn_id).unwrap();
        n
    };
    let snap = db.begin_read_only_txn().unwrap();
    let (_view, guard) = db.session_statement_view_with_guard(
        snap.txn_id,
        crate::storage::IsolationLevel::RepeatableRead,
        None,
        true,
    );
    query(&e, &mut a, "DROP GRAPH INDEX keys ON kg");
    query(&e, &mut a, "DROP GRAPH PROJECTION fields ON kg");
    assert!(rows(&e, &mut a, "SHOW GRAPH INDEXES ON kg").is_empty());
    assert!(rows(&e, &mut a, "SHOW GRAPH PROJECTIONS ON kg").is_empty());
    query(&e, &mut a, create);
    query(&e, &mut a, projection);
    for _ in 0..4 {
        crate::engine::executor::graph::purge_retired(db);
    }
    assert_eq!(count(9), 6);
    assert_eq!(count(5), 2);
    drop(guard);
    db.rollback_txn(snap.txn_id).unwrap();
    for _ in 0..24 {
        crate::engine::executor::graph::purge_retired(db);
    }
    assert_eq!(count(9), 3);
    assert_eq!(count(5), 1);
    assert_eq!(count(7), 1);
    assert_eq!(
        e.execute_with_session(&mut a, "INSERT (:N {k:1})")
            .unwrap_err()
            .code(),
        1062
    );
    query(&e, &mut a, "DROP GRAPH INDEX keys ON kg");
    drop(a);
    drop(e);
    let e = open_strict_test_engine(dir.path());
    let mut b = SessionContext::default();
    query(&e, &mut b, "SESSION SET GRAPH kg");
    assert!(rows(&e, &mut b, "SHOW GRAPH INDEXES ON kg").is_empty());
    assert_eq!(rows(&e, &mut b, "SHOW GRAPH PROJECTIONS ON kg").len(), 1);
    query(&e, &mut b, create);
    assert_eq!(rows(&e, &mut b, "MATCH (n:N {k:2}) RETURN n").len(), 1);
}

#[test]
fn graph_runtime_accounts_for_all_parallel_range_probes() {
    let (_dir, e, mut a) = fixture();
    for i in (0..256).step_by(32) {
        let keys = (i..i + 32)
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(",");
        query(
            &e,
            &mut a,
            &format!("FOR k IN [{keys}] INSERT (a:Seed {{k:k}})-[:E {{w:1}}]->(b:Doc {{k:k}})"),
        );
    }
    query(
        &e,
        &mut a,
        "CREATE GRAPH PROJECTION props ON kg NODE LABEL Doc (k)",
    );
    query(&e, &mut a, "CREATE GRAPH RANGE INDEX ON kg EDGE OUT (w)");
    let sql="EXPLAIN ANALYZE FORMAT=TREE SELECT * FROM GRAPH_TABLE(kg MATCH (:Seed)-[e:E WHERE e.w>0]->(m:Doc) COLUMNS(CAST(m.k AS INT64) AS k)) g";
    let text = format!("{:?}", sql_graph_rows(&e, &mut a, sql).rows);
    for marker in [
        "probes=256 ",
        "edges=256 ",
        "projections=256 ",
        "hop=1.1:256->256 examined=256",
    ] {
        assert!(text.contains(marker), "{marker}: {text}");
    }
    assert!(!text.contains("delta_batches=0 "), "{text}");
}

#[path = "regression.rs"]
mod regression;
