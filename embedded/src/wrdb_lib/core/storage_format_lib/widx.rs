use super::varint::{read_varint, write_varint};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};

const WIDX_FRAME_MAGIC: [u8; 4] = *b"WIDX";
const WIDX_LEGACY_FRAME_VERSION: u8 = 1;
const WIDX_FRAME_VERSION: u8 = 2;
const WIDX_FLAG_TOMBSTONE: u8 = 0b0000_0001;
const WIDX_FRAME_HEADER_LEN: usize = 16;

pub struct NativeBinaryIndexFormat;

impl NativeBinaryIndexFormat {
    pub fn frame_header_len() -> usize {
        WIDX_FRAME_HEADER_LEN
    }

    pub fn is_binary_frame(bytes: &[u8]) -> bool {
        bytes.len() >= WIDX_FRAME_HEADER_LEN && bytes[..4] == WIDX_FRAME_MAGIC
    }

    pub fn is_tombstone(bytes: &[u8]) -> bool {
        if bytes.len() >= WIDX_FRAME_HEADER_LEN && bytes[..4] == WIDX_FRAME_MAGIC {
            let version = bytes[4];
            if matches!(version, WIDX_LEGACY_FRAME_VERSION | WIDX_FRAME_VERSION) {
                let flags = bytes[5];
                return flags & WIDX_FLAG_TOMBSTONE != 0;
            }
        }
        false
    }

    pub fn parse_slot_size(bytes: &[u8]) -> std::io::Result<Option<usize>> {
        if !Self::is_binary_frame(bytes) {
            return Ok(None);
        }

        let version = bytes[4];
        if !matches!(version, WIDX_LEGACY_FRAME_VERSION | WIDX_FRAME_VERSION) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Unsupported WIDX version",
            ));
        }

        let slot_len = u32::from_be_bytes(
            bytes[12..16]
                .try_into()
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Invalid WIDX slot size"))?,
        ) as usize;

        Ok(Some(slot_len))
    }

    pub fn with_slot_size(encoded: &[u8], slot_size: usize) -> std::io::Result<Vec<u8>> {
        if !Self::is_binary_frame(encoded) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Cannot rewrite slot size for non-WIDX frame",
            ));
        }
        if slot_size < encoded.len() || slot_size > u32::MAX as usize {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Invalid slot size for WIDX frame",
            ));
        }

        let mut rewritten = encoded.to_vec();
        rewritten[12..16].copy_from_slice(&(slot_size as u32).to_be_bytes());
        Ok(rewritten)
    }

    pub fn tombstone_frame(slot_size: usize) -> std::io::Result<Vec<u8>> {
        if slot_size < WIDX_FRAME_HEADER_LEN || slot_size > u32::MAX as usize {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Invalid tombstone slot size",
            ));
        }

        let mut encoded = Vec::with_capacity(WIDX_FRAME_HEADER_LEN);
        encoded.extend_from_slice(&WIDX_FRAME_MAGIC);
        encoded.push(WIDX_FRAME_VERSION);
        encoded.push(WIDX_FLAG_TOMBSTONE);
        encoded.extend_from_slice(&0u16.to_be_bytes());
        encoded.extend_from_slice(&0u32.to_be_bytes());
        encoded.extend_from_slice(&(slot_size as u32).to_be_bytes());
        Ok(encoded)
    }

    pub fn serialize_index_entry(
        value: &Value,
        field_name_map: &BTreeMap<String, String>,
    ) -> std::io::Result<Vec<u8>> {
        let obj = value
            .as_object()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Index entry must be an object"))?;

        let field_token = obj.get("f").and_then(|v| v.as_str()).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Index entry missing field token 'f'",
            )
        })?;

        let key = obj
            .get("k")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Index entry missing key 'k'"))?;

        let offset_val = obj
            .get("o")
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Index entry missing offset 'o'"))?;

        let is_secondary = offset_val.is_array();
        let has_block_meta = obj.get("l").is_some()
            && obj.get("c").is_some()
            && obj.get("x").is_some()
            && obj.get("s").is_some();

        let field_token = field_name_map
            .get_key_value(field_token)
            .or_else(|| field_name_map.iter().find(|(_, name)| *name == field_token))
            .map(|(token, _)| token)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("Field token/name '{field_token}' not registered in metadata"),
                )
            })?;

        let mut entry_header: u8 = 0;
        if is_secondary {
            entry_header |= 0b0000_0001;
        }
        if has_block_meta {
            entry_header |= 0b0000_0010;
        }

        let key_bytes = key.as_bytes();
        let key_len = key_bytes.len();
        let mut key_len_bytes = Vec::new();
        if key_len < 256 {
            key_len_bytes.push(key_len as u8);
        } else if key_len <= u16::MAX as usize {
            entry_header |= 0b0000_1000;
            key_len_bytes.extend_from_slice(&(key_len as u16).to_be_bytes());
        } else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Key length exceeds u16::MAX",
            ));
        }

        let mut payload = Vec::new();
        payload.push(entry_header);
        write_varint(field_token.len() as u64, &mut payload);
        payload.extend_from_slice(field_token.as_bytes());
        payload.extend_from_slice(&key_len_bytes);
        payload.extend_from_slice(key_bytes);

        if !is_secondary {
            let offset = offset_val.as_u64().ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "Primary index offset must be integer",
                )
            })?;
            write_varint(offset, &mut payload);
        } else {
            let offset_arr = offset_val.as_array().unwrap();
            write_varint(offset_arr.len() as u64, &mut payload);

            let mut offsets = Vec::new();
            for item in offset_arr {
                let off = item.as_u64().ok_or_else(|| {
                    Error::new(ErrorKind::InvalidInput, "Secondary offset must be integer")
                })?;
                offsets.push(off);
            }
            offsets.sort_unstable();

            let mut last = 0u64;
            for &offset in &offsets {
                let delta = offset - last;
                write_varint(delta, &mut payload);
                last = offset;
            }
        }

        if has_block_meta {
            let len = obj.get("l").and_then(|v| v.as_u64()).ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, "Block length missing or invalid")
            })?;
            let size_class = obj.get("c").and_then(|v| v.as_u64()).ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "Block size class missing or invalid",
                )
            })?;
            let crc = obj.get("x").and_then(|v| v.as_u64()).ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, "Block CRC missing or invalid")
            })?;
            let status = obj.get("s").and_then(|v| v.as_u64()).ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, "Block status missing or invalid")
            })?;

            write_varint(len, &mut payload);
            write_varint(size_class, &mut payload);
            payload.extend_from_slice(&(crc as u32).to_be_bytes());
            payload.push(status as u8);
        }

        let frame_len = WIDX_FRAME_HEADER_LEN
            .checked_add(payload.len())
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "WIDX frame length overflow"))?;
        if frame_len > u32::MAX as usize {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "WIDX payload exceeds maximum supported size",
            ));
        }

        let mut encoded = Vec::with_capacity(frame_len);
        encoded.extend_from_slice(&WIDX_FRAME_MAGIC);
        encoded.push(WIDX_FRAME_VERSION);
        encoded.push(0);
        encoded.extend_from_slice(&0u16.to_be_bytes());
        encoded.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        encoded.extend_from_slice(&(frame_len as u32).to_be_bytes());
        encoded.extend_from_slice(&payload);
        Ok(encoded)
    }

    pub fn deserialize_index_entry(
        bytes: &[u8],
        field_name_map: &BTreeMap<String, String>,
    ) -> std::io::Result<Option<Value>> {
        Self::deserialize_index_entry_with_primary_token(bytes, field_name_map, None)
    }

    pub(crate) fn is_legacy_index_entry(bytes: &[u8]) -> bool {
        Self::is_binary_frame(bytes) && bytes[4] == WIDX_LEGACY_FRAME_VERSION
    }

    pub(crate) fn deserialize_index_entry_with_primary_token(
        bytes: &[u8],
        field_name_map: &BTreeMap<String, String>,
        primary_token: Option<&str>,
    ) -> std::io::Result<Option<Value>> {
        if bytes.is_empty() {
            return Ok(None);
        }

        if !Self::is_binary_frame(bytes) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Invalid WIDX magic bytes",
            ));
        }

        let version = bytes[4];
        if !matches!(version, WIDX_LEGACY_FRAME_VERSION | WIDX_FRAME_VERSION) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Unsupported WIDX version",
            ));
        }

        let flags = bytes[5];
        if flags & WIDX_FLAG_TOMBSTONE != 0 {
            return Ok(None);
        }

        let payload_len = u32::from_be_bytes(
            bytes[8..12]
                .try_into()
                .map_err(|_| Error::new(ErrorKind::InvalidData, "Invalid WIDX payload len"))?,
        ) as usize;

        let frame_len = WIDX_FRAME_HEADER_LEN + payload_len;
        if frame_len > bytes.len() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "WIDX frame bounds overflow",
            ));
        }

        let payload = &bytes[WIDX_FRAME_HEADER_LEN..frame_len];
        let mut cursor = 0usize;

        if payload.is_empty() {
            return Err(Error::new(ErrorKind::InvalidData, "Empty WIDX payload"));
        }

        let entry_header = payload[cursor];
        cursor += 1;

        let is_secondary = (entry_header & 0b0000_0001) != 0;
        let has_block_meta = (entry_header & 0b0000_0010) != 0;
        let key_encoding = (entry_header & 0b0000_1000) != 0;

        let field_token = if version == WIDX_LEGACY_FRAME_VERSION {
            let has_field_id_extra = (entry_header & 0b0000_0100) != 0;
            let field_id = if !has_field_id_extra {
                ((entry_header >> 4) & 0x0F) as usize
            } else {
                let is_u16 = (entry_header & 0b0001_0000) != 0;
                if !is_u16 {
                    if cursor >= payload.len() {
                        return Err(Error::new(
                            ErrorKind::UnexpectedEof,
                            "EOF reading field ID byte",
                        ));
                    }
                    let id = payload[cursor] as usize;
                    cursor += 1;
                    id
                } else {
                    if cursor + 2 > payload.len() {
                        return Err(Error::new(
                            ErrorKind::UnexpectedEof,
                            "EOF reading field ID word",
                        ));
                    }
                    let id = u16::from_be_bytes(payload[cursor..cursor + 2].try_into().unwrap())
                        as usize;
                    cursor += 2;
                    id
                }
            };

            let token = field_name_map.keys().nth(field_id).ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!("Field ID {field_id} out of range in metadata"),
                )
            })?;
            if let Some(primary_token) = primary_token.filter(|_| !is_secondary && has_block_meta) {
                if !field_name_map.contains_key(primary_token) || token.as_str() > primary_token {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Invalid legacy primary field ID",
                    ));
                }
                primary_token
            } else {
                token
            }
        } else {
            let length = read_varint(payload, &mut cursor)? as usize;
            let token_bytes = payload[cursor..]
                .get(..length)
                .ok_or_else(|| Error::new(ErrorKind::UnexpectedEof, "EOF reading field token"))?;
            cursor += length;
            let token = std::str::from_utf8(token_bytes)
                .map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
            if !field_name_map.contains_key(token) {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("Field token '{token}' not registered in metadata"),
                ));
            }
            token
        };

        let key_len = if !key_encoding {
            if cursor >= payload.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF reading key length",
                ));
            }
            let len = payload[cursor] as usize;
            cursor += 1;
            len
        } else {
            if cursor + 2 > payload.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF reading key length u16",
                ));
            }
            let len = u16::from_be_bytes(payload[cursor..cursor + 2].try_into().unwrap()) as usize;
            cursor += 2;
            len
        };

        if cursor + key_len > payload.len() {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "EOF reading key string",
            ));
        }
        let key = std::str::from_utf8(&payload[cursor..cursor + key_len])
            .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))?;
        cursor += key_len;

        let offset_value = if !is_secondary {
            let offset = read_varint(payload, &mut cursor)?;
            Value::from(offset)
        } else {
            let count = read_varint(payload, &mut cursor)? as usize;
            let mut offsets = Vec::with_capacity(count);
            let mut last = 0u64;
            for _ in 0..count {
                let delta = read_varint(payload, &mut cursor)?;
                let val = last + delta;
                offsets.push(Value::from(val));
                last = val;
            }
            Value::Array(offsets)
        };

        let mut obj = serde_json::Map::new();
        obj.insert("f".to_string(), Value::String(field_token.to_string()));
        obj.insert("k".to_string(), Value::String(key.to_string()));
        obj.insert("o".to_string(), offset_value);

        if has_block_meta {
            let len = read_varint(payload, &mut cursor)?;
            let size_class = read_varint(payload, &mut cursor)?;
            if cursor + 4 > payload.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF reading block CRC",
                ));
            }
            let crc = u32::from_be_bytes(payload[cursor..cursor + 4].try_into().unwrap());
            cursor += 4;
            if cursor >= payload.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF reading block status",
                ));
            }
            let status = payload[cursor];

            obj.insert("l".to_string(), Value::from(len));
            obj.insert("c".to_string(), Value::from(size_class));
            obj.insert("x".to_string(), Value::from(crc));
            obj.insert("s".to_string(), Value::from(status));
        }

        Ok(Some(Value::Object(obj)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_primary_field_position_can_precede_its_current_position() {
        let fields = BTreeMap::from([
            ("A".to_string(), "probeC".to_string()),
            ("_".to_string(), "_id".to_string()),
        ]);
        let payload = [0b10, 3, b'o', b'n', b'e', 0, 20, 32, 0, 0, 0, 0, 1];
        let frame_len = (WIDX_FRAME_HEADER_LEN + payload.len()) as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&WIDX_FRAME_MAGIC);
        frame.extend_from_slice(&[WIDX_LEGACY_FRAME_VERSION, 0, 0, 0]);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&frame_len.to_be_bytes());
        frame.extend_from_slice(&payload);

        let entry = NativeBinaryIndexFormat::deserialize_index_entry_with_primary_token(
            &frame,
            &fields,
            Some("_"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(entry["f"], "_");
        assert_eq!(entry["k"], "one");
        assert_eq!(entry["o"], 0);
    }

    #[test]
    fn widx_frame_roundtrip_serialize_and_deserialize() {
        let mut field_name_map = BTreeMap::new();
        field_name_map.insert("_".to_string(), "_id".to_string());
        field_name_map.insert("a".to_string(), "age".to_string());

        let val = json!({
            "f": "a",
            "k": "Bob",
            "o": 123456u64,
            "l": 200u64,
            "c": 256u64,
            "x": 9999u64,
            "s": 1u64
        });

        let encoded = NativeBinaryIndexFormat::serialize_index_entry(&val, &field_name_map)
            .expect("serialize");
        assert!(NativeBinaryIndexFormat::is_binary_frame(&encoded));
        let decoded = NativeBinaryIndexFormat::deserialize_index_entry(&encoded, &field_name_map)
            .expect("deserialize")
            .unwrap();
        assert_eq!(decoded["f"], "a");
        assert_eq!(decoded["k"], "Bob");
        assert_eq!(decoded["o"], 123456u64);
        assert_eq!(decoded["l"], 200u64);
        assert_eq!(decoded["c"], 256u64);
        assert_eq!(decoded["x"], 9999u64);
        assert_eq!(decoded["s"], 1u64);
    }
}
