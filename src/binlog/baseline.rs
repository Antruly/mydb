//! Bind a physical base to a published GTID cut. The restore marker and its
//! mode digest are immutable after promotion. Only a writable restored image
//! may seed local history, once per backup even across RESET and restart.
use super::*;
use crate::storage::image::{BinlogBaseline, ImageKind, State};

fn invalid(message: &str) -> QueryError {
    error(
        crate::error::catalog::ER_SOURCE_FATAL_ERROR_READING_BINLOG,
        message,
    )
}

pub(crate) fn source(db: &Database) -> Option<Arc<BinlogSourceManager>> {
    manager().filter(|m| m.dir == db.data_dir().join("binlog") && m.config.enabled)
}

pub(crate) fn protect(
    m: &Arc<BinlogSourceManager>,
) -> Result<(BinlogDumpLease, BinlogDumpFilePin<'_>), QueryError> {
    let _gate = commit_gate();
    let lease = m.lease_dump();
    let file = m.current_position()?.file;
    Ok((lease, m.pin_dump_file(&file)))
}

/// Called with write admission frozen and transactions drained. Never wait
/// on an applier which might itself be blocked at the capture barrier.
pub(crate) fn capture(
    db: &Database,
    id: &str,
    lsn: u64,
) -> Result<Option<BinlogBaseline>, QueryError> {
    let Some(m) = source(db) else { return Ok(None) };
    if !db.list_prepared_xa().is_empty() {
        return Err(invalid(
            "resolve prepared XA transactions before a GTID backup",
        ));
    }
    let _apply = import_apply_lease(db)?;
    let replicated = crate::replication::global_manager()
        .map(|r| r.executed_gtid_set())
        .transpose()?
        .unwrap_or_default();
    let _gate = commit_gate();
    drain_commits_for_snapshot()?;
    if m.history_failed.load(Ordering::Acquire) {
        return Err(invalid("cannot capture failed binlog history"));
    }
    let position = m.current_position()?;
    let (executed, _) = gtid_snapshot_with_replication(db, &replicated)?;
    Ok(Some(BinlogBaseline {
        version: 1,
        backup_id: id.to_owned(),
        source_lsn: lsn,
        source_uuid: m.config.server_uuid.clone(),
        file: position.file,
        position: position.position,
        executed,
    }))
}

pub(crate) fn validate(b: &BinlogBaseline, id: &str, end_lsn: u64) -> Result<(), QueryError> {
    if b.version != 1
        || b.backup_id != id
        || b.source_lsn != end_lsn
        || checked_uuid(&b.source_uuid)? != b.source_uuid
        || b.file.is_empty()
        || binlog_file_ord(&b.file) == 0
        || b.position < 4
        || b.position > u32::MAX as u64
        || crate::gtid::validate_set(&b.executed)? != b.executed
    {
        return Err(invalid("invalid or unsupported binlog snapshot baseline"));
    }
    validate_dump_file_name(&b.file)
}

const SEEDED: &str = "mysql-snapshot-seeded";
const BOUND: &str = "mysql-snapshot-source";

pub(super) fn install(db: &Database) -> Result<(), QueryError> {
    let Some(image) = crate::storage::image::inspect(db.data_dir())? else {
        return Ok(());
    };
    if image.state != State::Writable || image.kind != ImageKind::RestoredImage {
        return Ok(());
    }
    let Some(b) = image.manifest.binlog_baseline else {
        return Ok(());
    };
    validate(&b, &image.manifest.backup_id, image.manifest.end_lsn)?;
    if db.replication_property(SEEDED)?.as_deref() == Some(&b.backup_id) {
        return Ok(());
    }
    if manager().is_some_and(|m| m.config.server_uuid == b.source_uuid) {
        return Err(invalid(
            "a restored replica must use a different server_uuid from its source",
        ));
    }
    // Repeating a partially persisted install is idempotent. Publish the
    // installation receipt last, before admitting connections or replication.
    db.persist_imported_gtids(&crate::gtid::union(&db.imported_gtid_set()?, &b.executed))?;
    db.set_replication_property(BOUND, Some(&b.source_uuid))?;
    db.set_replication_property(SEEDED, Some(&b.backup_id))
}

pub(crate) fn verify_source(db: &Database, uuid: &str, auto: bool) -> Result<bool, QueryError> {
    let Some(bound) = db.replication_property(BOUND)? else {
        return Ok(false);
    };
    if !auto || !bound.eq_ignore_ascii_case(uuid) {
        return Err(invalid("restored snapshot requires its original source UUID and SOURCE_AUTO_POSITION=1 on the default channel; RESET REPLICA ALL to explicitly detach"));
    }
    Ok(true)
}

pub(crate) fn detach(db: &Database) -> Result<(), QueryError> {
    if db.replication_property(BOUND)?.is_some() {
        db.set_replication_property(BOUND, None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binlog_baseline_rejects_other_identity_position_lsn_version_and_gtids() {
        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let mut b = BinlogBaseline {
            version: 1,
            backup_id: "base".into(),
            source_uuid: uuid.into(),
            source_lsn: 42,
            file: "bin.000008".into(),
            position: 4096,
            executed: format!("{uuid}:1-3"),
        };
        validate(&b, "base", 42).unwrap();
        assert!(validate(&b, "other", 42).is_err());
        assert!(validate(&b, "base", 41).is_err());
        b.version = 2;
        assert!(validate(&b, "base", 42).is_err());
        b.version = 1;
        b.position = 3;
        assert!(validate(&b, "base", 42).is_err());
        b.position = 4;
        b.file = "../bin.000001".into();
        assert!(validate(&b, "base", 42).is_err());
        b.file = "bin.000008".into();
        b.executed = format!("{uuid}:5-1");
        assert!(validate(&b, "base", 42).is_err());
    }
}
