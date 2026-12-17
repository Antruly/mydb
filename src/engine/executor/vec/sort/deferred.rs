//! Keep wide payloads in their producer batches until a row consumer,
//! an output batch or a spill block actually needs them.
use super::*;
use crate::engine::executor::mem_budget;
use std::mem::size_of;

struct Position {
    batch: u32,
    row: u32,
}

struct Retained {
    columns: Arc<super::super::batch::OwnedColumns>,
    remaining: usize,
    _charge: mem_budget::ScopedCharge,
}

pub(super) struct DeferredRun {
    rows: Vec<SortRow<Position>>,
    batches: Vec<Option<Retained>>,
    capacity: mem_budget::ScopedCharge,
    keys: mem_budget::ScopedCharge,
    retained_bytes: usize,
    pos: usize,
}

impl DeferredRun {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            batches: Vec::new(),
            capacity: mem_budget::ScopedCharge::new(0),
            keys: mem_budget::ScopedCharge::new(0),
            retained_bytes: 0,
            pos: 0,
        }
    }

    fn bytes(&self) -> usize {
        self.retained_bytes
            .saturating_add(self.capacity.charged())
            .saturating_add(self.keys.charged())
    }

    fn release(&mut self, end: usize) {
        for row in &self.rows[self.pos..end] {
            let slot = &mut self.batches[row.payload.batch as usize];
            let retained = slot.as_mut().unwrap();
            retained.remaining -= 1;
            if retained.remaining == 0 {
                *slot = None;
            }
        }
        self.pos = end;
    }

    pub(super) fn sort(
        &mut self,
        fields: &[crate::engine::executor::sort::SortField],
    ) -> Result<(), QueryError> {
        sort_by_keys(&mut self.rows, fields)
    }

    pub(super) fn page(&mut self, offset: usize, remaining: Option<usize>) {
        let start = offset.min(self.rows.len());
        self.release(start);
        if let Some(limit) = remaining {
            let end = start.saturating_add(limit).min(self.rows.len());
            self.pos = end;
            self.release(self.rows.len());
            self.rows.truncate(end);
            self.pos = start;
        }
    }

    pub(super) fn next_values(&mut self, width: usize) -> Result<Option<Vec<Value>>, QueryError> {
        let Some(row) = self.rows.get(self.pos) else {
            return Ok(None);
        };
        let source = &self.batches[row.payload.batch as usize]
            .as_ref()
            .unwrap()
            .columns;
        let values = copy_payload(&source[..width], row.payload.row as usize)?;
        self.release(self.pos + 1);
        Ok(Some(values))
    }

    /// Direct column gather avoids building a transient Vec<Value> per row.
    /// Spill blocks retain the existing [keys, ordinal, payload] layout.
    pub(super) fn gather(
        &mut self,
        schema: Arc<BatchSchema>,
        spill: Option<&[Option<usize>]>,
    ) -> Result<Option<Batch>, QueryError> {
        if self.pos == self.rows.len() {
            return Ok(None);
        }
        crate::engine::cancel::check_cancelled()?;
        let width = spill.map_or(schema.len(), <[_]>::len);
        let target = spill_block_bytes();
        let mut end = self.pos;
        let mut bytes = 0usize;
        let mut lengths = smallvec::SmallVec::<[usize; 8]>::new();
        lengths.resize(width, 0);
        while end < self.rows.len() && end - self.pos < DEFAULT_BATCH_ROWS && bytes < target {
            let row = &self.rows[end];
            let source = &self.batches[row.payload.batch as usize]
                .as_ref()
                .unwrap()
                .columns;
            for (length, column) in lengths.iter_mut().zip(&source[..width]) {
                let size = column.owned_value_bytes(row.payload.row as usize);
                *length = length.saturating_add(size.saturating_sub(size_of::<Value>()));
                bytes = bytes.saturating_add(size);
            }
            if spill.is_some() {
                use crate::engine::executor::memory_footprint::AllocatedBytes;
                for key in row.keys.iter() {
                    bytes = bytes
                        .saturating_add(size_of::<Value>())
                        .saturating_add(key.allocated_bytes());
                }
            }
            end += 1;
        }
        let n = end - self.pos;
        let charge = mem_budget::force_charge_scoped(
            bytes
                .saturating_mul(2)
                .saturating_add(schema.len().saturating_mul(size_of::<ColumnVector>())),
        )?;
        let mut columns = mem_budget::try_vec_with_capacity(schema.len(), "deferred sort output")?;
        if spill.is_some() {
            for k in 0..schema.len() - width - 1 {
                let mut values = mem_budget::try_vec_with_capacity(n, "deferred spill keys")?;
                for row in &mut self.rows[self.pos..end] {
                    values.push(std::mem::replace(
                        &mut row.keys.as_mut_slice()[k],
                        Value::Null,
                    ));
                }
                columns.push(column_from_values(values));
            }
            let mut data = mem_budget::try_vec_with_capacity(n, "deferred spill ordinals")?;
            data.extend(self.rows[self.pos..end].iter().map(|r| r.ordinal));
            columns.push(ColumnVector::U64 { data, nulls: None });
        }
        for (lane, len) in lengths.into_iter().enumerate() {
            if spill.is_some_and(|sources| sources[lane].is_some()) {
                columns.push(ColumnVector::Null { len: n });
                continue;
            }
            let first = self.rows[self.pos].payload.batch as usize;
            let mut result =
                self.batches[first].as_ref().unwrap().columns[lane].empty_like_reserved(n)?;
            match &mut result {
                ColumnVector::Utf8 { data, offsets, .. }
                | ColumnVector::Bytes { data, offsets, .. }
                | ColumnVector::Json { data, offsets, .. }
                | ColumnVector::Geometry { data, offsets, .. } => {
                    mem_budget::try_reserve_vec_exact(data, len, "deferred sort variable data")?;
                    mem_budget::try_reserve_vec_exact(offsets, n, "deferred sort offsets")?;
                }
                _ => {}
            }
            for row in &self.rows[self.pos..end] {
                let source = &self.batches[row.payload.batch as usize]
                    .as_ref()
                    .unwrap()
                    .columns;
                result.append_rows_from(&source[lane], &[row.payload.row as usize]);
            }
            columns.push(result);
        }
        self.release(end);
        let batch = Batch::with_row_count(schema, columns, n);
        Ok(Some(batch.with_memory_charge(charge)?))
    }

    pub(super) fn write(
        mut self: Box<Self>,
        tmp: &crate::engine::executor::select::grace::SpillTmpDir,
        fields: &[crate::engine::executor::sort::SortField],
        schema: Arc<BatchSchema>,
        index: usize,
        sources: &[Option<usize>],
    ) -> Result<Run, QueryError> {
        self.sort(fields)?;
        let path = tmp.path().join(format!("run-{index}.batch"));
        let mut writer = crate::engine::executor::spill_quota::TrackedSpillWriter::create_new(
            &path,
            tmp.charger(),
            crate::engine::executor::spill_quota::writer_buffer_capacity(1),
        )?;
        while let Some(batch) = self.gather(schema.clone(), Some(sources))? {
            super::super::spill::write_batch(&mut writer, &batch)?;
        }
        Ok(Run {
            path,
            bytes: writer.finish()?,
        })
    }
}

impl RunGeneration<'_> {
    /// Admit whole batches atomically. Reject sparse views and
    /// key-dominated input before copying any keys. A rejected batch can
    /// use ordinary row admission without reopening the input or expressions.
    pub(super) fn defer(
        &mut self,
        batch: &Batch,
        ordinal: u64,
        keys: &[&ColumnVector],
    ) -> Result<bool, QueryError> {
        let sources = self.payload_sources;
        let n = batch.visible_rows();
        if n == 0 {
            return Ok(true);
        }
        if !self.rows.is_empty() {
            return Ok(false);
        }
        let eligible = batch.num_rows() <= u32::MAX as usize
            && n >= batch.num_rows().div_ceil(2)
            && (self.deferred.is_some() || batch.memory_bytes() >= n.saturating_mul(256))
            && sources.iter().any(Option::is_none)
            && !batch
                .columns()
                .iter()
                .any(|c| matches!(c, ColumnVector::Vector { .. }));
        if !eligible {
            if self.deferred.is_some() {
                self.flush()?;
            }
            return Ok(false);
        }
        let mut key_bytes = if keys.len() == 1 {
            0
        } else {
            n.saturating_mul(keys.len())
                .saturating_mul(size_of::<Value>())
        };
        for key in keys {
            for row in batch.visible_indices() {
                key_bytes = key_bytes.saturating_add(
                    key.owned_value_bytes(row)
                        .saturating_sub(size_of::<Value>()),
                );
            }
        }
        let index_bytes = key_bytes
            .saturating_add(n.saturating_mul(size_of::<SortRow<Position>>()))
            .saturating_add(size_of::<Option<Retained>>());
        // Scans can return a small page backed by capacity for an entire
        // morsel. Retaining that slack can force otherwise unnecessary runs.
        let compact = super::super::batch::compact_for_retention(
            batch,
            self.limit.saturating_sub(index_bytes),
        )?;
        let payload = compact.as_ref().unwrap_or(batch);
        let retained = payload.resident_bytes();
        if self.deferred.is_none() && retained < n.saturating_mul(256) {
            return Ok(false);
        }
        // Retaining a wide ORDER BY column as well as a full copy of its
        // key would cost more than copying the other narrow columns.
        if self.deferred.is_none() && key_bytes > retained / 2 {
            return Ok(false);
        }
        let need = retained.saturating_add(index_bytes);
        if self.deferred.as_ref().is_some_and(|run| {
            let row_growth = n
                .saturating_sub(run.rows.capacity() - run.rows.len())
                .saturating_mul(size_of::<SortRow<Position>>());
            let batch_growth = if run.batches.capacity() == run.batches.len() {
                size_of::<Option<Retained>>()
            } else {
                0
            };
            run.bytes()
                .saturating_add(retained)
                .saturating_add(key_bytes)
                .saturating_add(row_growth)
                .saturating_add(batch_growth)
                > self.limit
                || run.batches.len() >= u32::MAX as usize
        }) {
            self.flush()?;
        }
        // An oversized producer batch is already live throughout this call.
        // Sort its index and write one run synchronously, without retaining
        // the input past this call. Only the index consumes run space, but
        // the whole batch must still be covered by the query reservation.
        let write_now = need > self.limit;
        if write_now && (compact.is_some() || index_bytes > self.limit) {
            return Ok(false);
        }
        let mut charge = self.charge.sibling();
        if charge
            .add(
                retained
                    .saturating_sub(payload.accounted_query_bytes())
                    .saturating_add(key_bytes),
            )
            .is_err()
        {
            if self.deferred.is_some() {
                self.flush()?;
            }
            return Ok(false);
        }
        let run = self
            .deferred
            .get_or_insert_with(|| Box::new(DeferredRun::new()));
        // Amortize growth for small producer batches without spending the
        // run budget on unused position slots.
        let spare = self.limit.saturating_sub(run.bytes()).saturating_sub(need);
        if run.rows.capacity() - run.rows.len() < n {
            let extra = run
                .rows
                .len()
                .min(spare / 4 / size_of::<SortRow<Position>>());
            mem_budget::try_reserve_vec_hard(
                &mut run.rows,
                n.max(extra),
                &mut run.capacity,
                "deferred sort positions",
            )?;
        }
        if run.batches.len() == run.batches.capacity() {
            let extra = run
                .batches
                .len()
                .min(spare / 4 / size_of::<Option<Retained>>());
            mem_budget::try_reserve_vec_hard(
                &mut run.batches,
                extra.max(1),
                &mut run.capacity,
                "deferred sort batches",
            )?;
        }
        let index = run.batches.len() as u32;
        for (offset, row) in batch.visible_indices().enumerate() {
            let keys =
                SortKeyValues::try_collect(keys.iter().map(|column| column.try_value_at(row)))?;
            run.rows.push(SortRow {
                keys,
                ordinal: ordinal.checked_add(offset as u64).ok_or_else(|| {
                    crate::error::catalog::ER_UNKNOWN_ERROR.error("sort input ordinal overflow")
                })?,
                payload: Position {
                    batch: index,
                    row: if compact.is_some() { offset } else { row } as u32,
                },
            });
        }
        run.keys.absorb(&mut charge.split(key_bytes));
        run.batches.push(Some(Retained {
            // The physical positions already reflect the selection vector.
            columns: Arc::clone(&payload.columns),
            remaining: n,
            _charge: charge,
        }));
        if !write_now {
            run.retained_bytes = run.retained_bytes.saturating_add(retained);
        }
        self.deferred_rows = self.deferred_rows.saturating_add(n as u64);
        self.peak_bytes = self.peak_bytes.max(run.bytes());
        if write_now {
            self.flush()?;
        }
        Ok(true)
    }
}
