//! Crash-safe publication of the logical log directory. The durable index
//! selects between the live and staged manifest, never a union of both.
use super::*;

fn invalid(message: impl Into<String>) -> QueryError {
    error(
        crate::error::catalog::ER_SOURCE_FATAL_ERROR_READING_BINLOG,
        message,
    )
}

pub(super) fn active_intervals(
    files: &[BinaryLogInfo],
    executed: &str,
    purged: &str,
) -> crate::gtid::GtidSet {
    let mut prior = purged.to_owned();
    for file in files {
        prior.push(',');
        prior.push_str(&file.gtids);
    }
    crate::gtid::GtidSet::parse(&crate::gtid::subtract(executed, &prior))
}

impl BinlogManifest {
    pub(super) fn verify(&self) -> Result<(), QueryError> {
        checked_uuid(&self.config.server_uuid)?;
        if self.next_gno == 0
            || self.next_gno > i64::MAX as u64
            || self.active_position < 4
            || self.active_position > BINLOG_FILE_POSITION_LIMIT
            || self.config.base_name.is_empty()
            || !self
                .active_file
                .starts_with(&format!("{}.", self.config.base_name))
        {
            return Err(invalid("invalid binlog manifest bounds or identity"));
        }
        validate_dump_file_name(&self.active_file)?;
        for set in [&self.gtid_executed, &self.gtid_purged] {
            if crate::gtid::validate_set(set)? != *set {
                return Err(invalid("noncanonical GTID history in binlog manifest"));
            }
        }
        let executed = crate::gtid::GtidSet::parse(&self.gtid_executed);
        for file in &self.sealed {
            if crate::gtid::validate_set(&file.gtids)? != file.gtids.as_ref()
                || !executed.covers(&file.gtids)
            {
                return Err(invalid("invalid sealed binlog GTID summary"));
            }
        }
        if !gtid_subset(&self.gtid_purged, &self.gtid_executed) {
            return Err(invalid("binlog manifest purged set exceeds executed set"));
        }
        Ok(())
    }
    fn names(&self) -> impl Iterator<Item = &str> {
        self.sealed
            .iter()
            .map(|i| i.name.as_str())
            .chain(std::iter::once(self.active_file.as_str()))
    }
    pub(super) fn verify_index(&self, dir: &Path, files: &[String]) -> Result<(), QueryError> {
        if !self.names().eq(files.iter().map(String::as_str)) {
            return Err(invalid(
                "binlog index does not match the published manifest",
            ));
        }
        for (info, next) in self.sealed.iter().zip(files.iter().skip(1)) {
            if next_binlog_file_name(&self.config.base_name, &info.name)? != *next {
                return Err(invalid("binary log stream contains a missing file"));
            }
            disk::verify_seal(&dir.join(&info.name), info.size, next, self.config.checksum)?;
        }
        Ok(())
    }
}

pub(super) fn finish_purge(dir: &Path, index: &Path, manifest: &Path) -> Result<(), QueryError> {
    let pending = manifest.with_extension("purge");
    let Some(next) = read_manifest_file(&pending)? else {
        return Ok(());
    };
    let live = read_manifest_file(manifest)?
        .ok_or_else(|| invalid("missing manifest during binary log purge"))?;
    let files = read_index_file(index)?;
    if live.active_file != next.active_file
        || live.config.server_uuid != next.config.server_uuid
        || live.sealed.len() <= next.sealed.len()
        || !live.sealed.ends_with(&next.sealed)
        || !gtid_subset(&live.gtid_purged, &next.gtid_purged)
    {
        return Err(invalid("inconsistent staged binary log purge"));
    }
    if next.names().eq(files.iter().map(String::as_str)) {
        next.verify_index(dir, &files)?;
        install_cleanup_rotation_manifest(dir, &pending, manifest)?;
        unlink_prefix(dir, &live.sealed[..live.sealed.len() - next.sealed.len()]);
    } else {
        live.verify_index(dir, &files)?;
        fs::remove_file(pending).map_err(io_error)?;
        crate::platform::fs::sync_path(dir).map_err(io_error)?;
    }
    Ok(())
}

fn unlink_prefix(dir: &Path, removed: &[BinaryLogInfo]) {
    for info in removed {
        if let Err(err) = fs::remove_file(dir.join(&info.name)) {
            if err.kind() != std::io::ErrorKind::NotFound {
                crate::util::logging::log_message(format_args!(
                    "binlog purge committed but could not unlink '{}': {err}",
                    info.name
                ));
            }
        }
    }
}

impl BinlogSourceManager {
    pub(super) fn halt_history(&self, err: &QueryError) {
        let message = format!("binlog metadata requires recovery: {}", err.message());
        self.history_failed.store(true, Ordering::Release);
        self.group_sync.state.lock().fatal_error = Some(message.clone());
        self.group_sync.cv.notify_all();
        self.commit_order.fail(message);
        self.notify.notify_waiters();
    }

    pub(super) fn check_history(&self) -> Result<(), QueryError> {
        if self.history_failed.load(Ordering::Acquire) {
            return Err(invalid("binlog metadata requires restart and recovery"));
        }
        Ok(())
    }

    // All selectors stop at the first pin. Neither the state latch nor the
    // pin lock is released between selection and the durable index switch.
    pub(super) fn purge_prefix(
        &self,
        state: &mut BinlogState,
        count: usize,
    ) -> Result<(), QueryError> {
        if count == 0 {
            return Ok(());
        }
        self.check_history()?;
        debug_assert!(count < state.files.len());
        let (removed, keep) = state.files.split_at(count);
        let mut prior = state.gtid_purged.clone();
        for info in removed {
            prior.push(',');
            prior.push_str(&info.gtids);
        }
        let purged = crate::gtid::GtidSet::parse(&prior).render();
        let names: HashSet<_> = removed.iter().map(|i| i.name.as_str()).collect();
        #[cfg(windows)]
        self.check_history_targets()?;
        let staged = self.manifest_path.with_extension("purge");
        let publish = (|| {
            self.sync_manifest_target(&state.active_file)?;
            write_manifest_file(
                &staged,
                &self.config,
                &state.active_file,
                state.published_position(),
                &state.gtid_executed,
                &purged,
                state.next_gno,
                state.sequence_number,
                &keep[..keep.len() - 1],
            )?;
            write_index_file(&self.index_path, keep)?;
            install_cleanup_rotation_manifest(&self.dir, &staged, &self.manifest_path)
        })();
        if let Err(err) = publish {
            self.halt_history(&err);
            return Err(err);
        }
        state.gtid_purged = purged;
        state
            .events
            .retain(|event| !names.contains(event.file.as_str()));
        state
            .disk_prefixes
            .retain(|name, _| !names.contains(name.as_str()));
        unlink_prefix(&self.dir, removed);
        state.files.drain(..count);
        state.rebuild_file_index();
        Ok(())
    }

    pub(super) fn transaction_limit(&self) -> u64 {
        // Reserve the longest u32 file suffix and the outgoing ROTATE.
        BINLOG_FILE_POSITION_LIMIT.saturating_sub(
            u64::from(EVENT_HEADER_LEN)
                + 8
                + self.config.base_name.len() as u64
                + 11
                + if self.config.checksum == BinlogChecksum::Crc32 {
                    4
                } else {
                    0
                },
        )
    }
}

// The source reset is a redo-only operation once this record is durable.
// Replaying it must preserve the same UUID and never lower its GNO floor.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResetIntent {
    pub(super) cutoff: u64,
    pub(super) config: BinlogConfig,
    next_gno: u64,
    retired: Vec<String>,
}
impl ResetIntent {
    pub(super) fn new(config: &BinlogConfig, state: &BinlogState, cutoff: u64) -> Self {
        Self {
            cutoff,
            config: config.clone(),
            next_gno: state.next_gno,
            retired: state.files.iter().map(|i| i.name.clone()).collect(),
        }
    }
    pub(super) fn read(path: &Path) -> Result<Option<Self>, QueryError> {
        if !path.try_exists().map_err(io_error)? {
            return Ok(None);
        }
        let intent: Self = crate::storage::metadata::read_file(
            path,
            crate::storage::metadata::BINLOG_RESET,
            crate::storage::format_versions::BINLOG_MANIFEST_VERSION as u16,
        )
        .map_err(|e| invalid(format!("invalid binlog reset metadata: {e}")))?;
        checked_uuid(&intent.config.server_uuid)?;
        if !(1..=i64::MAX as u64).contains(&intent.next_gno) || intent.config.base_name.is_empty() {
            return Err(invalid("invalid binlog reset watermark"));
        }
        validate_dump_file_name(&format!("{}.000001", intent.config.base_name))?;
        for name in &intent.retired {
            validate_dump_file_name(name)?;
            if !name.rsplit_once('.').is_some_and(|(base, n)| {
                base == intent.config.base_name && n.len() >= 6 && n.parse::<u32>().is_ok()
            }) {
                return Err(invalid("invalid reset file list"));
            }
        }
        Ok(Some(intent))
    }
    pub(super) fn write(&self, dir: &Path, name: &str) -> Result<(), QueryError> {
        let bytes = crate::storage::metadata::encode(
            crate::storage::metadata::BINLOG_RESET,
            crate::storage::format_versions::BINLOG_MANIFEST_VERSION as u16,
            self,
        )
        .map_err(|e| invalid(format!("encode binlog reset metadata: {e}")))?;
        crate::repl::durable::atomic_write_sync(&dir.join(name), &dir.join("reset.tmp"), &bytes)
            .map_err(io_error)
    }
    pub(super) fn install(
        mut self,
        dir: &Path,
    ) -> Result<(BinaryLogInfo, Vec<BinlogEventChunk>), QueryError> {
        let config = &self.config;
        let name = format!("{}.000001", config.base_name);
        let mut bytes = BINLOG_MAGIC.to_vec();
        let bootstrap = bootstrap_file_events(config, 4, "");
        bytes.extend_from_slice(&concat_event_bytes(&bootstrap));
        crate::repl::durable::atomic_write_sync(
            &dir.join(&name),
            &dir.join("reset-log.tmp"),
            &bytes,
        )
        .map_err(io_error)?;
        let first = BinaryLogInfo {
            gtids: Arc::default(),
            name,
            size: bytes.len() as u64,
        };
        write_index_file(
            &dir.join(format!("{}.index", config.base_name)),
            std::slice::from_ref(&first),
        )?;
        write_manifest_file(
            &dir.join("manifest.json"),
            config,
            &first.name,
            first.size,
            "",
            "",
            self.next_gno,
            0,
            &[],
        )?;
        for name in self.retired.drain(..) {
            if name != first.name {
                match fs::remove_file(dir.join(name)) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(io_error(e)),
                }
            }
        }
        self.write(dir, "reset-cutoff")?;
        // Cleared only after imported and channel histories are durable too.
        self.write(dir, "reset-history")?;
        fs::remove_file(dir.join("reset-pending")).map_err(io_error)?;
        crate::platform::fs::sync_path(dir).map_err(io_error)?;
        let chunks = chunks_from_encoded_events(&first.name, 4, bootstrap);
        Ok((first, chunks))
    }
}

pub(super) fn finish_history_reset(dir: &Path) -> Result<(), QueryError> {
    fs::remove_file(dir.join("reset-history")).map_err(io_error)?;
    crate::platform::fs::sync_path(dir).map_err(io_error)
}

// A snapshot pins only the oldest file. Prefix-only retention protects all
// subsequent files. Never hold the publication latch across a history scan.
impl BinlogSourceManager {
    pub(super) fn pin_oldest_locked(&self, state: &BinlogState) -> BinlogDumpFilePin<'_> {
        let file = state
            .files
            .first()
            .expect("binlog has active file")
            .name
            .clone();
        *self.dump_file_pins.lock().entry(file.clone()).or_default() += 1;
        BinlogDumpFilePin {
            manager: self,
            file,
        }
    }

    pub(super) fn history_rows(
        self: &Arc<Self>,
        target: Option<&str>,
        verify: bool,
    ) -> Result<QueryResponse, QueryError> {
        let _lease = self.lease_dump();
        let state = self.state.lock();
        self.check_history()?;
        let target = match target {
            Some(name) => state
                .files
                .iter()
                .position(|f| f.name == name)
                .ok_or_else(|| invalid(format!("unknown binary log '{name}'")))?,
            None => state.files.len() - 1,
        };
        if state.files.len() > 100_000 {
            return Err(invalid("SHOW BINLOG HISTORY exceeds 100000 files"));
        }
        let mut files = state.files.clone();
        files.last_mut().unwrap().gtids = state.active_gtids.render().into();
        let pins = self.dump_file_pins.lock().clone();
        let _pin = self.pin_oldest_locked(&state);
        if verify {
            let index = read_index_file(&self.index_path)?;
            let manifest = read_manifest_file(&self.manifest_path)?
                .ok_or_else(|| invalid("missing binlog manifest"))?;
            if !manifest.names().eq(index.iter().map(String::as_str))
                || !files.iter().map(|f| &f.name).eq(index.iter())
                || manifest.sealed != files[..files.len() - 1]
                || manifest.active_position > state.published_position()
            {
                return Err(invalid(
                    "binlog manifest, index and published files disagree",
                ));
            }
        }
        drop(state);
        let mut rows = Vec::with_capacity(files.len());
        let mut blocked = false;
        let mut result_bytes = 0usize;
        for (i, file) in files.iter().enumerate() {
            crate::engine::cancel::check_cancelled()?;
            let path = self.dir.join(&file.name);
            let readers = pins.get(&file.name).copied().unwrap_or_default();
            let reason = if i + 1 == files.len() {
                "ACTIVE"
            } else if i >= target {
                "RETAIN"
            } else if readers > 0 {
                "PINNED"
            } else if blocked {
                "BLOCKED"
            } else {
                "PURGE"
            };
            blocked |= readers != 0;
            if verify {
                if let Some(next) = files.get(i + 1) {
                    disk::verify_seal(&path, file.size, &next.name, self.config.checksum)?;
                }
                disk::validate_range(&path, 4, file.size)?;
            }
            if verify {
                let mut available = crate::gtid::GtidSet::default();
                disk::visit_gtids(&path, file.size, |_, value| {
                    available.insert(value);
                    true
                })?;
                if available.render() != file.gtids.as_ref() {
                    return Err(invalid(format!(
                        "GTID summary does not match '{}'",
                        file.name
                    )));
                }
            }
            let gtids = file.gtids.to_string();
            result_bytes = result_bytes.saturating_add(gtids.len()).saturating_add(256);
            if result_bytes > 64 * 1024 * 1024 {
                return Err(invalid("SHOW BINLOG HISTORY exceeds 64 MiB"));
            }
            rows.push(vec![
                Value::String(file.name.clone()),
                Value::UInt(file.size),
                Value::UInt(readers as u64),
                Value::String(reason.to_string()),
                Value::String(gtids),
                Value::String(if verify { "OK" } else { "UNCHECKED" }.into()),
            ]);
        }
        self.check_history()?;
        Ok(QueryResponse::ResultSet(ResultSet::new(
            AdminCommand::History.columns(),
            rows,
        )))
    }
}
