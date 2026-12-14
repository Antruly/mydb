//! Regression tests for automatic flattening of an aggregate over a grouped
//! derived table (`src/planner/flatten.rs`).
//!
//! Each test parses real SQL and asserts the rewritten AST. The group-key
//! proof uses the catalog, so a small in-memory engine provides the tables.

use super::*;
use crate::engine::executor::StorageQueryEngine;
use crate::storage::{DurabilityMode, StartupValidationMode, StorageConfig};
use std::time::Duration;

fn test_engine(dir: &std::path::Path) -> StorageQueryEngine {
    StorageQueryEngine::open_with_storage_config_without_background_workers(
        dir,
        StorageConfig {
            durability: DurabilityMode::Memory,
            checkpoint_interval: Duration::from_millis(60_000),
            checkpoint_wal_bytes: 64 * 1024 * 1024,
            lock_wait: Duration::from_millis(1_000),
            group_commit_window: Duration::from_micros(0),
            wal_segment_bytes: 64 * 1024 * 1024,
            buffer_pool_pages: 512,
            buffer_pool_io_threads: 1,
            buffer_pool_prefetch_pages: 0,
            undo_retention: Duration::from_millis(60_000),
            heap_update_reserve_bytes: 2048,
            startup_validation: StartupValidationMode::Off,
            startup_validate_indexes: false,
        },
    )
    .unwrap()
}

fn parse_select(sql: &str) -> Select {
    let crate::parser::Statement::Select(select) =
        crate::parser::parse_statement(sql).unwrap_or_else(|err| panic!("parse failed: {err}"))
    else {
        panic!("expected SELECT: {sql}");
    };
    select
}

fn tables_engine() -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine(dir.path());
    engine
        .execute("CREATE TABLE t (k INT, x INT, y INT, a INT, b INT, k2 INT)")
        .unwrap();
    (dir, engine)
}

fn flatten_sql(db: &crate::storage::Database, sql: &str) -> (Select, usize) {
    let mut select = parse_select(sql);
    let applied = flatten_grouped_derived(db, &mut select);
    (select, applied)
}

fn projection_exprs(select: &Select) -> Vec<(&Expr, Option<&str>)> {
    select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, alias } => (expr, alias.as_deref()),
            other => panic!("unexpected projection item: {other:?}"),
        })
        .collect()
}

fn is_sum_of(expr: &Expr, column: &str) -> bool {
    let Expr::Function {
        name,
        args,
        distinct: false,
    } = expr
    else {
        return false;
    };
    if !name.eq_ignore_ascii_case("SUM") || args.len() != 1 {
        return false;
    }
    match &args[0] {
        Expr::Identifier(name) => name.eq_ignore_ascii_case(column),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .is_some_and(|name| name.eq_ignore_ascii_case(column)),
        _ => false,
    }
}

fn contains_sum_over(expr: &Expr, column: &str) -> bool {
    let mut found = false;
    crate::parser::visit::any_expr_matching(
        expr,
        |node| {
            if is_sum_of(node, column) {
                found = true;
            }
            false
        },
        |_| true,
    );
    found
}

#[test]
fn flattens_sum_over_grouped_case_key_and_rollup() {
    let (_dir, engine) = tables_engine();
    let db = engine.db_for_tests();
    let (select, applied) = flatten_sql(
        db,
        "SELECT COALESCE(k2, '合计') AS name, \
                SUM(amount) AS amount, \
                SUM(passAmount) AS passAmount, \
                CASE WHEN SUM(amount) = 0 THEN 0 \
                     ELSE CONCAT(0 + CAST(TRUNCATE(SUM(passAmount) / SUM(amount) * 100, 2) AS CHAR), '%') \
                END AS passRatio \
         FROM (SELECT CASE WHEN k IS NULL THEN '未知' ELSE k END AS k2, \
                      SUM(x) AS amount, \
                      SUM(y) AS passAmount \
               FROM t GROUP BY k) b \
         GROUP BY k2 WITH ROLLUP",
    );
    assert_eq!(applied, 1, "one aggregate-over-derived block must collapse");
    assert!(
        select.derived.is_none(),
        "the grouped derived table must be removed"
    );
    assert_eq!(select.from.len(), 1);
    assert_eq!(select.from[0].name, "t");
    assert_eq!(select.group_by_modifier, GroupByModifier::Rollup);
    assert_eq!(select.group_by.len(), 1);
    let Expr::Case {
        conditions,
        results,
        else_result,
        ..
    } = &select.group_by[0]
    else {
        panic!(
            "group key must be the inner CASE expression: {:?}",
            select.group_by[0]
        );
    };
    assert!(
        matches!(&conditions[0], Expr::IsNull(inner) if matches!(&**inner, Expr::Identifier(name) if name == "k"))
    );
    assert!(matches!(&results[0], Expr::Literal(Literal::String(value)) if value == "未知"));
    assert!(matches!(
        else_result.as_deref(),
        Some(Expr::Identifier(name)) if name == "k"
    ));

    let items = projection_exprs(&select);
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].1, Some("name"));
    assert_eq!(items[1].1, Some("amount"));
    assert!(is_sum_of(items[1].0, "x"), "SUM(amount) must become SUM(x)");
    assert_eq!(items[2].1, Some("passAmount"));
    assert!(
        is_sum_of(items[2].0, "y"),
        "SUM(passAmount) must become SUM(y)"
    );
    assert_eq!(items[3].1, Some("passRatio"));
    let Expr::Case { conditions, .. } = &items[3].0 else {
        panic!("ratio must stay a CASE expression");
    };
    assert!(contains_sum_over(&conditions[0], "x"));
    assert!(contains_sum_over(&items[3].0, "y"));
    // No aggregate over an inner aggregate alias may survive.
    assert!(!contains_sum_over(&items[1].0, "amount"));
    assert!(!contains_sum_over(&items[2].0, "passAmount"));

    // The collapsed query must be a valid single-source aggregate: planning it
    // through the normal planner path must succeed while the outer modifier
    // stays ROLLUP on the merged block.
    let _planned = plan_select(db, &select).expect("merged select plans");
    assert_eq!(select.group_by_modifier, GroupByModifier::Rollup);
}

#[test]
fn flattens_qualified_references_and_two_level_chain() {
    let (_dir, engine) = tables_engine();
    let (select, applied) = flatten_sql(
        engine.db_for_tests(),
        "SELECT d.k, SUM(d.total) AS total \
         FROM (SELECT k, SUM(subtotal) AS total \
               FROM (SELECT k, SUM(x) AS subtotal FROM t GROUP BY k) s \
               GROUP BY k) d \
         GROUP BY d.k",
    );
    assert_eq!(
        applied, 2,
        "a chain of two grouped derived tables collapses"
    );
    assert!(select.derived.is_none());
    let items = projection_exprs(&select);
    assert_eq!(items.len(), 2);
    assert!(matches!(items[0].0, Expr::Identifier(name) if name == "k"));
    assert!(is_sum_of(items[1].0, "x"));
    assert_eq!(items[1].1, Some("total"));
}

#[test]
fn flatten_collapses_only_supported_shapes() {
    let cases = [
        // HAVING on the outer block.
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k HAVING SUM(v) > 0",
        // DISTINCT on the outer block.
        "SELECT DISTINCT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k",
        // LIMIT on the outer block.
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k LIMIT 10",
        // Outer aggregate other than SUM-over-SUM.
        "SELECT k, AVG(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k",
        // Outer SUM over a plain (non-aggregate) derived column.
        "SELECT k, SUM(k) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k",
        // Outer aggregate argument is not the bare derived alias.
        "SELECT k, SUM(v + 1) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k",
        // Outer joins another relation.
        "SELECT d.k, SUM(d.v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d JOIN t u ON u.k = d.k GROUP BY d.k",
        // Outer WHERE filter.
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d WHERE k > 0 GROUP BY k",
        // Inner HAVING.
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k HAVING SUM(x) > 0) d GROUP BY k",
        // Inner DISTINCT.
        "SELECT k, SUM(v) FROM (SELECT DISTINCT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k",
        // Inner LIMIT.
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k LIMIT 5) d GROUP BY k",
        // Inner ROLLUP: its extra super-aggregate rows must not be re-summed.
        "SELECT k2, SUM(v) FROM (SELECT k AS k2, SUM(x) AS v FROM t GROUP BY k WITH ROLLUP) d GROUP BY k2",
        // Outer CUBE modifier (only ROLLUP is preserved by the rewrite).
        "SELECT k, SUM(v) FROM (SELECT k, SUM(x) AS v FROM t GROUP BY k) d GROUP BY k WITH CUBE",
        // Non-grouped derived column is used as the outer group key.
        "SELECT a, SUM(v) FROM (SELECT b AS a, SUM(x) AS v FROM t GROUP BY k) d GROUP BY a",
        // Inner grouped column is passed through but the outer key is a bare
        // non-grouped column (hidden-column semantics).
        "SELECT k, SUM(v) FROM (SELECT k, a AS other, SUM(x) AS v FROM t GROUP BY k) d GROUP BY other",
    ];
    let (_dir, engine) = tables_engine();
    for sql in cases {
        let (select, applied) = flatten_sql(engine.db_for_tests(), sql);
        assert_eq!(applied, 0, "must not rewrite: {sql}");
        assert!(
            select.derived.is_some(),
            "derived table must survive: {sql}"
        );
    }
}

#[test]
fn inlines_plain_derived_between_grouped_layers() {
    let (_dir, engine) = tables_engine();
    let (select, applied) = flatten_sql(
        engine.db_for_tests(),
        "SELECT k2, SUM(amount) AS total \
         FROM ( \
             SELECT k AS k2, SUM(x) AS amount \
             FROM (SELECT k AS k2, x AS x FROM t) v \
             GROUP BY k \
         ) b \
         GROUP BY k2",
    );
    assert_eq!(applied, 2, "plain v is inlined, then b is flattened");
    assert!(select.derived.is_none());
    assert_eq!(select.from.len(), 1);
    assert_eq!(select.from[0].name, "t");
    let items = projection_exprs(&select);
    assert_eq!(items.len(), 2);
    assert!(matches!(items[1].0, Expr::Function { name, .. } if name.eq_ignore_ascii_case("SUM")));
    assert!(
        contains_sum_over(items[1].0, "x"),
        "outer SUM must reach the base column x"
    );
}

#[test]
fn inlining_main_source_keeps_join_derived_columns_qualified() {
    let (_dir, engine) = tables_engine();
    for ddl in [
        "CREATE TABLE c_inspect_status (testing_times VARCHAR(16), serial_number VARCHAR(16), sf_times INT, safe_result INT, ep_recheck DATETIME NULL, state_sf VARCHAR(4))",
        "CREATE TABLE c_vehicle_login_info (testing_times VARCHAR(16), serial_number VARCHAR(16), inspect_category_sf VARCHAR(16), login_time DATETIME)",
        "CREATE TABLE s_dict_info (code VARCHAR(16), name VARCHAR(32), parent_code VARCHAR(16))",
    ] {
        engine.execute(ddl).unwrap();
    }
    let sql = "SELECT COALESCE(inspect_category_sf, '合计') AS name, \
                      SUM(amount) AS amount \
               FROM ( \
                   SELECT CASE WHEN t1.name IS NULL THEN '未知' ELSE t1.name END AS inspect_category_sf, \
                          CASE WHEN status.sf_times = t.zdajcs THEN 1 ELSE 0 END AS amount \
                   FROM (SELECT testing_times, serial_number, sf_times \
                         FROM c_inspect_status \
                         WHERE ep_recheck IS NULL AND state_sf = '2') status \
                   LEFT JOIN (SELECT testing_times, serial_number, inspect_category_sf \
                              FROM c_vehicle_login_info \
                              WHERE login_time >= '2026-11-01' AND login_time < '2026-12-08') login \
                       ON status.testing_times = login.testing_times \
                      AND status.serial_number = login.serial_number \
                   LEFT JOIN (SELECT serial_number, MAX(sf_times) AS zdajcs \
                              FROM c_inspect_status GROUP BY serial_number) t \
                       ON status.serial_number = t.serial_number \
                   LEFT JOIN (SELECT code, name FROM s_dict_info WHERE parent_code = 'JYLB') t1 \
                       ON login.inspect_category_sf = t1.code \
               ) x \
               GROUP BY inspect_category_sf WITH ROLLUP";
    let (select, applied) = flatten_sql(engine.db_for_tests(), sql);
    assert!(applied >= 1);
    assert!(select.derived.is_none(), "main status source must inline");
    assert!(
        select.joins.iter().any(|join| join.derived.is_some()),
        "join-derived login must remain a scoped derived source"
    );
    assert_eq!(select.from.len(), 1);
    assert_eq!(select.from[0].name, "c_inspect_status");
}

#[test]
fn inlining_preserves_join_side_dict_name() {
    let (_dir, engine) = tables_engine();
    engine
        .execute("CREATE TABLE dict (code INT, name VARCHAR(16))")
        .unwrap();
    let (select, _applied) = flatten_sql(
        engine.db_for_tests(),
        "SELECT k2, SUM(amount) AS total \
         FROM ( \
             SELECT CASE WHEN t1.name IS NULL THEN '未知' ELSE t1.name END AS k2, \
                    SUM(x) AS amount \
             FROM (SELECT k AS code, x FROM t) v \
             LEFT JOIN (SELECT code, name FROM dict) t1 ON v.code = t1.code \
             GROUP BY k2 \
         ) b \
         GROUP BY k2",
    );
    let sql = crate::parser::expr_to_sql(&match &select.projection[0] {
        SelectItem::Expr { expr, .. } => expr.clone(),
        _ => unreachable!(),
    });
    // `expr_to_sql` renders the qualified reference with backticks, so compare
    // on a formatting-insensitive form.
    assert!(
        sql.to_ascii_lowercase()
            .replace('`', "")
            .contains("t1.name"),
        "dict name must survive inlining, got {sql}"
    );
}

// ---------------------------------------------------------------------------
// Execution-level regressions: the flattened plan must produce exactly the
// original SQL's rows.
// ---------------------------------------------------------------------------

/// Fixture schema shared by the business-shape regressions below.
const BUSINESS_SCHEMA: &str = "\
CREATE TABLE c_inspect_status (
  id INT PRIMARY KEY,
  testing_times VARCHAR(32),
  serial_number VARCHAR(32),
  sf_times INT,
  ep_times INT,
  int_times INT,
  safe_result INT,
  environment_result INT,
  composite_result INT,
  ep_recheck DATETIME NULL,
  state_sf VARCHAR(8)
);
CREATE TABLE c_vehicle_login_info (
  id INT PRIMARY KEY,
  testing_times VARCHAR(32),
  serial_number VARCHAR(32),
  inspect_category_sf VARCHAR(32),
  login_time DATETIME
);
CREATE TABLE c_vehicle_model (
  id INT PRIMARY KEY,
  testing_times VARCHAR(32),
  serial_number VARCHAR(32),
  vehicle_type VARCHAR(32)
);
CREATE TABLE c_vehicle (
  id INT PRIMARY KEY,
  testing_times VARCHAR(32),
  serial_number VARCHAR(32)
);
CREATE TABLE s_dict_info (
  id INT PRIMARY KEY,
  code VARCHAR(32),
  name VARCHAR(64),
  parent_code VARCHAR(32)
);
";

/// Fixed seed rows for the three-row regression fixture. The randomized
/// differential suite below builds its own data on `BUSINESS_SCHEMA`.
const BUSINESS_SEED_ROWS: &str = "\
INSERT INTO s_dict_info VALUES (1,'A','注册登记安全检验','JYLB'),(2,'B','在用机动车安全检验','JYLB');
INSERT INTO c_inspect_status VALUES
 (1,'T1','S1',1,0,0,1,1,1,NULL,'2'),
 (2,'T1','S1',2,0,0,1,1,1,NULL,'2'),
 (3,'T2','S2',1,0,0,0,0,0,NULL,'2'),
 (4,'T3','S3',1,0,0,1,1,1,NULL,'2');
INSERT INTO c_vehicle_login_info VALUES
 (1,'T1','S1','A','2026-11-01 10:00:00'),
 (2,'T2','S2','B','2026-11-02 10:00:00'),
 (3,'T3','S3','A','2026-12-07 23:59:59');
INSERT INTO c_vehicle_model VALUES (1,'T1','S1','M1'),(2,'T2','S2','M1'),(3,'T3','S3','M1');
INSERT INTO c_vehicle VALUES (1,'T1','S1'),(2,'T2','S2'),(3,'T3','S3');
";

/// The original three-layer business query: an aggregate over `b`, over `v`,
/// over the base joins. The outer projection names the derived output, so its
/// value must be `s_dict_info.NAME`, never the login category code.
const ORIGINAL_BUSINESS_QUERY: &str = "\
SELECT
    coalesce(inspect_category_sf,'合计') NAME,
    sum( amount ) amount,
    sum( passAmount ) passAmount,
    CASE WHEN sum( amount ) = 0 THEN 0 ELSE concat(0 + cast( truncate( sum( passAmount ) / sum( amount ) * 100, 2 ) as char), '%')  END passRatio,
    sum( noPassAmount ) noPassAmount,
    CASE WHEN sum( amount ) = 0 THEN 0 ELSE concat(0 + cast( truncate( sum( noPassAmount ) / sum( amount ) * 100, 2 ) as char), '%') END noPassRatio,
    sum( firstPassAmount ) firstPassAmount,
    CASE WHEN sum( amount )= 0 THEN 0 ELSE concat(0 + cast( truncate( sum( firstPassAmount ) / sum( amount ) * 100, 2) as char), '%') END firstPassRatio,
    sum( reTestPassAmount ) reTestPassAmount,
    CASE WHEN sum( amount )= 0 THEN 0 ELSE concat(0 + cast( truncate( sum( reTestPassAmount ) / sum( amount )* 100, 2) as char), '%') END reTestPassRatio
FROM
(
    SELECT
        case when ISNULL(inspect_category_sf) then '未知' else inspect_category_sf end inspect_category_sf,
        sum( amount ) amount,
        sum( hg ) passAmount,
        sum( bhg ) noPassAmount,
        sum( ychg ) firstPassAmount,
        sum( fjhg ) reTestPassAmount
    FROM
    (
        SELECT
            inspect_category_sf,
            CASE WHEN ajcs = zdajcs THEN 1 ELSE 0 END amount,
            CASE WHEN ajjg = 1 AND ajcs = zdajcs THEN 1 ELSE 0 END hg,
            CASE WHEN ajjg = 0 AND ajcs = zdajcs THEN 1 ELSE 0 END bhg,
            CASE WHEN ajjg = 1 AND ajcs = 1 AND ajcs = zdajcs THEN 1 ELSE 0 END ychg,
            CASE WHEN ajjg = 1 AND ajcs > 1 AND ajcs = zdajcs THEN 1 ELSE 0 END fjhg
        FROM
        (
            SELECT
                t1.NAME AS inspect_category_sf,
                STATUS.sf_times  AS ajcs,
                STATUS.ep_times  AS hbcs,
                STATUS.int_times AS zjcs,
                t.zdajcs, t.zdhbcs, t.zdzjcs,
                STATUS.safe_result        AS ajjg,
                STATUS.environment_result AS hbjg,
                STATUS.composite_result   AS zjjg
            FROM
                (select * from c_inspect_status where isnull(ep_recheck)) STATUS
                LEFT JOIN c_vehicle_login_info login ON STATUS.testing_times = login.testing_times AND STATUS.serial_number = login.serial_number
                LEFT JOIN c_vehicle_model     model ON login.testing_times  = model.testing_times  AND login.serial_number  = model.serial_number
                LEFT JOIN c_vehicle           v     ON v.testing_times      = model.testing_times  AND v.serial_number      = model.serial_number
                LEFT JOIN (
                    SELECT serial_number,
                           max( sf_times  ) AS zdajcs,
                           max( ep_times  ) AS zdhbcs,
                           max( int_times ) AS zdzjcs
                    FROM c_inspect_status
                    GROUP BY serial_number
                ) t ON STATUS.serial_number = t.serial_number
                LEFT JOIN ( SELECT CODE, NAME FROM s_dict_info WHERE parent_code = 'JYLB' ) t1 ON login.inspect_category_sf = t1.CODE
            WHERE 1 = 1
                AND DATE_FORMAT(login.login_time, '%Y-%m-%d') >= str_to_date('2026-11-01', '%Y-%m-%d')
                AND DATE_FORMAT(login.login_time, '%Y-%m-%d') <= str_to_date('2026-12-07', '%Y-%m-%d')
                AND !ISNULL(login.inspect_category_sf)
                AND state_sf = '2'
        ) v
    ) b
    GROUP BY inspect_category_sf
) a
GROUP BY inspect_category_sf WITH ROLLUP;
";

/// The v2 shape that previously reported `1052 column 'testing_times' is
/// ambiguous`. `STATUS`, `login` and `t` all expose `testing_times`; inlining
/// any of the JOIN-side scopes into one flat scope reintroduced the collision.
const V2_BUSINESS_QUERY: &str = "\
SELECT
    COALESCE(inspect_category_sf, '合计') AS name,
    SUM(amount) AS amount,
    SUM(passAmount) AS passAmount,
    CASE WHEN SUM(amount) = 0 THEN 0
         ELSE CONCAT(0 + CAST(TRUNCATE(SUM(passAmount) / SUM(amount) * 100, 2) AS CHAR), '%')
    END AS passRatio,
    SUM(noPassAmount) AS noPassAmount,
    CASE WHEN SUM(amount) = 0 THEN 0
         ELSE CONCAT(0 + CAST(TRUNCATE(SUM(noPassAmount) / SUM(amount) * 100, 2) AS CHAR), '%')
    END AS noPassRatio,
    SUM(firstPassAmount) AS firstPassAmount,
    CASE WHEN SUM(amount) = 0 THEN 0
         ELSE CONCAT(0 + CAST(TRUNCATE(SUM(firstPassAmount) / SUM(amount) * 100, 2) AS CHAR), '%')
    END AS firstPassRatio,
    SUM(reTestPassAmount) AS reTestPassAmount,
    CASE WHEN SUM(amount) = 0 THEN 0
         ELSE CONCAT(0 + CAST(TRUNCATE(SUM(reTestPassAmount) / SUM(amount) * 100, 2) AS CHAR), '%')
    END AS reTestPassRatio
FROM
(
    SELECT
        CASE WHEN t1.NAME IS NULL THEN '未知' ELSE t1.NAME END AS inspect_category_sf,
        CASE WHEN STATUS.sf_times = t.zdajcs THEN 1 ELSE 0 END AS amount,
        CASE WHEN STATUS.safe_result = 1 AND STATUS.sf_times = t.zdajcs THEN 1 ELSE 0 END AS passAmount,
        CASE WHEN STATUS.safe_result = 0 AND STATUS.sf_times = t.zdajcs THEN 1 ELSE 0 END AS noPassAmount,
        CASE WHEN STATUS.safe_result = 1 AND STATUS.sf_times = 1 AND STATUS.sf_times = t.zdajcs THEN 1 ELSE 0 END AS firstPassAmount,
        CASE WHEN STATUS.safe_result = 1 AND STATUS.sf_times > 1 AND STATUS.sf_times = t.zdajcs THEN 1 ELSE 0 END AS reTestPassAmount
    FROM
        (
            SELECT testing_times, serial_number, sf_times, safe_result
            FROM c_inspect_status
            WHERE ep_recheck IS NULL
              AND state_sf = '2'
        ) STATUS
        LEFT JOIN (
            SELECT testing_times, serial_number, inspect_category_sf
            FROM c_vehicle_login_info
            WHERE login_time >= '2026-11-01 00:00:00'
              AND login_time <  '2026-12-08 00:00:00'
              AND inspect_category_sf IS NOT NULL
        ) login
            ON STATUS.testing_times = login.testing_times
           AND STATUS.serial_number = login.serial_number
        LEFT JOIN (
            SELECT serial_number, MAX(sf_times) AS zdajcs
            FROM c_inspect_status
            GROUP BY serial_number
        ) t ON STATUS.serial_number = t.serial_number
        LEFT JOIN (
            SELECT CODE, NAME FROM s_dict_info WHERE parent_code = 'JYLB'
        ) t1 ON login.inspect_category_sf = t1.CODE
) x
GROUP BY inspect_category_sf WITH ROLLUP;
";

fn seed_statements(script: &str) -> impl Iterator<Item = &str> {
    script
        .split(';')
        .map(str::trim)
        .filter(|stmt| !stmt.is_empty())
}

fn run_seed_script(engine: &StorageQueryEngine, script: &str) {
    for stmt in seed_statements(script) {
        engine
            .execute(stmt)
            .unwrap_or_else(|err| panic!("fixture statement failed: {err}\n{stmt}"));
    }
}

fn business_engine() -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine(dir.path());
    run_seed_script(&engine, BUSINESS_SCHEMA);
    run_seed_script(&engine, BUSINESS_SEED_ROWS);
    (dir, engine)
}

/// Run one statement and render every cell with its display formatting, so
/// numeric DECIMAL shapes, ratio strings and NULLs compare exactly.
fn execute_rows(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<String>> {
    let response = engine
        .execute(sql)
        .unwrap_or_else(|err| panic!("query failed: {err}\n{sql}"));
    let crate::engine::QueryResponse::ResultSet(result) =
        response.materialize().expect("materialize")
    else {
        panic!("expected a result set for: {sql}");
    };
    result
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| value.to_display_string())
                .collect()
        })
        .collect()
}

/// Sort rows by their first (grouping-key) column for order-independent
/// comparison; the `合计` rollup row must be present in both result sets.
fn normalized_rows(rows: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut rows = rows.to_vec();
    rows.sort();
    rows
}

fn assert_same_rows(flattened: &[Vec<String>], baseline: &[Vec<String>], label: &str) {
    assert_eq!(
        normalized_rows(flattened),
        normalized_rows(baseline),
        "{label}: flattened rows must equal the unflattened baseline"
    );
    assert!(
        baseline
            .iter()
            .any(|row| row.first().is_some_and(|v| v == "合计")),
        "{label}: fixture must produce a `合计` rollup row"
    );
}

#[test]
fn flatten_original_business_query_matches_unflattened_rows() {
    let (_dir, engine) = business_engine();
    let baseline = crate::util::env::with_vars(&[("WB_FLATTEN_DERIVED", Some("off"))], || {
        execute_rows(&engine, ORIGINAL_BUSINESS_QUERY)
    });
    let flattened = execute_rows(&engine, ORIGINAL_BUSINESS_QUERY);

    assert_same_rows(&flattened, &baseline, "original business query");
    // The dict NAME text, not the login category code, must be the grouping
    // value on the detail rows.
    let names: Vec<&str> = flattened
        .iter()
        .filter_map(|row| row.first().map(String::as_str))
        .filter(|name| *name != "合计")
        .collect();
    assert!(
        names.contains(&"注册登记安全检验") && names.contains(&"在用机动车安全检验"),
        "detail rows must carry s_dict_info.NAME values, got {names:?}"
    );
    assert!(
        !names.iter().any(|name| matches!(*name, "A" | "B")),
        "detail rows must not fall back to login category codes, got {names:?}"
    );
    assert_eq!(
        flattened
            .iter()
            .find(|row| row[0] == "合计")
            .map(Vec::as_slice),
        Some(
            ["合计", "3", "2", "66.66%", "1", "33.33%", "1", "33.33%", "1", "33.33%"]
                .map(str::to_string)
                .as_slice()
        ),
        "the expected business total row must match exactly"
    );
}

#[test]
fn flatten_v2_query_matches_unflattened_rows() {
    let (_dir, engine) = business_engine();
    let baseline = crate::util::env::with_vars(&[("WB_FLATTEN_DERIVED", Some("off"))], || {
        execute_rows(&engine, V2_BUSINESS_QUERY)
    });
    // Must not raise `1052 column 'testing_times' is ambiguous`.
    let flattened = execute_rows(&engine, V2_BUSINESS_QUERY);
    assert_same_rows(&flattened, &baseline, "v2 business query");
}

#[test]
fn flattening_disabled_switch_leaves_query_unchanged() {
    // The differential switch itself must be honest: with it off, the planner
    // performs no rewrite at all, so both the AST and result stay original.
    let (_dir, engine) = business_engine();
    crate::util::env::with_vars(&[("WB_FLATTEN_DERIVED", Some("off"))], || {
        let (select, applied) = flatten_sql(engine.db_for_tests(), ORIGINAL_BUSINESS_QUERY);
        assert_eq!(applied, 0, "switch off must disable every flatten rewrite");
        assert!(
            select.derived.is_some(),
            "the derived table must survive when flattening is disabled"
        );
    });
}

#[test]
fn join_side_derived_table_is_not_inlined() {
    // `(SELECT ... FROM c_inspect_status ...) status` is the main FROM source
    // and may inline. The `login` and `t` JOIN-side derived sources must keep
    // their own column scope: `testing_times` exists in STATUS, login and t.
    let (_dir, engine) = business_engine();
    let (select, applied) = flatten_sql(engine.db_for_tests(), V2_BUSINESS_QUERY);
    assert!(applied >= 1, "the plain main source must inline");
    assert!(select.derived.is_none(), "main status source must inline");
    let join_derived: Vec<&str> = select
        .joins
        .iter()
        .filter(|join| join.derived.is_some())
        .map(|join| join.table.name.as_str())
        .collect();
    assert!(
        join_derived.contains(&"login"),
        "JOIN-side `login` derived table must keep its own scope, got {join_derived:?}"
    );
    assert!(
        join_derived.contains(&"t"),
        "JOIN-side `t` derived table must keep its own scope, got {join_derived:?}"
    );
    // `STATUS` and `login` both expose `testing_times`, so the bare spelling
    // is ambiguous (exactly the old 1052 failure). Each qualified spelling must
    // still bind to a single table, which is what the rewritten projection uses.
    let scope = crate::planner::build_column_scope(engine.db_for_tests(), &select, None).unwrap();
    assert_eq!(
        scope.column_matches(None, "testing_times", true),
        2,
        "STATUS.testing_times and login.testing_times must remain distinct"
    );
    assert_eq!(
        scope.column_matches(Some("STATUS"), "testing_times", true),
        1,
        "STATUS.testing_times must resolve to exactly one source"
    );
    assert_eq!(
        scope.column_matches(Some("login"), "testing_times", true),
        1,
        "login.testing_times must resolve to exactly one source"
    );
    assert_eq!(
        scope.column_matches(Some("STATUS"), "sf_times", true),
        1,
        "STATUS.sf_times must resolve through the surviving postalias"
    );
}

// ---------------------------------------------------------------------------
// Randomized differential suite
//
// Every seed builds a fresh engine with the business schema and deterministic
// pseudo-random data, then executes both business query shapes twice: once
// through the normal (flattening) optimizer path and once with the rewrite
// disabled. The flattened result must equal the unflattened baseline cell for
// cell, including ratio strings, NULLs and the `合计` rollup row.
//
// Coverage of the interesting edge cases is not merely probabilistic: the
// generator records which edge cases it produced and the suite asserts that
// every required case occurred at least once across the seed range.
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet};

/// First seed of the randomized differential range (inclusive).
const RANDOMIZED_FIRST_SEED: u64 = 1;
/// Number of generated datasets; the range is `[1, 241)`, i.e. 240 datasets.
const RANDOMIZED_SEED_COUNT: u64 = 1000;

/// Deterministic splitmix64 driven only by the seed (no dependency, no clock).
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        debug_assert!(bound > 0);
        self.next_u64() % bound
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.below(denominator) < numerator
    }

    fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[self.below(values.len() as u64) as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoginTime {
    /// `2026-10-31 23:59:59`, one second before the inclusive lower bound.
    Before,
    /// `2026-11-01 00:00:00`, exactly on the inclusive lower bound.
    Start,
    /// Mid-window.
    Inside,
    /// `2026-12-07 23:59:59`, the last included second via `DATE_FORMAT`.
    LastIncluded,
    /// `2026-12-08 00:00:00`, exactly on the exclusive upper bound.
    EndExcluded,
    /// `2026-12-08 00:00:01`, after the window.
    After,
    Null,
}

impl LoginTime {
    fn sql(self) -> &'static str {
        match self {
            LoginTime::Before => "2026-10-31 23:59:59",
            LoginTime::Start => "2026-11-01 00:00:00",
            LoginTime::Inside => "2026-11-15 12:34:56",
            LoginTime::LastIncluded => "2026-12-07 23:59:59",
            LoginTime::EndExcluded => "2026-12-08 00:00:00",
            LoginTime::After => "2026-12-08 00:00:01",
            LoginTime::Null => "NULL",
        }
    }

    fn in_window(self) -> bool {
        matches!(
            self,
            LoginTime::Start | LoginTime::Inside | LoginTime::LastIncluded
        )
    }

    fn tag(self) -> &'static str {
        match self {
            LoginTime::Before => "time_before_window",
            LoginTime::Start => "time_start_boundary",
            LoginTime::Inside => "time_inside_window",
            LoginTime::LastIncluded => "time_last_included",
            LoginTime::EndExcluded => "time_end_excluded",
            LoginTime::After => "time_after_window",
            LoginTime::Null => "time_null",
        }
    }
}

struct LoginSpec {
    key: (String, String),
    code: Option<String>,
    time: LoginTime,
}

/// Which of the two business query shapes a prediction applies to. They differ
/// legitimately on status rows that have no usable login: `ORIGINAL_BUSINESS_QUERY`
/// filters `!ISNULL(login.inspect_category_sf)` in a `WHERE`, so those rows
/// disappear, while `V2_BUSINESS_QUERY` keeps the unfiltered status row through
/// its `LEFT JOIN` and reports it under `未知`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QueryShape {
    Original,
    V2,
}

/// One generated dataset plus everything needed to predict the group names.
struct GeneratedData {
    script: String,
    /// `s_dict_info` rows with `parent_code = 'JYLB'`, keyed by code.
    dict: BTreeMap<String, Vec<String>>,
    /// `(testing_times, serial_number)` pairs with at least one status row that
    /// passes `ep_recheck IS NULL AND state_sf = '2'`.
    qualified_pairs: BTreeSet<(String, String)>,
    logins: Vec<LoginSpec>,
    tags: BTreeSet<&'static str>,
}

impl GeneratedData {
    fn insert_code_name(&self, code: &str, names: &mut BTreeSet<String>) {
        match self.dict.get(code) {
            Some(dict_names) => names.extend(dict_names.iter().cloned()),
            // A category code with no `JYLB` dictionary row surfaces as the
            // `未知` placeholder in both shapes.
            None => {
                names.insert("未知".to_string());
            }
        }
    }

    /// True when at least one status row survives the shared
    /// `ep_recheck IS NULL AND state_sf = '2'` filter, i.e. the query has
    /// input to aggregate regardless of which login rows join to it.
    fn has_qualified_rows(&self) -> bool {
        !self.qualified_pairs.is_empty()
    }

    /// Names the unflattened query must report as group values, derived only
    /// from the generated rows: a dictionary NAME for a known category code,
    /// `未知` for an unmapped one, and (v2 only) `未知` for a qualifying status
    /// row that cannot be matched to a usable login.
    fn expected_names(&self, shape: QueryShape) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut matched_keys: BTreeSet<(String, String)> = BTreeSet::new();
        for login in &self.logins {
            if !login.time.in_window() || !self.qualified_pairs.contains(&login.key) {
                continue;
            }
            // Both shapes discard logins whose category is NULL.
            let Some(code) = &login.code else {
                continue;
            };
            matched_keys.insert(login.key.clone());
            self.insert_code_name(code, &mut names);
        }
        if shape == QueryShape::V2 {
            for key in &self.qualified_pairs {
                if !matched_keys.contains(key) {
                    names.insert("未知".to_string());
                }
            }
        }
        names
    }
}

fn opt_int_sql(value: Option<i64>) -> String {
    value.map_or_else(|| "NULL".to_string(), |value| value.to_string())
}

fn opt_text_sql(value: Option<&str>) -> String {
    value.map_or_else(|| "NULL".to_string(), |value| format!("'{value}'"))
}

/// Pick a `sf_times` value; profile 0 cycles the full domain deterministically.
fn pick_sf_times(
    rng: &mut SplitMix64,
    profile: u64,
    index: u64,
    tags: &mut BTreeSet<&'static str>,
) -> Option<i64> {
    let value = if profile == 0 {
        [Some(1), Some(2), Some(3), None][(index % 4) as usize]
    } else if profile == 14 {
        None
    } else {
        match rng.below(4) {
            0 => Some(1),
            1 => Some(2),
            2 => Some(3),
            _ => None,
        }
    };
    tags.insert(match value {
        Some(1) => "sf_times_1",
        Some(2) => "sf_times_2",
        Some(3) => "sf_times_3",
        _ => "sf_times_null",
    });
    value
}

fn pick_safe_result(
    rng: &mut SplitMix64,
    profile: u64,
    index: u64,
    tags: &mut BTreeSet<&'static str>,
) -> Option<i64> {
    let value = if profile == 0 {
        [Some(0), Some(1), None][(index % 3) as usize]
    } else if profile == 14 {
        None
    } else {
        match rng.below(3) {
            0 => Some(0),
            1 => Some(1),
            _ => None,
        }
    };
    tags.insert(match value {
        Some(0) => "safe_result_0",
        Some(1) => "safe_result_1",
        _ => "safe_result_null",
    });
    value
}

fn pick_small_int(
    rng: &mut SplitMix64,
    profile: u64,
    index: u64,
    tags: &mut BTreeSet<&'static str>,
    tag_one: &'static str,
    tag_zero: &'static str,
    tag_null: &'static str,
) -> Option<i64> {
    let value = if profile == 0 {
        [Some(0), Some(1), None][(index % 3) as usize]
    } else if profile == 14 {
        None
    } else {
        match rng.below(3) {
            0 => Some(0),
            1 => Some(1),
            _ => None,
        }
    };
    tags.insert(match value {
        Some(1) => tag_one,
        Some(0) => tag_zero,
        _ => tag_null,
    });
    value
}

fn generate_dataset(seed: u64) -> GeneratedData {
    let mut rng = SplitMix64::new(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) ^ 0x5EED_0000_1234_5678);
    let profile = seed % 16;
    let mut tags = BTreeSet::new();
    let mut script = String::new();
    let mut next_id: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut take_id = |table: &'static str| {
        let id = next_id.entry(table).or_insert(0);
        *id += 1;
        *id
    };

    // --- dictionary -------------------------------------------------------
    let mut dict: BTreeMap<String, Vec<String>> = BTreeMap::new();
    dict.insert("A".to_string(), vec!["注册登记安全检验".to_string()]);
    dict.insert("B".to_string(), vec!["在用机动车安全检验".to_string()]);
    if profile == 9 || (profile != 10 && rng.chance(1, 6)) {
        // Two rows share code `A`: the join fans out and the group key must be
        // each NAME, not the duplicated code.
        dict.get_mut("A")
            .expect("A present")
            .push("注册登记安全检验(重复码)".to_string());
        tags.insert("dict_code_collision");
    }
    let has_d = profile == 12 || (profile != 10 && rng.chance(1, 5));
    if has_d {
        dict.insert("D".to_string(), vec!["进口机动车安全检验".to_string()]);
        tags.insert("cat_D_in_dict");
    }
    let mut dict_id = 0;
    for (code, names) in &dict {
        for name in names {
            dict_id += 1;
            script.push_str(&format!(
                "INSERT INTO s_dict_info VALUES ({dict_id},'{code}','{name}','JYLB');\n"
            ));
        }
    }
    // A non-`JYLB` row proves the dictionary source is filtered by parent_code.
    dict_id += 1;
    script.push_str(&format!(
        "INSERT INTO s_dict_info VALUES ({dict_id},'A','非检验类别字典','QT');\n"
    ));

    // --- statuses / logins ------------------------------------------------
    // Profile 15 produces status rows that all fail a shared filter
    // (`state_sf <> '2'` or a non-NULL `ep_recheck`), so both shapes yield a
    // genuinely empty relation while logins still exist. Profile 10 keeps
    // input but drops every category through the login window/state filter.
    let serial_count = if profile == 10 || profile == 15 {
        1
    } else {
        1 + rng.below(4)
    };
    let mut qualified_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut logins: Vec<LoginSpec> = Vec::new();
    let mut login_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut sf_by_serial: BTreeMap<String, BTreeSet<Option<i64>>> = BTreeMap::new();
    let mut status_rows_by_key: BTreeMap<(String, String), usize> = BTreeMap::new();

    for serial_index in 0..serial_count {
        let serial_number = format!("S{}", serial_index + 1);
        let times_count = if profile == 4 {
            2
        } else if rng.chance(1, 5) {
            2
        } else {
            1
        };
        for time_index in 0..times_count {
            let testing_times = if time_index == 0 {
                format!("T{}", serial_index + 1)
            } else {
                format!("T{}b", serial_index + 1)
            };
            let key = (testing_times.clone(), serial_number.clone());
            let status_count = 1 + rng.below(if profile == 4 { 4 } else { 3 });
            for status_index in 0..status_count {
                let unique_index = status_index;
                let sf_times = pick_sf_times(&mut rng, profile, unique_index, &mut tags);
                let safe_result = pick_safe_result(&mut rng, profile, unique_index, &mut tags);
                let ep_times = pick_small_int(
                    &mut rng,
                    profile,
                    unique_index,
                    &mut tags,
                    "ep_times_1",
                    "ep_times_0",
                    "ep_times_null",
                );
                let int_times = pick_small_int(
                    &mut rng,
                    profile,
                    unique_index,
                    &mut tags,
                    "int_times_1",
                    "int_times_0",
                    "int_times_null",
                );
                let environment_result = match rng.below(3) {
                    0 => Some(0),
                    1 => Some(1),
                    _ => None,
                };
                let composite_result = match rng.below(3) {
                    0 => Some(0),
                    1 => Some(1),
                    _ => None,
                };

                // The first row of every pair is a qualifying anchor. Profile 15
                // deliberately produces no qualifying row at all; profile 10
                // keeps qualifying rows but filters every login by state.
                let state_sf: Option<&str> = if profile == 15 {
                    match status_index % 3 {
                        0 => Some("1"),
                        1 => Some("3"),
                        _ => None,
                    }
                } else if profile == 10 {
                    match (status_index + rng.below(2)) % 3 {
                        0 => Some("1"),
                        1 => Some("3"),
                        _ => None,
                    }
                } else if status_index == 0 {
                    Some("2")
                } else if profile == 1 && status_index % 3 == 2 {
                    match rng.below(2) {
                        0 => Some("1"),
                        _ => None,
                    }
                } else if rng.chance(4, 5) {
                    Some("2")
                } else {
                    Some("1")
                };
                tags.insert(match state_sf {
                    Some("2") => "state_sf_2",
                    Some(_) => "state_sf_other",
                    None => "state_sf_null",
                });

                let ep_recheck: Option<&str> = if profile == 15 {
                    Some("2026-12-20 09:00:00")
                } else if profile == 10 {
                    Some("2026-12-20 09:00:00")
                } else if status_index == 0 {
                    None
                } else if profile == 2 || rng.chance(1, 7) {
                    Some("2026-12-20 09:00:00")
                } else {
                    None
                };
                tags.insert(if ep_recheck.is_none() {
                    "ep_recheck_null"
                } else {
                    "ep_recheck_set"
                });

                let qualifies = state_sf == Some("2") && ep_recheck.is_none();
                if qualifies {
                    qualified_pairs.insert(key.clone());
                }
                let repeat = profile == 4 && status_index == 0 || rng.chance(1, 10);
                let copies = if repeat { 2 } else { 1 };
                if repeat {
                    tags.insert("duplicate_status_rows");
                }
                for _ in 0..copies {
                    script.push_str(&format!(
                        "INSERT INTO c_inspect_status VALUES ({},'{}','{}',{}, {}, {}, {}, {}, {}, {}, {});\n",
                        take_id("c_inspect_status"),
                        testing_times,
                        serial_number,
                        opt_int_sql(sf_times),
                        opt_int_sql(ep_times),
                        opt_int_sql(int_times),
                        opt_int_sql(safe_result),
                        opt_int_sql(environment_result),
                        opt_int_sql(composite_result),
                        opt_text_sql(ep_recheck),
                        opt_text_sql(state_sf),
                    ));
                }
                sf_by_serial
                    .entry(serial_number.clone())
                    .or_default()
                    .insert(sf_times);
                *status_rows_by_key.entry(key.clone()).or_insert(0) += copies;
            }

            // --- login rows for this (testing_times, serial_number) ------
            let login_count = if profile == 7 {
                // Exercise all six date-boundary cases plus a NULL login
                // timestamp on one deterministic profile.
                7
            } else if profile == 15 {
                1
            } else if profile == 10 {
                2
            } else if profile == 3 {
                2
            } else if profile == 5 && time_index % 2 == 1 {
                0
            } else if rng.chance(1, 10) {
                0
            } else {
                1 + rng.below(2)
            };
            if login_count == 0 && status_rows_by_key.contains_key(&key) {
                tags.insert("missing_login_rows");
            }
            let mut login_codes = vec![
                Some("A".to_string()),
                Some("B".to_string()),
                Some("C".to_string()),
            ];
            if has_d {
                login_codes.push(Some("D".to_string()));
            }
            if profile != 10 {
                login_codes.push(None);
            }
            let mut previous: Option<(Option<String>, LoginTime)> = None;
            for login_index in 0..login_count {
                let (code, time) = if profile == 3 && login_index == 1 {
                    // Exact duplicate of the previous login row.
                    previous
                        .clone()
                        .expect("duplicate login requires a preceding row")
                } else {
                    let code = if profile == 8 {
                        ["A", "B", "C", ""]
                            .iter()
                            .enumerate()
                            .find_map(|(index, value)| {
                                ((login_index as usize % 4) == index).then(|| {
                                    if value.is_empty() {
                                        None
                                    } else {
                                        Some(value.to_string())
                                    }
                                })
                            })
                            .flatten()
                    } else if rng.chance(1, 20) {
                        None
                    } else {
                        rng.pick(&login_codes).clone()
                    };
                    let time = if profile == 7 {
                        [
                            LoginTime::Before,
                            LoginTime::Start,
                            LoginTime::Inside,
                            LoginTime::LastIncluded,
                            LoginTime::EndExcluded,
                            LoginTime::After,
                            LoginTime::Null,
                        ][(login_index as usize) % 7]
                    } else if profile == 11 {
                        if login_index == 0 {
                            LoginTime::Start
                        } else if login_index == 1 {
                            LoginTime::EndExcluded
                        } else {
                            LoginTime::Inside
                        }
                    } else if profile == 10 {
                        LoginTime::Inside
                    } else {
                        match rng.below(20) {
                            0..=1 => LoginTime::Before,
                            2 => LoginTime::Start,
                            3 => LoginTime::EndExcluded,
                            4 => LoginTime::After,
                            _ => LoginTime::Inside,
                        }
                    };
                    (code, time)
                };
                tags.insert(time.tag());
                tags.insert(match code.as_deref() {
                    Some("A") => "category_A",
                    Some("B") => "category_B",
                    Some("C") => "category_C_without_dict_row",
                    Some("D") => "category_D",
                    Some(_) => "category_other",
                    None => "category_null",
                });
                if previous.as_ref() == Some(&(code.clone(), time)) {
                    tags.insert("duplicate_login_rows");
                }
                previous = Some((code.clone(), time));
                script.push_str(&format!(
                    "INSERT INTO c_vehicle_login_info VALUES ({},'{}','{}',{},{});\n",
                    take_id("c_vehicle_login_info"),
                    testing_times,
                    serial_number,
                    opt_text_sql(code.as_deref()),
                    opt_text_sql(match time {
                        LoginTime::Null => None,
                        other => Some(other.sql()),
                    }),
                ));
                logins.push(LoginSpec {
                    key: key.clone(),
                    code,
                    time,
                });
                login_keys.insert(key.clone());
            }
        }
        let observed_sf = sf_by_serial
            .get(&serial_number)
            .cloned()
            .unwrap_or_default();
        if observed_sf.len() > 1 {
            tags.insert("multiple_sf_times_per_serial");
        }
    }

    // --- model / vehicle dimension rows ----------------------------------
    for (testing_times, serial_number) in &login_keys {
        if profile == 6 || rng.chance(1, 10) {
            tags.insert("missing_model_row");
        } else {
            script.push_str(&format!(
                "INSERT INTO c_vehicle_model VALUES ({},'{}','{}','M1');\n",
                take_id("c_vehicle_model"),
                testing_times,
                serial_number
            ));
        }
        if profile == 6 || rng.chance(1, 10) {
            tags.insert("missing_vehicle_row");
        } else {
            script.push_str(&format!(
                "INSERT INTO c_vehicle VALUES ({},'{}','{}');\n",
                take_id("c_vehicle"),
                testing_times,
                serial_number
            ));
        }
    }

    GeneratedData {
        script,
        dict,
        qualified_pairs,
        logins,
        tags,
    }
}

#[derive(Debug)]
struct QueryTable {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl QueryTable {
    fn format_for_report(&self) -> String {
        let mut out = format!("columns={:?}\n", self.columns);
        for row in &self.rows {
            out.push_str(&format!("  {row:?}\n"));
        }
        if self.rows.is_empty() {
            out.push_str("  <empty>\n");
        }
        out
    }

    fn detail_names(&self) -> BTreeSet<String> {
        self.rows
            .iter()
            .filter_map(|row| row.first())
            .filter(|name| name.as_str() != "合计")
            .cloned()
            .collect()
    }

    fn rollup_row(&self) -> Option<&Vec<String>> {
        self.rows
            .iter()
            .find(|row| row.first().is_some_and(|v| v == "合计"))
    }
}

fn execute_table(engine: &StorageQueryEngine, sql: &str) -> Result<QueryTable, String> {
    let response = engine.execute(sql).map_err(|err| err.to_string())?;
    let response = response.materialize().map_err(|err| err.to_string())?;
    match response {
        crate::engine::QueryResponse::ResultSet(result) => Ok(QueryTable {
            columns: result
                .columns
                .into_iter()
                .map(|column| column.name)
                .collect(),
            rows: result
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|value| value.to_display_string())
                        .collect()
                })
                .collect(),
        }),
        other => Err(format!("expected a result set, got {other:?}")),
    }
}

const REQUIRED_RANDOMIZED_TAGS: &[&str] = &[
    "sf_times_1",
    "sf_times_2",
    "sf_times_3",
    "sf_times_null",
    "safe_result_0",
    "safe_result_1",
    "safe_result_null",
    "ep_times_0",
    "ep_times_1",
    "ep_times_null",
    "int_times_0",
    "int_times_1",
    "int_times_null",
    "ep_recheck_null",
    "ep_recheck_set",
    "state_sf_2",
    "state_sf_other",
    "state_sf_null",
    "category_A",
    "category_B",
    "category_C_without_dict_row",
    "category_null",
    "duplicate_login_rows",
    "duplicate_status_rows",
    "multiple_sf_times_per_serial",
    "missing_login_rows",
    "missing_model_row",
    "missing_vehicle_row",
    "time_before_window",
    "time_start_boundary",
    "time_inside_window",
    "time_last_included",
    "time_end_excluded",
    "time_after_window",
    "time_null",
    "zero_surviving_rows",
    "zero_surviving_rows_both_shapes",
    "one_surviving_category",
    "multiple_surviving_categories",
    "dict_code_collision",
];

fn assert_columns_equal(flattened: &QueryTable, baseline: &QueryTable, context: &str) {
    assert_eq!(
        flattened.columns, baseline.columns,
        "{context}: flattened column names must equal the baseline"
    );
}

fn assert_rows_equal(flattened: &QueryTable, baseline: &QueryTable, context: &str) {
    assert_eq!(
        normalized_rows(&flattened.rows),
        normalized_rows(&baseline.rows),
        "{context}: flattened rows must equal the unflattened baseline"
    );
}

#[test]
fn randomized_flattened_business_queries_match_unflattened_rows() {
    let mut observed_tags: BTreeSet<&'static str> = BTreeSet::new();
    let mut seeds = 0u64;

    for seed in RANDOMIZED_FIRST_SEED..RANDOMIZED_FIRST_SEED + RANDOMIZED_SEED_COUNT {
        seeds += 1;
        let data = generate_dataset(seed);
        observed_tags.extend(data.tags.iter().copied());

        let dir = tempfile::tempdir().unwrap();
        let engine = test_engine(dir.path());
        run_seed_script(&engine, BUSINESS_SCHEMA);
        for stmt in seed_statements(&data.script) {
            engine.execute(stmt).unwrap_or_else(|err| {
                panic!(
                    "seed {seed}: generated insert failed: {err}\n{stmt}\n\
                     --- generated script ---\n{}",
                    data.script
                )
            });
        }

        // The rewrite must genuinely fire for both shapes; otherwise the
        // differential comparison would only be exercising the baseline.
        let (_, original_rewrites) = flatten_sql(engine.db_for_tests(), ORIGINAL_BUSINESS_QUERY);
        let (_, v2_rewrites) = flatten_sql(engine.db_for_tests(), V2_BUSINESS_QUERY);
        assert!(
            original_rewrites >= 1,
            "seed {seed}: ORIGINAL_BUSINESS_QUERY must be flattened, got \
             {original_rewrites} rewrites\n--- generated script ---\n{}",
            data.script
        );
        assert!(
            v2_rewrites >= 1,
            "seed {seed}: V2_BUSINESS_QUERY must be flattened, got {v2_rewrites} \
             rewrites\n--- generated script ---\n{}",
            data.script
        );

        let expected_original = data.expected_names(QueryShape::Original);
        let expected_v2 = data.expected_names(QueryShape::V2);
        // "zero surviving rows" means there is no input at all (no status row
        // passes the shared filter), not merely "all logins were filtered out".
        if !data.has_qualified_rows() {
            observed_tags.insert("zero_surviving_rows");
            if expected_v2.is_empty() {
                observed_tags.insert("zero_surviving_rows_both_shapes");
            }
        } else {
            if expected_original.is_empty() {
                observed_tags.insert("original_filters_out_every_group");
            }
            if expected_v2.is_empty() {
                observed_tags.insert("v2_filters_out_every_group");
            }
        }
        if expected_original.len() == 1 {
            observed_tags.insert("one_surviving_category");
        }
        if expected_original.len() >= 2 {
            observed_tags.insert("multiple_surviving_categories");
        }

        for (label, sql, shape) in [
            (
                "ORIGINAL_BUSINESS_QUERY",
                ORIGINAL_BUSINESS_QUERY,
                QueryShape::Original,
            ),
            ("V2_BUSINESS_QUERY", V2_BUSINESS_QUERY, QueryShape::V2),
        ] {
            let expected_names = if shape == QueryShape::Original {
                &expected_original
            } else {
                &expected_v2
            };
            let context = format!("seed {seed} {label}");
            let baseline =
                crate::util::env::with_vars(&[("WB_FLATTEN_DERIVED", Some("off"))], || {
                    execute_table(&engine, sql)
                })
                .unwrap_or_else(|err| {
                    panic!(
                        "{context}: unflattened baseline failed: {err}\n\
                     --- generated script ---\n{}",
                        data.script
                    )
                });
            let flattened = execute_table(&engine, sql).unwrap_or_else(|err| {
                panic!(
                    "{context}: flattened execution failed (must be Ok, no \
                     1052/1054): {err}\n--- generated script ---\n{}\
                     \n--- baseline rows ---\n{}",
                    data.script,
                    baseline.format_for_report()
                )
            });

            assert_columns_equal(&flattened, &baseline, &context);
            assert_rows_equal(&flattened, &baseline, &context);

            // Empty input must stay empty: no synthetic rollup row may be
            // invented by the flattened plan.
            if expected_names.is_empty() {
                assert!(
                    baseline.rows.is_empty(),
                    "{context}: generator expected no surviving rows but the \
                     baseline returned {}\n--- generated script ---\n{}",
                    baseline.format_for_report(),
                    data.script
                );
                assert!(
                    flattened.rows.is_empty(),
                    "{context}: flattened plan invented rows for empty input:\n{}",
                    flattened.format_for_report()
                );
            } else {
                assert!(
                    baseline.rollup_row().is_some(),
                    "{context}: baseline must contain a 合计 rollup row\n{}",
                    baseline.format_for_report()
                );
                assert!(
                    flattened.rollup_row().is_some(),
                    "{context}: flattened result lost the 合计 rollup row\n\
                     --- flattened ---\n{}\n--- baseline ---\n{}",
                    flattened.format_for_report(),
                    baseline.format_for_report()
                );
            }

            // Detail groups must be exactly the dictionary-mapped names; a raw
            // category code is never an acceptable group label.
            let detail_names = flattened.detail_names();
            assert_eq!(
                detail_names,
                *expected_names,
                "{context}: detail group names must match the generated \
                 dictionary mapping\n--- generated script ---\n{}\n\
                 --- flattened ---\n{}\n--- baseline ---\n{}",
                data.script,
                flattened.format_for_report(),
                baseline.format_for_report()
            );
            for raw_code in ["A", "B", "C", "D"] {
                assert!(
                    !detail_names.contains(raw_code),
                    "{context}: detail group {raw_code:?} is a raw category \
                     code, not a dictionary NAME\n--- generated script ---\n{}",
                    data.script
                );
            }
        }
    }

    assert_eq!(seeds, RANDOMIZED_SEED_COUNT);
    let missing: Vec<&str> = REQUIRED_RANDOMIZED_TAGS
        .iter()
        .copied()
        .filter(|tag| !observed_tags.contains(tag))
        .collect();
    assert!(
        missing.is_empty(),
        "the generator never produced required edge cases {missing:?} in \
         seeds {RANDOMIZED_FIRST_SEED}..{}",
        RANDOMIZED_FIRST_SEED + RANDOMIZED_SEED_COUNT
    );
}
