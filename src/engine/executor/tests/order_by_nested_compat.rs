use super::*;

/// A bare ORDER BY name inside a derived block must bind to that block's
/// select-list output before its FROM scope is validated. Both `a` and `b`
/// expose `photo_code`, but only `a.photo_code` is projected.
#[test]
fn nested_derived_order_by_binds_projected_output() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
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
    let response = engine
        .execute(sql)
        .unwrap_or_else(|err| panic!("nested ORDER BY must match MySQL: {err}"));
    let QueryResponse::ResultSet(result) = response.materialize().unwrap() else {
        panic!("expected result set");
    };
    assert_eq!(result.columns.len(), 9);
    assert_eq!(result.rows.len(), 3);
    assert_eq!(result.rows[0][0].to_display_string(), "3");
    assert_eq!(result.rows[1][0].to_display_string(), "2");
    assert_eq!(result.rows[2][0].to_display_string(), "1");
}
