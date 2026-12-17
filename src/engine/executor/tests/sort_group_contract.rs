use super::*;

fn query(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(rs) = engine
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql} {e:?}"))
        .materialize()
        .unwrap()
    else {
        panic!("expected rows for {sql}");
    };
    rs.rows
        .into_iter()
        .map(|row| row.iter().map(crate::storage::value_to_string).collect())
        .collect()
}

fn fixture(engine: &StorageQueryEngine) {
    engine
        .execute("CREATE TABLE t(id INT PRIMARY KEY, g INT, s VARCHAR(10) COLLATE utf8mb4_bin)")
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1,1,'a'),(2,1,'Z'),(3,1,'A'),(4,2,'z'),(5,2,'a ')")
        .unwrap();
}

#[test]
fn grouped_character_output_binds_before_having_and_topk() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    fixture(&engine);
    for key in [
        "s",
        "MIN(s)",
        "MAX(s COLLATE utf8mb4_bin)",
        "MIN(CONCAT(s,''))",
        "ANY_VALUE(s)",
    ] {
        for (page, expected) in [
            ("", vec!["3", "2", "1", "5", "4"]),
            (" LIMIT 2", vec!["3", "2"]),
            (" LIMIT 2 OFFSET 2", vec!["1", "5"]),
        ] {
            let sql = format!("SELECT id,{key} k,COUNT(*) FROM t GROUP BY id ORDER BY k,id{page}");
            let rows = query(&engine, &sql);
            assert_eq!(
                rows.iter().map(|r| r[0].as_str()).collect::<Vec<_>>(),
                expected,
                "{sql}"
            );
        }
    }
    let rows = query(
        &engine,
        "SELECT id,s,COUNT(*) FROM t GROUP BY id HAVING s='a' ORDER BY id",
    );
    assert_eq!(
        rows.iter().map(|r| r[0].as_str()).collect::<Vec<_>>(),
        ["1", "5"]
    );
}

#[test]
fn grouping_sets_feed_order_and_tuple_identity() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    fixture(&engine);
    for group in [
        "ROLLUP(g)",
        "CUBE(g)",
        "GROUPING SETS ((g),())",
        "g WITH ROLLUP",
    ] {
        let sql=format!("SELECT GROUP_CONCAT(id ORDER BY id DESC) FROM t GROUP BY {group} ORDER BY GROUPING(g),g");
        assert_eq!(
            query(&engine, &sql),
            [["3,2,1"], ["5,4"], ["5,4,3,2,1"]],
            "{sql}"
        );
    }
    engine
        .execute("CREATE TABLE gc (g INT, a VARCHAR(5),b VARCHAR(5), n INT)")
        .unwrap();
    engine
        .execute("INSERT INTO gc VALUES (1,'ab','c',2),(1,'a','bc',1),(1,'ab','c',3)")
        .unwrap();
    let sql="SELECT GROUP_CONCAT(DISTINCT a,b ORDER BY n),COUNT(DISTINCT a,b) FROM gc GROUP BY GROUPING SETS((g),(),())";
    assert_eq!(query(&engine, sql), [["abc,abc", "2"]; 3]);
    let sql="SELECT GROUP_CONCAT(id ORDER BY ABS(-9223372036854775808+id-id)) FROM t GROUP BY GROUPING SETS ((g),())";
    assert_eq!(
        engine
            .execute(sql)
            .and_then(|r| r.materialize())
            .unwrap_err()
            .code(),
        1690
    );
}

#[test]
fn global_set_order_validates_and_evaluates_once() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    fixture(&engine);
    for (sql, code) in [
        ("SELECT 2 x UNION ALL SELECT 1 ORDER BY missing+1", 1054),
        (
            "SELECT id FROM t INTERSECT SELECT 1 ORDER BY missing+1",
            1054,
        ),
        (
            "SELECT id FROM t WHERE 0 UNION SELECT id FROM t WHERE 0 ORDER BY ABS(missing)",
            1054,
        ),
        (
            "SELECT id x FROM t UNION ALL SELECT 0 ORDER BY t.id+0",
            1250,
        ),
        (
            "SELECT id FROM t UNION SELECT id FROM t ORDER BY t.id+0",
            1250,
        ),
        (
            "SELECT 2 x UNION ALL SELECT 1 ORDER BY (SELECT id FROM t)",
            1242,
        ),
    ] {
        assert_eq!(
            engine
                .execute(sql)
                .and_then(|r| r.materialize())
                .unwrap_err()
                .code(),
            code,
            "{sql}"
        );
    }
    for on in [false, true] {
        crate::engine::executor::sort::key_encode::with_sort_key_encode(on, || {
            assert_eq!(
                query(
                    &engine,
                    "SELECT 2 x UNION ALL SELECT 1 ORDER BY x-(SELECT 3) LIMIT 1"
                ),
                [["1"]]
            );
            assert_eq!(
                query(
                    &engine,
                    "SELECT 2 x UNION ALL SELECT 1 ORDER BY x-(SELECT MAX(t.id) FROM t) LIMIT 1"
                ),
                [["1"]]
            );
            let mut session = SessionContext::default();
            engine
                .execute_with_session(&mut session, "SET @n=0")
                .unwrap();
            engine
                .execute_with_session(
                    &mut session,
                    "SELECT 2 x UNION ALL SELECT 1 ORDER BY (@n:=@n+1),CAST(x AS BINARY)",
                )
                .unwrap()
                .materialize()
                .unwrap();
            let QueryResponse::ResultSet(rs) = engine
                .execute_with_session(&mut session, "SELECT @n")
                .unwrap()
                .materialize()
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(crate::storage::value_to_string(&rs.rows[0][0]), "2");
        });
    }
}

#[test]
fn rollup_does_not_inherit_detail_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    fixture(&engine);
    for sql in [
        "SELECT id,s,COUNT(*) FROM t GROUP BY id WITH ROLLUP",
        "SELECT id,COUNT(*) FROM t GROUP BY id WITH ROLLUP ORDER BY s",
        "SELECT g,id,COUNT(*) FROM t WHERE id=1 GROUP BY g WITH ROLLUP",
        "SELECT id,s,COUNT(*) FROM t GROUP BY GROUPING SETS ((id),())",
    ] {
        assert_eq!(engine.execute(sql).unwrap_err().code(), 1055, "{sql}");
    }
    assert_eq!(
        query(&engine, "SELECT id,s,COUNT(*) FROM t GROUP BY id").len(),
        5
    );
    assert_eq!(
        query(
            &engine,
            "SELECT id,ANY_VALUE(s),COUNT(*) FROM t GROUP BY id WITH ROLLUP"
        )
        .len(),
        6
    );
    let QueryResponse::ResultSet(rs) = execute_permissive(
        &engine,
        "SELECT id,s,COUNT(*) FROM t GROUP BY id WITH ROLLUP",
    )
    .unwrap()
    .materialize()
    .unwrap() else {
        panic!()
    };
    assert_eq!(rs.rows.len(), 6);
}

#[test]
fn decimal_avg_guard_digit_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for (scale, last) in [(4, "7"), (5, "6"), (6, "7"), (14, "6"), (23, "6")] {
        let sql=format!("SELECT AVG(CAST(v AS DECIMAL(35,{scale}))) FROM (SELECT 1 v UNION ALL SELECT 0 UNION ALL SELECT 1) q");
        let rows = query(&engine, &sql);
        assert_eq!(
            rows[0][0],
            format!("0.{}{last}", "6".repeat(scale + 3)),
            "{sql}"
        );
    }
}

#[test]
fn analytical_clauses_preserve_execution_order_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE a(id INT PRIMARY KEY,g INT,v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO a VALUES (1,1,10),(2,1,15),(3,1,NULL),(4,2,20),(5,2,20)")
        .unwrap();
    assert_eq!(query(&engine,"SELECT g,COUNT(*) FILTER(WHERE v>10),SUM(v) FILTER(WHERE v>10),COUNT(DISTINCT v) FILTER(WHERE v>10) FROM a GROUP BY ALL ORDER BY g"),
        [["1","1","15","1"],["2","2","40","1"]]);
    assert_eq!(query(&engine,"SELECT GROUPING_ID(g),COUNT(*) FROM a GROUP BY g WITH ROLLUP ORDER BY GROUPING_ID(g),g"),
        [["0","3"],["0","2"],["1","5"]]);
    assert_eq!(query(&engine,"SELECT id,ROW_NUMBER() OVER(ORDER BY id) r FROM a QUALIFY r<=2 ORDER BY id DESC LIMIT 1"),[["2","2"]]);
    assert_eq!(
        query(
            &engine,
            "SELECT g FROM a ORDER BY g FETCH FIRST 2 ROWS WITH TIES"
        ),
        [["1"]; 3]
    );
    assert_eq!(
        query(
            &engine,
            "SELECT DISTINCT g FROM a ORDER BY g FETCH FIRST 1 ROW WITH TIES"
        ),
        [["1"]]
    );
    assert_eq!(
        query(
            &engine,
            "SELECT g FROM a ORDER BY g,id FETCH FIRST 2 ROWS ONLY"
        ),
        [["1"]; 2]
    );
    assert_eq!(
        query(
            &engine,
            "SELECT JSON_ARRAYAGG(v) WITHIN GROUP(ORDER BY id DESC) FROM a WHERE g=1"
        )[0][0]
            .replace(' ', ""),
        "[null,15,10]"
    );
    for sql in [
        "SELECT id FROM a FETCH FIRST 1 ROW WITH TIES",
        "SELECT SUM(v) FILTER(WHERE FALSE) OVER () FROM a",
        "SELECT * FROM a GROUP BY ALL",
        "SELECT id FROM a QUALIFY id=1",
    ] {
        assert!(
            engine.execute(sql).and_then(|r| r.materialize()).is_err(),
            "{sql}"
        );
    }
}

#[test]
fn continuous_percentile_merges_subtotals_and_interpolates() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE p(g INT,v DECIMAL(10,2))")
        .unwrap();
    engine
        .execute("INSERT INTO p VALUES (1,10),(1,20),(1,NULL),(2,30),(2,40)")
        .unwrap();
    let rows=query(&engine,"SELECT PERCENTILE_CONT(0.25) WITHIN GROUP(ORDER BY v DESC) FROM p GROUP BY GROUPING SETS((g),()) ORDER BY GROUPING(g),g");
    assert_eq!(rows, [["17.5"], ["37.5"], ["32.5"]]);
    let QueryResponse::ResultSet(rs) = engine
        .execute("SELECT PERCENTILE_CONT(0.5) WITHIN GROUP(ORDER BY v) FROM p WHERE v IS NULL")
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(rs.rows, vec![vec![crate::types::Value::Null]]);
    for sql in [
        "SELECT PERCENTILE_CONT(2) WITHIN GROUP(ORDER BY v) FROM p",
        "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP(ORDER BY v,g) FROM p",
        "SELECT PERCENTILE_CONT(0.5) FROM p",
    ] {
        assert!(engine.execute(sql).is_err(), "{sql}");
    }
}
