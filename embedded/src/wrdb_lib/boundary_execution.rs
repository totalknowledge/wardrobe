use super::{
    ActiveTransaction, BackupArchive, CheckReport, Command, CommandResult, DrawerInspectionMetrics,
    RestoreReport, StorageCoordinate, StorageDiagnosis, StorageInventory, StorageScope,
    TransactionResult, TransactionStatus, TransactionTarget, WardrobeEngine,
};
use crate::wrdb_lib::catalog_lifecycle;
use crate::wrdb_lib::catalog_validation;
use crate::wrdb_lib::command::dispatch as command_dispatch;
use crate::wrdb_lib::database::Database;
use crate::wrdb_lib::registry::CatalogRegistry;
use crate::wrdb_lib::routing::{self, DatabaseRoute};
use crate::wrdb_lib::wal::{self, WalVerification};
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::PathBuf;
use std::sync::RwLock;

pub(super) fn show_tenants(engine: &WardrobeEngine) -> Result<Vec<String>> {
    let registry = WardrobeEngine::read_lock(&engine.registry)?;
    crate::wrdb_lib::discovery::show_tenants(&engine.root_directory, &registry)
}

pub(super) fn show_databases(engine: &WardrobeEngine) -> Result<Vec<StorageInventory>> {
    let registry = WardrobeEngine::read_lock(&engine.registry)?;
    crate::wrdb_lib::discovery::show_databases(&engine.root_directory, &registry)
}

pub(super) fn verify_wal(
    engine: &WardrobeEngine,
    database_name: Option<&str>,
) -> Result<WalVerification> {
    wal::verify(&engine.root_directory, database_name)
}

pub(super) fn show_schemas(engine: &WardrobeEngine, database_name: &str) -> Result<Vec<String>> {
    let registry = WardrobeEngine::read_lock(&engine.registry)?;
    crate::wrdb_lib::discovery::show_schemas(&engine.root_directory, &registry, database_name)
}

pub(super) fn show_drawers(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
) -> Result<Vec<StorageInventory>> {
    let registry = WardrobeEngine::read_lock(&engine.registry)?;
    crate::wrdb_lib::discovery::show_drawers(
        &engine.root_directory,
        &registry,
        database_name,
        schema_name,
    )
}

pub(super) fn execute(
    engine: &WardrobeEngine,
    coordinate: StorageCoordinate,
    command: Command,
) -> Result<CommandResult> {
    let database_name = routing::coordinate_catalog_database(&coordinate);
    let schema_name = coordinate.bay().to_string();
    let implicit_drawer_name = {
        let registry = WardrobeEngine::read_lock(&engine.registry)?;
        validate_command_against_registry(&registry, &database_name, &schema_name, &command)?
    };
    let database_path = routing::coordinate_database_path(&engine.root_directory, &coordinate)?;
    wal::append_command(engine, &database_path, Some(&schema_name), &command)?;
    let database = engine.database_for_route(DatabaseRoute::Coordinate(coordinate))?;
    let result = command_dispatch::execute_in_database::<WardrobeEngine>(&database, command, None)?;
    register_implicit_drawer_if_upsert(
        engine,
        &database_name,
        &schema_name,
        implicit_drawer_name,
        database_path,
        &result,
    )?;
    Ok(result)
}

pub(super) fn execute_in_scope(
    engine: &WardrobeEngine,
    scope: StorageScope,
    command: Command,
) -> Result<CommandResult> {
    routing::validate_scope(&scope)?;

    match scope {
        StorageScope::Tenant {
            tenant_id,
            wardrobe,
            bay,
        } => execute_for_tenant(engine, &tenant_id, &wardrobe, &bay, command),
        StorageScope::Wardrobe { wardrobe } => {
            let database_path = routing::database_scope_path(&engine.root_directory, &wardrobe)?;
            wal::append_command(engine, &database_path, None, &command)?;
            let database = engine.database_for_route(DatabaseRoute::Database(wardrobe))?;
            command_dispatch::execute_in_database::<WardrobeEngine>(&database, command, None)
        }
        StorageScope::Bay { wardrobe, bay } => {
            let implicit_drawer_name = {
                let registry = WardrobeEngine::read_lock(&engine.registry)?;
                validate_command_against_registry(&registry, &wardrobe, &bay, &command)?
            };
            let database_path =
                routing::schema_scope_path(&engine.root_directory, &wardrobe, &bay)?;
            wal::append_command(engine, &database_path, Some(&bay), &command)?;
            let routed_database =
                engine.database_for_route(DatabaseRoute::schema(wardrobe.clone(), bay.clone()))?;
            let result = command_dispatch::execute_in_database::<WardrobeEngine>(
                &routed_database,
                command,
                None,
            )?;
            register_implicit_drawer_if_upsert(
                engine,
                &wardrobe,
                &bay,
                implicit_drawer_name,
                database_path,
                &result,
            )?;
            Ok(result)
        }
        StorageScope::Drawer { namespace } => {
            wal::append_command(engine, &engine.root_directory, Some(&namespace), &command)?;
            command_dispatch::execute_in_database::<WardrobeEngine>(
                &engine.database_core,
                command,
                Some(namespace.as_str()),
            )
        }
    }
}

pub(super) fn create_database(
    engine: &WardrobeEngine,
    database_name: &str,
) -> Result<StorageInventory> {
    catalog_lifecycle::create_database(
        &engine.root_directory,
        &engine.registry,
        database_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn create_schema(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
) -> Result<StorageInventory> {
    catalog_lifecycle::create_schema(
        &engine.root_directory,
        &engine.registry,
        database_name,
        schema_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn create_drawer(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
    drawer_name: &str,
) -> Result<StorageInventory> {
    catalog_lifecycle::create_drawer(
        &engine.root_directory,
        &engine.registry,
        database_name,
        schema_name,
        drawer_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn register_tenant_route(
    engine: &WardrobeEngine,
    tenant_id: &str,
    database_name: &str,
    location: &str,
) -> Result<StorageInventory> {
    catalog_lifecycle::register_tenant_route(
        &engine.root_directory,
        &engine.registry,
        tenant_id,
        database_name,
        location,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn drop_database(engine: &WardrobeEngine, database_name: &str) -> Result<Value> {
    catalog_lifecycle::drop_database(
        &engine.root_directory,
        &engine.registry,
        database_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn drop_schema(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
) -> Result<Value> {
    catalog_lifecycle::drop_schema(
        &engine.root_directory,
        &engine.registry,
        database_name,
        schema_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn drop_drawer(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
    drawer_name: &str,
) -> Result<Value> {
    catalog_lifecycle::drop_drawer(
        &engine.root_directory,
        &engine.registry,
        database_name,
        schema_name,
        drawer_name,
        |command| wal::append_command(engine, &engine.root_directory, None, command),
    )
}

pub(super) fn execute_for_tenant(
    engine: &WardrobeEngine,
    tenant_id: &str,
    database_name: &str,
    schema_name: &str,
    command: Command,
) -> Result<CommandResult> {
    catalog_validation::validate_tenant_identifier(tenant_id)?;
    catalog_validation::validate_database_name(database_name)?;
    catalog_validation::validate_optional_schema_name(schema_name)?;

    let tenant_route = {
        let registry = WardrobeEngine::read_lock(&engine.registry)?;
        registry.tenant_route(tenant_id).ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("Tenant '{tenant_id}' is not registered in the catalog"),
            )
        })?
    };

    if tenant_route.database != database_name {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("Tenant '{tenant_id}' is not routed to database '{database_name}'"),
        ));
    }

    let implicit_drawer_name = {
        let registry = WardrobeEngine::read_lock(&engine.registry)?;
        validate_command_against_registry(&registry, database_name, schema_name, &command)?
    };

    let route_path =
        catalog_validation::catalog_location_path(&engine.root_directory, &tenant_route.location);
    let schema_path = routing::tenant_schema_path(&route_path, schema_name);
    wal::append_command(engine, &schema_path, Some(schema_name), &command)?;
    let routed_database = RwLock::new(Database::initialize_with_access_mode(
        &schema_path,
        engine.max_cached_drawers,
        engine.wal_size_threshold_bytes,
        engine.wal_ops_threshold_count,
        engine.durability_policy.clone(),
        engine.access_mode(),
    )?);
    if engine.access_mode() == crate::AccessMode::ReadWrite {
        wal::recover_database::<WardrobeEngine>(&routed_database)?;
    }
    let result =
        command_dispatch::execute_in_database::<WardrobeEngine>(&routed_database, command, None)?;
    register_implicit_drawer_if_upsert(
        engine,
        database_name,
        schema_name,
        implicit_drawer_name,
        schema_path,
        &result,
    )?;
    Ok(result)
}

pub(super) fn begin_transaction_session(
    engine: &WardrobeEngine,
    scope: Option<StorageScope>,
) -> Result<TransactionResult> {
    crate::CommandAccess::TRANSACTION.validate(engine.access_mode())?;

    let (target, drawer_namespace, catalog_schema) = match scope {
        None => (TransactionTarget::Root, None, None),
        Some(scope) => {
            routing::validate_scope(&scope)?;
            match scope {
                StorageScope::Wardrobe { wardrobe } => {
                    let db = engine.database_for_route(DatabaseRoute::Database(wardrobe))?;
                    (TransactionTarget::Routed(db), None, None)
                }
                StorageScope::Bay { wardrobe, bay } => {
                    let schema_path =
                        routing::schema_scope_path(&engine.root_directory, &wardrobe, &bay)?;
                    let db = engine
                        .database_for_route(DatabaseRoute::schema(wardrobe.clone(), bay.clone()))?;
                    (
                        TransactionTarget::Routed(db),
                        None,
                        Some((wardrobe, bay, schema_path)),
                    )
                }
                StorageScope::Drawer { namespace } => {
                    (TransactionTarget::Root, Some(namespace), None)
                }
                StorageScope::Tenant {
                    tenant_id,
                    wardrobe,
                    bay,
                } => {
                    catalog_validation::validate_tenant_identifier(&tenant_id)?;
                    catalog_validation::validate_database_name(&wardrobe)?;
                    catalog_validation::validate_optional_schema_name(&bay)?;
                    let tenant_route = {
                        let registry = WardrobeEngine::read_lock(&engine.registry)?;
                        registry.tenant_route(&tenant_id).ok_or_else(|| {
                            Error::new(
                                ErrorKind::NotFound,
                                format!("Tenant '{tenant_id}' is not registered in the catalog"),
                            )
                        })?
                    };
                    if tenant_route.database != wardrobe {
                        return Err(Error::new(
                            ErrorKind::NotFound,
                            format!(
                                "Tenant '{tenant_id}' is not routed to wardrobe '{wardrobe}'"
                            ),
                        ));
                    }
                    let route_path = catalog_validation::catalog_location_path(
                        &engine.root_directory,
                        &tenant_route.location,
                    );
                    let schema_path = routing::tenant_schema_path(&route_path, &bay);
                    let routed_db = std::sync::Arc::new(RwLock::new(
                        Database::initialize_with_access_mode(
                            &schema_path,
                            engine.max_cached_drawers,
                            engine.wal_size_threshold_bytes,
                            engine.wal_ops_threshold_count,
                            engine.durability_policy.clone(),
                            engine.access_mode(),
                        )?,
                    ));
                    if engine.access_mode() == crate::AccessMode::ReadWrite {
                        wal::recover_database::<WardrobeEngine>(&routed_db)?;
                    }
                    (
                        TransactionTarget::Routed(routed_db),
                        None,
                        Some((wardrobe, bay, schema_path)),
                    )
                }
            }
        }
    };

    let session = match &target {
        TransactionTarget::Root => wal::TransactionSession::begin(&engine.database_core)?,
        TransactionTarget::Routed(db) => wal::TransactionSession::begin(db)?,
    };
    let transaction_id = session.tx_id.clone();

    let mut active = engine
        .active_transactions
        .lock()
        .map_err(|_| Error::other("Wardrobe active transactions lock was poisoned"))?;
    active.insert(
        transaction_id.clone(),
        ActiveTransaction {
            session,
            target,
            drawer_namespace,
            catalog_schema,
        },
    );

    Ok(TransactionResult {
        transaction_id,
        status: TransactionStatus::Active,
    })
}

pub(super) fn execute_in_transaction_session(
    engine: &WardrobeEngine,
    transaction_id: &str,
    command: Command,
) -> Result<CommandResult> {
    let mut active_map = engine
        .active_transactions
        .lock()
        .map_err(|_| Error::other("Wardrobe active transactions lock was poisoned"))?;
    let active = active_map.get_mut(transaction_id).ok_or_else(|| {
        Error::new(
            ErrorKind::NotFound,
            format!("Transaction '{transaction_id}' is not active"),
        )
    })?;

    if let Some((database_name, schema_name, _)) = &active.catalog_schema {
        let registry = WardrobeEngine::read_lock(&engine.registry)?;
        validate_command_against_registry(&registry, database_name, schema_name, &command)?;
    }

    WardrobeEngine::execute_command_in_session(
        &mut active.session,
        command,
        active.drawer_namespace.as_deref(),
    )
}

pub(super) fn commit_transaction_session(
    engine: &WardrobeEngine,
    transaction_id: &str,
) -> Result<TransactionResult> {
    let active = {
        let mut active_map = engine
            .active_transactions
            .lock()
            .map_err(|_| Error::other("Wardrobe active transactions lock was poisoned"))?;
        active_map.remove(transaction_id).ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("Transaction '{transaction_id}' is not active"),
            )
        })?
    };

    let touched_drawers = active.session.touched_drawers.clone();
    let operations = active.session.operations.clone();
    let catalog_schema = active.catalog_schema;
    let commit_result = match &active.target {
        TransactionTarget::Root => active
            .session
            .commit_to(&engine.database_core, WardrobeEngine::apply_wal_operations),
        TransactionTarget::Routed(db) => active
            .session
            .commit_to(db, WardrobeEngine::apply_wal_operations),
    };
    commit_result?;
    engine.bump_committed_transaction(&operations, &touched_drawers)?;

    if let Some((database_name, schema_name, schema_path)) = catalog_schema {
        for drawer_name in touched_drawers {
            let _ = register_implicit_drawer(
                engine,
                &database_name,
                &schema_name,
                &drawer_name,
                schema_path.join(format!("{drawer_name}.drw")),
            );
        }
    }

    Ok(TransactionResult {
        transaction_id: transaction_id.to_string(),
        status: TransactionStatus::Committed,
    })
}

pub(super) fn rollback_transaction_session(
    engine: &WardrobeEngine,
    transaction_id: &str,
) -> Result<TransactionResult> {
    let active = {
        let mut active_map = engine
            .active_transactions
            .lock()
            .map_err(|_| Error::other("Wardrobe active transactions lock was poisoned"))?;
        active_map.remove(transaction_id).ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("Transaction '{transaction_id}' is not active"),
            )
        })?
    };
    drop(active);

    Ok(TransactionResult {
        transaction_id: transaction_id.to_string(),
        status: TransactionStatus::RolledBack,
    })
}

pub(super) fn execute_command(engine: &WardrobeEngine, command: Command) -> Result<CommandResult> {
    let implicit_drawer = {
        let registry = WardrobeEngine::read_lock(&engine.registry)?;
        implicit_qualified_drawer(&registry, &command)
    };
    let result = command_dispatch::execute_command(engine, command)?;
    register_implicit_qualified_drawer_if_upsert(engine, implicit_drawer, &result)?;
    Ok(result)
}

fn validate_command_against_registry(
    registry: &CatalogRegistry,
    database_name: &str,
    schema_name: &str,
    command: &Command,
) -> Result<Option<String>> {
    if let Some(drawer_name) =
        implicit_drawer_for_schema(registry, database_name, schema_name, command)
    {
        return Ok(Some(drawer_name));
    }

    command_dispatch::validate_command_against_registry(
        registry,
        database_name,
        schema_name,
        command,
    )?;
    Ok(None)
}

fn implicit_drawer_for_schema(
    registry: &CatalogRegistry,
    database_name: &str,
    schema_name: &str,
    command: &Command,
) -> Option<String> {
    if !matches!(command, Command::Upsert { .. }) {
        return None;
    }

    if !registry.contains_schema(database_name, schema_name) {
        return None;
    }

    let drawer_name = command_dispatch::command_drawer_name(command)?;
    if registry.contains_drawer(database_name, schema_name, &drawer_name) {
        return None;
    }

    Some(drawer_name)
}

fn register_implicit_drawer_if_upsert(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
    drawer_name: Option<String>,
    schema_path: PathBuf,
    result: &CommandResult,
) -> Result<()> {
    if !matches!(result, CommandResult::Upsert(_)) {
        return Ok(());
    }

    let Some(drawer_name) = drawer_name else {
        return Ok(());
    };

    register_implicit_drawer(
        engine,
        database_name,
        schema_name,
        &drawer_name,
        schema_path.join(format!("{drawer_name}.drw")),
    )
}

fn register_implicit_qualified_drawer_if_upsert(
    engine: &WardrobeEngine,
    drawer: Option<(String, String, String)>,
    result: &CommandResult,
) -> Result<()> {
    if !matches!(result, CommandResult::Upsert(_)) {
        return Ok(());
    }

    let Some((database_name, schema_name, drawer_name)) = drawer else {
        return Ok(());
    };

    let schema_path = catalog_validation::schema_storage_path(
        &catalog_validation::database_path_from_name(&engine.root_directory, &database_name)?,
        &schema_name,
    );
    register_implicit_drawer(
        engine,
        &database_name,
        &schema_name,
        &drawer_name,
        schema_path.join(format!("{drawer_name}.drw")),
    )
}

fn register_implicit_drawer(
    engine: &WardrobeEngine,
    database_name: &str,
    schema_name: &str,
    drawer_name: &str,
    drawer_path: PathBuf,
) -> Result<()> {
    catalog_validation::validate_database_name(database_name)?;
    catalog_validation::validate_optional_schema_name(schema_name)?;
    catalog_validation::validate_drawer_name(drawer_name)?;

    let mut registry = WardrobeEngine::write_lock(&engine.registry)?;
    if registry.contains_drawer(database_name, schema_name, drawer_name) {
        return Ok(());
    }

    registry.register_drawer(
        database_name,
        schema_name,
        drawer_name,
        drawer_path.to_string_lossy().into_owned(),
    );
    registry.persist_to_root(&engine.root_directory)
}

fn implicit_qualified_drawer(
    registry: &CatalogRegistry,
    command: &Command,
) -> Option<(String, String, String)> {
    if !matches!(command, Command::Upsert { .. }) {
        return None;
    }

    let drawer_name = command_dispatch::command_drawer_name(command)?;
    let (database, schema, drawer) = split_qualified_drawer_path(&drawer_name)?;
    if !registry.contains_schema(&database, &schema)
        || registry.contains_drawer(&database, &schema, &drawer)
    {
        return None;
    }

    Some((database, schema, drawer))
}

/// Splits a qualified drawer address into wardrobe, bay and drawer components.
///
/// The last component is the drawer and the one before it is the bay; an empty
/// bay component (`wardrobe//drawer`) means the drawer has no bay and is kept as
/// an empty bay rather than collapsed. Leading, trailing and other empty
/// components are not part of a qualified address.
pub(crate) fn split_qualified_drawer_path(path: &str) -> Option<(String, String, String)> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    if parts.len() < 3 {
        return None;
    }

    let drawer = parts[parts.len() - 1];
    let schema = parts[parts.len() - 2];
    let database_parts = &parts[..parts.len() - 2];
    if drawer.is_empty() || database_parts.iter().any(|part| part.is_empty()) {
        return None;
    }

    Some((
        database_parts.join("/"),
        schema.to_string(),
        drawer.to_string(),
    ))
}

impl command_dispatch::BoundaryCommandExecutor for WardrobeEngine {
    fn append_boundary_wal(&self, command: &Command) -> Result<()> {
        wal::append_command(self, &self.root_directory, None, command)
    }

    fn show_tenants(&self) -> Result<Vec<String>> {
        WardrobeEngine::show_tenants(self)
    }

    fn show_databases(&self) -> Result<Vec<StorageInventory>> {
        WardrobeEngine::show_databases(self)
    }

    fn verify_wal(&self, database_name: Option<&str>) -> Result<WalVerification> {
        WardrobeEngine::verify_wal(self, database_name)
    }

    fn show_schemas(&self, database_name: &str) -> Result<Vec<String>> {
        WardrobeEngine::show_schemas(self, database_name)
    }

    fn show_drawers(
        &self,
        database_name: &str,
        schema_name: &str,
    ) -> Result<Vec<StorageInventory>> {
        WardrobeEngine::show_drawers(self, database_name, schema_name)
    }

    fn create_database(&self, database_name: &str) -> Result<StorageInventory> {
        WardrobeEngine::create_database(self, database_name)
    }

    fn create_schema(&self, database_name: &str, schema_name: &str) -> Result<StorageInventory> {
        WardrobeEngine::create_schema(self, database_name, schema_name)
    }

    fn create_drawer(
        &self,
        database_name: &str,
        schema_name: &str,
        drawer_name: &str,
    ) -> Result<StorageInventory> {
        WardrobeEngine::create_drawer(self, database_name, schema_name, drawer_name)
    }

    fn register_tenant_route(
        &self,
        tenant_id: &str,
        database_name: &str,
        location: &str,
    ) -> Result<StorageInventory> {
        WardrobeEngine::register_tenant_route(self, tenant_id, database_name, location)
    }

    fn drop_database(&self, database_name: &str) -> Result<Value> {
        WardrobeEngine::drop_database(self, database_name)
    }

    fn drop_schema(&self, database_name: &str, schema_name: &str) -> Result<Value> {
        WardrobeEngine::drop_schema(self, database_name, schema_name)
    }

    fn drop_drawer(
        &self,
        database_name: &str,
        schema_name: &str,
        drawer_name: &str,
    ) -> Result<Value> {
        WardrobeEngine::drop_drawer(self, database_name, schema_name, drawer_name)
    }

    fn inspect_drawer(&self, drawer_name: &str) -> Result<DrawerInspectionMetrics> {
        WardrobeEngine::inspect_drawer(self, drawer_name)
    }

    fn check_path(&self, path: &str) -> Result<CheckReport> {
        WardrobeEngine::check_path(self, path)
    }

    fn diagnose_storage(&self) -> Result<StorageDiagnosis> {
        WardrobeEngine::diagnose_storage(self)
    }

    fn list_drawer_names(&self) -> Result<Vec<String>> {
        WardrobeEngine::list_drawer_names(self)
    }

    fn cached_drawer_count(&self) -> Result<usize> {
        WardrobeEngine::cached_drawer_count(self)
    }

    fn revision_status(&self, path: Option<&str>) -> Result<Value> {
        self.revision_status(path)
    }

    fn cache_status(&self, path: Option<&str>) -> Result<Value> {
        self.cache_status(path)
    }

    fn backup_archive(&self, source_path: &str) -> Result<BackupArchive> {
        WardrobeEngine::backup_archive(self, source_path)
    }

    fn restore_archive(
        &self,
        destination_path: &str,
        archive: BackupArchive,
    ) -> Result<RestoreReport> {
        WardrobeEngine::restore_archive(self, destination_path, archive)
    }

    fn manage_user(&self, action: &str, payload: Value) -> Result<Value> {
        WardrobeEngine::manage_user(self, action, payload)
    }

    fn execute_for_tenant(
        &self,
        tenant_id: &str,
        database_name: &str,
        schema_name: &str,
        command: Command,
    ) -> Result<CommandResult> {
        WardrobeEngine::execute_for_tenant(self, tenant_id, database_name, schema_name, command)
    }

    fn execute(&self, coordinate: StorageCoordinate, command: Command) -> Result<CommandResult> {
        WardrobeEngine::execute(self, coordinate, command)
    }

    fn execute_in_scope(&self, scope: StorageScope, command: Command) -> Result<CommandResult> {
        WardrobeEngine::execute_in_scope(self, scope, command)
    }

    fn execute_local(&self, command: Command) -> Result<CommandResult> {
        match command {
            Command::Read { filter, options } => {
                WardrobeEngine::read(self, filter, options).map(CommandResult::Read)
            }
            command => command_dispatch::execute_in_database::<WardrobeEngine>(
                &self.database_core,
                command,
                None,
            ),
        }
    }

    fn begin_transaction(&self, scope: Option<StorageScope>) -> Result<TransactionResult> {
        begin_transaction_session(self, scope)
    }

    fn execute_in_transaction(
        &self,
        transaction_id: &str,
        command: Command,
    ) -> Result<CommandResult> {
        execute_in_transaction_session(self, transaction_id, command)
    }

    fn commit_transaction(&self, transaction_id: &str) -> Result<TransactionResult> {
        commit_transaction_session(self, transaction_id)
    }

    fn rollback_transaction(&self, transaction_id: &str) -> Result<TransactionResult> {
        rollback_transaction_session(self, transaction_id)
    }
}
