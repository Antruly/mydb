use super::*;

/// Adapted from Antruly's regression in PR #317 for issue #315.
/// A bare ORDER BY name inside a derived block must bind to that block's
/// select-list output before its FROM scope is validated. Both `a` and `b`
/// expose `photo_code`, but only `a.photo_code` is projected.
#[test]
fn nested_order_by_binds_projected_output() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE c_inspection_photo ( \
                 id INT PRIMARY KEY, serial_number VARCHAR(32), photo_code VARCHAR(16), \
                 testing_times INT, photo_url VARCHAR(64), update_time DATETIME)",
        )
        .unwrap();
    engine
        .execute(
            "INSERT INTO c_inspection_photo VALUES \
                 (1,'TEST001','P1',1,'u1','2026-01-01 00:00:00'), \
                 (2,'TEST001','P1',2,'u2','2026-01-02 00:00:00'), \
                 (3,'TEST001','P2',1,'u3','2026-01-03 00:00:00')",
        )
        .unwrap();

    let sql = "\
        SELECT *, CASE WHEN testing_times = maxTimes THEN 1 ELSE 0 END AS type \
        FROM ( \
            SELECT a.*, b.count, b.maxTimes \
            FROM (SELECT * FROM c_inspection_photo WHERE serial_number = 'TEST001') a \
            LEFT JOIN ( \
                SELECT t.photo_code, COUNT(1) AS count, MAX(t.testing_times) AS maxTimes \
                FROM c_inspection_photo t \
                WHERE t.serial_number = 'TEST001' \
                GROUP BY t.photo_code \
            ) b ON a.photo_code = b.photo_code \
            ORDER BY photo_code, testing_times DESC \
        ) p \
        ORDER BY p.update_time DESC";
    let mut session = SessionContext::default();
    let rows = |sql: &str, session: &mut SessionContext| {
        let QueryResponse::ResultSet(result) =
            support::execute_materialized(&engine, session, sql).unwrap()
        else {
            panic!("expected result set");
        };
        assert_eq!(result.columns.len(), 9);
        result
            .rows
            .into_iter()
            .map(|row| [0, 6, 7, 8].map(|i| row[i].to_display_string()))
            .collect::<Vec<_>>()
    };
    let expected = [
        ["3", "1", "1", "1"],
        ["2", "2", "2", "1"],
        ["1", "2", "2", "0"],
    ];
    assert_eq!(rows(sql, &mut session), expected);
    engine
        .execute_with_session(
            &mut session,
            &format!("PREPARE p FROM '{}'", sql.replace('\'', "''")),
        )
        .unwrap();
    assert_eq!(rows("EXECUTE p", &mut session), expected);
}

#[test]
fn nested_order_by_uses_local_scope_for_prepare_and_execution() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    // The two sources sort in opposite directions so LIMIT makes a wrong binding visible.
    let inner = "SELECT a.* FROM (SELECT 1 AS id UNION ALL SELECT 2) a \
        JOIN (SELECT 1 AS id UNION ALL SELECT 2) b ON a.id+b.id=3 ORDER BY id DESC LIMIT 1";
    let nested_cte = "SELECT * FROM (WITH c AS (SELECT 1 AS id UNION ALL SELECT 2) \
        SELECT c.* FROM c JOIN (SELECT 1 AS id) b ON TRUE ORDER BY id DESC LIMIT 1) d";
    let scalar = |join: &str| {
        format!("SELECT (SELECT * FROM (SELECT 2 AS id) a {join} ORDER BY id LIMIT 1) AS id")
    };
    for sql in [
        format!("SELECT * FROM ({inner}) d ORDER BY 1"),
        format!("SELECT * FROM ({inner}) d JOIN (SELECT 2 AS id) e USING(id)"),
        format!("SELECT * FROM ({inner}) d GROUP BY d.id"),
        format!("WITH c AS ({inner}) SELECT * FROM c"),
        format!("SELECT ({inner}) AS id"),
        format!(
            "SELECT * FROM ({}) d",
            inner.replace("SELECT a.*", "SELECT DISTINCT a.id")
        ),
        format!("SELECT * FROM ({inner}) d NATURAL JOIN (SELECT 2 AS id) e"),
        nested_cte.to_owned(),
        scalar("JOIN (SELECT 2 AS id) b USING (id)"),
        scalar("NATURAL JOIN (SELECT 2 AS id) b"),
    ] {
        let columns = engine
            .describe_prepared_statement(&mut session, &sql)
            .unwrap_or_else(|err| panic!("describe {sql}: {err}"));
        assert_eq!(columns.len(), 1, "{sql}");
        let rows = support::result_rows(
            support::execute_materialized(&engine, &mut session, &sql)
                .unwrap_or_else(|err| panic!("{sql}: {err}")),
        );
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(rows[0][0].to_display_string(), "2", "{sql}");
    }
}

#[test]
fn nested_order_by_cte_expression_prefers_input_over_alias() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    for (key, expected) in [("x+0", "-1"), ("x", "-2")] {
        let sql = format!(
            "SELECT * FROM (WITH z AS (SELECT 1 AS x UNION ALL SELECT 2) \
            SELECT -x AS x FROM z ORDER BY {key} LIMIT 1) d"
        );
        assert_eq!(
            support::query_one_row(&engine, &sql)[0].to_display_string(),
            expected,
            "{sql}"
        );
    }
}

#[test]
fn nested_order_by_rejects_ambiguous_inputs_and_outputs() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (projection, key) in [
        ("a.id AS k", "id"),
        ("a.*", "id+0"),
        ("a.id AS id", "ABS(id)"),
        ("a.id,b.id", "id"),
        ("a.id AS k,b.id AS k", "k"),
    ] {
        let sql = format!(
            "SELECT * FROM (SELECT {projection} FROM (SELECT 1 AS id) a \
            JOIN (SELECT 2 AS id) b ON TRUE ORDER BY {key} LIMIT 1) d"
        );
        assert_eq!(
            engine
                .describe_prepared_statement(&mut session, &sql)
                .unwrap_err()
                .code(),
            1052,
            "{sql}"
        );
        assert_eq!(
            support::execute_materialized(&engine, &mut session, &sql)
                .unwrap_err()
                .code(),
            1052,
            "{sql}"
        );
    }
}

#[tokio::test]
async fn nested_order_by_binary_prepare_keeps_metadata_and_rebinds() {
    use ::mysql::prelude::Queryable;
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    for sql in [
        "CREATE USER 'sort_reader'@'%' IDENTIFIED BY ''",
        "GRANT SELECT ON test.* TO 'sort_reader'@'%'",
        "CREATE TABLE items(id INT PRIMARY KEY, label VARCHAR(10))",
        "INSERT INTO items VALUES (1,NULL),(2,'two'),(3,'three')",
    ] {
        engine.execute(sql).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, peer) = listener.accept().await.unwrap();
        crate::mysql::session::Session::new(
            315,
            peer,
            socket,
            None,
            Arc::new(engine),
            Arc::new(SessionRegistry::new()),
        )
        .run()
        .await
        .unwrap();
    });
    tokio::task::spawn_blocking(move || {
        let mut conn = ::mysql::Conn::new(
            ::mysql::OptsBuilder::new()
                .ip_or_hostname(Some("127.0.0.1"))
                .tcp_port(port)
                .prefer_socket(false)
                .user(Some("sort_reader"))
                .pass(Some(""))
                .db_name(Some("test")),
        )
        .unwrap();
        let stmt = conn
            .prep(
                "SELECT * FROM (SELECT a.* FROM items a JOIN items b ON a.id+b.id=4 \
                 WHERE a.id>=? ORDER BY id LIMIT 1) d ORDER BY 1",
            )
            .unwrap();
        assert_eq!(stmt.columns().len(), 2);
        assert_eq!(stmt.columns()[0].name_ref(), b"id");
        assert_eq!(stmt.columns()[1].name_ref(), b"label");
        for (id, label) in [(1, None), (2, Some("two"))] {
            let rows: Vec<(i32, Option<String>)> = conn.exec(&stmt, (id,)).unwrap();
            assert_eq!(rows, vec![(id, label.map(str::to_owned))]);
        }
        let err = conn
            .prep(
                "SELECT * FROM (SELECT a.label FROM items a JOIN items b \
                 ON a.id=b.id ORDER BY id LIMIT 1) d",
            )
            .unwrap_err();
        assert!(
            matches!(err, ::mysql::Error::MySqlError(ref e) if e.code == 1052),
            "{err}"
        );
        assert_eq!(conn.query_first::<i32, _>("SELECT 1").unwrap(), Some(1));
    })
    .await
    .unwrap();
    server.await.unwrap();
}
