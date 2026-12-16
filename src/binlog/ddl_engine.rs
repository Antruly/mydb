//! Preserve the native engine conversion in replayable DDL without rewriting
//! literals, identifiers, column expressions, or stored-program bodies.

use std::borrow::Cow;

use crate::parser::Statement;
use crate::sql_lex::{PreparedSql, SqlLexMode, SqlTokenCursor, SqlTokenKind};
use crate::types::QueryError;

pub(super) fn normalize_engine_aliases(
    sql: &str,
    sql_mode: u64,
) -> Result<Cow<'_, str>, QueryError> {
    // Most logged statements have no engine declaration. In particular this
    // avoids parsing row-transaction BEGIN/COMMIT or unrelated catalog DDL.
    if !sql
        .as_bytes()
        .windows(6)
        .any(|word| word.eq_ignore_ascii_case(b"ENGINE"))
    {
        return Ok(Cow::Borrowed(sql));
    }
    let mode_bits =
        crate::engine::api::parse_temporal_sql_mode_bits(&super::sql_mode_bits_to_str(sql_mode));
    let _mode = crate::parser::ParserSqlModeGuard::activate_effective_session(mode_bits);
    // Atomic CTAS appends this replication marker to its resolved CREATE.
    let parse_sql = sql.strip_suffix(" START TRANSACTION").unwrap_or(sql);
    let statement =
        crate::parser::parse_statement(parse_sql).map_err(|err| err.spec.error(err.to_string()))?;
    let (create, mut column_definition) = match &statement {
        Statement::CreateTable(table) => (true, !table.columns.is_empty()),
        Statement::CreateTableAsSelect { table, .. } => (true, !table.columns.is_empty()),
        Statement::AlterTable(table) if !table.partition_actions.is_empty() => (false, false),
        _ => return Ok(Cow::Borrowed(sql)),
    };

    let mode = SqlLexMode::from_parser_bits(mode_bits);
    let prepared = PreparedSql::new(sql, mode, crate::parser::MYSQL_VERSION_ID)
        .map_err(|err| lex_error(sql, err))?;
    // Executable-comment expansion preserves byte offsets, so replacements
    // can be applied to the original SQL and retain its comment/version gates.
    let mut tokens =
        SqlTokenCursor::new(prepared.effective(), mode, crate::parser::MYSQL_VERSION_ID);
    let mut partition_lists = Vec::new();
    let mut rewritten = String::new();
    let mut copied = 0;
    while let Some(token) = tokens.next().map_err(|err| lex_error(sql, err))? {
        match token.kind {
            SqlTokenKind::Symbol(b'(') => {
                // The first CREATE column list is never a partition list,
                // including when a column is named `partition`.
                let partition_list = if column_definition {
                    column_definition = false;
                    false
                } else {
                    starts_partition_list(tokens.clone())?
                };
                partition_lists.push(partition_list);
            }
            SqlTokenKind::Symbol(b')') => {
                partition_lists.pop();
            }
            SqlTokenKind::Word => {
                let word = tokens.token_text(&token);
                if create
                    && partition_lists.is_empty()
                    && ["AS", "SELECT", "WITH"]
                        .iter()
                        .any(|keyword| word.eq_ignore_ascii_case(keyword))
                {
                    break;
                }
                let option =
                    (create && partition_lists.is_empty()) || partition_lists.last() == Some(&true);
                if !option || !word.eq_ignore_ascii_case("ENGINE") {
                    continue;
                }
                let mut value_tokens = tokens.clone();
                let mut value = value_tokens.next().map_err(|err| lex_error(sql, err))?;
                if value
                    .as_ref()
                    .is_some_and(|v| v.kind == SqlTokenKind::Symbol(b'='))
                {
                    value = value_tokens.next().map_err(|err| lex_error(sql, err))?;
                }
                let Some(value) = value else { continue };
                let alias = match value.kind {
                    SqlTokenKind::Word => value_tokens
                        .token_text(&value)
                        .eq_ignore_ascii_case("MyISAM"),
                    SqlTokenKind::QuotedIdentifier | SqlTokenKind::String => value_tokens
                        .decoded_quoted_text(&value)
                        .is_some_and(|name| name.eq_ignore_ascii_case("MyISAM")),
                    _ => false,
                };
                if alias {
                    rewritten.push_str(&sql[copied..value.span.start]);
                    rewritten.push_str("InnoDB");
                    copied = value.span.end;
                    tokens = value_tokens;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        Ok(Cow::Borrowed(sql))
    } else {
        rewritten.push_str(&sql[copied..]);
        Ok(Cow::Owned(rewritten))
    }
}

fn starts_partition_list(mut tokens: SqlTokenCursor<'_>) -> Result<bool, QueryError> {
    let next = |tokens: &mut SqlTokenCursor<'_>| {
        tokens.next().map_err(|err| {
            crate::error::catalog::ER_PARSE_ERROR
                .error(format!("Cannot normalize DDL engine: {err}"))
        })
    };
    let Some(kind) = next(&mut tokens)? else {
        return Ok(false);
    };
    if kind.kind != SqlTokenKind::Word
        || !["PARTITION", "SUBPARTITION"]
            .iter()
            .any(|word| tokens.token_text(&kind).eq_ignore_ascii_case(word))
    {
        return Ok(false);
    }
    let Some(name) = next(&mut tokens)? else {
        return Ok(false);
    };
    if !matches!(
        name.kind,
        SqlTokenKind::Word | SqlTokenKind::QuotedIdentifier
    ) {
        return Ok(false);
    }
    // A definition starts with a name followed by bounds/options (or the
    // end of a hash partition). Expressions such as `partition IS NULL`
    // must not turn their enclosing parentheses into an option list.
    let Some(tail) = next(&mut tokens)? else {
        return Ok(false);
    };
    Ok(match tail.kind {
        SqlTokenKind::Symbol(b'(' | b')' | b',') => true,
        SqlTokenKind::Word => [
            "VALUES",
            "ENGINE",
            "STORAGE",
            "COMMENT",
            "TABLESPACE",
            "DATA",
            "INDEX",
            "MAX_ROWS",
            "MIN_ROWS",
            "NODEGROUP",
        ]
        .iter()
        .any(|word| tokens.token_text(&tail).eq_ignore_ascii_case(word)),
        _ => false,
    })
}

fn lex_error(sql: &str, err: crate::sql_lex::SqlLexError) -> QueryError {
    let err = crate::parser::ParseError::from_lex(sql, err);
    err.spec.error(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_conversion_rewrites_only_ddl_storage_declarations() {
        for (input, expected) in [
            (
                "CREATE TABLE t(id INT) ENGINE=mYiSaM",
                "CREATE TABLE t(id INT) ENGINE=InnoDB",
            ),
            (
                "CREATE TABLE t(id INT) ENGINE MyISAM",
                "CREATE TABLE t(id INT) ENGINE InnoDB",
            ),
            (
                "CREATE TABLE t(id INT) ENGINE=`MyISAM`",
                "CREATE TABLE t(id INT) ENGINE=InnoDB",
            ),
            (
                "CREATE TABLE t(id INT) PARTITION BY HASH(id) (PARTITION p0 ENGINE='My\\ISAM')",
                "CREATE TABLE t(id INT) PARTITION BY HASH(id) (PARTITION p0 ENGINE=InnoDB)",
            ),
            (
                "CREATE TABLE t(id INT) /*!50100 ENGINE=MyISAM */",
                "CREATE TABLE t(id INT) /*!50100 ENGINE=InnoDB */",
            ),
            (
                "CREATE TABLE t(id INT) ENGINE=MyISAM START TRANSACTION",
                "CREATE TABLE t(id INT) ENGINE=InnoDB START TRANSACTION",
            ),
            (
                "CREATE TABLE t ENGINE=MyISAM AS SELECT 'ENGINE=MyISAM' AS value",
                "CREATE TABLE t ENGINE=InnoDB AS SELECT 'ENGINE=MyISAM' AS value",
            ),
        ] {
            let actual =
                normalize_engine_aliases(input, super::super::DEFAULT_SQL_MODE_BITS).unwrap();
            assert_eq!(actual, expected, "{input}");
        }
        for sql in [
            "CREATE TABLE t(id INT) ENGINE='MyISAM'",
            "CREATE TABLE t(id INT) ENGINE=\"MyISAM\"",
        ] {
            assert_eq!(
                normalize_engine_aliases(sql, super::super::DEFAULT_SQL_MODE_BITS)
                    .unwrap_err()
                    .code(),
                1064
            );
        }
        for sql in [
            "CREATE TABLE t(engine INT, myisam INT, CHECK(engine=myisam)) ENGINE=InnoDB COMMENT='ENGINE=MyISAM'",
            "CREATE TABLE `engine=myisam`(id INT) ENGINE=InnoDB /* ENGINE=MyISAM */",
            "CREATE TABLE t(id INT) ENGINE=InnoDB /*!99999 ENGINE=MyISAM */",
            "CREATE VIEW v AS SELECT engine=MyISAM FROM t",
            "CREATE PROCEDURE p() CREATE TABLE t(id INT) ENGINE=MyISAM",
            "ALTER TABLE t ADD COLUMN v VARCHAR(30) DEFAULT 'ENGINE=MyISAM'",
        ] {
            assert_eq!(normalize_engine_aliases(sql, super::super::DEFAULT_SQL_MODE_BITS).unwrap(), sql);
        }
    }

    #[test]
    fn engine_conversion_covers_partition_and_subpartition_options() {
        for sql in [
            "CREATE TABLE t(id INT) ENGINE=MyISAM PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN (10) ENGINE='MyISAM', PARTITION p1 VALUES LESS THAN MAXVALUE STORAGE ENGINE=MYISAM)",
            "CREATE TABLE t(id INT) PARTITION BY RANGE(id) SUBPARTITION BY HASH(id) (PARTITION p0 VALUES LESS THAN MAXVALUE (SUBPARTITION s0 ENGINE=MyISAM, SUBPARTITION s1 ENGINE=MyISAM))",
            "ALTER TABLE t ADD PARTITION (PARTITION p1 VALUES LESS THAN (20) ENGINE=MyISAM)",
            "ALTER TABLE t REORGANIZE PARTITION p0 INTO (PARTITION p1 VALUES LESS THAN (20) ENGINE=MyISAM, PARTITION p2 VALUES LESS THAN MAXVALUE ENGINE=MyISAM)",
            "ALTER TABLE t PARTITION BY HASH(id) (PARTITION p0 ENGINE=MyISAM, PARTITION p1 ENGINE=MyISAM)",
            "ALTER TABLE t ADD COLUMN engine INT, ADD CHECK(engine=myisam), ADD PARTITION (PARTITION p1 VALUES LESS THAN MAXVALUE ENGINE=MyISAM)",
        ] {
            let output = normalize_engine_aliases(sql, super::super::DEFAULT_SQL_MODE_BITS).unwrap();
            assert!(output.contains("ENGINE=InnoDB"), "{output}");
            assert!(!output.contains("ENGINE=MyISAM") && !output.contains("ENGINE='MyISAM'") && !output.contains("ENGINE=MYISAM"), "{output}");
            assert_eq!(output.contains("CHECK(engine=myisam)"), sql.contains("CHECK(engine=myisam)"));
        }
    }

    #[test]
    fn engine_conversion_uses_the_binlog_sql_mode_for_quotes_and_escapes() {
        let sql = "CREATE TABLE t(id INT) PARTITION BY HASH(id) (PARTITION p0 ENGINE=\"mYiSaM\" COMMENT='ENGINE=MyISAM')";
        for modes in [
            "",
            "ANSI_QUOTES",
            "NO_BACKSLASH_ESCAPES",
            "ANSI_QUOTES,NO_BACKSLASH_ESCAPES",
        ] {
            let output =
                normalize_engine_aliases(sql, super::super::sql_mode_str_to_bits(modes)).unwrap();
            assert_eq!(
                output, "CREATE TABLE t(id INT) PARTITION BY HASH(id) (PARTITION p0 ENGINE=InnoDB COMMENT='ENGINE=MyISAM')",
                "{modes}"
            );
        }
        let sql = "CREATE TABLE t(id INT) PARTITION BY HASH(id) (PARTITION p0 ENGINE='My\\ISAM')";
        assert_eq!(
            normalize_engine_aliases(
                sql,
                super::super::sql_mode_str_to_bits("NO_BACKSLASH_ESCAPES")
            )
            .unwrap(),
            sql
        );
    }
}
