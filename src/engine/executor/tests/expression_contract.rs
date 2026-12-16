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

#[test]
fn expression_1216_hex_mixed_domains_and_ctas() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE h(n DOUBLE,s VARCHAR(10),d DECIMAL(7,2))");
    db.exec("INSERT INTO h VALUES (0.3,'2.5',2.50),(NULL,NULL,NULL)");
    db.check(
        "SELECT n+0x41,0x41+s,0x41+d,d*0x02,s%0x41 FROM h ORDER BY n",
        &[
            "<null>|<null>|<null>|<null>|<null>",
            "65.3|67.5|67.50|5.00|2.5",
        ],
    );
    db.exec("CREATE TABLE copied AS SELECT '2.5'+0x41 v,0x41+2.5 d");
    db.check("SELECT v,d FROM copied", &["67.5|67.5"]);
    db.check(
        "SELECT 0x41+2.5e0,2.5e0+X'41',SUM('2.5'+0x41)",
        &["67.5|67.5|67.5"],
    );
}

#[test]
fn expression_1216_binary_window_and_empty_groups() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE bits(i INT PRIMARY KEY,b VARBINARY(4))");
    db.exec("INSERT INTO bits VALUES (1,X'0102'),(2,NULL),(3,X'0003')");
    for mode in ["off", "auto"] {
        with_test_env(&[("WB_VECTORIZED", Some(mode))], || {
            for _ in 0..4 {
                for filter in ["i=2", "i<0"] {
                    db.check(&format!("SELECT HEX(BIT_AND(b)),HEX(BIT_OR(b)),HEX(BIT_XOR(b)) FROM bits WHERE {filter}"), &["FFFFFFFF|00000000|00000000"]);
                }
            }
            db.check("SELECT HEX(BIT_OR(b) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING)),HEX(BIT_AND(b) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING)) FROM bits ORDER BY i", &["00000000|FFFFFFFF","0102|0102","00000000|FFFFFFFF"]);
            db.check("SELECT HEX(BIT_XOR(b) OVER (ORDER BY i)),BIT_XOR(i) OVER (ORDER BY i),BIT_OR(0x41) OVER() FROM bits ORDER BY i", &["0102|1|65","0102|3|65","0101|0|65"]);
        });
    }
}

#[test]
fn expression_1216_div_exact_quotient_and_scale() {
    let mut db = Fixture::new();
    db.check("SELECT 0.3e0 DIV 0.1,0.3 DIV 0.1e0,1e0 DIV 0.00001,9007199254740993.0 DIV 1e0,9223372036854775807 DIV 1e0",
        &["3|3|100000|9007199254740993|9223372036854775807"]);
    db.check(
        "SELECT 1.0000/6,1.00000/6,1.000000/6,1.00000/6*6,1.00000/6=0.166666666",
        &["0.16666667|0.166666666|0.1666666667|0.999999996|1"],
    );
    db.exec("CREATE TABLE q(n DOUBLE, d DECIMAL(16,5), r DECIMAL(16,9) AS (d/6) STORED, CHECK(n DIV 0.1=3))");
    db.exec("INSERT INTO q(n,d) VALUES(0.3,-1)");
    db.check("SELECT r,n DIV 0.1 FROM q", &["-0.166666666|3"]);
}

#[test]
fn expression_1216_temporal_carry() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE clock_input(t VARCHAR(40))");
    db.exec("INSERT INTO clock_input VALUES('2024-02-29 23:59:59.9999999')");
    let sql="SELECT DATE(t),CAST(t AS DATE),DAYOFYEAR(t),DATE_FORMAT(t,'%Y-%m-%d %T.%f') FROM clock_input";
    db.check(
        sql,
        &["2024-03-01|2024-03-01|61|2024-03-01 00:00:00.000000"],
    );
    db.check(
        "SELECT TIME(t),TIME_TO_SEC(t),HOUR(t),MICROSECOND(t),CAST(t AS TIME(3)) FROM clock_input",
        &["24:00:00|86400|24|0|24:00:00"],
    );
    db.check("SELECT DATE('9999-12-31 23:59:59.9999999')", &["<null>"]);
    db.exec("SET sql_mode='TIME_TRUNCATE_FRACTIONAL'");
    db.check(
        sql,
        &["2024-02-29|2024-02-29|60|2024-02-29 23:59:59.999999"],
    );
}

#[test]
fn expression_1216_null_numeric_diagnostics() {
    let mut db = Fixture::new();
    db.check("SELECT NULL+'a'", &["<null>"]);
    assert_eq!(db.rows("SHOW WARNINGS")[0][1].to_display_string(), "1292");
    db.check("SELECT 'a' DIV NULL, '' DIV 2", &["<null>|0"]);
    let warnings = db.rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 2);
    assert!(warnings
        .iter()
        .all(|row| row[1].to_display_string() == "1292"));
    db.check("SELECT NULL DIV 'a'", &["<null>"]);
    db.check("SHOW WARNINGS", &[]);
    db.exec("CREATE TABLE n(v DOUBLE)");
    db.exec("SET sql_mode='STRICT_TRANS_TABLES'");
    db.error("INSERT INTO n VALUES(NULL+'a')", 1292);
    db.error("INSERT INTO n VALUES('a' DIV NULL)", 1292);
    db.check("SELECT COUNT(*) FROM n", &["0"]);
}

#[test]
fn expression_1216_static_path_and_empty_regexp() {
    let mut db = Fixture::new();
    db.probe();
    for sql in [
        "SELECT JSON_VALUE(NULL,'$[')",
        "SELECT JSON_VALUE('bad','$[' RETURNING SIGNED)",
        "SELECT JSON_VALUE(s,'$[') FROM p WHERE FALSE",
        "SELECT IF(1,1,JSON_VALUE(s,'$[')) FROM p",
    ] {
        db.error(sql, 3143);
    }
    db.check("SELECT REGEXP_REPLACE('','^','x'),REGEXP_REPLACE('','a*','$1'),REGEXP_REPLACE('a','$','x')",&["||ax"]);
    db.error("SELECT REGEXP_REPLACE('','[','x')", 3696);
    db.error("SELECT REGEXP_REPLACE('','a','x',2)", 3686);
    db.error("SELECT REGEXP_REPLACE('','a','x',0)", 1583);
    db.check(
        "SELECT FORMAT_PATH(CONCAT(@@datadir,'/test/t.ibd')),FORMAT_PATH(NULL)",
        &["@@datadir/test/t.ibd|<null>"],
    );
}

#[test]
fn comparison_domains_and_list_bytes() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE cmp(n bigint,u bigint unsigned,s varchar(16))");
    db.exec("INSERT INTO cmp VALUES(-1,18446744073709551615,'a'),(-2,18446744073709551614,'a,b'),(NULL,NULL,NULL)");
    db.check("SELECT n=u,n IN(u),n IN(u,NULL),n NOT IN(u,0),CASE n WHEN u THEN 1 ELSE 0 END,FIELD(u,n,0),FIND_IN_SET('á',s) FROM cmp ORDER BY n", &["<null>|<null>|<null>|<null>|0|0|<null>","0|0|1|0|1|1|1","0|0|1|0|1|1|0"]);
    db.check("SELECT -1 IN(18446744073709551615,0), FIELD(-1,18446744073709551615,1.0),CASE -1 WHEN 18446744073709551615 THEN 7 ELSE 1 DIV 0 END", &["0|0|7"]);
    db.check("SELECT FIND_IN_SET('á','a'),FIND_IN_SET('a','á'),FIND_IN_SET('á','a,'),FIND_IN_SET('á','a,b'),FIND_IN_SET('','a,'),FIND_IN_SET(_binary'a',_binary'A')", &["0|1|0|1|2|0"]);
}

#[test]
fn calendar_and_radix_boundaries() {
    let mut db = Fixture::new();
    db.exec("SET time_zone='+00:00'");
    db.check("SELECT FROM_DAYS(3652424),FROM_DAYS(3652425),FROM_DAYS(3652499),FROM_DAYS(3652500),FROM_DAYS(9999999)", &["9999-12-31|<null>|<null>|0000-00-00|0000-00-00"]);
    let warnings = db.rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 2);
    assert!(warnings.iter().all(|r| r[1].to_display_string() == "1441"));
    db.check("SELECT CAST(FROM_UNIXTIME('1.5') AS CHAR),CAST(FROM_UNIXTIME(1.50) AS CHAR),CAST(FROM_UNIXTIME(1e0) AS CHAR)", &["1970-01-01 00:00:01.500000|1970-01-01 00:00:01.50|1970-01-01 00:00:01.000000"]);
    db.check("SELECT BIN(1e-20),BIN(1e-2),OCT(1e15),CONV(9.9e20,10,16),CONV(1e15,16,10),CONV(1000000000000000,10,16)", &["1|0|1|9|7701|38D7EA4C68000"]);
}

#[test]
fn slicing_and_predicate_ctas_domains() {
    let mut db = Fixture::new();
    db.exec("SET sql_mode='PIPES_AS_CONCAT'");
    db.exec("CREATE TABLE slices AS SELECT HEX(LEFT(_binary 0xC380FF61,2)) AS h, 'ab' REGEXP '^a'=1 AS r, 2*3||4 AS p, RIGHT(NULL,2) AS missing");
    db.check("SELECT h,r,p,missing FROM slices", &["C380|1|68|<null>"]);
    let fields = db.rows("SHOW COLUMNS FROM slices");
    assert_eq!(fields[0][1].to_display_string(), "varchar(4)");
    assert_eq!(fields[0][4].to_display_string(), "");
    db.exec("INSERT INTO slices (missing) VALUES (NULL)");
    db.check("SELECT h,r,p FROM slices WHERE r=0", &["|0|0"]);
    for f in &fields[..3] {
        assert_eq!(f[2].to_display_string(), "NO");
    }
    assert_eq!(fields[3][2].to_display_string(), "YES");
}

#[test]
fn geojson_precision_boxes_and_reference_systems() {
    let mut db = Fixture::new();
    db.check(
        "SELECT ST_ASGEOJSON(POINT(1.25,-2.55),1,1)",
        &[r#"{"bbox": [1.2, -2.6, 1.2, -2.6], "type": "Point", "coordinates": [1.2, -2.6]}"#],
    );
    db.check("SELECT JSON_EXTRACT(g,'$.bbox','$.geometries[1].bbox','$.crs.properties.name') FROM (SELECT ST_ASGEOJSON(ST_GEOMFROMTEXT('GEOMETRYCOLLECTION(POINT(1 2),POINT(3 4))',4326),2,7) AS g) t", &[r#"[[2.0, 1.0, 4.0, 3.0], [4.0, 3.0, 4.0, 3.0], "urn:ogc:def:crs:EPSG::4326"]"#]);
    db.check("SELECT JSON_EXTRACT(ST_ASGEOJSON(ST_GEOMFROMTEXT('GEOMETRYCOLLECTION EMPTY',4326),0,3),'$.bbox','$.crs.properties.name'), ST_ASGEOJSON(POINT(1,2),NULL,9)", &[r#"["EPSG:4326"]|<null>"#]);
    for (input, code) in [
        ("-1", 1411),
        ("1,8", 1411),
        ("1.5", 3064),
        ("2147483648", 1411),
    ] {
        db.error(&format!("SELECT ST_ASGEOJSON(POINT(1,2),{input})"), code);
    }
}

#[test]
fn sliding_bitwise_frames_match_independent_reductions() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE moving(i int primary key, n bigint unsigned, b varbinary(4))");
    let sample: Vec<_> = (0..79u64)
        .map(|i| (i % 13 >= 4).then_some(i.wrapping_mul(0xaca31fd8e76d5217)))
        .collect();
    let items = sample
        .iter()
        .enumerate()
        .map(|(i, v)| match v {
            None => format!("({i},NULL,NULL)"),
            Some(v) => format!("({i},{v},X'{:04x}')", v & 65535),
        })
        .collect::<Vec<_>>()
        .join(",");
    db.exec(&format!("INSERT INTO moving VALUES {items}"));
    for (lo, hi) in [(2, 0), (17, 4), (0, 5)] {
        let frame = format!("OVER(ORDER BY i ROWS BETWEEN {lo} PRECEDING AND {hi} FOLLOWING)");
        for f in ["BIT_AND", "BIT_OR", "BIT_XOR"] {
            let rows = db.rows(&format!(
                "SELECT {f}(n) {frame},HEX({f}(b) {frame}) FROM moving ORDER BY i"
            ));
            assert_eq!(rows.len(), sample.len());
            for (i, row) in rows.iter().enumerate() {
                let slice = &sample[i.saturating_sub(lo)..(i + hi + 1).min(sample.len())];
                let x = slice.iter().flatten().fold(
                    if f == "BIT_AND" { u64::MAX } else { 0 },
                    |a, v| match f {
                        "BIT_AND" => a & v,
                        "BIT_OR" => a | v,
                        _ => a ^ v,
                    },
                );
                let hex = if slice.iter().all(Option::is_none) {
                    format!("{:08X}", x as u32)
                } else {
                    format!("{:04X}", x as u16)
                };
                assert_eq!(row[0].to_display_string(), x.to_string(), "{f}/{i}");
                assert_eq!(row[1].to_display_string(), hex, "{f}/{i}");
            }
        }
    }
    db.exec("INSERT INTO moving VALUES(79,1,X'01')");
    db.error(
        "SELECT BIT_XOR(b) OVER(ORDER BY i ROWS 4 PRECEDING) FROM moving",
        3513,
    );
}

#[test]
fn sibling_json_navigation_and_borrowed_kernels() {
    let mut db = Fixture::new();
    db.exec("CREATE TABLE encoded(i int primary key, t text, j json, b varbinary(32))");
    db.exec(r#"INSERT INTO encoded VALUES(1,'T W E=','{"a":{"x":1,"y":null},"arr":[2,3]}',X'FF0100'),(2,NULL,NULL,NULL)"#);
    for mode in ["off", "auto", "on"] {
        with_test_env(&[("WB_VECTORIZED", Some(mode))], || {
            db.check("SELECT HEX(FROM_BASE64(t)),BIT_COUNT(b),HEX(UNCOMPRESS(COMPRESS(b))),UNCOMPRESSED_LENGTH(COMPRESS(t)),JSON_QUOTE(t) FROM encoded ORDER BY i", &[r#"4D61|9|FF0100|6|"T W E=""#,"<null>|<null>|<null>|<null>|<null>"]);
            db.check("SELECT JSON_EXTRACT(j,'$.a.x','$.a.y','$.a.x','$.missing.x','$.missing.y','$.arr[*]','$.arr[last]','$.arr[0]') FROM encoded ORDER BY i", &["[1, null, 1, 2, 3, 3, 2]","<null>"]);
            db.check("SELECT JSON_EXTRACT(j,'$.missing.x','$.missing.y'),JSON_EXTRACT(j,'$.a.x','$.a.none') FROM encoded WHERE i=1", &["<null>|[1]"]);
        });
    }
}

#[test]
fn scalar_cost_counts_each_call_and_declines_unresolved_queries() {
    let db = Fixture::new();
    let cost = |sql| {
        super::super::workload_execution::estimate_statement_cost(
            &db.engine.db,
            &parse_statement(sql).unwrap(),
        )
        .unwrap()
    };
    let one = cost("SELECT ABS(-1)").unwrap();
    assert!(one > 1.0);
    let repeated = cost("SELECT ABS(-1),ABS(ABS(-1))").unwrap();
    assert!((repeated - 1.0 - 3.0 * (one - 1.0)).abs() < 1e-10);
    assert_eq!(cost("SELECT some_unregistered_call(1)"), None);
    assert_eq!(cost("SELECT (SELECT ABS(-1))"), None);
}

#[test]
fn concrete_paths_preserve_left_to_right_mutations_and_json_precision() {
    let mut db = Fixture::new();
    db.check(r#"SELECT JSON_SET('{"a":[1,2]}','$.a[0]',9,'$.a[last]',3,'$.b',1), JSON_REMOVE('[1,2,3]','$[0]','$[0]'),JSON_ARRAY_INSERT('[1,2]','$[1]',0,'$[1]',5)"#,&[r#"{"a": [9, 3], "b": 1}|[3]|[1, 5, 0, 2]"#]);
    db.error("SELECT JSON_SET('[1]','$[*]',5)", 3149);
    db.check(
        "SELECT JSON_EXTRACT('[18446744073709551616]','$[0]')",
        &["18446744073709551616"],
    );
}

#[test]
fn conv_prefix_and_input_base_sign_diagnostics() {
    let mut db = Fixture::new();
    db.check(
        "SELECT CONV('1z',10,16),CONV(9.9e20,10,16),CONV('-9223372036854775808',-10,16)",
        &["1|9|8000000000000000"],
    );
    assert!(db.rows("SHOW WARNINGS").is_empty());
    db.check("SELECT CONV(' ',10,16),CONV('9223372036854775808',-10,16),CONV('-18446744073709551616',10,16),CONV('x',10,16)", &["0|7FFFFFFFFFFFFFFF|0|0"]);
    let warnings = db.rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 4);
    assert!(warnings.iter().all(|r| r[1].to_display_string() == "1292"));
}

#[test]
fn binary_substring_aliases_keep_bounds_and_temporary_metadata() {
    let mut db = Fixture::new();
    db.exec("CREATE TEMPORARY TABLE short_strings AS SELECT HEX(SUBSTRING(_binary 0xC380FF61,2,2)) AS a, HEX(SUBSTR(_binary 0xC380FF61,2,2)) AS b, HEX(MID(_binary 0xC380FF61,2,2)) AS c");
    db.check("SELECT * FROM short_strings", &["80FF|80FF|80FF"]);
    for field in db.rows("SHOW COLUMNS FROM short_strings") {
        assert_eq!(field[1].to_display_string(), "varchar(4)");
        assert_eq!(field[2].to_display_string(), "NO");
        assert_eq!(field[4].to_display_string(), "");
        assert_eq!(field[5], Value::String("NULL".into()));
    }
    db.exec("CREATE TABLE permanent_strings(s varchar(8) not null)");
    let row = &db.rows("SHOW COLUMNS FROM permanent_strings")[0];
    assert_eq!(row[4], Value::Null);
    assert_eq!(row[5].to_display_string(), "");
}

#[test]
fn string_metadata_tracks_strict_mode_changes() {
    let mut db = Fixture::new();
    for (mode, nullable) in [
        ("STRICT_TRANS_TABLES", true),
        ("", false),
        ("STRICT_ALL_TABLES", true),
        ("ERROR_FOR_DIVISION_BY_ZERO", false),
    ] {
        db.exec(&format!("SET sql_mode='{mode}'"));
        for suffix in ["", " LIMIT 0"] {
            let QueryResponse::ResultSet(result) = db.exec(&format!(
                "SELECT LEFT('abc',2),RIGHT('abc',2),SUBSTR('abc',1,2),CONCAT('a','b'),CONCAT_WS(',',1,2) {suffix}"
            )) else {
                panic!()
            };
            assert_eq!(result.columns.len(), 5);
            for column in result.columns {
                assert_eq!(
                    column.source.flags & crate::mysql::protocol::NOT_NULL_FLAG == 0,
                    nullable,
                    "{mode} {suffix} {}",
                    column.name
                );
            }
        }
        db.exec("CREATE TEMPORARY TABLE mode_strings AS SELECT HEX(LEFT(_binary 0xc380ff61,2)) h, RIGHT('abc',2) r, MID(_binary 0xc380ff61,2,2) b, CONCAT('a','b') c, CONCAT_WS(',',1,2) w, 'a' REGEXP 'a' AS p");
        let fields = db.rows("SHOW COLUMNS FROM mode_strings");
        assert_eq!(fields.len(), 6);
        for f in &fields[..5] {
            assert_eq!(
                f[2].to_display_string(),
                if nullable { "YES" } else { "NO" },
                "{mode} {f:?}"
            );
            assert_eq!(
                f[4],
                if nullable {
                    Value::Null
                } else {
                    Value::String(String::new())
                }
            );
        }
        assert_eq!(fields[5][2].to_display_string(), "NO");
        db.exec("INSERT INTO mode_strings(p) VALUES(0)");
        db.check(
            "SELECT h,HEX(b),c FROM mode_strings WHERE p=0",
            &[if nullable {
                "<null>|<null>|<null>"
            } else {
                "||"
            }],
        );
        db.exec("DROP TEMPORARY TABLE mode_strings");
    }
}

#[test]
fn expression_compat_temporal_diagnostics_and_scales() {
    let mut db = Fixture::new();
    db.exec("SET time_zone='+00:00'");
    db.check(
        "SELECT DATE('24:00:00'),YEAR('839:00:00'),HOUR('2024-00-01'),TIME('1969-12-31')",
        &["2024-00-00|839|0|<null>"],
    );
    assert_eq!(
        db.rows("SHOW WARNINGS")
            .iter()
            .map(|row| row[1].to_display_string())
            .collect::<Vec<_>>(),
        ["4095", "4095", "1292", "1292"]
    );
    db.check("SELECT UNIX_TIMESTAMP('2024-00-01'), UNIX_TIMESTAMP(20240101010203.123),UNIX_TIMESTAMP('2024-01-01 23:59:59.9999999')",&["0|1704070923.123|1704153600.000000"]);
    db.check("SHOW WARNINGS", &[]);
    db.check(
        "SELECT OCT('1234567890123456789012345')",
        &["1777777777777777777777"],
    );
    assert_eq!(db.rows("SHOW WARNINGS")[0][1].to_display_string(), "1292");
}

#[test]
fn expression_compat_routing_and_lookahead() {
    let mut db = Fixture::new();
    db.check("SELECT REGEXP_REPLACE('a🐈a','(?=a)','-'),REGEXP_INSTR('猫ab','(?=ab)'),REGEXP_LIKE('x','(?=y)')",&["-a🐈-a|2|0"]);
    db.check(
        "SELECT -0x41, ABS(0x41), BIT_COUNT('2.5'),NULL BETWEEN 1 AND 3",
        &["-65|65|1|<null>"],
    );
    db.check(
        "SELECT INTERVAL(NULL,1,2),INTERVAL(3,1,2),0x41+1",
        &["-1|2|66"],
    );
}

#[test]
fn expression_window_modifiers_partition_and_frame_semantics() {
    let mut db = Fixture::new();
    db.exec(
        "CREATE TABLE nav(i INT PRIMARY KEY,g INT,v INT,s VARCHAR(8) COLLATE utf8mb4_0900_ai_ci)",
    );
    db.exec("INSERT INTO nav VALUES(1,1,NULL,'a'),(2,1,5,'A'),(3,1,NULL,'á'),(4,1,5,NULL),(5,1,7,'b'),(6,2,NULL,NULL)");
    db.check("SELECT i,LAG(v,1,-1) IGNORE NULLS OVER w,LEAD(v,2,-1) IGNORE NULLS OVER w,LAG(v,0) IGNORE NULLS OVER w FROM nav WINDOW w AS (PARTITION BY g ORDER BY i) ORDER BY i",&["1|-1|5|<null>","2|-1|7|5","3|5|7|<null>","4|5|-1|5","5|5|-1|7","6|-1|-1|<null>"]);
    db.check("SELECT i,FIRST_VALUE(v) IGNORE NULLS OVER w,LAST_VALUE(v) IGNORE NULLS OVER w,NTH_VALUE(v,2) IGNORE NULLS OVER w FROM nav WINDOW w AS (PARTITION BY g ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) ORDER BY i",&["1|5|5|<null>","2|5|5|<null>","3|5|5|5","4|5|7|7","5|5|7|7","6|<null>|<null>|<null>"]);
    db.check("SELECT i,COUNT(DISTINCT s) OVER (PARTITION BY g ORDER BY i),SUM(DISTINCT v) OVER (PARTITION BY g ORDER BY i ROWS BETWEEN 2 PRECEDING AND CURRENT ROW),AVG(DISTINCT v) OVER(PARTITION BY g) FROM nav ORDER BY i",&["1|1|<null>|6.0000","2|1|5|6.0000","3|1|5|6.0000","4|1|5|6.0000","5|2|12|6.0000","6|0|<null>|<null>"]);
    db.error("SELECT COUNT(DISTINCT g,v) OVER() FROM nav", 1235);
    db.error("SELECT SUM(v) IGNORE NULLS OVER() FROM nav", 1235);
}

#[test]
fn expression_spatial_constructive_operations() {
    let mut db = Fixture::new();
    db.exec("SET @a=ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 2,0 0))'),@b=ST_GeomFromText('POLYGON((1 0,3 0,3 2,1 2,1 0))')");
    db.check("SELECT ST_AREA(ST_UNION(@a,@b)),ST_AREA(ST_INTERSECTION(@a,@b)),ST_AREA(ST_DIFFERENCE(@a,@b)),ST_AREA(ST_SYMDIFFERENCE(@a,@b))",&["6|2|2|4"]);
    db.check("SELECT ST_ISEMPTY(ST_DIFFERENCE(@a,@a)),ST_GEOMETRYTYPE(ST_INTERSECTION(@a,ST_GeomFromText('POLYGON((2 0,3 0,3 1,2 1,2 0))'))),ST_AStext(ST_INTERSECTION(POINT(2,2),@a)), ST_BUFFER(NULL,1)",&["1|LINESTRING|POINT(2 2)|<null>"]);
    db.check("SELECT ST_AREA(ST_BUFFER(POINT(0,0),2,ST_BUFFER_STRATEGY('point_square'))),ST_NUMPOINTS(ST_EXTERIORRING(ST_BUFFER(POINT(0,0),1,ST_BUFFER_STRATEGY('point_circle',8)))), ST_ISEMPTY(ST_BUFFER(@a,-3))",&["16|9|1"]);
    db.error("SELECT ST_BUFFER(POINT(1,1),-1)", 1210);
    db.error("SELECT ST_UNION(POINT(0,0),ST_SRID(POINT(0,0),4326))", 3033);
}
