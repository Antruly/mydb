use super::support::{execute_materialized, result_rows};
use super::*;

fn ids(engine: &StorageQueryEngine, session: &mut SessionContext, sql: &str) -> Vec<i64> {
    let mut ids = result_rows(
        execute_materialized(engine, session, sql).unwrap_or_else(|e| panic!("{sql}: {e}")),
    )
    .into_iter()
    .map(|v| match v[0] {
        Value::Int(n) => n,
        ref v => panic!("{sql}: {v:?}"),
    })
    .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

#[test]
fn functional_unique_keys_keep_creation_semantics_across_sessions_and_reopen() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    for first in [true, false] {
        let engine = open_strict_test_engine(dir.path());
        let mut owner = SessionContext::default();
        let mut writer = SessionContext::default();
        if first {
            for sql in [
                "SET default_week_format=0",
                "CREATE TABLE weeks(id INT PRIMARY KEY,d DATE,UNIQUE KEY u((WEEK(d))))",
                "INSERT INTO weeks VALUES(1,'2025-01-01')",
                "SET time_zone='+00:00'",
                "CREATE TABLE instants(id INT PRIMARY KEY,v TIMESTAMP)",
                "INSERT INTO instants VALUES(1,'2025-12-31 23:00:00')",
                "CREATE UNIQUE INDEX u ON instants((YEAR(v)))",
            ] {
                engine.execute_with_session(&mut owner, sql).unwrap();
            }
        }
        engine
            .execute_with_session(&mut writer, "SET default_week_format=3")
            .unwrap();
        engine
            .execute_with_session(&mut writer, "SET time_zone='+08:00'")
            .unwrap();
        for sql in [
            "INSERT INTO weeks VALUES(2,'2025-01-01')",
            "INSERT INTO instants VALUES(2,'2026-01-01 07:00:00')",
        ] {
            assert_eq!(
                engine
                    .execute_with_session(&mut writer, sql)
                    .unwrap_err()
                    .code(),
                1062,
                "{sql}"
            );
        }
        assert_eq!(
            ids(&engine, &mut writer, "SELECT id FROM weeks WHERE WEEK(d)=1"),
            [1]
        );
        for sql in [
            "BEGIN",
            "UPDATE weeks SET d='2025-03-01' WHERE id=1",
            "INSERT INTO weeks VALUES(2,'2025-01-01')",
            "DELETE FROM instants WHERE id=1",
            "INSERT INTO instants VALUES(2,'2026-01-01 07:00:00')",
            "ROLLBACK",
        ] {
            engine
                .execute_with_session(&mut writer, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        engine
            .execute_with_session(&mut owner, "SET default_week_format=0")
            .unwrap();
        assert_eq!(
            ids(&engine, &mut owner, "SELECT id FROM weeks WHERE WEEK(d)=0"),
            [1]
        );
    }
}

#[test]
fn scalar_candidates_cover_all_matching_rows_for_reads_locks_and_writes() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_strict_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (name, def, values, predicate, expected) in [
        (
            "mv",
            "a INT, j JSON, KEY k(a,(CAST(j AS UNSIGNED ARRAY)))",
            "(1,0,1,'[2,2]'),(2,0,1,'[]'),(3,0,1,NULL),(4,0,2,'[3]')",
            "a=1",
            vec![1, 2, 3],
        ),
        (
            "pc",
            "v VARCHAR(20) COLLATE utf8mb4_0900_ai_ci, KEY k(v(1))",
            "(1,0,'ss'),(2,0,'ß'),(3,0,'ßx')",
            "v='ss'",
            vec![1, 2],
        ),
        (
            "binval",
            "v VARBINARY(10), KEY k(v)",
            "(1,0,'01'),(2,0,'1'),(3,0,'1.0'),(4,0,'10')",
            "v=1",
            vec![1, 2, 3],
        ),
        (
            "yy",
            "v YEAR, KEY k(v)",
            "(1,0,0),(2,0,1970),(3,0,2155),(4,0,NULL)",
            "v<3000 AND v > -1",
            vec![1, 2, 3],
        ),
        (
            "decval",
            "v DECIMAL(38,3), KEY k(v)",
            "(1,0,1),(2,0,-1),(3,0,NULL)",
            "v<99999999999999999999999999999999999999",
            vec![1, 2],
        ),
        (
            "ft",
            "v VARCHAR(80), FULLTEXT KEY k(v)",
            "(1,0,'database system'),(2,0,'abc')",
            "v='database system'",
            vec![1],
        ),
        (
            "vh",
            "v VECTOR(2) NOT NULL, KEY k(v) USING HNSW",
            "(1,0,'[1,2]'),(2,0,'[3,4]')",
            "v='[1,2]'",
            vec![1],
        ),
        (
            "vi",
            "v VECTOR(2) NOT NULL, KEY k(v) USING IVF",
            "(1,0,'[1,2]'),(2,0,'[3,4]')",
            "v='[1,2]'",
            vec![1],
        ),
    ] {
        for sql in [
            format!("CREATE TABLE {name}(id INT PRIMARY KEY,x INT,{def})"),
            format!("INSERT INTO {name} VALUES{values}"),
            "BEGIN".into(),
        ] {
            engine
                .execute_with_session(&mut session, &sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for hint in ["", "IGNORE INDEX(k)"] {
            for lock in ["", "FOR UPDATE"] {
                let sql = format!("SELECT id FROM {name} {hint} WHERE {predicate} {lock}");
                assert_eq!(ids(&engine, &mut session, &sql), expected, "{sql}");
            }
        }
        engine
            .execute_with_session(
                &mut session,
                &format!("UPDATE {name} SET x=x+1 WHERE {predicate}"),
            )
            .unwrap();
        assert_eq!(
            ids(
                &engine,
                &mut session,
                &format!("SELECT id FROM {name} WHERE x=1")
            ),
            expected,
            "{name}"
        );
        engine
            .execute_with_session(
                &mut session,
                &format!("DELETE FROM {name} WHERE {predicate}"),
            )
            .unwrap();
        assert!(
            ids(
                &engine,
                &mut session,
                &format!("SELECT id FROM {name} WHERE x=1")
            )
            .is_empty(),
            "{name}"
        );
        engine
            .execute_with_session(&mut session, "ROLLBACK")
            .unwrap();
        assert_eq!(
            ids(
                &engine,
                &mut session,
                &format!("SELECT id FROM {name} WHERE {predicate}")
            ),
            expected
        );
    }
    assert_eq!(
        ids(
            &engine,
            &mut session,
            "SELECT id FROM mv WHERE a=1 AND 2 MEMBER OF(j)"
        ),
        [1]
    );
    assert_eq!(
        ids(
            &engine,
            &mut session,
            "SELECT id FROM pc WHERE v IN ('ss','sss')"
        ),
        [1, 2]
    );
    assert_eq!(
        ids(
            &engine,
            &mut session,
            "SELECT id FROM decval WHERE v IN (1,99999999999999999999999999999999999999)"
        ),
        [1]
    );
}

#[test]
fn locking_read_hints_and_actual_locks_cover_empty_arrays() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE t(id INT PRIMARY KEY,a INT,j JSON,KEY m(a,(CAST(j AS UNSIGNED ARRAY))), KEY ordinary(a))").unwrap();
    e.execute("INSERT INTO t VALUES(1,1,'[2]'),(2,1,'[]'),(3,1,NULL),(4,2,'[2]')")
        .unwrap();
    let mut a = SessionContext::default();
    let mut b = SessionContext::default();
    e.execute_with_session(&mut a, "BEGIN").unwrap();
    e.execute_with_session(&mut b, "BEGIN").unwrap();
    let sql = "SELECT id FROM t IGNORE INDEX(ordinary,m) WHERE a=1 FOR UPDATE";
    let crate::parser::Statement::Select(select) = crate::parser::parse_statement(sql).unwrap()
    else {
        panic!()
    };
    let table = e.db.table("t").unwrap();
    let allowed = crate::planner::locking_read_indexes(&table, &select, false);
    assert!(allowed.indexes.iter().all(|index| index.primary));
    assert_eq!(ids(&e, &mut a, sql), [1, 2, 3]);
    for id in 1..=3 {
        let sql = format!("SELECT id FROM t WHERE id={id} FOR UPDATE NOWAIT");
        assert_eq!(
            e.execute_with_session(&mut b, &sql).unwrap_err().code(),
            3572
        );
    }
    assert_eq!(
        ids(&e, &mut b, "SELECT id FROM t WHERE id=4 FOR UPDATE NOWAIT"),
        [4]
    );
    e.execute_with_session(&mut a, "ROLLBACK").unwrap();
    e.execute_with_session(&mut b, "ROLLBACK").unwrap();
}

#[test]
fn finite_in_suffix_restricts_read_and_write_candidates_without_losing_residuals() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    e.execute("CREATE TABLE probes(id INT PRIMARY KEY,a INT,b INT,c INT,x INT, KEY ab(a,b,c))")
        .unwrap();
    e.execute("INSERT INTO probes VALUES(1,1,1,5,8),(2,1,2,5,7),(3,2,2,5,8),(4,3,2,5,8),(5,1,2,NULL,8),(6,2,2,6,8)").unwrap();
    let sql =
        "SELECT id FROM probes FORCE INDEX(ab) WHERE a IN (2,1,1,NULL) AND b=2 AND c=5 AND x=8";
    assert_eq!(ids(&e, &mut session, sql), [3]);
    let table = e.db.table("test.probes").unwrap();
    let crate::parser::Statement::Select(select) = crate::parser::parse_statement(sql).unwrap()
    else {
        panic!()
    };
    let txn =
        e.db.read_only_statement_view(IsolationLevel::ReadCommitted, None);
    let candidates = candidate_row_ids_for_write(&e.db, txn, &table, select.selection.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(candidates.len(), 2);
    e.execute("UPDATE probes SET a=3-a,x=x+1 WHERE a IN(1,1,2) AND b=2 AND c=5 AND x=8")
        .unwrap();
    assert_eq!(
        ids(&e, &mut session, "SELECT id FROM probes WHERE x=9 AND a=1"),
        [3]
    );
    assert_eq!(
        ids(
            &e,
            &mut session,
            "SELECT id FROM probes WHERE (a=1 AND b=2) OR (a=3 AND b=1)"
        ),
        [2, 3, 5]
    );
}

#[test]
fn global_tuple_ranges_and_points_keep_partition_row_identity() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    e.execute("CREATE TABLE gt(id INT PRIMARY KEY,a INT,b INT,KEY ab(a,b) GLOBAL) PARTITION BY HASH(id) PARTITIONS 3").unwrap();
    e.execute("INSERT INTO gt VALUES(1,1,1),(2,1,1),(3,2,2),(4,2,NULL),(5,NULL,1),(6,3,2)")
        .unwrap();
    for filter in [
        "(a,b) IN ((1,1),(2,2),(1,1),(2,NULL))",
        "(a,b) >= (1,1) AND (a,b)<(3,2)",
        "(a,b) BETWEEN (1,1) AND (2,2)",
    ] {
        let probe = |hint: &str| format!("SELECT id FROM gt {hint} INDEX(ab) WHERE {filter}");
        let expected = ids(&e, &mut session, &probe("IGNORE"));
        assert_eq!(ids(&e, &mut session, &probe("FORCE")), expected, "{filter}");
    }
    let result = result_rows(e.execute("CHECK TABLE gt EXTENDED").unwrap());
    assert_eq!(result[0][3].to_display_string(), "OK", "{result:?}");
}

#[test]
fn extended_check_uses_a_snapshot_during_indexed_writes() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut writer = SessionContext::default();
    for suffix in [
        ")",
        ", KEY g (n) GLOBAL) PARTITION BY HASH(id) PARTITIONS 2",
    ] {
        engine.execute(&format!(
            "CREATE TABLE checking(id INT PRIMARY KEY, n INT, v VARCHAR(20) COLLATE utf8mb4_0900_ai_ci, KEY k(n), KEY s(v){suffix}"
        )).unwrap();
        engine.execute("INSERT INTO checking VALUES (1,7,'one'),(2,7,'two'),(3,NULL,'three'),(4,NULL,'four')").unwrap();
        let check = || {
            let rows = result_rows(engine.execute("CHECK TABLE checking EXTENDED").unwrap());
            assert_eq!(rows[0][3].to_display_string(), "OK", "{suffix}: {rows:?}");
        };
        for end in ["ROLLBACK", "COMMIT"] {
            for sql in [
                "BEGIN",
                "UPDATE checking SET n=11, v='ONE' WHERE id=1",
                "UPDATE checking SET n=2 WHERE id=3",
                "DELETE FROM checking WHERE id=2",
                "INSERT INTO checking VALUES (5,7,'five')",
            ] {
                engine.execute_with_session(&mut writer, sql).unwrap();
            }
            check();
            engine.execute_with_session(&mut writer, end).unwrap();
            check();
        }
        engine.execute("DROP TABLE checking").unwrap();
    }
}

#[test]
fn mixed_index_limit_matches_sort_across_prefix_boundaries() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE mix(id INT PRIMARY KEY,a INT,b INT,c INT, KEY abc(a ASC,b DESC,c DESC))",
    )
    .unwrap();
    e.execute("INSERT INTO mix SELECT n,IF(n%7=0,NULL,n%7),IF(n%11=0,NULL,n%11),n FROM generate_series(1,2048) g(n)").unwrap();
    e.execute("ANALYZE TABLE mix").unwrap();
    for order in ["a,b DESC,c DESC", "a DESC,b,c", "a,b,c DESC", "a,b DESC,c"] {
        for offset in [0, 285, 612] {
            let query = |hint: &str| {
                format!("SELECT a,b,c FROM mix {hint} INDEX(abc) ORDER BY {order} LIMIT 32 OFFSET {offset}")
            };
            for mode in [VecMode::Auto, VecMode::Off, VecMode::On] {
                let run = |hint| {
                    with_vec_mode(mode, || {
                        result_rows(e.execute(&query(hint)).unwrap().materialize().unwrap())
                    })
                };
                let expected = run("IGNORE");
                assert_eq!(expected.len(), 32);
                assert_eq!(run("FORCE"), expected, "{order}, offset={offset}, {mode:?}");
            }
        }
    }
}

#[test]
fn cached_integer_probes_retain_suffix_and_branch_parameter_slots() {
    use crate::parser::{number_statement_placeholders, parse_statement, Statement};
    use crate::planner::{plan_prepared_physical_select, with_planning_params, PhysicalPlan};
    use crate::storage::KeyPart;

    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE probes(id INT PRIMARY KEY,a INT,b INT,KEY ab(a,b))")
        .unwrap();
    e.execute("INSERT INTO probes VALUES(1,1,2),(2,2,1),(3,2,2),(4,1,1)")
        .unwrap();
    for (predicate, slots) in [
        ("a IN (?,?) AND b=?", [(0, 2), (1, 2)]),
        ("(a=? AND b=?) OR (a=? AND b=?)", [(0, 1), (2, 3)]),
    ] {
        let mut stmt = parse_statement(&format!(
            "SELECT a,b FROM probes FORCE INDEX(ab) WHERE {predicate}"
        ))
        .unwrap();
        let mut n = 0;
        number_statement_placeholders(&mut stmt, &mut n);
        let Statement::Select(select) = stmt else {
            unreachable!()
        };
        let plan = with_planning_params(&vec![Value::Int(1); n], || {
            plan_prepared_physical_select(e.db_for_tests(), &select)
        })
        .unwrap();
        assert!(plan.any(|node| {
            let PhysicalPlan::IndexMultiLookup { keys, .. } = node else { return false };
            keys.len() == 2 && keys.iter().zip(slots).all(|(key,(x,y))| {
                matches!(&key.0[..], [KeyPart::Param { idx: a, .. }, KeyPart::Param { idx: b, .. }] if *a==x && *b==y)
            })
        }), "{predicate}: {plan:?}");
    }
    let mut session = SessionContext::default();
    for (a, b, expected) in [(2, 2, vec![1, 3]), (1, 2, vec![3, 4]), (2, 1, vec![1, 2])] {
        let query = format!("SELECT id FROM probes WHERE (a=1 AND b={a}) OR (a=2 AND b={b})");
        assert_eq!(ids(&e, &mut session, &query), expected);
    }
}
