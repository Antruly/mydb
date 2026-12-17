//! Opt-in statement-level, connection-local elapsed time profiles. Values
//! come from the completion clock. There is no OS or per-stage breakdown.
use crate::engine::executor::mem_budget::ControlledMemoryCharge;
use crate::types::{QueryError, Value};
use parking_lot::Mutex;
use std::{collections::VecDeque, sync::Arc, time::Duration};
#[derive(Clone)]
pub(crate) struct Profile {
    pub enabled: bool,
    pub limit: usize,
    history: Option<Arc<Mutex<History>>>,
}
impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Profile")
            .field("enabled", &self.enabled)
            .field("limit", &self.limit)
            .finish()
    }
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            enabled: false,
            limit: 15,
            history: None,
        }
    }
}
#[derive(Default)]
struct History {
    next: u32,
    rows: VecDeque<Entry>,
}
struct Entry {
    id: u32,
    state: &'static str,
    text: String,
    elapsed: Duration,
    _charge: ControlledMemoryCharge,
}
impl Entry {
    fn duration(&self) -> Value {
        Value::Decimal(format!(
            "{}.{:06}",
            self.elapsed.as_secs(),
            self.elapsed.subsec_micros()
        ))
    }
    fn state(&self) -> Value {
        Value::String(crate::util::text::char_prefix(self.state, 30).to_owned())
    }
}
impl Profile {
    pub fn enable(&mut self, on: bool) {
        self.enabled = on;
        if on && self.history.is_none() {
            self.history = Some(Default::default());
        }
    }
    pub fn resize(&mut self, limit: usize) {
        self.limit = limit.min(100);
        if let Some(h) = &self.history {
            let mut history = h.lock();
            while history.rows.len() > self.limit {
                history.rows.pop_front();
            }
        }
    }
    pub fn record(&self, state: &'static str, text: &str, elapsed: Duration) {
        let Some(h) = &self.history else {
            return;
        };
        if !self.enabled
            || self.limit == 0
            || matches!(
                state,
                "statement/sql/show_profiles" | "statement/sql/show_profile"
            )
        {
            return;
        }
        let query = crate::util::text::char_prefix(text, 1024);
        let mut history = h.lock();
        let charge = if history.rows.len() >= self.limit {
            history.rows.pop_front().unwrap()._charge
        } else {
            let Some(c) =
                ControlledMemoryCharge::try_observation(4096 + 2 * std::mem::size_of::<Entry>())
            else {
                return;
            };
            c
        };
        if history.next >= i32::MAX as u32 {
            history.next = 0;
            history.rows.clear();
        }
        history.next += 1;
        let id = history.next;
        history.rows.push_back(Entry {
            id,
            state,
            text: query.to_owned(),
            elapsed,
            _charge: charge,
        });
    }
    pub fn rows(&self) -> Vec<Vec<Value>> {
        let Some(h) = &self.history else {
            return vec![];
        };
        h.lock()
            .rows
            .iter()
            .map(|r| {
                let mut row = vec![
                    Value::UInt(r.id.into()),
                    Value::UInt(1),
                    r.state(),
                    r.duration(),
                ];
                row.resize(18, Value::Null);
                row
            })
            .collect()
    }
    pub fn validate(&self, sql: &str, list: bool) -> Result<(), QueryError> {
        if !self.enabled {
            return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                .error("Enable session profiling before SHOW PROFILE or SHOW PROFILES"));
        }
        if !list
            && crate::parser::profile_request(sql)
                .map_err(|e| e.spec.error(e.message))?
                .extended
        {
            return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                .error("Only statement-level elapsed time is available"));
        }
        Ok(())
    }
    pub fn show(&self, sql: &str, list: bool) -> Result<Vec<Vec<Value>>, QueryError> {
        self.validate(sql, list)?;
        if list {
            let Some(h) = &self.history else {
                return Ok(vec![]);
            };
            return Ok(h
                .lock()
                .rows
                .iter()
                .map(|r| {
                    vec![
                        Value::UInt(r.id.into()),
                        r.duration(),
                        Value::String(r.text.clone()),
                    ]
                })
                .collect());
        }
        let request = crate::parser::profile_request(sql).map_err(|e| e.spec.error(e.message))?;
        if request.limit == Some(0) || request.offset > 0 {
            return Ok(vec![]);
        }
        let Some(h) = &self.history else {
            return Ok(vec![]);
        };
        let guard = h.lock();
        let target = match request.query {
            Some(n) if n != 0 => guard.rows.iter().find(|r| u64::from(r.id) == n),
            _ => guard.rows.back(),
        };
        Ok(target
            .into_iter()
            .map(|r| vec![r.state(), r.duration()])
            .collect())
    }
}
