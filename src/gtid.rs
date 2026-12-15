//! Shared GTID interval operations for the source and replica.
//! Input validation remains the responsibility of each protocol boundary.

use std::collections::BTreeMap;

// SID blocks transmit the exclusive upper bound as a signed 64-bit value.
pub(crate) const MAX_GNO: u64 = i64::MAX as u64 - 1;

/// A normalized set reused across a dump connection or a history scan.
#[derive(Debug, Default)]
pub(crate) struct GtidSet(BTreeMap<String, Vec<(u64, u64)>>);

impl GtidSet {
    pub(crate) fn parse(value: &str) -> Self {
        Self(parse_gtid_interval_map(value))
    }

    pub(crate) fn insert(&mut self, gtid: &str) {
        let Some((uuid, gno)) = parse_single_gtid(gtid) else {
            return;
        };
        let ranges = self.0.entry(uuid).or_default();
        if let Some((lo, hi)) = ranges.last_mut() {
            if gno >= *lo && gno <= hi.saturating_add(1) {
                *hi = (*hi).max(gno);
                return;
            }
        }
        let ordered = ranges.last().is_none_or(|&(_, hi)| gno > hi);
        ranges.push((gno, gno));
        if !ordered {
            merge_intervals(ranges);
        }
    }

    pub(crate) fn render(&self) -> String {
        format_gtid_interval_map(&self.0)
    }

    pub(crate) fn covers(&self, gtids: &str) -> bool {
        parse_gtid_interval_map(gtids).iter().all(|(sid, need)| {
            let Some(have) = self.0.get(sid) else {
                return false;
            };
            need.iter().all(|&(lo, hi)| {
                let idx = have.partition_point(|&(_, b)| b < lo);
                have.get(idx).is_some_and(|&(a, b)| a <= lo && b >= hi)
            })
        })
    }

    pub(crate) fn contains(&self, gtid: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Some((sid, gno)) = gtid.split_once(':') else {
            return false;
        };
        let Ok(gno) = gno.parse::<u64>() else {
            return false;
        };
        let Some(intervals) = self.0.get(sid).or_else(|| {
            if sid.bytes().any(|byte| byte.is_ascii_uppercase()) {
                self.0.get(&sid.to_ascii_lowercase())
            } else {
                None
            }
        }) else {
            return false;
        };
        let idx = intervals.partition_point(|(_, hi)| *hi < gno);
        intervals.get(idx).is_some_and(|(lo, _)| *lo <= gno)
    }
}

pub(crate) fn append_gtid(set: &str, gtid: &str) -> String {
    let Some((uuid, gno)) = parse_single_gtid(gtid) else {
        return set.to_string();
    };
    // A single canonical interval is the common case on both ends. Avoid
    // building a map and sorting it on every consecutive transaction.
    if let Some((sid, range)) = set.split_once(':') {
        if uuid == sid && !range.contains([',', ':']) {
            let (lo, hi) = range.split_once('-').unwrap_or((range, range));
            if let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) {
                if lo <= hi && gno >= lo.saturating_sub(1) && gno <= hi.saturating_add(1) {
                    let (lo, hi) = (lo.min(gno), hi.max(gno));
                    return if lo == hi {
                        format!("{sid}:{lo}")
                    } else {
                        format!("{sid}:{lo}-{hi}")
                    };
                }
            }
        }
    }
    let mut parsed = parse_gtid_interval_map(set);
    let intervals = parsed.entry(uuid).or_default();
    intervals.push((gno, gno));
    merge_intervals(intervals);
    format_gtid_interval_map(&parsed)
}

// Used by the receiver and the standalone lookup comparison benchmark.
pub(crate) fn gtid_set_contains(set: &str, gtid: &str) -> bool {
    let Some((uuid, gno)) = parse_single_gtid(gtid) else {
        return false;
    };
    set.split(',').any(|entry| {
        let mut parts = entry.trim().split(':');
        parts
            .next()
            .is_some_and(|id| id.eq_ignore_ascii_case(&uuid)) && parts.any(|part| {
            let (lo, hi) = part.split_once('-').unwrap_or((part, part));
            matches!((lo.parse::<u64>(),hi.parse::<u64>()),(Ok(lo),Ok(hi)) if lo<=gno && gno<=hi)
        })
    })
}

pub(crate) fn parse_single_gtid(gtid: &str) -> Option<(String, u64)> {
    let mut parts = gtid.trim().split(':');
    let uuid = parts.next()?.to_ascii_lowercase();
    let gno = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((uuid, gno))
}

pub(crate) fn parse_gtid_interval_map(set: &str) -> BTreeMap<String, Vec<(u64, u64)>> {
    let mut out: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    for sid in set
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let mut parts = sid.split(':');
        let Some(uuid) = parts.next() else {
            continue;
        };
        let intervals = out.entry(uuid.to_ascii_lowercase()).or_default();
        for part in parts {
            if let Some((lo, hi)) = part.split_once('-') {
                if let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) {
                    intervals.push((lo, hi));
                }
            } else if let Ok(gno) = part.parse::<u64>() {
                intervals.push((gno, gno));
            }
        }
        merge_intervals(intervals);
    }
    out
}

pub(crate) fn merge_intervals(intervals: &mut Vec<(u64, u64)>) {
    intervals.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals.drain(..) {
        if let Some((_, last_hi)) = merged.last_mut() {
            if lo <= last_hi.saturating_add(1) {
                *last_hi = (*last_hi).max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    *intervals = merged;
}

pub(crate) fn format_gtid_interval_map(map: &BTreeMap<String, Vec<(u64, u64)>>) -> String {
    map.iter()
        .filter(|(_, intervals)| !intervals.is_empty())
        .map(|(uuid, intervals)| {
            let intervals = intervals
                .iter()
                .map(|(lo, hi)| {
                    if lo == hi {
                        lo.to_string()
                    } else {
                        format!("{lo}-{hi}")
                    }
                })
                .collect::<Vec<_>>()
                .join(":");
            format!("{uuid}:{intervals}")
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtid_difference_and_coverage_match_bit_sets() {
        let sets: Vec<_> = (0..64)
            .map(|bits| {
                let mut set = GtidSet::default();
                for i in [4, 1, 3, 6, 2, 5] {
                    if bits & (1 << (i - 1)) != 0 {
                        set.insert(&format!("a:{i}"));
                    }
                }
                set.render()
            })
            .collect();
        for (i, left) in sets.iter().enumerate() {
            let have = GtidSet::parse(left);
            for (j, right) in sets.iter().enumerate() {
                assert_eq!(subtract(left, right), sets[i & !j]);
                assert_eq!(have.covers(right), j & !i == 0);
            }
        }
        assert_eq!(subtract("a:1-3:7-9,b:1-5", "a:2-7,c:1-10"), "a:1:8-9,b:1-5");
    }

    #[test]
    fn interval_normalization_and_append_are_shared_by_source_and_receiver() {
        let set = "B:9:1-3:4-8,A:3:1-2";
        assert_eq!(
            format_gtid_interval_map(&parse_gtid_interval_map(set)),
            "a:1-3,b:1-9"
        );
        assert_eq!(append_gtid(set, "A:4"), "a:1-4,b:1-9");
        assert!(gtid_set_contains(set, "B:5"));
        assert!(!gtid_set_contains(set, "B:10"));
        let max = u64::MAX;
        let mut intervals = vec![(max, max), (max - 1, max - 1)];
        merge_intervals(&mut intervals);
        assert_eq!(intervals, [(max - 1, max)]);
    }
}

/// Imported history is WAL-backed even when the binlog source is disabled.
#[derive(Debug, Default)]
pub(crate) struct ImportedGtidState {
    pub(crate) mutation: parking_lot::Mutex<()>,
    value: parking_lot::RwLock<Option<(String, GtidSet)>>,
}

pub(crate) fn union(left: &str, right: &str) -> String {
    format_gtid_interval_map(&parse_gtid_interval_map(&format!("{left},{right}")))
}

pub(crate) fn intersects(left: &str, right: &str) -> bool {
    let right = parse_gtid_interval_map(right);
    parse_gtid_interval_map(left)
        .iter()
        .any(|(sid, intervals)| {
            right.get(sid).is_some_and(|other| {
                intervals
                    .iter()
                    .any(|(lo, hi)| other.iter().any(|(a, b)| lo <= b && a <= hi))
            })
        })
}

pub(crate) fn subtract(left: &str, right: &str) -> String {
    let right = parse_gtid_interval_map(right);
    let mut result = parse_gtid_interval_map(left);
    for (sid, intervals) in &mut result {
        let Some(remove) = right.get(sid) else {
            continue;
        };
        let mut keep = Vec::with_capacity(intervals.len());
        let mut cursor = 0;
        for &(mut lo, hi) in intervals.iter() {
            while cursor < remove.len() && remove[cursor].1 < lo {
                cursor += 1
            }
            let mut covered = false;
            while let Some(&(a, b)) = remove.get(cursor) {
                if a > hi {
                    break;
                }
                if a > lo {
                    keep.push((lo, a - 1))
                }
                if b >= hi {
                    covered = true;
                    break;
                }
                lo = b + 1;
                cursor += 1;
            }
            if !covered {
                keep.push((lo, hi))
            }
        }
        *intervals = keep;
    }
    result.retain(|_, ranges| !ranges.is_empty());
    format_gtid_interval_map(&result)
}

/// Validate the external GTID-set boundary; internal interval readers are lenient.
pub(crate) fn validate_set(text: &str) -> Result<String, crate::types::QueryError> {
    let malformed = || {
        crate::storage::error(
            crate::error::catalog::ER_MALFORMED_GTID_SET_SPECIFICATION,
            format!("Malformed GTID set specification '{text}'"),
        )
    };
    let mut set = BTreeMap::<String, Vec<(u64, u64)>>::new();
    for group in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let mut parts = group.split(':');
        let sid = parts.next().unwrap_or("").trim();
        if sid.len() != 36
            || !sid.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(malformed());
        }
        for interval in parts {
            let (lo, hi) = interval.split_once('-').unwrap_or((interval, interval));
            let parse = |n: &str| -> Result<u64, crate::types::QueryError> {
                let n = n.trim();
                let digits = n.strip_prefix('+').unwrap_or(n);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(malformed());
                }
                digits
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=MAX_GNO).contains(n))
                    .ok_or_else(malformed)
            };
            let (lo, hi) = (parse(lo)?, parse(hi)?);
            // MySQL accepts a bare SID, empty comma groups and reversed
            // intervals; these contribute no transactions to the set.
            if lo <= hi {
                set.entry(sid.to_ascii_lowercase())
                    .or_default()
                    .push((lo, hi));
            }
        }
    }
    for intervals in set.values_mut() {
        merge_intervals(intervals);
    }
    Ok(format_gtid_interval_map(&set))
}

impl crate::storage::Database {
    pub(crate) fn imported_gtid_set(&self) -> Result<String, crate::types::QueryError> {
        if let Some(value) = self.imported_gtids.value.read().as_ref() {
            return Ok(value.0.clone());
        }
        let mut cached = self.imported_gtids.value.write();
        if cached.is_none() {
            let value = validate_set(
                &self
                    .replication_property("mysql-imported-gtids")?
                    .unwrap_or_default(),
            )?;
            *cached = Some((value.clone(), GtidSet::parse(&value)));
        }
        Ok(cached.as_ref().unwrap().0.clone())
    }

    pub(crate) fn imported_gtid_contains(
        &self,
        gtid: &str,
    ) -> Result<bool, crate::types::QueryError> {
        let cached = self.imported_gtids.value.read();
        if let Some((_, set)) = cached.as_ref() {
            return Ok(set.contains(gtid));
        }
        drop(cached);
        self.imported_gtid_set()?;
        Ok(self
            .imported_gtids
            .value
            .read()
            .as_ref()
            .unwrap()
            .1
            .contains(gtid))
    }

    pub(crate) fn invalidate_imported_gtids(&self) {
        *self.imported_gtids.value.write() = None;
    }

    pub(crate) fn persist_imported_gtids(
        &self,
        value: &str,
    ) -> Result<(), crate::types::QueryError> {
        self.set_replication_property("mysql-imported-gtids", Some(value))?;
        *self.imported_gtids.value.write() = Some((value.to_owned(), GtidSet::parse(value)));
        Ok(())
    }
}
