use bson::{Binary, spec::BinarySubtype};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};
use wardrobe_embedded::{DocumentMap, DocumentValue};
use wardrobe_embedded::wrdb_lib::core::reader::DatabaseReader;
use wardrobe_embedded::wrdb_lib::core::storage_format::{BsonBinaryFormat, StorageFormat};
use wardrobe_embedded::wrdb_lib::core::writer::DatabaseWriter;

fn temp_file_path(test_name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_nanos();
    std::env::temp_dir()
        .join(format!("wardrobe_{test_name}_{nanos}"))
        .with_extension("drw")
}

#[test]
fn bson_binary_format_round_trips_records() {
    let record = DocumentValue::from(json!({
        "_id": "@gem:lnk_a",
        "element": "Fire",
        "potency": 8800
    }));

    let serialized = BsonBinaryFormat::serialize_record(&record).expect("record should serialize");
    let deserialized =
        BsonBinaryFormat::deserialize_record(&serialized).expect("record should deserialize");

    assert_eq!(deserialized, Some(record));
    assert!(BsonBinaryFormat::is_binary_frame(&serialized));
}

#[test]
fn us_073_bson_binary_format_rejects_legacy_text_records() {
    let padded_record = BsonBinaryFormat::deserialize_record(br#"{"_id":"@gem:lnk_a"}       "#);
    assert!(padded_record.is_err());

    let legacy_tombstone = BsonBinaryFormat::deserialize_record(b"!!DEAD!!       \n");
    assert!(legacy_tombstone.is_err());
    assert!(!BsonBinaryFormat::is_tombstone(b"!!DEAD!!       "));

    let empty = BsonBinaryFormat::deserialize_record(b"     \n");
    assert!(empty.is_err());

    let invalid = BsonBinaryFormat::deserialize_record(b"not json");
    assert!(invalid.is_err());
}

#[test]
fn us_073_bson_binary_tombstone_frame_decodes_as_empty_record() {
    let tombstone =
        BsonBinaryFormat::tombstone_frame(BsonBinaryFormat::frame_header_len()).expect("tombstone");
    let decoded =
        BsonBinaryFormat::deserialize_record(&tombstone).expect("tombstone should decode cleanly");
    assert!(decoded.is_none());
    assert!(BsonBinaryFormat::is_tombstone(&tombstone));
}

#[test]
fn us_045_bson_storage_format_preserves_reader_writer_flow() {
    let file_path = temp_file_path("us_045_reader_writer_format_flow");
    let mut writer = DatabaseWriter::open_drawer(&file_path).expect("writer should open");
    let record = DocumentValue::from(json!({"_id": "@gem:lnk_a", "element": "Fire"}));
    let payload = BsonBinaryFormat::serialize_record(&record).expect("record should serialize");

    let offset = writer
        .append_record(&payload, 8)
        .expect("append should succeed");
    assert_eq!(offset, 0);

    let reader = DatabaseReader::open_drawer(&file_path).expect("reader should open");
    let decoded = reader
        .read_record_at_offset(offset, None)
        .expect("read should succeed");
    assert_eq!(decoded, Some(record));

    let raw_contents = fs::read(&file_path).expect("file should be readable");
    assert!(raw_contents.starts_with(b"WRDB"));
}

#[test]
fn us_045_bson_binary_layout_uses_big_endian_slot_and_payload_lengths() {
    let record = DocumentValue::from(json!({"_id": "@gem:lnk_a", "power": 10}));
    let payload = BsonBinaryFormat::serialize_record(&record).expect("serialize");
    let framed = BsonBinaryFormat::with_slot_size(&payload, 64).expect("slot rewrite");

    let payload_len = u32::from_be_bytes(framed[8..12].try_into().expect("payload length bytes"));
    let slot_len = u32::from_be_bytes(framed[12..16].try_into().expect("slot length bytes"));

    assert_eq!(
        payload_len as usize + BsonBinaryFormat::frame_header_len(),
        payload.len()
    );
    assert_eq!(slot_len, 64);
}

#[test]
fn us_045_bson_binary_rejects_invalid_slot_mutations() {
    let record = DocumentValue::from(json!({"_id": "@gem:lnk_a"}));
    let payload = BsonBinaryFormat::serialize_record(&record).expect("serialize");

    let too_small = BsonBinaryFormat::with_slot_size(&payload, payload.len() - 1);
    assert!(too_small.is_err());

    let invalid_header = BsonBinaryFormat::with_slot_size(b"{}", 32);
    assert!(invalid_header.is_err());
}

#[test]
fn us_134_native_record_round_trips_supported_value_types() {
    let field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "name".to_string()),
        ("b".to_string(), "missing".to_string()),
        ("c".to_string(), "enabled".to_string()),
        ("d".to_string(), "disabled".to_string()),
        ("e".to_string(), "signed".to_string()),
        ("f".to_string(), "unsigned".to_string()),
        ("g".to_string(), "ratio".to_string()),
        ("h".to_string(), "nothing".to_string()),
        ("i".to_string(), "tags".to_string()),
        ("j".to_string(), "nested".to_string()),
    ]);
    let stored_record = DocumentValue::from(json!({
        "_": "record-1",
        "a": "Bob",
        "c": true,
        "d": false,
        "e": -42,
        "f": 42_u64,
        "g": 1.5,
        "h": null,
        "i": ["alpha", 2, true],
        "j": {"inner": "value"}
    }));

    let encoded = BsonBinaryFormat::serialize_native_record(&stored_record, &field_name_map)
        .expect("native record should serialize");
    assert_eq!(encoded[4], 2);

    let decoded = BsonBinaryFormat::deserialize_record_with_map(&encoded, Some(&field_name_map))
        .expect("native record should deserialize")
        .expect("native record should be live");

    assert_eq!(decoded, stored_record);
    assert!(decoded.get("b").is_none(), "missing fields stay absent");
}

#[test]
fn us_134_native_record_presence_bitmap_uses_lsb_field_order() {
    let field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "name".to_string()),
        ("b".to_string(), "age".to_string()),
        ("c".to_string(), "weight".to_string()),
    ]);
    let stored_record = DocumentValue::from(json!({
        "_": "record-1",
        "b": 56
    }));

    let encoded = BsonBinaryFormat::serialize_native_record(&stored_record, &field_name_map)
        .expect("native record should serialize");

    assert_eq!(
        encoded[16], 4,
        "field_count_at_write should be encoded as a single-byte varint"
    );
    assert_eq!(
        encoded[17], 0b0000_0101,
        "presence bitmap should mark field ordinals 0 and 2"
    );
}

#[test]
fn us_134_native_record_decodes_after_field_map_growth() {
    let original_field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "name".to_string()),
        ("b".to_string(), "age".to_string()),
    ]);
    let grown_field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "name".to_string()),
        ("b".to_string(), "age".to_string()),
        ("A".to_string(), "new_after_lowercase_tokens".to_string()),
    ]);
    let stored_record = DocumentValue::from(json!({
        "_": "record-1",
        "a": "Bob",
        "b": 56
    }));

    let encoded =
        BsonBinaryFormat::serialize_native_record(&stored_record, &original_field_name_map)
            .expect("native record should serialize");
    let decoded =
        BsonBinaryFormat::deserialize_record_with_map(&encoded, Some(&grown_field_name_map))
            .expect("native record should deserialize with grown map")
            .expect("native record should be live");

    assert_eq!(decoded, stored_record);
}

#[test]
fn us_134_native_record_requires_field_map_and_bson_still_reads_with_map() {
    let field_name_map = BTreeMap::from([("_".to_string(), "_id".to_string())]);
    let native = BsonBinaryFormat::serialize_native_record(
        &DocumentValue::from(json!({"_": "record-1"})),
        &field_name_map,
    )
    .expect("native record should serialize");
    let err = BsonBinaryFormat::deserialize_record_with_map(&native, None)
        .expect_err("native records need a field map");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    let bson_record = DocumentValue::from(json!({"_": "record-1"}));
    let bson = BsonBinaryFormat::serialize_record(&bson_record).expect("bson should serialize");
    let decoded = BsonBinaryFormat::deserialize_record_with_map(&bson, Some(&field_name_map))
        .expect("bson should deserialize with ignored map");
    assert_eq!(decoded, Some(bson_record));
}

#[test]
fn issue_19_native_v2_record_encodes_binary_contiguously_with_subtypes_and_preserves_types() {
    let field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "empty_bin".to_string()),
        ("b".to_string(), "raw_bytes".to_string()),
        ("c".to_string(), "uuid_bin".to_string()),
        ("d".to_string(), "custom_bin".to_string()),
        ("e".to_string(), "int_array".to_string()),
        ("f".to_string(), "nested".to_string()),
        ("g".to_string(), "unsigned_max".to_string()),
    ]);

    let raw_payload: Vec<u8> = (0u8..=255u8).collect();
    let custom_payload = vec![0xDE, 0xAD, 0x00, 0xBE, 0xEF, 0x80, 0xFF];
    let mut nested = DocumentMap::new();
    nested.insert(
        "chunks".to_string(),
        DocumentValue::Array(vec![
            DocumentValue::binary(vec![0x00, 0xFF]),
            DocumentValue::binary_with_subtype(BinarySubtype::Md5, vec![0x42; 16]),
        ]),
    );

    let mut stored = DocumentMap::new();
    stored.insert("_".to_string(), DocumentValue::String("res-1".to_string()));
    stored.insert("a".to_string(), DocumentValue::binary(Vec::new()));
    stored.insert("b".to_string(), DocumentValue::binary(raw_payload.clone()));
    stored.insert(
        "c".to_string(),
        DocumentValue::binary_with_subtype(BinarySubtype::Uuid, vec![0x11; 16]),
    );
    stored.insert(
        "d".to_string(),
        DocumentValue::binary_with_subtype(BinarySubtype::UserDefined(0x80), custom_payload.clone()),
    );
    stored.insert(
        "e".to_string(),
        DocumentValue::Array(vec![
            DocumentValue::Int64(0xDE),
            DocumentValue::Int64(0xAD),
            DocumentValue::Int64(0x00),
        ]),
    );
    stored.insert("f".to_string(), DocumentValue::Object(nested));
    stored.insert("g".to_string(), DocumentValue::UInt64(u64::MAX));
    let stored_record = DocumentValue::Object(stored);

    let encoded = BsonBinaryFormat::serialize_native_record(&stored_record, &field_name_map)
        .expect("native record with binary should serialize");
    assert_eq!(encoded[4], 2);

    let mut expected_custom_segment = vec![0x0B, 0x80, custom_payload.len() as u8];
    expected_custom_segment.extend_from_slice(&custom_payload);
    assert!(
        encoded
            .windows(expected_custom_segment.len())
            .any(|window| window == expected_custom_segment.as_slice()),
        "WRDB v2 frame must store binary subtype, varint length, and contiguous raw bytes"
    );
    assert!(
        encoded
            .windows(raw_payload.len())
            .any(|window| window == raw_payload.as_slice()),
        "WRDB v2 frame must store all 256 raw bytes contiguously without Base64 or per-byte tags"
    );

    let decoded = BsonBinaryFormat::deserialize_record_with_map(&encoded, Some(&field_name_map))
        .expect("native record with binary should deserialize")
        .expect("record should be live");
    assert_eq!(decoded, stored_record);
    assert!(decoded["b"].is_binary());
    assert!(decoded["e"].is_array());
    assert_ne!(decoded["d"], decoded["e"]);
    assert_eq!(decoded["g"], DocumentValue::UInt64(u64::MAX));
}

#[test]
fn issue_19_truncated_native_binary_record_frame_is_rejected_safely() {
    let field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "blob".to_string()),
    ]);
    let mut stored = DocumentMap::new();
    stored.insert("_".to_string(), DocumentValue::String("res-trunc".to_string()));
    stored.insert("a".to_string(), DocumentValue::binary(vec![0xAA; 64]));
    let encoded = BsonBinaryFormat::serialize_native_record(
        &DocumentValue::Object(stored),
        &field_name_map,
    )
    .expect("serialize");

    let mut truncated = encoded[..encoded.len() - 10].to_vec();
    let new_payload_len = (truncated.len() - BsonBinaryFormat::frame_header_len()) as u32;
    let new_slot_len = truncated.len() as u32;
    truncated[8..12].copy_from_slice(&new_payload_len.to_be_bytes());
    truncated[12..16].copy_from_slice(&new_slot_len.to_be_bytes());

    let err = BsonBinaryFormat::deserialize_record_with_map(&truncated, Some(&field_name_map))
        .expect_err("truncated binary payload must fail safely");
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[test]
fn issue_19_v1_bson_records_preserve_binary_and_coexist_with_v2_records() {
    let field_name_map = BTreeMap::from([
        ("_".to_string(), "_id".to_string()),
        ("a".to_string(), "payload".to_string()),
    ]);
    let mut v1_map = DocumentMap::new();
    v1_map.insert("_".to_string(), DocumentValue::String("v1-rec".to_string()));
    v1_map.insert(
        "a".to_string(),
        DocumentValue::Binary(Binary {
            subtype: BinarySubtype::UserDefined(0x81),
            bytes: vec![0x00, 0xFF, 0x10, 0x20],
        }),
    );
    let v1_record = DocumentValue::Object(v1_map);
    let v1_encoded = BsonBinaryFormat::serialize_record(&v1_record).expect("v1 serialize");
    assert_eq!(v1_encoded[4], 1);

    let v1_decoded = BsonBinaryFormat::deserialize_record_with_map(&v1_encoded, Some(&field_name_map))
        .expect("v1 decode")
        .expect("v1 live");
    assert_eq!(v1_decoded, v1_record);
    assert_eq!(
        v1_decoded["a"].as_binary().expect("v1 binary").subtype,
        BinarySubtype::UserDefined(0x81)
    );

    let legacy_v2 = DocumentValue::from(json!({"_": "v2-legacy", "a": "plain-text"}));
    let legacy_v2_encoded =
        BsonBinaryFormat::serialize_native_record(&legacy_v2, &field_name_map)
            .expect("legacy v2 serialize");
    let legacy_v2_decoded =
        BsonBinaryFormat::deserialize_record_with_map(&legacy_v2_encoded, Some(&field_name_map))
            .expect("legacy v2 decode")
            .expect("legacy v2 live");
    assert_eq!(legacy_v2_decoded, legacy_v2);
}
