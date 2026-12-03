#![deny(unsafe_code)]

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
    backend: ClientBackend,
}

enum ClientBackend {
    Local(Box<WardrobeEngine>),
    Remote(Box<wardrobe_client::WardrobeClient>),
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
        let backend = match ConnectionTarget::parse(target.as_ref())? {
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
                            target,
                            access_mode,
                            Some((&config, &tls.server_name)),
                        )?
                    }
                    None => {
                        wardrobe_client::WardrobeClient::open_target(target, access_mode, None)?
                    }
                };
                ClientBackend::Remote(Box::new(remote))
            }
        };
        Ok(Self { backend })
    }

    pub fn access_mode(&self) -> AccessMode {
        match &self.backend {
            ClientBackend::Local(engine) => engine.access_mode(),
            ClientBackend::Remote(client) => client.access_mode(),
        }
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
}
