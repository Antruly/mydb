//! Cross-path regression tests for name binding, equality domains and outer preservation.
use super::support::{execute_materialized, result_rows};
use super::*;

struct Fixture {
    engine: StorageQueryEngine,
    session: SessionContext,
    _dir: tempfile::TempDir,
}
impl Fixture {
    fn new(ddl: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut f = Self {
            engine: open_test_engine(dir.path()),
            session: SessionContext::default(),
            _dir: dir,
        };
        for q in ddl {
            f.execute(q).unwrap();
        }
        f
    }
    fn execute(&mut self, sql: &str) -> Result<QueryResponse, QueryError> {
        execute_materialized(&self.engine, &mut self.session, sql)
    }
    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        result_rows(self.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
    }
    fn tree(&mut self, sql: &str) -> String {
        self.rows(&format!("EXPLAIN FORMAT=TREE {sql}"))[0][0].to_display_string()
    }
}
#[test]
fn shadowed_inner_alias_does_not_turn_in_into_a_tautology() {
    let mut f = Fixture::new(&[
        "CREATE TABLE lhs(id INT PRIMARY KEY)",
        "CREATE TABLE rhs(id INT PRIMARY KEY)",
        "INSERT INTO lhs VALUES(1),(2)",
        "INSERT INTO rhs VALUES(11),(12)",
    ]);
    for name in ["lhs", "test.lhs", "lhs AS lhs"] {
        let sql =
            format!("SELECT lhs.id FROM {name} WHERE lhs.id IN (SELECT lhs.id FROM rhs AS lhs)");
        assert!(f.rows(&sql).is_empty(), "{sql}");
        assert!(!f.tree(&sql).is_empty());
    }
    f.execute(
        "PREPARE p FROM 'SELECT lhs.id FROM lhs WHERE lhs.id IN (SELECT lhs.id FROM rhs AS lhs)'",
    )
    .unwrap();
    assert!(f.rows("EXECUTE p").is_empty());
    f.execute("INSERT INTO rhs VALUES(2)").unwrap();
    assert_eq!(f.rows("EXECUTE p"), vec![vec![Value::Int(2)]]);
}
#[test]
fn partition_keys_have_order_and_output_is_projected_once() {
    let mut f = Fixture::new(&[]);
    for (name, keys) in [("l", "x,y"), ("r", "y,x"), ("t", "x,y")] {
        f.execute(&format!("CREATE TABLE {name}(x INT,y INT) PARTITION BY RANGE COLUMNS({keys}) (PARTITION p0 VALUES LESS THAN(10,10),PARTITION p1 VALUES LESS THAN(MAXVALUE,MAXVALUE))")).unwrap();
        f.execute(&format!(
            "INSERT INTO {name} VALUES (1,20),(21,2),(1,1),(20,20)"
        ))
        .unwrap();
    }
    for table in ["r", "t"] {
        for kind in ["INNER", "LEFT", "FULL"] {
            let sql=format!("SELECT /*+ ORDERED HASH_JOIN(l,{table}) */ l.x,{table}.y FROM l {kind} JOIN {table} ON l.x={table}.x AND l.y={table}.y AND l.x=(SELECT {table}.x) ORDER BY l.x,{table}.y");
            let tree = f.tree(&sql);
            assert_eq!(
                tree.contains("partition_wise: true"),
                table == "t",
                "{tree}"
            );
            assert_eq!(
                f.rows(&sql),
                [(1, 1), (1, 20), (20, 20), (21, 2)]
                    .map(|(x, y)| vec![Value::Int(x), Value::Int(y)]),
                "{sql}"
            );
        }
    }
}
fn text_fixture() -> Fixture {
    Fixture::new(&[
        "CREATE TABLE s(id INT PRIMARY KEY,k VARCHAR(8) COLLATE utf8mb4_0900_ai_ci)",
        "CREATE TABLE t(id INT PRIMARY KEY,k VARCHAR(8) COLLATE utf8mb4_0900_ai_ci)",
        "CREATE TABLE u(id INT PRIMARY KEY,k VARCHAR(8) COLLATE utf8mb4_bin)",
        "INSERT INTO s VALUES(1,'A'),(2,'é'),(3,NULL),(4,'z')",
        "INSERT INTO t VALUES(1,'a'),(2,'e'),(3,NULL),(4,'z')",
        "INSERT INTO u SELECT * FROM t",
    ])
}
#[test]
fn expression_hash_keys_use_the_comparison_collation_with_residuals() {
    let mut f = text_fixture();
    for p in [
        "s.k COLLATE utf8mb4_bin=t.k",
        "s.k=t.k COLLATE utf8mb4_bin",
        "s.k COLLATE utf8mb4_bin=t.k AND s.id=t.id",
    ] {
        for rest in ["", " AND s.id=(SELECT s.id+0*t.id)"] {
            let sql =
                format!("SELECT /*+ ORDERED HASH_JOIN(s,t) */ s.id FROM s JOIN t ON {p}{rest}");
            assert_eq!(f.rows(&sql), vec![vec![Value::Int(4)]], "{sql}");
        }
    }
    let sql="SELECT /*+ ORDERED HASH_JOIN(s,t) */ s.id FROM s JOIN t ON s.k COLLATE utf8mb4_bin<=>t.k AND s.id=(SELECT s.id+0*t.id) ORDER BY s.id";
    assert_eq!(f.rows(sql), vec![vec![Value::Int(3)], vec![Value::Int(4)]]);
}
#[test]
fn identity_lateral_preserves_preceding_join_domain() {
    let mut f = text_fixture();
    for source in ["s JOIN u ON s.k=u.k", "u JOIN s ON u.k=s.k"] {
        let sql =
            format!("SELECT s.id FROM {source} JOIN LATERAL (SELECT s.id AS x) l ON l.x=s.id");
        assert_eq!(f.rows(&sql), vec![vec![Value::Int(4)]], "{sql}");
    }
}
#[test]
fn decimal_probe_of_double_uses_sql_equality() {
    let mut f = Fixture::new(&[
        "CREATE TABLE d(k DECIMAL(24,3), KEY ix(k))",
        "CREATE TABLE f(k DOUBLE, KEY ix(k))",
        "INSERT INTO d VALUES(9007199254740993),(-9007199254740993),(1.5),(NULL)",
        "INSERT INTO f VALUES(9007199254740992),(-9007199254740992),(1.5)",
    ]);
    for h in ["INDEX_NLJ(f)", "HASH_JOIN(d,f)", "NL_JOIN(d,f)", ""] {
        let sql = format!("SELECT /*+ ORDERED {h} */ d.k,f.k FROM d LEFT JOIN f ON d.k=f.k");
        let rows = f.rows(&sql);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.iter().filter(|r| r[1] != Value::Null).count(),
            3,
            "{sql}: {rows:?}"
        );
    }
}
#[test]
fn full_lateral_must_preserve_unmatched_inputs_or_reject_dependency() {
    let mut f = Fixture::new(&[
        "CREATE TABLE l(id INT PRIMARY KEY)",
        "INSERT INTO l VALUES(1),(2)",
    ]);
    let sql = "SELECT l.id,t.x FROM l FULL JOIN LATERAL (SELECT 10 AS x) t ON FALSE";
    let rows = f.rows(sql);
    assert_eq!(rows.len(), 3);
    assert!(rows.contains(&vec![Value::Null, Value::Int(10)]));
    let dependent = "SELECT l.id,t.x FROM l FULL JOIN LATERAL (SELECT l.id AS x) t ON FALSE";
    for prefix in ["", "EXPLAIN "] {
        assert_eq!(
            f.execute(&format!("{prefix}{dependent}"))
                .unwrap_err()
                .code(),
            1235
        );
    }
}
#[test]
fn empty_lateral_binds_columns_without_running_the_body() {
    let mut f = Fixture::new(&[
        "CREATE TABLE e(id INT)",
        "CREATE TABLE b(id INT)",
        "INSERT INTO b VALUES(1),(2)",
    ]);
    for kind in ["INNER", "LEFT"] {
        let sql=format!("SELECT e.id,l.x FROM e {kind} JOIN LATERAL (SELECT (SELECT id FROM b WHERE e.id IS NULL) AS x) l ON TRUE");
        let QueryResponse::ResultSet(rs) = f.execute(&sql).unwrap() else {
            panic!()
        };
        assert_eq!(rs.columns.len(), 2);
        assert!(rs.rows.is_empty());
        f.execute("INSERT INTO e VALUES(NULL)").unwrap();
        assert_eq!(f.execute(&sql).unwrap_err().code(), 1242);
        f.execute("DELETE FROM e").unwrap();
    }
}
#[test]
fn vector_grace_io_visible_in_status() {
    with_test_env(
        &[
            ("WB_HASH_JOIN_MAX_BUILD_ROWS", Some("2")),
            ("WB_HASH_JOIN_GRACE_PARTITIONS", Some("4")),
            ("WB_HASH_JOIN_GRACE_MAX_DEPTH", Some("1")),
        ],
        || {
            let mut f = Fixture::new(&[
                "CREATE TABLE l(k INT,v INT)",
                "CREATE TABLE r(k INT,v INT)",
                "INSERT INTO l SELECT IF(n%6=0,NULL,1),n%4 FROM generate_series(0,23) AS g(n)",
                "INSERT INTO r SELECT IF(n%6=0,NULL,1),n%4 FROM generate_series(0,17) AS g(n)",
            ]);
            let metrics = |f: &mut Fixture| {
                f.rows("SELECT metric_value FROM information_schema.wb_engine_status WHERE metric_name IN ('hash_join_spill_bytes','hash_join_spill_read_bytes') ORDER BY metric_name").into_iter().map(|r|r[0].to_display_string().parse::<u64>().unwrap()).collect::<Vec<_>>()
            };
            let before = metrics(&mut f);
            let sql="SELECT /*+ ORDERED HASH_JOIN(l,r) */ l.v,r.v FROM l LEFT JOIN r ON l.k=r.k AND l.v>r.v";
            assert_eq!(f.rows(sql).len(), 124);
            let after = metrics(&mut f);
            let explain = f.rows(&format!("EXPLAIN ANALYZE {sql}"))[0][0].to_display_string();
            assert!(explain.contains("spill_bytes_read="), "{explain}");
            let total = metrics(&mut f);
            for (idx, field) in ["spill_bytes=", "spill_bytes_read="].iter().enumerate() {
                let bytes = explain
                    .split_once(field)
                    .unwrap()
                    .1
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                assert_eq!(bytes, total[idx] - after[idx], "{explain}");
            }
            assert_eq!(after.len(), 2);
            assert!(
                before.iter().zip(&after).all(|(a, b)| b > a),
                "{before:?} -> {after:?}"
            );
        },
    );
}

#[test]
fn dml_candidates_keep_source_order_outer_rows_and_rollback() {
    let mut f = Fixture::new(&[
        "CREATE TABLE a(id INT PRIMARY KEY,k INT,v INT)",
        "CREATE TABLE b(id INT PRIMARY KEY,k INT,v INT)",
        "INSERT INTO a SELECT n,IF(n=100,NULL,n),0 FROM generate_series(1,100) AS g(n)",
        "INSERT INTO b SELECT n,IF(n=100,NULL,(n+1) DIV 2),n FROM generate_series(1,100) AS g(n)",
        "START TRANSACTION",
        "UPDATE a LEFT JOIN b ON b.k=a.k SET a.v=COALESCE(b.v,-1)",
    ]);
    assert_eq!(
        f.rows("SELECT v FROM a WHERE id IN (1,2,51,100) ORDER BY id"),
        [1, 3, -1, -1].map(|n| vec![Value::Int(n)])
    );
    f.execute("DELETE a FROM a JOIN b ON a.k=b.k").unwrap();
    assert_eq!(f.rows("SELECT COUNT(*) FROM a"), vec![vec![Value::Int(50)]]);
    f.execute("ROLLBACK").unwrap();
    assert_eq!(
        f.rows("SELECT COUNT(*) FROM a WHERE v=0"),
        vec![vec![Value::Int(100)]]
    );
}

#[test]
fn lateral_analyze_reports_input_before_on() {
    let mut f = Fixture::new(&[
        "CREATE TABLE a(id INT)",
        "CREATE TABLE b(k INT)",
        "INSERT INTO a VALUES(1),(2),(3)",
        "INSERT INTO b VALUES(1),(1),(2)",
    ]);
    let sql =
        "SELECT a.id,d.k FROM a LEFT JOIN LATERAL (SELECT k FROM b WHERE b.k=a.id) d ON d.k=2";
    let json: serde_json::Value = serde_json::from_str(
        &f.rows(&format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))[0][0].to_display_string(),
    )
    .unwrap();
    assert_eq!(json["query_block"]["actual_rows"], 3);
    let stats = &json["query_block"]["dependent_derived"];
    assert_eq!(stats["loops"], 3);
    assert_eq!(stats["rows_consumed"], 3);
    assert_eq!(stats["max_rows_per_loop"], 2);
    f.execute("DELETE FROM a").unwrap();
    assert!(f.rows(&format!("EXPLAIN ANALYZE {sql}"))[0][0]
        .to_display_string()
        .contains("rows_consumed=0 loops=0"));
}

#[test]
fn nullable_integer_anti_tracks_empty_null_and_duplicates() {
    let mut f = Fixture::new(&[
        "CREATE TABLE a(id INT,k INT)",
        "CREATE TABLE b(k INT)",
        "INSERT INTO a VALUES(1,NULL),(2,-3),(3,7)",
    ]);
    let q = "SELECT k NOT IN(SELECT k FROM b) FROM a ORDER BY id";
    let one = Value::Int(1);
    let zero = Value::Int(0);
    let null = Value::Null;
    assert_eq!(f.rows(q), vec![vec![one.clone()]; 3]);
    f.execute("INSERT INTO b VALUES(NULL)").unwrap();
    assert_eq!(f.rows(q), vec![vec![null.clone()]; 3]);
    f.execute("INSERT INTO b VALUES(-3),(-3)").unwrap();
    assert_eq!(
        f.rows(q),
        vec![vec![null.clone()], vec![zero.clone()], vec![null.clone()]]
    );
    f.execute("DELETE FROM b WHERE k IS NULL").unwrap();
    assert_eq!(f.rows(q), vec![vec![null], vec![zero], vec![one]]);
}

#[test]
fn repeated_ranges_recheck_residuals_before_null_extension() {
    let mut f = Fixture::new(&[
        "CREATE TABLE o(id INT PRIMARY KEY,k INT)",
        "CREATE TABLE i(id INT PRIMARY KEY,k INT,v INT,KEY ix(k))",
        "INSERT INTO o SELECT n,IF(n=100,NULL,n%4) FROM generate_series(1,100) g(n)",
        "INSERT INTO i SELECT n,n%4,n FROM generate_series(1,100) g(n)",
    ]);
    let q = |hint: &str| {
        format!("SELECT /*+ ORDERED {hint} */ o.id,i.v FROM o LEFT JOIN i ON i.k>=o.k AND i.k<o.k+1 AND i.v<o.id ORDER BY o.id,i.v")
    };
    let fast = q("INDEX_NLJ(i)");
    assert!(f.tree(&fast).to_lowercase().contains("index nested loop"));
    assert_eq!(f.rows(&fast), f.rows(&q("NL_JOIN(o,i)")));
}
