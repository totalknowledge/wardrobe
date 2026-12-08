use super::*;
use crate::wrdb_lib::drawer::DrawerMetadataSnapshot;

pub(super) const WAL_CHECKPOINT_FILE_NAME: &str = ".wal.meta";
const NATIVE_TX_WAL_PREFIX: &[u8] = b"\x00WDTX\x01";

#[derive(Clone, Debug)]
pub(crate) enum UndoEntry {
    Record {
        drawer_name: String,
        record_key: String,
        previous: Option<DocumentValue>,
    },
    Metadata {
        drawer_name: String,
        snapshot: DrawerMetadataSnapshot,
    },
    DrawerCreated {
        drawer_name: String,
    },
}

#[derive(Default, Debug)]
pub(crate) struct TransactionUndoLog {
    entries: Vec<UndoEntry>,
}

impl TransactionUndoLog {
    pub(crate) fn push(&mut self, entry: UndoEntry) {
        self.entries.push(entry);
    }

    pub(crate) fn rollback(mut self, database_core: &RwLock<Database>) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let mut first_error: Option<Error> = None;
        while let Some(entry) = self.entries.pop() {
            if let Err(error) = Self::apply_undo_entry(database_core, entry) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Err(error) = harden_database(database_core) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn apply_undo_entry(database_core: &RwLock<Database>, entry: UndoEntry) -> Result<()> {
        match entry {
            UndoEntry::Record {
                drawer_name,
                record_key,
                previous,
            } => {
                let drawer_opt = {
                    let mut db = write_lock(database_core)?;
                    db.active_drawer_or_load_from_disk(&drawer_name, "_id", Vec::new())?
                };
                let Some(drawer_handle) = drawer_opt else {
                    return Ok(());
                };
                match previous {
                    Some(old_record) => {
                        let (rel_constraints, delete_rules) = {
                            let mut drawer = write_lock(&drawer_handle)?;
                            let rel_constraints = drawer.relationship_constraints();
                            let delete_rules = drawer.delete_rules();
                            match drawer.put_record_exact(old_record.clone(), false)? {
                                Ok(_) => {}
                                Err(msg) => return Err(Error::new(ErrorKind::InvalidData, msg)),
                            }
                            (rel_constraints, delete_rules)
                        };
                        write_lock(database_core)?.replace_reverse_relationships_for_record(
                            &drawer_name,
                            &record_key,
                            &old_record,
                            &rel_constraints,
                            &delete_rules,
                        )?;
                        read_lock(database_core)?.mark_drawer_mutated(&drawer_name);
                    }
                    None => {
                        let _ = write_lock(&drawer_handle)?.delete_by_primary_key(&record_key)?;
                        write_lock(database_core)?.remove_reverse_relationships_for_record_keys(
                            &drawer_name,
                            &[record_key],
                        )?;
                        read_lock(database_core)?.mark_drawer_mutated(&drawer_name);
                    }
                }
                Ok(())
            }
            UndoEntry::Metadata {
                drawer_name,
                snapshot,
            } => {
                let drawer_opt = {
                    let mut db = write_lock(database_core)?;
                    db.active_drawer_or_load_from_disk(&drawer_name, "_id", Vec::new())?
                };
                if let Some(drawer_handle) = drawer_opt {
                    write_lock(&drawer_handle)?.restore_metadata_snapshot(snapshot)?;
                    read_lock(database_core)?.mark_drawer_mutated(&drawer_name);
                }
                Ok(())
            }
            UndoEntry::DrawerCreated { drawer_name } => {
                write_lock(database_core)?.remove_drawer_and_files(&drawer_name)
            }
        }
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct TransactionSession {
    pub(crate) tx_id: String,
    pub(crate) base_version: u64,
    pub(crate) staging_db: RwLock<Database>,
    pub(crate) operations: Vec<TransactionWalOperation>,
    pub(crate) touched_drawers: HashSet<String>,
    _temp_dir: TempDirGuard,
}

impl TransactionSession {
    pub(crate) fn begin(live_db: &RwLock<Database>) -> Result<Self> {
        {
            let db = read_lock(live_db)?;
            db.flush_all_drawers_for_snapshot()?;
        }
        let tx_id = Uuid::new_v4().simple().to_string();
        let temp_dir = std::env::temp_dir().join(format!("wardrobe_tx_{tx_id}"));
        let guard = TempDirGuard(temp_dir.clone());
        let (base_version, staging_db) = {
            let db = read_lock(live_db)?;
            let base_version = db.commit_version();
            let staging = Database::initialize_staging_copy(&db, &temp_dir)?;
            (base_version, staging)
        };
        Ok(Self {
            tx_id,
            base_version,
            staging_db: RwLock::new(staging_db),
            operations: Vec::new(),
            touched_drawers: HashSet::new(),
            _temp_dir: guard,
        })
    }

    pub(crate) fn run_staged_step<T, F>(&mut self, step: F) -> Result<T>
    where
        F: FnOnce(&RwLock<Database>) -> Result<T>,
    {
        let undo_arc = read_lock(&self.staging_db)?.active_undo();
        let recorder_arc = read_lock(&self.staging_db)?.mutation_recorder();
        {
            let mut undo_guard = undo_arc
                .lock()
                .map_err(|_| Error::other("Staging transaction undo lock poisoned"))?;
            *undo_guard = Some(TransactionUndoLog::default());
        }
        {
            let mut rec_guard = recorder_arc
                .lock()
                .map_err(|_| Error::other("Staging mutation recorder lock poisoned"))?;
            *rec_guard = Some(Vec::new());
        }

        let result = step(&self.staging_db);

        let undo_log = undo_arc.lock().ok().and_then(|mut g| g.take());
        let recorded = recorder_arc.lock().ok().and_then(|mut g| g.take()).unwrap_or_default();

        match result {
            Ok(value) => {
                for op in &recorded {
                    if let Some(drawer) = op.target_drawer_name() {
                        self.touched_drawers.insert(drawer.to_string());
                    }
                }
                self.operations.extend(recorded);
                Ok(value)
            }
            Err(error) => {
                if let Some(undo_log) = undo_log {
                    let _ = undo_log.rollback(&self.staging_db);
                }
                Err(error)
            }
        }
    }

    pub(crate) fn commit_to<F>(self, live_db: &RwLock<Database>, apply_ops: F) -> Result<()>
    where
        F: FnOnce(&RwLock<Database>, &[TransactionWalOperation]) -> Result<()>,
    {
        if self.operations.is_empty() {
            return Ok(());
        }
        let tx_lock = read_lock(live_db)?.write_tx_lock();
        let _tx_guard = tx_lock
            .lock()
            .map_err(|_| Error::other("Wardrobe write transaction lock poisoned"))?;
        self.commit_locked_to(live_db, apply_ops)
    }

    pub(crate) fn commit_locked_to<F>(self, live_db: &RwLock<Database>, apply_ops: F) -> Result<()>
    where
        F: FnOnce(&RwLock<Database>, &[TransactionWalOperation]) -> Result<()>,
    {
        if self.operations.is_empty() {
            return Ok(());
        }
        let current_version = read_lock(live_db)?.commit_version();
        if current_version != self.base_version {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "Transaction conflict: storage was modified concurrently; retry transaction",
            ));
        }
        let wal_operation = if self.operations.len() == 1 {
            self.operations[0].clone()
        } else {
            TransactionWalOperation::Batch {
                operations: self.operations.clone(),
            }
        };
        let ops = &self.operations;
        TransactionCoordinator::new(live_db)
            .commit_locked_with_id(self.tx_id.clone(), wal_operation, || apply_ops(live_db, ops))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum TransactionWalOperation {
    Upsert {
        drawer_name: String,
        payload: DocumentValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drawer_namespace: Option<String>,
    },
    BulkUpsert {
        drawer_name: String,
        records: Vec<DocumentValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drawer_namespace: Option<String>,
    },
    DeleteById {
        pointer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drawer_namespace: Option<String>,
    },
    DeleteByFilter {
        drawer_name: String,
        filter: DocumentValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drawer_namespace: Option<String>,
    },
    PutRecord {
        drawer_name: String,
        record: DocumentValue,
    },
    RemoveRecord {
        drawer_name: String,
        record_key: String,
    },
    MarkHiddenField {
        drawer_name: String,
        field_name: String,
    },
    RegisterRelationshipConstraint {
        drawer_name: String,
        field_name: String,
        rule: Value,
    },
    Batch {
        operations: Vec<TransactionWalOperation>,
    },
}

impl TransactionWalOperation {
    pub(crate) fn target_drawer_name(&self) -> Option<&str> {
        match self {
            Self::Upsert { drawer_name, .. }
            | Self::BulkUpsert { drawer_name, .. }
            | Self::DeleteByFilter { drawer_name, .. }
            | Self::PutRecord { drawer_name, .. }
            | Self::RemoveRecord { drawer_name, .. }
            | Self::MarkHiddenField { drawer_name, .. }
            | Self::RegisterRelationshipConstraint { drawer_name, .. } => Some(drawer_name.as_str()),
            Self::DeleteById { .. } | Self::Batch { .. } => None,
        }
    }

    fn contains_binary(&self) -> bool {
        match self {
            Self::Upsert { payload, .. } => payload.contains_binary(),
            Self::BulkUpsert { records, .. } => records.iter().any(DocumentValue::contains_binary),
            Self::DeleteByFilter { filter, .. } => filter.contains_binary(),
            Self::PutRecord { record, .. } => record.contains_binary(),
            Self::Batch { operations } => operations.iter().any(Self::contains_binary),
            Self::DeleteById { .. }
            | Self::RemoveRecord { .. }
            | Self::MarkHiddenField { .. }
            | Self::RegisterRelationshipConstraint { .. } => false,
        }
    }

    fn to_document_value(&self) -> DocumentValue {
        let mut map = DocumentMap::new();
        match self {
            Self::Upsert {
                drawer_name,
                payload,
                drawer_namespace,
            } => {
                map.insert("type".to_string(), DocumentValue::from("upsert"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("payload".to_string(), payload.clone());
                if let Some(ns) = drawer_namespace {
                    map.insert("drawer_namespace".to_string(), DocumentValue::from(ns.clone()));
                }
            }
            Self::BulkUpsert {
                drawer_name,
                records,
                drawer_namespace,
            } => {
                map.insert("type".to_string(), DocumentValue::from("bulk_upsert"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("records".to_string(), DocumentValue::Array(records.clone()));
                if let Some(ns) = drawer_namespace {
                    map.insert("drawer_namespace".to_string(), DocumentValue::from(ns.clone()));
                }
            }
            Self::DeleteById {
                pointer,
                drawer_namespace,
            } => {
                map.insert("type".to_string(), DocumentValue::from("delete_by_id"));
                map.insert("pointer".to_string(), DocumentValue::from(pointer.clone()));
                if let Some(ns) = drawer_namespace {
                    map.insert("drawer_namespace".to_string(), DocumentValue::from(ns.clone()));
                }
            }
            Self::DeleteByFilter {
                drawer_name,
                filter,
                drawer_namespace,
            } => {
                map.insert("type".to_string(), DocumentValue::from("delete_by_filter"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("filter".to_string(), filter.clone());
                if let Some(ns) = drawer_namespace {
                    map.insert("drawer_namespace".to_string(), DocumentValue::from(ns.clone()));
                }
            }
            Self::PutRecord {
                drawer_name,
                record,
            } => {
                map.insert("type".to_string(), DocumentValue::from("put_record"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("record".to_string(), record.clone());
            }
            Self::RemoveRecord {
                drawer_name,
                record_key,
            } => {
                map.insert("type".to_string(), DocumentValue::from("remove_record"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("record_key".to_string(), DocumentValue::from(record_key.clone()));
            }
            Self::MarkHiddenField {
                drawer_name,
                field_name,
            } => {
                map.insert("type".to_string(), DocumentValue::from("mark_hidden_field"));
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("field_name".to_string(), DocumentValue::from(field_name.clone()));
            }
            Self::RegisterRelationshipConstraint {
                drawer_name,
                field_name,
                rule,
            } => {
                map.insert(
                    "type".to_string(),
                    DocumentValue::from("register_relationship_constraint"),
                );
                map.insert("drawer_name".to_string(), DocumentValue::from(drawer_name.clone()));
                map.insert("field_name".to_string(), DocumentValue::from(field_name.clone()));
                map.insert("rule".to_string(), DocumentValue::from(rule.clone()));
            }
            Self::Batch { operations } => {
                map.insert("type".to_string(), DocumentValue::from("batch"));
                map.insert(
                    "operations".to_string(),
                    DocumentValue::Array(
                        operations
                            .iter()
                            .map(TransactionWalOperation::to_document_value)
                            .collect(),
                    ),
                );
            }
        }
        DocumentValue::Object(map)
    }

    fn from_document_value(value: DocumentValue) -> Result<Self> {
        let DocumentValue::Object(mut map) = value else {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "WAL operation must be an object",
            ));
        };
        let op_type = map
            .remove("type")
            .and_then(|v| v.as_str().map(str::to_string))
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "WAL operation missing 'type'"))?;
        let drawer_namespace = match map.remove("drawer_namespace") {
            Some(DocumentValue::String(ns)) => Some(ns),
            Some(DocumentValue::Null) | None => None,
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "WAL drawer_namespace must be a string",
                ));
            }
        };
        match op_type.as_str() {
            "upsert" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(ErrorKind::InvalidData, "WAL upsert missing drawer_name")
                    })?;
                let payload = map.remove("payload").ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "WAL upsert missing payload")
                })?;
                Ok(Self::Upsert {
                    drawer_name,
                    payload,
                    drawer_namespace,
                })
            }
            "bulk_upsert" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL bulk_upsert missing drawer_name",
                        )
                    })?;
                let Some(DocumentValue::Array(records)) = map.remove("records") else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "WAL bulk_upsert missing records array",
                    ));
                };
                Ok(Self::BulkUpsert {
                    drawer_name,
                    records,
                    drawer_namespace,
                })
            }
            "delete_by_id" => {
                let pointer = map
                    .remove("pointer")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(ErrorKind::InvalidData, "WAL delete_by_id missing pointer")
                    })?;
                Ok(Self::DeleteById {
                    pointer,
                    drawer_namespace,
                })
            }
            "delete_by_filter" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL delete_by_filter missing drawer_name",
                        )
                    })?;
                let filter = map.remove("filter").ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "WAL delete_by_filter missing filter")
                })?;
                Ok(Self::DeleteByFilter {
                    drawer_name,
                    filter,
                    drawer_namespace,
                })
            }
            "put_record" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(ErrorKind::InvalidData, "WAL put_record missing drawer_name")
                    })?;
                let record = map.remove("record").ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "WAL put_record missing record")
                })?;
                Ok(Self::PutRecord {
                    drawer_name,
                    record,
                })
            }
            "remove_record" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL remove_record missing drawer_name",
                        )
                    })?;
                let record_key = map
                    .remove("record_key")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL remove_record missing record_key",
                        )
                    })?;
                Ok(Self::RemoveRecord {
                    drawer_name,
                    record_key,
                })
            }
            "mark_hidden_field" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL mark_hidden_field missing drawer_name",
                        )
                    })?;
                let field_name = map
                    .remove("field_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL mark_hidden_field missing field_name",
                        )
                    })?;
                Ok(Self::MarkHiddenField {
                    drawer_name,
                    field_name,
                })
            }
            "register_relationship_constraint" => {
                let drawer_name = map
                    .remove("drawer_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL register_relationship_constraint missing drawer_name",
                        )
                    })?;
                let field_name = map
                    .remove("field_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "WAL register_relationship_constraint missing field_name",
                        )
                    })?;
                let rule_doc = map.remove("rule").ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidData,
                        "WAL register_relationship_constraint missing rule",
                    )
                })?;
                let rule = rule_doc.to_json_value()?;
                Ok(Self::RegisterRelationshipConstraint {
                    drawer_name,
                    field_name,
                    rule,
                })
            }
            "batch" => {
                let Some(DocumentValue::Array(items)) = map.remove("operations") else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "WAL batch missing operations array",
                    ));
                };
                let mut operations = Vec::with_capacity(items.len());
                for item in items {
                    operations.push(Self::from_document_value(item)?);
                }
                Ok(Self::Batch { operations })
            }
            other => Err(Error::new(
                ErrorKind::InvalidData,
                format!("Unsupported WAL operation type '{other}'"),
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum TransactionWalRecord {
    Begin {
        tx_id: String,
        operation: TransactionWalOperation,
        #[serde(default)]
        ts: u64,
    },
    Commit {
        tx_id: String,
    },
    Abort {
        tx_id: String,
    },
}

impl TransactionWalRecord {
    pub(super) fn to_wal_payload(&self) -> Result<Vec<u8>> {
        if let Self::Begin {
            tx_id,
            operation,
            ts,
        } = self
            && operation.contains_binary()
        {
            let mut map = DocumentMap::new();
            map.insert("event".to_string(), DocumentValue::from("begin"));
            map.insert("tx_id".to_string(), DocumentValue::from(tx_id.clone()));
            map.insert("operation".to_string(), operation.to_document_value());
            map.insert("ts".to_string(), DocumentValue::UInt64(*ts));
            let mut encoded = Vec::with_capacity(NATIVE_TX_WAL_PREFIX.len() + 64);
            encoded.extend_from_slice(NATIVE_TX_WAL_PREFIX);
            serialize_native_value(&DocumentValue::Object(map), &mut encoded)?;
            return Ok(encoded);
        }
        serde_json::to_vec(self).map_err(|error| Error::new(ErrorKind::InvalidData, error))
    }

    pub(super) fn from_wal_payload(payload: &[u8]) -> Result<Self> {
        if let Some(encoded) = payload.strip_prefix(NATIVE_TX_WAL_PREFIX) {
            let mut offset = 0;
            let value = deserialize_native_value(encoded, &mut offset)?;
            if offset != encoded.len() {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "Native WAL transaction payload contains trailing bytes",
                ));
            }
            let DocumentValue::Object(mut map) = value else {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "Native WAL transaction record must be an object",
                ));
            };
            let event = map
                .remove("event")
                .and_then(|v| v.as_str().map(str::to_string))
                .ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "Native WAL record missing 'event'")
                })?;
            let tx_id = map
                .remove("tx_id")
                .and_then(|v| v.as_str().map(str::to_string))
                .ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "Native WAL record missing 'tx_id'")
                })?;
            return match event.as_str() {
                "begin" => {
                    let operation_val = map.remove("operation").ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidData,
                            "Native WAL begin record missing 'operation'",
                        )
                    })?;
                    let ts = map
                        .remove("ts")
                        .and_then(|v| v.as_u64())
                        .unwrap_or_default();
                    Ok(Self::Begin {
                        tx_id,
                        operation: TransactionWalOperation::from_document_value(operation_val)?,
                        ts,
                    })
                }
                "commit" => Ok(Self::Commit { tx_id }),
                "abort" => Ok(Self::Abort { tx_id }),
                other => Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("Unknown native WAL event '{other}'"),
                )),
            };
        }
        serde_json::from_slice(payload).map_err(|error| Error::new(ErrorKind::InvalidData, error))
    }
}

pub(crate) struct TransactionCoordinator<'a> {
    database_core: &'a RwLock<Database>,
}

impl<'a> TransactionCoordinator<'a> {
    pub(crate) fn new(database_core: &'a RwLock<Database>) -> Self {
        Self { database_core }
    }

    fn commit<T, F>(&self, operation: TransactionWalOperation, apply: F) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        let tx_lock = read_lock(self.database_core)?.write_tx_lock();
        let _tx_guard = tx_lock
            .lock()
            .map_err(|_| Error::other("Wardrobe write transaction lock poisoned"))?;
        let tx_id = Uuid::new_v4().simple().to_string();
        self.commit_locked_with_id(tx_id, operation, apply)
    }

    pub(crate) fn commit_locked_with_id<T, F>(
        &self,
        tx_id: String,
        operation: TransactionWalOperation,
        apply: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        let undo_arc = read_lock(self.database_core)?.active_undo();
        {
            let mut undo_guard = undo_arc
                .lock()
                .map_err(|_| Error::other("Wardrobe transaction undo lock poisoned"))?;
            *undo_guard = Some(TransactionUndoLog::default());
        }

        if let Err(error) = append_transaction_record(
            self.database_core,
            &TransactionWalRecord::Begin {
                tx_id: tx_id.clone(),
                operation,
                ts: now_secs(),
            },
            false,
        ) {
            let _ = undo_arc.lock().ok().and_then(|mut g| g.take());
            return Err(error);
        }

        let result = apply().and_then(|value| {
            self.harden_mutations()?;
            Ok(value)
        });

        let undo_log = undo_arc.lock().ok().and_then(|mut g| g.take());

        match result {
            Ok(value) => {
                let _commit_entry = append_transaction_record(
                    self.database_core,
                    &TransactionWalRecord::Commit { tx_id },
                    true,
                )?;
                read_lock(self.database_core)?.bump_commit_version();
                Ok(value)
            }
            Err(error) => {
                if let Some(undo_log) = undo_log {
                    let _ = undo_log.rollback(self.database_core);
                }
                let _ = append_transaction_record(
                    self.database_core,
                    &TransactionWalRecord::Abort { tx_id },
                    true,
                );
                Err(error)
            }
        }
    }

    fn harden_mutations(&self) -> Result<()> {
        harden_database(self.database_core)
    }

    pub(crate) fn harden_writer(writer: &mut DatabaseWriter) -> Result<()> {
        let file = writer.file_handle_mut();
        file.flush()?;
        file.flush()
    }
}

pub(crate) fn run_upsert_transaction<T, F>(
    database_core: &RwLock<Database>,
    drawer_name: &str,
    payload: &DocumentValue,
    context: ExecutionContext<'_>,
    apply: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let operation = TransactionWalOperation::Upsert {
        drawer_name: drawer_name.to_string(),
        payload: payload.clone(),
        drawer_namespace: context.drawer_namespace.map(str::to_string),
    };
    run_transaction(database_core, operation, apply)
}

pub(crate) fn run_bulk_upsert_transaction<T, F>(
    database_core: &RwLock<Database>,
    drawer_name: &str,
    records: &[DocumentValue],
    context: ExecutionContext<'_>,
    apply: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let operation = TransactionWalOperation::BulkUpsert {
        drawer_name: drawer_name.to_string(),
        records: records.to_vec(),
        drawer_namespace: context.drawer_namespace.map(str::to_string),
    };
    run_transaction(database_core, operation, apply)
}

pub(crate) fn run_delete_transaction<T, F>(
    database_core: &RwLock<Database>,
    pointer: &str,
    context: ExecutionContext<'_>,
    apply: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let operation = TransactionWalOperation::DeleteById {
        pointer: pointer.to_string(),
        drawer_namespace: context.drawer_namespace.map(str::to_string),
    };
    run_transaction(database_core, operation, apply)
}

pub(crate) fn run_delete_by_filter_transaction<T, F>(
    database_core: &RwLock<Database>,
    drawer_name: &str,
    filter: &DocumentValue,
    context: ExecutionContext<'_>,
    apply: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let operation = TransactionWalOperation::DeleteByFilter {
        drawer_name: drawer_name.to_string(),
        filter: filter.clone(),
        drawer_namespace: context.drawer_namespace.map(str::to_string),
    };
    run_transaction(database_core, operation, apply)
}

fn run_transaction<T, F>(
    database_core: &RwLock<Database>,
    operation: TransactionWalOperation,
    apply: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    TransactionCoordinator::new(database_core).commit(operation, apply)
}

fn append_transaction_record(
    database_core: &RwLock<Database>,
    record: &TransactionWalRecord,
    allow_checkpoint: bool,
) -> Result<WalEntry> {
    let journal = journal_for_database(database_core)?;
    let serialized = record.to_wal_payload()?;
    let entry = journal.append(transaction_record_kind(record), "transaction", &serialized)?;
    let bytes_written = entry.to_bytes()?.len() as u64;
    {
        let db = read_lock(database_core)?;
        db.record_wal_activity(bytes_written, 1);
    }
    if allow_checkpoint {
        check_wal_thresholds(database_core)?;
    }
    Ok(entry)
}

fn transaction_record_kind(record: &TransactionWalRecord) -> WalOperation {
    match record {
        TransactionWalRecord::Begin { operation, .. } => match operation {
            TransactionWalOperation::Upsert { .. }
            | TransactionWalOperation::BulkUpsert { .. }
            | TransactionWalOperation::PutRecord { .. }
            | TransactionWalOperation::Batch { .. } => WalOperation::Upsert,
            TransactionWalOperation::DeleteById { .. }
            | TransactionWalOperation::DeleteByFilter { .. }
            | TransactionWalOperation::RemoveRecord { .. } => WalOperation::Delete,
            TransactionWalOperation::MarkHiddenField { .. }
            | TransactionWalOperation::RegisterRelationshipConstraint { .. } => {
                WalOperation::Define
            }
        },
        TransactionWalRecord::Commit { .. } | TransactionWalRecord::Abort { .. } => {
            WalOperation::Maintenance
        }
    }
}

fn check_wal_thresholds(database_core: &RwLock<Database>) -> Result<()> {
    let (bytes, ops) = read_lock(database_core)?.get_wal_counters();
    let (threshold_bytes, threshold_ops) = read_lock(database_core)?.wal_thresholds();
    if bytes >= threshold_bytes || ops >= threshold_ops {
        flush_checkpoint(database_core)?;
    }
    Ok(())
}

fn harden_database(database_core: &RwLock<Database>) -> Result<()> {
    let mutated_drawers = {
        let db = read_lock(database_core)?;
        db.take_mutated_drawers()
    };
    for name in mutated_drawers {
        if let Some(drawer) = read_lock(database_core)?.get_drawer(&name) {
            let mut guard = write_lock(&drawer)?;
            guard.commit()?;
        }
    }

    Ok(())
}

pub(super) fn flush_checkpoint(database_core: &RwLock<Database>) -> Result<()> {
    journal_for_database(database_core)?;
    let wal_path = wal_path(database_core)?;
    if let Some(parent) = wal_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let wal_handle = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&wal_path)?;
    wal_handle.sync_all()?;

    let last_sequence = WalJournal::at_database_path(database_path(database_core)?)
        .verify()?
        .last_sequence
        .unwrap_or(0);

    let drawers = read_lock(database_core)?.get_all_drawers();
    for (_name, drawer) in drawers {
        let mut guard = write_lock(&drawer)?;
        guard.checkpoint()?;
    }

    let checkpoint_path = wal_checkpoint_path(database_core)?;
    let checkpoint_body = serde_json::json!({"last_checkpoint": now_secs(), "last_checkpoint_sequence": last_sequence});
    let serialized = serde_json::to_vec(&checkpoint_body)?;
    fs::write(&checkpoint_path, &serialized)?;
    let meta_f = OpenOptions::new().write(true).open(&checkpoint_path)?;
    meta_f.sync_all()?;

    wal_handle.set_len(0)?;
    wal_handle.sync_all()?;

    read_lock(database_core)?.reset_wal_counters();

    Ok(())
}

pub(super) fn journal_for_database(database_core: &RwLock<Database>) -> Result<WalJournal> {
    let db = read_lock(database_core)?;
    db.wal_journal.clone().ok_or_else(|| {
        Error::new(
            ErrorKind::ReadOnlyFilesystem,
            "ReadOnly database cannot write WAL",
        )
    })
}

pub(super) fn checkpoint_sequence(
    checkpoint_path: &Path,
    access_mode: crate::AccessMode,
) -> Result<u64> {
    let contents = match fs::read_to_string(checkpoint_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let sequence = serde_json::from_str::<Value>(&contents)
        .ok()
        .and_then(|value| {
            value
                .get("last_checkpoint_sequence")
                .and_then(Value::as_u64)
        });
    if sequence.is_none() && access_mode == crate::AccessMode::ReadOnly {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("Invalid WAL checkpoint at {}", checkpoint_path.display()),
        ));
    }
    Ok(sequence.unwrap_or(0))
}

fn wal_path(database_core: &RwLock<Database>) -> Result<PathBuf> {
    Ok(database_path(database_core)?.join(WAL_FILE_NAME))
}

pub(super) fn wal_checkpoint_path(database_core: &RwLock<Database>) -> Result<PathBuf> {
    Ok(database_path(database_core)?.join(WAL_CHECKPOINT_FILE_NAME))
}

fn database_path(database_core: &RwLock<Database>) -> Result<PathBuf> {
    Ok(read_lock(database_core)?.storage_directory_path())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_lock<T>(lock: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>> {
    lock.read()
        .map_err(|_| Error::other("Wardrobe WAL lock was poisoned during read"))
}

fn write_lock<T>(lock: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>> {
    lock.write()
        .map_err(|_| Error::other("Wardrobe WAL lock was poisoned during write"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_records_round_trip_all_batch_and_concrete_operations() {
        let mut binary_doc = DocumentMap::new();
        binary_doc.insert("_id".to_string(), DocumentValue::from("b1"));
        binary_doc.insert("blob".to_string(), DocumentValue::binary(vec![1, 2, 3, 4]));

        let batch_op = TransactionWalOperation::Batch {
            operations: vec![
                TransactionWalOperation::MarkHiddenField {
                    drawer_name: "items".to_string(),
                    field_name: "parent_id".to_string(),
                },
                TransactionWalOperation::RegisterRelationshipConstraint {
                    drawer_name: "orders".to_string(),
                    field_name: "items".to_string(),
                    rule: serde_json::json!({"type": "1:M", "target_drawer": "items"}),
                },
                TransactionWalOperation::PutRecord {
                    drawer_name: "blobs".to_string(),
                    record: DocumentValue::Object(binary_doc.clone()),
                },
                TransactionWalOperation::RemoveRecord {
                    drawer_name: "blobs".to_string(),
                    record_key: "old".to_string(),
                },
                TransactionWalOperation::Upsert {
                    drawer_name: "items".to_string(),
                    payload: DocumentValue::Object(binary_doc.clone()),
                    drawer_namespace: Some("ns".to_string()),
                },
                TransactionWalOperation::BulkUpsert {
                    drawer_name: "items".to_string(),
                    records: vec![DocumentValue::Object(binary_doc)],
                    drawer_namespace: Some("ns".to_string()),
                },
                TransactionWalOperation::DeleteById {
                    pointer: "@items:1".to_string(),
                    drawer_namespace: Some("ns".to_string()),
                },
                TransactionWalOperation::DeleteByFilter {
                    drawer_name: "items".to_string(),
                    filter: DocumentValue::from(serde_json::json!({"tag": "x"})),
                    drawer_namespace: Some("ns".to_string()),
                },
            ],
        };

        let begin = TransactionWalRecord::Begin {
            tx_id: "tx-bin".to_string(),
            operation: batch_op,
            ts: 42,
        };
        let encoded = begin.to_wal_payload().expect("native binary WAL encodes");
        let decoded = TransactionWalRecord::from_wal_payload(&encoded).expect("decodes");
        assert!(matches!(decoded, TransactionWalRecord::Begin { .. }));

        let commit = TransactionWalRecord::Commit {
            tx_id: "tx-bin".to_string(),
        };
        let abort = TransactionWalRecord::Abort {
            tx_id: "tx-bin".to_string(),
        };
        assert!(matches!(
            TransactionWalRecord::from_wal_payload(&commit.to_wal_payload().unwrap()).unwrap(),
            TransactionWalRecord::Commit { .. }
        ));
        assert!(matches!(
            TransactionWalRecord::from_wal_payload(&abort.to_wal_payload().unwrap()).unwrap(),
            TransactionWalRecord::Abort { .. }
        ));
    }
}
