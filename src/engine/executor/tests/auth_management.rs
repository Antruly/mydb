//! End-to-end SQL regressions for account and role administration.
use super::*;
use crate::engine::auth::{self, AccountKey};
use std::collections::BTreeSet;

fn rows(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(r) = e
        .execute_with_session(s, sql)
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"))
        .materialize()
        .unwrap()
    else {
        panic!("expected result for {sql}")
    };
    r.rows
        .into_iter()
        .map(|r| r.iter().map(Value::to_display_string).collect())
        .collect()
}
fn run(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str) {
    e.execute_with_session(s, sql)
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"));
}
fn session(e: &StorageQueryEngine, name: &str, host: &str) -> SessionContext {
    let key = AccountKey::new(name, host);
    let auth = e.db.auth_catalog();
    SessionContext {
        user: name.into(),
        login_user: name.into(),
        active_roles: auth.login_active_roles(&key).into(),
        authenticated_as: key,
        auth_epoch: auth.epoch,
        ..SessionContext::default()
    }
}

#[test]
fn duplicate_role_assignments_are_sets_before_and_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    for initial in [true, false] {
        let e = open_relaxed_test_engine(dir.path());
        let mut s = SessionContext::default();
        if initial {
            for sql in [
                "CREATE ROLE 'staff'@'OFFICE'",
                "CREATE USER u1,u2 DEFAULT ROLE 'staff'@'office','staff'@'OFFICE'",
                "SET DEFAULT ROLE 'staff'@'office','staff'@'OFFICE' TO u2,u2",
                "SET DEFAULT ROLE ALL TO u1,u1",
            ] {
                run(&e, &mut s, sql);
            }
            assert!(e
                .execute_with_session(&mut s, "SET DEFAULT ROLE ALL TO u2,absent")
                .is_err());
        }
        for q in [
            "SELECT TO_USER,FROM_USER FROM mysql.role_edges ORDER BY TO_USER",
            "SELECT USER,DEFAULT_ROLE_USER FROM mysql.default_roles ORDER BY USER",
        ] {
            assert_eq!(
                rows(&e, &mut s, q),
                [["u1", "staff"], ["u2", "staff"]],
                "{q}"
            );
        }
        if initial {
            e.db.checkpoint().unwrap();
        }
    }
}

#[test]
fn alter_default_role_binds_matched_account_and_preserves_binlog_target() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for q in [
        "CREATE ROLE 'ALL', staff",
        "CREATE USER 'who'@'office','who'@'%'",
        "GRANT 'ALL',staff TO 'who'@'office'",
    ] {
        run(&e, &mut root, q);
    }
    let mut s = session(&e, "who", "office");
    for (sql, n) in [
        ("ALTER USER CURRENT_USER DEFAULT ROLE 'ALL'", 1),
        ("ALTER USER CURRENT_USER() DEFAULT ROLE ALL", 2),
        ("ALTER USER CURRENT_USER() DEFAULT ROLE NONE", 0),
        ("ALTER USER IF EXISTS CURRENT_USER DEFAULT ROLE staff", 1),
    ] {
        run(&e, &mut s, sql);
        let auth = e.db.auth_catalog();
        assert_eq!(auth.active_default_roles(&s.authenticated_as).len(), n);
        assert!(auth
            .active_default_roles(&AccountKey::new("who", "%"))
            .is_empty());
        assert!(s.active_roles.is_empty());
        let replay =
            super::super::credential_safe_binlog_sql_from_catalog(&auth, &s.authenticated_as, sql)
                .unwrap();
        assert!(!replay.contains("CURRENT_USER"), "{replay}");
        run(&e, &mut root, &replay);
        assert_eq!(
            e.db.auth_catalog()
                .active_default_roles(&s.authenticated_as)
                .len(),
            n
        );
    }
    run(&e, &mut s, "SET ROLE DEFAULT");
    assert_eq!(s.active_roles.len(), 1);
    assert_eq!(
        e.execute_with_session(&mut s, "ALTER USER 'who'@'%' DEFAULT ROLE NONE")
            .unwrap_err()
            .code(),
        1227
    );
}
#[test]
fn alter_default_role_if_exists_emits_one_note_for_each_form() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    run(&e, &mut root, "CREATE ROLE staff");
    for choice in ["NONE", "ALL", "staff"] {
        run(
            &e,
            &mut root,
            &format!("ALTER USER IF EXISTS absent DEFAULT ROLE {choice}"),
        );
        let warnings = rows(&e, &mut root, "SHOW WARNINGS");
        assert_eq!(warnings.len(), 1);
        assert_eq!(&warnings[0][..2], ["Note", "3162"]);
        assert_eq!(
            e.execute_with_session(
                &mut root,
                &format!("ALTER USER absent DEFAULT ROLE {choice}")
            )
            .unwrap_err()
            .code(),
            1396
        );
    }
}
#[test]
fn partial_revoke_quoted_schema_names_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for sql in [
        "SET GLOBAL partial_revokes=ON",
        "CREATE USER usr",
        "GRANT SELECT ON *.* TO usr",
    ] {
        run(&e, &mut s, sql);
    }
    for schema in ["`review-archive`", "`order`", "`a``b`", "`研发 部`"] {
        run(&e, &mut s, &format!("REVOKE SELECT ON {schema}.* FROM usr"));
    }
    let statements = rows(&e, &mut s, "SHOW GRANTS FOR usr");
    let restrictions: Vec<_> = statements
        .iter()
        .filter(|r| r[0].starts_with("REVOKE "))
        .collect();
    assert_eq!(restrictions.len(), 4);
    for r in restrictions {
        run(&e, &mut s, &r[0]);
    }
    assert_eq!(rows(&e, &mut s, "SHOW GRANTS FOR usr"), statements);
}
#[test]
fn show_privileges_matches_registered_dynamic_names() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let all = rows(&e, &mut SessionContext::default(), "SHOW PRIVILEGES");
    let dynamic: Vec<_> = all
        .iter()
        .filter(|r| r[2] == "Dynamic privilege")
        .map(|r| r[0].clone())
        .collect();
    let expected: BTreeSet<_> = auth::default_dynamic_privileges()
        .iter()
        .map(|p| p.sql_name())
        .collect();
    assert_eq!(dynamic.len(), expected.len());
    assert_eq!(dynamic.into_iter().collect::<BTreeSet<_>>(), expected);
}
#[test]
fn user_options_must_be_complete_before_account_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE USER existing ACCOUNT LOCK");
    for prefix in ["CREATE USER first_usr,second_usr", "ALTER USER existing"] {
        for suffix in [
            "WITH",
            "WITH ACCOUNT LOCK",
            "REQUIRE CIPHER 'x' AND",
            "REQUIRE ISSUER 'x' AND WITH MAX_USER_CONNECTIONS 1",
        ] {
            let q = format!("{prefix} {suffix}");
            let before = e.db.auth_catalog();
            assert_eq!(
                e.execute_with_session(&mut s, &q).unwrap_err().code(),
                1064,
                "{q}"
            );
            assert_eq!(before.epoch, e.db.auth_catalog().epoch);
        }
    }
    run(&e,&mut s,"ALTER USER existing REQUIRE CIPHER 'x' AND SUBJECT 'abc' ISSUER 'def' WITH MAX_USER_CONNECTIONS 2");
}
#[test]
fn configured_default_plugin_is_reported_consistently() {
    crate::util::env::with_vars(
        &[("WB_DEFAULT_AUTH_PLUGIN", Some("sha256_password"))],
        || {
            let dir = tempfile::tempdir().unwrap();
            let e = open_test_engine(dir.path());
            let mut s = SessionContext::default();
            run(&e, &mut s, "CREATE USER configured ACCOUNT LOCK");
            assert_eq!(
                rows(
                    &e,
                    &mut s,
                    "SELECT plugin FROM mysql.user WHERE User='configured'"
                )[0][0],
                "sha256_password"
            );
            assert_eq!(
                rows(&e, &mut s, "SELECT @@GLOBAL.default_authentication_plugin")[0][0],
                "sha256_password"
            );
            assert_eq!(
                rows(
                    &e,
                    &mut s,
                    "SHOW VARIABLES LIKE 'default_authentication_plugin'"
                )[0][1],
                "sha256_password"
            );
        },
    );
}

#[test]
fn export_replays_a_diamond_with_default_roles_and_partial_revokes() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let e = open_test_engine(source.path());
    let mut root = SessionContext::default();
    let table = "CREATE TABLE test.sales(id INT, amount INT)";
    for q in [
        "SET GLOBAL partial_revokes=ON",
        table,
        "CREATE ROLE base_r,left_r,right_r",
        "GRANT SELECT(id), UPDATE(amount) ON test.sales TO base_r",
        "GRANT base_r TO left_r WITH ADMIN OPTION",
        "GRANT base_r TO right_r",
        "CREATE USER reporter DEFAULT ROLE left_r,right_r",
        "GRANT SELECT ON *.* TO left_r",
        "REVOKE SELECT ON `review-archive`.* FROM left_r",
        "GRANT SHOW_ROUTINE ON *.* TO reporter WITH GRANT OPTION",
    ] {
        run(&e, &mut root, q);
    }
    let export = "SHOW WB AUTH EXPORT FOR reporter, reporter";
    let data = rows(&e, &mut root, export);
    assert_eq!(data.iter().filter(|r| r[0] == "IDENTITY").count(), 4);
    assert_eq!(data.iter().filter(|r| r[0] == "MEMBERSHIP").count(), 4);
    assert_eq!(data.iter().filter(|r| r[0] == "DEFAULT").count(), 1);
    assert_eq!(data.iter().filter(|r| r[0] == "RESTRICTION").count(), 1);
    assert!(data.iter().all(|r| !r[2].contains("IDENTIFIED")));
    let mut user = session(&e, "reporter", "%");
    // left_r carries global SELECT, including the mysql schema. The
    // independent PROCESS requirement for status still applies.
    assert_eq!(rows(&e, &mut user, export), data);
    assert_eq!(
        e.execute_with_session(&mut user, "SHOW WB AUTH STATUS")
            .unwrap_err()
            .code(),
        1227
    );
    let sources = "SHOW WB AUTH SOURCES";
    let active = rows(&e, &mut user, sources);
    let base: Vec<_> = active.iter().filter(|r| r[1] == "`base_r`@`%`").collect();
    assert_eq!(base.len(), 1, "{active:?}");
    assert!(base[0][2].contains("left_r") && base[0][3].contains("amount"));
    run(&e, &mut user, "SET ROLE NONE");
    assert_eq!(
        e.execute_with_session(&mut user, export)
            .unwrap_err()
            .code(),
        1142
    );
    assert!(rows(&e, &mut user, sources)
        .iter()
        .all(|r| r[1] == "`reporter`@`%`"));
    run(&e, &mut user, "SET ROLE DEFAULT");
    assert_eq!(rows(&e, &mut user, export), data);
    run(&e, &mut root, "REVOKE left_r FROM reporter");
    assert_eq!(
        e.execute_with_session(&mut user, export)
            .unwrap_err()
            .code(),
        1142
    );
    let changed = rows(&e, &mut user, sources);
    assert!(changed.iter().all(|r| !r[2].contains("left_r")));
    assert!(changed
        .iter()
        .any(|r| r[1].contains("base_r") && r[2].contains("right_r")));
    for initial in [true, false] {
        let t = open_relaxed_test_engine(target.path());
        let mut admin = SessionContext::default();
        if initial {
            run(&t, &mut admin, table);
            for row in &data {
                run(&t, &mut admin, &row[2]);
            }
            t.db.checkpoint().unwrap();
        }
        assert_eq!(rows(&t, &mut admin, export), data);
        assert_eq!(
            rows(
                &t,
                &mut admin,
                "SELECT account_locked FROM mysql.user WHERE User='reporter'"
            )[0][0],
            "Y"
        );
        let mut reader = session(&t, "reporter", "%");
        assert_eq!(rows(&t, &mut reader, sources), active);
    }
}
#[test]
fn auth_status_tracks_capability_changes_and_has_no_account_labels() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    let read = |s: &mut SessionContext| {
        rows(&e, s, "SHOW WB AUTH STATUS")
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = read(&mut root);
    assert_eq!(before["password_policy_effective"], "OFF");
    run(&e, &mut root, "CREATE USER diagnostic_account ACCOUNT LOCK");
    run(
        &e,
        &mut root,
        "INSTALL COMPONENT 'file://component_validate_password'",
    );
    run(
        &e,
        &mut root,
        "SET GLOBAL validate_password.policy='STRONG'",
    );
    let after = read(&mut root);
    assert_eq!(after["password_policy_configured"], "STRONG");
    assert_eq!(after["password_policy_effective"], "MEDIUM");
    assert_eq!(after["password_dictionary"], "UNSUPPORTED");
    assert_eq!(after["authentication_factors"], "1");
    assert!(
        after["catalog_publications"].parse::<u64>().unwrap()
            > before["catalog_publications"].parse().unwrap()
    );
    assert!(after.contains_key("dd_commit_p95_upper_us"));
    assert!(!format!("{after:?}").contains("diagnostic_account"));
    run(
        &e,
        &mut root,
        "UNINSTALL COMPONENT 'file://component_validate_password'",
    );
    assert_eq!(read(&mut root)["password_policy_effective"], "OFF");
    for q in [
        "SHOW WB AUTH EXPORT FOR absent",
        "SHOW WB AUTH EXPORT FOR",
        "SHOW WB AUTH SOURCES EXTRA",
        "SHOW WB AUTH STATUS EXTRA",
    ] {
        assert!(e.execute_with_session(&mut root, q).is_err(), "{q}");
    }
}

#[test]
fn mysql_user_flags_are_direct_global_only_and_preserve_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for q in [
        "CREATE USER 'dept'@'office','dept'@'%'",
        "GRANT SELECT ON *.* TO 'dept'@'office' WITH GRANT OPTION",
        "GRANT SELECT ON test.* TO 'dept'@'%'",
        "GRANT SHOW_ROUTINE ON *.* TO 'dept'@'%' WITH GRANT OPTION",
        "CREATE ROLE dept_r",
        "GRANT UPDATE ON *.* TO dept_r",
        "GRANT dept_r TO 'dept'@'%'",
        "SET DEFAULT ROLE ALL TO 'dept'@'%'",
    ] {
        run(&e, &mut s, q);
    }
    let result=rows(&e,&mut s,"SELECT Host,Select_priv,Update_priv,Grant_priv,password_lifetime IS NULL FROM mysql.user WHERE User='dept' ORDER BY Host");
    assert_eq!(
        result,
        [["%", "N", "N", "N", "1"], ["office", "Y", "N", "Y", "1"]]
    );
}
#[test]
fn role_report_fails_explicitly_on_overdeep_graph() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let roles: Vec<_> = (0..66).map(|i| format!("deep_{i}")).collect();
    run(&e, &mut s, &format!("CREATE ROLE {}", roles.join(",")));
    for pair in roles.windows(2) {
        run(&e, &mut s, &format!("GRANT {} TO {}", pair[1], pair[0]));
    }
    assert_eq!(
        e.execute_with_session(&mut s, "SHOW WB AUTH EXPORT FOR deep_0")
            .unwrap_err()
            .code(),
        1104
    );
    assert_eq!(rows(&e, &mut s, "SELECT 1")[0][0], "1");
}
