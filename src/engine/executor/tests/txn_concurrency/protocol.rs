//! Exercise COM_STMT_EXECUTE while another connection holds conflicting locks.
use crate::engine::{SessionRegistry, StorageQueryEngine};
use crate::mysql::session::Session;
use mysql::prelude::Queryable;
use std::sync::Arc;
use std::time::Duration;

fn nowait(result: mysql::Result<()>) {
    match result {
        Err(mysql::Error::MySqlError(err)) => assert_eq!(err.code, 3572),
        other => panic!("expected a NOWAIT conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn prepared_read_view_and_locking_subqueries_follow_the_active_transaction() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let registry = Arc::new(SessionRegistry::new());
    let db = Arc::new(
        StorageQueryEngine::open_full(dir.path(), Default::default(), registry.clone()).unwrap(),
    );
    for sql in [
        "CREATE USER 'tx_client'@'%' IDENTIFIED WITH mysql_native_password BY 'local'",
        "GRANT SELECT,INSERT,UPDATE,DELETE ON test.* TO 'tx_client'@'%'",
        "CREATE TABLE ta(id INT PRIMARY KEY,v INT)",
        "CREATE TABLE tb(id INT PRIMARY KEY,v INT)",
        "INSERT INTO ta VALUES(1,10),(2,20),(3,30)",
        "INSERT INTO tb VALUES(1,10),(2,20),(3,30)",
    ] {
        db.execute(sql).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut clients = Vec::new();
        for id in 1..=2 {
            let (stream, peer) = listener.accept().await.unwrap();
            let mut session = Session::new(id, peer, stream, None, db.clone(), registry.clone());
            clients.push(tokio::spawn(async move { session.run().await }));
        }
        for client in clients {
            client.await.unwrap().unwrap();
        }
    });
    tokio::task::spawn_blocking(move ||{
        let connect=|| mysql::Conn::new(mysql::OptsBuilder::default()
            .ip_or_hostname(Some("127.0.0.1")).tcp_port(port).prefer_socket(false)
            .user(Some("tx_client")).pass(Some("local")).db_name(Some("test"))
            .read_timeout(Some(Duration::from_secs(10)))).unwrap();
        let mut a=connect();
        let mut b=connect();
        let view=a.prep("WITH z AS (SELECT id,v FROM ta) SELECT x.v,y.v,t.v FROM z x JOIN z y ON x.id=y.id JOIN ta t ON t.id=x.id WHERE x.id=?").unwrap();
        a.query_drop("BEGIN").unwrap();
        a.query_drop("SELECT * FROM tb WHERE id=1").unwrap();
        b.query_drop("UPDATE ta SET v=11 WHERE id=1").unwrap();
        assert_eq!(a.exec_first::<(i32,i32,i32),_,_>(&view,(1,)).unwrap(), Some((11,11,11)));
        b.query_drop("BEGIN").unwrap();
        b.query_drop("SELECT id FROM ta WHERE id=1 FOR UPDATE").unwrap();
        let sub=a.prep("SELECT id FROM tb WHERE id IN (SELECT id FROM ta WHERE id=? FOR UPDATE NOWAIT)").unwrap();
        nowait(a.exec_drop(&sub,(1,)));
        nowait(a.exec_drop("UPDATE tb SET v=42 WHERE EXISTS (SELECT id FROM ta WHERE id=? FOR UPDATE NOWAIT)",(1,)));
        assert_eq!(a.query_first::<i32,_>("SELECT v FROM tb WHERE id=1").unwrap(),Some(10));
        b.query_drop("ROLLBACK").unwrap();
        a.exec_drop(&sub,(1,)).unwrap();
        nowait(b.query_drop("SELECT * FROM ta WHERE id=1 FOR UPDATE NOWAIT"));
        a.query_drop("COMMIT").unwrap();
        b.query_drop("SELECT * FROM ta WHERE id=1 FOR UPDATE NOWAIT").unwrap();
    }).await.unwrap();
    server.await.unwrap();
}
