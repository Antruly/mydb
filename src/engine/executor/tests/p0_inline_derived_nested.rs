//! P0-4 regression coverage for the inline-derived recursive EXPLAIN
//! path (`plan_select_with_inline_derived_for_explain` in
//! `executor/select/explain.rs:2482`) and the runtime
//! `bridge_join_derived_to_ctes` bridge (`mod.rs:3499`).
//!
//! These shapes occur all over TPC-DS (q02/05/14/23/33/49/51/56/59/60/67/77/80):
//! a SELECT FROM (SELECT ... FROM (...) j ...) wrapped in a WITH clause,
//! with the inner inline derived itself joining a CTE-result.
//!
//! Three concerns covered here:
//! 1. inline derived in FROM[0] (the first slot) — different code path
//!    than inline derived in JOIN slots.
//! 2. inline derived inside inline derived (recursion in the planner
//!    worker) — must register the innermost stub first so outer
//!    bodies see it.
//! 3. inline derived referencing a WITH-CTE — must NOT shadow the WITH
//!    CTE's registry entry.
//!
//! The tests assert both the row set (correctness of the runtime bridge)
//! and that EXPLAIN FORMAT=TREE renders without 1235.

use super::*;

fn rows(setup: &[&str], sql: &str) -> Vec<Vec<Value>> {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for s in setup {
        engine.execute(s).unwrap();
    }
    let QueryResponse::ResultSet(rs) = engine.execute(sql).unwrap() else {
        panic!("expected result set: {sql}");
    };
    rs.rows
}

fn explain_tree(setup: &[&str], sql: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for s in setup {
        engine.execute(s).unwrap();
    }
    let response = engine
        .execute(&format!("EXPLAIN FORMAT=TREE {sql}"))
        .unwrap();
    let QueryResponse::ResultSet(rs) = response else {
        panic!("expected result set from EXPLAIN");
    };
    rs.rows
        .iter()
        .map(|r| match &r[0] {
            Value::String(s) => s.clone(),
            Value::SmallString(s) => std::str::from_utf8(s.as_slice()).unwrap().to_string(),
            other => panic!("unexpected EXPLAIN row: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn inline_derived_in_from0_with_join_runs() {
    // FROM (SELECT … FROM base) d JOIN dim ON d.k = dim.k
    let setup = [
        "CREATE TABLE base (k INT NOT NULL PRIMARY KEY, v INT NOT NULL)",
        "CREATE TABLE dim (k INT NOT NULL PRIMARY KEY, label VARCHAR(8) NOT NULL)",
        "INSERT INTO base VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO dim VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    ];
    let sql = "SELECT d.k, d.v, dim.label \
               FROM (SELECT k, v FROM base) d \
               JOIN dim ON d.k = dim.k \
               ORDER BY d.k";
    let result = rows(&setup, sql);
    assert_eq!(result.len(), 3);
    // EXPLAIN TREE must render without 1235.
    let tree = explain_tree(&setup, sql);
    assert!(!tree.is_empty(), "EXPLAIN TREE empty for: {sql}");
}

#[test]
fn inline_derived_inside_inline_derived_explain_renders() {
    // The recursive case: an inline derived contains an inline derived
    // in its own join slot. The recursive worker must register the inner
    // stub before planning the outer derived.
    let setup = [
        "CREATE TABLE base (k INT NOT NULL PRIMARY KEY, v INT NOT NULL)",
        "CREATE TABLE dim (k INT NOT NULL PRIMARY KEY, label VARCHAR(8) NOT NULL)",
        "INSERT INTO base VALUES (1, 10), (2, 20)",
        "INSERT INTO dim VALUES (1, 'a'), (2, 'b')",
    ];
    let sql = "SELECT outer_d.k, outer_d.label \
               FROM ( \
                 SELECT inner_d.k AS k, dim.label AS label \
                 FROM (SELECT k FROM base) inner_d \
                 JOIN dim ON dim.k = inner_d.k \
               ) outer_d \
               ORDER BY outer_d.k";
    let result = rows(&setup, sql);
    assert_eq!(result.len(), 2);
    let tree = explain_tree(&setup, sql);
    assert!(!tree.is_empty());
    // The body planner must have seen *both* derived stubs to land a
    // plan; if either layer was missed, the rewrite would have errored
    // with 1146 (table not found) or 1235 (cannot explain).
}

#[test]
fn inline_derived_inside_with_cte_does_not_shadow_cte_entry() {
    // WITH u AS (...) SELECT d.k, u.x FROM (SELECT k FROM base) d
    //   JOIN u ON u.k = d.k.
    // The inline-derived stub for `d` must not evict the CTE entry for
    // `u` from the thread-local CTE registry — both must coexist when
    // the body is planned.
    let setup = [
        "CREATE TABLE base (k INT NOT NULL PRIMARY KEY, v INT NOT NULL)",
        "CREATE TABLE other (k INT NOT NULL PRIMARY KEY, x INT NOT NULL)",
        "INSERT INTO base VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO other VALUES (1, 100), (2, 200)",
    ];
    let sql = "WITH u AS (SELECT k, x FROM other) \
               SELECT d.k, u.x \
               FROM (SELECT k FROM base) d \
               JOIN u ON u.k = d.k \
               ORDER BY d.k";
    let result = rows(&setup, sql);
    assert_eq!(
        result.len(),
        2,
        "expected 2 rows matching u keys; got {result:?}"
    );
    let tree = explain_tree(&setup, sql);
    // EXPLAIN must render and at minimum mention the CTE name or join
    // structure — empty would mean 1235 silently swallowed.
    assert!(!tree.is_empty());
}

#[test]
fn inline_derived_with_aggregate_renders_and_runs() {
    // The derived body contains its own GROUP BY — exercises the path
    // where the inline-derived stub must reflect the grouped column
    // types (not the base table's).
    let setup = [
        "CREATE TABLE sales (k INT NOT NULL, v INT NOT NULL, PRIMARY KEY(k, v))",
        "INSERT INTO sales VALUES (1, 10), (1, 20), (2, 30), (3, 40), (3, 50)",
    ];
    let sql = "SELECT g.k, g.tot \
               FROM (SELECT k, SUM(v) AS tot FROM sales GROUP BY k) g \
               WHERE g.tot > 25 ORDER BY g.k";
    let result = rows(&setup, sql);
    // k=1 → 10+20=30 (>25), k=2 → 30 (>25), k=3 → 40+50=90 (>25).
    assert_eq!(result.len(), 3, "got {result:?}");
    let tree = explain_tree(&setup, sql);
    assert!(!tree.is_empty());
}

#[test]
fn derived_input_wildcard_preserves_outer_join_and_aggregate_dependencies() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE stock (id INT PRIMARY KEY, units INT, bucket INT, flag INT, memo TEXT, internal_id INT INVISIBLE)",
        "CREATE TABLE tags (pid INT, label INT, description TEXT)",
        "INSERT INTO stock(id, units, bucket, flag, memo) VALUES (1,3,1,1,'a'),(2,4,1,0,'b'),(3,5,2,1,'c'),(4,NULL,3,1,NULL)",
        "INSERT INTO tags VALUES (1,8,'x'),(1,9,'y'),(2,10,'z'),(3,NULL,'w')",
    ] {engine.execute(sql).unwrap();}
    let rows = |sql: &str| {
        let QueryResponse::ResultSet(rs) = engine.execute(sql).unwrap().materialize().unwrap()
        else {
            panic!("{sql}")
        };
        rs.rows
    };
    for (derived, oracle) in [
        ("SELECT d.id, t.label FROM (SELECT s.* FROM stock s) d LEFT JOIN (SELECT * FROM tags) t ON d.id=t.pid WHERE d.flag=1 AND t.label IS NULL ORDER BY d.id",
         "SELECT s.id,t.label FROM stock s LEFT JOIN tags t ON s.id=t.pid WHERE s.flag=1 AND t.label IS NULL ORDER BY s.id"),
        ("SELECT d.bucket, SUM(d.units) FROM (SELECT * FROM stock) d JOIN (SELECT pid AS k,label,description FROM tags) t ON d.id=t.k WHERE t.label>7 GROUP BY d.bucket HAVING SUM(d.units)>0 ORDER BY d.bucket",
         "SELECT bucket,SUM(units) FROM stock s JOIN tags t ON s.id=t.pid WHERE t.label>7 GROUP BY bucket HAVING SUM(units)>0 ORDER BY bucket"),
        ("SELECT d.* FROM (SELECT * FROM stock) d WHERE d.flag=1 ORDER BY d.id",
         "SELECT id,units,bucket,flag,memo FROM stock WHERE flag=1 ORDER BY id"),
        ("SELECT d.units FROM (SELECT * FROM stock) d WHERE d.flag=1 ORDER BY d.bucket DESC",
         "SELECT units FROM stock WHERE flag=1 ORDER BY bucket DESC"),
        ("SELECT d.id FROM (SELECT * FROM stock) d WHERE EXISTS (SELECT 1 FROM tags t WHERE t.pid=d.id AND d.units<t.label) ORDER BY d.id",
         "SELECT id FROM stock WHERE id IN (1,2) ORDER BY id"),
    ] { assert_eq!(rows(derived),rows(oracle),"{derived}"); }
    assert_eq!(
        rows("SELECT d.bucket FROM (SELECT DISTINCT bucket,units FROM stock) d ORDER BY d.bucket")
            .len(),
        4
    );
    assert!(
        rows("SELECT d.id FROM (SELECT * FROM stock ORDER BY id LIMIT 1) d WHERE d.flag=0")
            .is_empty()
    );
    for sql in [
        "SELECT d.internal_id FROM (SELECT * FROM stock) d",
        "SELECT d.id FROM (SELECT id, missing FROM stock) d",
        "SELECT d.id FROM (SELECT * FROM stock) d JOIN stock s ON s.id=d.id WHERE flag=1",
    ] {
        assert!(engine.execute(sql).is_err(), "{sql}");
    }
}

#[test]
fn derived_input_preserves_volatile_filter_evaluation_order() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE seq (id INT PRIMARY KEY, spare INT)",
        "INSERT INTO seq VALUES (1,10),(2,20),(3,30)",
        "SET @seen=0",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    // Filtering id first would increment @seen only twice and return id 3.
    for (sql, expected) in [
        (
            "SELECT d.id FROM (SELECT * FROM seq) d WHERE (@seen:=@seen+1)=2 AND d.id>1",
            2,
        ),
        ("SELECT CAST(@seen AS SIGNED)", 3),
    ] {
        let QueryResponse::ResultSet(rs) = engine
            .execute_with_session(&mut session, sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!("{sql}")
        };
        assert_eq!(rs.rows, vec![vec![Value::Int(expected)]], "{sql}");
    }
}
