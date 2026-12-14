// Extended checks reconstruct the independent document baseline, including
// rows omitted by a partial predicate. No index or counter is rewritten.
impl Database {
    pub(crate) fn check_fulltext_contents(
        self: &Arc<Self>,
        table: &TableSchema,
    ) -> Result<(), QueryError> {
        if !table.iter_public_indexes().any(IndexSchema::is_fulltext) {
            return Ok(());
        }
        let snapshot = StorageReadSnapshot::new(self);
        for index in table.iter_public_indexes().filter(|i| i.is_fulltext()) {
            self.check_fulltext_index_snapshot(table, index, snapshot.txn)?;
        }
        Ok(())
    }

    fn check_fulltext_index_snapshot(
        self: &Arc<Self>,
        table: &TableSchema,
        index: &IndexSchema,
        txn: TxnView,
    ) -> Result<(), QueryError> {
        use crate::engine::executor::mem_budget::ScopedCharge;
        use std::collections::{BTreeMap, BTreeSet};
        let mut charge = ScopedCharge::new(0);
        let mut expected = BTreeSet::new();
        let mut totals = BTreeMap::<u64, BTreeMap<Vec<u8>, (i128, i128)>>::new();
        self.scan_rows_ordered_streaming_with_refs(
            &self.storage_key_for_table(table),
            txn,
            |row, values| {
                crate::engine::cancel::check_cancelled()?;
                let (length, terms) = fulltext_document_statistics(table, index, values)?;
                let leaf = totals.entry(row.storage_id).or_default();
                let header = leaf.entry(Vec::new()).or_default();
                header.0 += 1;
                header.1 += i128::from(length);
                for term in terms {
                    if !leaf.contains_key(term.as_bytes()) {
                        charge.add_non_spillable(160 + term.len())?;
                    }
                    leaf.entry(term.into_bytes()).or_default().0 += 1;
                }
                for key in table.stored_index_keys(index, values)? {
                    let mut bytes = 256usize;
                    for part in &key.0 {
                        bytes += match part {
                            KeyPart::String(text) => text.capacity(),
                            KeyPart::Bytes(raw) => raw.capacity(),
                            _ => 0,
                        };
                    }
                    charge.add_non_spillable(bytes)?;
                    expected.insert((row.storage_id, key, row.row_id));
                }
                Ok(())
            },
        )?;
        let counters = self.fulltext_counter_table(table.id)?;
        let primary = &counters.indexes[0];
        for sid in table.storage_ids() {
            let mut local = table.clone();
            local.id = sid;
            local.partitioning = None;
            let mismatch = |what: &str| {
                fulltext_statistics_error(format!("index '{}' storage {sid}: {what}", index.name))
            };
            self.visit_visible_fulltext(&local, index, txn, (None, None), |key, row| {
                if !expected.remove(&(sid, key, row)) {
                    return Err(mismatch("unexpected posting or payload"));
                }
                Ok(())
            })?;
            if expected.first().is_some_and(|(id, _, _)| *id == sid) {
                return Err(mismatch("missing posting"));
            }

            // Inspect all counter shards, including obsolete terms whose
            // signed contributions should now sum to zero.
            let mut prefix = self.fulltext_counter_prefix(table, index, sid)?;
            let low = IndexBound {
                key: Self::dd_selector_key(&counters, primary, &prefix)?,
                inclusive: true,
            };
            prefix[4] = Value::UInt(
                sid.checked_add(1)
                    .ok_or_else(|| mismatch("storage id overflow"))?,
            );
            let high = IndexBound {
                key: Self::dd_selector_key(&counters, primary, &prefix)?,
                inclusive: false,
            };
            let mut cursor =
                self.range_index_snapshot_cursor(&counters, primary, Some(low), Some(high), txn)?;
            let mut leaf = totals.remove(&sid).unwrap_or_default();
            loop {
                crate::engine::cancel::check_cancelled()?;
                let batch = cursor.next_chunk(128)?;
                if batch.is_empty() {
                    break;
                }
                for (_, id) in batch {
                    let Some(row) = self.read_row(&counters, id, txn)? else {
                        continue;
                    };
                    let (Some(Value::Bytes(term)), Some(Value::Int(count)), Some(Value::Int(len))) =
                        (row.values.get(5), row.values.get(7), row.values.get(8))
                    else {
                        return Err(mismatch("malformed counter"));
                    };
                    if !leaf.contains_key(term) {
                        charge.add_non_spillable(160 + term.len())?;
                    }
                    let entry = leaf.entry(term.clone()).or_default();
                    entry.0 -= i128::from(*count);
                    entry.1 -= i128::from(*len);
                }
            }
            if let Some((term, (count, len))) = leaf.iter().find(|(_, pair)| **pair != (0, 0)) {
                let kind = if term.is_empty() { "corpus" } else { "term" };
                return Err(mismatch(&format!(
                    "{kind} counter mismatch, count delta {count}, length delta {len}"
                )));
            }
        }
        if !expected.is_empty() || !totals.is_empty() {
            return Err(fulltext_statistics_error("unexpected FULLTEXT partition"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod fulltext_extended_check_tests {
    use super::*;
    #[test]
    fn fulltext_repair_recovers_missing_position_segment_from_heap() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let e = crate::engine::StorageQueryEngine::open(dir.path()).unwrap();
        e.execute("CREATE TABLE broken(id INT PRIMARY KEY, body LONGTEXT, FULLTEXT ft(body))")
            .unwrap();
        e.execute("INSERT INTO broken VALUES (1, CONCAT(REPEAT('alpha ', 7100), 'omega'))")
            .unwrap();
        let db = e.database();
        let table = db.table("broken").unwrap();
        let index = table.indexes.iter().find(|i| i.is_fulltext()).unwrap();
        let mut missing = None;
        {
            let snapshot = StorageReadSnapshot::new(db);
            db.visit_visible_fulltext(&table, index, snapshot.txn, (None, None), |key, row_id| {
                if matches!(key.0.first(), Some(KeyPart::String(term)) if term.starts_with('\0')) {
                    missing = Some(IndexBatchEntry {
                        kind: WalIndexOpKind::Delete,
                        key,
                        row_id,
                    });
                }
                Ok(())
            })
            .unwrap();
        }
        // Remove the final fragment without changing the heap or term counters.
        let txn = db.begin_txn().unwrap();
        db.with_index_dml(table.id, &index.name, |file| {
            file.apply_batch_deferred(txn.txn_id, vec![missing.unwrap()], Some(db))
        })
        .unwrap();
        db.commit_txn(txn.txn_id).unwrap();
        let err = db.check_fulltext_contents(&table).unwrap_err();
        assert!(err.message().contains("missing posting"), "{err}");
        let result = e.execute("REPAIR TABLE broken").unwrap();
        let repaired = db.table("broken").unwrap();
        assert!(repaired.schema_version > table.schema_version, "{result:?}");
        db.check_fulltext_contents(&repaired).unwrap();
        drop(e);
        let reopened = crate::engine::StorageQueryEngine::open(dir.path()).unwrap();
        let db = reopened.database();
        let table = db.table("broken").unwrap();
        db.check_fulltext_contents(&table).unwrap();
        let index = table.indexes.iter().find(|i| i.is_fulltext()).unwrap();
        let entries = db.fulltext_diagnostic_postings(&table, index).unwrap();
        let term = entries.iter().find(|p| p.word == "alpha").unwrap();
        assert_eq!(term.positions.len(), 7100);
        assert_eq!(term.positions[7099], 7099);
    }

    #[test]
    fn fulltext_extended_check_detects_counter_drift_outside_partial_index() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let e = crate::engine::StorageQueryEngine::open(dir.path()).unwrap();
        e.execute("CREATE TABLE ft_verify(id INT PRIMARY KEY,body TEXT,v INT,FULLTEXT ft(body) WHERE v=1)").unwrap();
        e.execute("INSERT INTO ft_verify VALUES(1,'alpha beta',1),(2,'gamma',0),(3,NULL,1)")
            .unwrap();
        let db = e.database();
        let table = db.table("ft_verify").unwrap();
        db.check_fulltext_contents(&table).unwrap();
        let index = table.indexes.iter().find(|i| i.name == "ft").unwrap();
        let prefix = db.fulltext_counter_prefix(&table, index, table.id).unwrap();
        let tokenizer =
            crate::storage::fulltext::build_tokenizer_from_meta(index.fulltext.as_ref().unwrap());
        let token = tokenizer.normalize_word("gamma");
        let txn = db.begin_txn().unwrap();
        db.apply_fulltext_counter_deltas(
            txn.txn_id,
            &prefix,
            [(token, (1, 0))].into(),
            txn.txn_id % FULLTEXT_COUNTER_SHARDS,
        )
        .unwrap();
        db.check_fulltext_contents(&table).unwrap();
        db.commit_txn(txn.txn_id).unwrap();
        let err = db.check_fulltext_contents(&table).unwrap_err();
        assert!(err.message().contains("term counter mismatch"), "{err}");
        for sql in [
            "CHECK TABLE ft_verify EXTENDED LOCAL",
            "CHECK TABLE ft_verify NO_WRITE_TO_BINLOG EXTENDED",
        ] {
            let crate::engine::QueryResponse::ResultSet(result) = e.execute(sql).unwrap() else {
                panic!("expected table maintenance rows for {sql}");
            };
            assert_eq!(result.rows[0][2].to_display_string(), "error", "{sql}");
            assert!(
                result.rows[0][3].to_display_string().contains("term counter mismatch"),
                "{sql}"
            );
        }
        let result = e.execute("REPAIR TABLE ft_verify").unwrap();
        let repaired = db.table("ft_verify").unwrap();
        assert!(repaired.schema_version > table.schema_version, "{result:?}");
        db.check_fulltext_contents(&repaired).unwrap();
        drop(e);
        let reopened = crate::engine::StorageQueryEngine::open(dir.path()).unwrap();
        let db = reopened.database();
        db.check_fulltext_contents(&db.table("ft_verify").unwrap())
            .unwrap();
    }
}
