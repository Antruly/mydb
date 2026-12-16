//! MyISAM declarations convert to native transactional storage by default.
use super::*;

fn assert_conversion_warning(session: &SessionContext) {
    assert!(
        session.warnings.iter().any(|warning| {
            warning.code() == 1235
                && warning.message().contains("ENGINE=MyISAM is converted")
                && warning
                    .message()
                    .contains("native rollback and foreign-key rules apply")
        }),
        "missing conversion warning: {:?}",
        session.warnings
    );
}

fn rows(engine: &StorageQueryEngine, session: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    let QueryResponse::ResultSet(result) = engine.execute_with_session(session, sql).unwrap()
    else {
        panic!("expected rows for {sql}");
    };
    result.rows
}

#[test]
fn myisam_conversion_preserves_native_constraints_rollback_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open_strict_test_engine(dir.path());
        let mut session = SessionContext::default();
        engine
            .execute("CREATE TABLE parent(id INT PRIMARY KEY)")
            .unwrap();
        engine.execute("INSERT INTO parent VALUES(1)").unwrap();
        // Compare with the existing native alias across identical DML/errors.
        for (table, declaration) in [("converted", "mYiSaM"), ("native", "InnoDB")] {
            engine.execute_with_session(&mut session, &format!(
                "CREATE TABLE {table}(id INT PRIMARY KEY, parent_id INT, v VARCHAR(8), UNIQUE KEY uq(v), FOREIGN KEY(parent_id) REFERENCES parent(id)) ENGINE={declaration}"
            )).unwrap();
            if table == "converted" {
                assert_conversion_warning(&session);
            }
            engine
                .execute_with_session(
                    &mut session,
                    &format!("INSERT INTO {table} VALUES(1,1,NULL),(2,1,'kept')"),
                )
                .unwrap();
            for (values, code) in [
                ("(2,1,'other')", 1062),
                ("(3,1,'kept')", 1062),
                ("(3,9,'orphan')", 1452),
            ] {
                assert_eq!(
                    engine
                        .execute_with_session(
                            &mut session,
                            &format!("INSERT INTO {table} VALUES {values}")
                        )
                        .unwrap_err()
                        .code(),
                    code
                );
            }
            engine.execute_with_session(&mut session, "BEGIN").unwrap();
            engine
                .execute_with_session(
                    &mut session,
                    &format!("INSERT INTO {table} VALUES(3,1,'undo')"),
                )
                .unwrap();
            engine
                .execute_with_session(
                    &mut session,
                    &format!("UPDATE {table} SET v='changed' WHERE id=2"),
                )
                .unwrap();
            engine
                .execute_with_session(&mut session, "ROLLBACK")
                .unwrap();
            assert_eq!(
                rows(
                    &engine,
                    &mut session,
                    &format!("SELECT id,v FROM {table} ORDER BY id")
                ),
                vec![
                    vec![Value::Int(1), Value::Null],
                    vec![Value::Int(2), Value::String("kept".into())]
                ]
            );
        }
        engine.shutdown().unwrap();
    }
    let engine = open_strict_test_engine(dir.path());
    let mut session = SessionContext::default();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT id,parent_id,v FROM converted ORDER BY id"
        ),
        rows(
            &engine,
            &mut session,
            "SELECT id,parent_id,v FROM native ORDER BY id"
        )
    );
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT id FROM converted FORCE INDEX(uq) WHERE v='kept'"
        ),
        vec![vec![Value::Int(2)]]
    );
    let ddl = rows(&engine, &mut session, "SHOW CREATE TABLE converted")[0][1].to_display_string();
    assert!(
        ddl.contains("ENGINE=InnoDB") && !ddl.contains("MyISAM"),
        "{ddl}"
    );
}

#[test]
fn myisam_conversion_covers_ctas_temporary_and_explicit_partition_engines() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TEMPORARY TABLE temp_import(id INT) ENGINE=MyISAM",
        "CREATE TABLE ctas_import ENGINE=MyISAM AS SELECT 1 AS id, NULL AS v",
        "CREATE TEMPORARY TABLE temp_ctas ENGINE=MyISAM AS SELECT 2 AS id",
        "CREATE TABLE parts(id INT) PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN (10) ENGINE=MyISAM)",
        "ALTER TABLE parts ADD PARTITION (PARTITION p1 VALUES LESS THAN (20) ENGINE=MyISAM)",
        "ALTER TABLE parts REORGANIZE PARTITION p1 INTO (PARTITION p1 VALUES LESS THAN MAXVALUE ENGINE=MyISAM)",
        "CREATE TABLE subs(id INT) PARTITION BY RANGE(id) SUBPARTITION BY HASH(id) (PARTITION p0 VALUES LESS THAN MAXVALUE (SUBPARTITION s0 ENGINE=MyISAM, SUBPARTITION s1 ENGINE=MyISAM))",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        assert_conversion_warning(&session);
    }
    for table in ["temp_import", "ctas_import", "temp_ctas", "parts", "subs"] {
        let ddl = rows(&engine, &mut session, &format!("SHOW CREATE TABLE {table}"))[0][1]
            .to_display_string();
        assert!(
            ddl.contains("ENGINE=InnoDB") && !ddl.contains("MyISAM"),
            "{ddl}"
        );
    }
    assert_eq!(
        rows(&engine, &mut session, "SELECT * FROM ctas_import"),
        vec![vec![Value::Int(1), Value::Null]]
    );
    engine
        .execute_with_session(&mut session, "CREATE TABLE copied_import LIKE parts")
        .unwrap();
    assert!(
        !rows(&engine, &mut session, "SHOW CREATE TABLE copied_import")[0][1]
            .to_display_string()
            .contains("MyISAM")
    );
    for sql in [
        "SET default_storage_engine=MyISAM",
        "SET default_tmp_storage_engine=MyISAM",
        "CREATE TABLE unsupported(id INT) ENGINE=MEMORY",
    ] {
        assert_eq!(
            engine
                .execute_with_session(&mut session, sql)
                .unwrap_err()
                .code(),
            1286,
            "{sql}"
        );
    }
    assert!(rows(&engine, &mut session, "SHOW ENGINES")
        .iter()
        .all(|row| !row[0].to_display_string().eq_ignore_ascii_case("MyISAM")));
    engine
        .execute_with_session(&mut session, "DROP TEMPORARY TABLE temp_import,temp_ctas")
        .unwrap();
}

#[test]
fn myisam_binlog_replays_native_table_and_partition_declarations() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    crate::binlog::init_global(
        dir.path().into(),
        crate::binlog::BinlogConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE ordinary(id INT, engine INT, myisam INT, CHECK(engine=myisam)) ENGINE=`mYiSaM` COMMENT='ENGINE=MyISAM'",
        "CREATE TABLE versioned(id INT) /*!50100 ENGINE=MyISAM */",
        "CREATE TABLE partitioned(id INT) ENGINE=MyISAM PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN (10) ENGINE=MyISAM)",
        "ALTER TABLE partitioned ADD PARTITION (PARTITION p1 VALUES LESS THAN (20) ENGINE=MyISAM)",
        "ALTER TABLE partitioned REORGANIZE PARTITION p1 INTO (PARTITION p1 VALUES LESS THAN MAXVALUE ENGINE=MyISAM)",
        "CREATE TABLE subpartitioned(id INT) PARTITION BY RANGE(id) SUBPARTITION BY HASH(id) (PARTITION p0 VALUES LESS THAN MAXVALUE (SUBPARTITION s0 ENGINE=MyISAM, SUBPARTITION s1 ENGINE=MyISAM))",
        "CREATE TABLE ctas ENGINE=MyISAM AS SELECT 7 AS id",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        assert_conversion_warning(&session);
    }
    let events = rows(&engine, &mut session, "SHOW BINLOG EVENTS");
    let replay_sql = events
        .iter()
        .filter(|row| row[2].to_display_string() == "Query")
        .map(|row| row[5].to_display_string())
        .filter(|sql| sql.starts_with("CREATE TABLE") || sql.starts_with("ALTER TABLE"))
        .collect::<Vec<_>>();
    assert_eq!(replay_sql.len(), 7, "{events:?}");
    let ordinary = replay_sql
        .iter()
        .find(|sql| sql.contains("ordinary"))
        .unwrap();
    assert!(
        ordinary.contains("COMMENT='ENGINE=MyISAM'") && ordinary.contains("CHECK(engine=myisam)"),
        "{ordinary}"
    );
    assert!(
        events
            .iter()
            .any(|row| row[2].to_display_string() == "Write_rows"),
        "missing CTAS rows: {events:?}"
    );
    crate::binlog::init_global(dir.path().into(), Default::default()).unwrap();
    let replica_dir = tempfile::tempdir().unwrap();
    let replica = open_strict_test_engine(replica_dir.path());
    let mut replica_session = SessionContext::default();
    for sql in replay_sql {
        let sql = sql.strip_suffix(" START TRANSACTION").unwrap_or(&sql);
        replica
            .execute_with_session(&mut replica_session, sql)
            .unwrap();
        // Already normalized DDL must not repeat the import warning downstream.
        assert!(
            replica_session
                .warnings
                .iter()
                .all(|warning| !warning.message().contains("ENGINE=MyISAM is converted")),
            "{sql}"
        );
    }
    for table in [
        "ordinary",
        "versioned",
        "partitioned",
        "subpartitioned",
        "ctas",
    ] {
        let original = rows(&engine, &mut session, &format!("SHOW CREATE TABLE {table}"));
        let replayed = rows(
            &replica,
            &mut replica_session,
            &format!("SHOW CREATE TABLE {table}"),
        );
        assert_eq!(original, replayed, "{table}");
    }
}

#[tokio::test]
async fn myisam_wire_exposes_conversion_warning_for_text_and_prepared_ddl() {
    use mysql::prelude::Queryable;
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(open_test_engine(dir.path()));
    engine
        .execute("CREATE USER 'importer'@'%' IDENTIFIED WITH mysql_native_password BY 'secret'")
        .unwrap();
    engine
        .execute("GRANT ALL ON test.* TO 'importer'@'%'")
        .unwrap();
    crate::binlog::init_global(
        dir.path().into(),
        crate::binlog::BinlogConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let observer = engine.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        crate::mysql::session::Session::new(
            9340,
            peer,
            stream,
            None,
            engine,
            Arc::new(SessionRegistry::new()),
        )
        .run()
        .await
    });
    tokio::task::spawn_blocking(move || {
        let mut client = mysql::Conn::new(
            mysql::OptsBuilder::default()
                .ip_or_hostname(Some("127.0.0.1"))
                .tcp_port(address.port())
                .user(Some("importer"))
                .pass(Some("secret"))
                .db_name(Some("test"))
                .prefer_socket(false),
        )
        .unwrap();
        for (table, prepared) in [("text_import", false), ("prepared_import", true)] {
            let sql = format!("CREATE TABLE {table}(id INT) ENGINE=MyISAM");
            if prepared {
                let statement = client.prep(sql).unwrap();
                let result = client.exec_iter(statement, ()).unwrap();
                assert_eq!(result.warnings(), 1);
            } else {
                let result = client.query_iter(sql).unwrap();
                assert_eq!(result.warnings(), 1);
            }
            let warnings: Vec<(String, u16, String)> = client.query("SHOW WARNINGS").unwrap();
            assert!(
                warnings.iter().any(|row| row.0 == "Warning"
                    && row.1 == 1235
                    && row.2.contains("ENGINE=MyISAM is converted")),
                "{warnings:?}"
            );
            let (_, ddl): (String, String) = client
                .query_first(format!("SHOW CREATE TABLE {table}"))
                .unwrap()
                .unwrap();
            assert!(ddl.contains("ENGINE=InnoDB"), "{ddl}");
        }
        assert_eq!(client.query_first::<i64, _>("SELECT 7").unwrap(), Some(7));
    })
    .await
    .unwrap();
    assert!(server.await.unwrap().is_ok());
    let queries = rows(
        &observer,
        &mut SessionContext::default(),
        "SHOW BINLOG EVENTS",
    )
    .into_iter()
    .filter(|row| row[2].to_display_string() == "Query")
    .map(|row| row[5].to_display_string())
    .filter(|sql| sql.starts_with("CREATE TABLE"))
    .collect::<Vec<_>>();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert!(
        queries
            .iter()
            .all(|sql| sql.contains("ENGINE=InnoDB") && !sql.contains("MyISAM")),
        "{queries:?}"
    );
    crate::binlog::init_global(dir.path().into(), Default::default()).unwrap();
}
