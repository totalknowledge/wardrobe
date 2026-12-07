use crate::wrdb_lib::command::*;
use crate::wrdb_lib::connection::{ConnectionTarget, DriverKind};
use crate::wrdb_lib::driver::ClientDriver;
use serde_json::Value;
use std::io::Result;
use std::path::Path;

pub struct WardrobeClient {
    target: ConnectionTarget,
    driver: ClientDriver,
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

    pub fn open_target(
        target: ConnectionTarget,
        access_mode: AccessMode,
        tls: Option<(&ClientTlsConfig, &str)>,
    ) -> Result<Self> {
        if access_mode == AccessMode::ReadOnly {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "remote ReadOnly access is not supported",
            ));
        }
        let driver = match tls {
            Some((config, server_name)) => {
                ClientDriver::open_with_server_name(&target, Some(config), Some(server_name))?
            }
            None => ClientDriver::open(&target)?,
        };
        Ok(Self { target, driver })
    }

    pub fn open_with_tls(connection_string: impl AsRef<str>, tls: ClientTlsConfig) -> Result<Self> {
        let target = ConnectionTarget::parse(connection_string.as_ref())?;
        let driver = ClientDriver::open_with_tls(&target, Some(&tls))?;
        Ok(Self { target, driver })
    }

    pub fn open_with_profile(
        connection_string: impl AsRef<str>,
        profile: impl AsRef<Path>,
    ) -> Result<Self> {
        let target = ConnectionTarget::parse(connection_string.as_ref())?;
        let (tls, server_name) = ClientTlsConfig::load_profile(profile.as_ref())?;
        let driver =
            ClientDriver::open_with_server_name(&target, Some(&tls), server_name.as_deref())?;
        Ok(Self { target, driver })
    }

    pub fn connection_target(&self) -> &ConnectionTarget {
        &self.target
    }

    pub fn access_mode(&self) -> AccessMode {
        AccessMode::ReadWrite
    }

    pub fn execute_command(&self, command: Value) -> Result<Value> {
        self.driver.execute_transport(command)
    }

    pub fn execute_bytes(&self, command_bytes: &[u8]) -> Result<Value> {
        let command = normalized_payload_to_json_value(normalize_payload_bytes(command_bytes)?)?;
        self.execute_command(command)
    }

    pub fn execute_json(&self, command_json: &str) -> Result<Value> {
        let command = parse_json_str(command_json, false)?;
        self.execute_command(command)
    }

    pub fn close(self) {}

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
        P: ClientPayloadInput,
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        self.driver.upsert(
            payload.into_payload_value()?,
            filter.into_operation_filter()?,
            options.into(),
        )
    }

    pub fn upsert_json<F, O>(&self, payload_json: &str, filter: F, options: O) -> Result<UpsertResult>
    where
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        let payload = parse_json_str(payload_json, false)?;
        self.upsert(payload, filter, options)
    }

    pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
    where
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        self.driver
            .read(filter.into_operation_filter()?, options.into())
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
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        self.driver
            .count(filter.into_operation_filter()?, options.into())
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
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        self.driver
            .delete(filter.into_operation_filter()?, options.into())
    }

    pub fn delete_json<O>(&self, filter_json: &str, options: O) -> Result<DeleteResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.delete(filter, options)
    }

    pub fn compact<C>(&self, request: C) -> Result<Value>
    where
        C: Into<CompactRequest>,
    {
        self.driver.compact(request.into())
    }

    pub fn inspect<F, O>(&self, filter: F, options: O) -> Result<InspectResult>
    where
        F: ClientFilterInput,
        O: Into<OperationOptions>,
    {
        self.driver
            .inspect(filter.into_operation_filter()?, options.into())
    }

    pub fn inspect_json<O>(&self, filter_json: &str, options: O) -> Result<InspectResult>
    where
        O: Into<OperationOptions>,
    {
        let filter = OperationFilter::from_json_str(filter_json)?;
        self.inspect(filter, options)
    }

    pub fn backup(&self, source_path: &str) -> Result<BackupArchive> {
        self.driver.backup(source_path)
    }

    pub fn restore(&self, destination_path: &str, archive: BackupArchive) -> Result<RestoreReport> {
        self.driver.restore(destination_path, archive)
    }

    pub fn create<C>(&self, request: C) -> Result<CreateResult>
    where
        C: Into<CreateRequest>,
    {
        self.driver.create(request.into())
    }

    pub fn alter<A>(&self, request: A) -> Result<Value>
    where
        A: Into<AlterRequest>,
    {
        self.driver.alter(request.into())
    }

    pub fn drop<D>(&self, request: D) -> Result<Value>
    where
        D: Into<DropRequest>,
    {
        self.driver.drop(request.into())
    }

    pub fn grant(&self, request: PermissionRequest) -> Result<Value> {
        self.driver.grant(request)
    }

    pub fn revoke(&self, request: PermissionRequest) -> Result<Value> {
        self.driver.revoke(request)
    }

    pub fn status(&self, request: StatusRequest) -> Result<Value> {
        let req_val = serde_json::to_value(&request).map_err(std::io::Error::other)?;
        self.driver.status(req_val)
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
            let resp_frame = ProtocolFrame::new(
                ProtocolOpcode::Result,
                b"{\"record\":null,\"pointers\":[\"@b:1\"],\"created\":true}".to_vec(),
            );
            resp_frame.write_to_stream(&mut stream).unwrap();
        });

        let uri = format!("wardrobe+unix://{}", sock_path.display());
        let client = WardrobeClient::open(&uri).unwrap();
        assert_eq!(client.driver_kind(), DriverKind::UnixSocket);
        assert!(!client.requires_embedded_engine());
        assert!(client.uses_socket_transport());
        assert_eq!(
            client.connection_target(),
            &ConnectionTarget::UnixSocket {
                path: sock_path.clone()
            }
        );

        let res = client
            .upsert(
                serde_json::json!({"title": "Rust"}),
                OperationFilter::drawer("books"),
                OperationOptions::default(),
            )
            .unwrap();

        assert_eq!(res.pointers, vec!["@b:1".to_string()]);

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
        let responses = vec![
            (
                "Upsert",
                serde_json::json!({
                    "record": {"_id": "books:1"},
                    "created": true,
                    "pointers": ["@books:1"]
                }),
            ),
            (
                "Read",
                serde_json::json!({"records": [{"_id": "books:1"}], "count": 1}),
            ),
            ("Count", serde_json::json!(3)),
            ("Delete", serde_json::json!({"deleted_count": 2})),
            ("Compact", serde_json::json!({"status": "compacted"})),
            (
                "Inspect",
                serde_json::json!({"metadata": {"name": "books"}}),
            ),
            ("Backup", serde_json::json!({"path": "/tmp/backup.wrb"})),
            ("Restore", serde_json::json!({"status": "restored"})),
            ("Create", serde_json::json!({"status": "created"})),
            ("Alter", serde_json::json!({"status": "altered"})),
            ("Drop", serde_json::json!({"status": "dropped"})),
            ("Grant", serde_json::json!({"status": "granted"})),
            ("Revoke", serde_json::json!({"status": "revoked"})),
            (
                "Status",
                serde_json::json!({"status": "ready", "details": {}}),
            ),
        ];

        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for (expected_type, response) in responses {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert_eq!(command["type"], expected_type);
                ProtocolFrame::new(
                    ProtocolOpcode::Result,
                    serde_json::to_vec(&response).unwrap(),
                )
                .write_to_stream(&mut stream)
                .unwrap();
            }
        });

        let client = WardrobeClient::open(format!("wardrobe+unix://{}", sock_path.display()))
            .unwrap();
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
                .pointers,
            vec!["@books:1".to_string()]
        );
        assert_eq!(
            client.read(filter.clone(), options.clone()).unwrap().count,
            1
        );
        assert_eq!(
            client.count(filter.clone(), options.clone()).unwrap(),
            3
        );
        assert_eq!(
            client
                .delete(filter.clone(), options.clone())
                .unwrap()
                .deleted_count,
            2
        );
        assert_eq!(
            client
                .compact(CompactRequest {
                    database: "library".to_string(),
                    schema: "public".to_string(),
                    drawer: "books".to_string(),
                })
                .unwrap()["status"],
            "compacted"
        );
        assert_eq!(
            client.inspect(filter, options).unwrap().metadata["name"],
            "books"
        );

        let archive = client.backup("/tmp/library").unwrap();
        assert_eq!(archive.path, std::path::PathBuf::from("/tmp/backup.wrb"));
        assert_eq!(
            client
                .restore("/tmp/restored", archive)
                .unwrap()
                .status,
            "restored"
        );
        assert_eq!(
            client.create(CreateRequest::database("library")).unwrap().status,
            "created"
        );
        assert_eq!(
            client
                .alter(AlterRequest {
                    kind: "drawer".to_string(),
                    name: "books".to_string(),
                    database: Some("library".to_string()),
                    schema: Some("public".to_string()),
                    drawer: None,
                    options: None,
                })
                .unwrap()["status"],
            "altered"
        );
        assert_eq!(
            client
                .drop(DropRequest {
                    kind: "drawer".to_string(),
                    name: "books".to_string(),
                    database: Some("library".to_string()),
                    schema: Some("public".to_string()),
                })
                .unwrap()["status"],
            "dropped"
        );

        let permission = PermissionRequest {
            user: "reader".to_string(),
            permission: "read".to_string(),
        };
        assert_eq!(client.grant(permission.clone()).unwrap()["status"], "granted");
        assert_eq!(client.revoke(permission).unwrap()["status"], "revoked");
        assert_eq!(
            client.status(StatusRequest::databases()).unwrap()["status"],
            "ready"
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
                assert_eq!(command["type"], "Upsert");
                recorded_upserts.push(command);
                let resp = serde_json::json!({
                    "record": {"_id": "books:123"},
                    "created": true,
                    "pointers": ["@books:123"]
                });
                ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&resp).unwrap())
                    .write_to_stream(&mut stream)
                    .unwrap();
            }
            assert_eq!(recorded_upserts[0], recorded_upserts[1]);
            assert_eq!(recorded_upserts[0], recorded_upserts[2]);
            assert_eq!(recorded_upserts[0], recorded_upserts[3]);

            for expected_op in ["Read", "Read", "Count", "Count", "Inspect", "Delete"] {
                let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert_eq!(command["type"], expected_op);
                let resp = match expected_op {
                    "Read" => serde_json::json!({"records": [{"_id": "books:123"}], "count": 1}),
                    "Count" => serde_json::json!(1),
                    "Inspect" => serde_json::json!({"metadata": {"drawer": "books"}}),
                    "Delete" => serde_json::json!({"deleted_count": 1}),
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
        doc! { "drawer": "books" }.to_writer(&mut filter_bson).unwrap();

        assert_eq!(
            client
                .upsert(bson_123.as_slice(), filter_bson.as_slice(), OperationOptions::default())
                .unwrap()
                .pointers,
            vec!["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert(bom_json.as_slice(), br#"{"drawer":"books"}"#.as_slice(), OperationOptions::default())
                .unwrap()
                .pointers,
            vec!["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert(json_str.as_str(), "books", OperationOptions::default())
                .unwrap()
                .pointers,
            vec!["@books:123".to_string()]
        );
        assert_eq!(
            client
                .upsert_json(&json_str, "books", OperationOptions::default())
                .unwrap()
                .pointers,
            vec!["@books:123".to_string()]
        );

        assert_eq!(client.read(filter_bson.as_slice(), OperationOptions::default()).unwrap().count, 1);
        assert_eq!(client.read_json(r#"{"drawer":"books"}"#, OperationOptions::default()).unwrap().count, 1);
        assert_eq!(client.count(filter_bson.as_slice(), OperationOptions::default()).unwrap(), 1);
        assert_eq!(client.count_json(r#"{"drawer":"books"}"#, OperationOptions::default()).unwrap(), 1);
        assert_eq!(client.inspect_json(r#"{"drawer":"books"}"#, OperationOptions::default()).unwrap().metadata["drawer"], "books");
        assert_eq!(client.delete_json(r#"{"drawer":"books"}"#, OperationOptions::default()).unwrap().deleted_count, 1);

        handle.join().unwrap();
        let _ = std::fs::remove_file(sock_path);
    }
}
