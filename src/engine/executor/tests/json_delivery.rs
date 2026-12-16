use super::*;
fn rows(e: &StorageQueryEngine, q: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(r) = e.execute(q).unwrap() else {
        panic!("{q}")
    };
    r.rows
        .iter()
        .map(|r| r.iter().map(Value::to_display_string).collect())
        .collect()
}
#[test]
fn json_mvi_probe_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (ty, vals, pred, ids) in [
        (
            "char(10)",
            r#"(1,'[1]'),(2,'[1.0]'),(3,'["1"]'),(4,'[true]')"#,
            "1 member of(j)",
            vec![vec!["1"], vec!["2"]],
        ),
        (
            "char(10)",
            "(1,'[1]'),(2,'[true]')",
            "true member of(j)",
            vec![vec!["2"]],
        ),
        (
            "decimal(32,0)",
            "(1,'[18446744073709551616]'),(2,'[18446744073709551617]')",
            "json_overlaps(j,'[18446744073709551617]')",
            vec![vec!["2"]],
        ),
    ] {
        e.execute(&format!(
            "create table t(id int primary key,j json,index mx((cast(j as {ty} array))))"
        ))
        .unwrap();
        e.execute(&format!("insert into t values {vals}")).unwrap();
        for hint in ["ignore index(mx)", "force index(mx)", ""] {
            assert_eq!(
                rows(
                    &e,
                    &format!("select id from t {hint} where {pred} order by id")
                ),
                ids,
                "{pred} {hint}"
            );
        }
        e.execute("drop table t").unwrap();
    }
}
#[test]
fn json_invalid_probe() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(id int primary key,j json,index mx((cast(j as unsigned array))))")
        .unwrap();
    e.execute("insert into t values(1,'[1]'),(2,'[2]')")
        .unwrap();
    for f in ["json_contains", "json_overlaps"] {
        assert_eq!(
            e.execute(&format!(
                "select id from t force index(mx) where {f}(j,999)"
            ))
            .unwrap_err()
            .code(),
            3146
        );
    }
}
#[test]
fn json_boolean_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table g(id int primary key,j json)")
        .unwrap();
    e.execute("insert into g values(1,'1'),(2,'2'),(3,'3')")
        .unwrap();
    for hint in ["", "ignore index(primary)"] {
        assert_eq!(rows(&e,&format!("select json_array(id>2,1),json_type(cast(id>2 as json)) from g {hint} where id=3")),vec![vec!["[true, 1]","BOOLEAN"]]);
    }
    assert_eq!(
        rows(
            &e,
            "select id from g where json_contains(json_array(id>2),'true')"
        ),
        vec![vec!["3"]]
    );
    e.execute("update g set j=json_array(id>2) where id=3")
        .unwrap();
    assert_eq!(rows(&e, "select j from g where id=3"), vec![vec!["[true]"]]);
    assert_eq!(
        rows(&e, "select json_objectagg(id,id>2) from g"),
        vec![vec![r#"{"1": false, "2": false, "3": true}"#]]
    );
    assert_eq!(
        rows(
            &e,
            "select json_array(1 member of(json_array(1)),json_schema_valid('{}','1'))"
        ),
        vec![vec!["[true, true]"]]
    );
}
#[test]
fn json_key_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(j json)").unwrap();
    e.execute("insert into t values(json_object(repeat('x',65535),1))")
        .unwrap();
    assert_eq!(
        e.execute("insert into t values(json_array(json_object(repeat('文',21846),1)))")
            .unwrap_err()
            .code(),
        3151
    );
    assert_eq!(rows(&e, "select count(*) from t"), vec![vec!["1"]]);
}
#[test]
fn json_table_contract() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        rows(
            &e,
            "select v is null from json_table('null','$' columns(v json path '$')) t"
        ),
        vec![vec!["1"]]
    );
    assert_eq!(
        rows(
            &e,
            r#"select v from json_table('["1.2",1.2,"1e0","1"]','$[*]' columns(v int path '$' default '-1' on error)) t"#
        ),
        vec![vec!["-1"], vec!["1"], vec!["-1"], vec!["1"]]
    );
    for (q, code) in [
        (
            "select * from json_table('[]','$[*]' columns(v int path 'bad')) t",
            3143,
        ),
        (
            "select * from json_table(null,'bad' columns(v int path '$')) t",
            3143,
        ),
        (
            "select * from json_table('1','$' columns(v int path '$'))",
            3667,
        ),
    ] {
        assert_eq!(e.execute(q).unwrap_err().code(), code, "{q}");
    }
}

#[test]
fn json_mvi_disjunction_and_required_element() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(id int primary key,j json,index mx((cast(j as unsigned array))))")
        .unwrap();
    e.execute("insert into t values(1,'[1,1,2]'),(2,'[2]'),(3,'[1]'),(4,'[]'),(5,null)")
        .unwrap();
    for (pred, expected) in [
        (
            "1 member of(j) or 2 member of(j)",
            vec![vec!["1"], vec!["2"], vec!["3"]],
        ),
        ("1 member of(j) and 2 member of(j)", vec![vec!["1"]]),
        ("json_contains(j,'[1,2]')", vec![vec!["1"]]),
    ] {
        let q = format!("select id from t force index(mx) where {pred}");
        let plan = rows(&e, &format!("explain {q}"));
        assert_eq!(plan[0][6], "mx", "{pred}: {plan:?}");
        assert!(plan[0][5].contains("mx"), "{plan:?}");
        assert_eq!(rows(&e, &format!("{q} order by id")), expected);
        assert_eq!(
            rows(&e, &format!("{} order by id", q.replace("force", "ignore"))),
            expected
        );
    }
    assert_eq!(
        rows(
            &e,
            "select id from t force index(mx) where 1 member of(j) or id=4 order by id"
        ),
        vec![vec!["1"], vec!["3"], vec!["4"]]
    );
}

#[test]
fn json_wide_schema_comparisons_and_cache() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (n, eq, ge) in [
        (16, "1", "1"),
        (17, "0", "1"),
        (15, "0", "0"),
        (16, "1", "1"),
    ] {
        let q = format!(
            r#"select json_schema_valid('{{"enum":[18446744073709551616]}}',cast('184467440737095516{n}' as json)),json_schema_valid('{{"minimum":18446744073709551616}}','184467440737095516{n}')"#
        );
        assert_eq!(rows(&e, &q), vec![vec![eq, ge]]);
    }
    assert_eq!(
        rows(
            &e,
            r#"select json_schema_valid('{"uniqueItems":true}','[18446744073709551616,18446744073709551617]'),json_schema_valid('{"uniqueItems":true}','[18446744073709551616,18446744073709551616]')"#
        ),
        vec![vec!["1", "0"]]
    );
    let report = rows(
        &e,
        r#"select json_schema_validation_report('{"properties":{"a b/中":{"type":"number"}}}','{"a b/中":true}')"#,
    );
    assert!(report[0][0].contains("#/a%20b~1%E4%B8%AD"), "{report:?}");
}
#[test]
fn json_value_definition_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (target, code) in [
        ("decimal(66,3)", 1426),
        ("decimal(2,3)", 1427),
        ("datetime(7)", 1426),
        ("signed(2)", 1064),
        ("char(2,1)", 1064),
    ] {
        assert_eq!(
            e.execute(&format!(
                "select json_value('1','$' returning {target} null on error)"
            ))
            .unwrap_err()
            .code(),
            code,
            "{target}"
        );
    }
    for path in [
        "$[LAST]",
        "$[0to1]",
        "$[1 TO 2]",
        "$[4294967296]",
        "$****.x",
    ] {
        assert_eq!(
            e.execute(&format!("select json_extract('[]','{path}')"))
                .unwrap_err()
                .code(),
            3143
        );
    }
    assert_eq!(
        rows(&e, "select json_extract('[1,2,3]','$[0 to last-1]')"),
        vec![vec!["[1, 2]"]]
    );
    assert_eq!(
        e.execute(
            "prepare p from 'select * from json_table(null, ''$'' columns(x int path ''bad'')) t'"
        )
        .unwrap_err()
        .code(),
        3143
    );
    for suffix in ["", " over()"] {
        assert_eq!(
            e.execute(&format!("select json_objectagg(_binary'a',1){suffix}"))
                .unwrap_err()
                .code(),
            3144
        );
    }
}

#[test]
fn json_large_array_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let a = (0..64).map(|v| v.to_string()).collect::<Vec<_>>().join(",");
    let b = (0..64)
        .rev()
        .map(|v| format!("{v}.0"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(rows(&e,&format!("select json_contains('[{a}]','[{b}]'),json_contains('[{a}]','[{b},true]'),json_overlaps('[{a}]','[{},true]'),json_contains('[[{a}],{a}]','[[1],{b}]'),json_object('a',1,'b',2,'a',3)", "false,".repeat(40).trim_end_matches(','))),vec![vec!["1","0","0","1",r#"{"a": 3, "b": 2}"#]]);
}
