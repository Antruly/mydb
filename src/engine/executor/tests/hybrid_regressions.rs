//! Differential checks against standalone SQL and the MySQL diagnostics area.
use super::*;

fn fixture() -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE u(id INT PRIMARY KEY,a INT,b INT)")
        .unwrap();
    engine
        .execute("INSERT INTO u VALUES(1,2,1),(2,1,2),(8,0,8),(9,9,0)")
        .unwrap();
    (dir, engine)
}

fn compare(engine: &StorageQueryEngine, branch: &str, expected: &[&[i64]]) {
    let reference = query(engine, branch);
    assert_eq!(
        reference.rows,
        expected
            .iter()
            .map(|r| r.iter().copied().map(Value::Int).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        "{branch}"
    );
    let sql = format!(
        "SELECT * FROM (({branch}) RRF ({branch}) WITH (SCORE_DETAILS=TRUE)) h ORDER BY best_rank"
    );
    let fused = query(engine, &sql);
    assert_eq!(fused.rows.len(), reference.rows.len(), "{branch}");
    for (offset, (row, plain)) in fused.rows.iter().zip(&reference.rows).enumerate() {
        let rank = offset as u64 + 1;
        assert_eq!(&row[..plain.len()], plain, "{branch}");
        assert_eq!(row[plain.len() + 1], Value::UInt(rank));
        assert_eq!(row[plain.len() + 2], Value::UInt(2));
        let details: serde_json::Value =
            serde_json::from_str(&row.last().unwrap().to_display_string()).unwrap();
        assert_eq!(details[0]["rank"], rank);
        assert_eq!(details[1]["rank"], rank);
    }
}

#[test]
fn hybrid_rrf_derived_aliases_survive_planning_materialization_and_join() {
    let (_dir, engine) = fixture();
    compare(
        &engine,
        "SELECT a FROM (SELECT id,a FROM u) d(a,id) ORDER BY a LIMIT 2",
        &[&[1], &[2]],
    );
    compare(
        &engine,
        "SELECT k FROM (SELECT id FROM u) d(k) ORDER BY k DESC LIMIT 2",
        &[&[9], &[8]],
    );
    compare(
        &engine,
        "SELECT u.id FROM u JOIN (SELECT id,a FROM u) d(a,id) ON u.id=d.a ORDER BY u.id LIMIT 4",
        &[&[1], &[2], &[8], &[9]],
    );
    let branch="WITH c AS (SELECT id,a FROM u) SELECT k FROM (SELECT id,a FROM c) d(k,x) WHERE x>1 ORDER BY k DESC LIMIT 3";
    compare(&engine, branch, &[&[9], &[1]]);
    let tree = query(
        &engine,
        &format!("EXPLAIN ANALYZE FORMAT=TREE ({branch}) RRF ({branch}) WITH(WEIGHTS=(0,1))"),
    );
    assert!(tree.rows[0][0]
        .to_display_string()
        .contains("rrf_inputs=[0, 2]"));
    for names in ["(k,k)", "(k)"] {
        let bad = format!("(SELECT id FROM u ORDER BY id LIMIT 1) RRF (SELECT k FROM (SELECT id,a FROM u) d{names} ORDER BY k LIMIT 0)");
        assert!(engine.execute(&bad).is_err(), "{bad}");
    }
}

#[test]
fn hybrid_rrf_order_ordinal_binds_once() {
    let (_dir, engine) = fixture();
    compare(
        &engine,
        "SELECT a AS b,b AS a FROM u ORDER BY 1 DESC LIMIT 1",
        &[&[9, 0]],
    );
    compare(&engine, "SELECT 42 AS k ORDER BY 1 LIMIT 1", &[&[42]]);
    for position in [0, 2] {
        let sql = format!("(SELECT id FROM u ORDER BY {position} LIMIT 1) RRF (SELECT id FROM u ORDER BY id LIMIT 1)");
        assert!(matches!(engine.execute(&sql),Err(e) if e.code()==1054));
    }
}

#[test]
fn hybrid_rrf_order_nested_alias_obeys_source_precedence() {
    let (_dir, engine) = fixture();
    compare(
        &engine,
        "SELECT a AS x FROM u ORDER BY x+0 DESC LIMIT 1",
        &[&[9]],
    );
    compare(
        &engine,
        "SELECT a AS b FROM u ORDER BY b+0 DESC LIMIT 1",
        &[&[0]],
    );
    compare(
        &engine,
        "WITH c AS (SELECT a FROM u) SELECT a AS x FROM c ORDER BY ABS(x) LIMIT 2",
        &[&[0], &[1]],
    );
}

#[test]
fn hybrid_rrf_window_identity_metadata_matches_inactive_branches() {
    let (_dir, engine) = fixture();
    for fun in ["ROW_NUMBER()", "RANK()", "DENSE_RANK()", "NTILE(4)"] {
        let branch =
            format!("SELECT k FROM (SELECT {fun} OVER(ORDER BY a) k FROM u) d ORDER BY k LIMIT 2");
        for (weights, limit) in [("1,0", 2), ("0,1", 2), ("1,1", 0)] {
            let right = branch.replace("LIMIT 2", &format!("LIMIT {limit}"));
            let sql = format!("SELECT k,match_count FROM (({branch}) RRF ({right}) WITH(WEIGHTS=({weights}))) h ORDER BY k");
            let rows = query(&engine, &sql);
            assert_ne!(
                rows.columns[0].source.flags & crate::mysql::protocol::UNSIGNED_FLAG,
                0,
                "{sql}"
            );
            assert_eq!(rows.rows.len(), 2);
            for (i, row) in rows.rows.iter().enumerate() {
                assert_eq!(row[0].to_display_string(), (i + 1).to_string(), "{sql}");
                assert_eq!(row[1], Value::UInt(1));
            }
        }
    }
}

#[test]
fn hybrid_rrf_explanations_check_subquery_volatility_recursively() {
    let (_dir, engine) = fixture();
    let fusion = |order: &str| {
        format!("(SELECT id FROM u ORDER BY {order} LIMIT 4) RRF (SELECT id FROM u ORDER BY id LIMIT 0) WITH(SCORE_DETAILS=TRUE)")
    };
    for order in [
        "(SELECT RAND())",
        "(SELECT RAND()+u.id*0)",
        "(SELECT MAX(a) FROM u WHERE RAND()>0)",
    ] {
        assert!(
            matches!(engine.execute(&fusion(order)), Err(e) if e.code()==1235),
            "{order}"
        );
    }
    let result = query(
        &engine,
        &fusion("(SELECT MAX(x.a) FROM u x WHERE x.id=u.id)"),
    );
    assert_eq!(result.rows[0][0], Value::Int(8));
}

#[test]
fn hybrid_rrf_analyze_zero_skips_inputs_but_checks_schema() {
    let (_dir, engine) = fixture();
    let sql="SELECT * FROM ((SELECT CAST(NULL AS SIGNED) AS id ORDER BY id LIMIT 1) RRF (SELECT CAST(1 AS SIGNED) AS id ORDER BY id LIMIT 1)) h LIMIT 0";
    for fmt in ["TREE", "JSON"] {
        let analyzed = format!("EXPLAIN ANALYZE FORMAT={fmt} {sql}");
        let text = query(&engine, &analyzed).rows[0][0].to_display_string();
        if fmt == "TREE" {
            assert!(text.contains("never executed"), "{text}");
        } else {
            serde_json::from_str::<serde_json::Value>(&text).unwrap();
        }
        assert!(engine
            .execute(&analyzed.replace("CAST(NULL AS SIGNED)", "CAST(NULL AS CHAR(2))"))
            .is_err());
    }
}

#[test]
fn hybrid_rrf_warnings_survive_derived_and_details_exactly_once() {
    let (_dir, engine) = fixture();
    let mut session = SessionContext::default();
    for details in ["FALSE", "TRUE"] {
        for (denominator, count) in [("id-1", 1), ("(id-1)*(id-2)", 2)] {
            let source = format!("(SELECT id FROM u ORDER BY 1/({denominator}) LIMIT 4) RRF (SELECT id FROM u ORDER BY id LIMIT 0) WITH(SCORE_DETAILS={details})");
            for sql in [
                source.clone(),
                format!("SELECT * FROM ({source}) d"),
                format!("SELECT id FROM ({source}) d"),
                format!("WITH c AS (SELECT * FROM ({source}) d) SELECT id FROM c"),
            ] {
                engine.execute_with_session(&mut session, &sql).unwrap();
                assert_eq!(
                    session.warnings.iter().filter(|w| w.code() == 1365).count(),
                    count,
                    "{sql}"
                );
                engine
                    .execute_with_session(&mut session, "SELECT 1")
                    .unwrap();
                assert_eq!(session.warning_count(), 0);
            }
        }
    }
}

fn find_work<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find_work(v, key))),
        serde_json::Value::Array(list) => list.iter().find_map(|v| find_work(v, key)),
        _ => None,
    }
}

#[test]
fn hybrid_rrf_analyze_distinguishes_empty_disabled_and_duplicate_sources() {
    let (_dir, engine) = table_engine();
    let sql="EXPLAIN ANALYZE FORMAT=JSON (SELECT grp FROM rrft ORDER BY id LIMIT 3) RRF (SELECT grp FROM rrft WHERE id<0 ORDER BY id LIMIT 3) RRF (SELECT grp FROM rrft ORDER BY id LIMIT 0) RRF (SELECT grp FROM rrft ORDER BY id LIMIT 3) WITH(WEIGHTS=(1,1,1,0))";
    let text = query(&engine, sql).rows[0][0].to_display_string();
    let plan: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rrf = find_work(&plan, "rrf").unwrap();
    assert_eq!(rrf["input_rows"], serde_json::json!([3, 0, 0, 0]));
    assert_eq!(rrf["unique_rows"], serde_json::json!([2, 0, 0, 0]));
    let branches = &rrf["branches"];
    assert_eq!(branches[0]["duplicate_rows"], 1);
    for (i, expected) in ["executed", "empty", "zero_limit", "zero_weight"]
        .iter()
        .enumerate()
    {
        assert_eq!(branches[i]["status"], *expected);
        assert!(
            branches[i]["elapsed_ms"].as_f64().unwrap()
                >= branches[i]["source_ms"].as_f64().unwrap()
        );
    }
}

#[test]
fn hybrid_rrf_dot_similarity_and_distance_explain_their_sign() {
    let (_dir, engine) = table_engine();
    for (expr, higher) in [
        ("DOT_PRODUCT(v,TO_VECTOR('[1,0]')) DESC", true),
        ("INNER_PRODUCT(v,TO_VECTOR('[1,0]')) DESC", true),
        ("-DOT_PRODUCT(v,TO_VECTOR('[1,0]'))", false),
        ("v <#> TO_VECTOR('[1,0]')", false),
    ] {
        let sql=format!("(SELECT id FROM rrft ORDER BY {expr} LIMIT 1) RRF (SELECT id FROM rrft ORDER BY id LIMIT 0) WITH (SCORE_DETAILS=TRUE)");
        let result = query(&engine, &sql);
        let details: serde_json::Value =
            serde_json::from_str(&result.rows[0][4].to_display_string()).unwrap();
        assert_eq!(details[0]["ranker"]["metric"], "DOT", "{expr}");
        assert_eq!(details[0]["ranker"]["higher_is_better"], higher);
        assert_eq!(
            details[0]["ordered_values"][0]["value"].as_f64(),
            Some(if higher { 2.0 } else { -2.0 })
        );
    }
}

#[test]
fn hybrid_rrf_secondary_order_avoids_dead_ann_work_and_keeps_ties() {
    use crate::engine::executor::tests::vector_type::HnswEnv;
    let _env = HnswEnv::set(&[
        ("WB_HNSW_BRUTE_THRESHOLD", "0"),
        ("WB_HNSW_BRUTE_FILTER_ROWS", "0"),
    ]);
    let (_dir, engine) = fixture();
    engine
        .execute("CREATE TABLE dense(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    let values = (1..=256)
        .rev()
        .map(|id| format!("({id},'[{},1]')", id % 17))
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO dense VALUES {values}"))
        .unwrap();
    for (algo, options, hint) in [
        ("HNSW", "m=4,ef_construction=32", "HNSW_EF(32)"),
        ("IVF", "nlist=8,kmeans_iters=3", "IVF_NPROBE(2)"),
    ] {
        engine
            .execute(&format!(
                "CREATE INDEX vx ON dense(v) USING {algo} WITH({options})"
            ))
            .unwrap();
        let sql=format!("(SELECT /*+ {hint} */ id FROM dense WHERE id>17 ORDER BY L2_DISTANCE(v,TO_VECTOR('[0,1]')) LIMIT 5) RRF (SELECT id FROM u ORDER BY id LIMIT 0) WITH(SCORE_DETAILS=TRUE)");
        let exact = query(&engine, &sql.replace(hint, "NO_VECTOR_INDEX"));
        let rows = query(&engine, &sql).rows;
        assert_eq!(rows, exact.rows);
        assert_eq!(
            rows.iter()
                .map(|r| r[0].to_display_string())
                .collect::<Vec<_>>(),
            ["34", "51", "68", "85", "102"]
        );
        let text = query(&engine, &format!("EXPLAIN ANALYZE FORMAT=JSON {sql}")).rows[0][0]
            .to_display_string();
        let plan: serde_json::Value = serde_json::from_str(&text).unwrap();
        let stats = find_work(&plan, "filtered_vector_work").expect("indexed ordered branch");
        assert_eq!(stats["secondary_preflights"], 1, "{algo} {stats}");
        assert_eq!(stats["ann_candidates"], 0);
        assert_eq!(stats["exact_fallbacks"], 1);
        if algo == "IVF" {
            let text = query(
                &engine,
                &format!(
                    "EXPLAIN ANALYZE FORMAT=JSON {}",
                    sql.replace(hint, "IVF_NPROBE(8)")
                ),
            )
            .rows[0][0]
                .to_display_string();
            let plan: serde_json::Value = serde_json::from_str(&text).unwrap();
            let stats = find_work(&plan, "filtered_vector_work").unwrap();
            assert_eq!(stats["secondary_preflights"], 0);
            assert_eq!(stats["lists_probed"], 8);
        }
        engine.execute("DROP INDEX vx ON dense").unwrap();
    }
}
