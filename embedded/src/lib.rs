#![deny(unsafe_code)]

use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

pub use crate as wardrobe_embedded;
pub use wardrobe_client::{
    AccessMode, AccessModeError, CommandAccess, ConnectionTarget, DEFAULT_NETWORK_PORT, DriverKind,
    PROTOCOL_MAGIC, ProtocolFrame, ProtocolOpcode,
};

pub mod wrdb_lib;

pub mod engine;

pub use engine::{
    AlterRequest, BackupArchive, BackupArchiveFile, CheckEntry, CheckReport, Command,
    CommandResult, CompactMode, CompactRequest, CreateRequest, CreateResult, DeleteResult,
    DrawerInspectionMetrics, DropRequest, InspectResult, OperationFilter, OperationOptions,
    OrderDirection, PaginatedReadResult, PaginationMetadata, PermissionRequest,
    PermissionScopeDescriptor, QueryModifiers, ReadResult, RestoreReport, ReturnShape,
    StatusRequest, StatusRequestOutput, StorageCoordinate, StorageDiagnosis, StorageInventory,
    StorageLocator, StorageScope, TypedStatusRequest, UpsertResult, WardrobeEngine,
    WardrobeEngineBuilder,
};
pub use wrdb_lib::application_logging::{
    ApplicationLogDestination, ApplicationLogEvent, ApplicationLogFormat, ApplicationLogLevel,
    ApplicationLoggingConfig, application_logging_is_configured, emit_application_log,
    init_application_logging, shutdown_application_logging,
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
pub use wrdb_lib::core::reader::DatabaseReader;
pub use wrdb_lib::core::recycler::Recycler;
pub use bson::{Bson, Document as BsonDocument};
pub use wrdb_lib::core::storage_format::{
    Binary, BinarySubtype, BsonBinaryFormat, DocumentMap, DocumentValue, NativeBinaryIndexFormat,
    StorageFormat,
};
pub use wrdb_lib::core::writer::DatabaseWriter;
pub use wrdb_lib::database::Database;
pub use wrdb_lib::drawer::{Drawer, VacuumReport};
pub use wrdb_lib::registry::{
    CATALOG_FILE_NAME, CatalogEntry, CatalogRegistry, CatalogTenantRoute,
};
pub use wrdb_lib::wal::{
    DurabilityPolicy, RecoveryRequiredError, WAL_FILE_NAME, WalEntry, WalJournal, WalOperation,
    WalVerification,
};

pub struct WardrobeClient {
    target: ConnectionTarget,
    backend: ClientBackend,
}

enum ClientBackend {
    Local(Box<WardrobeEngine>),
    Remote(Box<wardrobe_client::WardrobeClient>),
}

macro_rules! expect_client_result {
    ($result:expr, $variant:ident) => {
        match $result? {
            CommandResult::$variant(value) => Ok(value),
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                concat!("Wardrobe returned an unexpected result for ", stringify!($variant)),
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

    pub fn open_with_options(
        target: impl AsRef<str>,
        access_mode: AccessMode,
        tls: Option<ClientTlsConfig>,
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
                ClientBackend::Local(Box::new(
                    WardrobeEngine::builder()
                        .directory(path)
                        .access_mode(access_mode)
                        .open()?,
                ))
            }
            target => {
                let remote = match tls {
                    Some(tls) => {
                        let config = wardrobe_client::ClientTlsConfig::new(
                            tls.ca_cert,
                            tls.client_cert,
                            tls.client_key,
                        );
                        wardrobe_client::WardrobeClient::open_target(
                            target.clone(),
                            access_mode,
                            Some((&config, &tls.server_name)),
                        )?
                    }
                    None => {
                        wardrobe_client::WardrobeClient::open_target(target.clone(), access_mode, None)?
                    }
                };
                ClientBackend::Remote(Box::new(remote))
            }
        };
        Ok(Self { target, backend })
    }

    pub fn access_mode(&self) -> AccessMode {
        match &self.backend {
            ClientBackend::Local(engine) => engine.access_mode(),
            ClientBackend::Remote(client) => client.access_mode(),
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
        P: Into<DocumentValue>,
        F: Into<OperationFilter>,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Upsert {
                payload: payload.into(),
                filter: filter.into(),
                options: options.into(),
            }),
            Upsert
        )
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: Into<OperationFilter>,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Read {
                filter: filter.into(),
                options: options.into(),
            }),
            Read
        )
    }

    pub fn count<F, O>(&self, filter: F, options: O) -> Result<usize>
    where
        F: Into<OperationFilter>,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Count {
                filter: filter.into(),
                options: options.into(),
            }),
            Count
        )
    }

    pub fn delete<F, O>(&self, filter: F, options: O) -> Result<DeleteResult>
    where
        F: Into<OperationFilter>,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Delete {
                filter: filter.into(),
                options: options.into(),
            }),
            Delete
        )
    }

    pub fn inspect<F, O>(&self, filter: F, options: O) -> Result<InspectResult>
    where
        F: Into<OperationFilter>,
        O: Into<OperationOptions>,
    {
        expect_client_result!(
            self.execute_command(Command::Inspect {
                filter: filter.into(),
                options: options.into(),
            }),
            Inspect
        )
    }

    pub fn compact(&self, request: impl Into<CompactRequest>) -> Result<VacuumReport> {
        expect_client_result!(self.execute_command(Command::Compact(request.into())), Compact)
    }

    pub fn create(&self, request: impl Into<CreateRequest>) -> Result<CreateResult> {
        expect_client_result!(self.execute_command(Command::Create(request.into())), Create)
    }

    pub fn alter(&self, request: impl Into<AlterRequest>) -> Result<Value> {
        expect_client_result!(self.execute_command(Command::Alter(request.into())), Alter)
    }

    pub fn drop(&self, request: impl Into<DropRequest>) -> Result<Value> {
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

    pub fn status<S: StatusRequestOutput>(&self, request: S) -> Result<S::Output> {
        let payload = expect_client_result!(
            self.execute_command(Command::Status(request.into_status_request())),
            Status
        )?;
        S::decode_status_payload(payload)
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_command(command),
            ClientBackend::Remote(client) => {
                if command.contains_binary() {
                    return Err(Error::new(
                        ErrorKind::Unsupported,
                        "Remote Wardrobe transport does not support native binary payloads",
                    ));
                }
                let result = client.execute_command(serde_json::to_value(command)?)?;
                serde_json::from_value(result)
                    .map_err(|error| Error::new(ErrorKind::InvalidData, error))
            }
        }
    }

    pub fn execute_bson(&self, command_bson: &[u8]) -> Result<Vec<u8>> {
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_bson(command_bson),
            ClientBackend::Remote(_) => Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native BSON execution",
            )),
        }
    }

    pub fn execute_bson_document(&self, command_document: BsonDocument) -> Result<BsonDocument> {
        match &self.backend {
            ClientBackend::Local(engine) => engine.execute_bson_document(command_document),
            ClientBackend::Remote(_) => Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native BSON execution",
            )),
        }
    }

    pub fn close(self) {}

    pub fn close_checked(self) -> Result<()> {
        match self.backend {
            ClientBackend::Local(engine) => engine.close_checked(),
            ClientBackend::Remote(_) => Ok(()),
        }
    }
}
