use super::varint::{read_varint, write_varint};
use serde_json::Value;
use std::io::{Error, ErrorKind};

pub use wardrobe_client::{Binary, BinarySubtype, DocumentMap, DocumentValue};

const TAG_NULL: u8 = 0x00;
const TAG_BOOL_FALSE: u8 = 0x01;
const TAG_BOOL_TRUE: u8 = 0x02;
const TAG_INT64: u8 = 0x03;
const TAG_UINT64: u8 = 0x04;
const TAG_DOUBLE: u8 = 0x05;
const TAG_STRING: u8 = 0x06;
const TAG_LEGACY_JSON_ARRAY: u8 = 0x07;
const TAG_LEGACY_JSON_OBJECT: u8 = 0x08;
const TAG_NATIVE_ARRAY: u8 = 0x09;
const TAG_NATIVE_OBJECT: u8 = 0x0A;
const TAG_BINARY: u8 = 0x0B;


pub(crate) fn serialize_native_value(
    val: &DocumentValue,
    bytes: &mut Vec<u8>,
) -> std::io::Result<()> {
    match val {
        DocumentValue::Null => {
            bytes.push(TAG_NULL);
        }
        DocumentValue::Bool(b) => {
            if *b {
                bytes.push(TAG_BOOL_TRUE);
            } else {
                bytes.push(TAG_BOOL_FALSE);
            }
        }
        DocumentValue::Int64(i) => {
            bytes.push(TAG_INT64);
            bytes.extend_from_slice(&i.to_le_bytes());
        }
        DocumentValue::UInt64(u) => {
            bytes.push(TAG_UINT64);
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        DocumentValue::Double(f) => {
            if !f.is_finite() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Non-finite floating-point value is not supported",
                ));
            }
            bytes.push(TAG_DOUBLE);
            bytes.extend_from_slice(&f.to_le_bytes());
        }
        DocumentValue::String(s) => {
            bytes.push(TAG_STRING);
            let s_bytes = s.as_bytes();
            write_varint(s_bytes.len() as u64, bytes);
            bytes.extend_from_slice(s_bytes);
        }
        DocumentValue::Binary(binary) => {
            bytes.push(TAG_BINARY);
            bytes.push(u8::from(binary.subtype));
            write_varint(binary.bytes.len() as u64, bytes);
            bytes.extend_from_slice(&binary.bytes);
        }
        DocumentValue::Array(arr) => {
            bytes.push(TAG_NATIVE_ARRAY);
            write_varint(arr.len() as u64, bytes);
            for value in arr {
                serialize_native_value(value, bytes)?;
            }
        }
        DocumentValue::Object(map) => {
            bytes.push(TAG_NATIVE_OBJECT);
            write_varint(map.len() as u64, bytes);
            for (key, value) in map {
                write_varint(key.len() as u64, bytes);
                bytes.extend_from_slice(key.as_bytes());
                serialize_native_value(value, bytes)?;
            }
        }
    }
    Ok(())
}

fn read_checked_length(bytes: &[u8], offset: &mut usize, label: &str) -> std::io::Result<usize> {
    let raw_len = read_varint(bytes, offset)?;
    let len = usize::try_from(raw_len)
        .map_err(|_| Error::new(ErrorKind::InvalidData, format!("{label} length overflow")))?;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, format!("{label} length overflow")))?;
    if end > bytes.len() {
        return Err(Error::new(
            ErrorKind::UnexpectedEof,
            format!("EOF reading {label}"),
        ));
    }
    Ok(len)
}

pub(crate) fn deserialize_native_value(
    bytes: &[u8],
    offset: &mut usize,
) -> std::io::Result<DocumentValue> {
    if *offset >= bytes.len() {
        return Err(Error::new(
            ErrorKind::UnexpectedEof,
            "EOF reading value type",
        ));
    }
    let type_byte = bytes[*offset];
    *offset += 1;

    match type_byte {
        TAG_NULL => Ok(DocumentValue::Null),
        TAG_BOOL_FALSE => Ok(DocumentValue::Bool(false)),
        TAG_BOOL_TRUE => Ok(DocumentValue::Bool(true)),
        TAG_INT64 => {
            let end = offset
                .checked_add(8)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "i64 offset overflow"))?;
            if end > bytes.len() {
                return Err(Error::new(ErrorKind::UnexpectedEof, "EOF reading i64"));
            }
            let raw: [u8; 8] = bytes[*offset..end]
                .try_into()
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Invalid i64 byte slice"))?;
            *offset = end;
            Ok(DocumentValue::Int64(i64::from_le_bytes(raw)))
        }
        TAG_UINT64 => {
            let end = offset
                .checked_add(8)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "u64 offset overflow"))?;
            if end > bytes.len() {
                return Err(Error::new(ErrorKind::UnexpectedEof, "EOF reading u64"));
            }
            let raw: [u8; 8] = bytes[*offset..end]
                .try_into()
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Invalid u64 byte slice"))?;
            *offset = end;
            Ok(DocumentValue::UInt64(u64::from_le_bytes(raw)))
        }
        TAG_DOUBLE => {
            let end = offset
                .checked_add(8)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "f64 offset overflow"))?;
            if end > bytes.len() {
                return Err(Error::new(ErrorKind::UnexpectedEof, "EOF reading f64"));
            }
            let raw: [u8; 8] = bytes[*offset..end]
                .try_into()
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Invalid f64 byte slice"))?;
            *offset = end;
            let value = f64::from_le_bytes(raw);
            if value.is_finite() {
                Ok(DocumentValue::Double(value))
            } else {
                Err(Error::new(ErrorKind::InvalidData, "Invalid f64 number"))
            }
        }
        TAG_STRING => {
            let len = read_checked_length(bytes, offset, "string")?;
            let s = std::str::from_utf8(&bytes[*offset..*offset + len])
                .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))?;
            *offset += len;
            Ok(DocumentValue::String(s.to_string()))
        }
        TAG_LEGACY_JSON_ARRAY => {
            let len = read_checked_length(bytes, offset, "array")?;
            let arr: Vec<Value> = serde_json::from_slice(&bytes[*offset..*offset + len])
                .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))?;
            *offset += len;
            let mut values = Vec::with_capacity(arr.len());
            for item in arr {
                values.push(DocumentValue::from_json_value(item)?);
            }
            Ok(DocumentValue::Array(values))
        }
        TAG_LEGACY_JSON_OBJECT => {
            let len = read_checked_length(bytes, offset, "object")?;
            let obj: serde_json::Map<String, Value> =
                serde_json::from_slice(&bytes[*offset..*offset + len])
                    .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))?;
            *offset += len;
            let mut map = DocumentMap::new();
            for (key, item) in obj {
                map.insert(key, DocumentValue::from_json_value(item)?);
            }
            Ok(DocumentValue::Object(map))
        }
        TAG_NATIVE_ARRAY => {
            let count = usize::try_from(read_varint(bytes, offset)?)
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Array length overflow"))?;
            let mut values = Vec::with_capacity(count.min(bytes.len().saturating_sub(*offset)));
            for _ in 0..count {
                values.push(deserialize_native_value(bytes, offset)?);
            }
            Ok(DocumentValue::Array(values))
        }
        TAG_NATIVE_OBJECT => {
            let count = usize::try_from(read_varint(bytes, offset)?)
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Object length overflow"))?;
            let mut map = DocumentMap::new();
            for _ in 0..count {
                let key_len = read_checked_length(bytes, offset, "object key")?;
                let key = std::str::from_utf8(&bytes[*offset..*offset + key_len])
                    .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))?;
                *offset += key_len;
                let value = deserialize_native_value(bytes, offset)?;
                map.insert(key.to_string(), value);
            }
            Ok(DocumentValue::Object(map))
        }
        TAG_BINARY => {
            if *offset >= bytes.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF reading binary subtype",
                ));
            }
            let subtype_byte = bytes[*offset];
            *offset += 1;
            let len = read_checked_length(bytes, offset, "binary payload")?;
            let payload = bytes[*offset..*offset + len].to_vec();
            *offset += len;
            Ok(DocumentValue::Binary(Binary {
                subtype: BinarySubtype::from(subtype_byte),
                bytes: payload,
            }))
        }
        _ => Err(Error::new(
            ErrorKind::InvalidData,
            format!("Unknown value type byte: 0x{:02X}", type_byte),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::Bson;
    use serde_json::json;

    #[test]
    fn native_nested_values_round_trip_without_json_blobs() {
        let value = DocumentValue::from(json!({
            "attributes": {
                "strength": 18,
                "proficiencies": ["athletics", {"name": "arcana"}]
            }
        }));
        let mut bytes = Vec::new();

        serialize_native_value(&value, &mut bytes).expect("nested value should serialize");

        assert_eq!(bytes.first(), Some(&0x0A));
        let mut offset = 0;
        let decoded =
            deserialize_native_value(&bytes, &mut offset).expect("nested value should deserialize");
        assert_eq!(decoded, value);
        assert_eq!(offset, bytes.len());
    }

    #[test]
    fn version_two_json_encoded_nested_values_remain_readable() {
        let value = json!({"strength": 18, "tags": ["hero", "mage"]});
        let json_bytes = serde_json::to_vec(value.as_object().expect("object")).expect("json");
        let mut bytes = vec![0x08];
        write_varint(json_bytes.len() as u64, &mut bytes);
        bytes.extend_from_slice(&json_bytes);
        let mut offset = 0;

        let decoded = deserialize_native_value(&bytes, &mut offset)
            .expect("legacy object should deserialize");

        assert_eq!(decoded, value);
        assert_eq!(offset, bytes.len());
    }

    #[test]
    fn version_two_json_encoded_arrays_remain_readable() {
        let value = json!(["hero", {"strength": 18}]);
        let json_bytes = serde_json::to_vec(value.as_array().expect("array")).expect("json");
        let mut bytes = vec![0x07];
        write_varint(json_bytes.len() as u64, &mut bytes);
        bytes.extend_from_slice(&json_bytes);
        let mut offset = 0;

        let decoded =
            deserialize_native_value(&bytes, &mut offset).expect("legacy array should deserialize");

        assert_eq!(decoded, value);
        assert_eq!(offset, bytes.len());
    }

    #[test]
    fn truncated_native_object_key_is_rejected() {
        let mut bytes = vec![0x0A];
        write_varint(1, &mut bytes);
        write_varint(4, &mut bytes);
        bytes.extend_from_slice(b"ab");
        let mut offset = 0;

        let error =
            deserialize_native_value(&bytes, &mut offset).expect_err("truncated key should fail");

        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn malformed_native_values_return_data_errors() {
        let malformed_values = vec![
            Vec::new(),
            vec![0x03],
            vec![0x04],
            vec![0x05],
            vec![0x06, 0x01, 0xff],
            vec![0x07, 0x01, b'['],
            vec![0x08, 0x01, b'{'],
            vec![0x09, 0x01],
            vec![0x0A, 0x01, 0x01, 0xff],
            vec![0x0A, 0x01, 0x01, b'a'],
            vec![0x0B],
            vec![0x0B, 0x00],
            vec![0x0B, 0x00, 0x04, 0x01, 0x02],
            vec![0xff],
        ];

        for bytes in malformed_values {
            let mut offset = 0;
            assert!(deserialize_native_value(&bytes, &mut offset).is_err());
        }

        let mut invalid_float = vec![0x05];
        invalid_float.extend_from_slice(&f64::NAN.to_le_bytes());
        let mut offset = 0;
        assert!(deserialize_native_value(&invalid_float, &mut offset).is_err());

        let mut overflowing_key = vec![0x0A];
        write_varint(1, &mut overflowing_key);
        write_varint(u64::MAX, &mut overflowing_key);
        let mut offset = 0;
        assert_eq!(
            deserialize_native_value(&overflowing_key, &mut offset)
                .expect_err("overflowing object key should fail")
                .kind(),
            ErrorKind::InvalidData
        );

        let mut overflowing_binary = vec![0x0B, 0x00];
        write_varint(u64::MAX, &mut overflowing_binary);
        let mut offset = 0;
        assert_eq!(
            deserialize_native_value(&overflowing_binary, &mut offset)
                .expect_err("overflowing binary length should fail")
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn issue_19_typed_values_preserve_binary_variants_and_distinctness() {
        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let non_utf8 = vec![0x80, 0xFF, 0xFE, 0x00, 0xC3, 0x28];
        let mut root = DocumentMap::new();
        root.insert("empty_bin".to_string(), DocumentValue::binary(Vec::new()));
        root.insert("single_byte".to_string(), DocumentValue::binary(vec![0x7F]));
        root.insert(
            "embedded_zeroes".to_string(),
            DocumentValue::binary(vec![0x00, 0x01, 0x00, 0x02, 0x00]),
        );
        root.insert(
            "all_256".to_string(),
            DocumentValue::binary(all_bytes.clone()),
        );
        root.insert(
            "non_utf8".to_string(),
            DocumentValue::binary(non_utf8.clone()),
        );
        root.insert(
            "uuid_bin".to_string(),
            DocumentValue::binary_with_subtype(BinarySubtype::Uuid, vec![0xAA; 16]),
        );
        root.insert(
            "custom_bin".to_string(),
            DocumentValue::binary_with_subtype(BinarySubtype::UserDefined(0x80), vec![9, 8, 7]),
        );
        root.insert("signed_min".to_string(), DocumentValue::Int64(i64::MIN));
        root.insert("signed_max".to_string(), DocumentValue::Int64(i64::MAX));
        root.insert("unsigned_small".to_string(), DocumentValue::UInt64(42));
        root.insert("unsigned_max".to_string(), DocumentValue::UInt64(u64::MAX));
        root.insert("float_val".to_string(), DocumentValue::Double(3.25));
        root.insert("null_val".to_string(), DocumentValue::Null);
        root.insert("empty_array".to_string(), DocumentValue::Array(Vec::new()));
        root.insert(
            "empty_object".to_string(),
            DocumentValue::Object(DocumentMap::new()),
        );
        root.insert(
            "int_array".to_string(),
            DocumentValue::Array(vec![
                DocumentValue::Int64(1),
                DocumentValue::Int64(2),
                DocumentValue::Int64(3),
            ]),
        );
        root.insert("base64_str".to_string(), DocumentValue::String("AQID".to_string()));
        root.insert(
            "array_with_binary".to_string(),
            DocumentValue::Array(vec![
                DocumentValue::binary(vec![1, 2, 3]),
                DocumentValue::String("AQID".to_string()),
                DocumentValue::Int64(1),
            ]),
        );
        let mut nested = DocumentMap::new();
        nested.insert(
            "blob".to_string(),
            DocumentValue::binary_with_subtype(BinarySubtype::Md5, vec![0x10; 16]),
        );
        root.insert("nested".to_string(), DocumentValue::Object(nested));

        let document = DocumentValue::Object(root);
        let mut encoded = Vec::new();
        serialize_native_value(&document, &mut encoded).expect("native value should serialize");

        let mut offset = 0;
        let decoded =
            deserialize_native_value(&encoded, &mut offset).expect("native value should decode");
        assert_eq!(offset, encoded.len());
        assert_eq!(decoded, document);

        assert_ne!(decoded["empty_bin"], decoded["empty_array"]);
        assert_ne!(decoded["empty_bin"], decoded["empty_object"]);
        assert_ne!(decoded["empty_bin"], decoded["null_val"]);
        assert!(decoded.get("missing_field").is_none());
        assert_ne!(decoded["array_with_binary"][0], decoded["int_array"]);
        assert_ne!(decoded["array_with_binary"][0], decoded["base64_str"]);
        assert_eq!(decoded["all_256"].as_binary().expect("binary").bytes, all_bytes);
        assert_eq!(decoded["non_utf8"].as_binary().expect("binary").bytes, non_utf8);
        assert_eq!(
            decoded["uuid_bin"].as_binary().expect("uuid").subtype,
            BinarySubtype::Uuid
        );
        assert_eq!(
            decoded["custom_bin"].as_binary().expect("custom").subtype,
            BinarySubtype::UserDefined(0x80)
        );
        assert_eq!(decoded["unsigned_max"], DocumentValue::UInt64(u64::MAX));
    }

    #[test]
    fn issue_19_bson_numeric_boundary_preserves_i64_range_and_rejects_u64_overflow() {
        let within_range = DocumentValue::UInt64(i64::MAX as u64);
        assert_eq!(
            within_range.to_bson().expect("i64::MAX should fit in BSON"),
            Bson::Int64(i64::MAX)
        );

        let above_range = DocumentValue::UInt64((i64::MAX as u64) + 1);
        let err = above_range
            .to_bson()
            .expect_err("u64 above i64::MAX must fail explicitly for BSON");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let max_err = DocumentValue::UInt64(u64::MAX)
            .to_bson()
            .expect_err("u64::MAX must fail explicitly for BSON");
        assert_eq!(max_err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn issue_19_extended_json_binary_is_strict_and_never_reinterprets_ordinary_values() {
        let valid_extjson = r#"{"$binary":{"base64":"AAEC/w==","subType":"80"}}"#;
        let parsed: DocumentValue =
            serde_json::from_str(valid_extjson).expect("valid extjson binary should parse");
        assert_eq!(
            parsed,
            DocumentValue::binary_with_subtype(
                BinarySubtype::UserDefined(0x80),
                vec![0x00, 0x01, 0x02, 0xFF]
            )
        );

        let serialized = serde_json::to_value(&parsed).expect("extjson should serialize");
        assert_eq!(
            serialized,
            json!({"$binary": {"base64": "AAEC/w==", "subType": "80"}})
        );

        let ordinary_obj: DocumentValue =
            serde_json::from_str(r#"{"base64":"AQID","subType":"00"}"#)
                .expect("ordinary object should parse");
        assert!(ordinary_obj.is_object());
        assert!(!ordinary_obj.is_binary());

        let ordinary_ints: DocumentValue =
            serde_json::from_str(r#"[1,2,3]"#).expect("integer array should parse");
        assert!(ordinary_ints.is_array());
        assert!(!ordinary_ints.is_binary());

        let ordinary_str: DocumentValue =
            serde_json::from_str(r#""AQID""#).expect("string should parse");
        assert!(ordinary_str.is_string());
        assert!(!ordinary_str.is_binary());

        let malformed_cases = [
            r#"{"$binary":{"base64":"!!!not-base64!!!","subType":"00"}}"#,
            r#"{"$binary":{"base64":"AQID","subType":"ZZ"}}"#,
            r#"{"$binary":{"base64":"AQID","subType":"123"}}"#,
            r#"{"$binary":{"base64":"AQID"}}"#,
            r#"{"$binary":{"base64":"AQID","subType":"00","extra":1}}"#,
            r#"{"$binary":"AQID"}"#,
        ];
        for malformed in malformed_cases {
            assert!(
                serde_json::from_str::<DocumentValue>(malformed).is_err(),
                "malformed extjson should be rejected: {malformed}"
            );
        }
    }
}
