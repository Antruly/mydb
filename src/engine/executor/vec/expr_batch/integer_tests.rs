use super::*;
use crate::engine::executor::vec::schema::BatchField;

fn input(x: Vec<Value>, y: Vec<Value>) -> Batch {
    let schema = BatchSchema::new(
        ["x", "y"]
            .into_iter()
            .map(|name| BatchField {
                table: "t".into(),
                alias: None,
                name: name.into(),
                column_type: ColumnType::LongLong,
                source: Default::default(),
            })
            .collect(),
    );
    Batch::new(
        Arc::new(schema),
        vec![ColumnVector::from_values(x), ColumnVector::from_values(y)],
    )
}

fn compare(sql: &str, batch: &Batch) -> (u64, u64) {
    let ast = crate::parser::parse_expr_fragment(sql).unwrap();
    let vector = BatchExprProgram::compile(&ast, batch.schema())
        .unwrap()
        .unwrap();
    let scalar = ExprCompiler::compile(&ast, &batch_schema_to_input(batch.schema())).unwrap();
    let mut expected = Bitmap::new_all_invalid(batch.num_rows());
    let oracle = visit_scalar_rows(&scalar, batch, |r, v| {
        expected.set(r, crate::engine::expr::truthy(&v))
    });
    let actual = vector.eval_predicate_bitmap(batch);
    match (oracle, actual) {
        (Ok(()), Ok(bits)) => assert_eq!(bits.words(), expected.words(), "{sql}"),
        (Err(e), Err(actual)) => assert_eq!(e, actual, "{sql}"),
        (oracle, actual) => panic!("{sql}: {oracle:?} vs {actual:?}"),
    }
    vector.expression_rows()
}

#[test]
fn signed_predicate_blocks_match_ordered_oracle() {
    let batch = input(
        (-180..181).map(Value::Int).collect(),
        (-180..181).map(|i| Value::Int(i % 23 - 4)).collect(),
    );
    for sql in [
        "x < y AND x * y + y * y >= x - y * 9",
        "(x * y - x * x) <> y + 2 OR x >= y",
        "x * (y - 3) = y * (x + 7)",
    ] {
        for batch in [
            batch.clone(),
            batch
                .clone()
                .with_selection(Selection::Indices(vec![330, 10, 3, 10, 0])),
        ] {
            let (native, fallback) = compare(sql, &batch);
            assert_eq!(fallback, 0, "{sql}");
            assert!(native >= batch.visible_rows() as u64);
        }
    }
}

#[test]
fn signed_predicate_blocks_decline_without_observable_effects() {
    let batch = input(
        vec![Value::Int(1), Value::Int(i64::MAX), Value::Int(i64::MIN)],
        vec![Value::Int(2), Value::Int(1), Value::Int(-1)],
    );
    for sql in [
        "x > 0 AND x + y > 0",
        "x < 0 AND x - y = 0",
        "x = 1 AND x * x > y",
        "x < y OR x * y <= 1",
        "x * x > y AND y <> 0",
    ] {
        compare(sql, &batch);
        compare(
            sql,
            &batch.clone().with_selection(Selection::Indices(vec![0])),
        );
    }
    let nullable = input(
        vec![Value::Null, Value::Int(1), Value::Int(3)],
        vec![Value::Int(2), Value::Null, Value::Int(2)],
    );
    for sql in [
        "NOT (x > y AND x * x > 0)",
        "x * y < 5 OR x IS NULL",
        "x <= y AND x * y > 0",
    ] {
        compare(sql, &nullable);
    }
}

#[test]
fn signed_predicate_blocks_rebind_integer_parameters_without_caching_values() {
    use crate::engine::params::with_auto_params;
    let batch = input(
        vec![Value::Int(-2), Value::Int(3)],
        vec![Value::Int(1), Value::Int(2)],
    );
    let expr = Expr::Binary {
        left: Box::new(crate::parser::parse_expr_fragment("x * x - y").unwrap()),
        op: BinaryOp::Gt,
        right: Box::new(Expr::Binary {
            left: Box::new(Expr::Placeholder(0)),
            op: BinaryOp::Mul,
            right: Box::new(Expr::Identifier("y".into())),
        }),
    };
    let program = with_auto_params(vec![Value::Int(1)], || {
        ExprCompiler::compile(&expr, &batch_schema_to_input(batch.schema())).unwrap()
    });
    for (param, expected) in [
        (1, [true, true]),
        (3, [false, true]),
        (4, [false, false]),
        (-1, [true, true]),
    ] {
        with_auto_params(vec![Value::Int(param)], || {
            let bits = program
                .try_signed_predicate(&batch)
                .expect("signed parameter");
            assert_eq!([bits.get(0), bits.get(1)], expected);
        });
    }
    for param in [
        Value::Null,
        Value::Int(i64::MAX),
        Value::String("2x".into()),
        Value::UInt(u64::MAX),
    ] {
        with_auto_params(vec![param], || {
            assert!(program.try_signed_predicate(&batch).is_none())
        });
    }
}
