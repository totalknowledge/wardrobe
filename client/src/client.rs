use crate::wrdb_lib::command::*;
use crate::wrdb_lib::connection::{ConnectionTarget, DriverKind};
use crate::wrdb_lib::driver::ClientDriver;
use crate::wrdb_lib::pool::ClientPoolConfig;
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

pub struct WardrobeClient {
    target: ConnectionTarget,
    driver: ClientDriver,
    access_mode: AccessMode,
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
    pub fn open(connection_string: impl AsRef<str>) -> Result<Self> {
        Self::open_with_mode(connection_string, AccessMode::default())
    }

    pub fn open_with_mode(
        connection_string: impl AsRef<str>,
        access_mode: AccessMode,
    ) -> Result<Self> {
        Self::open_target(
            ConnectionTarget::parse(connection_string.as_ref())?,
            access_mode,
            None,
        )
    }

    pub fn open_with_pool(
        connection_string: impl AsRef<str>,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        Self::open_with_pool_and_tls(connection_string, pool, None)
    }

    pub fn open_target(
        target: ConnectionTarget,
        access_mode: AccessMode,
        tls: Option<(&ClientTlsConfig, &str)>,
    ) -> Result<Self> {
        Self::open_target_with_pool(target, access_mode, tls, ClientPoolConfig::default())
    }

    pub fn open_target_with_pool(
        target: ConnectionTarget,
        access_mode: AccessMode,
        tls: Option<(&ClientTlsConfig, &str)>,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        pool.validate()?;
        let driver = match tls {
            Some((config, server_name)) => {
                ClientDriver::open_with_pool(&target, Some(config), Some(server_name), pool)?
            }
            None => ClientDriver::open_with_pool(&target, None, None, pool)?,
        };
        Ok(Self {
            target,
            driver,
            access_mode,
        })
    }

    pub fn open_with_tls(connection_string: impl AsRef<str>, tls: ClientTlsConfig) -> Result<Self> {
        Self::open_with_pool_and_tls(connection_string, ClientPoolConfig::default(), Some(tls))
    }

    pub fn open_with_pool_and_tls(
        connection_string: impl AsRef<str>,
        pool: ClientPoolConfig,
        tls: Option<ClientTlsConfig>,
    ) -> Result<Self> {
        let target = ConnectionTarget::parse(connection_string.as_ref())?;
        match tls {
            Some(tls) => Self::open_target_with_pool(
                target,
                AccessMode::ReadWrite,
                Some((&tls, "localhost")),
                pool,
            ),
            None => Self::open_target_with_pool(target, AccessMode::ReadWrite, None, pool),
        }
    }

    pub fn open_with_profile(
        connection_string: impl AsRef<str>,
        profile: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::open_with_profile_and_pool(connection_string, profile, ClientPoolConfig::default())
    }

    pub fn open_with_profile_and_pool(
        connection_string: impl AsRef<str>,
        profile: impl AsRef<Path>,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        Self::open_with_profile_and_mode_and_pool(
            connection_string,
            profile,
            AccessMode::ReadWrite,
            pool,
        )
    }

    pub fn open_with_mode_and_pool(
        connection_string: impl AsRef<str>,
        access_mode: AccessMode,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        Self::open_target_with_pool(
            ConnectionTarget::parse(connection_string.as_ref())?,
            access_mode,
            None,
            pool,
        )
    }

    pub fn open_with_profile_and_mode(
        connection_string: impl AsRef<str>,
        profile: impl AsRef<Path>,
        access_mode: AccessMode,
    ) -> Result<Self> {
        Self::open_with_profile_and_mode_and_pool(
            connection_string,
            profile,
            access_mode,
            ClientPoolConfig::default(),
        )
    }

    pub fn open_with_profile_and_mode_and_pool(
        connection_string: impl AsRef<str>,
        profile: impl AsRef<Path>,
        access_mode: AccessMode,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        let target = ConnectionTarget::parse(connection_string.as_ref())?;
        let (tls, server_name) = ClientTlsConfig::load_profile(profile.as_ref())?;
        let server_name = server_name.unwrap_or_else(|| "localhost".to_string());
        Self::open_target_with_pool(
            target,
            access_mode,
            Some((&tls, server_name.as_str())),
            pool,
        )
    }

    pub fn connection_target(&self) -> &ConnectionTarget {
        &self.target
    }

    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        command.validate_access_mode(self.access_mode)?;
        self.driver.execute_command(command)
    }

    pub fn execute_bytes(&self, command_bytes: &[u8]) -> Result<CommandResult> {
        let command = Command::from_bytes(command_bytes)?;
        self.execute_command(command)
    }

    pub fn execute_json(&self, command_json: &str) -> Result<CommandResult> {
        let command = Command::from_json_str(command_json)?;
        self.execute_command(command)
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

    /// Stop new pool acquisitions, wake waiters, and release idle connections.
    ///
    /// In-flight requests are allowed to finish. Their connections are discarded
    /// when the lease returns. Later commands fail with `NotConnected`.
    pub fn shutdown(&self) {
        self.driver.close();
    }

    pub fn close(self) {
        self.shutdown();
    }

    pub fn close_checked(self) -> Result<()> {
        self.shutdown();
        Ok(())
    }

    pub fn pool_config(&self) -> &ClientPoolConfig {
        self.driver.pool_config()
    }

    pub fn connection_opens(&self) -> u64 {
        self.driver.connection_opens()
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

    pub fn compact<C>(&self, request: C) -> Result<VacuumReport>
    where
        C: Into<CompactRequest>,
    {
        expect_client_result!(
            self.execute_command(Command::Compact(request.into())),
            Compact
        )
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

    pub fn backup(&self, source_path: &str) -> Result<BackupArchive> {
        expect_client_result!(
            self.execute_command(Command::Backup {
                source_path: source_path.to_string(),
            }),
            Backup
        )
    }

    pub fn restore(&self, destination_path: &str, archive: BackupArchive) -> Result<RestoreReport> {
        expect_client_result!(
            self.execute_command(Command::Restore {
                destination_path: destination_path.to_string(),
                archive,
            }),
            Restore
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

    pub fn batch(&self, commands: Vec<Command>) -> Result<BatchResult> {
        expect_client_result!(self.execute_command(Command::Batch { commands }), Batch)
    }

    pub fn begin_transaction(&self) -> Result<RemoteTransaction<'_>> {
        self.begin_transaction_internal(None)
    }

    pub fn begin_transaction_in_scope(&self, scope: StorageScope) -> Result<RemoteTransaction<'_>> {
        self.begin_transaction_internal(Some(scope))
    }

    fn begin_transaction_internal(
        &self,
        scope: Option<StorageScope>,
    ) -> Result<RemoteTransaction<'_>> {
        let started = expect_client_result!(
            self.execute_command(Command::BeginTransaction { scope }),
            Transaction
        )?;
        Ok(RemoteTransaction {
            client: self,
            transaction_id: started.transaction_id,
            finished: false,
        })
    }
}

pub struct RemoteTransaction<'a> {
    client: &'a WardrobeClient,
    transaction_id: String,
    finished: bool,
}

impl<'a> RemoteTransaction<'a> {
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

impl Drop for RemoteTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.client.execute_command(Command::RollbackTransaction {
                transaction_id: self.transaction_id.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wardrobe_client_invalid_scheme() {
        assert!(WardrobeClient::open("invalid+scheme://test").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn test_wardrobe_client_unix() {
        use crate::wrdb_lib::protocol::{ProtocolFrame, ProtocolOpcode};
        use std::os::unix::net::UnixListener;

        let temp_dir = std::env::temp_dir();
        let sock_path = temp_dir.join(format!("test_client_{}.sock", uuid::Uuid::new_v4()));

        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
            assert_eq!(frame.opcode, ProtocolOpcode::Command);
            let command: Command = serde_json::from_slice(&frame.payload).unwrap();
            assert!(matches!(command, Command::Upsert { .. }));
            let resp_frame = ProtocolFrame::new(
                ProtocolOpcode::Result,
                serde_json::to_vec(&CommandResult::Upsert(UpsertResult::Pointers(vec![
                    "@b:1".to_string(),
                ])))
                .unwrap(),
            );
            resp_frame.write_to_stream(&mut stream).unwrap();
        });

        let uri = format!("wardrobe+unix://{}", sock_path.display());
        let client = WardrobeClient::open(&uri).unwrap();
        assert_eq!(client.driver_kind(), DriverKind::UnixSocket);
        assert!(!client.requires_embedded_engine());
        assert!(client.uses_socket_transport());
        assert_eq!(client.connection_target(), &ConnectionTarget::UnixSocket {
            path: sock_path.clone()
        });

        let res = client
            .upsert(
                serde_json::json!({"title": "Rust"}),
                OperationFilter::drawer("books"),
                OperationOptions::default(),
            )
            .unwrap();

        assert_eq!(res.pointers(), &["@b:1".to_string()]);

        handle.join().unwrap();
        let _ = std::fs::remove_file(sock_path);
    }

    #[test]
    #[cfg(unix)]
    fn test_wardrobe_client_canonical_command_surface() {
        use crate::wrdb_lib::protocol::{ProtocolFrame, ProtocolOpcode};
        use std::os::unix::net::UnixListener;

        let temp_dir = std::env::temp_dir();
        let sock_path = temp_dir.join(format!("test_commands_{}.sock", uuid::Uuid::new_v4()));
        let responses: Vec<(&str, CommandResult)> = vec![
            (
                "upsert",
                CommandResult::Upsert(UpsertResult::Pointers(vec!["@books:1".to_string()])),
            ),
            (
                "read",
                CommandResult::Read(ReadResult::Records(vec![DocumentValue::from(
                    serde_json::json!({"_id": "@books:1"}),
                )])),
            ),
            ("count", CommandResult::Count(3)),
            ("delete", CommandResult::Delete(DeleteResult { deleted: 2 })),
            (
                "compact",
                CommandResult::Compact(VacuumReport {
                    records_rewritten: 1,
                    data_bytes_before: 100,
                    data_bytes_after: 50,
                    index_bytes_before: 40,
                    index_bytes_after: 20,
                    bytes_reclaimed: 70,
                }),
            ),
            (
                "inspect",
                CommandResult::Inspect(InspectResult::Drawer(DrawerInspectionMetrics {
                    path: "books".to_string(),
                    data_bytes: 50,
                    index_bytes: 20,
                    meta_bytes: 10,
                    total_bytes: 80,
                    record_count: 1,
                    register_file_count: 2,
                    tombstone_fragmentation_percent: Some(0.0),
                })),
            ),
            (
                "backup",
                CommandResult::Backup(BackupArchive {
                    format: "wardrobe-cli-backup-v1".to_string(),
                    source_path: "library".to_string(),
                    scope: "wardrobe".to_string(),
                    files: Vec::new(),
                }),
            ),
            (
                "restore",
                CommandResult::Restore(RestoreReport {
                    destination_path: "restored".to_string(),
                    scope: "wardrobe".to_string(),
                    file_count: 0,
                    byte_count: 0,
                }),
            ),
            (
                "create",
                CommandResult::Create(CreateResult::StorageInventory(StorageInventory {
                    name: "library".to_string(),
                    record_count: 0,
                    disk_size_bytes: 0,
                    register_file_count: 0,
                })),
            ),
            (
                "alter",
                CommandResult::Alter(serde_json::json!({"status": "altered"})),
            ),
            (
                "drop",
                CommandResult::Drop(serde_json::json!({"status": "dropped"})),
            ),
            (
                "grant",
                CommandResult::Grant(serde_json::json!({"status": "granted"})),
            ),
            (
                "revoke",
                CommandResult::Revoke(serde_json::json!({"status": "revoked"})),
            ),
            (
                "status",
                CommandResult::Status(serde_json::json!([{
                    "name": "library",
                    "record_count": 1,
                    "disk_size_bytes": 512,
                    "register_file_count": 2
                }])),
            ),
            (
                "status",
                CommandResult::Status(serde_json::json!(["public"])),
            ),
            ("execute", CommandResult::Count(4)),
            ("execute_in_scope", CommandResult::Count(5)),
            ("execute_for_tenant", CommandResult::Count(6)),
        ];

        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for (expected_variant, response) in responses {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert!(
                    command.get(expected_variant).is_some(),
                    "expected variant {expected_variant}, got {command}"
                );
                let _parsed: Command = serde_json::from_value(command).unwrap();
                ProtocolFrame::new(
                    ProtocolOpcode::Result,
                    serde_json::to_vec(&response).unwrap(),
                )
                .write_to_stream(&mut stream)
                .unwrap();
            }
        });

        let client =
            WardrobeClient::open(format!("wardrobe+unix://{}", sock_path.display())).unwrap();
        let filter = OperationFilter::drawer("books");
        let options = OperationOptions::default();

        assert_eq!(
            client
                .upsert(
                    serde_json::json!({"title": "Rust"}),
                    filter.clone(),
                    options.clone(),
                )
                .unwrap()
                .pointers(),
            &["@books:1".to_string()]
        );
        assert!(matches!(
            client.read(filter.clone(), options.clone()).unwrap(),
            ReadResult::Records(records) if records.len() == 1
        ));
        assert_eq!(client.count(filter.clone(), options.clone()).unwrap(), 3);
        assert_eq!(
            client
                .delete(filter.clone(), options.clone())
                .unwrap()
                .deleted,
            2
        );
        assert_eq!(
            client
                .compact(CompactRequest::drawer("library/public/books"))
                .unwrap()
                .bytes_reclaimed,
            70
        );
        assert!(matches!(
            client.inspect(filter, options).unwrap(),
            InspectResult::Drawer(metrics) if metrics.path == "books"
        ));

        let archive = client.backup("library").unwrap();
        assert_eq!(archive.scope, "wardrobe");
        assert_eq!(
            client
                .restore("restored", archive)
                .unwrap()
                .destination_path,
            "restored"
        );
        assert!(matches!(
            client.create(CreateRequest::wardrobe("library")).unwrap(),
            CreateResult::StorageInventory(inv) if inv.name == "library"
        ));
        assert_eq!(
            client
                .alter(AlterRequest::relationship("books", "author_id", "authors"))
                .unwrap()["status"],
            "altered"
        );
        assert_eq!(
            client
                .drop(DropRequest::drawer("library", "public", "books"))
                .unwrap()["status"],
            "dropped"
        );

        let permission = PermissionRequest::new("reader", "library:r");
        assert_eq!(
            client.grant(permission.clone()).unwrap()["status"],
            "granted"
        );
        assert_eq!(client.revoke(permission).unwrap()["status"], "revoked");

        let wardrobes: Vec<StorageInventory> = client.status(StatusRequest::wardrobes()).unwrap();
        assert_eq!(wardrobes.len(), 1);
        assert_eq!(wardrobes[0].name, "library");

        let bays: Vec<String> = client.status(StatusRequest::bays("library")).unwrap();
        assert_eq!(bays, vec!["public".to_string()]);

        let count_cmd = Command::Count {
            filter: OperationFilter::drawer("books"),
            options: OperationOptions::default(),
        };
        assert_eq!(
            client
                .execute(
                    StorageCoordinate::new("tenant-a", "library", "public"),
                    count_cmd.clone(),
                )
                .unwrap(),
            CommandResult::Count(4)
        );
        assert_eq!(
            client
                .execute_in_scope(StorageScope::bay("library", "public"), count_cmd.clone())
                .unwrap(),
            CommandResult::Count(5)
        );
        assert_eq!(
            client
                .execute_for_tenant("tenant-a", "library", "public", count_cmd)
                .unwrap(),
            CommandResult::Count(6)
        );

        handle.join().unwrap();
        let _ = std::fs::remove_file(sock_path);
    }

    #[test]
    #[cfg(unix)]
    fn test_wardrobe_client_auto_detects_bson_extjson_and_json_identically() {
        use crate::wrdb_lib::protocol::{ProtocolFrame, ProtocolOpcode};
        use bson::doc;
        use std::os::unix::net::UnixListener;

        let temp_dir = std::env::temp_dir();
        let sock_path = temp_dir.join(format!("test_dual_intake_{}.sock", uuid::Uuid::new_v4()));

        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut recorded_upserts = Vec::new();
            for _ in 0..4 {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert!(command.get("upsert").is_some(), "got {command}");
                recorded_upserts.push(command);
                let resp =
                    CommandResult::Upsert(UpsertResult::Pointers(vec!["@books:123".to_string()]));
                ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&resp).unwrap())
                    .write_to_stream(&mut stream)
                    .unwrap();
            }
            assert_eq!(recorded_upserts[0], recorded_upserts[1]);
            assert_eq!(recorded_upserts[0], recorded_upserts[2]);
            assert_eq!(recorded_upserts[0], recorded_upserts[3]);

            for expected_op in ["read", "read", "count", "count", "inspect", "delete"] {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert!(
                    command.get(expected_op).is_some(),
                    "expected {expected_op}, got {command}"
                );
                let resp = match expected_op {
                    "read" => CommandResult::Read(ReadResult::Records(vec![DocumentValue::from(
                        serde_json::json!({"_id": "@books:123"}),
                    )])),
                    "count" => CommandResult::Count(1),
                    "inspect" => {
                        CommandResult::Inspect(InspectResult::Drawer(DrawerInspectionMetrics {
                            path: "books".to_string(),
                            data_bytes: 10,
                            index_bytes: 5,
                            meta_bytes: 5,
                            total_bytes: 20,
                            record_count: 1,
                            register_file_count: 2,
                            tombstone_fragmentation_percent: Some(0.0),
                        }))
                    }
                    "delete" => CommandResult::Delete(DeleteResult { deleted: 1 }),
                    _ => unreachable!(),
                };
                ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&resp).unwrap())
                    .write_to_stream(&mut stream)
                    .unwrap();
            }
        });

        let client =
            WardrobeClient::open(format!("wardrobe+unix://{}", sock_path.display())).unwrap();

        let mut base = doc! { "_id": "books:123", "title": "Dual", "pad": "" };
        let mut base_bytes = Vec::new();
        base.to_writer(&mut base_bytes).unwrap();
        let pad = "x".repeat(123 - base_bytes.len());
        base.insert("pad", pad.clone());
        let mut bson_123 = Vec::new();
        base.to_writer(&mut bson_123).unwrap();
        assert_eq!(bson_123.len(), 123);
        assert_eq!(bson_123[0], 0x7B);

        let json_payload = serde_json::json!({"_id": "books:123", "title": "Dual", "pad": pad});
        let json_str = serde_json::to_string(&json_payload).unwrap();
        let mut bom_json = vec![0xEF, 0xBB, 0xBF, b' '];
        bom_json.extend_from_slice(json_str.as_bytes());

        let mut filter_bson = Vec::new();
        doc! { "drawer": "books" }
            .to_writer(&mut filter_bson)
            .unwrap();

        assert_eq!(
            client
                .upsert(
                    bson_123.as_slice(),
                    filter_bson.as_slice(),
                    OperationOptions::default()
                )
                .unwrap()
                .pointers(),
            &["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert(
                    bom_json.as_slice(),
                    br#"{"drawer":"books"}"#.as_slice(),
                    OperationOptions::default()
                )
                .unwrap()
                .pointers(),
            &["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert(json_str.as_str(), "books", OperationOptions::default())
                .unwrap()
                .pointers(),
            &["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert_json(&json_str, "books", OperationOptions::default())
                .unwrap()
                .pointers(),
            &["@books:123".to_string()]
        );

        assert!(matches!(
            client
                .read(filter_bson.as_slice(), OperationOptions::default())
                .unwrap(),
            ReadResult::Records(records) if records.len() == 1
        ));
        assert!(matches!(
            client
                .read_json(r#"{"drawer":"books"}"#, OperationOptions::default())
                .unwrap(),
            ReadResult::Records(records) if records.len() == 1
        ));
        assert_eq!(
            client
                .count(filter_bson.as_slice(), OperationOptions::default())
                .unwrap(),
            1
        );
        assert_eq!(
            client
                .count_json(r#"{"drawer":"books"}"#, OperationOptions::default())
                .unwrap(),
            1
        );
        assert!(matches!(
            client
                .inspect_json(r#"{"drawer":"books"}"#, OperationOptions::default())
                .unwrap(),
            InspectResult::Drawer(metrics) if metrics.path == "books"
        ));
        assert_eq!(
            client
                .delete_json(r#"{"drawer":"books"}"#, OperationOptions::default())
                .unwrap()
                .deleted,
            1
        );

        handle.join().unwrap();
        let _ = std::fs::remove_file(sock_path);
    }

    #[test]
    #[cfg(unix)]
    fn test_wardrobe_client_batch_and_remote_transaction_lifecycle() {
        use crate::wrdb_lib::protocol::{ProtocolFrame, ProtocolOpcode};
        use std::os::unix::net::UnixListener;

        let sock_path =
            std::env::temp_dir().join(format!("test_client_tx_{}.sock", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let responses = vec![
                serde_json::json!({"batch": {"results": [{"count": 1}]}}),
                serde_json::json!({"transaction": {"transaction_id": "tx-1", "status": "active"}}),
                serde_json::json!({"count": 2}),
                serde_json::json!({"transaction": {"transaction_id": "tx-1", "status": "committed"}}),
                serde_json::json!({"transaction": {"transaction_id": "tx-2", "status": "active"}}),
                serde_json::json!({"transaction": {"transaction_id": "tx-2", "status": "rolled_back"}}),
                serde_json::json!({"transaction": {"transaction_id": "tx-3", "status": "active"}}),
                serde_json::json!({"transaction": {"transaction_id": "tx-3", "status": "rolled_back"}}),
            ];
            for response in responses {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                assert_eq!(frame.opcode, ProtocolOpcode::Command);
                ProtocolFrame::new(
                    ProtocolOpcode::Result,
                    serde_json::to_vec(&response).unwrap(),
                )
                .write_to_stream(&mut stream)
                .unwrap();
            }
        });

        let uri = format!("wardrobe+unix://{}", sock_path.display());
        let client = WardrobeClient::open(&uri).unwrap();

        let batch = client
            .batch(vec![Command::Count {
                filter: OperationFilter::drawer("books"),
                options: OperationOptions::default(),
            }])
            .unwrap();
        assert_eq!(batch.results, vec![CommandResult::Count(1)]);

        let tx1 = client.begin_transaction().unwrap();
        assert_eq!(tx1.transaction_id(), "tx-1");
        let step = tx1
            .count(
                OperationFilter::drawer("books"),
                OperationOptions::default(),
            )
            .unwrap();
        assert_eq!(step, 2);
        let committed = tx1.commit().unwrap();
        assert_eq!(committed.status, TransactionStatus::Committed);

        let tx2 = client
            .begin_transaction_in_scope(StorageScope::drawer("ns"))
            .unwrap();
        assert_eq!(tx2.transaction_id(), "tx-2");
        let rolled_back = tx2.rollback().unwrap();
        assert_eq!(rolled_back.status, TransactionStatus::RolledBack);

        {
            let tx3 = client.begin_transaction().unwrap();
            assert_eq!(tx3.transaction_id(), "tx-3");
        }

        handle.join().unwrap();
        let _ = std::fs::remove_file(sock_path);
    }
}
