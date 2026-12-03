use super::*;

pub(super) const WAL_CHECKPOINT_FILE_NAME: &str = ".wal.meta";
const NATIVE_TX_WAL_PREFIX: &[u8] = b"\x00WDTX\x01";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum TransactionWalOperation {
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
}

impl TransactionWalOperation {
    fn contains_binary(&self) -> bool {
        match self {
            Self::Upsert { payload, .. } => payload.contains_binary(),
            Self::BulkUpsert { records, .. } => records.iter().any(DocumentValue::contains_binary),
            Self::DeleteByFilter { filter, .. } => filter.contains_binary(),
            Self::DeleteById { .. } => false,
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
        let tx_id = Uuid::new_v4().simple().to_string();
        append_transaction_record(
            self.database_core,
            &TransactionWalRecord::Begin {
                tx_id: tx_id.clone(),
                operation,
                ts: now_secs(),
            },
        )?;

        let result = apply().and_then(|value| {
            self.harden_mutations()?;
            Ok(value)
        });

        if result.is_ok() {
            let _commit_entry = append_transaction_record(
                self.database_core,
                &TransactionWalRecord::Commit { tx_id },
            )?;
        } else {
            let _ = append_transaction_record(
                self.database_core,
                &TransactionWalRecord::Abort { tx_id },
            );
        }

        result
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
) -> Result<WalEntry> {
    let journal = journal_for_database(database_core)?;
    let serialized = record.to_wal_payload()?;
    let entry = journal.append(transaction_record_kind(record), "transaction", &serialized)?;
    let bytes_written = entry.to_bytes()?.len() as u64;
    {
        let db = read_lock(database_core)?;
        db.record_wal_activity(bytes_written, 1);
    }
    check_wal_thresholds(database_core)?;
    Ok(entry)
}

fn transaction_record_kind(record: &TransactionWalRecord) -> WalOperation {
    match record {
        TransactionWalRecord::Begin { operation, .. } => match operation {
            TransactionWalOperation::Upsert { .. } | TransactionWalOperation::BulkUpsert { .. } => {
                WalOperation::Upsert
            }
            TransactionWalOperation::DeleteById { .. }
            | TransactionWalOperation::DeleteByFilter { .. } => WalOperation::Delete,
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
