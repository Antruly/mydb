//! A single large numeric array can dominate both parsing and fingerprinting
//! of a text KNN request. Keep the ordinary small-statement scanner bounded.
//! Retain the exact SQL outside the array, including metric and LIMIT.
//! Hinted queries take the ordinary route. Only parser-verified read templates are shared.
use super::*;
use crate::engine::cache::ParsedStatementKey;

fn probe(statement: &Statement) -> Option<(&str, &Expr, crate::engine::vector::Metric)> {
    let Statement::Select(select) = statement else {
        return None;
    };
    if select.from.len() != 1
        || select.table.is_none()
        || select.derived.is_some()
        || select.selection.is_some()
        || !select.joins.is_empty()
        || select.distinct
        || select.sql_calc_found_rows
        || !select.query_hints.is_empty()
        || select.for_update
        || select.lock_clause.is_some()
        || select.from[0].system_time.is_some()
        || select.from[0].sample.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select.order_by.len() != 1
        || !matches!(select.limit, Some(crate::parser::LimitValue::Rows(_)))
        || !select.projection.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr {
                    expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                    ..
                }
            )
        })
        || !crate::mysql::session::statement_is_lock_safe_read(statement)
    {
        return None;
    }
    let order = &select.order_by[0];
    let (column, expr, metric) = if order.asc {
        crate::planner::match_distance_call(&order.expr)?
    } else {
        crate::planner::match_dot_similarity_call(&order.expr)?
    };
    let Expr::Function {
        name,
        args,
        distinct: false,
    } = expr
    else {
        return None;
    };
    if args.len() == 1
        && (name.eq_ignore_ascii_case("STRING_TO_VECTOR") || name.eq_ignore_ascii_case("TO_VECTOR"))
    {
        Some((column, &args[0], metric))
    } else {
        None
    }
}

pub(super) fn lookup(
    engine: &StorageQueryEngine,
    session: &SessionContext,
    sql: &str,
    bits: u16,
) -> Option<(ParsedStatementKey, Arc<Statement>, Vec<Value>)> {
    if !engine.plan_cache_enabled || sql.len() > 1024 * 1024 || !select_keyword_prefix(sql) {
        return None;
    }
    let begin = memchr::memchr(b'\'', sql.as_bytes())?;
    let rest = &sql[begin + 1..];
    if !rest.starts_with('[') || begin > TEXT_DML_SHAPE_MAX_BYTES {
        return None;
    }
    let len = memchr::memchr(b'\'', rest.as_bytes())?;
    let value = &rest[..len];
    let prefix = &sql[..begin];
    let suffix = &rest[len + 1..];
    if prefix.len() + suffix.len() + 1 > TEXT_DML_SHAPE_MAX_BYTES
        || !prefix.trim_end().ends_with('(')
        || !suffix.trim_start().starts_with(')')
        || !value.ends_with(']')
        || !value.is_ascii()
        || memchr::memchr2(b'\\', 0, value.as_bytes()).is_some()
    {
        return None;
    }
    // An unescaped, single-quoted ASCII literal cannot change the token
    // boundaries of the surrounding statement. Refuse any ambiguous syntax
    // in that surrounding text, including user placeholders and comments.
    let shape = format!("{prefix}?{suffix}");
    if !shape.is_ascii()
        || shape.contains(['\\', '`', '"', '#', ';'])
        || shape.contains("/*")
        || shape.contains("--")
        || prefix.contains('?')
        || suffix.contains('?')
        || source_syntax_warning_scan_required(&shape, bits)
    {
        return None;
    }
    let key = ParsedStatementKey::new(&shape, bits);
    let template = if let Some(hit) = engine.statement_cache.get(&key) {
        hit
    } else {
        let _mode = crate::parser::ParserSqlModeGuard::activate(bits);
        let parsed = parse_statement(&shape).ok()?;
        if !matches!(probe(&parsed), Some((_, Expr::Placeholder(0), _))) {
            return None;
        }
        let original = parse_statement(sql).ok()?;
        if !matches!(probe(&original),Some((_, Expr::Literal(crate::parser::Literal::String(s)),_)) if s == value)
        {
            return None;
        }
        engine.statement_cache.insert(key.clone(), Arc::new(parsed))
    };
    let (column, Expr::Placeholder(0), metric) = probe(&template)? else {
        return None;
    };
    // A shape belongs to the parser, not to a specific catalog version.
    // Retain the literal path for type, dimension and domain diagnostics.
    let Statement::Select(select) = template.as_ref() else {
        return None;
    };
    if statement_refs_temp_table(session, &template) {
        return None;
    }
    let (database, name) = split_table_name(&session.current_database, select.table.as_deref()?);
    if is_system_database(&database) {
        return None;
    }
    let table = engine.db.table_in_database(&database, &name).ok()?;
    let column = table.column_index(column).ok()?;
    let crate::storage::DataTypeKind::Vector {
        dim: Some(dim),
        datatype: crate::vector::VectorDataType::Float32,
    } = table.columns[column].data_type
    else {
        return None;
    };
    // Use the same strict FLOAT32 conversion as the one-argument constructor.
    // A malformed array retains the original statement's error path.
    // Admission and execution may run on different workers. Only the
    // original text of this request can transfer an already decoded input.
    // Table, vector domain and dimension checks still use the live catalog.
    let vector = session
        .workload
        .as_ref()
        .and_then(|execution| execution.take_text_probe(sql))
        .or_else(|| crate::engine::vector::codec::parse_text(value).ok())?;
    if vector.dimension != dim
        || (metric == crate::engine::vector::Metric::Cosine
            && crate::engine::vector::distance::typed_is_zero(&vector))
    {
        return None;
    }
    Some((key, template, vec![Value::Vector(vector)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_vector_text_binds_current_values_and_reads_current_rows() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageQueryEngine::open(dir.path()).unwrap();
        let mut session = SessionContext::default();
        let execute = |sql: &str| {
            engine.execute(sql).unwrap();
        };
        execute("CREATE TABLE large_probes (id INT PRIMARY KEY, vec VECTOR(3) NOT NULL)");
        execute("INSERT INTO large_probes VALUES (1,'[1,0,0]'),(2,'[0,1,0]')");
        execute("CREATE INDEX ann ON large_probes(vec) USING HNSW WITH (metric=cosine)");
        let query = |array: &str| {
            format!(
            "SELECT id FROM large_probes ORDER BY DISTANCE(vec,STRING_TO_VECTOR('[{}{array}]'),'COSINE') LIMIT 1",
            " ".repeat(TEXT_DML_SHAPE_MAX_BYTES))
        };
        let first = query("1,0,0");
        let second = query("0,1,0");
        let run = |session: &mut SessionContext, sql: &str| {
            let (ast, params, text) = engine.cached_text_statement(session, sql).unwrap();
            assert_eq!(params.len(), 1);
            let response = engine
                .execute_parsed_with_params(session, sql, ast, params, text)
                .unwrap();
            let QueryResponse::ResultSet(rs) = response.materialize().unwrap() else {
                panic!("expected rows")
            };
            assert_eq!(rs.rows.len(), 1);
            rs.rows[0][0].to_display_string()
        };
        assert!(engine
            .try_prepare_workload_execution(&mut session, &first, None, &[])
            .unwrap()
            .is_none());
        let initial = engine
            .prepare_workload_execution(&mut session, &first, None, &[])
            .unwrap()
            .unwrap();
        assert!(initial.take_text_probe(&second).is_none());
        session.workload = Some(initial);
        let (_, bindings, _) = engine.cached_text_statement(&session, &first).unwrap();
        assert!(matches!(bindings.as_slice(), [Value::Vector(_)]));
        assert!(session
            .workload
            .take()
            .unwrap()
            .take_text_probe(&first)
            .is_none());
        let next = engine
            .try_prepare_workload_execution(&mut session, &second, None, &[])
            .unwrap()
            .unwrap();
        let decoded = next.take_text_probe(&second).unwrap();
        assert_eq!(
            decoded,
            crate::engine::vector::codec::parse_text("[0,1,0]").unwrap()
        );
        assert!(next.take_text_probe(&second).is_none());
        session.workload_spare = Some(next);
        assert_eq!(run(&mut session, &first), "1");
        assert_eq!(run(&mut session, &second), "2");
        execute("UPDATE large_probes SET vec='[-1,0,0]' WHERE id=1");
        assert_eq!(run(&mut session, &first), "2");
        for rejected in [
            query("1,,0"),
            query("1,2,NaN"),
            query("0,1,0\\t"),
            first.replace("SELECT", "SELECT /*+ HNSW_EF(20) */"),
            first.replace("LIMIT 1", "LIMIT 1; SELECT 1"),
            first.replace("ORDER BY", "WHERE id=? ORDER BY"),
            first.replace("STRING_TO_VECTOR", "UNKNOWN_VECTOR"),
        ] {
            assert!(lookup(&engine, &session, &rejected, 0).is_none());
        }
        let mismatch = query("1,0");
        assert!(lookup(&engine, &session, &mismatch, 0).is_none());
        assert!(lookup(&engine, &session, &query("0,0,0"), 0).is_none());
        let bad = engine
            .execute(&mismatch)
            .and_then(QueryResponse::materialize)
            .unwrap_err();
        let ordinary = engine
            .execute(&mismatch.replace(&" ".repeat(TEXT_DML_SHAPE_MAX_BYTES), ""))
            .and_then(QueryResponse::materialize)
            .unwrap_err();
        assert_eq!(bad.message(), ordinary.message());
    }
}
