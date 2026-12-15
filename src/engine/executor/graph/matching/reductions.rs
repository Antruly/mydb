//! Scalar reductions retain exact integer sums until a float participates.
//! Each group keeps one constant-size accumulator per reduction plus the
//! retained string, if any, for MIN/MAX.
use super::*;
use crate::graph::Reduction;

#[derive(Default)]
pub(super) struct Accumulator {
    count: u64,
    integer: i128,
    float: Option<f64>,
    extremum: Json,
}

impl Accumulator {
    pub(super) fn add(
        &mut self,
        kind: Reduction,
        value: Json,
        store: &mut GraphStore<'_>,
    ) -> Result<(), QueryError> {
        if value.is_null() {
            return Ok(());
        }
        check_scalar(Some(&value))?;
        match kind {
            Reduction::Min | Reduction::Max => {
                let replace = self.count == 0
                    || values::compare(&value, &self.extremum)
                        .ok_or_else(|| invalid("GQL MIN/MAX require comparable scalar values"))?
                        == if kind == Reduction::Max {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        };
                if replace {
                    store.charge(json_size(&value).saturating_sub(json_size(&self.extremum)))?;
                    self.extremum = value;
                }
            }
            Reduction::Sum | Reduction::Avg => {
                let number = value
                    .as_f64()
                    .ok_or_else(|| invalid("GQL SUM/AVG require numeric values"))?;
                let exact = value
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| value.as_u64().map(i128::from));
                if let (None, Some(n)) = (self.float, exact) {
                    self.integer = self
                        .integer
                        .checked_add(n)
                        .ok_or_else(|| invalid("GQL integer sum overflow"))?;
                } else {
                    let sum = self.float.unwrap_or(self.integer as f64) + number;
                    if !sum.is_finite() {
                        return Err(invalid("GQL floating-point sum overflow"));
                    }
                    self.float = Some(sum);
                }
            }
        }
        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(self, kind: Reduction) -> Result<Json, QueryError> {
        if self.count == 0 {
            return Ok(Json::Null);
        }
        match kind {
            Reduction::Max | Reduction::Min => Ok(self.extremum),
            Reduction::Avg => Ok(Json::from(
                self.float.unwrap_or(self.integer as f64) / self.count as f64,
            )),
            Reduction::Sum => {
                if let Some(sum) = self.float {
                    Ok(Json::from(sum))
                } else {
                    i64::try_from(self.integer)
                        .map(Json::from)
                        .or_else(|_| u64::try_from(self.integer).map(Json::from))
                        .map_err(|_| invalid("GQL integer sum overflow"))
                }
            }
        }
    }
}
