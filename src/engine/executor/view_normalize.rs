//! View body normalization for `SHOW CREATE VIEW` / `information_schema.views`.
//!
//! MySQL does not echo the original `CREATE VIEW ... AS <text>` source. It
//! re-prints a *canonical* form of the view body: identifiers backtick-quoted,
//! table references qualified to `` `db`.`tbl` ``, `*` expanded to the explicit
//! column list, every projection given an `AS `alias``, and lowercase SQL keywords (except projection `AS`).
//!
//! A fully faithful re-printer for every view-eligible construct (correlated
//! subqueries, window functions, `MATCH ... AGAINST` and `GROUP_CONCAT`
//! lowered to internal `__`-prefixed functions, JSON_TABLE, CTE, set ops, …)
//! is a large surface with real correctness hazards — e.g. the parser lowers
//! `MATCH(a) AGAINST('x')` to `__match_against('natural','x','a')`, which a
//! naive printer would emit verbatim and corrupt the view.
//!
//! So this module is deliberately *conservative*: [`normalize_view_body`]
//! returns `Some(canonical_sql)` only for the common, safely-renderable shapes
//! and `None` for anything outside that envelope. Callers fall back to the
//! stored original text when it returns `None`, so the output is never wrong —
//! at worst it is un-normalized, exactly as for a pre-existing catalog written
//! before normalization existed.

use crate::parser::{
    BinaryOp, Expr, Join, JoinType, LimitValue, OrderBy, Select, SelectItem, TableRef, UnaryOp,
};
use crate::storage::split_table_name;
use crate::storage::Database;

/// Produce the MySQL-style canonical view body, or `None` if the body uses a
/// construct this normalizer does not faithfully reproduce (the caller then
/// falls back to the original source text). `default_database` is the schema
/// the view lives in; unqualified table names are qualified against it.
pub(crate) fn normalize_view_body(
    db: &Database,
    default_database: &str,
    select: &Select,
    single_cte: bool,
) -> Option<String> {
    let mut out = String::new();
    let context = if single_cte {
        SelectContext::SingleCte
    } else {
        SelectContext::Relation
    };
    render_select(db, default_database, select, &mut out, context).ok()?;
    Some(out)
}

/// Re-render presentation from the immutable semantic query, including views
/// saved by earlier binaries. Never rewrite the catalog or reparse source SQL.
pub(crate) fn stored_view_body(db: &Database, view: &crate::storage::ViewSchema) -> String {
    let _mode = crate::parser::ParserSqlModeGuard::activate(0);
    view.query
        .as_ref()
        .and_then(|query| {
            normalize_view_body(
                db,
                &view.database,
                query.select(),
                view.definition_normalized.starts_with("with `"),
            )
        })
        .or_else(|| {
            // Missing dependencies prevent rebinding presentation, but SHOW
            // must still describe an invalid view using its captured definition.
            (view.invalid && !view.definition_normalized.is_empty())
                .then(|| view.definition_normalized.clone())
        })
        .unwrap_or_else(|| view.sql.clone())
}

/// Backtick-quote one identifier, escaping embedded backticks.
fn q(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// `` `db`.`tbl` `` for a base-table / view reference.
fn qualified_relation(default_database: &str, name: &str) -> String {
    let (database, table) = split_table_name(default_database, name);
    format!("{}.{}", q(&database), q(&table))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectContext {
    Relation,
    Scalar,
    SingleCte,
}

fn render_select(
    db: &Database,
    default_database: &str,
    select: &Select,
    out: &mut String,
    context: SelectContext,
) -> Result<(), ()> {
    // The view binder wraps a set expression in a synthetic SELECT *.
    // Reproduce only a flat pair of arms with no local or global tails.
    if let Some(crate::parser::QueryExpr::SetOp(set)) = &select.derived {
        if select.table.as_deref() != Some("__view_query")
            || !select.projection.iter().all(|item| {
                matches!(item,
                    SelectItem::Expr {expr:Expr::CompoundIdentifier(parts),alias:Some(name)}
                    if parts.len()==2 && parts[0]=="__view_query" && parts[1]==*name
                )
            })
            || select.from.len() != 1
            || select.from[0].alias.is_some()
            || select.selection.is_some()
            || select.distinct
            || !select.joins.is_empty()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || !select.order_by.is_empty()
            || select.limit.is_some()
            || select.offset.is_some()
            || !set.order_by.is_empty()
            || set.limit.is_some()
            || set.offset.is_some()
        {
            return Err(());
        }
        for (i, arm) in [&set.left, &set.right].into_iter().enumerate() {
            let arm = arm.as_select().ok_or(())?;
            if !arm.order_by.is_empty() || arm.limit.is_some() || arm.offset.is_some() {
                return Err(());
            }
            if i == 1 {
                use crate::parser::SetOp;
                out.push_str(match set.op {
                    SetOp::Union => " union ",
                    SetOp::Intersect => " intersect ",
                    SetOp::Except => " except ",
                });
                if set.all {
                    out.push_str("all ");
                }
            }
            render_select(db, default_database, arm, out, SelectContext::Relation)?;
        }
        return Ok(());
    }
    // Bail on any construct we do not render. Falling back to the source
    // text is always correct, so refusing here is the safe default.
    if select.values.is_some()
        || select.json_table.is_some()
        || (select.derived.is_some()
            && (select.from.len() != 1
                || !select.joins.is_empty()
                || select.from[0].alias.is_none()
                || !select.from[0].column_aliases.is_empty()))
        || select.named_windows.len() > 1
        || !select.grouping_sets.is_empty()
        || select.group_by_modifier != crate::parser::GroupByModifier::None
        || select.sql_calc_found_rows
        || select.straight_join
        || select.for_update
        || select.lock_clause.is_some()
        || !select.query_hints.is_empty()
    {
        return Err(());
    }
    // Preserve the parentheses of a right-hand nested join. It is not
    // interchangeable with a left prefix when null-extension is involved.
    for join in &select.joins {
        if (join.derived.is_some() && nested_join(join).is_none())
            || join.lateral
            || join.straight
            || join.table.system_time.is_some()
            || !join.table.partitions.is_empty()
            || !join.table.index_hints.is_empty()
        {
            return Err(());
        }
    }
    // FROM must reference resolvable relations with renderable expressions.
    for t in &select.from {
        if t.generate_series.is_some()
            || t.system_time.is_some()
            || !t.partitions.is_empty()
            || !t.index_hints.is_empty()
        {
            return Err(());
        }
    }

    let cte = if context == SelectContext::SingleCte {
        let inner = select
            .derived
            .as_ref()
            .and_then(|d| d.as_select())
            .ok_or(())?;
        let alias = q(select
            .from
            .first()
            .and_then(|t| t.alias.as_deref())
            .ok_or(())?);
        out.push_str(&format!("with {alias} as ("));
        render_select(db, default_database, inner, out, SelectContext::Relation)?;
        out.push_str(") ");
        Some(alias)
    } else {
        None
    };
    out.push_str("select ");
    if select.distinct {
        out.push_str("distinct ");
    }
    render_projection(
        db,
        default_database,
        select,
        out,
        context == SelectContext::Scalar,
    )?;

    if !select.from.is_empty() {
        out.push_str(" from ");
        if let Some(alias) = cte {
            out.push_str(&alias);
        } else {
            render_from(db, default_database, select, out)?;
        }
    }

    if let Some(sel) = &select.selection {
        out.push_str(" where ");
        out.push_str(&render_condition(db, default_database, select, sel)?);
    }
    if !select.group_by.is_empty() {
        out.push_str(" group by ");
        let parts: Result<Vec<String>, ()> = select
            .group_by
            .iter()
            .map(|expr| render_expr(db, default_database, select, expr))
            .collect();
        out.push_str(&parts?.join(","));
    }
    if let Some(having) = &select.having {
        out.push_str(" having ");
        out.push_str(&render_expr(db, default_database, select, having)?);
    }
    if let [window] = select.named_windows.as_slice() {
        if window.inherits.is_some() {
            return Err(());
        }
        let body = render_window(
            db,
            default_database,
            select,
            &window.partition_by,
            &window.order_by,
            window.frame.as_ref(),
        )?;
        out.push_str(&format!(" window {} AS ({body}) ", q(&window.name)));
    }
    if !select.order_by.is_empty() {
        out.push_str(" order by ");
        out.push_str(&render_order_by(
            db,
            default_database,
            select,
            &select.order_by,
            true,
        )?);
    }
    render_limit(select, out)?;
    Ok(())
}

fn render_projection(
    db: &Database,
    default_database: &str,
    select: &Select,
    out: &mut String,
    scalar: bool,
) -> Result<(), ()> {
    let mut parts: Vec<String> = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Wildcard => {
                // Expand `*` to every column of every FROM/JOIN relation,
                // qualified by table alias/name. Only possible when every
                // referenced relation has a known catalog shape. Views expose
                // only their declared columns, never their base-table shape.
                expand_wildcard(db, default_database, select, None, &mut parts)?;
            }
            SelectItem::QualifiedWildcard(qualifier) => {
                expand_wildcard(db, default_database, select, Some(qualifier), &mut parts)?;
            }
            SelectItem::Expr { expr, alias } => {
                let rendered = render_expr(db, default_database, select, expr)?;
                // An unaliased scalar/IN projection has no public column
                // name. The parser synthesizes labels for compound expressions.
                if scalar
                    && (alias.is_none()
                        || (select.order_by.is_empty()
                            && select.having.is_none()
                            && select.group_by.is_empty()
                            && matches!(expr, Expr::Function { .. })))
                {
                    parts.push(rendered);
                    continue;
                }
                // MySQL always emits an explicit `AS `alias``; the alias is the
                // user alias when present, otherwise the bare column name for a
                // direct column reference.
                let alias_name = alias.clone().or_else(|| match expr {
                    Expr::Identifier(n) => Some(n.clone()),
                    Expr::CompoundIdentifier(parts) => parts.last().cloned(),
                    _ => None,
                });
                match alias_name {
                    Some(a) => parts.push(format!("{} AS {}", rendered, q(&a))),
                    // An expression with no derivable name (e.g. `1+1`): MySQL
                    // labels it `Name_exp_N`, but reproducing that exactly is
                    // brittle, so bail to the original text instead.
                    None => return Err(()),
                }
            }
        }
    }
    if parts.is_empty() {
        return Err(());
    }
    out.push_str(&parts.join(","));
    Ok(())
}

/// An unaliased parenthesized join is stored as a SELECT * wrapper.
/// Only unwrap plain leaf joins, never a user-defined derived SELECT.
fn nested_join(join: &Join) -> Option<&Select> {
    if join.table.name != "$nested_join_preserve"
        || join.table.alias.is_some()
        || !join.using_columns.is_empty()
    {
        return None;
    }
    let inner = join.derived.as_ref()?.as_select()?;
    let plain = |t: &TableRef| {
        t.system_time.is_none()
            && t.partitions.is_empty()
            && t.index_hints.is_empty()
            && t.generate_series.is_none()
            && t.graph_table.is_none()
    };
    (inner.from.len() == 1
        && plain(&inner.from[0])
        && inner.derived.is_none()
        && !inner.joins.is_empty()
        && inner.joins.iter().all(|j| {
            j.derived.is_none()
                && !j.lateral
                && !j.straight
                && !j.natural
                && j.using_columns.is_empty()
                && plain(&j.table)
                && j.join_type != JoinType::Cross
        })
        && matches!(inner.projection.as_slice(), [SelectItem::Wildcard]))
    .then_some(inner)
}

/// Collect `(alias_or_name, base_table_name)` for every relation in scope, in
/// FROM/JOIN order. Returns `Err` if any relation is not a known base table.
fn scope_relations(
    db: &Database,
    default_database: &str,
    select: &Select,
) -> Result<Vec<(String, String)>, ()> {
    let mut rels = Vec::new();
    let mut collect = |t: &TableRef| -> Result<(), ()> {
        let (database, table) = split_table_name(default_database, &t.name);
        if !db.is_base_table(default_database, &t.name)
            && db.view_definition(default_database, &t.name).is_none()
            && crate::engine::information_schema::find_system_table(&database, &table).is_none()
        {
            // Unknown relations cannot supply a stable wildcard shape.
            return Err(());
        }
        let visible = t.alias.clone().unwrap_or_else(|| {
            let (_db, tbl) = split_table_name(default_database, &t.name);
            tbl
        });
        rels.push((visible, t.name.clone()));
        Ok(())
    };
    for t in &select.from {
        collect(t)?;
    }
    for j in &select.joins {
        if let Some(inner) = nested_join(j) {
            collect(&inner.from[0])?;
            for child in &inner.joins {
                collect(&child.table)?;
            }
        } else {
            collect(&j.table)?;
        }
    }
    Ok(rels)
}

fn expand_wildcard(
    db: &Database,
    default_database: &str,
    select: &Select,
    qualifier: Option<&str>,
    parts: &mut Vec<String>,
) -> Result<(), ()> {
    if select.derived.is_some()
        || (qualifier.is_none() && select.joins.iter().any(|j| !j.using_columns.is_empty()))
    {
        return Err(());
    }
    let rels = scope_relations(db, default_database, select)?;
    for (visible, base) in &rels {
        if let Some(qual) = qualifier {
            if !visible.eq_ignore_ascii_case(qual) {
                continue;
            }
        }
        if let Some(view) = db.view_definition(default_database, base) {
            for col in &view.columns {
                parts.push(format!(
                    "{} AS {}",
                    render_column(
                        db,
                        default_database,
                        select,
                        &[visible.clone(), col.name.clone()]
                    )?,
                    q(&col.name)
                ));
            }
            continue;
        }
        let (database, name) = split_table_name(default_database, base);
        if let Some(system) = crate::engine::information_schema::find_system_table(&database, &name)
        {
            for col in system.columns {
                parts.push(format!(
                    "{} AS {}",
                    render_column(
                        db,
                        default_database,
                        select,
                        &[visible.clone(), col.name.to_string()]
                    )?,
                    q(col.name)
                ));
            }
            continue;
        }
        let table = db.table_required(default_database, base).map_err(|_| ())?;
        for (_, col) in table.iter_select_columns() {
            parts.push(format!(
                "{} AS {}",
                render_column(
                    db,
                    default_database,
                    select,
                    &[visible.clone(), col.name.clone()]
                )?,
                q(&col.name)
            ));
        }
    }
    Ok(())
}

fn render_from(
    db: &Database,
    default_database: &str,
    select: &Select,
    out: &mut String,
) -> Result<(), ()> {
    let first = &select.from[0];
    if let Some(derived) = &select.derived {
        out.push('(');
        render_select(
            db,
            default_database,
            derived.as_select().ok_or(())?,
            out,
            SelectContext::Relation,
        )?;
        out.push_str(") ");
        out.push_str(&q(first.alias.as_deref().ok_or(())?));
        return Ok(());
    }
    if select.from.len() != 1 && !select.joins.is_empty() {
        return Err(());
    }
    if let [join] = select.joins.as_slice() {
        if join.join_type == JoinType::Right
            && join.derived.is_none()
            && !join.natural
            && join.using_columns.is_empty()
        {
            out.push('(');
            render_table_ref(default_database, &join.table, out);
            out.push_str(" left join ");
            render_table_ref(default_database, first, out);
            if let Some(cond) = &join.condition {
                out.push_str(" on(");
                out.push_str(&render_condition(db, default_database, select, cond)?);
                out.push(')');
            }
            out.push(')');
            return Ok(());
        }
    }
    // Unconstrained cross products also represent comma-separated FROM
    // lists. Keep their flat spelling. A join with ON remains a group.
    let grouped = |j: &Join| {
        j.join_type != JoinType::Cross || j.condition.is_some() || !j.using_columns.is_empty()
    };
    for join in &select.joins {
        if grouped(join) {
            out.push('(');
        }
    }
    render_table_ref(default_database, first, out);
    for t in &select.from[1..] {
        out.push(',');
        render_table_ref(default_database, t, out);
    }
    for join in &select.joins {
        render_join(db, default_database, select, join, out)?;
        if grouped(join) {
            out.push(')');
        }
    }
    Ok(())
}

fn render_table_ref(default_database: &str, t: &TableRef, out: &mut String) {
    if let Some(graph) = &t.graph_table {
        let name = graph.name.bind(default_database);
        out.push_str("graph_table (");
        out.push_str(&q(name.database));
        out.push('.');
        out.push_str(&q(name.object));
        out.push(' ');
        out.push_str(&graph.body_sql);
        out.push_str("\n) as ");
        out.push_str(&q(t.optimizer_hint_name()));
        if !t.column_aliases.is_empty() {
            out.push_str(" (");
            out.push_str(
                &t.column_aliases
                    .iter()
                    .map(|name| q(name))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push(')');
        }
        return;
    }
    out.push_str(&qualified_relation(default_database, &t.name));
    if let Some(alias) = &t.alias {
        let (_db, tbl) = split_table_name(default_database, &t.name);
        // Only emit the alias when it differs from the bare table name.
        if !alias.eq_ignore_ascii_case(&tbl) {
            out.push(' ');
            out.push_str(&q(alias));
        }
    }
    if let Some(sample) = &t.sample {
        out.push(' ');
        out.push_str(&sample.to_sql());
    }
}

fn render_join(
    db: &Database,
    default_database: &str,
    select: &Select,
    join: &Join,
    out: &mut String,
) -> Result<(), ()> {
    if join.natural {
        // NATURAL join canonical rewrite is non-trivial; bail.
        return Err(());
    }
    let kw = match join.join_type {
        JoinType::Inner => " join ",
        JoinType::Left => " left join ",
        JoinType::Right => " right join ",
        JoinType::Cross => " join ",
        // FULL/SEMI/ANTI are not emitted as view source by users; bail.
        JoinType::Full | JoinType::Semi | JoinType::Anti => return Err(()),
    };
    out.push_str(kw);
    if let Some(inner) = nested_join(join) {
        render_from(db, default_database, inner, out)?;
    } else {
        render_table_ref(default_database, &join.table, out);
    }
    if !join.using_columns.is_empty() {
        // Expanding USING is safe only for qualified projections/references.
        // A coalesced bare key or * cannot be represented by ON alone.
        if select.from.len() != 1
            || select.joins.len() != 1
            || join.condition.is_some()
            || join.join_type == JoinType::Right
        {
            return Err(());
        }
        let rels = scope_relations(db, default_database, select)?;
        let mut terms = Vec::new();
        for key in &join.using_columns {
            let side = |index: usize| {
                render_column(
                    db,
                    default_database,
                    select,
                    &[rels[index].0.clone(), key.clone()],
                )
            };
            terms.push(format!("({} = {})", side(0)?, side(1)?));
        }
        out.push_str(" on(");
        if terms.len() > 1 {
            out.push('(');
        }
        out.push_str(&terms.join(" and "));
        if terms.len() > 1 {
            out.push(')');
        }
        out.push(')');
    } else if let Some(cond) = &join.condition {
        out.push_str(" on(");
        out.push_str(&render_condition(db, default_database, select, cond)?);
        out.push(')');
    }
    Ok(())
}

fn render_order_by(
    db: &Database,
    default_database: &str,
    select: &Select,
    items: &[OrderBy],
    resolve_aliases: bool,
) -> Result<String, ()> {
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        if item.nulls_first.is_some() {
            // Explicit NULLS FIRST/LAST is a wodenbase extension MySQL rejects; bail
            // so we never emit a non-round-trippable view body.
            return Err(());
        }
        let alias = match &item.expr {
            Expr::Identifier(name) if resolve_aliases => {
                select.projection.iter().find_map(|p| match p {
                    SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } if a.eq_ignore_ascii_case(name) => Some((a, expr)),
                    _ => None,
                })
            }
            _ => None,
        };
        let mut s = match alias {
            Some((name, expr))
                if crate::planner::has_aggregate_expr(expr)
                    || matches!(expr, Expr::WindowFunction { .. }) =>
            {
                q(name)
            }
            // Never duplicate a volatile function or turn a literal into
            // an ORDER BY ordinal when printing an alias.
            Some((_, expr @ Expr::Binary { left, right, .. }))
                if [left, right].iter().all(|e| {
                    matches!(
                        e.as_ref(),
                        Expr::Literal(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_)
                    )
                }) =>
            {
                render_expr(db, default_database, select, expr)?
            }
            Some((_, expr @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)))) => {
                render_expr(db, default_database, select, expr)?
            }
            // Window ORDER BY is resolved against the input, before
            // projection aliases become visible. Keep top-level ORDER BY
            // and HAVING conservative when a name is shadowed.
            None if !resolve_aliases => match &item.expr {
                Expr::Identifier(name) => bind_column(
                    db,
                    default_database,
                    select,
                    std::slice::from_ref(name),
                    false,
                )?,
                other => render_expr(db, default_database, select, other)?,
            },
            _ => render_expr(db, default_database, select, &item.expr)?,
        };
        if !item.asc {
            s.push_str(" desc");
        }
        parts.push(s);
    }
    Ok(parts.join(","))
}

fn render_limit(select: &Select, out: &mut String) -> Result<(), ()> {
    if [&select.limit, &select.offset]
        .iter()
        .any(|v| matches!(v, Some(value) if !matches!(value, LimitValue::Rows(_))))
    {
        return Err(());
    }
    if let Some(LimitValue::Rows(n)) = &select.limit {
        if let Some(LimitValue::Rows(off)) = &select.offset {
            out.push_str(&format!(" limit {},{}", off, n));
        } else {
            out.push_str(&format!(" limit {}", n));
        }
    }
    Ok(())
}

/// Bind column presentation to its relation without changing the stored query.
fn render_column(
    db: &Database,
    database: &str,
    select: &Select,
    parts: &[String],
) -> Result<String, ()> {
    bind_column(db, database, select, parts, true)
}

fn bind_column(
    db: &Database,
    database: &str,
    select: &Select,
    parts: &[String],
    aliases_visible: bool,
) -> Result<String, ()> {
    let column = parts.last().ok_or(())?;
    let shadowed = aliases_visible
        && parts.len() == 1
        && select.projection.iter().any(|item| {
            let SelectItem::Expr {
                expr,
                alias: Some(alias),
            } = item
            else {
                return false;
            };
            alias.eq_ignore_ascii_case(column)
                && !match expr {
                    Expr::Identifier(name) => name.eq_ignore_ascii_case(column),
                    Expr::CompoundIdentifier(names) => names
                        .last()
                        .is_some_and(|name| name.eq_ignore_ascii_case(column)),
                    _ => false,
                }
        });

    if select.derived.is_some() {
        let alias = select.from[0].alias.as_deref().ok_or(())?;
        if parts.len() == 1 {
            let inner = select
                .derived
                .as_ref()
                .and_then(|d| d.as_select())
                .ok_or(())?;
            let exposes = inner.projection.iter().any(|p| match p {
                SelectItem::Expr { alias: Some(a), .. } => a.eq_ignore_ascii_case(column),
                SelectItem::Expr {
                    expr: Expr::Identifier(n),
                    ..
                } => n.eq_ignore_ascii_case(column),
                SelectItem::Expr {
                    expr: Expr::CompoundIdentifier(p),
                    ..
                } => p.last().is_some_and(|n| n.eq_ignore_ascii_case(column)),
                _ => false,
            });
            if !exposes || shadowed {
                return Err(());
            }
        } else if parts.len() != 2 || !parts[0].eq_ignore_ascii_case(alias) {
            return Err(());
        }
        return Ok(format!("{}.{}", q(alias), q(column)));
    }
    if parts.len() == 3 {
        return Ok(parts.iter().map(|p| q(p)).collect::<Vec<_>>().join("."));
    }
    let mut found = None;
    for (visible, base) in scope_relations(db, database, select)? {
        if parts.len() == 2 && !parts[0].eq_ignore_ascii_case(&visible) {
            continue;
        }
        let (schema, table_name) = split_table_name(database, &base);
        let exists = if let Some(view) = db.view_definition(database, &base) {
            view.columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(column))
        } else if let Some(system) =
            crate::engine::information_schema::find_system_table(&schema, &table_name)
        {
            system
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(column))
        } else {
            db.table_required(database, &base)
                .map_err(|_| ())?
                .iter_select_columns()
                .any(|(_, c)| c.name.eq_ignore_ascii_case(column))
        };
        if exists {
            if shadowed || found.is_some() {
                return Err(());
            }
            found = Some(if visible.eq_ignore_ascii_case(&table_name) {
                format!("{}.{}.{}", q(&schema), q(&table_name), q(column))
            } else {
                format!("{}.{}", q(&visible), q(column))
            });
        }
    }
    // A qualified outer reference can retain both original identifiers.
    if parts.len() == 2 && found.is_none() {
        return Ok(format!("{}.{}", q(&parts[0]), q(column)));
    }
    // ORDER BY / HAVING may refer to a projection alias. Correlated and other
    // unresolved references retain the conservative source-text fallback.
    found.or_else(|| (aliases_visible && parts.len() == 1 && select.projection.iter().any(|item| matches!(item, SelectItem::Expr { alias: Some(alias), .. } if alias.eq_ignore_ascii_case(column)))).then(|| q(column))).ok_or(())
}

/// Top-level filters discard UNKNOWN as well as FALSE. Never apply the
/// MySQL "is false" rewrite to NOT IN in a projection where NULL is visible.
fn render_condition(
    db: &Database,
    database: &str,
    select: &Select,
    expr: &Expr,
) -> Result<String, ()> {
    match expr {
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let mut sql = String::new();
            render_select(db, database, subquery, &mut sql, SelectContext::Scalar)?;
            let lhs = render_expr(db, database, select, expr)?;
            Ok(format!(
                "{lhs} in ({sql}){}",
                if *negated { " is false" } else { "" }
            ))
        }
        Expr::Exists {
            subquery,
            negated: true,
        } => {
            let mut sql = String::new();
            render_select(db, database, subquery, &mut sql, SelectContext::Scalar)?;
            Ok(format!("exists({sql}) is false"))
        }
        Expr::Literal(crate::parser::Literal::Int(n)) => Ok(format!("(0 <> {n})")),
        _ => render_expr(db, database, select, expr),
    }
}

/// Render an expression to canonical SQL, refusing constructs that the printer
/// cannot reproduce faithfully (placeholders, internal lowered functions,
/// unsupported subqueries, named windows, …). Returns `Err(())` to trigger fallback.
fn render_expr(
    db: &Database,
    default_database: &str,
    select: &Select,
    expr: &Expr,
) -> Result<String, ()> {
    Ok(match expr {
        Expr::Wildcard => "*".to_string(),
        Expr::Identifier(name) => {
            render_column(db, default_database, select, std::slice::from_ref(name))?
        }
        Expr::CompoundIdentifier(parts) => render_column(db, default_database, select, parts)?,
        Expr::Literal(crate::parser::Literal::Bool(b)) => b.to_string(),
        Expr::Literal(lit) => crate::parser::literal_to_sql_pub(lit),
        Expr::UserVariable(name) => format!("@{name}"),
        Expr::DefaultQualified(parts) => format!(
            "default({})",
            parts
                .iter()
                .map(|part| q(part))
                .collect::<Vec<_>>()
                .join(".")
        ),
        Expr::Default(Some(name)) => format!("default({})", q(name)),
        Expr::Default(None) => "default".to_string(),
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => format!("(not {})", render_expr(db, default_database, select, expr)?),
            UnaryOp::Neg => format!("-({})", render_expr(db, default_database, select, expr)?),
            UnaryOp::BitNot => format!("~({})", render_expr(db, default_database, select, expr)?),
        },
        Expr::Binary {
            left,
            op: BinaryOp::Concat,
            right,
        } => format!(
            "concat({}, {})",
            render_expr(db, default_database, select, left)?,
            render_expr(db, default_database, select, right)?
        ),
        Expr::Binary {
            op: op @ (BinaryOp::And | BinaryOp::Or),
            ..
        } => {
            let mut pending = vec![expr];
            let mut terms = Vec::new();
            while let Some(term) = pending.pop() {
                if let Expr::Binary {
                    left,
                    op: inner,
                    right,
                } = term
                {
                    if inner == op {
                        pending.push(right);
                        pending.push(left);
                        continue;
                    }
                }
                terms.push(render_expr(db, default_database, select, term)?);
            }
            format!(
                "({})",
                terms.join(if *op == BinaryOp::And {
                    " and "
                } else {
                    " or "
                })
            )
        }
        Expr::Binary { left, op, right } => format!(
            "({} {} {})",
            render_expr(db, default_database, select, left)?,
            crate::parser::binary_op_sql_pub(*op),
            render_expr(db, default_database, select, right)?
        ),
        Expr::IsNull(e) => format!(
            "({} is null)",
            render_expr(db, default_database, select, e)?
        ),
        Expr::IsNotNull(e) => format!(
            "({} is not null)",
            render_expr(db, default_database, select, e)?
        ),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let items: Result<Vec<String>, ()> = list
                .iter()
                .map(|expr| render_expr(db, default_database, select, expr))
                .collect();
            format!(
                "({} {}in ({}))",
                render_expr(db, default_database, select, expr)?,
                if *negated { "not " } else { "" },
                items?.join(",")
            )
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => format!(
            "({} {}between {} and {})",
            render_expr(db, default_database, select, expr)?,
            if *negated { "not " } else { "" },
            render_expr(db, default_database, select, low)?,
            render_expr(db, default_database, select, high)?
        ),
        Expr::Like {
            expr,
            pattern,
            negated,
            escape_char,
        } => {
            let mut s = format!(
                "({} {}like {}",
                render_expr(db, default_database, select, expr)?,
                if *negated { "not " } else { "" },
                render_expr(db, default_database, select, pattern)?
            );
            if *escape_char != Some('\\') {
                s.push_str(" escape ");
                s.push_str(&crate::parser::literal_to_sql_pub(
                    &crate::parser::Literal::String(
                        escape_char.map_or_else(String::new, |ch| ch.to_string()),
                    ),
                ));
            }
            s.push(')');
            s
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            let mut s = String::from("(case");
            if let Some(op) = operand {
                s.push(' ');
                s.push_str(&render_expr(db, default_database, select, op)?);
            }
            for (cond, res) in conditions.iter().zip(results.iter()) {
                s.push_str(" when ");
                s.push_str(&render_expr(db, default_database, select, cond)?);
                s.push_str(" then ");
                s.push_str(&render_expr(db, default_database, select, res)?);
            }
            if let Some(e) = else_result {
                s.push_str(" else ");
                s.push_str(&render_expr(db, default_database, select, e)?);
            }
            s.push_str(" end)");
            s
        }
        Expr::Function {
            name,
            args,
            distinct,
        } => {
            // Internal lowered functions (`__match_against`, `__gc_ordered`,
            // `__hidden_first_value`, `__interval`, …) must never be printed —
            // they would not round-trip. Bail to source text.
            if crate::parser::IntrinsicFunction::from_name(name).is_some()
                || (name.eq_ignore_ascii_case("JSON_VALUE") && args.len() > 2)
            {
                return Err(());
            }
            // TRIM is lowered to (input, removal, direction), but SQL uses FROM.
            if name.eq_ignore_ascii_case("TRIM") && args.len() == 3 {
                let Expr::Literal(crate::parser::Literal::String(direction)) = &args[2] else {
                    return Err(());
                };
                if !matches!(direction.as_str(), "BOTH" | "LEADING" | "TRAILING") {
                    return Err(());
                }
                return Ok(format!(
                    "TRIM({direction} {} FROM {})",
                    render_expr(db, default_database, select, &args[1])?,
                    render_expr(db, default_database, select, &args[0])?,
                ));
            }
            if name.eq_ignore_ascii_case("group_concat") {
                return render_group_concat(db, default_database, select, args, *distinct);
            }
            if name.eq_ignore_ascii_case("count")
                && !distinct
                && matches!(args.as_slice(), [Expr::Wildcard])
            {
                return Ok("count(0)".into());
            }
            let rendered: Result<Vec<String>, ()> = args
                .iter()
                .map(|expr| render_expr(db, default_database, select, expr))
                .collect();
            format!(
                "{}({}{})",
                if crate::parser::is_aggregate_function(name)
                    || crate::engine::cbo::function_cost::is_known_builtin_function(name)
                {
                    name.to_ascii_lowercase()
                } else {
                    name.clone()
                },
                if *distinct { "distinct " } else { "" },
                rendered?.join(",")
            )
        }
        Expr::Subquery(select) => {
            let mut sql = String::new();
            render_select(
                db,
                default_database,
                select,
                &mut sql,
                SelectContext::Scalar,
            )?;
            format!("({sql})")
        }
        Expr::Exists { subquery, negated } => {
            let mut sql = String::new();
            render_select(
                db,
                default_database,
                subquery,
                &mut sql,
                SelectContext::Scalar,
            )?;
            if *negated {
                format!("(not exists({sql}))")
            } else {
                format!("exists({sql})")
            }
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let mut sql = String::new();
            render_select(
                db,
                default_database,
                subquery,
                &mut sql,
                SelectContext::Scalar,
            )?;
            let predicate = format!(
                "{} {}in ({sql})",
                render_expr(db, default_database, select, expr)?,
                if *negated { "not " } else { "" }
            );
            format!("({predicate})")
        }
        Expr::WindowFunction { name, args, spec }
            if matches!(
                name.to_ascii_uppercase().as_str(),
                "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "SUM" | "AVG" | "MIN" | "MAX"
            ) && spec.inherits.is_none()
                && !spec.direct_reference
                && crate::parser::IntrinsicFunction::from_name(name).is_none() =>
        {
            let args = args
                .iter()
                .map(|e| render_expr(db, default_database, select, e))
                .collect::<Result<Vec<_>, _>>()?;
            let call = format!("{}({}) OVER ", name.to_ascii_lowercase(), args.join(","));
            if let [w] = select.named_windows.as_slice() {
                if w.partition_by == spec.partition_by
                    && w.order_by == spec.order_by
                    && w.frame == spec.frame
                {
                    return Ok(format!("{call}{}", q(&w.name)));
                }
            }
            let body = render_window(
                db,
                default_database,
                select,
                &spec.partition_by,
                &spec.order_by,
                spec.frame.as_ref(),
            )?;
            format!("{call}({body}) ")
        }
        // Everything else — unsupported windows,
        // quantified comparisons, tuples, placeholders, bound values, group-key
        // refs, grouping — is not faithfully renderable here. Fall back.
        _ => return Err(()),
    })
}

fn render_window(
    db: &Database,
    database: &str,
    select: &Select,
    partition: &[Expr],
    order: &[OrderBy],
    frame: Option<&crate::parser::WindowFrame>,
) -> Result<String, ()> {
    use crate::parser::{
        WindowFrameBound as Bound, WindowFrameExclusion, WindowFrameUnits as Units,
    };
    let mut sql = String::new();
    if !partition.is_empty() {
        let keys = partition
            .iter()
            .map(|e| render_expr(db, database, select, e))
            .collect::<Result<Vec<_>, _>>()?;
        sql.push_str(&format!("PARTITION BY {} ", keys.join(",")));
    }
    if !order.is_empty() {
        sql.push_str(&format!(
            "ORDER BY {} ",
            render_order_by(db, database, select, order, false)?
        ));
    }
    if let Some(frame) = frame {
        if frame.exclusion != WindowFrameExclusion::NoOthers {
            return Err(());
        }
        let units = match frame.units {
            Units::Rows => "ROWS",
            Units::Range => "RANGE",
            Units::Groups => return Err(()),
        };
        let bound = |b: &Bound| -> Result<String, ()> {
            Ok(match b {
                Bound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
                Bound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
                Bound::CurrentRow => "CURRENT ROW".into(),
                Bound::Preceding(n) => {
                    format!("{} PRECEDING", render_expr(db, database, select, n)?)
                }
                Bound::Following(n) => {
                    format!("{} FOLLOWING", render_expr(db, database, select, n)?)
                }
            })
        };
        sql.push_str(&format!(
            "{units} BETWEEN {} AND {}",
            bound(&frame.start)?,
            bound(&frame.end)?
        ));
    }
    Ok(sql)
}

fn render_group_concat(
    db: &Database,
    database: &str,
    select: &Select,
    args: &[Expr],
    distinct: bool,
) -> Result<String, ()> {
    use crate::parser::{Literal, GROUP_CONCAT_ORDERED_FN};
    let render = |e| render_expr(db, database, select, e);
    let sep = match args {
        [_] => "','".into(),
        [_, s @ Expr::Literal(Literal::String(_) | Literal::HexBytes(_))] => render(s)?,
        _ => return Err(()),
    };
    let mut sql = String::from("group_concat(");
    if distinct {
        sql.push_str("distinct ");
    }
    match &args[0] {
        Expr::Function {
            name,
            args,
            distinct: false,
        } if name == GROUP_CONCAT_ORDERED_FN => {
            let (value, pairs) = args.split_first().ok_or(())?;
            if pairs.is_empty() || pairs.len() % 2 != 0 {
                return Err(());
            }
            sql.push_str(&render(value)?);
            sql.push_str(" order by ");
            for (i, pair) in pairs.chunks_exact(2).enumerate() {
                let Expr::Literal(Literal::String(dir)) = &pair[1] else {
                    return Err(());
                };
                if !matches!(dir.as_str(), "ASC" | "DESC") {
                    return Err(());
                }
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str(&format!("{} {dir}", render(&pair[0])?));
            }
        }
        e => sql.push_str(&render(e)?),
    }
    Ok(format!("{sql} separator {sep})"))
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn unresolved_limit_cannot_disappear_from_canonical_view() {
        let crate::parser::Statement::Select(mut select) =
            crate::parser::parse_statement("SELECT 1 LIMIT 5").unwrap()
        else {
            panic!()
        };
        let mut out = String::new();
        select.limit = Some(LimitValue::Placeholder(0));
        assert!(render_limit(&select, &mut out).is_err());
        assert!(out.is_empty());
        select.limit = Some(LimitValue::Rows(5));
        select.offset = Some(LimitValue::Placeholder(0));
        assert!(render_limit(&select, &mut out).is_err());
        assert!(out.is_empty());
    }
}
