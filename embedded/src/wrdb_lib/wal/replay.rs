use super::transaction::{
    TransactionWalOperation, TransactionWalRecord, WAL_CHECKPOINT_FILE_NAME, checkpoint_sequence,
    flush_checkpoint, journal_for_database, wal_checkpoint_path,
};
use super::*;
use crate::AccessMode;

#[derive(Debug)]
pub struct RecoveryRequiredError {
    pub database_path: PathBuf,
}

impl std::fmt::Display for RecoveryRequiredError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Storage at {} requires WAL recovery. Open it with a ReadWrite engine to complete recovery",
            self.database_path.display()
        )
    }
}

impl std::error::Error for RecoveryRequiredError {}
pub(crate) trait WalReplayExecutor {
    fn replay_upsert(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        payload: DocumentValue,
        context: ExecutionContext<'_>,
    ) -> Result<()>;

    fn replay_bulk_upsert(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        records: Vec<DocumentValue>,
        context: ExecutionContext<'_>,
    ) -> Result<()>;

    fn replay_delete(
        database_core: &RwLock<Database>,
        pointer: &str,
        context: ExecutionContext<'_>,
    ) -> Result<()>;

    fn replay_delete_by_filter(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        filter: DocumentValue,
        context: ExecutionContext<'_>,
    ) -> Result<()>;

    fn replay_put_record(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        record: DocumentValue,
    ) -> Result<()>;

    fn replay_remove_record(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        record_key: &str,
    ) -> Result<()>;

    fn replay_mark_hidden_field(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        field_name: &str,
    ) -> Result<()>;

    fn replay_register_relationship_constraint(
        database_core: &RwLock<Database>,
        drawer_name: &str,
        field_name: &str,
        rule: Value,
    ) -> Result<()>;
}

pub(crate) fn recover_database<E>(database_core: &RwLock<Database>) -> Result<()>
where
    E: WalReplayExecutor,
{
    let journal = journal_for_database(database_core)?;
    if !journal.path().exists() {
        return Ok(());
    }

    let last_checkpoint_sequence =
        checkpoint_sequence(&wal_checkpoint_path(database_core)?, AccessMode::ReadWrite)?;
    let committed_operations = pending_committed_operations(
        journal.read_entries()?,
        last_checkpoint_sequence,
        AccessMode::ReadWrite,
    )?;

    if committed_operations.is_empty() {
        return Ok(());
    }

    for (_, operation) in committed_operations {
        replay_wal_operation::<E>(database_core, &operation)?;
    }

    flush_checkpoint(database_core)
}

pub(crate) fn finalize_database(database_core: &RwLock<Database>) -> Result<()> {
    let database = database_core
        .read()
        .map_err(|_| Error::other("Lock poisoned"))?;
    let path = database.storage_directory_path();
    if !path.try_exists()? {
        return Ok(());
    }

    let wal_path = path.join(WAL_FILE_NAME);
    let needs_checkpoint = match fs::metadata(&wal_path) {
        Ok(metadata) => metadata.len() != 0,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    read_only_pending_operations(&path)?;

    database.flush_all_drawers_metadata()?;
    drop(database);

    for entry in fs::read_dir(&path)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "drw")
        {
            OpenOptions::new()
                .write(true)
                .open(entry.path())?
                .sync_all()?;
        }
    }
    #[cfg(unix)]
    File::open(&path)?.sync_all()?;

    if needs_checkpoint {
        flush_checkpoint(database_core)?;
        #[cfg(unix)]
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn validate_read_only(database_path: &Path) -> Result<()> {
    if !read_only_pending_operations(database_path)?.is_empty() {
        return Err(Error::other(RecoveryRequiredError {
            database_path: database_path.to_path_buf(),
        }));
    }
    Ok(())
}

fn read_only_pending_operations(
    database_path: &Path,
) -> Result<Vec<(u64, TransactionWalOperation)>> {
    let checkpoint = checkpoint_sequence(
        &database_path.join(WAL_CHECKPOINT_FILE_NAME),
        AccessMode::ReadOnly,
    )?;
    let entries =
        super::format::read_entries(&database_path.join(WAL_FILE_NAME), AccessMode::ReadOnly)?;
    pending_committed_operations(entries, checkpoint, AccessMode::ReadOnly)
}

fn pending_committed_operations(
    entries: Vec<WalEntry>,
    last_checkpoint_sequence: u64,
    access_mode: AccessMode,
) -> Result<Vec<(u64, TransactionWalOperation)>> {
    let mut begun_transactions: HashMap<String, (u64, TransactionWalOperation)> = HashMap::new();
    let mut committed_transactions = HashSet::new();
    let mut aborted_transactions = HashSet::new();

    for entry in entries {
        if entry.sequence <= last_checkpoint_sequence {
            continue;
        }

        let record = match TransactionWalRecord::from_wal_payload(&entry.payload) {
            Ok(record) => record,
            Err(error) if access_mode == AccessMode::ReadOnly && entry.scope == "transaction" => {
                return Err(Error::new(ErrorKind::InvalidData, error));
            }
            Err(_) => continue,
        };

        match record {
            TransactionWalRecord::Begin {
                tx_id, operation, ..
            } => {
                begun_transactions.insert(tx_id, (entry.sequence, operation));
            }
            TransactionWalRecord::Commit { tx_id } => {
                committed_transactions.insert(tx_id);
            }
            TransactionWalRecord::Abort { tx_id } => {
                aborted_transactions.insert(tx_id);
            }
        }
    }

    if access_mode == AccessMode::ReadOnly
        && begun_transactions.keys().any(|tx_id| {
            !committed_transactions.contains(tx_id) && !aborted_transactions.contains(tx_id)
        })
    {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Incomplete transaction in WAL requires storage inspection",
        ));
    }

    let mut committed_operations = begun_transactions
        .into_iter()
        .filter(|(tx_id, _)| {
            committed_transactions.contains(tx_id) && !aborted_transactions.contains(tx_id)
        })
        .map(|(_, operation)| operation)
        .collect::<Vec<_>>();
    committed_operations.sort_by_key(|(sequence, _)| *sequence);

    Ok(committed_operations)
}

pub(super) fn replay_wal_operation<E>(
    database_core: &RwLock<Database>,
    operation: &TransactionWalOperation,
) -> Result<()>
where
    E: WalReplayExecutor,
{
    match operation {
        TransactionWalOperation::Upsert {
            drawer_name,
            payload,
            drawer_namespace,
        } => {
            let context = ExecutionContext {
                drawer_namespace: drawer_namespace.as_deref(),
            };
            E::replay_upsert(database_core, drawer_name, payload.clone(), context)?;
        }
        TransactionWalOperation::BulkUpsert {
            drawer_name,
            records,
            drawer_namespace,
        } => {
            let context = ExecutionContext {
                drawer_namespace: drawer_namespace.as_deref(),
            };
            E::replay_bulk_upsert(database_core, drawer_name, records.clone(), context)?;
        }
        TransactionWalOperation::DeleteById {
            pointer,
            drawer_namespace,
        } => {
            let context = ExecutionContext {
                drawer_namespace: drawer_namespace.as_deref(),
            };
            E::replay_delete(database_core, pointer, context)?;
        }
        TransactionWalOperation::DeleteByFilter {
            drawer_name,
            filter,
            drawer_namespace,
        } => {
            let context = ExecutionContext {
                drawer_namespace: drawer_namespace.as_deref(),
            };
            E::replay_delete_by_filter(database_core, drawer_name, filter.clone(), context)?;
        }
        TransactionWalOperation::PutRecord {
            drawer_name,
            record,
        } => {
            E::replay_put_record(database_core, drawer_name, record.clone())?;
        }
        TransactionWalOperation::RemoveRecord {
            drawer_name,
            record_key,
        } => {
            E::replay_remove_record(database_core, drawer_name, record_key)?;
        }
        TransactionWalOperation::MarkHiddenField {
            drawer_name,
            field_name,
        } => {
            E::replay_mark_hidden_field(database_core, drawer_name, field_name)?;
        }
        TransactionWalOperation::RegisterRelationshipConstraint {
            drawer_name,
            field_name,
            rule,
        } => {
            E::replay_register_relationship_constraint(
                database_core,
                drawer_name,
                field_name,
                rule.clone(),
            )?;
        }
        TransactionWalOperation::Batch { operations } => {
            for inner in operations {
                replay_wal_operation::<E>(database_core, inner)?;
            }
        }
    }

    Ok(())
}
