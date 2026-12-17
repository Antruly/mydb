//! Slice ordered build buckets before gathering candidate payloads.
//! Keep physical order, including duplicates. The complete ON predicate still
//! runs on every retained pair.
use super::*;
use crate::parser::{boolean::flip_cmp, BinaryOp};

#[derive(Clone)]
pub(super) struct OrderedRange {
    probe: usize,
    build: usize,
    op: BinaryOp,
    descending: Option<bool>,
    // Exclusive boundaries in the contiguous constant-key NLJ bucket.
    cuts: Box<[usize]>,
}

impl OrderedRange {
    pub(super) fn bind(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        build_key: usize,
    ) -> Option<Self> {
        Self::try_bind(program, schema, payload, Some(build_key))
    }

    pub(super) fn bind_grouped(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
    ) -> Option<Self> {
        Self::try_bind(program, schema, payload, None)
    }

    fn try_bind(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        build_key: Option<usize>,
    ) -> Option<Self> {
        let (a, op, b) = program.leading_column_range()?;
        let split = schema.len().checked_sub(payload.columns.len())?;
        if !vec_hash_join::schema_column_uses_i64_lane(schema, a)
            || !vec_hash_join::schema_column_uses_i64_lane(schema, b)
        {
            return None;
        }
        let (probe, op, build) = match (a < split, b < split) {
            (true, false) => (a, flip_cmp(op), b - split),
            (false, true) => (b, op, a - split),
            _ => return None,
        };
        let column = payload.columns.get(build)?;
        let data = column.as_i64_slice()?;
        // A null comparison is UNKNOWN, so a later conjunct can still raise
        // a diagnostic. Do not discard any such pairs.
        if column.count_non_null() != data.len() {
            return None;
        }
        let Some(build_key) = build_key else {
            use vec_hash_join::I64BuildIndex;
            // Verify order once per bucket, without rearranging the payload.
            // Different keys can have different directions.
            let ordered = |hits: &[u32]| {
                let values = hits.iter().map(|&i| data[i as usize]);
                values.clone().is_sorted() || values.is_sorted_by(|a, b| a >= b)
            };
            let valid = match payload.i64_index.as_ref()? {
                I64BuildIndex::DenseUnique { .. } => false,
                I64BuildIndex::Hash(map) => map.values().all(|hits| ordered(hits)),
                I64BuildIndex::DenseMulti { offsets, rows, .. } => offsets
                    .windows(2)
                    .all(|w| ordered(&rows[w[0] as usize..w[1] as usize])),
            };
            return valid.then_some(Self {
                probe,
                build,
                op,
                descending: None,
                cuts: Box::default(),
            });
        };
        let key = payload.columns.get(build_key)?.as_i64_slice()?.first()?;
        let hits = payload.i64_index.as_ref()?.get(key)?;
        if hits.len() != data.len() || !hits.iter().copied().eq(0..u32::try_from(data.len()).ok()?)
        {
            return None;
        }
        let (descending, cuts) = if data.is_sorted() {
            (false, Box::default())
        } else if data.is_sorted_by(|a, b| a >= b) {
            (true, Box::default())
        } else {
            // A few monotone runs occur naturally when scanning consecutive
            // input batches. Never sort: a cut only splits the original order.
            let (descending, cuts) = ordered_runs(data)?;
            (descending, cuts)
        };
        Some(Self {
            probe,
            build,
            op,
            descending: Some(descending),
            cuts,
        })
    }

    pub(super) fn cuts(&self) -> &[usize] {
        &self.cuts
    }

    pub(super) fn for_batch<'a>(
        &self,
        columns: &'a [ColumnVector],
        probe: &'a Batch,
    ) -> Option<impl Fn(usize, &[u32]) -> std::ops::Range<usize> + 'a> {
        let build = columns.get(self.build)?.as_i64_slice()?;
        let column = probe.columns().get(self.probe)?;
        let values = column.as_i64_slice()?;
        let (op, descending) = (self.op, self.descending);
        Some(move |row, hits: &[u32]| {
            if column.is_null(row) || hits.is_empty() {
                0..hits.len()
            } else if let Some(desc) = descending {
                let first = hits[0] as usize;
                matching_range(&build[first..first + hits.len()], values[row], op, desc)
            } else {
                let get = |i: &u32| build[*i as usize];
                let desc = get(&hits[0]) > get(hits.last().unwrap());
                matching_indices(hits, values[row], op, desc, get)
            }
        })
    }
}

/// Keep binary search cheaper than scanning small fragments. Cap the
/// retained boundaries even for arbitrarily large, nearly ordered inputs.
fn ordered_runs(data: &[i64]) -> Option<(bool, Box<[usize]>)> {
    const MAX_RUNS: usize = 32;
    let limit = (data.len() / 32).min(MAX_RUNS);
    if limit < 2 {
        return None;
    }
    for desc in [false, true] {
        let mut cuts = smallvec::SmallVec::<[usize; MAX_RUNS]>::new();
        for (i, pair) in data.windows(2).enumerate() {
            let out_of_order = if desc {
                pair[0] < pair[1]
            } else {
                pair[0] > pair[1]
            };
            if out_of_order {
                cuts.push(i + 1);
                if cuts.len() >= limit {
                    break;
                }
            }
        }
        if cuts.len() < limit {
            return Some((desc, cuts.into_vec().into_boxed_slice()));
        }
    }
    None
}

fn matching_range(
    data: &[i64],
    value: i64,
    op: BinaryOp,
    descending: bool,
) -> std::ops::Range<usize> {
    matching_indices(data, value, op, descending, |x| *x)
}

fn matching_indices<T>(
    data: &[T],
    value: i64,
    op: BinaryOp,
    descending: bool,
    get: impl Fn(&T) -> i64,
) -> std::ops::Range<usize> {
    use BinaryOp::*;
    let n = data.len();
    match (op, descending) {
        (Lt, false) => 0..data.partition_point(|x| get(x) < value),
        (LtEq, false) => 0..data.partition_point(|x| get(x) <= value),
        (Gt, false) => data.partition_point(|x| get(x) <= value)..n,
        (GtEq, false) => data.partition_point(|x| get(x) < value)..n,
        (Gt, true) => 0..data.partition_point(|x| get(x) > value),
        (GtEq, true) => 0..data.partition_point(|x| get(x) >= value),
        (Lt, true) => data.partition_point(|x| get(x) >= value)..n,
        (LtEq, true) => data.partition_point(|x| get(x) > value)..n,
        _ => 0..n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_ranges_preserve_duplicates_and_extremes() {
        use BinaryOp::*;
        let mut data = [i64::MIN, -5, -5, 0, 4, 4, 4, i64::MAX];
        for descending in [false, true] {
            if descending {
                data.reverse();
            }
            for value in [i64::MIN, -7, -5, 0, 1, 4, 5, i64::MAX] {
                for op in [Lt, LtEq, Gt, GtEq] {
                    let range = matching_range(&data, value, op, descending);
                    for (row, &x) in data.iter().enumerate() {
                        assert_eq!(
                            range.contains(&row),
                            match op {
                                Lt => x < value,
                                LtEq => x <= value,
                                Gt => x > value,
                                GtEq => x >= value,
                                _ => unreachable!(),
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ordered_range_run_cuts_keep_physical_order_and_boundary_duplicates() {
        use BinaryOp::*;
        for reverse in [false, true] {
            let mut data = (0..257).map(|i| i % 64 / 2).collect::<Vec<i64>>();
            if reverse {
                data.reverse();
            }
            let (desc, cuts) = ordered_runs(&data).unwrap();
            assert_eq!(desc, reverse);
            for value in [-1, 0, 1, 14, 31, 32] {
                for op in [Lt, LtEq, Gt, GtEq] {
                    let mut result = Vec::new();
                    let mut start = 0;
                    for end in cuts.iter().copied().chain(std::iter::once(data.len())) {
                        let range = matching_range(&data[start..end], value, op, desc);
                        result.extend(range.map(|offset| start + offset));
                        start = end;
                    }
                    let expected = data
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &x)| {
                            match op {
                                Lt => x < value,
                                LtEq => x <= value,
                                Gt => x > value,
                                GtEq => x >= value,
                                _ => unreachable!(),
                            }
                            .then_some(i)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(result, expected);
                }
            }
        }
        assert!(ordered_runs(&(0..4096).map(|i| i % 3).collect::<Vec<i64>>()).is_none());
    }

    #[test]
    fn ordered_range_requires_a_leading_comparison_and_one_ordered_bucket() {
        use crate::engine::executor::vec::schema::BatchField;
        use crate::types::{ColumnType, Value};
        let field = |name: &str| BatchField {
            table: "t".into(),
            alias: None,
            name: name.into(),
            column_type: ColumnType::LongLong,
            source: Default::default(),
        };
        let schema = BatchSchema::new(vec![field("p"), field("b"), field("k")]);
        let build = |values: Vec<Value>, keys: Vec<i64>| {
            let schema = Arc::new(BatchSchema::new(vec![field("b"), field("k")]));
            let batch = Batch::new(
                schema.clone(),
                vec![
                    ColumnVector::from_values(values),
                    ColumnVector::I64 {
                        data: keys,
                        nulls: None,
                    },
                ],
            );
            let mut source = MaterializedBatchOperator::new(schema, vec![batch]);
            vec_hash_join::collect_build_payload_i64_only(&mut source, &[1], &[false], &[None])
                .unwrap()
        };
        let bind = |sql: &str, payload: &vec_hash_join::BuildPayload| {
            let ast = crate::parser::parse_expr_fragment(sql).unwrap();
            let program = expr_batch::BatchExprProgram::compile(&ast, &schema)
                .unwrap()
                .unwrap();
            OrderedRange::bind(&program, &schema, payload, 1)
        };
        let values = vec![Value::Int(-3), Value::Int(0), Value::Int(0), Value::Int(8)];
        let payload = build(values.clone(), vec![1; 4]);
        let probe = Batch::new(
            Arc::new(BatchSchema::new(vec![field("p")])),
            vec![ColumnVector::from_values(vec![Value::Int(0), Value::Null])],
        );
        for sql in ["b > p", "p < b AND b*b > 0"] {
            let bound = bind(sql, &payload).expect("range should be enabled");
            let range = bound.for_batch(&payload.columns, &probe).unwrap();
            assert_eq!(range(0, &[0, 1, 2, 3]), 3..4);
            assert_eq!(range(1, &[0, 1, 2, 3]), 0..4);
        }
        for sql in ["p < b OR p = 0", "p*p < b AND p < b", "b < k"] {
            assert!(bind(sql, &payload).is_none());
        }
        let multi = build(values.clone(), vec![1, 2, 1, 2]);
        assert!(bind("b > p", &multi).is_none());
        let ast = crate::parser::parse_expr_fragment("b > p").unwrap();
        let program = expr_batch::BatchExprProgram::compile(&ast, &schema)
            .unwrap()
            .unwrap();
        let grouped = OrderedRange::bind_grouped(&program, &schema, &multi).unwrap();
        let bounds = grouped.for_batch(&multi.columns, &probe).unwrap();
        assert_eq!(bounds(0, &[0, 2]), 2..2);
        assert_eq!(bounds(0, &[1, 3]), 1..2);
        assert_eq!(bounds(1, &[1, 3]), 0..2);
        let mut unsorted = values.clone();
        unsorted.swap(0, 1);
        assert!(bind("b > p", &build(unsorted, vec![1; 4])).is_none());
        let mut nullable = values;
        nullable[2] = Value::Null;
        assert!(bind("b > p", &build(nullable, vec![1; 4])).is_none());
    }
}
