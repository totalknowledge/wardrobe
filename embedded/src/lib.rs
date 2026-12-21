#![deny(unsafe_code)]

use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

pub use crate as wardrobe_embedded;
pub use wardrobe_client::{
    AccessMode, AccessModeError, AlterRequest, BackupArchive, BackupArchiveFile, BatchResult,
    Binary, BinarySubtype, Bson, BsonDocument, CheckEntry, CheckReport, ClientPoolConfig, Command,
    CommandAccess, CommandResult, CompactMode, CompactRequest, ConnectionTarget, CreateRequest,
    CreateResult, DEFAULT_ACQUISITION_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_NETWORK_PORT, DeleteResult, DocumentMap, DocumentValue,
    DrawerInspectionMetrics, DriverKind, DropRequest, FilterInput, InspectResult, IntoBayName,
    NormalizedPayload, OperationFilter, OperationOptions, OrderDirection, PROTOCOL_MAGIC,
    PaginatedReadResult, PaginationMetadata, PayloadEncoding, PayloadInput, PermissionRequest,
    PermissionScopeDescriptor, ProtocolFrame, ProtocolOpcode, QueryModifiers, ReadResult,
    RestoreReport, ReturnShape, StatusRequest, StatusRequestOutput, StorageCoordinate,
    StorageDiagnosis, StorageInventory, StorageLocator, StorageScope, TransactionResult,
    TransactionStatus, TypedStatusRequest, UpsertResult, VacuumReport, WalVerification, bson,
    detect_payload_encoding, normalize_filter_bytes, normalize_payload_bytes,
    normalized_payload_to_json_value, parse_json_str,
};

#[doc(hidden)]
pub mod wrdb_lib;

pub mod engine;

pub use engine::{WardrobeEngine, WardrobeEngineBuilder, WardrobeTransaction};
pub use wrdb_lib::application_logging::{
    ApplicationLogDestination, ApplicationLogEvent, ApplicationLogFormat, ApplicationLogLevel,
    ApplicationLoggingConfig, application_logging_is_configured, emit_application_log,
    init_application_logging, shutdown_application_logging,
};
pub use wrdb_lib::distributed::{
    DistributedConfig, EffectiveDrawerConfig, OfflineMode, ReadStrategy, WriteStrategy,
};
pub use wrdb_lib::config::{
    CacheConfig, CertificateIdentity, CertificateRecord, ClientCertificateProfile, ClientTlsConfig,
    DataConfig, NetworkConfig, PkiInitialization, SecurityConfig, SecurityMode, TransactionConfig,
    TransactionRecoveryMode, WalConfig, WardrobeConfig, certificate_identity_from_der,
    certificate_identity_from_pem, certificate_is_revoked, initialize_managed_pki,
    issue_managed_client_certificate, list_managed_certificates, managed_identity_certificates,
    reissue_managed_server_certificate, remove_managed_identity, renew_managed_client_certificate,
    revoke_managed_certificate, rotate_managed_ca,
};
pub use wrdb_lib::registry::CATALOG_FILE_NAME;
pub use wrdb_lib::wal::{DurabilityPolicy, RecoveryRequiredError, WAL_FILE_NAME};

pub struct WardrobeClient {
    target: ConnectionTarget,
    backend: ClientBackend,
}

enum ClientBackend {
    Local(Box<WardrobeEngine>),
    Remote(Box<wardrobe_client::WardrobeClient>),
    Distributed(Box<crate::wrdb_lib::distributed::DistributedClient>),
}

macro_rules! expect_client_result {
    ($result:expr, $variant:ident) => {
        match $result? {
            CommandResult::$variant(value) => Ok(value),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                concat!(
                    "Wardrobe returned an unexpected result for ",
                    stringify!($variant)
                ),
            )),
        }
    };
}

impl WardrobeClient {
    pub fn open(target: impl AsRef<str>) -> Result<Self> {
        Self::open_with_mode(target, AccessMode::default())
    }

    pub fn open_with_mode(target: impl AsRef<str>, access_mode: AccessMode) -> Result<Self> {
        Self::open_with_options(target, access_mode, None)
    }

    pub fn open_with_tls(target: impl AsRef<str>, tls: ClientTlsConfig) -> Result<Self> {
        Self::open_with_options(target, AccessMode::default(), Some(tls))
    }

    pub fn open_with_profile(target: impl AsRef<str>, profile: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_tls(target, ClientTlsConfig::from_profile(profile)?)
    }

    pub fn open_with_profile_and_mode(
        target: impl AsRef<str>,
        profile: impl AsRef<Path>,
        access_mode: AccessMode,
    ) -> Result<Self> {
        Self::open_with_options(
            target,
            access_mode,
            Some(ClientTlsConfig::from_profile(profile)?),
        )
    }

    pub fn open_with_options(
        target: impl AsRef<str>,
        access_mode: AccessMode,
        tls: Option<ClientTlsConfig>,
    ) -> Result<Self> {
        Self::open_with_options_and_pool(target, access_mode, tls, ClientPoolConfig::default())
    }

    pub fn open_with_pool(target: impl AsRef<str>, pool: ClientPoolConfig) -> Result<Self> {
        Self::open_with_options_and_pool(target, AccessMode::default(), None, pool)
    }

    pub fn open_with_mode_and_pool(
        target: impl AsRef<str>,
        access_mode: AccessMode,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        Self::open_with_options_and_pool(target, access_mode, None, pool)
    }

    pub fn open_with_options_and_pool(
        target: impl AsRef<str>,
        access_mode: AccessMode,
        tls: Option<ClientTlsConfig>,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        let target = ConnectionTarget::parse(target.as_ref())?;
        let backend = match &target {
            ConnectionTarget::EmbeddedPath(path) => {
                if tls.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "certificate profiles apply only to TCP Wardrobe connections",
                    ));
                }
                {
                    let engine = WardrobeEngine::builder()
                        .directory(path)
                        .access_mode(access_mode)
                        .open()?;
                    match crate::wrdb_lib::distributed::DistributedConfig::load_from_root(path)? {
                        Some(config) if config.is_enabled() => ClientBackend::Distributed(Box::new(
                            crate::wrdb_lib::distributed::DistributedClient::open(
                                engine,
                                config,
                                access_mode,
                            )?,
                        )),
                        _ => ClientBackend::Local(Box::new(engine)),
                    }
                }
            }
            target => {
                let remote = match tls {
                    Some(tls) => {
                        let config = wardrobe_client::ClientTlsConfig::new(
                            tls.ca_cert,
                            tls.client_cert,
                            tls.client_key,
                        );
                        wardrobe_client::WardrobeClient::open_target_with_pool(
                            target.clone(),
                            access_mode,
                            Some((&config, &tls.server_name)),
                            pool,
                        )?
                    }
                    None => wardrobe_client::WardrobeClient::open_target_with_pool(
                        target.clone(),
                        access_mode,
                        None,
                        pool,
                    )?,
                };
                ClientBackend::Remote(Box::new(remote))
            }
        };
        Ok(Self { target, backend })
    }

    pub fn pool_config(&self) -> Option<&ClientPoolConfig> {
        match &self.backend {
            ClientBackend::Local(_) | ClientBackend::Distributed(_) => None,
            ClientBackend::Remote(client) => Some(client.pool_config()),
        }
    }

    pub fn connection_opens(&self) -> u64 {
        match &self.backend {
            ClientBackend::Local(_) | ClientBackend::Distributed(_) => 0,
            ClientBackend::Remote(client) => client.connection_opens(),
        }
    }

    pub fn access_mode(&self) -> AccessMode {
        match &self.backend {
            ClientBackend::Local(engine) => engine.access_mode(),
            ClientBackend::Distributed(client) => client.local().access_mode(),
            ClientBackend::Remote(client) => client.access_mode(),
        }
    }

    #[doc(hidden)]
    pub fn distributed_remote_payload_reads(&self) -> u64 {
        match &self.backend {
            ClientBackend::Distributed(client) => client.remote_payload_reads(),
            _ => 0,
        }
    }

    pub fn connection_target(&self) -> &ConnectionTarget {
        &self.target
    }

    pub fn driver_kind(&self) -> DriverKind {
        self.target.driver_kind()
    }

    pub fn requires_embedded_engine(&self) -> bool {
        self.target.requires_embedded_engine()
    }

    pub fn uses_socket_transport(&self) -> bool {
        self.target.uses_socket_transport()
    }

    pub fn upsert<P, F, O>(&self, payload: P, filter: F, options: O) -> Result<UpsertResult>
    where
        P: PayloadInput,
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Upsert {
                payload: payload.into_document_value()?,
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Upsert
        )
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
        let payload = DocumentValue::from_json_value(parse_json_str(payload_json, false)?)?;
        self.upsert(payload, filter, options)
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Read {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Read
        )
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
        expect_client_result!(
            self.execute_command(Command::Count {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Count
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
        expect_client_result!(
            self.execute_command(Command::Delete {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Delete
        )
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
        expect_client_result!(
            self.execute_command(Command::Inspect {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Inspect
        )
    }

    pub fn inspect_json<O>(&self, filter_json: &str, options: O) -> Result<InspectResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.inspect(filter, options)
    }

    pub fn compact<C>(&self, request: C) -> Result<VacuumReport>
    where
        C: Into<CompactRequest>,
    {
        expect_client_result!(
            self.execute_command(Command::Compact(request.into())),
            Compact
        )
    }

    pub fn create<C>(&self, request: C) -> Result<CreateResult>
    where
        C: Into<CreateRequest>,
    {
        expect_client_result!(
            self.execute_command(Command::Create(request.into())),
            Create
        )
    }

    pub fn alter<A>(&self, request: A) -> Result<Value>
    where
        A: Into<AlterRequest>,
    {
        expect_client_result!(self.execute_command(Command::Alter(request.into())), Alter)
    }

    pub fn drop<D>(&self, request: D) -> Result<Value>
    where
        D: Into<DropRequest>,
    {
        expect_client_result!(self.execute_command(Command::Drop(request.into())), Drop)
    }

    pub fn backup(&self, source_path: &str) -> Result<BackupArchive> {
        expect_client_result!(
            self.execute_command(Command::Backup {
                source_path: source_path.into(),
            }),
            Backup
        )
    }

    pub fn restore(&self, destination_path: &str, archive: BackupArchive) -> Result<RestoreReport> {
        expect_client_result!(
            self.execute_command(Command::Restore {
                destination_path: destination_path.into(),
                archive,
            }),
            Restore
        )
    }

    pub fn grant(&self, request: PermissionRequest) -> Result<Value> {
        expect_client_result!(self.execute_command(Command::Grant(request)), Grant)
    }

    pub fn revoke(&self, request: PermissionRequest) -> Result<Value> {
        expect_client_result!(self.execute_command(Command::Revoke(request)), Revoke)
    }

    pub fn status<S>(&self, request: S) -> Result<S::Output>
    where
        S: StatusRequestOutput,
    {
        let payload = expect_client_result!(
            self.execute_command(Command::Status(request.into_status_request())),
            Status
        )?;
        S::decode_status_payload(payload)
    }

    pub fn execute(
        &self,
        coordinate: StorageCoordinate,
        command: Command,
    ) -> Result<CommandResult> {
        self.execute_command(Command::Execute {
            coordinate,
            command: Box::new(command),
        })
    }

    pub fn execute_in_scope(&self, scope: StorageScope, command: Command) -> Result<CommandResult> {
        self.execute_command(Command::ExecuteInScope {
            scope,
            command: Box::new(command),
        })
    }

    pub fn execute_for_tenant(
        &self,
        tenant_id: &str,
        wardrobe_name: &str,
        bay_name: &str,
        command: Command,
    ) -> Result<CommandResult> {
        self.execute_command(Command::ExecuteForTenant {
            tenant_id: tenant_id.to_string(),
            wardrobe_name: wardrobe_name.to_string(),
            bay_name: bay_name.to_string(),
            command: Box::new(command),
        })
    }

    pub fn batch(&self, commands: Vec<Command>) -> Result<BatchResult> {
        expect_client_result!(self.execute_command(Command::Batch { commands }), Batch)
    }

    pub fn begin_transaction(&self) -> Result<WardrobeClientTransaction<'_>> {
        self.begin_transaction_internal(None)
    }

    pub fn begin_transaction_in_scope(
        &self,
        scope: StorageScope,
    ) -> Result<WardrobeClientTransaction<'_>> {
        self.begin_transaction_internal(Some(scope))
    }

    fn begin_transaction_internal(
        &self,
        scope: Option<StorageScope>,
    ) -> Result<WardrobeClientTransaction<'_>> {
        let started = expect_client_result!(
            self.execute_command(Command::BeginTransaction { scope }),
            Transaction
        )?;
        Ok(WardrobeClientTransaction {
            client: self,
            transaction_id: started.transaction_id,
            finished: false,
        })
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_command(command),
            ClientBackend::Distributed(client) => client.execute_command(command),
            ClientBackend::Remote(client) => client.execute_command(command),
        }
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
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_bson(command_bson),
            ClientBackend::Distributed(client) => client.execute_bson(command_bson),
            ClientBackend::Remote(_) => Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native BSON execution",
            )),
        }
    }

    pub fn execute_bson_document(&self, command_document: BsonDocument) -> Result<BsonDocument> {
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_bson_document(command_document),
            ClientBackend::Distributed(client) => {
                let bytes = bson::to_vec(&command_document).map_err(|error| {
                    Error::new(ErrorKind::InvalidData, error.to_string())
                })?;
                let result = client.execute_bson(&bytes)?;
                bson::from_slice(&result).map_err(|error| Error::new(ErrorKind::InvalidData, error.to_string()))
            }
            ClientBackend::Remote(_) => Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native BSON execution",
            )),
        }
    }

    /// Stop new remote acquisitions, wake waiters, and release idle connections.
    ///
    /// Local clients keep their engine until this handle is dropped. In-flight
    /// remote requests finish, and later commands fail because the pool is closed.
    pub fn shutdown(&self) {
        match &self.backend {
            ClientBackend::Remote(client) => client.shutdown(),
            ClientBackend::Distributed(client) => client.shutdown(),
            ClientBackend::Local(_) => {}
        }
    }

    pub fn close(self) {
        self.shutdown();
    }

    pub fn close_checked(self) -> Result<()> {
        match self.backend {
            ClientBackend::Local(engine) => engine.close_checked(),
            ClientBackend::Distributed(client) => {
                client.shutdown();
                Ok(())
            }
            ClientBackend::Remote(client) => {
                client.shutdown();
                Ok(())
            }
        }
    }
}

pub struct WardrobeClientTransaction<'a> {
    client: &'a WardrobeClient,
    transaction_id: String,
    finished: bool,
}

impl<'a> WardrobeClientTransaction<'a> {
    pub fn transaction_id(&self) -> &str {
        &self.transaction_id
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        self.client.execute_command(Command::ExecuteInTransaction {
            transaction_id: self.transaction_id.clone(),
            command: Box::new(command),
        })
    }

    pub fn upsert<P, F, O>(&self, payload: P, filter: F, options: O) -> Result<UpsertResult>
    where
        P: PayloadInput,
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Upsert {
                payload: payload.into_document_value()?,
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Upsert
        )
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
        let payload = DocumentValue::from_json_value(parse_json_str(payload_json, false)?)?;
        self.upsert(payload, filter, options)
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: FilterInput,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Read {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Read
        )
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
        expect_client_result!(
            self.execute_command(Command::Count {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Count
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
        expect_client_result!(
            self.execute_command(Command::Delete {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Delete
        )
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
        expect_client_result!(
            self.execute_command(Command::Inspect {
                filter: filter.into_operation_filter()?,
                options: options.into(),
            }),
            Inspect
        )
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
        expect_client_result!(
            self.client.execute_command(Command::CommitTransaction {
                transaction_id: self.transaction_id.clone(),
            }),
            Transaction
        )
    }

    pub fn rollback(mut self) -> Result<TransactionResult> {
        self.finished = true;
        expect_client_result!(
            self.client.execute_command(Command::RollbackTransaction {
                transaction_id: self.transaction_id.clone(),
            }),
            Transaction
        )
    }
}

impl Drop for WardrobeClientTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.client.execute_command(Command::RollbackTransaction {
                transaction_id: self.transaction_id.clone(),
            });
        }
    }
}
