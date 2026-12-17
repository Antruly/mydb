use super::*;

fn query_rows(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<Value>> {
    let QueryResponse::ResultSet(result) = engine.execute(sql).unwrap() else {
        panic!("expected result set for {sql}");
    };
    result.rows
}

#[test]
fn sys_config_statement_atomicity_predicates_and_durable_file() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let err = engine.execute("INSERT INTO sys.sys_config (variable, value) VALUES ('audit_a', '1'), ('audit_b', '2'), ('audit_a', '3')").unwrap_err();
    assert_eq!(err.code(), crate::error::catalog::ER_DUP_ENTRY.code());
    assert!(query_rows(
        &engine,
        "SELECT variable FROM sys.sys_config WHERE variable LIKE 'audit_%'"
    )
    .is_empty());

    engine.execute("INSERT INTO sys.sys_config (variable, value, set_time) VALUES ('audit_null', 'NULL', '2001-01-01 00:00:00')").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT set_time FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("2001-01-01 00:00:00".to_string())
    );
    engine
        .execute("DELETE FROM sys.sys_config WHERE value = NULL")
        .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT value FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("NULL".to_string())
    );
    engine.execute("UPDATE sys.sys_config SET value='changed' WHERE variable IN ('audit_null') AND set_time < '2002-01-01'").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT value FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("changed".to_string())
    );

    engine.execute("INSERT INTO sys.sys_config (variable, value) VALUES ('audit_null', 'again') ON DUPLICATE KEY UPDATE value='updated'").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT value FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("updated".to_string())
    );
    engine.execute("INSERT INTO sys.sys_config (variable, value) VALUES ('audit_null', 'from_values') ON DUPLICATE KEY UPDATE value=VALUES(value)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT value FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("from_values".to_string())
    );
    engine
        .execute(
            "UPDATE sys.sys_config SET value=CONCAT(value, '_suffix') WHERE variable='audit_null'",
        )
        .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT value FROM sys.sys_config WHERE variable='audit_null'"
        )[0][0],
        Value::String("from_values_suffix".to_string())
    );
    engine.execute("UPDATE sys.sys_config SET value=sys.sys_get_config('audit_null', 'fallback') WHERE variable='audit_null'").unwrap();
    let replace = engine
        .execute("REPLACE INTO sys.sys_config (variable, value) VALUES ('audit_null', 'replaced')")
        .unwrap();
    assert!(matches!(
        replace,
        QueryResponse::OkAffected { affected_rows: 2 }
    ));
    let on_disk = std::fs::read_to_string(dir.path().join("system/sys_config.json")).unwrap();
    assert!(on_disk.contains("replaced"));
    let mut session = SessionContext::default();
    engine.execute_with_session(&mut session, "BEGIN").unwrap();
    let err = engine
        .execute_with_session(
            &mut session,
            "INSERT INTO sys.sys_config (variable,value) VALUES ('in_txn','x')",
        )
        .unwrap_err();
    assert_eq!(
        err.code(),
        crate::error::catalog::ER_NOT_SUPPORTED_YET.code()
    );
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    engine
        .execute_with_session(&mut session, "SET autocommit=0")
        .unwrap();
    let err = engine
        .execute_with_session(
            &mut session,
            "UPDATE sys.sys_config SET value='bad' WHERE variable='audit_null'",
        )
        .unwrap_err();
    assert_eq!(
        err.code(),
        crate::error::catalog::ER_NOT_SUPPORTED_YET.code()
    );
}

#[test]
fn sys_schema_errors_and_metadata_are_honest() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let err = engine.execute("SELECT `ab系统`()").unwrap_err();
    assert!(!err.message().is_empty());
    engine.execute("CREATE TABLE synonym_base(n INT)").unwrap();
    engine
        .execute("INSERT INTO synonym_base VALUES(77)")
        .unwrap();
    engine
        .execute("CALL sys.create_synonym_db('test', 'syn_test')")
        .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT n FROM syn_test.synonym_base")[0][0].to_display_string(),
        "77"
    );
    for sql in [
        "CALL sys.create_synonym_db('test', 'syn_test')",
        "CALL sys.create_synonym_db('missing_syn_src', 'missing_syn_dst')",
    ] {
        assert_eq!(
            engine.execute(sql).unwrap_err().code(),
            crate::error::catalog::ER_SIGNAL_EXCEPTION.code()
        );
    }
    let err = engine
        .execute("CALL sys.ps_setup_enable_consumer()")
        .unwrap_err();
    assert_eq!(
        err.code(),
        crate::error::catalog::ER_SP_WRONG_NO_OF_ARGS.code()
    );
    assert_eq!(query_rows(&engine, "SELECT routine_name FROM information_schema.routines WHERE routine_schema='sys' AND routine_name='format_pico_time'").len(), 0);
    let create = query_rows(&engine, "SHOW CREATE FUNCTION sys.format_bytes");
    assert!(create[0][2].to_display_string().contains("`bytes` text"));
    assert!(!create[0][2].to_display_string().contains("RETURN NULL"));
    assert_eq!(
        query_rows(&engine, "SHOW CREATE FUNCTION sys.FORMAT_BYTES").len(),
        1
    );
    assert_eq!(query_rows(&engine, "SELECT parameter_name FROM information_schema.parameters WHERE specific_schema='sys' AND specific_name='format_bytes' AND ordinal_position=1")[0][0], Value::String("bytes".to_string()));
    assert_eq!(query_rows(&engine, "SELECT dtd_identifier FROM information_schema.parameters WHERE specific_schema='sys' AND specific_name='ps_setup_reset_to_default' AND ordinal_position=1")[0][0], Value::String("tinyint(1)".to_string()));
    assert_eq!(query_rows(&engine, "SELECT data_type FROM information_schema.columns WHERE table_schema='sys' AND table_name='x$processlist' AND column_name='trx_autocommit'")[0][0], Value::String("enum".to_string()));
    assert_eq!(
        query_rows(&engine, "SELECT * FROM sys.session LIMIT 1").len(),
        0
    );
    assert_eq!(
        query_rows(&engine, "SELECT * FROM sys.`x$session` LIMIT 1").len(),
        0
    );
    assert_eq!(query_rows(&engine, "SELECT data_type, is_nullable FROM information_schema.columns WHERE table_schema='sys' AND table_name='schema_object_overview' AND column_name='count'")[0], vec![Value::String("bigint".to_string()), Value::String("NO".to_string())]);
    assert_eq!(
        query_rows(
            &engine,
            "SHOW CREATE TRIGGER sys.sys_config_insert_set_user"
        )
        .len(),
        1
    );
}

#[test]
fn system_scan_keeps_session_dependent_filter() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let plan = query_rows(
        &engine,
        "EXPLAIN FORMAT=TREE SELECT conn_id FROM sys.processlist WHERE conn_id = CONNECTION_ID()",
    );
    assert!(
        plan.iter().any(|row| row
            .iter()
            .any(|value| value.to_display_string().contains("filter:"))),
        "{plan:?}"
    );
}

#[test]
fn sys_setup_procedures_match_substrings_without_changing_timed() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CALL sys.ps_setup_disable_consumer('events_statements_history')")
        .unwrap();
    engine
        .execute("CALL sys.ps_setup_enable_consumer('statements_history')")
        .unwrap();
    assert_eq!(query_rows(&engine, "SELECT ENABLED FROM performance_schema.setup_consumers WHERE NAME='events_statements_history'")[0][0], Value::String("YES".to_string()));

    let instrument = "wait/synch/mutex/pfs/LOCK_pfs_share_list";
    let before = query_rows(
        &engine,
        &format!(
            "SELECT TIMED FROM performance_schema.setup_instruments WHERE NAME='{instrument}'"
        ),
    )[0][0]
        .clone();
    engine
        .execute("CALL sys.ps_setup_enable_instrument('LOCK_pfs_share_list')")
        .unwrap();
    let after = query_rows(&engine, &format!("SELECT ENABLED, TIMED FROM performance_schema.setup_instruments WHERE NAME='{instrument}'"));
    assert_eq!(after[0][0], Value::String("YES".to_string()));
    assert_eq!(after[0][1], before);
}

#[test]
fn system_file_publication_failure_preserves_old_image_after_recovery() {
    for checkpoint in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system");
        let config = system.join("sys_config.json");
        let persisted = system.join("mysqld-auto.cnf");
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("INSERT INTO sys.sys_config(variable,value) VALUES('publication','old')")
            .unwrap();
        engine.execute("SET PERSIST connect_timeout=121").unwrap();
        engine.database().checkpoint().unwrap();
        let old = std::fs::read(&config).unwrap();
        let settings = std::fs::read(&persisted).unwrap();

        // Fail after the namespace switch, with a durable WAL before-image.
        crate::platform::fs::inject_path_sync_error_for_test(&system, 5);
        engine
            .execute("UPDATE sys.sys_config SET value='new' WHERE variable='publication'")
            .unwrap_err();
        assert_eq!(std::fs::read(&config).unwrap(), old);
        assert_eq!(
            query_rows(
                &engine,
                "SELECT value FROM sys.sys_config WHERE variable='publication'"
            )[0][0]
                .to_display_string(),
            "old"
        );
        crate::platform::fs::inject_path_sync_error_for_test(&system, 5);
        engine
            .execute("SET PERSIST connect_timeout=137")
            .unwrap_err();
        assert_eq!(std::fs::read(&persisted).unwrap(), settings);
        // Staging must fail before any committed redo can be generated.
        let blocked = persisted.with_extension("cnf.tmp");
        std::fs::create_dir(&blocked).unwrap();
        engine.execute("RESET PERSIST connect_timeout").unwrap_err();
        std::fs::remove_dir(blocked).unwrap();
        if checkpoint {
            engine.database().checkpoint().unwrap();
        }
        drop(engine);
        let reopened = open_strict_test_engine(dir.path());
        assert_eq!(std::fs::read(&config).unwrap(), old);
        assert_eq!(std::fs::read(&persisted).unwrap(), settings);
        reopened.execute("SET PERSIST connect_timeout=143").unwrap();
        reopened
            .execute("UPDATE sys.sys_config SET value='retry' WHERE variable='publication'")
            .unwrap();
        assert_ne!(std::fs::read(&config).unwrap(), old);
        assert_ne!(std::fs::read(&persisted).unwrap(), settings);
    }
}

#[test]
fn sys_native_procedure_lifecycle() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut call = |sql: &str| e.execute_with_session(&mut session, sql);
    let result = call("CALL sys.execute_prepared_stmt('SELECT 42')").unwrap();
    let QueryResponse::MultiResult(parts) = result else {
        panic!("missing procedure output")
    };
    let QueryResponse::ResultSet(rs) = &parts[0] else {
        panic!("missing prepared result")
    };
    assert_eq!(rs.rows[0][0].to_display_string(), "42");
    assert!(call("CALL sys.execute_prepared_stmt('SELECT * FROM absent_sys_table')").is_err());
    call("CALL sys.execute_prepared_stmt('SELECT 43')").unwrap();
    for sql in [
        "CALL sys.ps_setup_enable_background_threads()",
        "CALL sys.ps_setup_disable_background_threads()",
        "CALL sys.ps_statement_avg_latency_histogram()",
        "CALL sys.statement_performance_analyzer('snapshot',NULL,NULL)",
        "CALL sys.statement_performance_analyzer('overall','tmp_digests',NULL)",
        "CALL sys.statement_performance_analyzer('cleanup',NULL,NULL)",
        "CALL sys.ps_trace_thread(1,NULL,0.002,0.001,1,0,1)",
        "CALL sys.ps_trace_statement_digest('abc',0.002,0.001,0,0)",
        "CALL sys.diagnostics(0.002,0.001,'current')",
        "CALL sys.diagnostics(0.002,0.001,'medium')",
        "CALL sys.diagnostics(0.002,0.001,'full')",
        "CALL sys.ps_trace_statement_digest('abc',0.002,0.001,1,1)",
        "CALL sys.ps_truncate_all_tables(1)",
    ] {
        let res = call(sql).unwrap_or_else(|e| panic!("{sql} {e:?}"));
        let QueryResponse::MultiResult(parts) = res else {
            panic!("{sql} missing results")
        };
        assert!(matches!(parts.last(), Some(QueryResponse::Ok)));
        if sql.contains("overall") {
            assert_eq!(parts.len(), 7);
        }
        if sql.contains("truncate") {
            assert!(parts.len() > 10);
        }
    }
    for sql in [
        "CALL sys.statement_performance_analyzer('overall','tmp_digests',NULL)",
        "CALL sys.diagnostics(2,0,'current')",
        "CALL sys.ps_trace_thread(1,'out',1,1,1,0,0)",
        "CALL sys.ps_trace_statement_digest('abc',1,0,1,1)",
        "CALL sys.diagnostics(1,1,'unknown')",
        "CALL sys.ps_setup_enable_background_threads(1)",
    ] {
        assert!(call(sql).is_err(), "{sql}");
    }
}

#[test]
fn sys_saved_digest_reports_reject_stale_and_nonempty_snapshots() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut call = |sql: &str| e.execute_with_session(&mut session, sql);
    call("SELECT 8 AS md_change").unwrap();
    call("CALL sys.statement_performance_analyzer('snapshot',NULL,NULL)").unwrap();
    for (mode, table) in [("create_tmp", "md_tmp"), ("create_table", "test.md_saved")] {
        call(&format!(
            "CALL sys.statement_performance_analyzer('{mode}','{table}',NULL)"
        ))
        .unwrap();
        let save = format!("CALL sys.statement_performance_analyzer('save','{table}',NULL)");
        call(&save).unwrap();
        assert_eq!(call(&save).unwrap_err().code(), 1644);
    }
    call("CALL sys.statement_performance_analyzer('create_table','md_bad',NULL)").unwrap();
    call("ALTER TABLE md_bad MODIFY COLUMN count_star VARCHAR(64)").unwrap();
    assert_eq!(
        call("CALL sys.statement_performance_analyzer('save','md_bad',NULL)")
            .unwrap_err()
            .code(),
        1644
    );
    call("SELECT 8 AS md_change").unwrap();
    for table in ["tmp_digests", "md_tmp", "test.md_saved"] {
        let QueryResponse::MultiResult(parts) = call(&format!(
            "CALL sys.statement_performance_analyzer('delta','{table}','analysis')"
        ))
        .unwrap() else {
            panic!()
        };
        let QueryResponse::ResultSet(rs) = &parts[0] else {
            panic!()
        };
        let matched = rs
            .rows
            .iter()
            .find(|row| row[0].to_display_string().contains("md_change"))
            .unwrap();
        let idx = |name: &str| rs.columns.iter().position(|c| c.name == name).unwrap();
        assert_eq!(matched[idx("exec_count")].to_display_string(), "1");
        assert_eq!(matched[idx("max_latency")], Value::Null);
    }
    call("TRUNCATE TABLE performance_schema.events_statements_summary_by_digest").unwrap();
    assert_eq!(
        call("CALL sys.statement_performance_analyzer('delta',NULL,'analysis')")
            .unwrap_err()
            .code(),
        1644
    );
}

#[test]
fn sys_metadata_ddl_rejects_transactions_before_first_write() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut call = |sql: &str| e.execute_with_session(&mut session, sql);
    let operations = [
        "CALL sys.statement_performance_analyzer('create_table','md_guard',NULL)",
        "CALL sys.statement_performance_analyzer('create_tmp','tmp_guard',NULL)",
        "CALL sys.create_synonym_db('test','syn_guard')",
    ];
    for sql in operations {
        call("BEGIN").unwrap();
        assert_eq!(call(sql).unwrap_err().code(), 1235, "{sql}");
        call("ROLLBACK").unwrap();
    }
    // Reusing each name also verifies that the rejected calls left no DDL.
    for sql in operations {
        call(sql).unwrap();
    }
}
