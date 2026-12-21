use crate::wrdb_lib::application_logging::{
    ApplicationLogEvent, ApplicationLogLevel, emit_application_log,
};
use crate::wrdb_lib::catalog::{backup, diagnostics};
use crate::wrdb_lib::config::WardrobeConfig;
use crate::wrdb_lib::core::storage_format::DocumentValue;
use crate::wrdb_lib::database::Database;
use crate::wrdb_lib::drawer::VacuumReport;
use crate::wrdb_lib::registry::CatalogRegistry;
use crate::wrdb_lib::routing::{DatabaseRoute, ExecutionContext};
use crate::wrdb_lib::storage_lock::{self, StorageRootLockGuard};
use crate::wrdb_lib::revisions::RevisionStore;
use crate::wrdb_lib::wal::{self, DurabilityPolicy, WalJournal, WalVerification};
use crate::{AccessMode, CommandAccess};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

#[path = "wrdb_lib/access_control.rs"]
mod access_control;
#[path = "wrdb_lib/boundary_execution.rs"]
mod boundary_execution;
#[path = "wrdb_lib/database_execution.rs"]
mod database_execution;

pub use crate::wrdb_lib::command::{
    AlterRequest, BackupArchive, BackupArchiveFile, BatchResult, CheckEntry, CheckReport, Command,
    CommandResult, CompactMode, CompactRequest, CreateRequest, CreateResult, DeleteResult,
    DrawerInspectionMetrics, DropRequest, FilterInput, InspectResult, OperationFilter,
    OperationOptions, PaginatedReadResult, PaginationMetadata, PayloadInput, PermissionRequest,
    PermissionScopeDescriptor, ReadResult, RestoreReport, ReturnShape, StatusRequest,
    StatusRequestOutput, StorageDiagnosis, TransactionResult, TransactionStatus,
    TypedStatusRequest, UpsertResult,
};
pub use crate::wrdb_lib::query::{OrderDirection, QueryModifiers};
pub use crate::wrdb_lib::storage::{
    StorageCoordinate, StorageInventory, StorageLocator, StorageScope,
};

pub(crate) enum TransactionTarget {
    Root,
    Routed(Arc<RwLock<Database>>),
}

pub(crate) struct ActiveTransaction {
    pub(crate) session: wal::TransactionSession,
    pub(crate) target: TransactionTarget,
    pub(crate) drawer_namespace: Option<String>,
    pub(crate) catalog_schema: Option<(String, String, PathBuf)>,
}

pub struct WardrobeEngine {
    root_directory: PathBuf,
    access_mode: AccessMode,
    registry: RwLock<CatalogRegistry>,
    database_core: RwLock<Database>,
    routed_databases: RwLock<HashMap<DatabaseRoute, Arc<RwLock<Database>>>>,
    active_transactions: Mutex<HashMap<String, ActiveTransaction>>,
    max_cached_drawers: Option<usize>,
    wal_size_threshold_bytes: u64,
    wal_ops_threshold_count: u64,
    durability_policy: DurabilityPolicy,
    logical_wal_journals: RwLock<HashMap<PathBuf, WalJournal>>,
    revisions: Mutex<RevisionStore>,
    server_lock: StorageRootLockGuard,
}

#[derive(Debug, Clone)]
pub struct WardrobeEngineBuilder {
    config: WardrobeConfig,
}

#[derive(Debug, Clone)]
pub(crate) enum PointerTarget {
    Full(String),
    Local(String),
}

#[derive(Debug, Default)]
pub(crate) struct OperationSelection {
    pub(crate) drawer_name: Option<String>,
    pub(crate) query: Option<DocumentValue>,
    pub(crate) pointers: Vec<PointerTarget>,
}

impl OperationSelection {
    pub(crate) fn from_filter(filter: OperationFilter) -> Result<Self> {
        let mut selection = Self::default();
        selection.merge_filter(filter)?;
        Ok(selection)
    }

    fn merge_filter(&mut self, filter: OperationFilter) -> Result<()> {
        match filter {
            OperationFilter::None => Ok(()),
            OperationFilter::Drawer(drawer_name) => self.merge_drawer(drawer_name),
            OperationFilter::Pointer(pointer) => self.merge_pointer(pointer),
            OperationFilter::Query(query) => self.merge_query(query),
            OperationFilter::Many(filters) => {
                for filter in filters {
                    self.merge_filter(filter)?;
                }
                Ok(())
            }
        }
    }

    fn merge_drawer(&mut self, drawer_name: String) -> Result<()> {
        let drawer_name = drawer_name.trim_start_matches('@').to_string();
        match &self.drawer_name {
            Some(existing) if existing != &drawer_name => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("conflicting drawer filters '{existing}' and '{drawer_name}'"),
            )),
            Some(_) => Ok(()),
            None => {
                self.drawer_name = Some(drawer_name);
                Ok(())
            }
        }
    }

    fn merge_pointer(&mut self, pointer: String) -> Result<()> {
        if pointer.starts_with('@') && !pointer.contains(':') {
            return self.merge_drawer(pointer.trim_start_matches('@').to_string());
        }
        match crate::wrdb_lib::pointer::parse_pointer(&pointer) {
            Ok((drawer_name, record_key)) => {
                self.merge_drawer(drawer_name.clone())?;
                self.pointers.push(PointerTarget::Full(
                    crate::wrdb_lib::pointer::format_pointer(&drawer_name, &record_key),
                ));
            }
            Err(_) => self.pointers.push(PointerTarget::Local(pointer)),
        }
        Ok(())
    }

    fn merge_query(&mut self, query: DocumentValue) -> Result<()> {
        if query == DocumentValue::Null {
            return Ok(());
        }
        if self.query.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "operation filters may contain only one query object",
            ));
        }
        self.query = Some(query);
        Ok(())
    }

    pub(crate) fn required_drawer(&self, operation_name: &str) -> Result<String> {
        self.drawer_name.clone().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("{operation_name} requires a drawer filter"),
            )
        })
    }

    pub(crate) fn resolved_pointers(&self) -> Result<Vec<String>> {
        self.pointers
            .iter()
            .map(|pointer| match pointer {
                PointerTarget::Full(pointer) => Ok(pointer.clone()),
                PointerTarget::Local(record_key) => {
                    let drawer_name = self.required_drawer("local pointer resolution")?;
                    Ok(crate::wrdb_lib::pointer::format_pointer(
                        &drawer_name,
                        record_key,
                    ))
                }
            })
            .collect()
    }
}

#[derive(Debug)]
pub(crate) struct UpsertContext {
    pub(crate) drawer_name: Option<String>,
    pub(crate) pointer: Option<String>,
    pub(crate) query: Option<DocumentValue>,
}

impl UpsertContext {
    pub(crate) fn from_filter(filter: OperationFilter) -> Result<Self> {
        let selection = OperationSelection::from_filter(filter)?;
        if selection.pointers.len() > 1 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "upsert accepts at most one pointer filter",
            ));
        }
        let pointer = selection.resolved_pointers()?.into_iter().next();
        Ok(Self {
            drawer_name: selection.drawer_name,
            pointer,
            query: selection.query,
        })
    }

    pub(crate) fn drawer_name(&self) -> Option<&str> {
        self.drawer_name.as_deref()
    }
}

pub(crate) enum ReturnShapeResolution {
    Record,
    Records,
    Pointers,
    Exists,
}

pub(crate) fn resolve_read_shape(
    return_shape: Option<ReturnShape>,
    selection: &OperationSelection,
) -> ReturnShapeResolution {
    match return_shape {
        Some(ReturnShape::Record) => ReturnShapeResolution::Record,
        Some(ReturnShape::Pointers) => ReturnShapeResolution::Pointers,
        Some(ReturnShape::Exists) => ReturnShapeResolution::Exists,
        Some(ReturnShape::Records)
        | Some(ReturnShape::Default)
        | Some(ReturnShape::Diagnostics)
        | None => {
            if selection.pointers.len() == 1 && selection.query.is_none() {
                ReturnShapeResolution::Record
            } else {
                ReturnShapeResolution::Records
            }
        }
    }
}

pub(crate) fn record_pointer(
    record: &DocumentValue,
    fallback_drawer_name: Option<&str>,
) -> Option<String> {
    let record_id = record.get("_id")?.as_str()?;
    if let Ok((drawer_name, record_key)) = crate::wrdb_lib::pointer::parse_pointer(record_id) {
        return Some(crate::wrdb_lib::pointer::format_pointer(
            &drawer_name,
            &record_key,
        ));
    }
    fallback_drawer_name
        .map(|drawer_name| crate::wrdb_lib::pointer::format_pointer(drawer_name, record_id))
}

fn structural_inventory_records(inventories: Vec<StorageInventory>) -> Result<Vec<DocumentValue>> {
    inventories
        .into_iter()
        .map(|inventory| {
            serde_json::to_value(inventory)
                .map(DocumentValue::from)
                .map_err(|error| {
                    Error::new(
                        ErrorKind::InvalidData,
                        format!("failed to serialize storage inventory: {error}"),
                    )
                })
        })
        .collect()
}

fn structural_name_records(names: Vec<String>) -> Vec<DocumentValue> {
    names
        .into_iter()
        .map(|name| DocumentValue::from(serde_json::json!({ "name": name })))
        .collect()
}

fn normalize_structural_read_path(path: &str) -> String {
    structural_read_segments(path).join("/")
}

fn structural_read_segments(path: &str) -> Vec<&str> {
    path.trim()
        .split(|character| character == '/' || character == '\\')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn match_structural_database<'a, 'b>(
    databases: &'a [StorageInventory],
    path: &'b str,
) -> Option<(&'a str, &'b str)> {
    let mut matched_database = None;
    let mut matched_remainder = "";
    let mut matched_length = 0usize;

    for database in databases {
        let database_path = normalize_structural_read_path(&database.name);
        let remainder = if path == database_path {
            Some("")
        } else {
            path.strip_prefix(&format!("{database_path}/"))
        };
        let Some(remainder) = remainder else {
            continue;
        };
        if database_path.len() > matched_length {
            matched_database = Some(database.name.as_str());
            matched_remainder = remainder;
            matched_length = database_path.len();
        }
    }

    matched_database.map(|database_name| (database_name, matched_remainder))
}

fn merge_drawer_name(target: &mut Option<String>, drawer_name: impl Into<String>) -> Result<()> {
    let drawer_name = drawer_name.into().trim_start_matches('@').to_string();
    match target {
        Some(existing) if existing != &drawer_name => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("conflicting drawer targets '{existing}' and '{drawer_name}'"),
        )),
        Some(_) => Ok(()),
        None => {
            *target = Some(drawer_name);
            Ok(())
        }
    }
}

pub(crate) fn upsert_record_target(
    mut payload: DocumentValue,
    context: &UpsertContext,
) -> Result<(String, DocumentValue)> {
    let DocumentValue::Object(ref mut fields) = payload else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "upsert payload entries must be JSON objects",
        ));
    };

    let mut drawer_name = context.drawer_name.clone();

    if let Some(pointer) = &context.pointer {
        let (pointer_drawer, pointer_key) = crate::wrdb_lib::pointer::parse_pointer(pointer)?;
        merge_drawer_name(&mut drawer_name, pointer_drawer)?;
        fields
            .entry("_id".to_string())
            .or_insert(DocumentValue::String(pointer_key));
    }

    if let Some(DocumentValue::String(record_id)) = fields.get("_id").cloned() {
        if record_id.starts_with('@') && !record_id.contains(':') {
            merge_drawer_name(&mut drawer_name, record_id.trim_start_matches('@'))?;
            fields.remove("_id");
        } else if let Ok((pointer_drawer, pointer_key)) =
            crate::wrdb_lib::pointer::parse_pointer(&record_id)
        {
            merge_drawer_name(&mut drawer_name, pointer_drawer)?;
            let _ = pointer_key;
        }
    }

    let drawer_name = drawer_name.ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "upsert requires a drawer filter, drawer-only _id, or full pointer _id",
        )
    })?;

    Ok((drawer_name, payload))
}

pub(crate) fn merge_payload_into_record(
    existing_record: &mut DocumentValue,
    payload: &DocumentValue,
) -> Result<()> {
    let DocumentValue::Object(existing_fields) = existing_record else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "matched upsert record was not a JSON object",
        ));
    };
    let DocumentValue::Object(payload_fields) = payload else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "query upsert payload must be a JSON object",
        ));
    };
    for (key, value) in payload_fields {
        if key != "_id" {
            existing_fields.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

fn engine_log(
    level: ApplicationLogLevel,
    message: &'static str,
    fields: Vec<(&'static str, String)>,
) {
    emit_application_log(ApplicationLogEvent::new(
        level,
        "wardrobe_engine",
        message,
        fields,
    ));
}

fn error_log_fields(error: &Error) -> Vec<(&'static str, String)> {
    vec![
        ("error_kind", format!("{:?}", error.kind())),
        ("error", error.to_string()),
    ]
}

impl WardrobeEngine {
    pub fn builder() -> WardrobeEngineBuilder {
        WardrobeEngineBuilder::default()
    }

    pub fn open(directory: &str) -> Result<Self> {
        Self::open_with_optional_limits(directory, None, None)
    }

    pub fn open_with_config(config: WardrobeConfig) -> Result<Self> {
        config.validate()?;
        Self::open_with_optional_limits_and_durability_and_lock(
            &config.data.directory,
            config.cache.max_cached_drawers,
            Some((config.wal.checkpoint_size_bytes, config.wal.checkpoint_ops)),
            config.wal.durability,
            config.data.access_mode,
            None,
        )
    }

    pub fn open_with_drawer_cache_limit(
        directory: &str,
        max_cached_drawers: usize,
    ) -> Result<Self> {
        Self::open_with_optional_limits(directory, Some(max_cached_drawers), None)
    }

    pub fn open_with_wal_checkpoint_thresholds(
        directory: &str,
        wal_size_threshold_bytes: u64,
        wal_ops_threshold_count: u64,
    ) -> Result<Self> {
        Self::open_with_optional_limits(
            directory,
            None,
            Some((wal_size_threshold_bytes, wal_ops_threshold_count)),
        )
    }

    pub fn open_with_drawer_cache_limit_and_wal_checkpoint_thresholds(
        directory: &str,
        max_cached_drawers: usize,
        wal_size_threshold_bytes: u64,
        wal_ops_threshold_count: u64,
    ) -> Result<Self> {
        Self::open_with_optional_limits(
            directory,
            Some(max_cached_drawers),
            Some((wal_size_threshold_bytes, wal_ops_threshold_count)),
        )
    }

    fn open_with_optional_limits(
        directory: &str,
        max_cached_drawers: Option<usize>,
        wal_thresholds: Option<(u64, u64)>,
    ) -> Result<Self> {
        Self::open_with_optional_limits_and_durability(
            directory,
            max_cached_drawers,
            wal_thresholds,
            DurabilityPolicy::Strict,
        )
    }

    pub fn open_with_durability_policy(
        directory: &str,
        durability_policy: DurabilityPolicy,
    ) -> Result<Self> {
        Self::open_with_optional_limits_and_durability(directory, None, None, durability_policy)
    }

    pub fn open_for_server(directory: &str) -> Result<Self> {
        Self::open_for_server_with_durability_policy(directory, DurabilityPolicy::Strict)
    }

    pub fn open_for_server_with_durability_policy(
        directory: &str,
        durability_policy: DurabilityPolicy,
    ) -> Result<Self> {
        let root_directory = PathBuf::from(directory);
        let server_lock = storage_lock::acquire_server_lock(&root_directory, AccessMode::ReadWrite)?;
        Self::open_with_optional_limits_and_durability_and_lock(
            &root_directory,
            None,
            None,
            durability_policy,
            AccessMode::ReadWrite,
            Some(server_lock),
        )
    }

    pub fn open_for_server_with_config(config: WardrobeConfig) -> Result<Self> {
        config.validate()?;
        let root_directory = config.data.directory.clone();
        let server_lock = storage_lock::acquire_server_lock(&root_directory, config.data.access_mode)?;
        Self::open_with_optional_limits_and_durability_and_lock(
            &root_directory,
            config.cache.max_cached_drawers,
            Some((config.wal.checkpoint_size_bytes, config.wal.checkpoint_ops)),
            config.wal.durability,
            config.data.access_mode,
            Some(server_lock),
        )
    }

    fn open_with_optional_limits_and_durability(
        directory: &str,
        max_cached_drawers: Option<usize>,
        wal_thresholds: Option<(u64, u64)>,
        durability_policy: DurabilityPolicy,
    ) -> Result<Self> {
        Self::open_with_optional_limits_and_durability_and_lock(
            Path::new(directory),
            max_cached_drawers,
            wal_thresholds,
            durability_policy,
            AccessMode::ReadWrite,
            None,
        )
    }

    fn open_with_optional_limits_and_durability_and_lock(
        directory: &Path,
        max_cached_drawers: Option<usize>,
        wal_thresholds: Option<(u64, u64)>,
        durability_policy: DurabilityPolicy,
        access_mode: AccessMode,
        server_lock: Option<StorageRootLockGuard>,
    ) -> Result<Self> {
        let root_directory = match access_mode {
            AccessMode::ReadOnly => directory.canonicalize()?,
            AccessMode::ReadWrite => directory.to_path_buf(),
        };
        let directory = root_directory.as_path();
        let server_lock = match server_lock {
            Some(lock) => lock,
            None => storage_lock::acquire_embedded_lock(directory, access_mode)?,
        };
        let registry = match access_mode {
            AccessMode::ReadOnly => {
                let catalog = directory.join(crate::CATALOG_FILE_NAME);
                if !fs::symlink_metadata(&catalog)?.is_file() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        format!("Expected a regular catalog file at {}", catalog.display()),
                    ));
                }
                let registry = CatalogRegistry::load_from_root(directory)?;
                Database::validate_read_only_subdirectories(directory)?;
                registry.validate_read_only_storage(directory)?;
                registry
            }
            AccessMode::ReadWrite => CatalogRegistry::open_or_initialize(directory)?,
        };
        let (default_wal_size_threshold, default_wal_ops_threshold) =
            Database::default_wal_thresholds();
        let (wal_size_threshold_bytes, wal_ops_threshold_count) =
            wal_thresholds.unwrap_or((default_wal_size_threshold, default_wal_ops_threshold));
        let database_core = Database::initialize_with_access_mode(
            &root_directory,
            max_cached_drawers,
            wal_size_threshold_bytes,
            wal_ops_threshold_count,
            durability_policy.clone(),
            access_mode,
        )?;
        let database_core = RwLock::new(database_core);
        if access_mode == AccessMode::ReadWrite {
            let recovery_started = Instant::now();
            engine_log(
                ApplicationLogLevel::Info,
                "recovery_start",
                vec![
                    ("operation", "recovery".to_string()),
                    ("storage_root", root_directory.display().to_string()),
                ],
            );
            if let Err(error) = wal::recover_database::<Self>(&database_core) {
                let mut fields = vec![
                    ("operation", "recovery".to_string()),
                    ("storage_root", root_directory.display().to_string()),
                    (
                        "duration_us",
                        recovery_started.elapsed().as_micros().to_string(),
                    ),
                    ("success", "false".to_string()),
                ];
                fields.extend(error_log_fields(&error));
                engine_log(ApplicationLogLevel::Error, "recovery_failure", fields);
                return Err(error);
            }
            engine_log(
                ApplicationLogLevel::Info,
                "recovery_finish",
                vec![
                    ("operation", "recovery".to_string()),
                    ("storage_root", root_directory.display().to_string()),
                    (
                        "duration_us",
                        recovery_started.elapsed().as_micros().to_string(),
                    ),
                    ("success", "true".to_string()),
                ],
            );
        }
        let revisions = RevisionStore::open(&root_directory, access_mode == AccessMode::ReadWrite)?;
        Ok(Self {
            root_directory,
            access_mode,
            registry: RwLock::new(registry),
            database_core,
            routed_databases: RwLock::new(HashMap::new()),
            active_transactions: Mutex::new(HashMap::new()),
            max_cached_drawers,
            wal_size_threshold_bytes,
            wal_ops_threshold_count,
            durability_policy,
            server_lock,
            logical_wal_journals: RwLock::new(HashMap::new()),
            revisions: Mutex::new(revisions),
        })
    }

    pub fn revision_snapshot(&self) -> Result<crate::wrdb_lib::revisions::RevisionSnapshot> {
        let revisions = self
            .revisions
            .lock()
            .map_err(|_| Error::other("Wardrobe revision lock was poisoned"))?;
        Ok(revisions.snapshot().clone())
    }

    pub(crate) fn bump_record_revision(&self, drawer: &str, record_key: &str) -> Result<()> {
        if self.access_mode != AccessMode::ReadWrite {
            return Ok(());
        }
        let mut revisions = self
            .revisions
            .lock()
            .map_err(|_| Error::other("Wardrobe revision lock was poisoned"))?;
        revisions.bump_record(drawer, record_key)
    }

    pub(crate) fn bump_drawer_revision(&self, drawer: &str) -> Result<()> {
        if self.access_mode != AccessMode::ReadWrite {
            return Ok(());
        }
        let mut revisions = self
            .revisions
            .lock()
            .map_err(|_| Error::other("Wardrobe revision lock was poisoned"))?;
        revisions.bump_drawer(drawer)
    }

    pub(crate) fn bump_wardrobe_revision(&self) -> Result<()> {
        if self.access_mode != AccessMode::ReadWrite {
            return Ok(());
        }
        let mut revisions = self
            .revisions
            .lock()
            .map_err(|_| Error::other("Wardrobe revision lock was poisoned"))?;
        revisions.bump_wardrobe()
    }

    pub(crate) fn bump_committed_transaction(
        &self,
        operations: &[crate::wrdb_lib::wal::TransactionWalOperation],
        touched_drawers: &std::collections::HashSet<String>,
    ) -> Result<()> {
        use crate::wrdb_lib::wal::TransactionWalOperation;
        for operation in operations {
            match operation {
                TransactionWalOperation::Upsert { drawer_name, payload, .. }
                | TransactionWalOperation::PutRecord {
                    drawer_name,
                    record: payload,
                } => {
                    if let Some(key) = payload.get("_id").and_then(DocumentValue::as_str) {
                        self.bump_record_revision(drawer_name, key)?;
                    } else {
                        self.bump_drawer_revision(drawer_name)?;
                    }
                }
                TransactionWalOperation::BulkUpsert { drawer_name, records, .. } => {
                    for record in records {
                        if let Some(key) = record.get("_id").and_then(DocumentValue::as_str) {
                            self.bump_record_revision(drawer_name, key)?;
                        }
                    }
                    self.bump_drawer_revision(drawer_name)?;
                }
                TransactionWalOperation::DeleteById { pointer, .. } => {
                    self.bump_from_pointers(std::slice::from_ref(pointer))?;
                }
                TransactionWalOperation::DeleteByFilter { drawer_name, .. }
                | TransactionWalOperation::RemoveRecord { drawer_name, .. } => {
                    self.bump_drawer_revision(drawer_name)?;
                }
                _ => {}
            }
        }
        for drawer in touched_drawers {
            self.bump_drawer_revision(drawer)?;
        }
        if operations.is_empty() && touched_drawers.is_empty() {
            return Ok(());
        }
        Ok(())
    }

    pub(crate) fn bump_from_pointers(&self, pointers: &[String]) -> Result<()> {
        for pointer in pointers {
            let pointer = pointer.trim_start_matches('@');
            if let Some((drawer, key)) = pointer.split_once(':') {
                self.bump_record_revision(drawer, key)?;
            } else {
                self.bump_drawer_revision(pointer)?;
            }
        }
        Ok(())
    }

    pub fn close(self) {}

    pub fn close_checked(self) -> Result<()> {
        if let Ok(mut active) = self.active_transactions.lock() {
            active.clear();
        }
        if self.access_mode == AccessMode::ReadWrite {
            wal::finalize_database(&self.database_core)?;
            for database in Self::read_lock(&self.routed_databases)?.values() {
                wal::finalize_database(database)?;
            }
        }
        Ok(())
    }

    pub(crate) fn logical_wal_journal(&self, database_path: &Path) -> Result<WalJournal> {
        if self.access_mode == AccessMode::ReadOnly {
            return Err(Error::new(
                ErrorKind::ReadOnlyFilesystem,
                "ReadOnly engine cannot create a writable WAL journal",
            ));
        }
        let mut journals = self
            .logical_wal_journals
            .write()
            .map_err(|_| Error::other("Lock poisoned"))?;
        let path = database_path.to_path_buf();
        if let Some(journal) = journals.get(&path) {
            return Ok(journal.clone());
        }
        let journal =
            WalJournal::at_database_path_with_policy(database_path, self.durability_policy.clone());
        journals.insert(path, journal.clone());
        Ok(journal)
    }

    #[deprecated(note = "Use WardrobeEngine::open for filesystem-backed initialization")]
    pub fn new(directory: &str) -> Result<Self> {
        Self::open(directory)
    }

    pub fn upsert<P, F, O>(&self, payload: P, filter: F, options: O) -> Result<UpsertResult>
    where
        P: PayloadInput,
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        CommandAccess::UPSERT.validate(self.access_mode)?;
        let options = options.into();
        let context = UpsertContext::from_filter(filter.into_operation_filter()?)?;
        let pointers =
            self.upsert_normalized_payload(payload.into_document_value()?, context, &options)?;
        self.bump_from_pointers(&pointers)?;
        Ok(UpsertResult::Pointers(pointers))
    }

    pub fn upsert_json<F, O>(&self, payload_json: &str, filter: F, options: O) -> Result<UpsertResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        let payload = DocumentValue::from_json_value(wardrobe_client::parse_json_str(
            payload_json,
            false,
        )?)?;
        self.upsert(payload, filter, options)
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        CommandAccess::READ.validate(self.access_mode)?;
        let options = options.into();
        let selection = OperationSelection::from_filter(filter.into_operation_filter()?)?;
        if let (Some(source_id), Some(revision)) = (&options.if_source_id, options.if_revision) {
            let snapshot = self.revision_snapshot()?;
            let path = selection
                .resolved_pointers()
                .ok()
                .and_then(|pointers| pointers.into_iter().next())
                .or_else(|| selection.drawer_name.clone());
            if snapshot.source_id == *source_id
                && snapshot.revision_for_path(path.as_deref()) == revision
            {
                return Ok(ReadResult::Unchanged {
                    source_id: snapshot.source_id,
                    revision,
                });
            }
        }
        let mut query_records = self.read_selection_records(&selection, &options)?;
        if let Some(ref projection) = options.projection {
            if !projection.is_empty() {
                crate::wrdb_lib::query::apply_projection(&mut query_records.records, projection);
            }
        }
        let read_shape = resolve_read_shape(options.return_shape, &selection);
        if query_records.pagination.is_some()
            && !matches!(&read_shape, ReturnShapeResolution::Records)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cursor and page pagination require the records return shape",
            ));
        }
        let records = query_records.records;
        match read_shape {
            ReturnShapeResolution::Record => Ok(ReadResult::Record(records.into_iter().next())),
            ReturnShapeResolution::Records => match query_records.pagination {
                Some(pagination) => Ok(ReadResult::Page(
                    crate::wrdb_lib::command::PaginatedReadResult {
                        records,
                        pagination,
                    },
                )),
                None => Ok(ReadResult::Records(records)),
            },
            ReturnShapeResolution::Pointers => Ok(ReadResult::Pointers(
                records
                    .iter()
                    .filter_map(|record| record_pointer(record, selection.drawer_name.as_deref()))
                    .collect(),
            )),
            ReturnShapeResolution::Exists => Ok(ReadResult::Exists(!records.is_empty())),
        }
    }

    pub fn read_json<O>(&self, filter_json: &str, options: O) -> Result<ReadResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.read(filter, options)
    }

    pub fn count<F, O>(&self, filter: F, options: O) -> Result<usize>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        CommandAccess::COUNT.validate(self.access_mode)?;
        let options = options.into();
        let selection = OperationSelection::from_filter(filter.into_operation_filter()?)?;
        if !selection.pointers.is_empty() {
            let modifiers = options.query_modifiers();
            if modifiers.is_none() {
                return self.count_existing_pointers(&selection);
            }
            let mut records = Vec::new();
            for pointer in selection.resolved_pointers()? {
                if let Some(record) = Self::find_by_id_in_database(
                    &self.database_core,
                    &pointer,
                    ExecutionContext::root(),
                    &OperationOptions::default(),
                    false,
                )? {
                    records.push(record);
                }
            }
            crate::wrdb_lib::query::apply_query_modifiers(&mut records, modifiers.as_ref())?;
            return Ok(records.len());
        }
        let drawer_name = selection.required_drawer("count")?;
        Self::count_in_database(
            &self.database_core,
            &drawer_name,
            selection.query,
            options.query_modifiers(),
            ExecutionContext::root(),
        )
    }

    pub fn count_json<O>(&self, filter_json: &str, options: O) -> Result<usize>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.count(filter, options)
    }

    pub fn delete<F, O>(&self, filter: F, options: O) -> Result<DeleteResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        CommandAccess::DELETE.validate(self.access_mode)?;
        let _options = options.into();
        let selection = OperationSelection::from_filter(filter.into_operation_filter()?)?;
        if !selection.pointers.is_empty() {
            let mut deleted = 0;
            for pointer in selection.resolved_pointers()? {
                deleted += usize::from(Self::delete_by_id_in_database(
                    &self.database_core,
                    StorageLocator::Inline(pointer),
                    ExecutionContext::root(),
                )?);
            }
            self.bump_from_pointers(&selection.resolved_pointers()?)?;
            return Ok(DeleteResult { deleted });
        }
        let drawer_name = selection.required_drawer("delete-by-filter")?;
        let Some(query) = selection.query else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "delete requires a record pointer or a drawer query filter",
            ));
        };
        let deleted = Self::delete_by_filter_in_database(
            &self.database_core,
            &drawer_name,
            query,
            ExecutionContext::root(),
        )?;
        if deleted > 0 {
            self.bump_drawer_revision(&drawer_name)?;
        }
        Ok(DeleteResult { deleted })
    }

    pub fn delete_json<O>(&self, filter_json: &str, options: O) -> Result<DeleteResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.delete(filter, options)
    }

    pub fn compact<C>(&self, request: C) -> Result<VacuumReport>
    where
        C: Into<CompactRequest>,
    {
        CommandAccess::COMPACT.validate(self.access_mode)?;
        match request.into() {
            CompactRequest::Drawer { drawer_name, mode } => {
                let mode_label = match mode {
                    CompactMode::Vacuum => "vacuum",
                    CompactMode::Migrate => "migrate",
                };
                let started = Instant::now();
                engine_log(
                    ApplicationLogLevel::Info,
                    "compact_start",
                    vec![
                        ("operation", "compact".to_string()),
                        ("drawer", drawer_name.clone()),
                        ("mode", mode_label.to_string()),
                    ],
                );
                let result = match mode {
                    CompactMode::Vacuum => Self::vacuum_drawer_in_database(
                        &self.database_core,
                        &drawer_name,
                        ExecutionContext::root(),
                    ),
                    CompactMode::Migrate => Self::migrate_drawer_in_database(
                        &self.database_core,
                        &drawer_name,
                        ExecutionContext::root(),
                    ),
                };
                match &result {
                    Ok(report) => engine_log(
                        ApplicationLogLevel::Info,
                        "compact_finish",
                        vec![
                            ("operation", "compact".to_string()),
                            ("drawer", drawer_name),
                            ("mode", mode_label.to_string()),
                            ("duration_us", started.elapsed().as_micros().to_string()),
                            ("success", "true".to_string()),
                            ("records_rewritten", report.records_rewritten.to_string()),
                            ("bytes_reclaimed", report.bytes_reclaimed.to_string()),
                        ],
                    ),
                    Err(error) => {
                        let mut fields = vec![
                            ("operation", "compact".to_string()),
                            ("drawer", drawer_name),
                            ("mode", mode_label.to_string()),
                            ("duration_us", started.elapsed().as_micros().to_string()),
                            ("success", "false".to_string()),
                        ];
                        fields.extend(error_log_fields(error));
                        engine_log(ApplicationLogLevel::Error, "compact_failure", fields);
                    }
                }
                result
            }
        }
    }

    pub fn inspect<F, O>(&self, filter: F, _options: O) -> Result<InspectResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        CommandAccess::INSPECT.validate(self.access_mode)?;
        let selection = OperationSelection::from_filter(filter.into_operation_filter()?)?;
        let drawer_name = selection.required_drawer("inspect")?;
        diagnostics::inspect_drawer(self, &drawer_name).map(InspectResult::Drawer)
    }

    pub fn inspect_json<O>(&self, filter_json: &str, options: O) -> Result<InspectResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.inspect(filter, options)
    }

    fn upsert_normalized_payload(
        &self,
        payload: DocumentValue,
        context: UpsertContext,
        options: &OperationOptions,
    ) -> Result<Vec<String>> {
        if context.query.is_some() {
            return self.upsert_by_query_context(payload, context, options);
        }

        match payload {
            DocumentValue::Array(records) => {
                if context.pointer.is_none() && context.query.is_none() {
                    if let Some(drawer_name) = context.drawer_name() {
                        return Self::bulk_upsert_in_database(
                            &self.database_core,
                            drawer_name,
                            records,
                            options.atomic_enabled(),
                            ExecutionContext::root(),
                        );
                    }
                }
                let mut grouped_records: HashMap<String, Vec<DocumentValue>> = HashMap::new();
                for record in records {
                    let (drawer_name, record) = upsert_record_target(record, &context)?;
                    grouped_records.entry(drawer_name).or_default().push(record);
                }
                let mut pointers = Vec::new();
                for (drawer_name, records) in grouped_records {
                    pointers.extend(Self::bulk_upsert_in_database(
                        &self.database_core,
                        &drawer_name,
                        records,
                        options.atomic_enabled(),
                        ExecutionContext::root(),
                    )?);
                }
                Ok(pointers)
            }
            payload => {
                let (drawer_name, payload) = upsert_record_target(payload, &context)?;
                Self::upsert_in_database(
                    &self.database_core,
                    &drawer_name,
                    payload,
                    ExecutionContext::root(),
                )
                .map(|pointer| vec![pointer])
            }
        }
    }

    fn upsert_by_query_context(
        &self,
        payload: DocumentValue,
        context: UpsertContext,
        options: &OperationOptions,
    ) -> Result<Vec<String>> {
        let drawer_name = context.drawer_name().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "query upsert requires a drawer filter",
            )
        })?;
        let query = context.query.clone().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "query upsert requires a query filter",
            )
        })?;
        let matched_records = Self::find_by_filter_in_database(
            &self.database_core,
            drawer_name,
            query,
            None,
            ExecutionContext::root(),
            options,
            false,
        )?
        .records;
        if matched_records.is_empty() {
            if options.create_if_missing == Some(false) {
                return Ok(Vec::new());
            }
            let create_context = UpsertContext {
                drawer_name: context.drawer_name,
                pointer: None,
                query: None,
            };
            return self.upsert_normalized_payload(payload, create_context, options);
        }
        if matched_records.len() > 1 && options.multi != Some(true) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "query upsert matched multiple records; set multi=true to update all matches",
            ));
        }

        let mut pointers = Vec::new();
        for mut existing_record in matched_records {
            merge_payload_into_record(&mut existing_record, &payload)?;
            let pointer = record_pointer(&existing_record, Some(drawer_name)).ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidData,
                    "query upsert match did not include an _id field",
                )
            })?;
            let update_context = UpsertContext {
                drawer_name: Some(drawer_name.to_string()),
                pointer: Some(pointer),
                query: None,
            };
            pointers.extend(self.upsert_normalized_payload(
                existing_record,
                update_context,
                options,
            )?);
        }
        Ok(pointers)
    }

    fn read_selection_records(
        &self,
        selection: &OperationSelection,
        options: &OperationOptions,
    ) -> Result<crate::wrdb_lib::query::QueryRecords> {
        if let Some(mut records) = self.read_structural_records(selection)? {
            let pagination = crate::wrdb_lib::query::apply_query_modifiers(
                &mut records,
                options.query_modifiers().as_ref(),
            )?;
            return Ok(crate::wrdb_lib::query::QueryRecords {
                records,
                pagination,
            });
        }

        if !selection.pointers.is_empty() {
            let mut records = Vec::new();
            for pointer in selection.resolved_pointers()? {
                if let Some(record) = Self::find_by_id_in_database(
                    &self.database_core,
                    &pointer,
                    ExecutionContext::root(),
                    options,
                    options.hydrate.unwrap_or(true),
                )? {
                    records.push(record);
                }
            }
            let pagination = crate::wrdb_lib::query::apply_query_modifiers(
                &mut records,
                options.query_modifiers().as_ref(),
            )?;
            return Ok(crate::wrdb_lib::query::QueryRecords {
                records,
                pagination,
            });
        }

        let drawer_name = selection.required_drawer("read")?;
        if let Some(query) = selection.query.clone() {
            return Self::find_by_filter_in_database(
                &self.database_core,
                &drawer_name,
                query,
                options.query_modifiers(),
                ExecutionContext::root(),
                options,
                options.hydrate.unwrap_or(true),
            );
        }

        let mut records = Self::find_all_in_database(
            &self.database_core,
            &drawer_name,
            ExecutionContext::root(),
            options,
            options.hydrate.unwrap_or(true),
        )?;
        let pagination = crate::wrdb_lib::query::apply_query_modifiers(
            &mut records,
            options.query_modifiers().as_ref(),
        )?;
        Ok(crate::wrdb_lib::query::QueryRecords {
            records,
            pagination,
        })
    }

    pub(crate) fn read_structural_records(
        &self,
        selection: &OperationSelection,
    ) -> Result<Option<Vec<DocumentValue>>> {
        if !selection.pointers.is_empty() || selection.query.is_some() {
            return Ok(None);
        }

        let Some(path) = selection.drawer_name.as_deref() else {
            return structural_inventory_records(self.show_databases()?).map(Some);
        };
        let raw_path = path.trim().replace('\\', "/");
        let inner_path = raw_path.trim_matches('/');
        if let Some(database_name) = raw_path
            .trim_start_matches('/')
            .strip_suffix("//")
            .filter(|database_name| !database_name.is_empty() && !database_name.contains("//"))
        {
            // `wardrobe//` lists the drawers stored directly in the wardrobe.
            let databases = self.show_databases()?;
            if databases.iter().any(|database| database.name == database_name) {
                return structural_inventory_records(self.show_drawers(database_name, "")?)
                    .map(Some);
            }
            return Ok(None);
        }
        if inner_path.contains("//") {
            // An empty bay component addresses a drawer without a bay, never a
            // structural listing, so it must not be collapsed here.
            return Ok(None);
        }
        let path = normalize_structural_read_path(path);
        if path.is_empty() {
            return structural_inventory_records(self.show_databases()?).map(Some);
        }

        let databases = self.show_databases()?;
        let Some((database_name, remainder)) = match_structural_database(&databases, &path) else {
            return Ok(None);
        };

        if remainder.is_empty() {
            return Ok(Some(structural_name_records(
                self.show_schemas(database_name)?,
            )));
        }

        let remainder_segments = structural_read_segments(remainder);
        if remainder_segments.len() != 1 {
            return Ok(None);
        }

        let schema_name = remainder_segments[0];
        let schemas = self.show_schemas(database_name)?;
        if !schemas.iter().any(|schema| schema == schema_name) {
            return Ok(None);
        }

        structural_inventory_records(self.show_drawers(database_name, schema_name)?).map(Some)
    }

    fn count_existing_pointers(&self, selection: &OperationSelection) -> Result<usize> {
        let mut count = 0;
        for pointer in selection.resolved_pointers()? {
            if Self::find_by_id_in_database(
                &self.database_core,
                &pointer,
                ExecutionContext::root(),
                &OperationOptions::default(),
                false,
            )?
            .is_some()
            {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn alter<A>(&self, request: A) -> Result<Value>
    where
        A: Into<AlterRequest>,
    {
        CommandAccess::ALTER.validate(self.access_mode)?;
        match request.into() {
            AlterRequest::SchemaRule {
                drawer_name,
                action,
                kind,
                field_name,
                payload,
            } => {
                let result = Self::manage_schema_in_database(
                    &self.database_core,
                    &drawer_name,
                    &action,
                    &kind,
                    &field_name,
                    payload,
                    ExecutionContext::root(),
                )?;
                self.bump_drawer_revision(&drawer_name)?;
                Ok(result)
            }
        }
    }

    pub fn backup(&self, source_path: &str) -> Result<BackupArchive> {
        CommandAccess::BACKUP.validate(self.access_mode)?;
        if self.access_mode == AccessMode::ReadOnly {
            return self.backup_archive(source_path);
        }
        let started = Instant::now();
        engine_log(
            ApplicationLogLevel::Info,
            "backup_start",
            vec![
                ("operation", "backup".to_string()),
                ("source_path", source_path.to_string()),
            ],
        );
        let result = backup::backup_archive(self, source_path);
        match &result {
            Ok(archive) => engine_log(
                ApplicationLogLevel::Info,
                "backup_finish",
                vec![
                    ("operation", "backup".to_string()),
                    ("source_path", source_path.to_string()),
                    ("scope", archive.scope.clone()),
                    ("file_count", archive.files.len().to_string()),
                    ("duration_us", started.elapsed().as_micros().to_string()),
                    ("success", "true".to_string()),
                ],
            ),
            Err(error) => {
                let mut fields = vec![
                    ("operation", "backup".to_string()),
                    ("source_path", source_path.to_string()),
                    ("duration_us", started.elapsed().as_micros().to_string()),
                    ("success", "false".to_string()),
                ];
                fields.extend(error_log_fields(error));
                engine_log(ApplicationLogLevel::Error, "backup_failure", fields);
            }
        }
        result
    }

    pub fn restore(&self, destination_path: &str, archive: BackupArchive) -> Result<RestoreReport> {
        CommandAccess::RESTORE.validate(self.access_mode)?;
        let started = Instant::now();
        let archive_scope = archive.scope.clone();
        let archive_file_count = archive.files.len();
        engine_log(
            ApplicationLogLevel::Info,
            "restore_start",
            vec![
                ("operation", "restore".to_string()),
                ("destination_path", destination_path.to_string()),
                ("scope", archive_scope.clone()),
                ("file_count", archive_file_count.to_string()),
            ],
        );
        let result = backup::restore_archive(self, destination_path, archive);
        match &result {
            Ok(report) => engine_log(
                ApplicationLogLevel::Info,
                "restore_finish",
                vec![
                    ("operation", "restore".to_string()),
                    ("destination_path", report.destination_path.clone()),
                    ("scope", report.scope.clone()),
                    ("file_count", report.file_count.to_string()),
                    ("byte_count", report.byte_count.to_string()),
                    ("duration_us", started.elapsed().as_micros().to_string()),
                    ("success", "true".to_string()),
                ],
            ),
            Err(error) => {
                let mut fields = vec![
                    ("operation", "restore".to_string()),
                    ("destination_path", destination_path.to_string()),
                    ("scope", archive_scope),
                    ("file_count", archive_file_count.to_string()),
                    ("duration_us", started.elapsed().as_micros().to_string()),
                    ("success", "false".to_string()),
                ];
                fields.extend(error_log_fields(error));
                engine_log(ApplicationLogLevel::Error, "restore_failure", fields);
            }
        }
        result
    }

    pub fn create<C>(&self, request: C) -> Result<CreateResult>
    where
        C: Into<CreateRequest>,
    {
        CommandAccess::CREATE.validate(self.access_mode)?;
        let result = match request.into() {
            CreateRequest::Wardrobe { wardrobe_name } => {
                boundary_execution::create_database(self, &wardrobe_name)
                    .map(CreateResult::StorageInventory)
            }
            CreateRequest::Bay {
                wardrobe_name,
                bay_name,
            } => boundary_execution::create_schema(self, &wardrobe_name, &bay_name)
                .map(CreateResult::StorageInventory),
            CreateRequest::Drawer {
                wardrobe_name,
                bay_name,
                drawer_name,
            } => {
                boundary_execution::create_drawer(self, &wardrobe_name, &bay_name, &drawer_name)
                    .map(CreateResult::StorageInventory)
            }
            CreateRequest::TenantRoute {
                tenant_id,
                wardrobe_name,
                location,
            } => boundary_execution::register_tenant_route(
                self,
                &tenant_id,
                &wardrobe_name,
                &location,
            )
            .map(CreateResult::StorageInventory),
            CreateRequest::User { payload } => self
                .manage_user_authorization("add_user", payload)
                .map(CreateResult::Admin),
        }?;
        self.bump_wardrobe_revision()?;
        Ok(result)
    }

    pub fn drop<D>(&self, request: D) -> Result<Value>
    where
        D: Into<DropRequest>,
    {
        CommandAccess::DROP.validate(self.access_mode)?;
        let result = match request.into() {
            DropRequest::Wardrobe { wardrobe_name } => {
                boundary_execution::drop_database(self, &wardrobe_name)
            }
            DropRequest::Bay {
                wardrobe_name,
                bay_name,
            } => boundary_execution::drop_schema(self, &wardrobe_name, &bay_name),
            DropRequest::Drawer {
                wardrobe_name,
                bay_name,
                drawer_name,
            } => boundary_execution::drop_drawer(self, &wardrobe_name, &bay_name, &drawer_name),
            DropRequest::SchemaRule {
                drawer_name,
                kind,
                field_name,
                payload,
            } => Self::manage_schema_in_database(
                &self.database_core,
                &drawer_name,
                "remove",
                &kind,
                &field_name,
                payload,
                ExecutionContext::root(),
            ),
            DropRequest::User { username } => self.manage_user_authorization(
                "drop_user",
                serde_json::json!({ "username": username }),
            ),
        }?;
        self.bump_wardrobe_revision()?;
        Ok(result)
    }

    pub fn grant(&self, request: PermissionRequest) -> Result<Value> {
        CommandAccess::GRANT.validate(self.access_mode)?;
        self.manage_user_authorization("grant_permission", request.into_payload())
    }

    pub fn revoke(&self, request: PermissionRequest) -> Result<Value> {
        CommandAccess::REVOKE.validate(self.access_mode)?;
        self.manage_user_authorization("revoke_permission", request.into_payload())
    }

    pub(crate) fn flush_all_metadata(&self) -> Result<()> {
        if self.access_mode == AccessMode::ReadOnly {
            return Ok(());
        }
        {
            let db = Self::read_lock(&self.database_core)?;
            db.flush_all_drawers_metadata()?;
        }
        {
            let routed = Self::read_lock(&self.routed_databases)?;
            for db_lock in routed.values() {
                let db = Self::read_lock(db_lock)?;
                db.flush_all_drawers_metadata()?;
            }
        }
        Ok(())
    }

    pub fn status<S>(&self, request: S) -> Result<S::Output>
    where
        S: StatusRequestOutput,
    {
        let request = request.into_status_request();
        request.access_requirement().validate(self.access_mode)?;
        let payload = self.status_payload(request)?;
        S::decode_status_payload(payload)
    }

    fn status_payload(&self, request: StatusRequest) -> Result<Value> {
        let _ = self.flush_all_metadata();
        match request {
            StatusRequest::Tenants => boundary_execution::show_tenants(self)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Wardrobes => boundary_execution::show_databases(self)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Bays { wardrobe_name } => {
                boundary_execution::show_schemas(self, &wardrobe_name)
                    .and_then(crate::wrdb_lib::command::encode_status_payload)
            }
            StatusRequest::Drawers {
                wardrobe_name,
                bay_name,
            } => boundary_execution::show_drawers(self, &wardrobe_name, &bay_name)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Wal { wardrobe_name } => {
                boundary_execution::verify_wal(self, wardrobe_name.as_deref())
                    .and_then(crate::wrdb_lib::command::encode_status_payload)
            }
            StatusRequest::Storage => diagnostics::diagnose_storage(self)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Path { path } => diagnostics::check_path(self, &path)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::DrawerNames => diagnostics::list_drawer_names(self)
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::CachedDrawerCount => self
                .cached_drawer_count()
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Revisions { path } => self
                .revision_status(path.as_deref())
                .and_then(crate::wrdb_lib::command::encode_status_payload),
            StatusRequest::Cache { path } => self
                .cache_status(path.as_deref())
                .and_then(crate::wrdb_lib::command::encode_status_payload),
        }
    }

    pub(crate) fn revision_status(&self, path: Option<&str>) -> Result<Value> {
        let snapshot = self.revision_snapshot()?;
        Ok(serde_json::json!({
            "source_id": snapshot.source_id,
            "revision": snapshot.revision_for_path(path),
            "wardrobe": snapshot.wardrobe,
            "bays": snapshot.bays,
            "drawers": snapshot.drawers,
            "records": snapshot.records,
            "path": path,
        }))
    }

    pub(crate) fn cache_status(&self, path: Option<&str>) -> Result<Value> {
        let snapshot = self.revision_snapshot()?;
        Ok(serde_json::json!({
            "read_strategy": "local",
            "write_strategy": "local",
            "remote_source": Value::Null,
            "validation_interval_ms": Value::Null,
            "last_successful_validation_unix_ms": Value::Null,
            "cached_authoritative_revision": snapshot.revision_for_path(path),
            "cache_completeness": "local",
            "connection_available": true,
            "last_synchronization_error": Value::Null,
            "retry_state": Value::Null,
            "path": path,
        }))
    }

    pub(crate) fn inspect_drawer(&self, drawer_name: &str) -> Result<DrawerInspectionMetrics> {
        let _ = self.flush_all_metadata();
        diagnostics::inspect_drawer(self, drawer_name)
    }

    pub(crate) fn check_path(&self, raw_path: &str) -> Result<CheckReport> {
        let _ = self.flush_all_metadata();
        diagnostics::check_path(self, raw_path)
    }

    pub(crate) fn diagnose_storage(&self) -> Result<StorageDiagnosis> {
        let _ = self.flush_all_metadata();
        diagnostics::diagnose_storage(self)
    }

    pub(crate) fn list_drawer_names(&self) -> Result<Vec<String>> {
        let _ = self.flush_all_metadata();
        diagnostics::list_drawer_names(self)
    }

    pub(crate) fn backup_archive(&self, source_path: &str) -> Result<BackupArchive> {
        backup::backup_archive(self, source_path)
    }

    pub(crate) fn restore_archive(
        &self,
        destination_path: &str,
        archive: BackupArchive,
    ) -> Result<RestoreReport> {
        backup::restore_archive(self, destination_path, archive)
    }

    pub(crate) fn manage_user(&self, action: &str, payload: Value) -> Result<Value> {
        self.manage_user_authorization(action, payload)
    }

    pub(crate) fn root_directory(&self) -> &Path {
        &self.root_directory
    }

    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    pub fn configured_max_cached_drawers(&self) -> Option<usize> {
        self.max_cached_drawers
    }

    pub fn configured_wal_thresholds(&self) -> (u64, u64) {
        (self.wal_size_threshold_bytes, self.wal_ops_threshold_count)
    }

    pub fn configured_durability_policy(&self) -> DurabilityPolicy {
        self.durability_policy.clone()
    }

    pub fn resolve_certificate_identity(&self, identity: &str) -> Result<Option<String>> {
        access_control::resolve_certificate_identity(&self.root_directory, identity)
    }

    fn manage_user_authorization(&self, action: &str, payload: Value) -> Result<Value> {
        access_control::manage_user_with_server_lock(
            &self.root_directory,
            action,
            payload,
            &self.server_lock,
        )
    }

    pub(crate) fn cached_drawer_count(&self) -> Result<usize> {
        Ok(Self::read_lock(&self.database_core)?.cached_drawer_count())
    }

    pub(crate) fn show_tenants(&self) -> Result<Vec<String>> {
        boundary_execution::show_tenants(self)
    }

    pub(crate) fn show_databases(&self) -> Result<Vec<StorageInventory>> {
        boundary_execution::show_databases(self)
    }

    pub(crate) fn verify_wal(&self, database_name: Option<&str>) -> Result<WalVerification> {
        boundary_execution::verify_wal(self, database_name)
    }

    pub(crate) fn show_schemas(&self, database_name: &str) -> Result<Vec<String>> {
        boundary_execution::show_schemas(self, database_name)
    }

    pub(crate) fn show_drawers(
        &self,
        database_name: &str,
        schema_name: &str,
    ) -> Result<Vec<StorageInventory>> {
        boundary_execution::show_drawers(self, database_name, schema_name)
    }

    pub fn execute(
        &self,
        coordinate: StorageCoordinate,
        command: Command,
    ) -> Result<CommandResult> {
        command.validate_access_mode(self.access_mode)?;
        boundary_execution::execute(self, coordinate, command)
    }

    pub fn execute_in_scope(&self, scope: StorageScope, command: Command) -> Result<CommandResult> {
        command.validate_access_mode(self.access_mode)?;
        boundary_execution::execute_in_scope(self, scope, command)
    }

    pub(crate) fn create_database(&self, database_name: &str) -> Result<StorageInventory> {
        boundary_execution::create_database(self, database_name)
    }

    pub(crate) fn create_schema(
        &self,
        database_name: &str,
        schema_name: &str,
    ) -> Result<StorageInventory> {
        boundary_execution::create_schema(self, database_name, schema_name)
    }

    pub(crate) fn create_drawer(
        &self,
        database_name: &str,
        schema_name: &str,
        drawer_name: &str,
    ) -> Result<StorageInventory> {
        boundary_execution::create_drawer(self, database_name, schema_name, drawer_name)
    }

    pub(crate) fn register_tenant_route(
        &self,
        tenant_id: &str,
        database_name: &str,
        location: &str,
    ) -> Result<StorageInventory> {
        boundary_execution::register_tenant_route(self, tenant_id, database_name, location)
    }

    pub(crate) fn drop_database(&self, database_name: &str) -> Result<Value> {
        boundary_execution::drop_database(self, database_name)
    }

    pub(crate) fn drop_schema(&self, database_name: &str, schema_name: &str) -> Result<Value> {
        boundary_execution::drop_schema(self, database_name, schema_name)
    }

    pub(crate) fn drop_drawer(
        &self,
        database_name: &str,
        schema_name: &str,
        drawer_name: &str,
    ) -> Result<Value> {
        boundary_execution::drop_drawer(self, database_name, schema_name, drawer_name)
    }

    pub fn execute_for_tenant(
        &self,
        tenant_id: &str,
        wardrobe_name: &str,
        bay_name: &str,
        command: Command,
    ) -> Result<CommandResult> {
        command.validate_access_mode(self.access_mode)?;
        boundary_execution::execute_for_tenant(self, tenant_id, wardrobe_name, bay_name, command)
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        command.validate_access_mode(self.access_mode)?;
        let result = boundary_execution::execute_command(self, command.clone())?;
        self.observe_committed_command(&command, &result)?;
        Ok(result)
    }

    fn observe_committed_command(&self, command: &Command, result: &CommandResult) -> Result<()> {
        match command {
            Command::Upsert { .. } => {
                if let CommandResult::Upsert(upsert) = result {
                    self.bump_from_pointers(upsert.pointers())?;
                }
            }
            Command::Delete { filter, .. } => {
                let selection = OperationSelection::from_filter(filter.clone())?;
                if !selection.pointers.is_empty() {
                    self.bump_from_pointers(&selection.resolved_pointers()?)?;
                } else if let Some(drawer) = selection.drawer_name {
                    self.bump_drawer_revision(&drawer)?;
                }
            }
            Command::Create(_) | Command::Drop(_) | Command::Alter(_) | Command::Compact(_) => {
                self.bump_wardrobe_revision()?;
            }
            Command::Batch { commands } => {
                if let CommandResult::Batch(batch) = result {
                    for (command, item) in commands.iter().zip(batch.results.iter()) {
                        self.observe_committed_command(command, item)?;
                    }
                }
            }
            Command::Execute { command, .. }
            | Command::ExecuteInScope { command, .. }
            | Command::ExecuteForTenant { command, .. } => {
                self.observe_committed_command(command, result)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn execute_bytes(&self, command_bytes: &[u8]) -> Result<CommandResult> {
        let command = Command::from_bytes(command_bytes)?;
        self.execute_command(command)
    }

    pub fn execute_json(&self, command_json: &str) -> Result<CommandResult> {
        let command = Command::from_json_str(command_json)?;
        self.execute_command(command)
    }

    pub fn execute_bson(&self, command_bson: &[u8]) -> Result<Vec<u8>> {
        let command = Command::from_bytes(command_bson)?;
        self.execute_command(command)?.to_bson_vec()
    }

    pub fn execute_bson_document(&self, command_document: bson::Document) -> Result<bson::Document> {
        let command = Command::from_bson_document(command_document)?;
        self.execute_command(command)?.to_bson_document()
    }

    pub fn batch(&self, commands: Vec<Command>) -> Result<BatchResult> {
        let command = Command::Batch { commands };
        command.validate_access_mode(self.access_mode)?;
        match self.execute_command(command)? {
            CommandResult::Batch(result) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Batch",
            )),
        }
    }

    pub fn begin_transaction(&self) -> Result<WardrobeTransaction<'_>> {
        self.begin_transaction_internal(None)
    }

    pub fn begin_transaction_in_scope(
        &self,
        scope: StorageScope,
    ) -> Result<WardrobeTransaction<'_>> {
        self.begin_transaction_internal(Some(scope))
    }

    fn begin_transaction_internal(
        &self,
        scope: Option<StorageScope>,
    ) -> Result<WardrobeTransaction<'_>> {
        let started = boundary_execution::begin_transaction_session(self, scope)?;
        Ok(WardrobeTransaction {
            engine: self,
            transaction_id: started.transaction_id,
            finished: false,
        })
    }

    pub fn rollback_transaction(&self, transaction_id: &str) -> Result<TransactionResult> {
        boundary_execution::rollback_transaction_session(self, transaction_id)
    }
}

pub struct WardrobeTransaction<'a> {
    engine: &'a WardrobeEngine,
    transaction_id: String,
    finished: bool,
}

impl<'a> WardrobeTransaction<'a> {
    pub fn transaction_id(&self) -> &str {
        &self.transaction_id
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        boundary_execution::execute_in_transaction_session(
            self.engine,
            &self.transaction_id,
            command,
        )
    }

    pub fn upsert<P, F, O>(&self, payload: P, filter: F, options: O) -> Result<UpsertResult>
    where
        P: PayloadInput,
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        match self.execute_command(Command::Upsert {
            payload: payload.into_document_value()?,
            filter: filter.into_operation_filter()?,
            options: options.into(),
        })? {
            CommandResult::Upsert(result) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Upsert",
            )),
        }
    }

    pub fn upsert_json<F, O>(
        &self,
        payload_json: &str,
        filter: F,
        options: O,
    ) -> Result<UpsertResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        let payload =
            DocumentValue::from_json_value(wardrobe_client::parse_json_str(payload_json, false)?)?;
        self.upsert(payload, filter, options)
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        match self.execute_command(Command::Read {
            filter: filter.into_operation_filter()?,
            options: options.into(),
        })? {
            CommandResult::Read(result) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Read",
            )),
        }
    }

    pub fn read_json<O>(&self, filter_json: &str, options: O) -> Result<ReadResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.read(filter, options)
    }

    pub fn count<F, O>(&self, filter: F, options: O) -> Result<usize>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        match self.execute_command(Command::Count {
            filter: filter.into_operation_filter()?,
            options: options.into(),
        })? {
            CommandResult::Count(count) => Ok(count),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Count",
            )),
        }
    }

    pub fn count_json<O>(&self, filter_json: &str, options: O) -> Result<usize>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.count(filter, options)
    }

    pub fn delete<F, O>(&self, filter: F, options: O) -> Result<DeleteResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        match self.execute_command(Command::Delete {
            filter: filter.into_operation_filter()?,
            options: options.into(),
        })? {
            CommandResult::Delete(result) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Delete",
            )),
        }
    }

    pub fn delete_json<O>(&self, filter_json: &str, options: O) -> Result<DeleteResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.delete(filter, options)
    }

    pub fn inspect<F, O>(&self, filter: F, options: O) -> Result<InspectResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        match self.execute_command(Command::Inspect {
            filter: filter.into_operation_filter()?,
            options: options.into(),
        })? {
            CommandResult::Inspect(result) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for Inspect",
            )),
        }
    }

    pub fn inspect_json<O>(&self, filter_json: &str, options: O) -> Result<InspectResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.inspect(filter, options)
    }

    pub fn commit(mut self) -> Result<TransactionResult> {
        self.finished = true;
        boundary_execution::commit_transaction_session(self.engine, &self.transaction_id)
    }

    pub fn rollback(mut self) -> Result<TransactionResult> {
        self.finished = true;
        boundary_execution::rollback_transaction_session(self.engine, &self.transaction_id)
    }
}

impl Drop for WardrobeTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = boundary_execution::rollback_transaction_session(
                self.engine,
                &self.transaction_id,
            );
        }
    }
}

impl Default for WardrobeEngineBuilder {
    fn default() -> Self {
        Self {
            config: WardrobeConfig::default(),
        }
    }
}

impl WardrobeEngineBuilder {
    pub fn config(mut self, config: WardrobeConfig) -> Self {
        self.config = config;
        self
    }

    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.config.data.directory = directory.into();
        self
    }

    pub fn access_mode(mut self, access_mode: AccessMode) -> Self {
        self.config.data.access_mode = access_mode;
        self
    }

    pub fn max_cached_drawers(mut self, max_cached_drawers: usize) -> Self {
        self.config.cache.max_cached_drawers = Some(max_cached_drawers);
        self
    }

    pub fn durability(mut self, durability_policy: DurabilityPolicy) -> Self {
        self.config.wal.durability = durability_policy;
        self
    }

    pub fn wal_checkpoint_thresholds(
        mut self,
        checkpoint_size_bytes: u64,
        checkpoint_ops: u64,
    ) -> Self {
        self.config.wal.checkpoint_size_bytes = checkpoint_size_bytes;
        self.config.wal.checkpoint_ops = checkpoint_ops;
        self
    }

    pub fn open(self) -> Result<WardrobeEngine> {
        WardrobeEngine::open_with_config(self.config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(test_name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("wardrobe_engine_{test_name}_{nanos}"))
    }

    #[test]
    fn engine_open_does_not_configure_application_logging_by_default() {
        let _guard = crate::wrdb_lib::application_logging::test_logging_guard();
        crate::wrdb_lib::application_logging::shutdown_application_logging();
        let storage = temp_dir("logging_default");
        let engine = WardrobeEngine::open(&storage.to_string_lossy()).expect("engine should open");

        assert!(!crate::wrdb_lib::application_logging::application_logging_is_configured());

        drop(engine);
        let _ = std::fs::remove_dir_all(storage);
    }

    #[test]
    fn operation_selection_merges_drawers_queries_and_pointers() {
        let selection = OperationSelection::from_filter(OperationFilter::many(vec![
            OperationFilter::drawer("@gem"),
            OperationFilter::pointer("ruby"),
            OperationFilter::query(json!({"power": 42})),
        ]))
        .expect("selection should merge");

        assert_eq!(selection.required_drawer("read").unwrap(), "gem");
        assert_eq!(selection.query, Some(DocumentValue::from(json!({"power": 42}))));
        assert_eq!(
            selection.resolved_pointers().unwrap(),
            vec!["@gem:ruby".to_string()]
        );

        let full_pointer =
            OperationSelection::from_filter(OperationFilter::pointer("@tool:hammer"))
                .expect("full pointer should merge");
        assert_eq!(full_pointer.required_drawer("read").unwrap(), "tool");
        assert_eq!(
            full_pointer.resolved_pointers().unwrap(),
            vec!["@tool:hammer".to_string()]
        );

        let empty_query =
            OperationSelection::from_filter(OperationFilter::Query(json!({}).into())).unwrap();
        assert_eq!(empty_query.query, Some(DocumentValue::from(json!({}))));
        let empty_query =
            OperationSelection::from_filter(OperationFilter::query(json!({}))).unwrap();
        assert!(empty_query.query.is_none());
        assert!(
            OperationSelection::from_filter(OperationFilter::query(Value::Null))
                .unwrap()
                .query
                .is_none()
        );

        assert!(
            OperationSelection::from_filter(OperationFilter::many(vec![
                OperationFilter::drawer("gem"),
                OperationFilter::drawer("tool"),
            ]))
            .is_err()
        );
        assert!(
            OperationSelection::from_filter(OperationFilter::many(vec![
                OperationFilter::query(json!({"a": 1})),
                OperationFilter::query(json!({"b": 2})),
            ]))
            .is_err()
        );
        assert!(
            OperationSelection::default()
                .required_drawer("read")
                .is_err()
        );
        assert!(
            OperationSelection::from_filter(OperationFilter::pointer("ruby"))
                .unwrap()
                .resolved_pointers()
                .is_err()
        );
    }

    #[test]
    fn upsert_context_and_record_target_cover_pointer_and_error_paths() {
        let context = UpsertContext::from_filter(OperationFilter::many(vec![
            OperationFilter::drawer("gem"),
            OperationFilter::query(json!({"power": 42})),
        ]))
        .expect("context should build");
        assert_eq!(context.drawer_name(), Some("gem"));
        assert_eq!(context.query, Some(DocumentValue::from(json!({"power": 42}))));

        assert!(
            UpsertContext::from_filter(OperationFilter::many(vec![
                OperationFilter::pointer("@gem:ruby"),
                OperationFilter::pointer("@gem:sapphire"),
            ]))
            .is_err()
        );

        let pointer_context =
            UpsertContext::from_filter(OperationFilter::pointer("@gem:ruby")).unwrap();
        let (drawer, payload) =
            upsert_record_target(json!({"power": 42}).into(), &pointer_context)
                .expect("pointer target should inject id");
        assert_eq!(drawer, "gem");
        assert_eq!(payload["_id"], "ruby");

        let drawer_context = UpsertContext::from_filter(OperationFilter::drawer("gem")).unwrap();
        let no_filter_context = UpsertContext {
            drawer_name: None,
            pointer: None,
            query: None,
        };
        let (drawer, payload) =
            upsert_record_target(json!({"_id": "@tool"}).into(), &no_filter_context)
                .expect("drawer-only id should provide drawer");
        assert_eq!(drawer, "tool");
        assert!(payload.get("_id").is_none());
        assert!(upsert_record_target(json!({"_id": "@tool"}).into(), &drawer_context).is_err());

        let (drawer, payload) =
            upsert_record_target(json!({"_id": "@tool:hammer"}).into(), &no_filter_context)
                .expect("full pointer id should provide drawer");
        assert_eq!(drawer, "tool");
        assert_eq!(payload["_id"], "@tool:hammer");

        assert!(upsert_record_target(json!(["not", "object"]).into(), &drawer_context).is_err());
        assert!(
            upsert_record_target(
                json!({"_id": "@tool:hammer"}).into(),
                &UpsertContext {
                    drawer_name: Some("gem".to_string()),
                    pointer: None,
                    query: None,
                },
            )
            .is_err()
        );
        assert!(
            upsert_record_target(
                json!({"power": 42}).into(),
                &UpsertContext {
                    drawer_name: None,
                    pointer: None,
                    query: None,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn read_shape_record_pointer_and_merge_helpers_cover_branches() {
        let pointer_selection =
            OperationSelection::from_filter(OperationFilter::pointer("@gem:ruby")).unwrap();
        assert!(matches!(
            resolve_read_shape(None, &pointer_selection),
            ReturnShapeResolution::Record
        ));
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Pointers), &pointer_selection),
            ReturnShapeResolution::Pointers
        ));
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Exists), &pointer_selection),
            ReturnShapeResolution::Exists
        ));
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Record), &pointer_selection),
            ReturnShapeResolution::Record
        ));

        let query_selection = OperationSelection::from_filter(OperationFilter::many(vec![
            OperationFilter::drawer("gem"),
            OperationFilter::query(json!({"power": 42})),
        ]))
        .unwrap();
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Default), &query_selection),
            ReturnShapeResolution::Records
        ));
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Diagnostics), &query_selection),
            ReturnShapeResolution::Records
        ));
        assert!(matches!(
            resolve_read_shape(Some(ReturnShape::Records), &query_selection),
            ReturnShapeResolution::Records
        ));

        assert_eq!(
            record_pointer(&DocumentValue::from(json!({"_id": "@gem:lnk_ruby"})), None),
            Some("@gem:ruby".to_string())
        );
        assert_eq!(
            record_pointer(&DocumentValue::from(json!({"_id": "ruby"})), Some("gem")),
            Some("@gem:ruby".to_string())
        );
        assert_eq!(
            record_pointer(&DocumentValue::from(json!({"name": "ruby"})), Some("gem")),
            None
        );
        assert_eq!(
            record_pointer(&DocumentValue::from(json!({"_id": 7})), Some("gem")),
            None
        );

        let mut existing = DocumentValue::from(json!({"_id": "ruby", "power": 1, "keep": true}));
        merge_payload_into_record(
            &mut existing,
            &DocumentValue::from(json!({"_id": "ignored", "power": 99})),
        )
        .expect("merge should succeed");
        assert_eq!(existing, json!({"_id": "ruby", "power": 99, "keep": true}));
        assert!(
            merge_payload_into_record(
                &mut DocumentValue::Null,
                &DocumentValue::from(json!({})),
            )
            .is_err()
        );
        assert!(merge_payload_into_record(&mut existing, &DocumentValue::Null).is_err());
    }
}
