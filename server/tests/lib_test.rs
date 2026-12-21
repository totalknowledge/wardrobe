use std::fs;
use std::io;
use std::io::Cursor;
use std::path::PathBuf;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use wardrobe_embedded::{
    ApplicationLogDestination, ApplicationLogFormat, ApplicationLogLevel, DurabilityPolicy,
    ProtocolFrame, ProtocolOpcode,
};
use wardrobe_server::{ServerConfig, print_help};

fn temp_config_file(test_name: &str, contents: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("wardrobe_server_{test_name}_{nanos}.toml"));
    fs::write(&path, contents).expect("config fixture should write");
    path
}

#[test]
fn server_config_from_args_defaults() {
    let cfg = ServerConfig::from_args(Vec::<String>::new()).expect("should parse defaults");
    assert_eq!(cfg.data_dir, "./wardrobe");
    assert_eq!(cfg.tcp_bind.unwrap().starts_with("127.0.0.1"), true);
    assert!(!cfg.check_only);
    assert_eq!(cfg.logging.level, ApplicationLogLevel::Off);
    assert_eq!(cfg.logging.destination, ApplicationLogDestination::Stderr);
}

#[test]
fn server_config_explicit_valid_flags() {
    let args = vec![
        "--data-dir".to_string(),
        "./alt_dir".to_string(),
        "--tcp-bind".to_string(),
        "127.0.0.1:9999".to_string(),
        "--connection-pool-limit".to_string(),
        "42".to_string(),
        "--check".to_string(),
    ];
    let cfg = ServerConfig::from_args(args).unwrap();
    assert_eq!(cfg.data_dir, "./alt_dir");
    assert_eq!(cfg.tcp_bind, Some("127.0.0.1:9999".to_string()));
    assert_eq!(cfg.connection_pool_limit, Some(42));
    assert!(cfg.check_only);
}

#[test]
fn server_config_parses_idle_and_handshake_timeouts() {
    let cfg = ServerConfig::from_args(vec![
        "--idle-timeout-ms".to_string(),
        "1500".to_string(),
        "--handshake-timeout-ms".to_string(),
        "800".to_string(),
    ])
    .unwrap();
    assert_eq!(
        cfg.idle_timeout,
        Some(std::time::Duration::from_millis(1500))
    );
    assert_eq!(
        cfg.handshake_timeout,
        Some(std::time::Duration::from_millis(800))
    );
    assert!(
        ServerConfig::from_args(vec!["--idle-timeout-ms".to_string(), "0".to_string()]).is_err()
    );
    assert!(ServerConfig::from_args(vec!["--handshake-timeout-ms".to_string()]).is_err());
}

#[test]
fn server_config_application_logging_flags() {
    let args = vec![
        "--log-level".to_string(),
        "info".to_string(),
        "--log-format".to_string(),
        "json".to_string(),
        "--log-destination".to_string(),
        "file".to_string(),
        "--log-file".to_string(),
        "logs/wardrobe.log".to_string(),
    ];
    let cfg = ServerConfig::from_args(args).unwrap();

    assert_eq!(cfg.logging.level, ApplicationLogLevel::Info);
    assert_eq!(cfg.logging.format, ApplicationLogFormat::Json);
    assert_eq!(cfg.logging.destination, ApplicationLogDestination::File);
    assert_eq!(cfg.logging.file, Some(PathBuf::from("logs/wardrobe.log")));
}

#[test]
fn server_config_loads_first_positional_toml_file() {
    let path = temp_config_file(
        "positional",
        r#"
        [data]
        directory = "./from_config"

        [network]
        tcp_bind = "127.0.0.1:3333"

        [cache]
        max_cached_drawers = 7

        [wal]
        durability = "grouped"
        group_commit_window_ms = 12
        group_commit_max_batch = 34
        checkpoint_size_bytes = 4096
        checkpoint_ops = 5

        [logging]
        level = "warn"
        format = "json"
        destination = "stderr"
        "#,
    );

    let cfg = ServerConfig::from_args(vec![path.to_string_lossy().to_string()])
        .expect("positional config should parse");
    let _ = fs::remove_file(path);

    assert_eq!(cfg.data_dir, "./from_config");
    assert_eq!(cfg.tcp_bind, Some("127.0.0.1:3333".to_string()));
    assert_eq!(cfg.max_cached_drawers, Some(7));
    assert_eq!(cfg.wal_checkpoint_size_bytes, 4096);
    assert_eq!(cfg.wal_checkpoint_ops, 5);
    assert_eq!(cfg.logging.level, ApplicationLogLevel::Warn);
    assert_eq!(cfg.logging.format, ApplicationLogFormat::Json);
    assert_eq!(cfg.durability_policy, DurabilityPolicy::Grouped {
        commit_window_ms: 12,
        max_batch_size: 34
    });
}

#[test]
fn server_config_flag_loads_file_and_cli_overrides_win() {
    let path = temp_config_file(
        "override",
        r#"
        [data]
        directory = "./from_config"

        [network]
        tcp_bind = "127.0.0.1:3333"

        [cache]
        max_cached_drawers = 7

        [wal]
        checkpoint_size_bytes = 4096
        checkpoint_ops = 5

        [logging]
        level = "warn"
        "#,
    );

    let cfg = ServerConfig::from_args(vec![
        "--config".to_string(),
        path.to_string_lossy().to_string(),
        "--data-dir".to_string(),
        "./from_cli".to_string(),
        "--tcp-bind".to_string(),
        "127.0.0.1:4444".to_string(),
        "--max-cached-drawers".to_string(),
        "9".to_string(),
        "--wal-checkpoint-ops".to_string(),
        "8".to_string(),
        "--log-level".to_string(),
        "error".to_string(),
    ])
    .expect("config and overrides should parse");
    let _ = fs::remove_file(path);

    assert_eq!(cfg.data_dir, "./from_cli");
    assert_eq!(cfg.tcp_bind, Some("127.0.0.1:4444".to_string()));
    assert_eq!(cfg.max_cached_drawers, Some(9));
    assert_eq!(cfg.wal_checkpoint_size_bytes, 4096);
    assert_eq!(cfg.wal_checkpoint_ops, 8);
    assert_eq!(cfg.logging.level, ApplicationLogLevel::Error);
}

#[test]
fn server_config_rejects_file_with_no_enabled_listener() {
    let path = temp_config_file(
        "no_listener",
        r#"
        [network]
        tcp_enabled = false
        unix_socket_enabled = false
        "#,
    );

    let result = ServerConfig::from_args(vec![path.to_string_lossy().to_string()]);
    let _ = fs::remove_file(path);

    assert!(result.is_err());
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn server_config_no_tcp_flag() {
    let args = vec![
        "--no-tcp".to_string(),
        "--unix-socket".to_string(),
        "test.sock".to_string(),
    ];
    let cfg = ServerConfig::from_args(args).unwrap();
    assert!(cfg.tcp_bind.is_none());
    assert_eq!(cfg.unix_socket, Some(PathBuf::from("test.sock")));
}

#[test]
fn server_config_missing_payload_args() {
    assert!(ServerConfig::from_args(vec!["--data-dir".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--tcp-bind".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--unix-socket".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--connection-pool-limit".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--log-level".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--log-format".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--log-destination".to_string()]).is_err());
    assert!(ServerConfig::from_args(vec!["--log-file".to_string()]).is_err());
}

#[test]
fn server_config_invalid_connection_pool_limit_zero() {
    let args = vec!["--connection-pool-limit".to_string(), "0".to_string()];
    let res = ServerConfig::from_args(args);
    assert!(res.is_err());
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn join_listener_handles_ok_result() {
    let handle = thread::spawn(|| -> io::Result<()> { Ok(()) });
    let res = handle.join().map_err(|_| io::Error::other("panicked"));
    assert!(res.is_ok());
}

#[test]
fn write_error_frame_writes_error_opcode_and_message() {
    let mut buf: Vec<u8> = Vec::new();
    ProtocolFrame::new(ProtocolOpcode::Error, b"boom".to_vec())
        .write_to_stream(&mut buf)
        .expect("write should succeed");
    let mut cursor = Cursor::new(buf);
    let frame = ProtocolFrame::read_from_stream(&mut cursor).expect("frame should parse");
    assert_eq!(frame.opcode, ProtocolOpcode::Error);
    assert!(String::from_utf8_lossy(&frame.payload).contains("boom"));
}

#[test]
fn server_config_from_args_unknown_arg_errors() {
    let args = vec!["--no-such-arg".to_string()];
    let res = ServerConfig::from_args(args);
    assert!(res.is_err());
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn server_config_rejects_removed_max_connections_flag() {
    let args = vec!["--max-connections".to_string(), "7".to_string()];
    let res = ServerConfig::from_args(args);
    assert!(res.is_err());
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn server_config_parse_connection_pool_limit_invalid_value() {
    let args = vec![
        "--connection-pool-limit".to_string(),
        "not-a-number".to_string(),
    ];
    let res = ServerConfig::from_args(args);
    assert!(res.is_err());
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn server_config_unix_socket_requires_path() {
    let args = vec!["--unix-socket".to_string()];
    let res = ServerConfig::from_args(args);
    assert!(res.is_err());
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn test_print_help_execution() {
    print_help();
}

#[test]
fn protocol_stream_accepts_bson_123_byte_extjson_and_json_frames_identically() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use wardrobe_embedded::bson::{Document, doc};
    use wardrobe_embedded::{
        Command, CommandResult, OperationFilter, OperationOptions, ReadResult, WardrobeEngine,
    };
    use wardrobe_server::handle_protocol_stream;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("wardrobe_server_dual_intake_{nanos}"));
    let engine = Arc::new(WardrobeEngine::open(&root.to_string_lossy()).expect("open engine"));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("addr");
    let server_engine = Arc::clone(&engine);
    let server_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        handle_protocol_stream(server_engine, stream).expect("handle stream");
    });

    let mut client = TcpStream::connect(addr).expect("connect");

    let mut upsert_doc = doc! {
        "upsert": {
            "payload": {
                "_id": "srv-bson",
                "tag": "dual",
                "pad": "",
            },
            "filter": { "Drawer": "docs" },
            "options": {},
        }
    };
    let mut base_bytes = Vec::new();
    upsert_doc.to_writer(&mut base_bytes).unwrap();
    let pad = "s".repeat(123 - base_bytes.len());
    upsert_doc
        .get_document_mut("upsert")
        .unwrap()
        .get_document_mut("payload")
        .unwrap()
        .insert("pad", pad.clone());
    let mut bson_123_cmd = Vec::new();
    upsert_doc.to_writer(&mut bson_123_cmd).unwrap();
    assert_eq!(bson_123_cmd.len(), 123);
    assert_eq!(bson_123_cmd[0], 0x7B);

    let mut ext_json_cmd = vec![0xEF, 0xBB, 0xBF, b' '];
    ext_json_cmd.extend_from_slice(
        serde_json::to_vec(&serde_json::json!({
            "upsert": {
                "payload": {
                    "_id": "srv-ext",
                    "tag": "dual",
                    "n": { "$numberInt": "9" },
                    "pad": pad,
                },
                "filter": { "Drawer": "docs" },
                "options": {},
            }
        }))
        .unwrap()
        .as_slice(),
    );

    let std_json_cmd = serde_json::to_vec(&serde_json::json!({
        "upsert": {
            "payload": {
                "_id": "srv-std",
                "tag": "dual",
                "n": 9,
                "pad": pad,
            },
            "filter": { "Drawer": "docs" },
            "options": {},
        }
    }))
    .unwrap();

    for payload in [&bson_123_cmd, &ext_json_cmd, &std_json_cmd] {
        ProtocolFrame::write_payload_to_stream(ProtocolOpcode::Command, payload, &mut client)
            .expect("write upsert");
        let resp = ProtocolFrame::read_from_stream(&mut client).expect("read upsert");
        assert_eq!(resp.opcode, ProtocolOpcode::Result);
        let parsed = CommandResult::from_bytes(&resp.payload).expect("decode result");
        assert!(matches!(parsed, CommandResult::Upsert(_)));
    }

    let count_bson = Command::Count {
        filter: OperationFilter::query_in("docs", serde_json::json!({"tag": "dual"})),
        options: OperationOptions::default(),
    }
    .to_bson_vec()
    .unwrap();
    ProtocolFrame::write_payload_to_stream(ProtocolOpcode::Command, &count_bson, &mut client)
        .expect("write count bson");
    let count_resp = ProtocolFrame::read_from_stream(&mut client).expect("read count");
    assert_eq!(
        CommandResult::from_bytes(&count_resp.payload).unwrap(),
        CommandResult::Count(3)
    );

    let read_bson = Command::Read {
        filter: OperationFilter::query_in("docs", serde_json::json!({"tag": "dual"})),
        options: OperationOptions::default(),
    }
    .to_bson_vec()
    .unwrap();
    ProtocolFrame::write_payload_to_stream(ProtocolOpcode::Command, &read_bson, &mut client)
        .expect("write read bson");
    let read_resp = ProtocolFrame::read_from_stream(&mut client).expect("read records");
    let CommandResult::Read(ReadResult::Records(records)) =
        CommandResult::from_bytes(&read_resp.payload).unwrap()
    else {
        panic!("expected records");
    };
    assert_eq!(records.len(), 3);

    ProtocolFrame::write_payload_to_stream(ProtocolOpcode::Command, b"invalid-wire", &mut client)
        .expect("write invalid");
    let err_resp = ProtocolFrame::read_from_stream(&mut client).expect("read error");
    assert_eq!(err_resp.opcode, ProtocolOpcode::Error);

    let _ = Document::new();
    drop(client);
    server_thread.join().expect("server thread");
    drop(engine);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn issue_32_remote_batches_interactive_transactions_and_disconnect_auto_rollback() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::Duration;
    use wardrobe_embedded::{
        AlterRequest, Command, CommandResult, OperationFilter, OperationOptions, ProtocolFrame,
        ProtocolOpcode, WardrobeClient, WardrobeEngine,
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("wardrobe_server_issue_32_tx_{nanos}"));
    let engine =
        Arc::new(WardrobeEngine::open(&root.to_string_lossy()).expect("server engine should open"));

    engine
        .upsert(
            serde_json::json!({ "_id": "u1", "email": "seed@example.com" }),
            OperationFilter::drawer("users"),
            None::<OperationOptions>,
        )
        .expect("seed user");
    engine
        .alter(AlterRequest::schema_rule(
            "users",
            "add",
            "constraint",
            "email",
            serde_json::json!({ "type": "unique" }),
        ))
        .expect("unique constraint");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let address = listener.local_addr().expect("local addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let server_engine = Arc::clone(&engine);
    let server_thread = thread::spawn(move || {
        wardrobe_server::serve_tcp_listener(listener, server_engine, Some(4))
            .expect("server exits cleanly");
    });

    let uri = format!("wardrobe://127.0.0.1:{}", address.port());
    let client_a = WardrobeClient::open(&uri).expect("remote client A should connect");
    let client_b = WardrobeClient::open(&uri).expect("remote client B should connect");

    let batch_res = client_a
        .batch(vec![
            Command::Upsert {
                payload: serde_json::json!({ "_id": "u2", "email": "b@example.com" }).into(),
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
            Command::Count {
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
        ])
        .expect("remote batch commits");
    assert_eq!(batch_res.results.len(), 2);
    assert_eq!(batch_res.results[1], CommandResult::Count(2));

    let failed_batch = client_a.batch(vec![
        Command::Upsert {
            payload: serde_json::json!({ "_id": "u3", "email": "c@example.com" }).into(),
            filter: OperationFilter::drawer("users"),
            options: OperationOptions::default(),
        },
        Command::Upsert {
            payload: serde_json::json!({ "_id": "u4", "email": "b@example.com" }).into(),
            filter: OperationFilter::drawer("users"),
            options: OperationOptions::default(),
        },
    ]);
    assert!(failed_batch.is_err());
    assert_eq!(
        client_b
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        2
    );

    let tx = client_a
        .begin_transaction()
        .expect("remote interactive tx starts");
    let tx_id = tx.transaction_id().to_string();
    tx.upsert(
        serde_json::json!({ "_id": "u5", "email": "tx@example.com" }),
        OperationFilter::drawer("users"),
        None::<OperationOptions>,
    )
    .expect("remote tx upsert succeeds");
    assert_eq!(
        tx.count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        3
    );
    assert_eq!(
        client_b
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        2
    );

    let hijack_err = client_b.execute_command(Command::CommitTransaction {
        transaction_id: tx_id.clone(),
    });
    assert!(hijack_err.is_err());

    tx.commit().expect("remote tx commits");
    assert_eq!(
        client_b
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        3
    );

    {
        let mut raw_stream = TcpStream::connect(address).expect("raw tcp connects");
        let begin_payload = Command::BeginTransaction { scope: None }
            .to_json_vec()
            .unwrap();
        ProtocolFrame::write_payload_to_stream(
            ProtocolOpcode::Command,
            &begin_payload,
            &mut raw_stream,
        )
        .expect("write begin");
        let begin_resp = ProtocolFrame::read_from_stream(&mut raw_stream).expect("read begin");
        assert_eq!(begin_resp.opcode, ProtocolOpcode::Result);
        let CommandResult::Transaction(started) =
            CommandResult::from_bytes(&begin_resp.payload).unwrap()
        else {
            panic!("expected Transaction result");
        };

        let staged_payload = Command::ExecuteInTransaction {
            transaction_id: started.transaction_id,
            command: Box::new(Command::Upsert {
                payload: serde_json::json!({
                    "_id": "u_abandoned",
                    "email": "abandoned@example.com"
                })
                .into(),
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            }),
        }
        .to_json_vec()
        .unwrap();
        ProtocolFrame::write_payload_to_stream(
            ProtocolOpcode::Command,
            &staged_payload,
            &mut raw_stream,
        )
        .expect("write staged upsert");
        let staged_resp = ProtocolFrame::read_from_stream(&mut raw_stream).expect("read staged");
        assert_eq!(staged_resp.opcode, ProtocolOpcode::Result);
        // Drop raw_stream without committing -> server must auto-rollback!
    }

    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        client_b
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        3
    );

    client_a.close();
    client_b.close();
    server_thread.join().expect("server thread");
    drop(engine);
    let _ = fs::remove_dir_all(root);
}
