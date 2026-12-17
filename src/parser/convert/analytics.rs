//! Lower analytical syntax to the existing bound expression and query nodes.
//! Reusing the ordinary tree keeps name resolution, views and parameters visible.
use super::*;

pub(super) fn direction(item: &sqlparser::ast::OrderByExpr) -> &'static str {
    match (item.options.asc.unwrap_or(true), item.options.nulls_first) {
        (true, None) => "ASC",
        (false, None) => "DESC",
        (true, Some(true)) => "ASC_NULLS_FIRST",
        (true, Some(false)) => "ASC_NULLS_LAST",
        (false, Some(true)) => "DESC_NULLS_FIRST",
        (false, Some(false)) => "DESC_NULLS_LAST",
    }
}

pub(super) fn projection_keys(projection: &[SelectItem]) -> Result<Vec<Expr>, ParseError> {
    let mut keys = Vec::new();
    let mut has_aggregate = false;
    for item in projection {
        let SelectItem::Expr { expr, .. } = item else {
            return Err(parse_error_at_zero(
                "GROUP BY ALL requires explicit projection columns",
            ));
        };
        let mut excluded = false;
        let mut has_column = false;
        crate::parser::visit::inspect_value_expr(
            expr,
            |e| {
                match e {
                    Expr::WindowFunction { .. } => excluded = true,
                    Expr::Function { name, .. } if is_aggregate_function(name) => {
                        excluded = true;
                        has_aggregate = true;
                    }
                    Expr::Function { name, .. } if name.eq_ignore_ascii_case("GROUPING") => {
                        excluded = true
                    }
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_) => has_column = true,
                    _ => {}
                }
                !excluded
            },
            |_| {},
        );
        if has_column && !excluded && !keys.contains(expr) {
            if keys.len() >= 64 {
                return Err(parse_error_at_zero(
                    "GROUP BY supports at most 64 grouping expressions",
                ));
            }
            keys.push(clone_parser_expression(expr)?);
        }
    }
    if keys.is_empty() && !has_aggregate {
        return Err(parse_error_at_zero(
            "GROUP BY ALL requires a grouping column or an aggregate",
        ));
    }
    Ok(keys)
}

/// Only single-input NULL-eliding aggregates admit this transformation.
/// In particular JSON_ARRAYAGG must retain actual SQL NULLs.
pub(super) fn filter(
    name: &str,
    args: &mut Vec<Expr>,
    predicate: &SqlExpr,
) -> Result<(), ParseError> {
    if args.len() != 1
        || !matches!(
            name,
            "COUNT"
                | "SUM"
                | "AVG"
                | "MIN"
                | "MAX"
                | "STD"
                | "STDDEV"
                | "STDDEV_POP"
                | "STDDEV_SAMP"
                | "VARIANCE"
                | "VAR_POP"
                | "VAR_SAMP"
                | "BIT_AND"
                | "BIT_OR"
                | "BIT_XOR"
        )
    {
        return Err(parse_error_at_zero(
            "FILTER requires a single NULL-eliding aggregate argument",
        ));
    }
    let value = match args.pop().unwrap() {
        Expr::Wildcard if name == "COUNT" => Expr::Literal(Literal::Int(1)),
        Expr::Wildcard => return Err(parse_error_at_zero("FILTER wildcard requires COUNT(*)")),
        expr => expr,
    };
    args.push(Expr::Case {
        operand: None,
        conditions: vec![convert_expr(predicate)?].into_boxed_slice(),
        results: vec![value],
        else_result: None,
    });
    Ok(())
}

/// Move the outer sort across a projection only if every key has an
/// unambiguous output name. Reuse the projected value for volatile keys.
fn projected_order(block: &mut Select) -> Result<(Vec<SelectItem>, Vec<OrderBy>), ParseError> {
    if block.for_update || block.sql_calc_found_rows {
        return Err(parse_error_at_zero(
            "Post-window filtering does not support locking or SQL_CALC_FOUND_ROWS",
        ));
    }
    let mut names = Vec::<String>::new();
    for item in &block.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return Err(parse_error_at_zero(
                "Post-window filtering requires explicit output columns",
            ));
        };
        let name = alias
            .clone()
            .or_else(|| expr_column_name_owned(expr))
            .ok_or_else(|| {
                parse_error_at_zero("Post-window expressions require an output alias")
            })?;
        if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            return Err(parse_error_at_zero(
                "Post-window filtering requires unique column names",
            ));
        }
        names.push(name);
    }
    let mut order = std::mem::take(&mut block.order_by);
    for key in &mut order {
        let position = match &key.expr {
            Expr::Identifier(n) => names.iter().position(|x| x.eq_ignore_ascii_case(n)),
            _ => None,
        }
        .or_else(|| {
            block
                .projection
                .iter()
                .position(|item| matches!(item,SelectItem::Expr{expr,..} if expr==&key.expr))
        })
        .ok_or_else(|| {
            parse_error_at_zero("Post-window ORDER BY must reference a projected column")
        })?;
        key.expr = Expr::Identifier(names[position].clone());
        key.names_bound = false;
    }
    let projection = names
        .into_iter()
        .map(|name| SelectItem::Expr {
            expr: Expr::Identifier(name),
            alias: None,
        })
        .collect();
    Ok((projection, order))
}

fn derived_source(block: Select) -> Select {
    let name =
        with_parser_source(|sql| extensions::register(sql, extensions::Extension::QueryTail))
            .unwrap_or_else(|| "__wb_stage".into());
    Select {
        table: Some(name.clone()),
        from: vec![TableRef {
            name: name.clone(),
            alias: Some(name),
            system_time: None,
            sample: None,
            index_hints: vec![],
            partitions: vec![],
            column_aliases: vec![],
            generate_series: None,
            graph_table: None,
        }],
        derived: Some(QueryExpr::Select(Box::new(block))),
        no_merge: true,
        ..Select::default()
    }
}

pub(super) fn qualify(mut block: Select, predicate: Expr) -> Result<Statement, ParseError> {
    let window = |e: &Expr| matches!(e, Expr::WindowFunction { .. });
    if !block.projection.iter().any(
        |p| matches!(p,SelectItem::Expr{expr,..} if crate::parser::visit::any_expr(expr,window)),
    ) {
        return Err(parse_error_at_zero(
            "QUALIFY requires a window function in the projection",
        ));
    }
    if crate::parser::visit::any_expr(&predicate, |node| {
        window(node) || matches!(node,Expr::Function{name,..} if is_aggregate_function(name))
    }) {
        return Err(parse_error_at_zero(
            "QUALIFY must reference projected window and aggregate results by name",
        ));
    }
    let (projection, order_by) = projected_order(&mut block)?;
    Ok(Statement::Select(Select {
        projection,
        order_by,
        selection: Some(predicate),
        limit: block.limit.take(),
        offset: block.offset.take(),
        distinct: std::mem::take(&mut block.distinct),
        ..derived_source(block)
    }))
}

/// RANK <= n keeps every peer of the nth row, even if that peer group
/// spans batches or disk runs. Apply RANK after DISTINCT and QUALIFY.
pub(super) fn fetch(body: Statement, n: usize, ties: bool) -> Result<Statement, ParseError> {
    let Statement::Select(mut block) = body else {
        return Err(parse_error_at_zero("FETCH requires a SELECT query block"));
    };
    if block.limit.is_some() || block.offset.is_some() {
        return Err(parse_error_at_zero("Cannot combine FETCH and LIMIT/OFFSET"));
    }
    if !ties {
        block.limit = Some(LimitValue::Rows(n));
        return Ok(Statement::Select(block));
    }
    if block.order_by.is_empty() {
        return Err(parse_error_at_zero("WITH TIES requires ORDER BY"));
    }
    let (projection, order_by) = projected_order(&mut block)?;
    let mut marker = "__wb_tie_rank".to_string();
    while projection.iter().any(|p|matches!(p,SelectItem::Expr{expr:Expr::Identifier(name),..} if name.eq_ignore_ascii_case(&marker))){marker.push('_');}
    let rank = Expr::WindowFunction {
        name: "RANK".into(),
        args: vec![],
        spec: Box::new(WindowSpec {
            modifier: None,
            partition_by: Vec::new(),
            order_by: order_by.clone(),
            frame: None,
            inherits: None,
            direct_reference: false,
        }),
    };
    let mut ranked = Select {
        projection: projection.clone(),
        ..derived_source(block)
    };
    ranked.projection.push(SelectItem::Expr {
        expr: rank,
        alias: Some(marker.clone()),
    });
    Ok(Statement::Select(Select {
        projection,
        order_by,
        selection: Some(Expr::Binary {
            left: Box::new(Expr::Identifier(marker)),
            op: BinaryOp::LtEq,
            right: Box::new(Expr::Literal(Literal::UInt(n as u64))),
        }),
        ..derived_source(ranked)
    }))
}

pub(super) fn percentile(function: &sqlparser::ast::Function) -> Result<Expr, ParseError> {
    let invalid = || {
        parse_error_at_zero("PERCENTILE_CONT requires one literal fraction from 0 to 1 and one WITHIN GROUP ordering key")
    };
    if function.over.is_some()
        || function.filter.is_some()
        || function.within_group.len() != 1
        || function_args_distinct(&function.args)
        || !matches!(&function.args,FunctionArguments::List(list) if list.args.len()==1&&list.clauses.is_empty())
        || !matches!(function.parameters, FunctionArguments::None)
        || function.null_treatment.is_some()
    {
        return Err(invalid());
    }
    let p = match &convert_function_args(&function.args)?[0] {
        Expr::Literal(Literal::Float(v)) => *v,
        Expr::Literal(Literal::Int(v)) => *v as f64,
        Expr::Literal(Literal::UInt(v)) => *v as f64,
        Expr::Literal(Literal::Decimal(v)) => v.parse::<f64>().map_err(|_| invalid())?,
        _ => return Err(invalid()),
    };
    if !(0.0..=1.0).contains(&p) {
        return Err(invalid());
    }
    let key = &function.within_group[0];
    Ok(Expr::Function {
        name: "PERCENTILE_CONT".into(),
        args: vec![
            convert_expr(&key.expr)?,
            Expr::Literal(Literal::Float(p)),
            Expr::Literal(Literal::String(
                if key.options.asc.unwrap_or(true) {
                    "ASC"
                } else {
                    "DESC"
                }
                .into(),
            )),
        ],
        distinct: false,
    })
}
