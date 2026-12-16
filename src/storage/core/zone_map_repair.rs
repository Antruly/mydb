// The cursor belongs to this physical handle. It never lends trust to any
// stored record. Reopening a handle requires a fresh range and snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ZoneRepairState {
    #[default]
    Idle,
    Running,
    Pausing,
    Cancelling,
    Paused,
    Cancelled,
    Complete,
    Partial,
    Failed,
    Stale,
}

impl ZoneRepairState {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
            Self::Pausing => "PAUSING",
            Self::Cancelling => "CANCELLING",
            Self::Paused => "PAUSED",
            Self::Cancelled => "CANCELLED",
            Self::Complete => "COMPLETE",
            Self::Partial => "PARTIAL",
            Self::Failed => "FAILED",
            Self::Stale => "STALE",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ZoneRepairProgress {
    state: ZoneRepairState,
    error_epoch: u64,
    user_pause: bool,
    first: u64,
    end: u64,
    next: u64,
    replaced: u64,
    schema: u64,
    object: u64,
    epoch: u64,
}

impl ZoneRepairProgress {
    fn reason(&self) -> &'static str {
        use ZoneRepairState::*;
        match self.state {
            Pausing | Cancelling | Cancelled => "USER",
            Paused if self.user_pause => "USER",
            Paused => "LIMIT",
            Stale => "IDENTITY_CHANGED",
            Partial => "DEFERRED",
            Failed => "ERROR",
            _ => "NONE",
        }
    }

    fn current(&self, map: &ZoneMap) -> bool {
        !map.retired.load(Ordering::Acquire)
            && self.epoch == map.invalidation_epoch.load(Ordering::Acquire)
            && self.schema == map.schema_version.load(Ordering::Acquire)
            && self.object == map.schema_object_id.load(Ordering::Acquire)
    }

    fn row(&self, storage_id: u64) -> Vec<Value> {
        vec![
            Value::UInt(storage_id),
            Value::String(self.state.name().into()),
            Value::UInt(self.first),
            Value::UInt(self.end),
            Value::UInt(self.next),
            Value::UInt(self.replaced),
            Value::UInt(self.next - self.first - self.replaced),
        ]
    }
}

fn zone_repair_usage(reason: &str) -> QueryError {
    error(
        crate::error::catalog::ER_WRONG_USAGE,
        format!("REPAIR ZONE MAP: {reason}"),
    )
}

impl ZoneMap {
    fn repair_control(
        &self,
        action: crate::parser::ZoneRepairAction,
    ) -> Result<Vec<Value>, QueryError> {
        use crate::parser::ZoneRepairAction as Action;
        use ZoneRepairState::*;
        let mut job = self.repair.lock();
        if job.state != Idle && !job.current(self) {
            job.state = Stale;
        }
        job.state = match (action, job.state) {
            (Action::Status, state) => state,
            (Action::Pause, Running | Pausing) => Pausing,
            (Action::Pause, Paused) => Paused,
            (Action::Cancel, Running | Pausing | Cancelling) => Cancelling,
            (Action::Cancel, Paused | Cancelled) => Cancelled,
            _ => {
                return Err(zone_repair_usage(
                    "no applicable repair on this storage object",
                ))
            }
        };
        if job.state == Pausing {
            job.user_pause = true;
        }
        Ok(job.row(self.storage_id))
    }

    // Resetting an untrusted root creates only Unknown holes. A trusted
    // root, including a partially rebuilt one, retains all unrequested zones.
    fn ensure_repair_base(&self) -> Result<(), QueryError> {
        let _gate = self
            .data_gate
            .write()
            .map_err(|_| Self::access_error("zone map lock poisoned"))?;
        if !self.trusted_base.load(Ordering::Acquire) || !self.store.trusted() {
            self.reset_unknown()?;
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.mutation_epoch.fetch_add(1, Ordering::AcqRel);
            self.maintenance_cursor.store(0, Ordering::Relaxed);
            self.trusted_base.store(true, Ordering::Release);
            self.rebuild_started_ms
                .store(now_unix_ms(), Ordering::Release);
        }
        Ok(())
    }
}

impl Database {
    pub(crate) fn repair_zone_map(
        &self,
        name: &str,
        target: &crate::parser::ZoneRepairTarget,
        action: crate::parser::ZoneRepairAction,
    ) -> Result<Vec<Value>, QueryError> {
        use crate::parser::{ZoneRepairAction as Action, ZoneRepairTarget as Target};
        use ZoneRepairState::*;
        let operation = self
            .zone_map_operation()
            .ok_or_else(|| zone_repair_usage("wb_zone_map_enabled is OFF"))?;
        if self.physical_replica_mode() || self.is_snapshot_read_only() {
            return Err(zone_repair_usage("requires writable primary storage"));
        }
        let table = self.snapshot_table_schema(name)?;
        if !table.zone_map_enabled() || table.system || is_temp_table_id(table.id) {
            return Err(zone_repair_usage(
                "requires a persistent table with Zone Maps enabled",
            ));
        }
        let storage_id = match target {
            Target::Table if !table.is_partitioned() => table.id,
            Target::Table => {
                return Err(zone_repair_usage(
                    "specify one leaf PARTITION or STORAGE id",
                ))
            }
            Target::Storage(id) if table.storage_ids().contains(id) => *id,
            Target::Storage(_) => {
                return Err(zone_repair_usage("storage id does not belong to the table"))
            }
            Target::Partition(name) => {
                let ids = table
                    .partitioning
                    .as_ref()
                    .and_then(|p| p.storage_ids_for_name(name))
                    .ok_or_else(|| zone_repair_usage("unknown partition"))?;
                let [id] = ids.as_slice() else {
                    return Err(zone_repair_usage("specify one leaf partition"));
                };
                *id
            }
        };
        let map = self
            .zone_map_for(storage_id, &table)
            .ok_or_else(|| ZoneMap::access_error("zone-map handle unavailable"))?;
        let limit = match action {
            Action::Start { limit, .. } | Action::Resume { limit } => limit,
            _ => return map.repair_control(action),
        };
        // Serialize maintenance only. Writers keep using the ordinary
        // per-zone epochs and the short data gate at publication.
        let _maintenance = map
            .maintenance
            .try_lock()
            .ok_or_else(|| zone_repair_usage("another maintenance operation is running"))?;
        crate::engine::cancel::check_cancelled()?;
        let total = self
            .heap_page_count_for_storage(storage_id)?
            .div_ceil(u64::from(map.zone_pages));
        let stop = if let Action::Start { zones, .. } = action {
            let (first, end) = match zones {
                None => (0, total),
                Some((first, last)) if first <= last && last < total => (first, last + 1),
                _ => return Err(zone_repair_usage("invalid or out-of-bounds zone range")),
            };
            {
                let job = map.repair.lock();
                if job.state == Paused && job.current(&map) {
                    return Err(zone_repair_usage(
                        "RESUME or CANCEL the paused repair first",
                    ));
                }
            }
            map.ensure_repair_base()?;
            *map.repair.lock() = ZoneRepairProgress {
                error_epoch: map.error_epoch.load(Ordering::Acquire),
                user_pause: false,
                state: Running,
                first,
                next: first,
                end,
                replaced: 0,
                schema: map.schema_version.load(Ordering::Acquire),
                object: map.schema_object_id.load(Ordering::Acquire),
                epoch: map.invalidation_epoch.load(Ordering::Acquire),
            };
            first.saturating_add(limit.unwrap_or(u64::MAX)).min(end)
        } else {
            let mut job = map.repair.lock();
            if job.state != Paused {
                return Err(zone_repair_usage("no paused repair on this storage object"));
            }
            if !job.current(&map) || job.end > total {
                job.state = Stale;
                return Err(zone_repair_usage("stale repair cursor, start a new range"));
            }
            job.state = Running;
            job.user_pause = false;
            job.next
                .saturating_add(limit.unwrap_or(u64::MAX))
                .min(job.end)
        };
        let progress = *map.repair.lock();
        map.rebuild_zones_total
            .store(progress.end - progress.first, Ordering::Release);
        map.rebuild_zones_done
            .store(progress.next - progress.first, Ordering::Release);
        map.rebuild_started_ms
            .store(now_unix_ms(), Ordering::Release);
        drop(operation);
        let check_coverage = progress.first == 0 && progress.end == total;
        let result = self.run_zone_repair(&table, &map, stop, check_coverage);
        let mut job = map.repair.lock();
        if result.is_err() {
            job.state = if job.current(&map) { Failed } else { Stale };
        } else if check_coverage
            && job.state == Complete
            && job.current(&map)
            && map.missing_is_empty.load(Ordering::Acquire)
        {
            map.acknowledge_repair(job.error_epoch);
        }
        map.rebuild_state.store(
            match job.state {
                Complete | Partial => 2,
                Failed | Stale => 3,
                _ => 0,
            },
            Ordering::Release,
        );
        map.rebuild_finished_ms
            .store(now_unix_ms(), Ordering::Release);
        let row = job.row(storage_id);
        drop(job);
        result
            .inspect_err(|err| map.record_rebuild_error(err))
            .map(|()| row)
    }

    fn run_zone_repair(
        &self,
        table: &TableSchema,
        map: &Arc<ZoneMap>,
        stop: u64,
        check_coverage: bool,
    ) -> Result<(), QueryError> {
        use ZoneRepairState::*;
        let should_cancel = || crate::engine::cancel::check_cancelled().is_err();
        loop {
            crate::engine::cancel::check_cancelled()?;
            // Do not hold the role/backup gate across the entire job.
            let _operation = self
                .zone_map_operation()
                .ok_or_else(|| zone_repair_usage("wb_zone_map_enabled changed during repair"))?;
            if self.physical_replica_mode() || self.is_snapshot_read_only() {
                return Err(zone_repair_usage("writable role lost during repair"));
            }
            let job = {
                let mut job = map.repair.lock();
                if !job.current(map) {
                    return Err(zone_repair_usage(
                        "zone-map generation changed during repair",
                    ));
                }
                job.state = match job.state {
                    Cancelling => Cancelled,
                    _ if job.next == job.end => {
                        if job.replaced == job.end - job.first {
                            Complete
                        } else {
                            Partial
                        }
                    }
                    Pausing => Paused,
                    _ if job.next == stop => Paused,
                    _ => Running,
                };
                if job.state != Running {
                    return Ok(());
                }
                *job
            };
            let end = job
                .next
                .saturating_add(zone_map_maintenance_window(map.zone_pages))
                .min(stop);
            let requested = (job.next..end).collect::<BTreeSet<_>>();
            let prepared = self.prepare_zone_rebuild_batch(
                table,
                map.storage_id,
                &requested,
                &should_cancel,
                Some((job.next - job.first, job.end - job.first)),
            )?;
            let PreparedZoneRebuild::Batch(batch) = prepared else {
                crate::engine::cancel::check_cancelled()?;
                return Err(ZoneMap::access_error(
                    "zone-map repair could not acquire its snapshot",
                ));
            };
            if !Arc::ptr_eq(&batch.map, map) || batch.invalidation_epoch != job.epoch {
                return Err(zone_repair_usage("zone-map handle changed during repair"));
            }
            let scanned =
                self.scan_zone_rebuild_batch(table, map.storage_id, &batch, &should_cancel);
            let Some(replaced) =
                self.publish_zone_rebuild_batch(table, batch, scanned, &should_cancel)?
            else {
                crate::engine::cancel::check_cancelled()?;
                return Err(ZoneMap::access_error(
                    "zone-map repair publication interrupted",
                ));
            };
            if check_coverage && !map.missing_is_empty.load(Ordering::Acquire) {
                // Verify presence through the same bounded prefix check and
                // final heap watermark used by background maintenance.
                self.advance_zone_map_coverage(map.storage_id, map, job.end, &should_cancel)?;
            }
            // Advance only after publication. A racing PAUSE or CANCEL is
            // acknowledged at the next boundary, without losing this batch.
            let mut progress = map.repair.lock();
            if !progress.current(map) {
                return Err(zone_repair_usage(
                    "zone-map generation changed during publication",
                ));
            }
            progress.next = end;
            progress.replaced += replaced;
        }
    }
}
