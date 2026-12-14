//! Independent MVCC rows for property indexes. Building entries never lock or
//! rewrite a business element, and become usable only through a Public descriptor.
use super::*;

pub(super) const PROPERTY_KEY: &str = "g_property_key";
pub(super) const PROPERTY_NODE: &str = "g_property_node";

pub(super) fn ordered_property_token(kind: IndexType, value: &Json) -> Result<Vec<u8>, QueryError> {
    let mut key = property_token(kind, value)?;
    if kind == IndexType::Int64 {
        key[0] ^= 0x80;
    }
    Ok(key)
}

// Fixed-width signed integers and escaped, terminated byte strings keep
// component boundaries unambiguous even for embedded NULs and empty strings.
pub(super) fn index_key(
    spec: &PropertyIndex,
    props: &Map<String, Json>,
) -> Result<Option<Vec<u8>>, QueryError> {
    if spec.kind != IndexType::Composite {
        return props
            .get(&spec.property)
            .filter(|v| !v.is_null())
            .map(|v| ordered_property_token(spec.kind, v))
            .transpose();
    }
    let mut key = Vec::new();
    let mut complete = true;
    for (name, kind) in &spec.parts {
        let Some(value) = props.get(name).filter(|v| !v.is_null()) else {
            complete = false;
            continue;
        };
        let bytes = ordered_property_token(*kind, value)?;
        if *kind == IndexType::String {
            for b in bytes {
                key.push(b);
                if b == 0 {
                    key.push(255);
                }
            }
            key.extend_from_slice(&[0, 0]);
        } else {
            key.extend_from_slice(&bytes);
        }
        if key.len() > MAX_KEY_BYTES {
            return Err(invalid("Composite graph index key exceeds 512 bytes"));
        }
    }
    Ok(complete.then_some(key))
}

pub(super) fn property_entry_value(
    node: ElementRef,
    spec: &PropertyIndex,
    payload: &Value,
) -> Result<Option<(Value, Value)>, QueryError> {
    let Value::Json(bytes) = payload else {
        return Ok(None);
    };
    let key = if spec.kind == IndexType::Composite {
        let object = crate::engine::json::to_serde(bytes)?;
        match index_key(
            spec,
            object
                .as_object()
                .ok_or_else(|| invalid("Invalid graph property map"))?,
        ) {
            Ok(None) => return Ok(None),
            other => other.map(Option::unwrap),
        }
    } else {
        let object = crate::engine::json::JsonbRef::new(bytes)?;
        let Some(value) = object.get(&spec.property).filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        match spec.kind {
            IndexType::Composite => unreachable!(),
            IndexType::String => value
                .as_str()
                .ok_or_else(|| invalid("Graph index expects a STRING property"))
                .and_then(token),
            IndexType::Int64 => {
                let integer = match value.type_name() {
                    "INTEGER" | "UNSIGNED INTEGER" => value.as_i64(),
                    "DECIMAL" => value.to_serde()?.as_i64(),
                    _ => None,
                };
                integer
                    .ok_or_else(|| invalid("Graph index expects an INT64 property"))
                    .map(|value| {
                        let mut bytes = value.to_be_bytes();
                        bytes[0] ^= 0x80;
                        bytes.to_vec()
                    })
            }
        }
    };
    Ok(Some(match key {
        Ok(key) => (
            Value::Bytes(key),
            json(serde_json::json!([node.row.page_id, node.row.slot_id])),
        ),
        Err(error) => (Value::Null, json(Json::String(error.message().to_owned()))),
    }))
}

pub(super) struct LabelMembers {
    bits: AhHashMap<u64, u64>,
    _charge: super::super::super::mem_budget::ScopedCharge,
}

impl LabelMembers {
    pub(super) fn contains(&self, id: u64) -> bool {
        self.bits
            .get(&(id / 64))
            .is_some_and(|bits| bits & (1 << (id % 64)) != 0)
    }
}

#[derive(Default)]
pub(super) struct PropertyValidation {
    initialized: bool,
    unique: bool,
    invalid: i64,
    duplicates: i64,
}

// The first 17 bytes distinguish parallel business keys in different endpoint scopes.
// The write binding already canonicalizes undirected endpoints, including loops.
fn scoped_key(role: u64, a: u64, b: u64, key: &[u8]) -> Result<Vec<u8>, QueryError> {
    if key.len() + 17 > MAX_KEY_BYTES {
        return Err(invalid("Edge index key exceeds 495 bytes"));
    }
    let mut scoped = Vec::with_capacity(key.len() + 17);
    scoped.push(role as u8);
    scoped.extend_from_slice(&a.to_be_bytes());
    scoped.extend_from_slice(&b.to_be_bytes());
    scoped.extend_from_slice(key);
    Ok(scoped)
}

impl GraphStore<'_> {
    // Only called after acquiring the table write binding, which excludes
    // descriptor publication and retirement through the end of the write.
    fn write_indexes(&mut self) -> Result<Arc<[Definition]>, QueryError> {
        if let Some(defs) = &self.write_definitions {
            return Ok(defs.clone());
        }
        let defs: Arc<[Definition]> = self.definitions_at(self.current())?.into();
        self.charge(
            std::mem::size_of_val(defs.as_ref())
                + defs
                    .iter()
                    .map(|def| {
                        def.spec.label.capacity()
                            + def.spec.property.capacity()
                            + def.spec.parts.capacity() * std::mem::size_of::<(String, IndexType)>()
                            + def
                                .spec
                                .parts
                                .iter()
                                .map(|(s, _)| s.capacity())
                                .sum::<usize>()
                    })
                    .sum::<usize>(),
        )?;
        self.write_definitions = Some(defs.clone());
        Ok(defs)
    }

    pub(in crate::engine::executor::graph) fn merge_node(
        &mut self,
        labels: &[String],
        props: Map<String, Json>,
    ) -> Result<(ElementRef, bool), QueryError> {
        self.db
            .acquire_table_write_binding(self.txn.txn_id, &self.table)?;
        let found = self.merge_target(labels, &props, None)?;
        match found {
            None => Ok((self.insert_node(labels, props)?, true)),
            Some(entry) => Ok((entry, false)),
        }
    }

    pub(in crate::engine::executor::graph) fn merge_edge(
        &mut self,
        src: ElementRef,
        dst: ElementRef,
        direction: Direction,
        labels: &[String],
        props: Map<String, Json>,
    ) -> Result<(ElementRef, bool), QueryError> {
        let scope = self.lock_endpoints(src, dst, direction)?;
        match self.merge_target(labels, &props, Some(scope))? {
            None => Ok((
                self.insert_locked_edge(scope.0, scope.1, scope.2, labels, props)?,
                true,
            )),
            Some(entry) => Ok((entry, false)),
        }
    }

    fn merge_target(
        &mut self,
        labels: &[String],
        props: &Map<String, Json>,
        scope: Option<(u64, u64, u64)>,
    ) -> Result<Option<ElementRef>, QueryError> {
        let definitions = self.write_indexes()?;
        let def = definitions
            .iter()
            .find(|d| {
                d.spec.edge == scope.is_some()
                    && d.spec.unique
                    && labels.first() == Some(&d.spec.label)
                    && if d.spec.parts.is_empty() {
                        props.len() == 1 && props.contains_key(&d.spec.property)
                    } else {
                        props.len() == d.spec.parts.len()
                            && d.spec
                                .parts
                                .iter()
                                .all(|(name, _)| props.contains_key(name))
                    }
            })
            .ok_or_else(|| {
                invalid("MERGE requires exactly the properties of a published UNIQUE graph index")
            })?;
        let key =
            index_key(&def.spec, props)?.ok_or_else(|| invalid("MERGE requires a non-NULL key"))?;
        let key = if let Some((role, a, b)) = scope {
            scoped_key(role, a, b, &key)?
        } else {
            key
        };
        // Use exactly the same logical locks as INSERT, SET and DELETE. Probe
        // after acquiring the lock so two concurrent misses cannot both insert.
        self.db.lock_unique_keys_nonblocking(
            self.txn.txn_id,
            vec![(
                self.table.id,
                PROPERTY_KEY,
                IndexKey(smallvec![
                    KeyPart::UInt(def.element.id),
                    KeyPart::Bytes(key.clone())
                ]),
            )],
        )?;
        let mut found = self.property_nodes(def.element.id, &key, self.current())?;
        match found.as_mut_slice() {
            [] => Ok(None),
            [node] => {
                if let Some((role, _, _)) = scope {
                    node.role = role;
                }
                self.lock_targets(std::slice::from_ref(node), false)?;
                Ok(Some(*node))
            }
            _ => Err(self.duplicate_property_error(def)),
        }
    }

    pub(super) fn snapshot_label_members(&self, label: &str) -> Result<LabelMembers, QueryError> {
        let mut members = LabelMembers {
            bits: ah_hash_map(),
            _charge: super::super::super::mem_budget::ScopedCharge::for_budget(
                super::super::super::mem_budget::current_budget(),
            ),
        };
        let bound = Some(IndexBound {
            key: IndexKey(smallvec![
                KeyPart::UInt(NODE_LABEL),
                KeyPart::UInt(0),
                KeyPart::Bytes(token(label)?)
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
        loop {
            crate::engine::cancel::check_cancelled()?;
            let (keys, page) = cursor.next_leaf_chunk(4096)?;
            if keys.is_empty() {
                break;
            }
            let visible =
                self.index_visibility_mask("g_key", page, keys.iter().map(|(_, rid)| Ok(*rid)))?;
            for (slot, (key, _)) in keys.into_iter().enumerate() {
                if visible.as_ref().is_some_and(|mask| !mask[slot]) {
                    continue;
                }
                let Some(KeyPart::UInt(id)) = key.0.last() else {
                    return Err(invalid("Invalid graph label index"));
                };
                if !members.bits.contains_key(&(id / 64)) {
                    members._charge.add(64)?;
                }
                *members.bits.entry(id / 64).or_default() |= 1 << (id % 64);
            }
        }
        Ok(members)
    }

    pub(super) fn insert_derived_rows(&self, mut rows: Vec<Vec<Value>>) -> Result<(), QueryError> {
        if rows.is_empty() {
            return Ok(());
        }
        for row in &mut rows {
            row.resize(self.table.columns.len(), Value::Null);
        }
        self.db.insert_rows_detailed(self.txn, &self.name, rows)?;
        Ok(())
    }
    fn property_record(&self, owner: u64, id: u64) -> Result<Option<StoredRow>, QueryError> {
        let view = self.current();
        let key = IndexKey(smallvec![KeyPart::UInt(owner), KeyPart::UInt(id)]);
        for rid in self.prefix(PROPERTY_NODE, key, view)? {
            if let Some(row) = self.read_at(rid, view)? {
                if row.values[B] != Value::UInt(owner) || row.values[A] != Value::UInt(id) {
                    continue;
                }
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    pub(super) fn property_entry_node(
        &self,
        row: &StoredRow,
    ) -> Result<Option<ElementRef>, QueryError> {
        let id = uint(&row.values[A])?;
        if let Value::Json(encoded) = &row.values[PAYLOAD] {
            let location: (u32, u16) =
                serde_json::from_value(crate::engine::json::to_serde(encoded)?)
                    .map_err(|_| invalid("Invalid graph property source location"))?;
            return Ok(Some(ElementRef {
                id,
                role: NODE,
                row: RowId::new(location.0, location.1),
            }));
        }
        // Bulk import assigns logical IDs before the streaming heap appender
        // assigns roots. Its entries resolve through the authoritative PK.
        self.visible_node_root(id)
    }

    pub(super) fn property_nodes(
        &mut self,
        owner: u64,
        key: &[u8],
        view: TxnView,
    ) -> Result<Vec<ElementRef>, QueryError> {
        let prefix = IndexKey(smallvec![
            KeyPart::UInt(owner),
            KeyPart::Bytes(key.to_vec())
        ]);
        let mut nodes = Vec::new();
        for rid in self.prefix(PROPERTY_KEY, prefix, view)? {
            if let Some(row) = self.read_at(rid, view)? {
                if row.values[B] != Value::UInt(owner)
                    || !matches!(&row.values[TOKEN], Value::Bytes(visible) if visible == key)
                {
                    continue;
                }
                if let Some(node) = self.property_entry_node(&row)? {
                    self.charge(std::mem::size_of::<ElementRef>() * 2)?;
                    nodes.push(node);
                }
            }
        }
        Ok(nodes)
    }

    fn property_group_count(&self, owner: u64, key: &Value) -> Result<usize, QueryError> {
        let part = match key {
            Value::Null => KeyPart::Null,
            Value::Bytes(key) => KeyPart::Bytes(key.clone()),
            _ => return Err(invalid("Invalid graph property entry key")),
        };
        let view = self.current();
        let mut count = 0;
        for rid in self.prefix(
            PROPERTY_KEY,
            IndexKey(smallvec![KeyPart::UInt(owner), part]),
            view,
        )? {
            if self
                .read_at(rid, view)?
                .is_some_and(|row| row.values[B] == Value::UInt(owner) && &row.values[TOKEN] == key)
            {
                count += 1;
            }
        }
        Ok(count)
    }

    pub(super) fn replace_property_entry(
        &self,
        owner: u64,
        id: u64,
        new: Option<(Value, Value)>,
        validation: &mut PropertyValidation,
    ) -> Result<(), QueryError> {
        let old = self.property_record(owner, id)?;
        self.apply_property_entry(owner, id, old, new, validation)
    }

    fn apply_property_entry(
        &self,
        owner: u64,
        id: u64,
        old: Option<StoredRow>,
        new: Option<(Value, Value)>,
        validation: &mut PropertyValidation,
    ) -> Result<(), QueryError> {
        if match (&old, &new) {
            (None, None) => true,
            (Some(old), Some((key, location))) => {
                old.values[TOKEN] == *key && old.values[PAYLOAD] == *location
            }
            _ => false,
        } {
            return Ok(());
        }
        let mut groups = Vec::new();
        if validation.initialized {
            validation.invalid +=
                i64::from(new.as_ref().is_some_and(|v| matches!(v.0, Value::Null)))
                    - i64::from(
                        old.as_ref()
                            .is_some_and(|row| matches!(row.values[TOKEN], Value::Null)),
                    );
            if validation.unique {
                for key in old
                    .as_ref()
                    .map(|row| &row.values[TOKEN])
                    .into_iter()
                    .chain(new.as_ref().map(|n| &n.0))
                {
                    if !matches!(key, Value::Null) && !groups.contains(key) {
                        groups.push(key.clone());
                    }
                }
                for key in &groups {
                    validation.duplicates -= i64::from(self.property_group_count(owner, key)? > 1);
                }
            }
        }
        match (old, new) {
            (Some(old), Some((key, location))) => {
                if old.values[TOKEN] != key || old.values[PAYLOAD] != location {
                    self.db
                        .update_row_by_id(self.txn, &self.table, old.row_id, |values| {
                            let mut updated = values.to_vec();
                            updated[TOKEN] = key.clone();
                            updated[PAYLOAD] = location.clone();
                            Ok(updated)
                        })?;
                }
            }
            (Some(old), None) => {
                self.delete_row(old.row_id)?;
            }
            (None, Some((key, location))) => {
                self.insert_row(vec![
                    Value::Null,
                    Value::UInt(PROPERTY_ENTRY),
                    Value::UInt(id),
                    Value::UInt(owner),
                    key,
                    location,
                ])?;
            }
            (None, None) => {}
        }
        for key in &groups {
            validation.duplicates += i64::from(self.property_group_count(owner, key)? > 1);
        }
        Ok(())
    }

    // Both the online scan and live writes supply PAYLOAD, LABELS, A, B.
    pub(super) fn edge_property_value(
        &self,
        edge: ElementRef,
        spec: &PropertyIndex,
        values: &[Value],
    ) -> Result<Option<(Value, Value)>, QueryError> {
        let Some(code) = self.edge_label_code(&spec.label)? else {
            return Ok(None);
        };
        let mut matched = false;
        for label in edge_label_codes(&values[1])? {
            if label? == code {
                matched = true;
                break;
            }
        }
        if !matched {
            return Ok(None);
        }
        let value = property_entry_value(edge, spec, &values[0])?;
        match value {
            Some((Value::Bytes(key), location)) => Ok(Some(
                match scoped_key(edge.role, uint(&values[2])?, uint(&values[3])?, &key) {
                    Ok(bytes) => (Value::Bytes(bytes), location),
                    Err(e) => (Value::Null, json(Json::String(e.message().to_owned()))),
                },
            )),
            other => Ok(other),
        }
    }

    pub(super) fn candidate_property_value(
        &self,
        node: ElementRef,
        spec: &PropertyIndex,
    ) -> Result<Option<(Value, Value)>, QueryError> {
        if spec.edge {
            if !matches!(node.role, DIRECTED | UNDIRECTED) {
                return Ok(None);
            }
            let Some(values) = self.db.read_row_columns_at(
                self.table.id,
                &self.table,
                node.row,
                self.txn,
                &[PAYLOAD, LABELS, A, B],
            )?
            else {
                return Ok(None);
            };
            return self.edge_property_value(node, spec, &values);
        }
        if !node.node()
            || !self
                .node_labels(node, self.txn)?
                .iter()
                .any(|(_, label)| label == &spec.label)
        {
            return Ok(None);
        }
        let Some(values) = self.db.read_row_columns_at(
            self.table.id,
            &self.table,
            node.row,
            self.txn,
            &[PAYLOAD],
        )?
        else {
            return Ok(None);
        };
        property_entry_value(node, spec, &values[0])
    }

    pub(super) fn initialize_property_validation(
        &self,
        owner: u64,
        state: &mut PropertyValidation,
        unique: bool,
    ) -> Result<(), QueryError> {
        *state = PropertyValidation {
            unique,
            ..PropertyValidation::default()
        };
        let bound = Some(IndexBound {
            key: IndexKey(smallvec![KeyPart::UInt(owner)]),
            inclusive: true,
        });
        let mut cursor = self.db.range_index_snapshot_cursor(
            &self.table,
            self.index(PROPERTY_KEY),
            bound.clone(),
            bound,
            self.txn,
        )?;
        let mut previous = None;
        let mut count = 0;
        loop {
            let (keys, _) = cursor.next_leaf_chunk(512)?;
            if keys.is_empty() {
                break;
            }
            crate::engine::cancel::check_cancelled()?;
            for (key, rid) in keys {
                let Some(row) = self.read_at(rid, self.txn)? else {
                    continue;
                };
                if row.values[B] != Value::UInt(owner)
                    || row.values[A]
                        != match key.0.get(2) {
                            Some(KeyPart::UInt(id)) => Value::UInt(*id),
                            _ => return Err(invalid("Invalid graph property node key")),
                        }
                {
                    continue;
                }
                if !match (key.0.get(1), &row.values[TOKEN]) {
                    (Some(KeyPart::Null), Value::Null) => true,
                    (Some(KeyPart::Bytes(key)), Value::Bytes(value)) => key == value,
                    _ => false,
                } {
                    continue;
                }
                let value = key
                    .0
                    .get(1)
                    .ok_or_else(|| invalid("Invalid graph property index key"))?
                    .clone();
                if value == KeyPart::Null {
                    state.invalid += 1;
                    continue;
                }
                if previous.as_ref() == Some(&value) {
                    count += 1;
                    if count == 2 {
                        state.duplicates += 1;
                    }
                } else {
                    previous = Some(value);
                    count = 1;
                }
            }
        }
        state.initialized = true;
        Ok(())
    }

    pub(super) fn check_property_validation(
        &self,
        def: &Definition,
        state: &PropertyValidation,
    ) -> Result<(), QueryError> {
        if state.invalid != 0 {
            let bound = Some(IndexBound {
                key: IndexKey(smallvec![KeyPart::UInt(def.element.id), KeyPart::Null]),
                inclusive: true,
            });
            let mut cursor = self.db.range_index_snapshot_cursor(
                &self.table,
                self.index(PROPERTY_KEY),
                bound.clone(),
                bound,
                self.current(),
            )?;
            loop {
                let (entries, _) = cursor.next_leaf_chunk(64)?;
                if entries.is_empty() {
                    break;
                }
                for (_, rid) in entries {
                    if let Some(row) = self.read_at(rid, self.current())? {
                        if row.values[TOKEN] == Value::Null {
                            if let Value::Json(bytes) = &row.values[PAYLOAD] {
                                if let Some(message) =
                                    crate::engine::json::to_serde(bytes)?.as_str()
                                {
                                    return Err(invalid(message));
                                }
                            }
                        }
                    }
                }
            }
            return Err(invalid("Graph index validation ledger is inconsistent"));
        }
        if def.spec.unique && state.duplicates != 0 {
            return Err(self.duplicate_property_error(def));
        }
        Ok(())
    }

    pub(super) fn sync_public_properties(
        &mut self,
        node: ElementRef,
        deleted: bool,
    ) -> Result<(), QueryError> {
        self.sync_property_change(node, deleted, None)
    }

    pub(super) fn sync_property_change(
        &mut self,
        node: ElementRef,
        deleted: bool,
        changed: Option<(&str, bool)>,
    ) -> Result<(), QueryError> {
        let definitions = self.write_indexes()?;
        if !definitions.iter().any(|d| d.spec.edge != node.node()) {
            return Ok(());
        }
        let mut changes = Vec::with_capacity(definitions.len());
        let mut locks = Vec::new();
        let source = GraphStore::new_internal(self.db, self.table.clone(), self.current())?;
        for def in definitions
            .iter()
            .filter(|def| def.spec.edge != node.node())
        {
            if changed.is_some_and(|(field, label)| {
                if label {
                    def.spec.label != field
                } else {
                    def.spec.property != field
                        && !def.spec.parts.iter().any(|(name, _)| name == field)
                }
            }) {
                continue;
            }
            let value = if deleted {
                None
            } else {
                source.candidate_property_value(node, &def.spec)?
            };
            if let Some((Value::Null, Value::Json(message))) = &value {
                return Err(invalid(
                    crate::engine::json::to_serde(message)?
                        .as_str()
                        .unwrap_or("Invalid graph property type"),
                ));
            }
            let old = self.property_record(def.element.id, node.id)?;
            if match (&old, &value) {
                (None, None) => true,
                (Some(old), Some((key, location))) => {
                    old.values[TOKEN] == *key && old.values[PAYLOAD] == *location
                }
                _ => false,
            } {
                continue;
            }
            if def.spec.unique {
                for key in old
                    .as_ref()
                    .map(|row| &row.values[TOKEN])
                    .into_iter()
                    .chain(value.as_ref().map(|v| &v.0))
                {
                    if let Value::Bytes(key) = key {
                        locks.push((
                            self.table.id,
                            PROPERTY_KEY,
                            IndexKey(smallvec![
                                KeyPart::UInt(def.element.id),
                                KeyPart::Bytes(key.clone())
                            ]),
                        ));
                    }
                }
            }
            changes.push((def, old, value));
        }
        self.db
            .lock_unique_keys_nonblocking(self.txn.txn_id, locks)?;
        for (def, old, value) in changes {
            if def.spec.unique {
                if let Some((Value::Bytes(key), _)) = &value {
                    if self
                        .property_nodes(def.element.id, key, self.current())?
                        .iter()
                        .any(|owner| owner.id != node.id)
                    {
                        return Err(self.duplicate_property_error(def));
                    }
                }
            }
            // The caller holds the node X lock. No other DML can replace
            // this owner's old entry during unique-key admission.
            self.apply_property_entry(
                def.element.id,
                node.id,
                old,
                value,
                &mut PropertyValidation::default(),
            )?;
        }
        Ok(())
    }
}
