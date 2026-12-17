//! Draft 4 compares numbers by equality and order except for multipleOf.
//! serde cannot carry exact integers above u64. Embed the finite set of
//! large numbers in both inputs in an exactly representable integer range.
//! This leaves all practical length/count bounds and small numbers intact.
use super::{compare_nodes, has_wide_integer, JsonType, JsonbRef};
use crate::types::{QueryError, Value};
use serde_json::Value as Json;

fn contains_decimal(node: JsonbRef<'_>) -> bool {
    match node.json_type() {
        JsonType::Decimal => large(node),
        JsonType::Array => node.array_iter().any(contains_decimal),
        JsonType::Object => node.object_iter().any(|(_, n)| contains_decimal(n)),
        _ => false,
    }
}
pub(crate) fn needs_exact(value: &Value) -> bool {
    match value {
        Value::Json(b) if b.len() >= 16 => JsonbRef::new(b).is_ok_and(contains_decimal),
        Value::String(t) => has_wide_integer(t),
        Value::SmallString(t) => std::str::from_utf8(t).is_ok_and(has_wide_integer),
        _ => false,
    }
}
const BASE: i64 = 1 << 52;
fn large(node: JsonbRef<'_>) -> bool {
    node.as_f64().is_some_and(|v| v.abs() >= BASE as f64)
}

fn collect<'a>(
    node: JsonbRef<'a>,
    schema: bool,
    ranks: &mut Vec<JsonbRef<'a>>,
    charge: &mut crate::engine::executor::mem_budget::ScopedCharge,
) -> Result<(), QueryError> {
    if node.is_array() {
        for child in node.array_iter() {
            collect(child, schema, ranks, charge)?;
        }
    } else if node.is_object() {
        for (key, child) in node.object_iter() {
            if schema && key == "multipleOf" && child.is_number() {
                return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                    .error("JSON Schema multipleOf with high precision numbers is unsupported"));
            }
            collect(child, schema, ranks, charge)?;
        }
    } else if large(node) {
        if node.json_type() == JsonType::Decimal
            && node.number_text().is_some_and(|s| {
                s.split_once('.')
                    .is_some_and(|(_, f)| !f.trim_end_matches('0').is_empty())
            })
        {
            return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                .error("JSON Schema cannot represent a large fractional DECIMAL exactly"));
        }
        if ranks.len() == ranks.capacity() {
            let n = ranks.len().max(8);
            charge.add_non_spillable(n * std::mem::size_of::<JsonbRef>())?;
            ranks.reserve_exact(n);
        }
        ranks.push(node);
    }
    Ok(())
}

fn convert(node: JsonbRef<'_>, ranks: &[JsonbRef<'_>]) -> Result<Json, QueryError> {
    if node.is_array() {
        return node
            .array_iter()
            .map(|n| convert(n, ranks))
            .collect::<Result<Vec<_>, _>>()
            .map(Json::Array);
    }
    if node.is_object() {
        return node
            .object_iter()
            .map(|(k, n)| Ok((k.to_owned(), convert(n, ranks)?)))
            .collect::<Result<_, _>>()
            .map(Json::Object);
    }
    if large(node) {
        let rank = ranks
            .binary_search_by(|v| compare_nodes(*v, node))
            .expect("collected number");
        let value = if node.as_f64().unwrap() < 0.0 {
            -BASE - (ranks.len() - rank) as i64
        } else {
            BASE + rank as i64
        };
        return Ok(if node.json_type() == JsonType::Double {
            Json::from(value as f64)
        } else {
            Json::from(value)
        });
    }
    node.to_serde()
}
pub(crate) fn project(schema: &[u8], document: &[u8]) -> Result<(Json, Json), QueryError> {
    let a = JsonbRef::new(schema)?;
    let b = JsonbRef::new(document)?;
    a.validate()?;
    b.validate()?;
    let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
    let mut ranks = vec![];
    collect(a, true, &mut ranks, &mut charge)?;
    collect(b, false, &mut ranks, &mut charge)?;
    ranks.sort_unstable_by(|a, b| compare_nodes(*a, *b));
    ranks.dedup_by(|a, b| compare_nodes(*a, *b).is_eq());
    Ok((convert(a, &ranks)?, convert(b, &ranks)?))
}
