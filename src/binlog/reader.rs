//! Isolate disk scans from the protocol scheduler. A cancelled stream can
//! drop its future while a worker still holds its own RESET and purge pins.
use super::*;
use crate::engine::executor::mem_budget::{ControlledMemoryCategory, ControlledMemoryCharge};

static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, QueryError> + Send + 'static,
) -> Result<T, QueryError> {
    let token = READERS.acquire().await.expect("static binlog semaphore");
    tokio::task::spawn_blocking(move || {
        let _token = token;
        work()
    })
    .await
    .map_err(|e| io_error(std::io::Error::other(e)))?
}

impl BinlogSourceManager {
    pub(crate) async fn locate_dump(
        self: &Arc<Self>,
        request: BinlogDumpGtidRequest,
    ) -> Result<(BinlogDumpGtidRequest, BinlogPosition), QueryError> {
        let manager = Arc::clone(self);
        blocking(move || {
            let _lease = manager.lease_dump();
            let pos = manager.position_for_gtid_dump(
                &request.file,
                request.position,
                &request.executed_gtid_set,
            )?;
            Ok((request, pos))
        })
        .await
    }

    pub(crate) async fn dump_batch(
        self: &Arc<Self>,
        file: &str,
        position: u64,
        limit: usize,
        byte_limit: usize,
    ) -> Result<(Vec<BinlogEventChunk>, Option<ControlledMemoryCharge>), QueryError> {
        {
            let state = self.state.lock();
            self.check_history()?;
            if file == state.active_file
                && state
                    .disk_prefixes
                    .get(file)
                    .is_none_or(|&end| position.max(4) >= end)
            {
                let events = self.events_after_from_index(
                    file,
                    position,
                    limit,
                    byte_limit,
                    file,
                    &state.files[state.files.len() - 1..],
                    &state.disk_prefixes,
                    &state.file_first,
                    &state.events,
                    false,
                )?;
                return Ok((events, None));
            }
        }
        let manager = Arc::clone(self);
        let file = file.to_owned();
        blocking(move || {
            let _lease = manager.lease_dump();
            let _pin = manager.pin_dump_file(&file);
            let state = manager.state.lock();
            manager.check_history()?;
            let mut index = state
                .files
                .binary_search_by(|info| binlog_pos_cmp((&info.name, 0), (&file, 0)))
                .map_err(|_| {
                    crate::error::catalog::ER_SOURCE_FATAL_ERROR_READING_BINLOG
                        .error(format!("requested binlog file '{file}' does not exist"))
                })?;
            let mut pos = position.max(4);
            if pos > state.files[index].size {
                return Err(crate::error::catalog::ER_SOURCE_FATAL_ERROR_READING_BINLOG
                    .error("requested binlog position exceeds published size"));
            }
            if limit != 0 && pos == state.files[index].size && index + 1 < state.files.len() {
                index += 1;
                pos = 4;
            }
            let selected = state.files[index].clone();
            let next = state.files.get(index + 1).map(|f| f.name.clone());
            drop(state);
            let path = manager.dir.join(&selected.name);
            if let Some(next) = next {
                disk::verify_seal(&path, selected.size, &next, manager.config.checksum)?;
            }
            if limit == 0 {
                if pos < selected.size {
                    disk::validate_position(&path, pos, selected.size)?;
                }
                return Ok((Vec::new(), None));
            }
            let mut memory =
                ControlledMemoryCharge::try_new(ControlledMemoryCategory::BinlogTransient, 0)?;
            let mut out = Vec::new();
            let mut used = 0;
            disk::read_events(
                &path,
                &selected.name,
                pos,
                selected.size,
                limit,
                byte_limit,
                &mut used,
                &mut out,
                false,
                Some(&mut memory),
            )?;
            manager.check_history()?;
            Ok((out, Some(memory)))
        })
        .await
    }
}
