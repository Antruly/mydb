use super::support::{execute_materialized as exec, result_rows};
use super::*;

fn fixture() -> (tempfile::TempDir, StorageQueryEngine, SessionContext) {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    (dir, engine, SessionContext::default())
}

#[track_caller]
fn run(engine: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> QueryResponse {
    exec(engine, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

#[track_caller]
fn setup(engine: &StorageQueryEngine, s: &mut SessionContext, sql: &[&str]) {
    for statement in sql {
        run(engine, s, statement);
    }
}

#[track_caller]
fn rows(engine: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<String>> {
    result_rows(run(engine, s, sql))
        .iter()
        .map(|r| r.iter().map(Value::to_display_string).collect())
        .collect()
}

#[test]
fn view_order_reaches_nested_limited_writes() {
    let (_dir, e, mut s) = fixture();
    setup(
        &e,
        &mut s,
        &[
            "CREATE TABLE score(id INT PRIMARY KEY,n INT)",
            "INSERT INTO score VALUES(1,5),(2,40),(3,10)",
            "CREATE VIEW ranked AS SELECT id AS k,n AS score FROM score ORDER BY score DESC",
            "CREATE VIEW nested_v AS SELECT k,score AS val FROM ranked",
            "CREATE VIEW positional AS SELECT id,n FROM score ORDER BY 2 DESC",
            "START TRANSACTION",
            "UPDATE nested_v SET val=99 LIMIT 1",
        ],
    );
    assert_eq!(rows(&e, &mut s, "SELECT id FROM score WHERE n=99"), [["2"]]);
    setup(
        &e,
        &mut s,
        &[
            "ROLLBACK",
            "START TRANSACTION",
            "DELETE FROM positional LIMIT 1",
        ],
    );
    assert_eq!(
        rows(&e, &mut s, "SELECT id FROM score ORDER BY id"),
        [["1"], ["3"]]
    );
    setup(
        &e,
        &mut s,
        &["ROLLBACK", "DELETE FROM ranked ORDER BY k ASC LIMIT 1"],
    );
    assert_eq!(
        rows(&e, &mut s, "SELECT id FROM score ORDER BY id"),
        [["2"], ["3"]]
    );
}

#[test]
fn view_dml_keeps_defining_database_for_functions() {
    let (_dir, e, mut s) = fixture();
    setup(
        &e,
        &mut s,
        &[
            "CREATE TABLE t(i INT PRIMARY KEY,n INT)",
            "INSERT INTO t VALUES(1,0),(2,0)",
            "CREATE FUNCTION pick(i INT) RETURNS INT DETERMINISTIC RETURN i=2",
            "CREATE VIEW chosen AS SELECT i,n FROM t WHERE pick(i)=1 WITH CHECK OPTION",
            "CREATE VIEW calc AS SELECT i,n,pick(i) AS p FROM t",
            "CREATE DATABASE caller",
            "USE caller",
            "CREATE FUNCTION pick(i INT) RETURNS INT DETERMINISTIC RETURN i<>2",
            "UPDATE test.chosen SET n=1",
            "UPDATE test.calc SET n=n+2 WHERE p=1",
        ],
    );
    assert_eq!(
        rows(&e, &mut s, "SELECT * FROM test.t ORDER BY i"),
        [["1", "0"], ["2", "3"]]
    );
    assert_eq!(
        exec(&e, &mut s, "INSERT INTO test.chosen VALUES(3,0)")
            .unwrap_err()
            .code(),
        1369
    );
    setup(
        &e,
        &mut s,
        &["DROP FUNCTION pick", "DELETE FROM test.chosen"],
    );
    assert_eq!(rows(&e, &mut s, "SELECT * FROM test.t"), [["1", "0"]]);
}

#[test]
fn stored_return_domain_and_ctas() {
    let (_dir, e, mut s) = fixture();
    setup(&e,&mut s,&[
        "CREATE TABLE t(i INT PRIMARY KEY)",
        "CREATE FUNCTION inc(i INT) RETURNS INT DETERMINISTIC RETURN i+1",
        "CREATE FUNCTION b(v VARCHAR(10)) RETURNS VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DETERMINISTIC RETURN v",
        "CREATE FUNCTION latin() RETURNS VARCHAR(10) CHARACTER SET latin1 DETERMINISTIC RETURN 'a'",
        "CREATE VIEW f AS SELECT inc(i) AS j,b('a') AS v FROM t"]);
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT b('a')='A',COLLATION(b('a')),CHARSET(latin())"
        ),
        [["0", "utf8mb4_bin", "latin1"]]
    );
    assert_eq!(rows(&e,&mut s,"SELECT column_type FROM information_schema.columns WHERE table_schema='test' AND table_name='f' ORDER BY ordinal_position"),[["int"],["varchar(10)"]]);
    setup(
        &e,
        &mut s,
        &[
            "CREATE TABLE empty_copy AS SELECT * FROM f",
            "CREATE ALGORITHM=TEMPTABLE VIEW tmp_v AS SELECT inc(i) AS j FROM t",
            "CREATE TABLE material_copy AS SELECT * FROM tmp_v",
            "CREATE TABLE direct_copy AS SELECT inc(i) AS j FROM t",
            "CREATE TABLE renamed_copy AS SELECT j AS x FROM f",
            "INSERT INTO t VALUES(1),(2)",
            "CREATE TEMPORARY TABLE copy_f AS SELECT * FROM f",
        ],
    );
    assert_eq!(
        rows(&e, &mut s, "SELECT table_name,column_type FROM information_schema.columns WHERE table_schema='test' AND table_name IN ('empty_copy','material_copy','direct_copy','renamed_copy') AND ordinal_position=1 ORDER BY table_name"),
        [["direct_copy","int"],["empty_copy","bigint"],["material_copy","int"],["renamed_copy","bigint"]]
    );
    assert_eq!(
        rows(&e, &mut s, "SELECT j FROM copy_f ORDER BY j"),
        [["2"], ["3"]]
    );
    assert!(rows(&e, &mut s, "SELECT * FROM f WHERE v='A'").is_empty());
}

#[test]
fn routine_out_targets_and_trigger_inout() {
    let (_dir, e, mut s) = fixture();
    setup(
        &e,
        &mut s,
        &[
            "SET sql_mode='STRICT_TRANS_TABLES'",
            "CREATE PROCEDURE bump(INOUT a INT) SET a=a+1",
            "CREATE PROCEDURE give(OUT a INT) SET a=300",
            "CREATE PROCEDURE overflow_io() BEGIN DECLARE x TINYINT DEFAULT 127; CALL bump(x); END",
            "CREATE PROCEDURE overflow_o() BEGIN DECLARE x TINYINT; CALL give(x); END",
            "CREATE PROCEDURE missing_o() BEGIN CALL give(zz); END",
        ],
    );
    for (name, code) in [
        ("overflow_io", 1264),
        ("overflow_o", 1264),
        ("missing_o", 1054),
    ] {
        assert_eq!(
            exec(&e, &mut s, &format!("CALL {name}()"))
                .unwrap_err()
                .code(),
            code
        );
    }
    setup(
        &e,
        &mut s,
        &[
            "CREATE TABLE t(a INT)",
            "CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW CALL bump(NEW.a)",
            "INSERT INTO t VALUES(1)",
        ],
    );
    assert_eq!(rows(&e, &mut s, "SELECT * FROM t"), [["2"]]);
}

#[test]
fn routine_cursor_uses_declaration_scope_and_into_exposes_first_row() {
    let (_dir, e, mut s) = fixture();
    setup(&e,&mut s,&[
        "CREATE PROCEDURE sc() BEGIN DECLARE a INT DEFAULT 1; DECLARE b INT; DECLARE c CURSOR FOR SELECT a; SET a=2; BEGIN DECLARE a INT DEFAULT 3; OPEN c; FETCH c INTO b; CLOSE c; END; SET @seen=b; END",
        "CALL sc()","CREATE TABLE t(i INT PRIMARY KEY)","INSERT INTO t VALUES(1),(2)",
        "CREATE PROCEDURE many() BEGIN DECLARE x INT DEFAULT 8; DECLARE CONTINUE HANDLER FOR 1172 SET @caught=x; SELECT i INTO x FROM t ORDER BY i; END","CALL many()"]);
    assert_eq!(rows(&e, &mut s, "SELECT @seen,@caught"), [["2", "1"]]);
}

#[test]
fn routine_simple_case_preserves_operand_collation() {
    let (_dir, e, mut s) = fixture();
    run(&e,&mut s,"CREATE FUNCTION branch_fn(v VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin) RETURNS INT DETERMINISTIC BEGIN CASE v WHEN 'A' THEN RETURN 1; ELSE RETURN 2; END CASE; END");
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT branch_fn('a'),branch_fn('A'),branch_fn(NULL)"
        ),
        [["2", "1", "2"]]
    );
}

#[test]
fn trigger_chain_preserves_generated_image_and_refreshes_after_ddl() {
    let (_dir, e, mut s) = fixture();
    setup(&e,&mut s,&[
        "CREATE TABLE t(i INT PRIMARY KEY, g INT AS (i*2) STORED, v INT AS (i+1) VIRTUAL)",
        "CREATE TABLE hist(tag INT,g INT NOT NULL,v INT NOT NULL)",
        "CREATE TRIGGER ai1 AFTER INSERT ON t FOR EACH ROW INSERT INTO hist VALUES(1,NEW.g,NEW.v)",
        "CREATE TRIGGER ai2 AFTER INSERT ON t FOR EACH ROW FOLLOWS ai1 INSERT INTO hist VALUES(2,NEW.g,NEW.v)",
        "INSERT INTO t(i) VALUES(2),(3)","DROP TRIGGER ai1","INSERT INTO t(i) VALUES(4)"]);
    assert_eq!(
        rows(&e, &mut s, "SELECT * FROM hist ORDER BY g,tag"),
        [
            ["1", "4", "3"],
            ["2", "4", "3"],
            ["1", "6", "4"],
            ["2", "6", "4"],
            ["2", "8", "5"]
        ]
    );
}

#[test]
fn trigger_and_event_ddl_validate_before_publish() {
    let (_dir, e, mut s) = fixture();
    run(&e, &mut s, "CREATE TABLE t(i INT)");
    for (sql,code) in [
        ("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW BEGIN DECLARE x INT; DECLARE x INT; END",1331),
        ("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW BEGIN LEAVE nope; END",1308),
        ("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW BEGIN DECLARE c CURSOR FOR SELECT 1; FETCH c INTO missing; END",1327),
        ("CREATE EVENT bad ON SCHEDULE EVERY 1 DAY DISABLE DO BEGIN OPEN missing; END",1324)
    ] {
        assert_eq!(exec(&e,&mut s,sql).unwrap_err().code(),code,"{sql}");
    }
    run(&e, &mut s, "INSERT INTO t VALUES(1)");
}

#[test]
fn event_past_and_replacement_semantics() {
    let (_dir, e, mut s) = fixture();
    setup(&e,&mut s,&[
        "SET sql_mode=''",
        "CREATE EVENT ev ON SCHEDULE AT '2099-01-01' DO SET @x=0",
        "CREATE EVENT past_window ON SCHEDULE EVERY 1 DAY STARTS '2019-01-01' ENDS '2020-01-01' DO SET @x=0"]);
    let db = e.database();
    assert!(db.event_definition("test", "past_window").is_none());
    let first = db.event_definition("test", "ev").unwrap();
    assert_eq!(
        exec(&e, &mut s, "ALTER EVENT ev ON SCHEDULE AT '2020-01-01'")
            .unwrap_err()
            .code(),
        1589
    );
    assert_eq!(
        db.event_definition("test", "ev").unwrap().schedule,
        first.schedule
    );
    setup(
        &e,
        &mut s,
        &[
            "SET sql_mode='PIPES_AS_CONCAT'",
            "ALTER EVENT ev ON SCHEDULE AT '2020-01-01' ON COMPLETION PRESERVE DO SET @x='a'||'b'",
        ],
    );
    let ev = db.event_definition("test", "ev").unwrap();
    assert_eq!(ev.status, crate::storage::EventStatusSchema::Disabled);
    assert!(ev.sql_mode.contains("PIPES_AS_CONCAT"));
    assert_eq!(ev.last_executed_ms, 0);
}

#[test]
fn event_dequeue_discards_stale_jobs_and_transfers_started_tick() {
    let (_dir, e, mut s) = fixture();
    run(
        &e,
        &mut s,
        "CREATE EVENT ev ON SCHEDULE AT '2099-01-01' ON COMPLETION PRESERVE DO SET @x=0",
    );
    let db = e.database();
    let queued = db.event_definition("test", "ev").unwrap();
    let crate::storage::EventScheduleSchema::OneShot {
        execute_at_ms: tick,
    } = queued.schedule
    else {
        panic!()
    };
    run(&e, &mut s, "ALTER EVENT ev COMMENT 'queued'");
    assert!(!db.run_current_event(&queued, tick, || panic!("stale body ran")));
    let current = db.event_definition("test", "ev").unwrap();
    assert!(db.run_current_event(&current, tick, || {
        run(&e, &mut s, "ALTER EVENT ev COMMENT 'running'");
    }));
    let updated = db.event_definition("test", "ev").unwrap();
    assert_eq!(updated.last_executed_ms, tick);
    assert!(!db.run_current_event(&updated, tick, || panic!("duplicate body ran")));
    run(&e, &mut s, "DROP EVENT ev");
    run(
        &e,
        &mut s,
        "CREATE EVENT ev ON SCHEDULE AT '2099-01-01' ON COMPLETION PRESERVE DO SET @x=0",
    );
    assert!(!db.complete_event_if_version(&queued).unwrap());
    assert!(db
        .record_event_run("test", "ev", queued.schema_version, tick)
        .unwrap()
        .is_none());
    assert_eq!(
        db.event_definition("test", "ev").unwrap().last_executed_ms,
        0
    );
}

#[test]
fn routine_limit_parameters_rebind_and_shadow() {
    let (_dir, e, mut s) = fixture();
    setup(&e,&mut s,&[
        "CREATE TABLE t(i INT PRIMARY KEY)","INSERT INTO t VALUES(1),(2),(3)",
        "CREATE PROCEDURE lim(IN n INT, IN offv INT) BEGIN DECLARE x INT DEFAULT 0; DECLARE y INT DEFAULT 0; SELECT i INTO x FROM t ORDER BY i LIMIT offv,n; BEGIN DECLARE offv INT DEFAULT 2; SELECT i INTO y FROM t ORDER BY i LIMIT n OFFSET offv; END; SET @first=x; SET @second=y; END",
        "CALL lim(1,1)"
    ]);
    assert_eq!(rows(&e, &mut s, "SELECT @first,@second"), [["2", "3"]]);
    run(&e, &mut s, "CALL lim(1,0)");
    assert_eq!(rows(&e, &mut s, "SELECT @first,@second"), [["1", "3"]]);
    assert_eq!(
        exec(
            &e,
            &mut s,
            "CREATE PROCEDURE bad(n VARCHAR(8)) SELECT i FROM t LIMIT n"
        )
        .unwrap_err()
        .code(),
        1064
    );
    assert_eq!(
        exec(&e, &mut s, "CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW BEGIN DECLARE n INT DEFAULT 1; SELECT i FROM t LIMIT n; END")
            .unwrap_err().code(), 1415
    );
    assert_eq!(
        exec(&e, &mut s, "CREATE PROCEDURE bad() SELECT i FROM t LIMIT n")
            .unwrap_err()
            .code(),
        1327
    );
}
