//! Short reads over the same MVCC indexes as the ordinary candidate scans.
use super::*;

impl GraphStore<'_> {
    /// Supply visible members in index order. Finite goals require the
    /// caller to prove that no residual condition can discard a member.
    pub(in crate::engine::executor::graph) fn labeled_nodes(
        &mut self,
        label: &str,
        limit: usize,
    ) -> Result<Vec<ElementRef>, QueryError> {
        if let Some(t) = &mut self.trace {
            t.label_scans += 1;
        }
        let key = token(label)?;
        let bound = Some(IndexBound {
            key: IndexKey(smallvec![
                KeyPart::UInt(NODE_LABEL),
                KeyPart::UInt(0),
                KeyPart::Bytes(key.clone())
            ]),
            inclusive: true,
        });
        let mut cursor = self.db.range_index_snapshot_cursor(
            &self.table,
            self.index("g_key"),
            bound.clone(),
            bound,
            self.txn,
        )?;
        let mut nodes = Vec::new();
        while nodes.len() < limit {
            crate::engine::cancel::check_cancelled()?;
            let (entries, page) = cursor.next_leaf_chunk((limit - nodes.len()).min(256))?;
            if entries.is_empty() {
                break;
            }
            let all_visible = self.share_read_snapshot
                && !self
                    .db
                    .has_pending_index_repairs_for(self.table.id, "g_key")
                && self.db.index_page_all_visible(page, self.txn);
            let mut ids = SmallVec::<[u64; 16]>::new();
            for (index_key, rid) in entries {
                // Node-label entries are immutable. A page visibility proof
                // covers the membership only, never a projected property.
                if all_visible {
                    let Some(KeyPart::UInt(id)) = index_key.0.last() else {
                        return Err(invalid("Invalid graph label index"));
                    };
                    ids.push(*id);
                } else {
                    let Some(row) = self.read_at(rid, self.txn)? else {
                        continue;
                    };
                    if uint(&row.values[ROLE])? == NODE_LABEL
                        && uint(&row.values[B])? == 0
                        && bytes(&row.values[TOKEN])? == key
                    {
                        ids.push(uint(&row.values[A])?);
                    }
                }
            }
            self.append_members(&ids, &mut nodes)?;
        }
        Ok(nodes)
    }

    // Resolve primary roots in batches even when no previous traversal
    // populated the location cache. Membership was checked in this view.
    fn append_members(
        &mut self,
        ids: &[u64],
        nodes: &mut Vec<ElementRef>,
    ) -> Result<(), QueryError> {
        if ids.is_empty() {
            return Ok(());
        }
        self.charge(ids.len() * std::mem::size_of::<ElementRef>())?;
        let directory = self.read_cache().cloned();
        let mark = nodes.len();
        if let Some(cache) = directory.as_ref().and_then(|d| d.locations.try_read()) {
            for &id in ids {
                let Some(row) = cache.find(id) else {
                    break;
                };
                nodes.push(ElementRef {
                    id,
                    role: NODE,
                    row,
                });
            }
        }
        let ids = &ids[nodes.len() - mark..];
        if ids.is_empty() {
            return Ok(());
        }
        let start = nodes.len();
        if ids.len() >= 16 && self.share_read_snapshot {
            let mut scratch = super::super::super::mem_budget::ScopedCharge::new(0);
            scratch.add(ids.len() * (std::mem::size_of::<IndexKey>() + 32))?;
            let keys = ids
                .iter()
                .map(|&id| IndexKey(smallvec![KeyPart::UInt(id)]))
                .collect::<Vec<_>>();
            if let Some((mut roots, _)) = self.db.lookup_exact_rows_prefetched(
                &self.table,
                self.index("PRIMARY"),
                &keys,
                self.txn,
                keys.len(),
            )? {
                roots.sort_unstable_by_key(|&(slot, _)| slot);
                if roots.len() == ids.len()
                    && roots
                        .iter()
                        .enumerate()
                        .all(|(i, &(slot, _))| i == slot as usize)
                {
                    nodes.extend(ids.iter().zip(roots).map(|(&id, (_, row))| ElementRef {
                        id,
                        role: NODE,
                        row,
                    }));
                }
            }
        }
        if nodes.len() == start {
            for &id in ids {
                if let Some(node) = self.visible_node_root(id)? {
                    nodes.push(node);
                }
            }
        }
        if let Some(cache) = directory {
            cache.remember_locations(nodes[start..].iter().map(|node| (node.id, node.row)));
        }
        Ok(())
    }

    /// Check endpoint labels before counting a result toward the goal.
    /// Preserve parallel edges and count self-loops once.
    pub(in crate::engine::executor::graph) fn first_neighbors(
        &mut self,
        id: u64,
        direction: Direction,
        label: &str,
        node_labels: &[String],
        limit: usize,
    ) -> Result<Vec<ElementRef>, QueryError> {
        let mut nodes = Vec::new();
        let Some(code) = self.edge_label_code(label)? else {
            return Ok(nodes);
        };
        for &(index, role) in adjacency_probes(direction) {
            let bound = Some(IndexBound {
                key: IndexKey(smallvec![
                    KeyPart::UInt(role),
                    KeyPart::UInt(id),
                    KeyPart::UInt(code)
                ]),
                inclusive: true,
            });
            let mut cursor = self.db.range_index_snapshot_cursor(
                &self.table,
                self.index(index),
                bound.clone(),
                bound,
                self.txn,
            )?;
            while nodes.len() < limit {
                crate::engine::cancel::check_cancelled()?;
                let (entries, page) =
                    cursor.next_leaf_unsigned_chunk::<5>((limit - nodes.len()).min(256))?;
                if entries.is_empty() {
                    break;
                }
                self.add_worker_edges(entries.len())?;
                let visible = self.index_visibility_mask(
                    index,
                    page,
                    entries.iter().map(|(_, rid)| Ok(*rid)),
                )?;
                for (slot, ([_, _, _, node, _], rid)) in entries.into_iter().enumerate() {
                    if index == ADJ_IN
                        && node == id
                        && matches!(direction, Direction::Either | Direction::Undirected)
                    {
                        continue;
                    }
                    if let Some(mask) = &visible {
                        if !mask[slot] || !self.edge_has_label(rid, code)? {
                            continue;
                        }
                    }
                    if let Some(entry) = self.lookup_reached_node(node)? {
                        let mut matched = true;
                        for required in node_labels {
                            if !self.has_label(entry, required)? {
                                matched = false;
                                break;
                            }
                        }
                        if !matched {
                            continue;
                        }
                        self.charge(std::mem::size_of::<ElementRef>())?;
                        nodes.push(entry);
                    }
                }
            }
            if nodes.len() == limit {
                break;
            }
        }
        Ok(nodes)
    }
}
