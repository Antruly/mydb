use super::*;

struct Fixture {
    engine: StorageQueryEngine,
    session: SessionContext,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Self {
            engine: open_test_engine(dir.path()),
            session: SessionContext::default(),
            _dir: dir,
        };
        db.exec("SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci");
        db.exec("SET sql_mode=''");
        db
    }
    fn exec(&mut self, sql: &str) -> QueryResponse {
        self.engine
            .execute_with_session(&mut self.session, sql)
            .and_then(QueryResponse::materialize)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }
    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        let QueryResponse::ResultSet(result) = self.exec(sql) else {
            panic!("{sql}")
        };
        result.rows
    }
    fn check(&mut self, sql: &str, expected: &[&str]) {
        let rows = self.rows(sql);
        let actual: Vec<String> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| {
                        if matches!(v, Value::Null) {
                            "<null>".into()
                        } else {
                            v.to_display_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        assert_eq!(actual, expected, "{sql}");
    }
    fn error(&mut self, sql: &str, code: u16) {
        let error = self
            .engine
            .execute_with_session(&mut self.session, sql)
            .and_then(QueryResponse::materialize)
            .expect_err(sql);
        assert_eq!(error.code(), code, "{sql}: {error:?}");
    }
    fn probe(&mut self) {
        self.exec("CREATE TABLE p(id INT PRIMARY KEY, s VARCHAR(12) COLLATE utf8mb4_bin, n INT)");
        self.exec("INSERT INTO p VALUES (1,'A',NULL),(2,'a',1),(3,'Á',2),(4,NULL,3)");
    }
}

#[test]
fn bound_comparisons_in_projection_filter_and_write() {
    let mut db = Fixture::new();
    db.probe();
    for mode in ["auto", "on", "off"] {
        with_test_env(&[("WB_VECTORIZED", Some(mode))], || {
            db.check("SELECT id,NULLIF(s,'a'),CASE s WHEN 'a' THEN 'hit' ELSE 'miss' END,GREATEST(s,'a'),LEAST(s,'a') FROM p ORDER BY id",
                &["1|A|miss|a|A","2|<null>|hit|a|a","3|Á|miss|Á|a","4|<null>|miss|<null>|<null>"]);
            db.check(
                "SELECT NULLIF(s,'a'),CASE s WHEN 'a' THEN 'hit' ELSE 'miss' END FROM p WHERE id=1",
                &["A|miss"],
            );
            db.check(
                "SELECT id FROM p WHERE NULLIF(s,'a') IS NULL ORDER BY id",
                &["2", "4"],
            );
            db.check(
                "SELECT COUNT(NULLIF(s,'a')), SUM(NULLIF(s,'a') IS NULL) FROM p",
                &["2|2"],
            );
            db.check(
                "SELECT COUNT(NULLIF(s COLLATE utf8mb4_0900_ai_ci,'a')) FROM p",
                &["0"],
            );
            db.exec("START TRANSACTION");
            db.exec("UPDATE p SET n=9 WHERE NULLIF(s,'a') IS NULL");
            db.check("SELECT n FROM p ORDER BY id", &["<null>", "9", "2", "9"]);
            db.exec("ROLLBACK");
            db.check("SELECT n FROM p ORDER BY id", &["<null>", "1", "2", "3"]);
        });
    }
}

#[test]
fn generated_check_and_unique_expression_use_column_collation() {
    let mut db = Fixture::new();
    for (name, tail) in [
        (
            "gen",
            "g VARCHAR(20) AS (NULLIF(s,'a')) STORED, UNIQUE KEY uq(g)",
        ),
        ("func", "UNIQUE KEY uq ((NULLIF(s,'a')))"),
    ] {
        db.exec(&format!(
            "CREATE TABLE {name}(id INT PRIMARY KEY,s VARCHAR(12) COLLATE utf8mb4_bin,{tail})"
        ));
        db.exec(&format!(
            "INSERT INTO {name}(id,s) VALUES(1,'A'),(2,'a'),(3,'a')"
        ));
        db.error(&format!("INSERT INTO {name}(id,s) VALUES(4,'A')"), 1062);
        db.check(
            &format!("SELECT id FROM {name} ORDER BY id"),
            &["1", "2", "3"],
        );
    }
    db.check("SELECT g FROM gen ORDER BY id", &["A", "<null>", "<null>"]);
    db.exec(
        "CREATE TABLE guarded(s VARCHAR(12) COLLATE utf8mb4_bin,CHECK(NULLIF(s,'a') IS NOT NULL))",
    );
    db.exec("INSERT INTO guarded VALUES('A')");
    db.error("INSERT INTO guarded VALUES('a')", 3819);
}

#[test]
fn no_row_projection_preserves_session_state() {
    let mut db = Fixture::new();
    db.exec("SET sql_mode='STRICT_TRANS_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE,ERROR_FOR_DIVISION_BY_ZERO'");
    db.check("SELECT LAST_INSERT_ID(11)", &["11"]);
    for suffix in ["LIMIT 0", "FROM DUAL LIMIT 0", "LIMIT 1 OFFSET 1"] {
        db.check(&format!("SELECT LAST_INSERT_ID(22) {suffix}"), &[]);
        db.check("SELECT LAST_INSERT_ID()", &["11"]);
        db.check(&format!("SELECT JSON_EXTRACT('bad','$') {suffix}"), &[]);
    }
    db.check("SELECT COUNT(1/0) LIMIT 0", &[]);
    db.check("SHOW WARNINGS", &[]);
    db.check("SELECT GET_LOCK('contract_lock',0) LIMIT 0", &[]);
    db.check("SELECT IS_FREE_LOCK('contract_lock')", &["1"]);
    db.error("SELECT bad_col LIMIT 0", 1054);
}

#[test]
fn simple_case_null_skips_runtime_comparisons_only() {
    let mut db = Fixture::new();
    db.probe();
    db.check(
        "SELECT CASE NULL WHEN JSON_EXTRACT('bad','$') THEN 1 ELSE 2 END",
        &["2"],
    );
    db.check(
        "SELECT CASE n WHEN JSON_EXTRACT('bad','$') THEN 1 END FROM p WHERE id=1",
        &["<null>"],
    );
    db.check("SELECT CASE WHEN NULL IS NULL THEN 2 ELSE 1 END", &["2"]);
    db.error("SELECT CASE NULL WHEN ABS(1,2) THEN 1 END", 1582);
}

#[test]
fn validation_precedes_short_circuit_and_empty_input() {
    let mut db = Fixture::new();
    db.probe();
    for sql in [
        "SELECT IF(1,1,no_func_42())",
        "SELECT no_func_42(s) FROM p LIMIT 0",
        "PREPARE stmt FROM 'SELECT COALESCE(1,no_func_42())'",
        "INSERT INTO p VALUES(5,'x',IF(1,1,no_func_42()))",
    ] {
        db.error(sql, 1305);
    }
    db.check("SELECT COUNT(*) FROM p", &["4"]);
    db.error("SELECT 1 WHERE 0 AND missing=1", 1054);
    db.error("SELECT 1 WHERE 1 OR missing=1", 1054);
    db.error("SELECT WEEKOFYEAR('2024-01-01',NULL)", 1582);
    db.check(
        "SELECT WEEKOFYEAR('2021-01-01'),WEEK('2021-01-01',3)",
        &["53|53"],
    );
}

#[test]
fn extrema_coerce_before_parent_arithmetic() {
    let mut db = Fixture::new();
    db.check("SELECT GREATEST(1e0,9007199254740993)-9007199254740992,GREATEST(1,9007199254740993)-9007199254740992,LEAST(1e0,-9007199254740993)+9007199254740992",&["0|1|0"]);
}

#[test]
fn row_comparison_preserves_literal_provenance() {
    Fixture::new().check("SELECT (0x31,1)=(49,1),(0x31,1)<=>(49,1),(0x31,1)=(1,1),(b'1',2)>(0,2),(_binary 0x31,1)=(1,1)",&["1|1|0|1|1"]);
}

#[test]
fn temporal_and_numeric_conversion_domains() {
    let mut db = Fixture::new();
    db.check("SELECT CAST(0x31 AS YEAR),CAST(_binary 0x31 AS YEAR),CAST(b'1' AS YEAR),BIN('1e-2'),OCT('1e-2'),BIN(1e-2)",&["2049|2001|2001|1|1|0"]);
    db.check(
        "SELECT DATE(0),TIMESTAMP(0),CAST(0 AS DATE),TIMEDIFF('1 02:03:04','00:00:00')",
        &["0000-00-00|0000-00-00 00:00:00|0000-00-00|26:03:04"],
    );
    db.exec("CREATE TABLE dates AS SELECT CAST(0 AS DATE) AS d");
    db.check("SELECT d FROM dates", &["0000-00-00"]);
}

#[test]
fn json_value_document_and_conversion_warnings() {
    let mut db = Fixture::new();
    db.check(
        "SELECT JSON_VALUE('bad','$' RETURNING SIGNED DEFAULT 7 ON ERROR)",
        &["7"],
    );
    let warnings = db.rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0][1].to_display_string(), "3141");
    db.check(
        "SELECT JSON_VALUE('\"x\"','$' RETURNING SIGNED DEFAULT 7 ON ERROR)",
        &["7"],
    );
    db.check("SHOW WARNINGS", &[]);
    db.error(
        "SELECT JSON_VALUE('\"x\"','$' RETURNING SIGNED ERROR ON ERROR)",
        1690,
    );
}

#[test]
fn row_in_left_text_domain_and_singleton_coercion() {
    let mut db = Fixture::new();
    db.check("SELECT ('01',1) IN ((1,1)), ('01',1) IN ((1,1),(2,2)),(0x31,1) IN ((1,1),(2,2)), (0x31,1) IN ((49,1),(2,2)),(1,1) IN ((0x01,1),(2,2))", &["1|0|1|0|1"]);
    db.check(
        "SELECT ('01',1) IN ((1,1),(NULL,1)),('01',1) NOT IN ((1,1),(NULL,2))",
        &["<null>|1"],
    );
}

#[test]
fn multibyte_offsets_and_source_octets() {
    let mut db = Fixture::new();
    db.check("SELECT LOCATE('','中文',2),LOCATE('','中文',3),LOCATE('','中文',4),LOCATE('',_latin1 0xe941,2)",&["4|7|0|2"]);
    db.check("SELECT INSERT('a',2,1,'z'), INSERT('中文',3,1,'z'),INSERT('中文',4,1,'z'),HEX(QUOTE(_latin1 0xe9))",&["a|中文z|中文|27E927"]);
}

#[test]
fn empty_results_preserve_expression_metadata() {
    let mut db = Fixture::new();
    for suffix in ["", " WHERE 0", " LIMIT 0"] {
        let QueryResponse::ResultSet(result) =
            db.exec(&format!("SELECT UNHEX('41') AS b {suffix}"))
        else {
            panic!()
        };
        let b = &result.columns[0];
        assert_eq!(b.source.length, Some(4), "{suffix}");
        assert_eq!(b.source.wire_type, Some(253), "{suffix}");
        assert_eq!(b.source.flags & crate::mysql::protocol::NOT_NULL_FLAG, 0);
    }
    let QueryResponse::ResultSet(result) = db.exec("SELECT 'ab' REGEXP '^a' = 1") else {
        panic!()
    };
    assert_eq!(result.columns[0].name, "'ab' REGEXP '^a' = 1");
}

#[test]
fn json_integer_cast_preserves_non_integer_fallbacks() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE jdoc(id INT PRIMARY KEY, doc JSON)");
    db.exec(r#"INSERT INTO jdoc VALUES (1,'{"n":123}'),(2,'{"n":null}'),(3,'{"n":"42"}'),(4,'{"n":true}'),(5,'{}'),(6,NULL)"#);
    for mode in ["on", "off", "auto"] {
        with_test_env(&[("WB_VECTORIZED", Some(mode))], || {
            db.check(
                "SELECT id,CAST(doc->>'$.n' AS UNSIGNED) FROM jdoc ORDER BY id",
                &["1|123", "2|0", "3|42", "4|0", "5|<null>", "6|<null>"],
            );
            db.check(
                "SELECT SUM(CAST(doc->>'$.n' AS UNSIGNED)) FROM jdoc",
                &["165"],
            );
        });
    }
}

#[test]
fn encoded_input_survives_folding_and_compiled_aggregation() {
    let mut db = Fixture::new();
    db.probe();
    db.check(
        "SELECT SUM(CAST(0x31 AS YEAR)),SUM(CAST(_binary 0x31 AS YEAR)) FROM p",
        &["8196|8004"],
    );
    db.check(
        "SELECT HEX(INSERT(_latin1 0xe9,2,1,'z')),CHARSET(INSERT(_latin1 0xe9,2,1,'z'))",
        &["E9|latin1"],
    );
}
