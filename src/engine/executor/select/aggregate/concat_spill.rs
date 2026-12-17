//! A large DISTINCT concatenation cannot be split by hashing its GROUP BY
//! key. Seal immutable chunks in encounter order. Subtotals can share those
//! files until finalization, including after the original group is dropped.
use super::super::grace::{SpillTmpDir, ValueRowReader, ValueRowWriter};
use super::{Accumulator, GroupConcatAcc};
use crate::engine::executor::{
    mem_budget,
    vec::{
        batch::Batch,
        distinct,
        schema::{BatchField, BatchSchema},
        stream::BatchOperator,
    },
};
use crate::types::{ColumnType, QueryError, Value};
use std::{path::Path, sync::Arc};

#[derive(Debug, Clone)]
pub(super) struct Config {
    root: Arc<Path>,
    limit: usize,
}
impl Config {
    pub(super) fn new(dir: &Path) -> Self {
        let work = crate::engine::executor::tuning::current_or_capture()
            .sort_run_bytes
            .unwrap_or(8 << 20);
        let limit = mem_budget::current_budget()
            .map_or(work, |b| work.min(b.limit() / 8))
            .max(16 << 10);
        Self {
            root: dir.into(),
            limit,
        }
    }
}

#[derive(Clone)]
pub(super) struct Spool {
    config: Config,
    chunks: Vec<Arc<SpillTmpDir>>,
}
impl Spool {
    pub(super) fn new(config: Config) -> Self {
        Self {
            config,
            chunks: Vec::new(),
        }
    }
    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.chunks.capacity() * std::mem::size_of::<Arc<SpillTmpDir>>()
    }
}

impl GroupConcatAcc {
    pub(super) fn has_chunks(&self) -> bool {
        self.spool.as_ref().is_some_and(|s| !s.chunks.is_empty())
    }
    pub(super) fn flush_if_large(&mut self) -> Result<(), QueryError> {
        if self
            .spool
            .as_ref()
            .is_some_and(|s| self.heap_bytes() >= s.config.limit)
        {
            self.seal()?;
        }
        Ok(())
    }
    fn seal(&mut self) -> Result<(), QueryError> {
        if self.parts.is_empty() {
            return Ok(());
        }
        let spool = self.spool.as_mut().expect("bound distinct spool");
        let dir = SpillTmpDir::create_kind(&spool.config.root, "concat")?;
        let mut writer = ValueRowWriter::create(
            &dir.path().join("values"),
            self.order_fields.len() + 3,
            dir.charger(),
        )?;
        for part in std::mem::take(&mut self.parts) {
            crate::engine::cancel::check_cancelled()?;
            let mut row = vec![
                Value::Bytes(part.distinct_key.expect("distinct part")),
                Value::Bytes(part.bytes),
                Value::Int(part.binary as i64),
            ];
            row.extend(part.sort_keys);
            writer.append(&row)?;
        }
        writer.finish()?;
        spool.chunks.push(Arc::new(dir));
        self.seen = Default::default();
        self.seen_heap_bytes = 0;
        self.parts_heap_bytes = 0;
        Ok(())
    }
    pub(super) fn append_chunks(&mut self, other: &mut Self) -> Result<(), QueryError> {
        if self.spool.is_none() {
            self.spool = Some(Box::new(Spool::new(
                other.spool.as_ref().unwrap().config.clone(),
            )));
        }
        self.seal()?;
        other.seal()?;
        self.spool
            .as_mut()
            .unwrap()
            .chunks
            .append(&mut other.spool.as_mut().unwrap().chunks);
        self.next_ordinal = self.next_ordinal.saturating_add(other.next_ordinal);
        Ok(())
    }

    pub(super) fn finish_spooled(mut self: Box<Self>) -> Result<Value, QueryError> {
        self.seal()?;
        let spool = self.spool.take().unwrap();
        let width = self.order_fields.len() + 3;
        let schema = Arc::new(BatchSchema::new(
            (0..width)
                .map(|i| BatchField {
                    table: String::new(),
                    alias: None,
                    name: i.to_string(),
                    column_type: ColumnType::Blob,
                    source: Default::default(),
                })
                .collect(),
        ));
        let mut input = ChunkInput {
            schema,
            reader: None,
            chunks: spool.chunks.into_iter().peekable(),
        };
        // Keep the first representative even if its duplicate has a better
        // ORDER BY key. The second phase can use the bounded prefix heap.
        let mut unique = distinct::run_distinct_stream(
            &mut input,
            &[0],
            &(0..width).collect::<Vec<_>>(),
            &spool.config.root,
        )?;
        let mut result = Self::new(
            false,
            String::new(),
            std::mem::take(&mut self.order_fields),
            self.max_len_bytes,
        );
        result.separator = std::mem::take(&mut self.separator);
        let mut charge = mem_budget::ScopedCharge::new(0);
        while let Some(batch) = unique.next_batch()? {
            crate::engine::cancel::check_cancelled()?;
            for i in batch.visible_indices() {
                let mut row = batch.row(i).into_iter();
                let (Some(Value::Bytes(bytes)), Some(Value::Int(binary))) =
                    (row.nth(1), row.next())
                else {
                    return Err(invalid());
                };
                let before = result.heap_bytes();
                result.push_part(bytes, binary != 0, row.collect())?;
                charge.resize_component(before, result.heap_bytes())?;
            }
        }
        Box::new(result).finalize()
    }
}

fn invalid() -> QueryError {
    crate::storage::error(
        crate::error::catalog::ER_UNKNOWN_ERROR,
        "Invalid GROUP_CONCAT spill record",
    )
}

struct ChunkInput {
    schema: Arc<BatchSchema>,
    reader: Option<ValueRowReader>,
    chunks: std::iter::Peekable<std::vec::IntoIter<Arc<SpillTmpDir>>>,
}
impl BatchOperator for ChunkInput {
    fn schema(&self) -> &Arc<BatchSchema> {
        &self.schema
    }
    fn next_batch(&mut self) -> Result<Option<Batch>, QueryError> {
        let mut rows = Vec::new();
        let mut bytes = 0;
        while rows.len() < 256 && bytes < 256 * 1024 {
            if self.reader.is_none() {
                let Some(dir) = self.chunks.peek() else {
                    break;
                };
                self.reader = Some(
                    ValueRowReader::open(&dir.path().join("values"), dir.charger())?
                        .ok_or_else(invalid)?,
                );
            }
            match self.reader.as_mut().unwrap().next()? {
                Some(row) => {
                    if row.len() != self.schema.len() {
                        return Err(invalid());
                    }
                    bytes += mem_budget::estimate_row_bytes(&row);
                    rows.push(row);
                }
                None => {
                    self.reader = None;
                    self.chunks.next();
                }
            }
        }
        Ok((!rows.is_empty()).then(|| distinct::rows_to_batch(&self.schema, rows)))
    }
}

#[test]
fn spooled_distinct_concat_keeps_first_keys_and_shared_subtotals() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        root: root.path().into(),
        limit: 128,
    };
    let make = || {
        let field = crate::engine::executor::sort::SortField {
            ascending: true,
            nulls_first: true,
            collation_id: None,
        };
        let mut result = GroupConcatAcc::new(true, ",".into(), vec![field, field], 128);
        result.spool = Some(Box::new(Spool::new(config.clone())));
        result
    };
    let mut first = make();
    let mut second = make();
    let feed = |state: &mut GroupConcatAcc, value: &str, position: i64, key: u8| {
        state
            .update_ordered(
                Value::String(value.into()),
                vec![Value::Int(position), Value::Bytes(vec![key])],
            )
            .unwrap();
    };
    feed(&mut first, "A", 2, 1);
    feed(&mut second, "b", 1, 2);
    feed(&mut second, "a", 0, 1);
    assert!(second.has_chunks());
    let shared = second.clone_box();
    first.merge_from(Box::new(second).into_any());
    assert_eq!(shared.finalize().unwrap(), Value::String("a,b".into()));
    assert_eq!(
        Box::new(first).finalize().unwrap(),
        Value::String("b,A".into())
    );
    assert!(
        std::fs::read_dir(crate::storage::naming::system_tmp_dir(root.path()))
            .unwrap()
            .next()
            .is_none()
    );
}
