//! Bind static stored-program LIMIT slots without extending the persisted AST.
//! Only the routine compiler may turn these names into internal markers.
use super::*;
use crate::parser::{LimitValue, Statement};
use crate::sql_lex::{SqlLexMode, SqlTokenCursor, SqlTokenKind};

pub(super) fn parse(sql: &str) -> Result<(Statement, Vec<String>), QueryError> {
    let parsed = parse_statement(sql);
    if !matches!(&parsed, Ok(Statement::Unsupported { .. }) | Err(_)) {
        return parsed
            .map(|s| (s, Vec::new()))
            .map_err(|e| e.spec.error(e.message));
    }
    // Keep the normal parser's diagnostics unless a named LIMIT actually
    // occurs. Quoted strings and comments never participate in the rewrite.
    let mode = SqlLexMode::from_parser_bits(crate::parser::current_parser_sql_mode_bits());
    let mut tokens = SqlTokenCursor::new(sql, mode, crate::parser::MYSQL_VERSION_ID);
    let mut names = Vec::new();
    let mut rewritten = String::new();
    let mut last = 0;
    let mut operand = false;
    let mut separator = false;
    while let Ok(Some(token)) = tokens.next() {
        let text = tokens.token_text(&token);
        if token.kind == SqlTokenKind::Placeholder {
            return Err(error(
                crate::error::catalog::ER_PARSE_ERROR,
                "parameter markers are only allowed in dynamically prepared routine SQL",
            ));
        }
        if operand {
            operand = false;
            separator = true;
            let name = match token.kind {
                SqlTokenKind::Word if !text.eq_ignore_ascii_case("NULL") => Some(text.to_string()),
                SqlTokenKind::QuotedIdentifier => tokens.decoded_quoted_text(&token),
                _ => None,
            };
            if let Some(name) = name {
                names.push(normalize_local(&name));
                rewritten.push_str(&sql[last..token.span.start]);
                rewritten.push('?');
                last = token.span.end;
            }
        } else {
            operand = (token.kind == SqlTokenKind::Word && text.eq_ignore_ascii_case("LIMIT"))
                || (separator && (text == "," || text.eq_ignore_ascii_case("OFFSET")));
            separator = false;
        }
    }
    let parsed = if names.is_empty() {
        parsed
    } else {
        rewritten.push_str(&sql[last..]);
        parse_statement(&rewritten)
    };
    parsed
        .map(|statement| (statement, names))
        .map_err(|e| e.spec.error(e.message))
}

pub(super) fn validate(names: &[String], scope: &BTreeMap<String, bool>) -> Result<(), QueryError> {
    for name in names {
        match scope.get(name) {
            Some(true) => (),
            Some(false) => {
                return Err(error(
                    crate::error::catalog::ER_PARSE_ERROR,
                    format!("The variable '{name}' has a non-integer based type"),
                ))
            }
            None => {
                return Err(error(
                    crate::error::catalog::ER_SP_UNDECLARED_VAR,
                    format!("Undeclared variable: {name}"),
                ))
            }
        }
    }
    Ok(())
}

pub(super) fn bind(
    statement: &mut Statement,
    names: &[String],
    locals: &RoutineLocals,
) -> Result<(), QueryError> {
    struct Bind<'a> {
        names: &'a [String],
        locals: &'a RoutineLocals,
        result: Result<(), QueryError>,
    }
    impl crate::parser::visit::AstVisitorMut for Bind<'_> {
        fn enter_limit(&mut self, limit: &mut LimitValue) {
            let (LimitValue::Placeholder(index) | LimitValue::OffsetCommaPlaceholder(index)) =
                limit
            else {
                return;
            };
            let value = self.names.get(*index).and_then(|key| self.locals.get(key));
            // MySQL reads a stored integer slot as an unsigned row count.
            let count = match value {
                Some(Value::Null) => 0,
                Some(Value::Int(n)) => *n as u64,
                Some(Value::UInt(n)) => *n,
                _ => {
                    self.result = Err(error(
                        crate::error::catalog::ER_WRONG_ARGUMENTS,
                        "Invalid routine LIMIT/OFFSET value",
                    ));
                    return;
                }
            };
            *limit = LimitValue::Rows(usize::try_from(count).unwrap_or(usize::MAX));
        }
    }
    let mut binder = Bind {
        names,
        locals,
        result: Ok(()),
    };
    crate::parser::visit::visit_statement_mut(&mut binder, statement);
    binder.result
}
