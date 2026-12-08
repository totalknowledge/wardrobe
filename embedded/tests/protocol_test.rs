use bson::{Binary, Bson, Document, doc, spec::BinarySubtype};
use serde_json::json;
use std::io::{Cursor, ErrorKind, Write};
use wardrobe_embedded::{
    AlterRequest, BackupArchive, Command, CommandResult, CompactMode, CompactRequest,
    CreateRequest, DocumentMap, DocumentValue, DropRequest, InspectResult, OperationFilter,
    OperationOptions, PaginatedReadResult, PaginationMetadata, PermissionRequest, PROTOCOL_MAGIC,
    ProtocolFrame, ProtocolOpcode, ReadResult, StatusRequest, StorageCoordinate, StorageScope,
};

#[derive(Default)]
struct RecordingWriter {
    writes: Vec<Vec<u8>>,
    flushes: usize,
}

impl Write for RecordingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writes.push(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn protocol_frame_writes_stable_binary_header_and_payload() {
    let frame = ProtocolFrame::new(ProtocolOpcode::Command, b"find-all:gem".to_vec());
    let mut buffer = Vec::new();

    frame
        .write_to_stream(&mut buffer)
        .expect("frame should encode");

    assert_eq!(&buffer[0..2], &PROTOCOL_MAGIC);
    assert_eq!(buffer[2], 0x01);
    assert_eq!(&buffer[3..7], &(12u32).to_be_bytes());
    assert_eq!(&buffer[7..], b"find-all:gem");
}

#[test]
fn protocol_frame_unflushed_writer_splits_header_and_payload_without_flush() {
    let frame = ProtocolFrame::new(ProtocolOpcode::Command, b"read:gem".to_vec());
    let mut writer = RecordingWriter::default();

    frame
        .write_to_stream_unflushed(&mut writer)
        .expect("frame should encode");

    assert_eq!(writer.flushes, 0);
    assert_eq!(writer.writes.len(), 2);
    assert_eq!(&writer.writes[0][0..2], &PROTOCOL_MAGIC);
    assert_eq!(writer.writes[0][2], 0x01);
    assert_eq!(&writer.writes[0][3..7], &(8u32).to_be_bytes());
    assert_eq!(writer.writes[1], b"read:gem");
}

#[test]
fn protocol_frame_generic_writer_still_flushes_after_payload() {
    let frame = ProtocolFrame::new(ProtocolOpcode::Result, b"ok".to_vec());
    let mut writer = RecordingWriter::default();

    frame
        .write_to_stream(&mut writer)
        .expect("frame should encode");

    assert_eq!(writer.flushes, 1);
    assert_eq!(writer.writes.len(), 2);
    assert_eq!(writer.writes[1], b"ok");
}

#[test]
fn protocol_frame_reads_encoded_payload_from_stream() {
    let expected = ProtocolFrame::new(ProtocolOpcode::Result, br#"{"ok":true}"#.to_vec());
    let mut buffer = Vec::new();
    expected
        .write_to_stream(&mut buffer)
        .expect("frame should encode");

    let mut stream = Cursor::new(buffer);
    let decoded = ProtocolFrame::read_from_stream(&mut stream).expect("frame should decode");

    assert_eq!(decoded, expected);
}

#[test]
fn protocol_frame_rejects_invalid_magic_bytes() {
    let mut stream = Cursor::new(vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
    let error = ProtocolFrame::read_from_stream(&mut stream).expect_err("bad magic should reject");

    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn protocol_frame_rejects_invalid_opcode() {
    let mut stream = Cursor::new(vec![0x57, 0x44, 0xff, 0x00, 0x00, 0x00, 0x00]);
    let error = ProtocolFrame::read_from_stream(&mut stream).expect_err("bad opcode should reject");

    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn protocol_frame_reports_truncated_payload() {
    let mut stream = Cursor::new(vec![0x57, 0x44, 0x03, 0x00, 0x00, 0x00, 0x04, b'o']);
    let error =
        ProtocolFrame::read_from_stream(&mut stream).expect_err("short payload should reject");

    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
}

#[test]
fn cursor_page_options_and_metadata_round_trip_through_protocol_payloads() {
    let command = Command::Read {
        filter: OperationFilter::drawer("book"),
        options: OperationOptions::new()
            .order_by("rank")
            .page(2)
            .page_size(25)
            .cursor("cursor-token"),
    };
    let command_json = serde_json::to_vec(&command).expect("command should serialize");
    let decoded_command: Command = serde_json::from_slice(&command_json).expect("command should deserialize");
    assert_eq!(decoded_command, command);

    let result = CommandResult::Read(ReadResult::Page(PaginatedReadResult {
        records: vec![json!({"_id": "book-25", "rank": 25}).into()],
        pagination: PaginationMetadata {
            next_cursor: Some("cursor-next".to_string()),
            has_more: true,
            page: Some(2),
            page_size: 25,
        },
    }));
    let result_json = serde_json::to_vec(&result).expect("result should serialize");
    let decoded_result: CommandResult = serde_json::from_slice(&result_json).expect("result should deserialize");
    assert_eq!(decoded_result, result);
}

fn doc_to_bson_bytes(document: &Document) -> Vec<u8> {
    let mut bytes = Vec::new();
    document
        .to_writer(&mut bytes)
        .expect("bson document should encode");
    bytes
}

#[test]
fn issue_19_bson_command_ingestion_covers_all_canonical_operation_families() {
    let payload_bytes = vec![0x00, 0xFF, 0x7F, 0x80, 0x01];
    let upsert_doc = doc! {
        "upsert": {
            "payload": {
                "_id": "res-1",
                "name": "shader",
                "contents": Binary {
                    subtype: BinarySubtype::UserDefined(0x80),
                    bytes: payload_bytes.clone(),
                },
                "ints": [0_i64, 255_i64, 127_i64],
            },
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    };
    let parsed_upsert =
        Command::from_bson_slice(&doc_to_bson_bytes(&upsert_doc)).expect("bson upsert should parse");
    match &parsed_upsert {
        Command::Upsert { payload, filter, .. } => {
            assert_eq!(filter, &OperationFilter::drawer("resource"));
            let binary = payload["contents"]
                .as_binary()
                .expect("contents must remain native binary");
            assert_eq!(binary.subtype, BinarySubtype::UserDefined(0x80));
            assert_eq!(binary.bytes, payload_bytes);
            assert!(payload["ints"].is_array());
            assert!(!payload["ints"].is_binary());
        }
        other => panic!("expected upsert command, got {other:?}"),
    }

    let read_doc = doc! {
        "read": {
            "filter": {
                "Many": [
                    { "Drawer": "resource" },
                    {
                        "Query": {
                            "checksum": Binary {
                                subtype: BinarySubtype::Md5,
                                bytes: vec![0xAB; 16],
                            }
                        }
                    }
                ]
            },
            "options": {},
        }
    };
    let parsed_read =
        Command::from_bson_slice(&doc_to_bson_bytes(&read_doc)).expect("bson read should parse");
    assert!(parsed_read.contains_binary());

    let canonical_commands = vec![
        parsed_upsert,
        parsed_read,
        Command::Delete {
            filter: OperationFilter::drawer("resource"),
            options: OperationOptions::default(),
        },
        Command::Inspect {
            filter: OperationFilter::pointer("@resource:res-1"),
            options: OperationOptions::default(),
        },
        Command::Count {
            filter: OperationFilter::drawer("resource"),
            options: OperationOptions::default(),
        },
        Command::Create(CreateRequest::wardrobe("assets")),
        Command::Alter(AlterRequest::schema_rule(
            "resource",
            "add",
            "index",
            "name",
            json!({"kind": "index"}),
        )),
        Command::Drop(DropRequest::drawer("assets", "default", "resource")),
        Command::Compact(CompactRequest::drawer_with_mode(
            "resource",
            CompactMode::Vacuum,
        )),
        Command::Backup {
            source_path: "assets".to_string(),
        },
        Command::Restore {
            destination_path: "assets_copy".to_string(),
            archive: BackupArchive {
                format: "wardrobe-backup-v1".to_string(),
                source_path: "assets".to_string(),
                scope: "assets".to_string(),
                files: Vec::new(),
            },
        },
        Command::Grant(PermissionRequest::new("reader", "database")),
        Command::Revoke(PermissionRequest::new("reader", "database")),
        Command::Status(StatusRequest::Wardrobes),
        Command::Execute {
            coordinate: StorageCoordinate::new("default", "assets", "default"),
            command: Box::new(Command::Count {
                filter: OperationFilter::drawer("resource"),
                options: OperationOptions::default(),
            }),
        },
        Command::ExecuteInScope {
            scope: StorageScope::bay("assets", "default"),
            command: Box::new(Command::Count {
                filter: OperationFilter::drawer("resource"),
                options: OperationOptions::default(),
            }),
        },
        Command::ExecuteForTenant {
            tenant_id: "blue_lava".to_string(),
            wardrobe_name: "assets".to_string(),
            bay_name: "default".to_string(),
            command: Box::new(Command::Count {
                filter: OperationFilter::drawer("resource"),
                options: OperationOptions::default(),
            }),
        },
    ];

    for command in canonical_commands {
        let bytes = command
            .to_bson_vec()
            .unwrap_or_else(|err| panic!("failed to encode command {command:?} to BSON: {err}"));
        let reparsed = Command::from_bson_slice(&bytes)
            .unwrap_or_else(|err| panic!("failed to parse BSON for {command:?}: {err}"));
        assert_eq!(reparsed, command);

        let json_bytes = command
            .to_json_vec()
            .unwrap_or_else(|err| panic!("failed to encode command {command:?} to JSON: {err}"));
        let reparsed_json = Command::from_json_slice(&json_bytes)
            .unwrap_or_else(|err| panic!("failed to parse JSON for {command:?}: {err}"));
        assert_eq!(reparsed_json, command);
    }
}

#[test]
fn issue_19_bson_ingestion_rejects_malformed_inputs() {
    assert!(Command::from_bson_slice(&[]).is_err());
    assert!(Command::from_bson_slice(&[0x10, 0x00, 0x00]).is_err());

    let valid = doc_to_bson_bytes(&doc! {
        "count": { "filter": { "Drawer": "resource" }, "options": {} }
    });
    let mut with_trailing = valid.clone();
    with_trailing.push(0x00);
    assert!(Command::from_bson_slice(&with_trailing).is_err());

    let unknown = doc_to_bson_bytes(&doc! { "unknown_op": {} });
    assert!(Command::from_bson_slice(&unknown).is_err());

    let multi_key = doc_to_bson_bytes(&doc! {
        "count": { "filter": { "Drawer": "a" }, "options": {} },
        "backup": { "source_path": "b" }
    });
    assert!(Command::from_bson_slice(&multi_key).is_err());
}

#[test]
fn issue_19_four_path_serialization_matrix_and_result_variants() {
    let raw_bytes = vec![0x00, 0x01, 0x02, 0x80, 0xFE, 0xFF];
    let bson_command_bytes = doc_to_bson_bytes(&doc! {
        "upsert": {
            "payload": {
                "_id": "asset-1",
                "data": Binary {
                    subtype: BinarySubtype::Generic,
                    bytes: raw_bytes.clone(),
                },
                "custom": Binary {
                    subtype: BinarySubtype::UserDefined(0x82),
                    bytes: vec![0xAA, 0xBB],
                },
                "ints": [0_i64, 1_i64, 2_i64],
                "text": "AAECgP7/",
            },
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    });

    let from_bson = Command::from_bson_slice(&bson_command_bytes).expect("bson -> typed");
    let bson_out = from_bson.to_bson_vec().expect("typed -> bson");
    let bson_doc = Document::from_reader(&mut Cursor::new(&bson_out)).expect("valid bson out");
    let upsert_payload = bson_doc
        .get_document("upsert")
        .expect("upsert")
        .get_document("payload")
        .expect("payload");
    assert_eq!(
        upsert_payload.get("data"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: raw_bytes.clone(),
        }))
    );
    assert_eq!(
        upsert_payload.get("custom"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::UserDefined(0x82),
            bytes: vec![0xAA, 0xBB],
        }))
    );
    assert!(matches!(upsert_payload.get("ints"), Some(Bson::Array(_))));

    let json_out = from_bson.to_json_vec().expect("typed -> json");
    let json_val: serde_json::Value = serde_json::from_slice(&json_out).expect("valid json out");
    assert_eq!(
        json_val["upsert"]["payload"]["data"],
        json!({"$binary": {"base64": "AAECgP7/", "subType": "00"}})
    );
    assert_eq!(
        json_val["upsert"]["payload"]["custom"],
        json!({"$binary": {"base64": "qrs=", "subType": "82"}})
    );
    assert_eq!(json_val["upsert"]["payload"]["ints"], json!([0, 1, 2]));
    assert_eq!(json_val["upsert"]["payload"]["text"], json!("AAECgP7/"));

    let from_json = Command::from_json_slice(&json_out).expect("json -> typed");
    assert_eq!(from_json, from_bson);

    let json_to_json = from_json.to_json_vec().expect("json -> typed -> json");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json_to_json).expect("json"),
        json_val
    );

    let json_to_bson = from_json.to_bson_vec().expect("json -> typed -> bson");
    let json_to_bson_doc =
        Document::from_reader(&mut Cursor::new(&json_to_bson)).expect("valid bson");
    assert_eq!(json_to_bson_doc, bson_doc);

    let mut record = DocumentMap::new();
    record.insert("_id".to_string(), DocumentValue::String("asset-1".to_string()));
    record.insert(
        "blob".to_string(),
        DocumentValue::binary_with_subtype(BinarySubtype::Uuid, vec![0x55; 16]),
    );
    let mut nested = DocumentMap::new();
    nested.insert("thumb".to_string(), DocumentValue::binary(vec![1, 2, 3]));
    record.insert("meta".to_string(), DocumentValue::Object(nested));
    let typed_record = DocumentValue::Object(record);

    let results = vec![
        CommandResult::Read(ReadResult::Record(Some(typed_record.clone()))),
        CommandResult::Read(ReadResult::Record(None)),
        CommandResult::Read(ReadResult::Records(vec![typed_record.clone()])),
        CommandResult::Read(ReadResult::Records(Vec::new())),
        CommandResult::Read(ReadResult::Page(PaginatedReadResult {
            records: vec![typed_record.clone()],
            pagination: PaginationMetadata {
                next_cursor: Some("next".to_string()),
                has_more: true,
                page: Some(1),
                page_size: 10,
            },
        })),
        CommandResult::Inspect(InspectResult::Record(Some(typed_record.clone()))),
        CommandResult::Count(42),
        CommandResult::Status(json!({"ok": true})),
    ];

    for result in results {
        let bson_bytes = result.to_bson_vec().expect("result -> bson");
        let from_bson = CommandResult::from_bson_slice(&bson_bytes).expect("bson -> result");
        assert_eq!(from_bson, result);

        let json_bytes = result.to_json_vec().expect("result -> json");
        let from_json = CommandResult::from_json_slice(&json_bytes).expect("json -> result");
        assert_eq!(from_json, result);
    }

    let mut overflow_record = DocumentMap::new();
    overflow_record.insert("_id".to_string(), DocumentValue::String("big-u64".to_string()));
    overflow_record.insert("counter".to_string(), DocumentValue::UInt64(u64::MAX));
    let overflow_result =
        CommandResult::Read(ReadResult::Record(Some(DocumentValue::Object(overflow_record))));
    let err = overflow_result
        .to_bson_vec()
        .expect_err("u64::MAX in CommandResult must fail explicitly at BSON boundary");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    let json_ok = overflow_result
        .to_json_vec()
        .expect("u64::MAX must still serialize cleanly to JSON");
    assert_eq!(
        CommandResult::from_json_slice(&json_ok).expect("u64::MAX JSON round-trip"),
        overflow_result
    );
}

#[test]
fn dual_bson_and_json_normalizer_decodes_123_byte_0x7b_bson_extjson_and_standard_json_identically() {
    let mut base = doc! {
        "_id": "doc-123",
        "title": "BSON 0x7B",
        "count": 42_i64,
        "pad": "",
    };
    let base_len = doc_to_bson_bytes(&base).len();
    let pad = "a".repeat(123 - base_len);
    base.insert("pad", pad.clone());
    let bson_123 = doc_to_bson_bytes(&base);
    assert_eq!(bson_123.len(), 123);
    assert_eq!(bson_123[0], 0x7B);

    let standard_json = serde_json::to_vec(&json!({
        "_id": "doc-123",
        "title": "BSON 0x7B",
        "count": 42,
        "pad": pad,
    }))
    .unwrap();

    let mut ext_json_with_bom = vec![0xEF, 0xBB, 0xBF, b'\n', b' '];
    ext_json_with_bom.extend_from_slice(
        serde_json::to_vec(&json!({
            "_id": "doc-123",
            "title": "BSON 0x7B",
            "count": { "$numberLong": "42" },
            "pad": pad,
        }))
        .unwrap()
        .as_slice(),
    );

    let from_bson = DocumentValue::from_bytes(&bson_123).expect("123-byte BSON");
    let from_std = DocumentValue::from_bytes(&standard_json).expect("standard JSON");
    let from_ext = DocumentValue::from_bytes(&ext_json_with_bom).expect("extended JSON");

    assert_eq!(from_bson, from_std);
    assert_eq!(from_bson, from_ext);

    let bin_bytes = vec![0x00, 0x7B, 0xFF, 0x10];
    let bson_with_bin = doc_to_bson_bytes(&doc! {
        "_id": "bin-1",
        "ratio": 1.5_f64,
        "small": 9_i32,
        "blob": Binary {
            subtype: BinarySubtype::UserDefined(0x80),
            bytes: bin_bytes.clone(),
        }
    });
    let ext_with_bin = br#"{"_id":"bin-1","ratio":{"$numberDouble":"1.5"},"small":{"$numberInt":"9"},"blob":{"$binary":{"base64":"AHv/EA==","subType":"80"}}}"#;
    assert_eq!(
        DocumentValue::from_bytes(&bson_with_bin).expect("bson binary"),
        DocumentValue::from_bytes(ext_with_bin).expect("extjson binary")
    );

    let cmd = Command::Upsert {
        payload: from_bson.clone(),
        filter: OperationFilter::drawer("books"),
        options: OperationOptions::default(),
    };
    let cmd_bson = cmd.to_bson_vec().expect("cmd bson");
    let cmd_json = cmd.to_json_vec().expect("cmd json");
    assert_eq!(Command::from_bytes(&cmd_bson).expect("from bson"), cmd);
    assert_eq!(Command::from_bytes(&cmd_json).expect("from json"), cmd);
}

#[test]
fn issue_2_protocol_serialization_uses_wardrobe_and_bay_without_legacy_aliases() {
    let cases = [
        (
            Command::Create(CreateRequest::wardrobe("catalog")),
            json!({"create": {"Wardrobe": {"wardrobe_name": "catalog"}}}),
        ),
        (
            Command::Create(CreateRequest::bay("catalog", "public")),
            json!({"create": {"Bay": {"wardrobe_name": "catalog", "bay_name": "public"}}}),
        ),
        (
            Command::Create(CreateRequest::drawer("catalog", "public", "book")),
            json!({"create": {"Drawer": {"wardrobe_name": "catalog", "bay_name": "public", "drawer_name": "book"}}}),
        ),
        (
            Command::Create(CreateRequest::tenant_route("t1", "catalog", "t1/catalog")),
            json!({"create": {"TenantRoute": {"tenant_id": "t1", "wardrobe_name": "catalog", "location": "t1/catalog"}}}),
        ),
        (
            Command::Drop(DropRequest::wardrobe("catalog")),
            json!({"drop": {"Wardrobe": {"wardrobe_name": "catalog"}}}),
        ),
        (
            Command::Drop(DropRequest::bay("catalog", "public")),
            json!({"drop": {"Bay": {"wardrobe_name": "catalog", "bay_name": "public"}}}),
        ),
        (
            Command::Drop(DropRequest::drawer("catalog", "public", "book")),
            json!({"drop": {"Drawer": {"wardrobe_name": "catalog", "bay_name": "public", "drawer_name": "book"}}}),
        ),
        (
            Command::Status(StatusRequest::wardrobes().into_request()),
            json!({"status": "Wardrobes"}),
        ),
        (
            Command::Status(StatusRequest::bays("catalog").into_request()),
            json!({"status": {"Bays": {"wardrobe_name": "catalog"}}}),
        ),
        (
            Command::Status(StatusRequest::drawers("catalog", "public").into_request()),
            json!({"status": {"Drawers": {"wardrobe_name": "catalog", "bay_name": "public"}}}),
        ),
        (
            Command::Status(StatusRequest::wal(Some("catalog")).into_request()),
            json!({"status": {"Wal": {"wardrobe_name": "catalog"}}}),
        ),
        (
            Command::Execute {
                coordinate: StorageCoordinate::new("t1", "catalog", "public"),
                command: Box::new(Command::Status(StatusRequest::Wardrobes)),
            },
            json!({
                "execute": {
                    "coordinate": {"tenant": "t1", "wardrobe": "catalog", "bay": "public"},
                    "command": {"status": "Wardrobes"}
                }
            }),
        ),
        (
            Command::ExecuteInScope {
                scope: StorageScope::bay("catalog", "public"),
                command: Box::new(Command::Status(StatusRequest::Wardrobes)),
            },
            json!({
                "execute_in_scope": {
                    "scope": {"Bay": {"wardrobe": "catalog", "bay": "public"}},
                    "command": {"status": "Wardrobes"}
                }
            }),
        ),
        (
            Command::ExecuteForTenant {
                tenant_id: "t1".to_string(),
                wardrobe_name: "catalog".to_string(),
                bay_name: "public".to_string(),
                command: Box::new(Command::Status(StatusRequest::Wardrobes)),
            },
            json!({
                "execute_for_tenant": {
                    "tenant_id": "t1",
                    "wardrobe_name": "catalog",
                    "bay_name": "public",
                    "command": {"status": "Wardrobes"}
                }
            }),
        ),
    ];

    for (command, expected_json) in cases {
        assert_eq!(serde_json::to_value(&command).unwrap(), expected_json);
        let from_json: Command = serde_json::from_value(expected_json).unwrap();
        assert_eq!(from_json, command);

        let bson_bytes = command.to_bson_vec().unwrap();
        let from_bson = Command::from_bson_slice(&bson_bytes).unwrap();
        assert_eq!(from_bson, command);
    }

    for legacy in [
        json!({"create": {"Database": {"database_name": "catalog"}}}),
        json!({"create": {"Schema": {"database_name": "catalog", "schema_name": "public"}}}),
        json!({"create": {"Drawer": {"database_name": "catalog", "schema_name": "public", "drawer_name": "book"}}}),
        json!({"drop": {"Database": {"database_name": "catalog"}}}),
        json!({"drop": {"Schema": {"database_name": "catalog", "schema_name": "public"}}}),
        json!({"status": "Databases"}),
        json!({"status": {"Schemas": {"database_name": "catalog"}}}),
        json!({"status": {"Drawers": {"database_name": "catalog", "schema_name": "public"}}}),
        json!({"execute_in_scope": {"scope": {"Database": {"database": "catalog"}}, "command": {"status": "Wardrobes"}}}),
        json!({"execute_in_scope": {"scope": {"Schema": {"database": "catalog", "schema": "public"}}, "command": {"status": "Wardrobes"}}}),
        json!({"execute": {"coordinate": {"tenant": "t1", "database": "catalog", "schema": "public"}, "command": {"status": "Wardrobes"}}}),
        json!({"execute_for_tenant": {"tenant_id": "t1", "database_name": "catalog", "schema_name": "public", "command": {"status": "Wardrobes"}}}),
    ] {
        assert!(
            serde_json::from_value::<Command>(legacy.clone()).is_err(),
            "legacy payload must be rejected without aliases: {legacy}"
        );
    }
}
