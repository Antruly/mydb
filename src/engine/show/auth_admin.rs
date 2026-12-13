//! Read-only, bounded authorization reports. Only direct grants are rendered
//! for each principal. Account definitions never include credential material.
use super::{col, quoted_identifier, render_bucket, ScopeBucket};
use crate::engine::api::{
    QueryResponse, ResultCursor, ResultSet, SessionContext, StreamingResultSet,
};
use crate::engine::auth::{self, account_id, AccountKey, AuthCatalog, PrivilegeScope};
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::parser::{AccountIdent, WbAuthShow};
use crate::storage::Database;
use crate::types::{Column, ColumnType, QueryError, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_DEPTH: usize = 64;
const MAX_PRINCIPALS: usize = 4096;
const MAX_ROWS: usize = 65536;
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn columns(kind: &WbAuthShow) -> Vec<Column> {
    let names: &[&str] = match kind {
        WbAuthShow::Status => &["Variable_name", "Value"],
        WbAuthShow::Sources => &["Kind", "Principal", "Role_path", "Statement"],
        WbAuthShow::Export(_) => &["Phase", "Principal", "Statement"],
    };
    names
        .iter()
        .map(|n| col(n, ColumnType::VarString))
        .collect()
}

fn limit() -> QueryError {
    crate::error::catalog::ER_TOO_BIG_SELECT
        .error("SHOW WB AUTH exceeds its graph, row or memory limit")
}

#[derive(Debug)]
struct Cursor {
    rows: std::vec::IntoIter<Vec<Value>>,
    _charge: ScopedCharge,
}
impl ResultCursor for Cursor {
    fn next_row(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        crate::engine::cancel::check_cancelled()?;
        Ok(self.rows.next())
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Phase {
    Identity,
    Grant,
    Restriction,
    Membership,
    Default,
}
impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Identity => "IDENTITY",
            Self::Grant => "GRANT",
            Self::Restriction => "RESTRICTION",
            Self::Membership => "MEMBERSHIP",
            Self::Default => "DEFAULT",
        }
    }
}

struct Report {
    export: bool,
    charge: ScopedCharge,
    rows: Vec<(Phase, String, String, String)>,
    paths: BTreeMap<AccountKey, String>,
    queue: VecDeque<(AccountKey, usize)>,
}
impl Report {
    fn reserve(&mut self, bytes: usize) -> Result<(), QueryError> {
        crate::engine::cancel::check_cancelled()?;
        if self.charge.charged().saturating_add(bytes) > MAX_BYTES {
            return Err(limit());
        }
        self.charge.add(bytes)
    }

    fn enqueue(
        &mut self,
        key: &AccountKey,
        parent: Option<&AccountKey>,
        depth: usize,
    ) -> Result<(), QueryError> {
        if self.paths.contains_key(key) {
            return Ok(());
        }
        if depth > MAX_DEPTH || self.paths.len() >= MAX_PRINCIPALS {
            return Err(limit());
        }
        let path = if self.export {
            String::new()
        } else if let Some(p) = parent {
            format!("{} -> {}", self.paths[p], key.role_sql_name())
        } else {
            key.role_sql_name()
        };
        self.reserve(512 + 2 * (key.user.len() + key.host.len()) + path.len())?;
        self.paths.insert(key.clone(), path);
        self.queue.push_back((key.clone(), depth));
        Ok(())
    }

    fn push(
        &mut self,
        phase: Phase,
        key: &AccountKey,
        statement: String,
    ) -> Result<(), QueryError> {
        if self.rows.len() >= MAX_ROWS {
            return Err(limit());
        }
        let name = key.role_sql_name();
        self.reserve(512 + name.len() + self.paths[key].len() + statement.capacity())?;
        self.rows
            .push((phase, name, self.paths[key].clone(), statement));
        Ok(())
    }

    fn render_principal(
        &mut self,
        auth: &AuthCatalog,
        ai: &crate::engine::ai::AiCatalog,
        key: &AccountKey,
    ) -> Result<(), QueryError> {
        let account = auth.accounts.get(&account_id(key)).ok_or_else(|| {
            crate::error::catalog::ER_UNKNOWN_AUTHID
                .error(format!("Unknown authorization ID {}", key.display()))
        })?;
        let name = key.role_sql_name();
        if self.export {
            let sql = if account.is_role {
                format!("CREATE ROLE {name}")
            } else {
                format!("CREATE USER {name} ACCOUNT LOCK")
            };
            self.push(Phase::Identity, key, sql)?;
        }
        let mut buckets = BTreeMap::new();
        for grant in auth.grants_for(key) {
            if matches!(grant.scope, PrivilegeScope::Proxy { .. }) {
                return Err(crate::mysql::errors::unsupported(
                    "SHOW WB AUTH cannot replay a proxy assignment",
                ));
            }
            self.reserve(512 + auth::scope_name(&grant.scope).len() * 3)?;
            if let Some(id) = grant.model_id() {
                let (schema, model) = ai
                    .models
                    .iter()
                    .find(|(_, m)| m.id == id)
                    .and_then(|(n, _)| n.rsplit_once('.'))
                    .ok_or_else(|| {
                        crate::engine::ai::error(
                            "ER_AI_MODEL_NOT_FOUND",
                            "Cannot resolve model in authorization report",
                        )
                    })?;
                let option = if grant.grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                self.push(
                    Phase::Grant,
                    key,
                    format!(
                        "GRANT AI_USE ON AI MODEL {}.{} TO {name}{option}",
                        quoted_identifier(schema),
                        quoted_identifier(model)
                    ),
                )?;
            } else {
                ScopeBucket::insert(&mut buckets, grant);
            }
        }
        let mut dynamic = BTreeSet::new();
        let at = self.rows.len();
        for (scope, bucket) in buckets {
            for sql in render_bucket(&scope, &bucket, key, &mut dynamic) {
                self.push(Phase::Grant, key, sql)?;
            }
        }
        if !self.export && at == self.rows.len() && dynamic.is_empty() {
            self.push(Phase::Grant, key, format!("GRANT USAGE ON *.* TO {name}"))?;
        }
        for r in auth.restrictions_for(key) {
            self.push(
                Phase::Restriction,
                key,
                format!(
                    "REVOKE {} ON {}.* FROM {name}",
                    r.privilege.sql_name(),
                    quoted_identifier(&r.database)
                ),
            )?;
        }
        if self.export {
            let defaults = auth.active_default_roles(key);
            if !defaults.is_empty() {
                let direct = auth.roles_granted_directly(key);
                if !defaults.is_subset(&direct) {
                    return Err(crate::mysql::errors::unsupported("SHOW WB AUTH cannot export an implicit default role without a direct membership"));
                }
                let names = defaults
                    .iter()
                    .map(AccountKey::role_sql_name)
                    .collect::<Vec<_>>()
                    .join(", ");
                self.push(
                    Phase::Default,
                    key,
                    format!("SET DEFAULT ROLE {names} TO {name}"),
                )?;
            }
        }
        Ok(())
    }

    fn finish(mut self, columns: Vec<Column>) -> Result<QueryResponse, QueryError> {
        self.rows.sort_unstable();
        let export = self.export;
        let rows: Vec<_> = self
            .rows
            .into_iter()
            .map(|(phase, principal, path, sql)| {
                let mut row = vec![Value::String(phase.name().into()), Value::String(principal)];
                if !export {
                    row.push(Value::String(path));
                }
                row.push(Value::String(sql));
                row
            })
            .collect();
        Ok(QueryResponse::StreamingResultSet(StreamingResultSet {
            columns,
            found_rows: Some(rows.len() as u64),
            cursor: Box::new(Cursor {
                rows: rows.into_iter(),
                _charge: self.charge,
            }),
        }))
    }
}

fn status(auth: &AuthCatalog) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut put = |name: &str, value: String| {
        rows.push(vec![Value::String(name.into()), Value::String(value)])
    };
    put("default_auth_plugin", auth::default_auth_plugin());
    put("authentication_factors", "1".into());
    put("password_dictionary", "UNSUPPORTED".into());
    put(
        "password_policy_configured",
        crate::engine::password_policy::policy_str().into(),
    );
    put(
        "password_policy_effective",
        if !auth.password_validation_component {
            "OFF"
        } else if crate::engine::password_policy::policy() == 0 {
            "LOW"
        } else {
            "MEDIUM"
        }
        .into(),
    );
    put("catalog_epoch", auth.epoch.to_string());
    put("accounts", auth.accounts.len().to_string());
    put("grants", auth.grants.len().to_string());
    put("role_edges", auth.role_edges.len().to_string());
    put("default_roles", auth.default_roles.len().to_string());
    put("restrictions", auth.restrictions.len().to_string());
    auth::stats::visit(|name, value| put(&name, value.to_string()));
    rows
}

pub(crate) fn execute(
    db: &Database,
    session: &SessionContext,
    kind: &WbAuthShow,
) -> Result<QueryResponse, QueryError> {
    let auth = db.auth_catalog();
    let columns = columns(kind);
    if matches!(kind, WbAuthShow::Status) {
        return Ok(QueryResponse::ResultSet(ResultSet {
            columns,
            rows: status(&auth),
        }));
    }
    let mut report = Report {
        export: matches!(kind, WbAuthShow::Export(_)),
        charge: ScopedCharge::new(0),
        rows: Vec::new(),
        paths: BTreeMap::new(),
        queue: VecDeque::new(),
    };
    if let WbAuthShow::Export(targets) = kind {
        for AccountIdent { user, host } in targets {
            report.enqueue(&AccountKey::new(user, host), None, 0)?;
        }
    } else {
        report.enqueue(&session.authenticated_as, None, 0)?;
    }
    let ai = db.ai_catalog()?;
    while let Some((key, depth)) = report.queue.pop_front() {
        report.render_principal(&auth, &ai, &key)?;
        if !report.export && depth == 0 {
            let applicable = auth.applicable_roles(&key);
            for role in session.active_roles.intersection(&applicable) {
                report.enqueue(role, Some(&key), 1)?;
            }
            continue;
        }
        // Visiting each principal once retains one shortest path per source
        // while export still emits every direct edge of a diamond.
        let mut parents = BTreeMap::new();
        for edge in auth.role_edges_for(&key) {
            report.reserve(192 + edge.from_role.user.len() + edge.from_role.host.len())?;
            parents.insert(&edge.from_role, edge.admin_option);
        }
        for (parent, admin) in parents {
            report.enqueue(parent, Some(&key), depth + 1)?;
            if report.export {
                let option = if admin { " WITH ADMIN OPTION" } else { "" };
                report.push(
                    Phase::Membership,
                    &key,
                    format!(
                        "GRANT {} TO {}{option}",
                        parent.role_sql_name(),
                        key.role_sql_name()
                    ),
                )?;
            }
        }
    }
    report.finish(columns)
}
