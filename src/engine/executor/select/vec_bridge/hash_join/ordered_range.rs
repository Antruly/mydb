//! Slice a single ordered build bucket before gathering candidate payloads.
//! Keep physical order, including duplicates. The complete ON predicate still
//! runs on every retained pair.
use super::*;
use crate::parser::{boolean::flip_cmp, BinaryOp};

#[derive(Clone, Copy)]
pub(super) struct OrderedRange {
    probe: usize,
    build: usize,
    op: BinaryOp,
    descending: bool,
}

impl OrderedRange {
    pub(super) fn bind(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        build_key: usize,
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
        let key = payload.columns.get(build_key)?.as_i64_slice()?.first()?;
        let hits = payload.i64_index.as_ref()?.get(key)?;
        if hits.len() != data.len() || !hits.iter().copied().eq(0..u32::try_from(data.len()).ok()?)
        {
            return None;
        }
        let descending = !data.is_sorted();
        if descending && !data.is_sorted_by(|a, b| a >= b) {
            return None;
        }
        Some(Self {
            probe,
            build,
            op,
            descending,
        })
    }

    pub(super) fn for_batch<'a>(
        &self,
        columns: &'a [ColumnVector],
        probe: &'a Batch,
    ) -> Option<impl Fn(usize) -> std::ops::Range<usize> + 'a> {
        let build = columns.get(self.build)?.as_i64_slice()?;
        let column = probe.columns().get(self.probe)?;
        let values = column.as_i64_slice()?;
        let (op, descending) = (self.op, self.descending);
        Some(move |row| {
            if column.is_null(row) {
                0..build.len()
            } else {
                matching_range(build, values[row], op, descending)
            }
        })
    }
}

fn matching_range(
    data: &[i64],
    value: i64,
    op: BinaryOp,
    descending: bool,
) -> std::ops::Range<usize> {
    use BinaryOp::*;
    let n = data.len();
    match (op, descending) {
        (Lt, false) => 0..data.partition_point(|x| *x < value),
        (LtEq, false) => 0..data.partition_point(|x| *x <= value),
        (Gt, false) => data.partition_point(|x| *x <= value)..n,
        (GtEq, false) => data.partition_point(|x| *x < value)..n,
        (Gt, true) => 0..data.partition_point(|x| *x > value),
        (GtEq, true) => 0..data.partition_point(|x| *x >= value),
        (Lt, true) => data.partition_point(|x| *x >= value)..n,
        (LtEq, true) => data.partition_point(|x| *x > value)..n,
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
            assert_eq!(range(0), 3..4);
            assert_eq!(range(1), 0..4);
        }
        for sql in ["p < b OR p = 0", "p*p < b AND p < b", "b < k"] {
            assert!(bind(sql, &payload).is_none());
        }
        let multi = build(values.clone(), vec![1, 2, 1, 2]);
        assert!(bind("b > p", &multi).is_none());
        let mut unsorted = values.clone();
        unsorted.swap(0, 1);
        assert!(bind("b > p", &build(unsorted, vec![1; 4])).is_none());
        let mut nullable = values;
        nullable[2] = Value::Null;
        assert!(bind("b > p", &build(nullable, vec![1; 4])).is_none());
    }
}
