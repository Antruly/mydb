use super::support::{execute_materialized, result_rows};
use super::*;

fn fixture() -> (tempfile::TempDir, StorageQueryEngine, SessionContext) {
    let root = crate::util::file::test_temp_dir().join("sql-operator-contract");
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::tempdir_in(root).unwrap();
    let db = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for sql in [
        "CREATE TABLE w(id INT PRIMARY KEY,n INT, s VARCHAR(32),d DECIMAL(28,4),KEY ix(n))",
        "INSERT INTO w VALUES (1,3,'9007199254740992',9007199254740992),(2,NULL,'9007199254740993',9007199254740993),(3,3,'a',NULL),(4,7,'A',0)",
    ] { execute_materialized(&db,&mut s,sql).unwrap(); }
    (dir, db, s)
}

fn rows(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    result_rows(execute_materialized(db, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")))
}

fn plan(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> String {
    rows(db, s, &format!("EXPLAIN ANALYZE {sql}"))
        .iter()
        .flatten()
        .map(Value::to_display_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn zero_column_filter_keeps_three_valued_logic() {
    let (_dir, db, mut s) = fixture();
    for predicate in [
        "0",
        "NULL",
        "NOT EXISTS(SELECT id FROM w)",
        "(SELECT 0)",
        "1=2",
    ] {
        let sql = format!("SELECT 1 HAVING {predicate} UNION ALL SELECT 2");
        assert_eq!(rows(&db, &mut s, &sql), vec![vec![Value::Int(2)]], "{sql}");
    }
    for sql in [
        "SELECT 1 HAVING 0 INTERSECT SELECT 1",
        "SELECT 1 HAVING 0 EXCEPT SELECT 2",
        "SELECT ROW_NUMBER() OVER() HAVING 0",
    ] {
        assert!(rows(&db, &mut s, sql).is_empty(), "{sql}");
    }
    assert_eq!(
        rows(&db, &mut s, "SELECT 1 HAVING 1 UNION ALL SELECT 2").len(),
        2
    );
    assert_eq!(
        execute_materialized(
            &db,
            &mut s,
            "SELECT 1 HAVING (SELECT id FROM w) UNION ALL SELECT 2"
        )
        .unwrap_err()
        .code(),
        1242
    );
}

#[test]
fn zero_column_filter_preserves_write_set() {
    let (_dir, db, mut s) = fixture();
    let read = "SELECT id,n FROM w ORDER BY id";
    let before = rows(&db, &mut s, read);
    for (write, check, id) in [
        (
            "INSERT INTO w(id) SELECT 100 HAVING 0 UNION ALL SELECT 101",
            "SELECT id FROM w WHERE id>=100",
            101,
        ),
        (
            "UPDATE w SET n=128 WHERE id IN (SELECT 1 HAVING 0 UNION ALL SELECT 2)",
            "SELECT id FROM w WHERE n=128",
            2,
        ),
        (
            "DELETE FROM w WHERE id IN (SELECT 1 HAVING 0 UNION ALL SELECT 2)",
            "SELECT id FROM w WHERE id<=2",
            1,
        ),
    ] {
        execute_materialized(&db, &mut s, "START TRANSACTION").unwrap();
        execute_materialized(&db, &mut s, write).unwrap();
        assert_eq!(
            rows(&db, &mut s, check),
            vec![vec![Value::Int(id)]],
            "{write}"
        );
        execute_materialized(&db, &mut s, "ROLLBACK").unwrap();
        assert_eq!(rows(&db, &mut s, read), before);
    }
}

#[test]
fn window_locks_are_taken_before_frames() {
    let (_dir, db, mut a) = fixture();
    let mut b = SessionContext::default();
    for mode in ["FOR UPDATE", "FOR SHARE"] {
        for s in [&mut a, &mut b] {
            execute_materialized(&db, s, "START TRANSACTION").unwrap();
        }
        let sql = format!("SELECT id,ROW_NUMBER() OVER (ORDER BY id) FROM w WHERE id=1 {mode}");
        assert_eq!(rows(&db, &mut a, &sql).len(), 1);
        assert_eq!(
            execute_materialized(&db, &mut b, "SELECT id FROM w WHERE id=1 FOR UPDATE NOWAIT")
                .unwrap_err()
                .code(),
            3572
        );
        for s in [&mut a, &mut b] {
            execute_materialized(&db, s, "ROLLBACK").unwrap();
        }
    }
    for s in [&mut a, &mut b] {
        execute_materialized(&db, s, "START TRANSACTION").unwrap();
    }
    rows(&db, &mut a, "SELECT id FROM w WHERE id=1 FOR UPDATE");
    let query="SELECT x.id,ROW_NUMBER() OVER(ORDER BY x.id),COUNT(*) OVER() FROM w x WHERE x.id<=3 ORDER BY x.id";
    assert_eq!(
        execute_materialized(&db, &mut b, &format!("{query} FOR UPDATE NOWAIT"))
            .unwrap_err()
            .code(),
        3572
    );
    let values = rows(
        &db,
        &mut b,
        &format!("{query} LIMIT 1 FOR UPDATE SKIP LOCKED"),
    );
    assert_eq!(
        values,
        vec![vec![Value::Int(2), Value::Int(1), Value::Int(2)]]
    );
    for s in [&mut a, &mut b] {
        execute_materialized(&db, s, "ROLLBACK").unwrap();
    }
}

#[test]
fn membership_preserves_exact_decimal_context() {
    let (_dir, db, mut s) = fixture();
    let q="SELECT a.s=b.d,a.s IN(b.d),a.s IN(SELECT d FROM w WHERE id=2),a.s=(SELECT d FROM w WHERE id=2),a.s NOT IN(SELECT d FROM w WHERE id IN(2,3)) FROM w a CROSS JOIN w b WHERE a.id<=2 AND b.id=2 ORDER BY a.id";
    let mut first = vec![Value::Int(0); 4];
    first.push(Value::Null);
    let mut second = vec![Value::Int(1); 4];
    second.push(Value::Int(0));
    assert_eq!(rows(&db, &mut s, q), vec![first, second]);
}

#[test]
fn finite_range_excludes_null_suffix_without_losing_peers() {
    let (_dir, db, mut s) = fixture();
    for order in [
        "n DESC",
        "n ASC",
        "CAST(n AS DECIMAL(12,2)) DESC",
        "n+0 DESC",
    ] {
        let sql=format!("SELECT COUNT(*) OVER(ORDER BY {order} RANGE BETWEEN 1 PRECEDING AND 2 FOLLOWING) FROM w ORDER BY id");
        assert_eq!(
            rows(&db, &mut s, &sql),
            [2, 1, 2, 1].map(|n| vec![Value::Int(n)]),
            "{sql}"
        );
    }
    assert_eq!(rows(&db,&mut s,"SELECT COUNT(*) OVER(ORDER BY n DESC RANGE BETWEEN 1 PRECEDING AND 2 FOLLOWING) FROM w WHERE id<=2"),vec![vec![Value::Int(1)];2]);
}

#[test]
fn having_keeps_regular_alias_in_window_query() {
    let (_dir, db, mut s) = fixture();
    for sql in [
        "SELECT id AS z,ROW_NUMBER() OVER(ORDER BY id) FROM w HAVING z=1",
        "SELECT id+0 AS z,ROW_NUMBER() OVER(ORDER BY id) FROM w HAVING z=1",
    ] {
        assert_eq!(
            rows(&db, &mut s, sql),
            vec![vec![Value::Int(1), Value::Int(1)]]
        );
        assert!(plan(&db, &mut s, sql).contains("rows=1"));
    }
    assert_eq!(
        execute_materialized(
            &db,
            &mut s,
            "SELECT id,ROW_NUMBER() OVER() AS z FROM w HAVING z=1"
        )
        .unwrap_err()
        .code(),
        3594
    );
}

#[test]
fn analyze_source_free_derived_replays_the_correct_relation() {
    let (_dir, db, mut s) = fixture();
    for (sql, n) in [
        ("SELECT * FROM (SELECT 1 AS id) t", 1),
        (
            "SELECT * FROM JSON_TABLE('[1,2]','$[*]' COLUMNS(n INT PATH '$')) AS t",
            2,
        ),
    ] {
        assert_eq!(rows(&db, &mut s, sql).len(), n);
        let actual = plan(&db, &mut s, sql);
        assert!(actual.contains(&format!("rows={n} loops=")), "{actual}");
    }
}

#[test]
fn grouping_workers_respect_plan_limit() {
    let (_dir, db, mut s) = fixture();
    for q in [
        "CREATE TABLE g(id INT PRIMARY KEY,k INT,n INT)",
        "INSERT INTO g SELECT v,v%127,(v*17)%503 FROM generate_series(1,12000) t(v)",
        "ANALYZE TABLE g",
    ] {
        execute_materialized(&db, &mut s, q).unwrap();
    }
    for (hint, cap) in [("NO_PARALLEL", 1), ("PARALLEL(2)", 2), ("PARALLEL(3)", 3)] {
        for expr in [
            "n,k WITH ROLLUP",
            "GROUPING SETS ((n,k),(n),())",
            "GROUPING SETS ((k),(n),())",
        ] {
            let text = plan(
                &db,
                &mut s,
                &format!("SELECT /*+ {hint} FULL_SCAN(g) */ n,k,COUNT(*) FROM g GROUP BY {expr}"),
            );
            for part in text.split("workers=").skip(1) {
                let n = part
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                assert!(n <= cap, "{hint}: {text}");
            }
        }
    }
}

#[test]
fn lateral_series_reports_real_bindings_and_no_static_execution() {
    let (_dir, db, mut s) = fixture();
    let sql="SELECT a.id,t.v FROM w a JOIN LATERAL generate_series(1,a.id) AS t(v) ON t.v>1 ORDER BY a.id,t.v LIMIT 3";
    assert_eq!(rows(&db, &mut s, sql).len(), 3);
    let text = plan(&db, &mut s, sql);
    for expected in [
        "rows=3",
        "loops=4",
        "rows_consumed=10",
        "max_rows_per_loop=4",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    let tree = rows(&db, &mut s, &format!("EXPLAIN FORMAT=TREE {sql}"));
    assert!(tree[0][0].to_display_string().contains("LATERAL"));
    let json = rows(&db, &mut s, &format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"));
    let parsed: serde_json::Value = serde_json::from_str(&json[0][0].to_display_string()).unwrap();
    assert_eq!(parsed["query_block"]["dependent_series"]["loops"], 4);
}

#[test]
fn moving_frames_match_independent_rows_with_gaps_and_nulls() {
    let (_dir, db, mut s) = fixture();
    for frame in [
        "RANGE BETWEEN 1 PRECEDING AND CURRENT ROW",
        "GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW",
        "RANGE BETWEEN 1 PRECEDING AND 1 PRECEDING",
        "RANGE BETWEEN 1 FOLLOWING AND 2 FOLLOWING",
        "RANGE BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE CURRENT ROW",
    ] {
        let sql = |arg: &str| {
            format!("SELECT id,SUM({arg}) OVER z,COUNT({arg}) OVER z,AVG({arg}) OVER z,MIN({arg}) OVER z,MAX({arg}) OVER z FROM w WINDOW z AS (ORDER BY id {frame}) ORDER BY id")
        };
        let reference = rows(
            &db,
            &mut s,
            &sql("CASE WHEN n IS NULL THEN NULL ELSE n END"),
        );
        assert_eq!(rows(&db, &mut s, &sql("n+0")), reference, "{frame}");
    }
}

#[test]
fn locking_using_preserves_coalesced_columns() {
    let (_dir, db, mut s) = fixture();
    let mut other = SessionContext::default();
    for q in [
        "CREATE TABLE z(id INT PRIMARY KEY)",
        "INSERT INTO z VALUES(1),(3)",
        "BEGIN",
    ] {
        execute_materialized(&db, &mut s, q).unwrap();
    }
    let v = rows(
        &db,
        &mut s,
        "SELECT id FROM w JOIN z USING(id) ORDER BY id FOR UPDATE",
    );
    assert_eq!(v, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
    execute_materialized(&db, &mut other, "BEGIN").unwrap();
    assert_eq!(
        execute_materialized(
            &db,
            &mut other,
            "SELECT id FROM z WHERE id=3 FOR UPDATE NOWAIT"
        )
        .unwrap_err()
        .code(),
        3572
    );
    for c in [&mut s, &mut other] {
        execute_materialized(&db, c, "ROLLBACK").unwrap();
    }
}

#[test]
fn ordered_grouping_preserves_duplicate_and_empty_sets() {
    let (_dir, db, mut s) = fixture();
    let query =
        "SELECT n,GROUPING(n),COUNT(*) FROM w GROUP BY GROUPING SETS ((n),(),()) ORDER BY 2,1";
    let counts = rows(&db, &mut s, query);
    assert_eq!(counts.len(), 5, "{counts:?}");
    assert_eq!(counts[0], vec![Value::Null, Value::Int(0), Value::Int(1)]);
    assert_eq!(
        &counts[3..],
        &vec![vec![Value::Null, Value::Int(1), Value::Int(4)]; 2]
    );
    execute_materialized(&db, &mut s, "DELETE FROM w").unwrap();
    assert_eq!(
        rows(&db, &mut s, query),
        vec![vec![Value::Null, Value::Int(1), Value::Int(0)]; 2]
    );
}

#[test]
fn calc_found_rows_replays_only_requested_page_after_spill() {
    with_test_env(&[("WB_CTE_SPILL_THRESHOLD_MB", Some("0"))], || {
        let (_dir, db, mut s) = fixture();
        let page = rows(
            &db,
            &mut s,
            "SELECT SQL_CALC_FOUND_ROWS id,n FROM w ORDER BY id LIMIT 2 OFFSET 1",
        );
        assert_eq!(
            page,
            vec![
                vec![Value::Int(2), Value::Null],
                vec![Value::Int(3), Value::Int(3)]
            ]
        );
        assert_eq!(
            rows(&db, &mut s, "SELECT FOUND_ROWS()")[0][0].to_display_string(),
            "4"
        );
        assert_eq!(rows(&db,&mut s,"SELECT SQL_CALC_FOUND_ROWS id FROM w UNION ALL SELECT id FROM w ORDER BY id LIMIT 2").len(),2);
        assert_eq!(
            rows(&db, &mut s, "SELECT FOUND_ROWS()")[0][0].to_display_string(),
            "8"
        );
    });
}

#[test]
fn covering_mixed_distinct_respects_column_collation() {
    let (_dir, db, mut s) = fixture();
    for (table, collation, count) in [
        ("pad_text", "utf8mb4_general_ci", 2),
        ("raw_text", "utf8mb4_bin", 4),
    ] {
        for q in [format!("CREATE TABLE {table}(id INT PRIMARY KEY, word VARCHAR(20) CHARACTER SET utf8mb4 COLLATE {collation}, KEY word_ix(word))"),format!("INSERT INTO {table} VALUES(1,'a'),(2,'A'),(3,'á'),(4,NULL),(5,'a '),(6,'b')")]{
            execute_materialized(&db,&mut s,&q).unwrap();
        }
        let sql = format!("SELECT COUNT(*),COUNT(DISTINCT word) FROM {table}");
        let control = sql.replacen("SELECT ", &format!("SELECT /*+ FULL_SCAN({table}) */ "), 1);
        let actual = rows(&db, &mut s, &sql);
        assert_eq!(actual, rows(&db, &mut s, &control), "{collation}");
        assert_eq!(actual, vec![vec![Value::Int(6), Value::Int(count)]]);
        let text =
            rows(&db, &mut s, &format!("EXPLAIN FORMAT=TREE {sql}"))[0][0].to_display_string();
        assert!(text.contains("aggregate_access=covering"), "{text}");
    }
}

#[test]
fn nested_json_large_root_resets_ordinality_and_null_complements() {
    let (_dir, db, mut s) = fixture();
    let array = (1..=33000)
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let source = format!(
        r#"JSON_TABLE('[{{"x":[{array}],"y":[7]}},{{}}]', '$[*]' COLUMNS (p FOR ORDINALITY, NESTED PATH '$.x[*]' COLUMNS (o FOR ORDINALITY, x INT PATH '$'), NESTED PATH '$.y[*]' COLUMNS(y INT PATH '$'))) jt"#
    );
    let actual = rows(
        &db,
        &mut s,
        &format!("SELECT p,o,x,y FROM {source} LIMIT 4 OFFSET 32998"),
    );
    let wire = actual
        .iter()
        .map(|row| row.iter().map(Value::to_display_string).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    assert_eq!(
        wire,
        vec![
            vec!["1", "32999", "32999", "NULL"],
            vec!["1", "33000", "33000", "NULL"],
            vec!["1", "NULL", "NULL", "7"],
            vec!["2", "NULL", "NULL", "NULL"]
        ]
    );
}

#[test]
fn graph_wide_projection_spools_before_residuals() {
    with_test_env(&[("WB_CTE_SPILL_THRESHOLD_MB", Some("0"))], || {
        let (_dir, db, mut s) = fixture();
        let values = (1..=2051)
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(",");
        for q in [
            "CREATE GRAPH kg ANY PROPERTY GRAPH",
            "SESSION SET GRAPH kg",
            &format!("FOR k IN [{values}] INSERT (:N {{k:k}})"),
            "SESSION RESET GRAPH",
        ] {
            execute_materialized(&db, &mut s, q).unwrap();
        }
        let q="SELECT k FROM GRAPH_TABLE (test.kg MATCH (n:N) COLUMNS (CAST(n.k AS INT64) AS k)) g WHERE k%1024=1 ORDER BY k";
        assert_eq!(
            rows(&db, &mut s, q),
            vec![
                vec![Value::Int(1)],
                vec![Value::Int(1025)],
                vec![Value::Int(2049)]
            ]
        );
    });
}

#[test]
fn set_empty_branch_validates_schema_before_open() {
    let (_dir, db, mut s) = fixture();
    for op in ["UNION ALL", "INTERSECT", "EXCEPT ALL"] {
        let q = format!("SELECT id FROM w WHERE 0 {op} SELECT n,id FROM w WHERE 0");
        assert_eq!(
            execute_materialized(&db, &mut s, &q).unwrap_err().code(),
            1222,
            "{q}"
        );
    }
}

#[test]
fn locking_windows_reject_unrepeatable_scans_and_unsupported_analyze() {
    let (_dir, db, mut s) = fixture();
    for q in [
        "SELECT id,ROW_NUMBER() OVER(ORDER BY id) FROM w WHERE RAND()>0.4 FOR UPDATE",
        "EXPLAIN ANALYZE SELECT id,ROW_NUMBER() OVER(ORDER BY id) FROM w FOR SHARE",
    ] {
        assert_eq!(
            execute_materialized(&db, &mut s, q).unwrap_err().code(),
            1235,
            "{q}"
        );
    }
    assert_eq!(rows(&db, &mut s, "SELECT 1"), vec![vec![Value::Int(1)]]);
}

#[test]
fn explain_aggregate_json_disambiguates_strategy_and_physical_limit() {
    let (_dir, db, mut s) = fixture();
    for (q, fields) in [
        (
            "SELECT MIN(id) FROM w",
            vec!["aggregate_access", "boundary"],
        ),
        (
            "SELECT COUNT(*),SUM(n) FROM w",
            vec!["aggregate_access", "covering"],
        ),
        (
            "SELECT /*+ NO_PARALLEL */ n,COUNT(*) FROM w GROUP BY n WITH ROLLUP",
            vec!["grouping_strategy", "worker_limit", "blocking"],
        ),
    ] {
        let text = rows(&db, &mut s, &format!("EXPLAIN FORMAT=JSON {q}"))[0][0].to_display_string();
        serde_json::from_str::<serde_json::Value>(&text).unwrap();
        for key in fields {
            assert!(text.contains(key), "{q} {text}");
        }
    }
}
