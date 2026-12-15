// Workload feedback is local to one physical heap handle. Neither queries nor
// foreground writers consult it to decide whether a row can be skipped.
const ZONE_FEEDBACK_COLUMNS: usize = ZONE_MEMBERSHIP_MAX_COLUMNS * 2;
const ZONE_FEEDBACK_MIN_SCANS: u32 = 8;

#[derive(Clone, Copy, Default)]
struct ZoneProbeEvidence {
    column: u32,
    requested: u64,
    verified: u64,
    rejected: u64,
    bytes: u64,
}

#[derive(Default)]
struct ZoneProbeSample {
    // Bound per-statement work even for very wide conjunctions and IN lists.
    columns: [ZoneProbeEvidence; 8],
}

impl ZoneProbeSample {
    fn add(&mut self, column: u32, requested: u32, verified: u32, rejected: u32, bytes: u64) {
        let Some(entry) = self
            .columns
            .iter_mut()
            .find(|e| e.requested == 0 || e.column == column)
        else {
            return;
        };
        entry.column = column;
        entry.requested = entry.requested.saturating_add(u64::from(requested));
        entry.verified = entry.verified.saturating_add(u64::from(verified));
        entry.rejected = entry.rejected.saturating_add(u64::from(rejected));
        entry.bytes = entry.bytes.saturating_add(bytes);
    }
}

#[derive(Clone, Copy, Default)]
struct ZoneColumnFeedback {
    column: u32,
    scans: u32,
    // Sum per-execution fractions so a growing heap does not bias frequency.
    benefit: f64,
    bytes_per_probe: f64,
}

#[derive(Clone, Copy)]
struct ZoneFeedback {
    clock: u32,
    entries: [ZoneColumnFeedback; ZONE_FEEDBACK_COLUMNS],
}

impl Default for ZoneFeedback {
    fn default() -> Self {
        Self {
            clock: 0,
            entries: [Default::default(); ZONE_FEEDBACK_COLUMNS],
        }
    }
}

impl ZoneFeedback {
    fn observe(&mut self, sample: ZoneProbeSample, zones: u64) {
        if self.clock == 64 {
            for entry in &mut self.entries {
                entry.scans /= 2;
                entry.benefit *= 0.5;
                entry.bytes_per_probe *= 0.5;
            }
            self.clock /= 2;
        }
        self.clock += 1;
        for probe in sample.columns.into_iter().take_while(|p| p.requested != 0) {
            let index = self
                .entries
                .iter()
                .position(|e| e.scans != 0 && e.column == probe.column)
                .or_else(|| self.entries.iter().position(|e| e.scans == 0))
                .unwrap_or_else(|| {
                    self.entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.scans)
                        .unwrap()
                        .0
                });
            let entry = &mut self.entries[index];
            if entry.scans == 0 || entry.column != probe.column {
                *entry = ZoneColumnFeedback {
                    column: probe.column,
                    ..Default::default()
                };
            }
            entry.scans += 1;
            // A missing filter has an opportunity, but less evidence than
            // a measured exclusion. Repeated leaves can visit the same zone.
            let potential = probe.requested.saturating_sub(probe.verified);
            entry.benefit +=
                ((probe.rejected as f64 + 0.5 * potential as f64) / zones.max(1) as f64).min(1.0);
            entry.bytes_per_probe += probe.bytes as f64 / probe.requested as f64;
        }
    }

    fn get(&self, column: u32) -> ZoneColumnFeedback {
        self.entries
            .iter()
            .find(|e| e.scans != 0 && e.column == column)
            .copied()
            .unwrap_or_default()
    }

    fn score(&self, column: u32, layout_bytes: usize, selected: bool) -> f64 {
        let entry = self.get(column);
        if entry.scans < ZONE_FEEDBACK_MIN_SCANS {
            return 0.0;
        }
        // Prefer useful filters over unobserved columns, and try a different
        // column when a measured filter never excluded anything. Incumbents
        // get a small lead to avoid swapping nearly equal layouts.
        if entry.benefit == 0.0 {
            return -1.0;
        }
        let cost = (entry.bytes_per_probe / f64::from(entry.scans)).max(layout_bytes as f64);
        entry.benefit * if selected { 1.125 } else { 1.0 } / cost
    }
}

impl ZoneMap {
    fn observe_zone_probes(&self, sample: ZoneProbeSample, zones: u64) {
        if sample.columns[0].requested != 0 {
            // Contention only loses an optional sample. No lock per zone.
            if let Ok(mut feedback) = self.feedback.try_lock() {
                feedback.observe(sample, zones);
            }
        }
    }

    fn feedback_snapshot(&self) -> ZoneFeedback {
        self.feedback.lock().map(|f| *f).unwrap_or_default()
    }

    fn rebuild_membership_layout(&self, table: &TableSchema) -> Arc<[(u32, ZoneMembershipLayout)]> {
        let feedback = self.feedback_snapshot();
        let current = self.cached_membership_columns();
        zone_map_ranked_membership(table, Some((&feedback, &current)))
            .into_iter()
            .map(|(column, (layout, _))| (column, layout))
            .collect::<Vec<_>>()
            .into()
    }
}

#[cfg(test)]
mod zone_map_adaptive_tests {
    use super::*;

    #[test]
    fn zone_map_feedback_prefers_real_exclusions_and_tracks_a_changed_workload() {
        let mut feedback = ZoneFeedback::default();
        for _ in 0..8 {
            let mut probe = ZoneProbeSample::default();
            probe.add(0, 8, 8, 8, 512);
            probe.add(1, 8, 8, 0, 512);
            probe.add(2, 8, 0, 0, 0);
            probe.add(3, 8, 8, 8, 4096);
            feedback.observe(probe, 8);
        }
        assert!(feedback.score(0, 72, false) > feedback.score(2, 72, false));
        assert!(feedback.score(2, 72, false) > feedback.score(3, 72, false));
        assert!(feedback.score(1, 72, false) < feedback.score(4, 72, false));
        assert!(feedback.score(0, 72, true) > feedback.score(0, 72, false));
        for _ in 0..128 {
            let mut probe = ZoneProbeSample::default();
            probe.add(1, 8, 8, 8, 512);
            feedback.observe(probe, 8);
        }
        assert_eq!(feedback.score(0, 72, true), 0.0);
        assert!(feedback.score(1, 72, false) > 0.0);
        for column in 4..150 {
            let mut probe = ZoneProbeSample::default();
            probe.add(1, 8, 8, 8, 512);
            probe.add(column, 8, 0, 0, 0);
            feedback.observe(probe, 8);
        }
        assert!(feedback.score(1, 72, true) > 0.0);
    }
}
