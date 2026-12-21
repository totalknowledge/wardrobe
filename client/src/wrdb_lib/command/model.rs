use bson::{Bson, Document, Document as BsonDocument};
use serde::de::{DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Cursor, Error, ErrorKind, Result};
use std::marker::PhantomData;
use std::ops::Index;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadEncoding {
    Bson,
    Json,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NormalizedPayload {
    Bson(BsonDocument),
    Json(Value),
}

fn try_decode_bson_document(bytes: &[u8]) -> Option<BsonDocument> {
    if bytes.len() < 5 {
        return None;
    }
    let declared_len = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if declared_len < 5 || declared_len as usize != bytes.len() {
        return None;
    }
    if bytes[bytes.len() - 1] != 0x00 {
        return None;
    }
    let mut cursor = Cursor::new(bytes);
    match BsonDocument::from_reader(&mut cursor) {
        Ok(document) if cursor.position() as usize == bytes.len() => Some(document),
        _ => None,
    }
}

fn strip_utf8_bom_and_whitespace(bytes: &[u8]) -> &[u8] {
    let without_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let start = without_bom
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(without_bom.len());
    &without_bom[start..]
}

fn starts_with_allowed_json_token(first: u8, allow_scalars: bool) -> bool {
    match first {
        b'{' | b'[' => true,
        b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => allow_scalars,
        _ => false,
    }
}

fn normalize_bytes(bytes: &[u8], allow_scalars: bool) -> Result<NormalizedPayload> {
    if let Some(document) = try_decode_bson_document(bytes) {
        return Ok(NormalizedPayload::Bson(document));
    }

    let trimmed = strip_utf8_bom_and_whitespace(bytes);
    let Some(&first) = trimmed.first() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid BSON or JSON payload: input is empty",
        ));
    };

    if !starts_with_allowed_json_token(first, allow_scalars) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid BSON or JSON payload: expected a BSON document or UTF-8 JSON",
        ));
    }

    let text = std::str::from_utf8(trimmed).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid BSON or JSON payload: invalid UTF-8: {error}"),
        )
    })?;

    let value = serde_json::from_str::<Value>(text).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid BSON or JSON payload: {error}"),
        )
    })?;

    Ok(NormalizedPayload::Json(value))
}

pub fn normalize_payload_bytes(bytes: &[u8]) -> Result<NormalizedPayload> {
    normalize_bytes(bytes, false)
}

pub fn normalize_filter_bytes(bytes: &[u8]) -> Result<NormalizedPayload> {
    normalize_bytes(bytes, true)
}

pub fn detect_payload_encoding(bytes: &[u8]) -> Result<PayloadEncoding> {
    match normalize_filter_bytes(bytes)? {
        NormalizedPayload::Bson(_) => Ok(PayloadEncoding::Bson),
        NormalizedPayload::Json(_) => Ok(PayloadEncoding::Json),
    }
}

pub fn parse_json_str(json: &str, allow_scalars: bool) -> Result<Value> {
    let trimmed = strip_utf8_bom_and_whitespace(json.as_bytes());
    let Some(&first) = trimmed.first() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid JSON payload: input is empty",
        ));
    };
    if !starts_with_allowed_json_token(first, allow_scalars) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid JSON payload: expected JSON object or array",
        ));
    }
    let text = std::str::from_utf8(trimmed).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid JSON payload: {error}"),
        )
    })?;
    serde_json::from_str::<Value>(text).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid JSON payload: {error}"),
        )
    })
}

pub fn normalized_payload_to_json_value(normalized: NormalizedPayload) -> Result<Value> {
    match normalized {
        NormalizedPayload::Bson(document) => Ok(Bson::Document(document).into_relaxed_extjson()),
        NormalizedPayload::Json(value) => Ok(value),
    }
}

pub fn starts_with_json_container(raw: &str) -> bool {
    matches!(
        strip_utf8_bom_and_whitespace(raw.as_bytes()).first().copied(),
        Some(b'{' | b'[')
    )
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    #[default]
    ReadWrite,
}

impl AccessMode {
    pub const fn permits(self, required: Self) -> bool {
        match (self, required) {
            (Self::ReadOnly, Self::ReadOnly)
            | (Self::ReadWrite, Self::ReadOnly | Self::ReadWrite) => true,
            (Self::ReadOnly, Self::ReadWrite) => false,
        }
    }
}

impl std::str::FromStr for AccessMode {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "read_only" => Ok(Self::ReadOnly),
            "read_write" => Ok(Self::ReadWrite),
            _ => Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid Wardrobe access mode; expected read_only or read_write",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandAccess {
    operation: &'static str,
    required_mode: AccessMode,
}

impl CommandAccess {
    pub const READ: Self = Self::new("read", AccessMode::ReadOnly);
    pub const INSPECT: Self = Self::new("inspect", AccessMode::ReadOnly);
    pub const COUNT: Self = Self::new("count", AccessMode::ReadOnly);
    pub const BACKUP: Self = Self::new("backup", AccessMode::ReadOnly);
    pub const UPSERT: Self = Self::new("upsert", AccessMode::ReadWrite);
    pub const DELETE: Self = Self::new("delete", AccessMode::ReadWrite);
    pub const CREATE: Self = Self::new("create", AccessMode::ReadWrite);
    pub const ALTER: Self = Self::new("alter", AccessMode::ReadWrite);
    pub const DROP: Self = Self::new("drop", AccessMode::ReadWrite);
    pub const COMPACT: Self = Self::new("compact", AccessMode::ReadWrite);
    pub const RESTORE: Self = Self::new("restore", AccessMode::ReadWrite);
    pub const GRANT: Self = Self::new("grant", AccessMode::ReadWrite);
    pub const REVOKE: Self = Self::new("revoke", AccessMode::ReadWrite);
    pub const STATUS_TENANTS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_WARDROBES: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_BAYS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_DRAWERS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_WAL: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_STORAGE: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_PATH: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_DRAWER_NAMES: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_CACHED_DRAWER_COUNT: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_REVISIONS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_CACHE: Self = Self::new("status", AccessMode::ReadOnly);
    pub const EXECUTE: Self = Self::new("execute", AccessMode::ReadWrite);
    pub const EXECUTE_IN_SCOPE: Self = Self::new("execute_in_scope", AccessMode::ReadWrite);
    pub const EXECUTE_FOR_TENANT: Self = Self::new("execute_for_tenant", AccessMode::ReadWrite);
    pub const BATCH: Self = Self::new("batch", AccessMode::ReadWrite);
    pub const BATCH_READ: Self = Self::new("batch", AccessMode::ReadOnly);
    pub const TRANSACTION: Self = Self::new("transaction", AccessMode::ReadWrite);

    const fn new(operation: &'static str, required_mode: AccessMode) -> Self {
        Self {
            operation,
            required_mode,
        }
    }

    pub const fn required_mode(self) -> AccessMode {
        self.required_mode
    }

    pub fn validate(self, configured_mode: AccessMode) -> Result<()> {
        if configured_mode.permits(self.required_mode) {
            return Ok(());
        }

        Err(Error::other(AccessModeError {
            operation: self.operation,
            configured_mode,
            required_mode: self.required_mode,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessModeError {
    pub operation: &'static str,
    pub configured_mode: AccessMode,
    pub required_mode: AccessMode,
}

impl std::fmt::Display for AccessModeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} requires {:?} access but the configured mode is {:?}",
            self.operation, self.required_mode, self.configured_mode
        )
    }
}

impl std::error::Error for AccessModeError {}

pub use bson::Binary;
pub use bson::spec::BinarySubtype;

pub type DocumentMap = BTreeMap<String, DocumentValue>;

static NULL_DOCUMENT_VALUE: DocumentValue = DocumentValue::Null;


#[derive(Debug, Clone)]
pub enum DocumentValue {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Double(f64),
    String(String),
    Binary(Binary),
    Array(Vec<DocumentValue>),
    Object(DocumentMap),
}

impl Default for DocumentValue {
    fn default() -> Self {
        Self::Null
    }
}

impl DocumentValue {
    pub fn binary(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: bytes.into(),
        })
    }

    pub fn binary_with_subtype(subtype: BinarySubtype, bytes: impl Into<Vec<u8>>) -> Self {
        Self::Binary(Binary {
            subtype,
            bytes: bytes.into(),
        })
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn is_boolean(&self) -> bool {
        matches!(self, Self::Bool(_))
    }

    pub fn is_number(&self) -> bool {
        matches!(self, Self::Int64(_) | Self::UInt64(_) | Self::Double(_))
    }

    pub fn is_i64(&self) -> bool {
        self.as_i64().is_some()
    }

    pub fn is_u64(&self) -> bool {
        self.as_u64().is_some()
    }

    pub fn is_f64(&self) -> bool {
        matches!(self, Self::Double(_))
    }

    pub fn is_string(&self) -> bool {
        matches!(self, Self::String(_))
    }

    pub fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }

    pub fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int64(value) => Some(*value),
            Self::UInt64(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::UInt64(value) => Some(*value),
            Self::Int64(value) if *value >= 0 => Some(*value as u64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Double(value) => Some(*value),
            Self::Int64(value) => Some(*value as f64),
            Self::UInt64(value) => Some(*value as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.as_str()),
            _ => None,
        }
    }

    pub fn as_binary(&self) -> Option<&Binary> {
        match self {
            Self::Binary(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_binary_mut(&mut self) -> Option<&mut Binary> {
        match self {
            Self::Binary(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<DocumentValue>> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut Vec<DocumentValue>> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&DocumentMap> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut DocumentMap> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&DocumentValue> {
        self.as_object().and_then(|map| map.get(key))
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut DocumentValue> {
        self.as_object_mut().and_then(|map| map.get_mut(key))
    }

    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::Null)
    }

    pub fn contains_binary(&self) -> bool {
        match self {
            Self::Binary(_) => true,
            Self::Array(values) => values.iter().any(Self::contains_binary),
            Self::Object(map) => map.values().any(Self::contains_binary),
            _ => false,
        }
    }

    pub fn from_json_value(value: Value) -> std::io::Result<Self> {
        match value {
            Value::Null => Ok(Self::Null),
            Value::Bool(b) => Ok(Self::Bool(b)),
            Value::Number(num) => {
                if let Some(i) = num.as_i64() {
                    Ok(Self::Int64(i))
                } else if let Some(u) = num.as_u64() {
                    Ok(Self::UInt64(u))
                } else if let Some(f) = num.as_f64() {
                    if f.is_finite() {
                        Ok(Self::Double(f))
                    } else {
                        Err(Error::new(
                            ErrorKind::InvalidInput,
                            "Non-finite floating-point value is not supported",
                        ))
                    }
                } else {
                    Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Unsupported JSON number value",
                    ))
                }
            }
            Value::String(s) => Ok(Self::String(s)),
            Value::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    converted.push(Self::from_json_value(item)?);
                }
                Ok(Self::Array(converted))
            }
            Value::Object(map) => {
                if let Some(extended) = parse_extended_json_map(&map)? {
                    return Ok(extended);
                }
                let mut converted = DocumentMap::new();
                for (key, item) in map {
                    converted.insert(key, Self::from_json_value(item)?);
                }
                Ok(Self::Object(converted))
            }
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        match normalize_payload_bytes(bytes)? {
            NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            NormalizedPayload::Json(value) => Self::from_json_value(value),
        }
    }

    pub fn from_filter_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        match normalize_filter_bytes(bytes)? {
            NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            NormalizedPayload::Json(value) => Self::from_json_value(value),
        }
    }

    pub fn from_json_str(json: &str) -> std::io::Result<Self> {
        let value = parse_json_str(json, true)?;
        Self::from_json_value(value)
    }

    pub fn normalize_extended_json(self) -> std::io::Result<Self> {
        match self {
            Self::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    converted.push(item.normalize_extended_json()?);
                }
                Ok(Self::Array(converted))
            }
            Self::Object(map) => {
                let mut converted = DocumentMap::new();
                for (key, value) in map {
                    converted.insert(key, value.normalize_extended_json()?);
                }
                if let Some(extended) = parse_extended_json_document_map(&converted)? {
                    return Ok(extended);
                }
                Ok(Self::Object(converted))
            }
            other => Ok(other),
        }
    }

    pub fn to_json_value(&self) -> std::io::Result<Value> {
        match self {
            Self::Null => Ok(Value::Null),
            Self::Bool(b) => Ok(Value::Bool(*b)),
            Self::Int64(i) => Ok(Value::Number((*i).into())),
            Self::UInt64(u) => Ok(Value::Number((*u).into())),
            Self::Double(f) => serde_json::Number::from_f64(*f)
                .map(Value::Number)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidData,
                        "Cannot represent non-finite floating-point value in JSON",
                    )
                }),
            Self::String(s) => Ok(Value::String(s.clone())),
            Self::Binary(binary) => Ok(Bson::Binary(binary.clone()).into_relaxed_extjson()),
            Self::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    converted.push(item.to_json_value()?);
                }
                Ok(Value::Array(converted))
            }
            Self::Object(map) => {
                let mut converted = serde_json::Map::with_capacity(map.len());
                for (key, item) in map {
                    converted.insert(key.clone(), item.to_json_value()?);
                }
                Ok(Value::Object(converted))
            }
        }
    }

    pub fn try_from_bson(value: Bson) -> std::io::Result<Self> {
        match value {
            Bson::Null => Ok(Self::Null),
            Bson::Boolean(b) => Ok(Self::Bool(b)),
            Bson::Int32(i) => Ok(Self::Int64(i64::from(i))),
            Bson::Int64(i) => Ok(Self::Int64(i)),
            Bson::Double(f) => {
                if f.is_finite() {
                    Ok(Self::Double(f))
                } else {
                    Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Non-finite floating-point BSON value is not supported",
                    ))
                }
            }
            Bson::String(s) => Ok(Self::String(s)),
            Bson::Binary(binary) => Ok(Self::Binary(binary)),
            Bson::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    converted.push(Self::try_from_bson(item)?);
                }
                Ok(Self::Array(converted))
            }
            Bson::Document(document) => Self::from_bson_document(document),
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Unsupported BSON value type: {:?}", other.element_type()),
            )),
        }
    }

    pub fn from_bson_document(document: Document) -> std::io::Result<Self> {
        let mut map = DocumentMap::new();
        for (key, value) in document {
            map.insert(key, Self::try_from_bson(value)?);
        }
        Ok(Self::Object(map))
    }

    pub fn to_bson(&self) -> std::io::Result<Bson> {
        match self {
            Self::Null => Ok(Bson::Null),
            Self::Bool(b) => Ok(Bson::Boolean(*b)),
            Self::Int64(i) => Ok(Bson::Int64(*i)),
            Self::UInt64(u) => match i64::try_from(*u) {
                Ok(i) => Ok(Bson::Int64(i)),
                Err(_) => Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "Unsigned 64-bit integer {u} exceeds standard BSON signed 64-bit integer range"
                    ),
                )),
            },
            Self::Double(f) => {
                if f.is_finite() {
                    Ok(Bson::Double(*f))
                } else {
                    Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Non-finite floating-point value is not supported",
                    ))
                }
            }
            Self::String(s) => Ok(Bson::String(s.clone())),
            Self::Binary(binary) => Ok(Bson::Binary(binary.clone())),
            Self::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    converted.push(item.to_bson()?);
                }
                Ok(Bson::Array(converted))
            }
            Self::Object(map) => Ok(Bson::Document(document_map_to_bson(map)?)),
        }
    }

    pub fn to_bson_document(&self) -> std::io::Result<Document> {
        let map = self.as_object().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Expected a document object for BSON document serialization",
            )
        })?;
        document_map_to_bson(map)
    }
}

fn document_map_to_bson(map: &DocumentMap) -> std::io::Result<Document> {
    let mut document = Document::new();
    for (key, value) in map {
        document.insert(key.clone(), value.to_bson()?);
    }
    Ok(document)
}

fn parse_binary_subtype_hex(subtype_hex: &str) -> std::io::Result<BinarySubtype> {
    if (subtype_hex.len() != 1 && subtype_hex.len() != 2)
        || !subtype_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid Extended JSON binary subType '{subtype_hex}'"),
        ));
    }
    let subtype_byte = u8::from_str_radix(subtype_hex, 16).map_err(|err| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid Extended JSON binary subType '{subtype_hex}': {err}"),
        )
    })?;
    Ok(BinarySubtype::from(subtype_byte))
}

fn parse_extended_json_map(
    map: &serde_json::Map<String, Value>,
) -> std::io::Result<Option<DocumentValue>> {
    if map.len() != 1 {
        return Ok(None);
    }
    if let Some(binary) = parse_extended_binary_json_map(map)? {
        return Ok(Some(DocumentValue::Binary(binary)));
    }
    if let Some(raw) = map.get("$numberInt") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberInt requires a string value",
            )
        })?;
        let parsed = text.parse::<i32>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberInt '{text}': {err}"),
            )
        })?;
        return Ok(Some(DocumentValue::Int64(i64::from(parsed))));
    }
    if let Some(raw) = map.get("$numberLong") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberLong requires a string value",
            )
        })?;
        let parsed = text.parse::<i64>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberLong '{text}': {err}"),
            )
        })?;
        return Ok(Some(DocumentValue::Int64(parsed)));
    }
    if let Some(raw) = map.get("$numberDouble") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberDouble requires a string value",
            )
        })?;
        let parsed = text.parse::<f64>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberDouble '{text}': {err}"),
            )
        })?;
        if !parsed.is_finite() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Non-finite floating-point value is not supported",
            ));
        }
        return Ok(Some(DocumentValue::Double(parsed)));
    }
    Ok(None)
}

fn parse_extended_json_document_map(map: &DocumentMap) -> std::io::Result<Option<DocumentValue>> {
    if map.len() != 1 {
        return Ok(None);
    }
    if let Some(binary) = parse_extended_binary_document_map(map)? {
        return Ok(Some(DocumentValue::Binary(binary)));
    }
    if let Some(raw) = map.get("$numberInt") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberInt requires a string value",
            )
        })?;
        let parsed = text.parse::<i32>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberInt '{text}': {err}"),
            )
        })?;
        return Ok(Some(DocumentValue::Int64(i64::from(parsed))));
    }
    if let Some(raw) = map.get("$numberLong") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberLong requires a string value",
            )
        })?;
        let parsed = text.parse::<i64>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberLong '{text}': {err}"),
            )
        })?;
        return Ok(Some(DocumentValue::Int64(parsed)));
    }
    if let Some(raw) = map.get("$numberDouble") {
        let text = raw.as_str().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "Extended JSON $numberDouble requires a string value",
            )
        })?;
        let parsed = text.parse::<f64>().map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid Extended JSON $numberDouble '{text}': {err}"),
            )
        })?;
        if !parsed.is_finite() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Non-finite floating-point value is not supported",
            ));
        }
        return Ok(Some(DocumentValue::Double(parsed)));
    }
    Ok(None)
}

fn parse_extended_binary_json_map(
    map: &serde_json::Map<String, Value>,
) -> std::io::Result<Option<Binary>> {
    if map.len() != 1 {
        return Ok(None);
    }
    let Some(binary_body) = map.get("$binary") else {
        return Ok(None);
    };
    let Some(body_map) = binary_body.as_object() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary value must be an object with 'base64' and 'subType'",
        ));
    };
    if body_map.len() != 2 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary object must contain only 'base64' and 'subType'",
        ));
    }
    let Some(base64_str) = body_map.get("base64").and_then(Value::as_str) else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary requires a string 'base64' field",
        ));
    };
    let Some(subtype_str) = body_map.get("subType").and_then(Value::as_str) else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary requires a hex string 'subType' field",
        ));
    };
    let subtype = parse_binary_subtype_hex(subtype_str)?;
    let binary = Binary::from_base64(base64_str, Some(subtype)).map_err(|err| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid Extended JSON $binary base64 payload: {err}"),
        )
    })?;
    Ok(Some(binary))
}

fn parse_extended_binary_document_map(map: &DocumentMap) -> std::io::Result<Option<Binary>> {
    if map.len() != 1 {
        return Ok(None);
    }
    let Some(binary_body) = map.get("$binary") else {
        return Ok(None);
    };
    let Some(body_map) = binary_body.as_object() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary value must be an object with 'base64' and 'subType'",
        ));
    };
    if body_map.len() != 2 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary object must contain only 'base64' and 'subType'",
        ));
    }
    let Some(base64_str) = body_map.get("base64").and_then(DocumentValue::as_str) else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary requires a string 'base64' field",
        ));
    };
    let Some(subtype_str) = body_map.get("subType").and_then(DocumentValue::as_str) else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Extended JSON $binary requires a hex string 'subType' field",
        ));
    };
    let subtype = parse_binary_subtype_hex(subtype_str)?;
    let binary = Binary::from_base64(base64_str, Some(subtype)).map_err(|err| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid Extended JSON $binary base64 payload: {err}"),
        )
    })?;
    Ok(Some(binary))
}

impl PartialEq for DocumentValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Int64(left), Self::Int64(right)) => left == right,
            (Self::UInt64(left), Self::UInt64(right)) => left == right,
            (Self::Int64(signed), Self::UInt64(unsigned))
            | (Self::UInt64(unsigned), Self::Int64(signed)) => {
                *signed >= 0 && (*signed as u64) == *unsigned
            }
            (Self::Double(left), Self::Double(right)) => left == right,
            (Self::String(left), Self::String(right)) => left == right,
            (Self::Binary(left), Self::Binary(right)) => left == right,
            (Self::Array(left), Self::Array(right)) => left == right,
            (Self::Object(left), Self::Object(right)) => left == right,
            _ => false,
        }
    }
}

impl PartialEq<Value> for DocumentValue {
    fn eq(&self, other: &Value) -> bool {
        match DocumentValue::from_json_value(other.clone()) {
            Ok(converted) => self == &converted,
            Err(_) => false,
        }
    }
}

impl PartialEq<DocumentValue> for Value {
    fn eq(&self, other: &DocumentValue) -> bool {
        other == self
    }
}

impl PartialEq<&str> for DocumentValue {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}

impl PartialEq<str> for DocumentValue {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<String> for DocumentValue {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == Some(other.as_str())
    }
}

impl PartialEq<bool> for DocumentValue {
    fn eq(&self, other: &bool) -> bool {
        self.as_bool() == Some(*other)
    }
}

impl PartialEq<i32> for DocumentValue {
    fn eq(&self, other: &i32) -> bool {
        self.as_i64() == Some(i64::from(*other))
    }
}

impl PartialEq<i64> for DocumentValue {
    fn eq(&self, other: &i64) -> bool {
        self.as_i64() == Some(*other)
    }
}

impl PartialEq<u64> for DocumentValue {
    fn eq(&self, other: &u64) -> bool {
        self.as_u64() == Some(*other)
    }
}

impl PartialEq<usize> for DocumentValue {
    fn eq(&self, other: &usize) -> bool {
        u64::try_from(*other)
            .ok()
            .is_some_and(|value| self.as_u64() == Some(value))
    }
}

impl PartialEq<f64> for DocumentValue {
    fn eq(&self, other: &f64) -> bool {
        match self {
            Self::Double(value) => value == other,
            _ => false,
        }
    }
}

impl Index<&str> for DocumentValue {
    type Output = DocumentValue;

    fn index(&self, index: &str) -> &Self::Output {
        self.get(index).unwrap_or(&NULL_DOCUMENT_VALUE)
    }
}

impl Index<String> for DocumentValue {
    type Output = DocumentValue;

    fn index(&self, index: String) -> &Self::Output {
        self.get(index.as_str()).unwrap_or(&NULL_DOCUMENT_VALUE)
    }
}

impl Index<&String> for DocumentValue {
    type Output = DocumentValue;

    fn index(&self, index: &String) -> &Self::Output {
        self.get(index.as_str()).unwrap_or(&NULL_DOCUMENT_VALUE)
    }
}

impl Index<usize> for DocumentValue {
    type Output = DocumentValue;

    fn index(&self, index: usize) -> &Self::Output {
        self.as_array()
            .and_then(|values| values.get(index))
            .unwrap_or(&NULL_DOCUMENT_VALUE)
    }
}

impl fmt::Display for DocumentValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_json_value().and_then(|value| {
            serde_json::to_string(&value)
                .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()))
        }) {
            Ok(rendered) => formatter.write_str(&rendered),
            Err(_) => fmt::Debug::fmt(self, formatter),
        }
    }
}

impl From<bool> for DocumentValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for DocumentValue {
    fn from(value: i32) -> Self {
        Self::Int64(i64::from(value))
    }
}

impl From<i64> for DocumentValue {
    fn from(value: i64) -> Self {
        Self::Int64(value)
    }
}

impl From<u64> for DocumentValue {
    fn from(value: u64) -> Self {
        Self::UInt64(value)
    }
}

impl From<usize> for DocumentValue {
    fn from(value: usize) -> Self {
        Self::UInt64(value as u64)
    }
}

impl From<f64> for DocumentValue {
    fn from(value: f64) -> Self {
        Self::Double(value)
    }
}

impl From<String> for DocumentValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for DocumentValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<Binary> for DocumentValue {
    fn from(value: Binary) -> Self {
        Self::Binary(value)
    }
}

impl From<Vec<DocumentValue>> for DocumentValue {
    fn from(value: Vec<DocumentValue>) -> Self {
        Self::Array(value)
    }
}

impl From<DocumentMap> for DocumentValue {
    fn from(value: DocumentMap) -> Self {
        Self::Object(value)
    }
}

impl From<Value> for DocumentValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Number(num) => {
                if let Some(i) = num.as_i64() {
                    Self::Int64(i)
                } else if let Some(u) = num.as_u64() {
                    Self::UInt64(u)
                } else if let Some(f) = num.as_f64() {
                    Self::Double(f)
                } else {
                    Self::Null
                }
            }
            Value::String(s) => Self::String(s),
            Value::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            Value::Object(map) => {
                if let Ok(Some(extended)) = parse_extended_json_map(&map) {
                    return extended;
                }
                Self::Object(
                    map.into_iter()
                        .map(|(key, item)| (key, Self::from(item)))
                        .collect(),
                )
            }
        }
    }
}

impl TryFrom<Bson> for DocumentValue {
    type Error = std::io::Error;

    fn try_from(value: Bson) -> std::io::Result<Self> {
        Self::try_from_bson(value)
    }
}

impl TryFrom<Document> for DocumentValue {
    type Error = std::io::Error;

    fn try_from(value: Document) -> std::io::Result<Self> {
        Self::from_bson_document(value)
    }
}

impl Serialize for DocumentValue {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Int64(value) => serializer.serialize_i64(*value),
            Self::UInt64(value) => serializer.serialize_u64(*value),
            Self::Double(value) => {
                if value.is_finite() {
                    serializer.serialize_f64(*value)
                } else {
                    Err(serde::ser::Error::custom(
                        "Cannot serialize non-finite floating-point value",
                    ))
                }
            }
            Self::String(value) => serializer.serialize_str(value),
            Self::Binary(binary) => {
                let extjson = Bson::Binary(binary.clone()).into_relaxed_extjson();
                extjson.serialize(serializer)
            }
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(map) => {
                let mut state = serializer.serialize_map(Some(map.len()))?;
                for (key, value) in map {
                    state.serialize_entry(key, value)?;
                }
                state.end()
            }
        }
    }
}

struct DocumentValueVisitor;

impl<'de> Visitor<'de> for DocumentValueVisitor {
    type Value = DocumentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid Wardrobe document value")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::Int64(value))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
        if let Ok(signed) = i64::try_from(value) {
            Ok(DocumentValue::Int64(signed))
        } else {
            Ok(DocumentValue::UInt64(value))
        }
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        if value.is_finite() {
            Ok(DocumentValue::Double(value))
        } else {
            Err(E::custom("Non-finite floating-point value is not supported"))
        }
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::String(value))
    }

    fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::binary(value.to_vec()))
    }

    fn visit_byte_buf<E>(self, value: Vec<u8>) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::binary(value))
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::Null)
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(DocumentValue::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(item) = seq.next_element()? {
            values.push(item);
        }
        Ok(DocumentValue::Array(values))
    }

    fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut map = DocumentMap::new();
        while let Some((key, value)) = access.next_entry::<String, DocumentValue>()? {
            map.insert(key, value);
        }
        if let Some(extended) =
            parse_extended_json_document_map(&map).map_err(serde::de::Error::custom)?
        {
            return Ok(extended);
        }
        Ok(DocumentValue::Object(map))
    }
}

impl<'de> Deserialize<'de> for DocumentValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(DocumentValueVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderDirection {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryModifiers {
    pub order_by: Option<String>,
    pub order_direction: Option<OrderDirection>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub cursor: Option<String>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VacuumReport {
    pub records_rewritten: usize,
    pub data_bytes_before: u64,
    pub data_bytes_after: u64,
    pub index_bytes_before: u64,
    pub index_bytes_after: u64,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalVerification {
    pub path: String,
    pub entry_count: usize,
    pub last_sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageInventory {
    pub name: String,
    pub record_count: usize,
    pub disk_size_bytes: u64,
    pub register_file_count: usize,
}

/// A bay component of a drawer address.
///
/// Drawer addresses have three components: `wardrobe/bay/drawer`. The bay is
/// optional: an empty bay (`wardrobe//drawer`) or `None` identifies a drawer
/// stored directly within its wardrobe. An absent bay is never replaced by a
/// named default bay.
pub trait IntoBayName {
    fn into_bay_name(self) -> String;
}

impl IntoBayName for &str {
    fn into_bay_name(self) -> String {
        self.to_string()
    }
}

impl IntoBayName for String {
    fn into_bay_name(self) -> String {
        self
    }
}

impl IntoBayName for &String {
    fn into_bay_name(self) -> String {
        self.clone()
    }
}

impl IntoBayName for Option<&str> {
    fn into_bay_name(self) -> String {
        self.map(str::to_string).unwrap_or_default()
    }
}

/// Deserializes a bay component, treating `null` as an absent bay.
fn deserialize_bay_name<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StorageCoordinate {
    tenant: String,
    wardrobe: String,
    #[serde(deserialize_with = "deserialize_bay_name")]
    bay: String,
}

impl StorageCoordinate {
    pub fn new(tenant: &str, wardrobe: &str, bay: &str) -> Self {
        Self {
            tenant: tenant.to_string(),
            wardrobe: wardrobe.to_string(),
            bay: bay.to_string(),
        }
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    pub fn wardrobe(&self) -> &str {
        &self.wardrobe
    }

    pub fn bay(&self) -> &str {
        &self.bay
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StorageLocator {
    Explicit { drawer: String, id: String },
    Inline(String),
}

impl StorageLocator {
    pub fn explicit(drawer: &str, id: &str) -> Self {
        Self::Explicit {
            drawer: drawer.to_string(),
            id: id.to_string(),
        }
    }

    pub fn inline(locator: &str) -> Self {
        Self::Inline(locator.to_string())
    }
}

impl From<&str> for StorageLocator {
    fn from(locator: &str) -> Self {
        Self::Inline(locator.to_string())
    }
}

impl From<String> for StorageLocator {
    fn from(locator: String) -> Self {
        Self::Inline(locator)
    }
}

impl From<&String> for StorageLocator {
    fn from(locator: &String) -> Self {
        Self::Inline(locator.clone())
    }
}

impl From<(&str, &str)> for StorageLocator {
    fn from((drawer, id): (&str, &str)) -> Self {
        Self::explicit(drawer, id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageScope {
    Tenant {
        tenant_id: String,
        wardrobe: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay: String,
    },
    Wardrobe {
        wardrobe: String,
    },
    Bay {
        wardrobe: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay: String,
    },
    Drawer {
        namespace: String,
    },
}

impl StorageScope {
    pub fn tenant(
        tenant_id: impl Into<String>,
        wardrobe: impl Into<String>,
        bay: impl Into<String>,
    ) -> Self {
        Self::Tenant {
            tenant_id: tenant_id.into(),
            wardrobe: wardrobe.into(),
            bay: bay.into(),
        }
    }

    pub fn wardrobe(wardrobe: &str) -> Self {
        Self::Wardrobe {
            wardrobe: wardrobe.to_string(),
        }
    }

    pub fn bay(wardrobe: &str, bay: &str) -> Self {
        Self::Bay {
            wardrobe: wardrobe.to_string(),
            bay: bay.to_string(),
        }
    }

    pub fn drawer(namespace: &str) -> Self {
        Self::Drawer {
            namespace: namespace.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawerInspectionMetrics {
    pub path: String,
    pub data_bytes: u64,
    pub index_bytes: u64,
    pub meta_bytes: u64,
    pub total_bytes: u64,
    pub record_count: usize,
    pub register_file_count: usize,
    pub tombstone_fragmentation_percent: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckReport {
    pub path: String,
    pub kind: String,
    pub entries: Vec<CheckEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckEntry {
    pub label: String,
    pub path: String,
    pub exists: bool,
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageDiagnosis {
    pub storage_directory: String,
    #[serde(default)]
    pub storage_bytes: u64,
    #[serde(default)]
    pub data_bytes: u64,
    #[serde(default)]
    pub index_bytes: u64,
    #[serde(default)]
    pub metadata_bytes: u64,
    #[serde(default)]
    pub logical_wal_bytes: u64,
    #[serde(default)]
    pub transaction_wal_bytes: u64,
    #[serde(default)]
    pub other_bytes: u64,
    pub drawer_count: usize,
    pub status: String,
    pub drawers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupArchive {
    pub format: String,
    pub source_path: String,
    pub scope: String,
    pub files: Vec<BackupArchiveFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupArchiveFile {
    pub path: String,
    pub bytes_hex: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub destination_path: String,
    pub scope: String,
    pub file_count: usize,
    pub byte_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum OperationFilter {
    None,
    Drawer(String),
    Pointer(String),
    Query(DocumentValue),
    Many(Vec<OperationFilter>),
}

impl OperationFilter {
    pub fn none() -> Self {
        Self::None
    }

    pub fn drawer(drawer_name: impl Into<String>) -> Self {
        let drawer_name = drawer_name.into();
        Self::Drawer(drawer_name.trim_start_matches('@').to_string())
    }

    pub fn pointer(pointer: impl Into<String>) -> Self {
        let pointer = pointer.into();
        if pointer.starts_with('@') && !pointer.contains(':') {
            return Self::drawer(pointer);
        }
        Self::Pointer(pointer)
    }

    pub fn query(query: impl Into<DocumentValue>) -> Self {
        match query.into() {
            DocumentValue::Object(ref fields) if fields.is_empty() => Self::None,
            query => Self::Query(query),
        }
    }

    pub fn many(filters: Vec<OperationFilter>) -> Self {
        if filters.is_empty() {
            Self::None
        } else {
            Self::Many(filters)
        }
    }

    pub fn query_in(drawer_name: impl Into<String>, query: impl Into<DocumentValue>) -> Self {
        Self::Many(vec![Self::drawer(drawer_name), Self::query(query)])
    }

    pub fn contains_binary(&self) -> bool {
        match self {
            Self::Query(value) => value.contains_binary(),
            Self::Many(filters) => filters.iter().any(Self::contains_binary),
            Self::None | Self::Drawer(_) | Self::Pointer(_) => false,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value = DocumentValue::from_filter_bytes(bytes)?;
        Self::from_document_value_or_shorthand(value)
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = DocumentValue::from_json_str(json)?;
        Self::from_document_value_or_shorthand(value)
    }

    pub(crate) fn from_document_value_or_shorthand(value: DocumentValue) -> Result<Self> {
        match &value {
            DocumentValue::String(variant) if variant == "None" => Ok(Self::None),
            DocumentValue::Object(map)
                if map.len() == 1
                    && map
                        .keys()
                        .next()
                        .is_some_and(|key| matches!(key.as_str(), "Drawer" | "Pointer" | "Query" | "Many")) =>
            {
                Self::from_document_value(value)
            }
            DocumentValue::Array(items) => {
                let mut filters = Vec::with_capacity(items.len());
                for item in items.iter().cloned() {
                    filters.push(Self::from_document_value_or_shorthand(item)?);
                }
                Ok(Self::many(filters))
            }
            _ => Ok(Self::from(value)),
        }
    }

    pub(crate) fn from_bson(value: Bson) -> Result<Self> {
        match value {
            Bson::String(variant) if variant == "None" => Ok(Self::None),
            Bson::Document(document) => {
                let (variant, inner) = take_single_bson_entry(document, "operation filter")?;
                match variant.as_str() {
                    "Drawer" => Ok(Self::Drawer(expect_bson_string("Drawer", inner)?)),
                    "Pointer" => Ok(Self::Pointer(expect_bson_string("Pointer", inner)?)),
                    "Query" => Ok(Self::Query(DocumentValue::try_from_bson(inner)?)),
                    "Many" => {
                        let Bson::Array(items) = inner else {
                            return Err(Error::new(
                                ErrorKind::InvalidInput,
                                "OperationFilter::Many must be a BSON array",
                            ));
                        };
                        let mut filters = Vec::with_capacity(items.len());
                        for item in items {
                            filters.push(Self::from_bson(item)?);
                        }
                        Ok(Self::Many(filters))
                    }
                    other => Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("Unsupported operation filter variant '{other}'"),
                    )),
                }
            }
            _ => Err(Error::new(
                ErrorKind::InvalidInput,
                "Invalid BSON operation filter representation",
            )),
        }
    }

    pub(crate) fn to_bson(&self) -> Result<Bson> {
        match self {
            Self::None => Ok(Bson::String("None".to_string())),
            Self::Drawer(name) => {
                let mut document = Document::new();
                document.insert("Drawer", Bson::String(name.clone()));
                Ok(Bson::Document(document))
            }
            Self::Pointer(pointer) => {
                let mut document = Document::new();
                document.insert("Pointer", Bson::String(pointer.clone()));
                Ok(Bson::Document(document))
            }
            Self::Query(query) => {
                let mut document = Document::new();
                document.insert("Query", query.to_bson()?);
                Ok(Bson::Document(document))
            }
            Self::Many(filters) => {
                let mut encoded = Vec::with_capacity(filters.len());
                for filter in filters {
                    encoded.push(filter.to_bson()?);
                }
                let mut document = Document::new();
                document.insert("Many", Bson::Array(encoded));
                Ok(Bson::Document(document))
            }
        }
    }
}

impl From<()> for OperationFilter {
    fn from(_: ()) -> Self {
        Self::None
    }
}

impl From<Option<OperationFilter>> for OperationFilter {
    fn from(value: Option<OperationFilter>) -> Self {
        value.unwrap_or(Self::None)
    }
}

impl From<&str> for OperationFilter {
    fn from(value: &str) -> Self {
        if value.starts_with('@') {
            Self::pointer(value)
        } else {
            Self::drawer(value)
        }
    }
}

impl From<String> for OperationFilter {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

impl From<&String> for OperationFilter {
    fn from(value: &String) -> Self {
        Self::from(value.as_str())
    }
}

impl From<DocumentValue> for OperationFilter {
    fn from(value: DocumentValue) -> Self {
        match value {
            DocumentValue::Null => Self::None,
            DocumentValue::String(value) => Self::from(value),
            DocumentValue::Array(filters) => {
                Self::many(filters.into_iter().map(OperationFilter::from).collect())
            }
            DocumentValue::Object(fields) if fields.is_empty() => Self::None,
            DocumentValue::Object(fields) => {
                if let Some(DocumentValue::String(id)) = fields.get("_id") {
                    return Self::pointer(id.clone());
                }
                if let Some(DocumentValue::String(drawer_name)) = fields.get("drawer") {
                    return Self::drawer(drawer_name.clone());
                }
                Self::Query(DocumentValue::Object(fields))
            }
            value => Self::Query(value),
        }
    }
}

impl From<Value> for OperationFilter {
    fn from(value: Value) -> Self {
        Self::from(DocumentValue::from(value))
    }
}

impl From<StorageLocator> for OperationFilter {
    fn from(locator: StorageLocator) -> Self {
        match locator {
            StorageLocator::Inline(pointer) => Self::pointer(pointer),
            StorageLocator::Explicit { drawer, id } => {
                let drawer = drawer.trim_start_matches('@');
                let id = id.strip_prefix("lnk_").unwrap_or(&id);
                Self::pointer(format!("@{drawer}:{id}"))
            }
        }
    }
}

impl From<(&str, &str)> for OperationFilter {
    fn from((drawer, id): (&str, &str)) -> Self {
        Self::from(StorageLocator::Explicit {
            drawer: drawer.to_string(),
            id: id.to_string(),
        })
    }
}

impl From<(String, String)> for OperationFilter {
    fn from((drawer, id): (String, String)) -> Self {
        Self::from(StorageLocator::Explicit { drawer, id })
    }
}

pub trait PayloadInput {
    fn into_document_value(self) -> Result<DocumentValue>;
}

impl PayloadInput for DocumentValue {
    fn into_document_value(self) -> Result<DocumentValue> {
        Ok(self)
    }
}

impl PayloadInput for Value {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_json_value(self)
    }
}

impl PayloadInput for Document {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bson_document(self)
    }
}

impl PayloadInput for Bson {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::try_from_bson(self)
    }
}

impl PayloadInput for &[u8] {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self)
    }
}

impl PayloadInput for Vec<u8> {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(&self)
    }
}

impl PayloadInput for &Vec<u8> {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self)
    }
}

impl<const N: usize> PayloadInput for [u8; N] {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(&self)
    }
}

impl<const N: usize> PayloadInput for &[u8; N] {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self)
    }
}

impl PayloadInput for &str {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self.as_bytes())
    }
}

impl PayloadInput for String {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self.as_bytes())
    }
}

impl PayloadInput for &String {
    fn into_document_value(self) -> Result<DocumentValue> {
        DocumentValue::from_bytes(self.as_bytes())
    }
}

pub trait FilterInput {
    fn into_operation_filter(self) -> Result<OperationFilter>;
}

impl FilterInput for OperationFilter {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(self)
    }
}

impl FilterInput for Option<OperationFilter> {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(self.unwrap_or(OperationFilter::None))
    }
}

impl FilterInput for () {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::None)
    }
}

impl FilterInput for StorageLocator {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from(self))
    }
}

impl FilterInput for (&str, &str) {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from(self))
    }
}

impl FilterInput for (String, String) {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from(self))
    }
}

impl FilterInput for DocumentValue {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_document_value_or_shorthand(self)
    }
}

impl FilterInput for Value {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_document_value_or_shorthand(DocumentValue::from_json_value(self)?)
    }
}

impl FilterInput for Document {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_document_value_or_shorthand(DocumentValue::from_bson_document(self)?)
    }
}

impl FilterInput for &[u8] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl FilterInput for Vec<u8> {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(&self)
    }
}

impl FilterInput for &Vec<u8> {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl<const N: usize> FilterInput for [u8; N] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(&self)
    }
}

impl<const N: usize> FilterInput for &[u8; N] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl FilterInput for &str {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        if starts_with_json_container(self) {
            OperationFilter::from_bytes(self.as_bytes())
        } else {
            Ok(OperationFilter::from(self))
        }
    }
}

impl FilterInput for String {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        self.as_str().into_operation_filter()
    }
}

impl FilterInput for &String {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        self.as_str().into_operation_filter()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReturnShape {
    Default,
    Records,
    Record,
    Pointers,
    Exists,
    Diagnostics,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OperationOptions {
    pub multi: Option<bool>,
    pub atomic: Option<bool>,
    pub create_if_missing: Option<bool>,
    pub return_shape: Option<ReturnShape>,
    pub hydrate: Option<bool>,
    pub exclude_hydration: Option<Vec<String>>,
    pub projection: Option<Vec<String>>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub order_by: Option<String>,
    pub order_direction: Option<OrderDirection>,
    pub cursor: Option<String>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
    pub include_diagnostics: Option<bool>,
    pub if_source_id: Option<String>,
    pub if_revision: Option<u64>,
}

impl OperationOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn multi(mut self, multi: bool) -> Self {
        self.multi = Some(multi);
        self
    }

    pub fn atomic(mut self, atomic: bool) -> Self {
        self.atomic = Some(atomic);
        self
    }

    pub fn create_if_missing(mut self, create_if_missing: bool) -> Self {
        self.create_if_missing = Some(create_if_missing);
        self
    }

    pub fn return_shape(mut self, return_shape: ReturnShape) -> Self {
        self.return_shape = Some(return_shape);
        self
    }

    pub fn hydrate(mut self, hydrate: bool) -> Self {
        self.hydrate = Some(hydrate);
        self
    }

    pub fn exclude_hydration<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude_hydration = Some(fields.into_iter().map(Into::into).collect());
        self
    }

    pub fn projection<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.projection = Some(fields.into_iter().map(Into::into).collect());
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    pub fn order_by(mut self, order_by: impl Into<String>) -> Self {
        self.order_by = Some(order_by.into());
        self
    }

    pub fn order_direction(mut self, order_direction: OrderDirection) -> Self {
        self.order_direction = Some(order_direction);
        self
    }

    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    pub fn page(mut self, page: usize) -> Self {
        self.page = Some(page);
        self
    }

    pub fn page_size(mut self, page_size: usize) -> Self {
        self.page_size = Some(page_size);
        self
    }

    pub fn include_diagnostics(mut self, include_diagnostics: bool) -> Self {
        self.include_diagnostics = Some(include_diagnostics);
        self
    }

    pub fn if_source_id(mut self, source_id: impl Into<String>) -> Self {
        self.if_source_id = Some(source_id.into());
        self
    }

    pub fn if_revision(mut self, revision: u64) -> Self {
        self.if_revision = Some(revision);
        self
    }

    pub fn from_json(value: Value) -> Result<Self> {
        let Value::Object(fields) = value else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "operation options must be a JSON object",
            ));
        };
        let mut options = Self::default();
        for (key, value) in fields {
            match key.as_str() {
                "multi" => options.multi = Some(expect_bool(&key, &value)?),
                "atomic" => options.atomic = Some(expect_bool(&key, &value)?),
                "create_if_missing" => options.create_if_missing = Some(expect_bool(&key, &value)?),
                "return_shape" => {
                    options.return_shape = Some(match expect_string(&key, &value)?.as_str() {
                        "default" | "Default" => ReturnShape::Default,
                        "records" | "Records" => ReturnShape::Records,
                        "record" | "Record" => ReturnShape::Record,
                        "pointers" | "Pointers" => ReturnShape::Pointers,
                        "exists" | "Exists" => ReturnShape::Exists,
                        "diagnostics" | "Diagnostics" => ReturnShape::Diagnostics,
                        other => {
                            return Err(Error::new(
                                ErrorKind::InvalidInput,
                                format!("unsupported return_shape option '{other}'"),
                            ));
                        }
                    })
                }
                "hydrate" => options.hydrate = Some(expect_bool(&key, &value)?),
                "exclude_hydration" | "excludeHydration" => {
                    options.exclude_hydration = Some(expect_string_array(&key, &value)?);
                }
                "projection" | "select" | "fields" => {
                    options.projection = Some(expect_string_array(&key, &value)?);
                }
                "limit" => options.limit = Some(expect_usize(&key, &value)?),
                "offset" => options.offset = Some(expect_usize(&key, &value)?),
                "order_by" => options.order_by = Some(expect_string(&key, &value)?),
                "order_direction" => {
                    options.order_direction = Some(match expect_string(&key, &value)?.as_str() {
                        "asc" | "ascending" | "Ascending" => OrderDirection::Ascending,
                        "desc" | "descending" | "Descending" => OrderDirection::Descending,
                        other => {
                            return Err(Error::new(
                                ErrorKind::InvalidInput,
                                format!("unsupported order_direction option '{other}'"),
                            ));
                        }
                    })
                }
                "cursor" => options.cursor = Some(expect_string(&key, &value)?),
                "page" => options.page = Some(expect_usize(&key, &value)?),
                "page_size" => options.page_size = Some(expect_usize(&key, &value)?),
                "include_diagnostics" => {
                    options.include_diagnostics = Some(expect_bool(&key, &value)?)
                }
                "if_source_id" | "ifSourceId" => {
                    options.if_source_id = Some(expect_string(&key, &value)?);
                }
                "if_revision" | "ifRevision" => {
                    options.if_revision = Some(expect_u64(&key, &value)?);
                }
                other => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("unknown operation option '{other}'"),
                    ));
                }
            }
        }
        Ok(options)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value = normalized_payload_to_json_value(
            normalize_payload_bytes(bytes)?,
        )?;
        Self::from_json(value)
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = parse_json_str(json, false)?;
        Self::from_json(value)
    }

    pub fn query_modifiers(&self) -> Option<QueryModifiers> {
        if self.limit.is_none()
            && self.offset.is_none()
            && self.order_by.is_none()
            && self.order_direction.is_none()
            && self.cursor.is_none()
            && self.page.is_none()
            && self.page_size.is_none()
        {
            return None;
        }
        Some(QueryModifiers {
            limit: self.limit,
            offset: self.offset,
            order_by: self.order_by.clone(),
            order_direction: self.order_direction,
            cursor: self.cursor.clone(),
            page: self.page,
            page_size: self.page_size,
        })
    }

    pub fn atomic_enabled(&self) -> bool {
        self.atomic.unwrap_or(true)
    }
}

impl From<QueryModifiers> for OperationOptions {
    fn from(modifiers: QueryModifiers) -> Self {
        Self {
            limit: modifiers.limit,
            offset: modifiers.offset,
            order_by: modifiers.order_by,
            order_direction: modifiers.order_direction,
            cursor: modifiers.cursor,
            page: modifiers.page,
            page_size: modifiers.page_size,
            ..Self::default()
        }
    }
}

impl From<()> for OperationOptions {
    fn from(_: ()) -> Self {
        Self::default()
    }
}

impl From<Option<OperationOptions>> for OperationOptions {
    fn from(value: Option<OperationOptions>) -> Self {
        value.unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UpsertResult {
    Pointers(Vec<String>),
}

impl UpsertResult {
    pub fn pointers(&self) -> &[String] {
        match self {
            Self::Pointers(pointers) => pointers,
        }
    }

    pub fn into_pointers(self) -> Vec<String> {
        match self {
            Self::Pointers(pointers) => pointers,
        }
    }
}

impl std::ops::Deref for UpsertResult {
    type Target = [String];

    fn deref(&self) -> &Self::Target {
        self.pointers()
    }
}

impl PartialEq<Vec<String>> for UpsertResult {
    fn eq(&self, other: &Vec<String>) -> bool {
        self.pointers() == other.as_slice()
    }
}

impl PartialEq<UpsertResult> for Vec<String> {
    fn eq(&self, other: &UpsertResult) -> bool {
        self.as_slice() == other.pointers()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteResult {
    pub deleted: usize,
}

impl std::fmt::Display for DeleteResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.deleted)
    }
}

impl From<DeleteResult> for usize {
    fn from(result: DeleteResult) -> Self {
        result.deleted
    }
}

impl PartialEq<usize> for DeleteResult {
    fn eq(&self, other: &usize) -> bool {
        self.deleted == *other
    }
}

impl PartialEq<DeleteResult> for usize {
    fn eq(&self, other: &DeleteResult) -> bool {
        *self == other.deleted
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InspectResult {
    Drawer(DrawerInspectionMetrics),
    Record(Option<DocumentValue>),
    Query(Vec<DocumentValue>),
    Storage(StorageDiagnosis),
    Path(CheckReport),
}

impl InspectResult {
    pub(crate) fn to_bson(&self) -> Result<Bson> {
        let mut document = Document::new();
        match self {
            Self::Drawer(metrics) => {
                document.insert("Drawer", serialize_struct_to_bson(metrics)?);
            }
            Self::Record(record) => {
                let encoded = match record {
                    Some(value) => value.to_bson()?,
                    None => Bson::Null,
                };
                document.insert("Record", encoded);
            }
            Self::Query(records) => {
                let mut encoded = Vec::with_capacity(records.len());
                for record in records {
                    encoded.push(record.to_bson()?);
                }
                document.insert("Query", Bson::Array(encoded));
            }
            Self::Storage(diagnosis) => {
                document.insert("Storage", serialize_struct_to_bson(diagnosis)?);
            }
            Self::Path(report) => {
                document.insert("Path", serialize_struct_to_bson(report)?);
            }
        }
        Ok(Bson::Document(document))
    }

    pub(crate) fn from_bson(value: Bson) -> Result<Self> {
        let Bson::Document(document) = value else {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "InspectResult BSON value must be a document",
            ));
        };
        let (variant, inner) = take_single_bson_entry(document, "inspect result")?;
        match variant.as_str() {
            "Drawer" => Ok(Self::Drawer(deserialize_struct_from_bson(inner)?)),
            "Record" => match inner {
                Bson::Null => Ok(Self::Record(None)),
                other => Ok(Self::Record(Some(DocumentValue::try_from_bson(other)?))),
            },
            "Query" => {
                let Bson::Array(items) = inner else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "InspectResult::Query must be a BSON array",
                    ));
                };
                let mut records = Vec::with_capacity(items.len());
                for item in items {
                    records.push(DocumentValue::try_from_bson(item)?);
                }
                Ok(Self::Query(records))
            }
            "Storage" => Ok(Self::Storage(deserialize_struct_from_bson(inner)?)),
            "Path" => Ok(Self::Path(deserialize_struct_from_bson(inner)?)),
            other => Err(Error::new(
                ErrorKind::InvalidData,
                format!("Unsupported InspectResult variant '{other}'"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaginationMetadata {
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub page: Option<usize>,
    pub page_size: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaginatedReadResult {
    pub records: Vec<DocumentValue>,
    pub pagination: PaginationMetadata,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ReadResult {
    Records(Vec<DocumentValue>),
    Page(PaginatedReadResult),
    Record(Option<DocumentValue>),
    Pointers(Vec<String>),
    Exists(bool),
    Unchanged { source_id: String, revision: u64 },
}

impl ReadResult {
    pub(crate) fn to_bson(&self) -> Result<Bson> {
        let mut document = Document::new();
        match self {
            Self::Records(records) => {
                let mut encoded = Vec::with_capacity(records.len());
                for record in records {
                    encoded.push(record.to_bson()?);
                }
                document.insert("Records", Bson::Array(encoded));
            }
            Self::Page(page) => {
                let mut encoded_records = Vec::with_capacity(page.records.len());
                for record in &page.records {
                    encoded_records.push(record.to_bson()?);
                }
                let mut page_doc = Document::new();
                page_doc.insert("records", Bson::Array(encoded_records));
                page_doc.insert("pagination", serialize_struct_to_bson(&page.pagination)?);
                document.insert("Page", Bson::Document(page_doc));
            }
            Self::Record(record) => {
                let encoded = match record {
                    Some(value) => value.to_bson()?,
                    None => Bson::Null,
                };
                document.insert("Record", encoded);
            }
            Self::Pointers(pointers) => {
                document.insert("Pointers", serialize_struct_to_bson(pointers)?);
            }
            Self::Exists(exists) => {
                document.insert("Exists", Bson::Boolean(*exists));
            }
            Self::Unchanged {
                source_id,
                revision,
            } => {
                let mut unchanged = Document::new();
                unchanged.insert("source_id", source_id.clone());
                unchanged.insert("revision", *revision as i64);
                document.insert("Unchanged", Bson::Document(unchanged));
            }
        }
        Ok(Bson::Document(document))
    }

    pub(crate) fn from_bson(value: Bson) -> Result<Self> {
        let Bson::Document(document) = value else {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "ReadResult BSON value must be a document",
            ));
        };
        let (variant, inner) = take_single_bson_entry(document, "read result")?;
        match variant.as_str() {
            "Records" => {
                let Bson::Array(items) = inner else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "ReadResult::Records must be a BSON array",
                    ));
                };
                let mut records = Vec::with_capacity(items.len());
                for item in items {
                    records.push(DocumentValue::try_from_bson(item)?);
                }
                Ok(Self::Records(records))
            }
            "Page" => {
                let Bson::Document(mut page_doc) = inner else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "ReadResult::Page must be a BSON document",
                    ));
                };
                let records_bson = take_required_bson_field(&mut page_doc, "records", "Page")?;
                let pagination_bson =
                    take_required_bson_field(&mut page_doc, "pagination", "Page")?;
                reject_extra_bson_fields(&page_doc, "Page")?;
                let Bson::Array(items) = records_bson else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "PaginatedReadResult.records must be a BSON array",
                    ));
                };
                let mut records = Vec::with_capacity(items.len());
                for item in items {
                    records.push(DocumentValue::try_from_bson(item)?);
                }
                let pagination: PaginationMetadata = deserialize_struct_from_bson(pagination_bson)?;
                Ok(Self::Page(PaginatedReadResult {
                    records,
                    pagination,
                }))
            }
            "Record" => match inner {
                Bson::Null => Ok(Self::Record(None)),
                other => Ok(Self::Record(Some(DocumentValue::try_from_bson(other)?))),
            },
            "Pointers" => Ok(Self::Pointers(deserialize_struct_from_bson(inner)?)),
            "Exists" => match inner {
                Bson::Boolean(exists) => Ok(Self::Exists(exists)),
                _ => Err(Error::new(
                    ErrorKind::InvalidData,
                    "ReadResult::Exists must be a BSON boolean",
                )),
            },
            "Unchanged" => {
                let Bson::Document(mut unchanged) = inner else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "ReadResult::Unchanged must be a BSON document",
                    ));
                };
                let source_id = take_required_bson_field(&mut unchanged, "source_id", "Unchanged")?;
                let revision = take_required_bson_field(&mut unchanged, "revision", "Unchanged")?;
                reject_extra_bson_fields(&unchanged, "Unchanged")?;
                let Bson::String(source_id) = source_id else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "ReadResult::Unchanged.source_id must be a string",
                    ));
                };
                let revision = match revision {
                    Bson::Int64(value) if value >= 0 => value as u64,
                    Bson::Int32(value) if value >= 0 => value as u64,
                    _ => {
                        return Err(Error::new(
                            ErrorKind::InvalidData,
                            "ReadResult::Unchanged.revision must be a non-negative integer",
                        ));
                    }
                };
                Ok(Self::Unchanged {
                    source_id,
                    revision,
                })
            }
            other => Err(Error::new(
                ErrorKind::InvalidData,
                format!("Unsupported ReadResult variant '{other}'"),
            )),
        }
    }
}

fn expect_bool(key: &str, value: &Value) -> Result<bool> {
    value.as_bool().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' must be a boolean"),
        )
    })
}

fn expect_string(key: &str, value: &Value) -> Result<String> {
    value.as_str().map(ToOwned::to_owned).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' must be a string"),
        )
    })
}

fn expect_u64(key: &str, value: &Value) -> Result<u64> {
    value.as_u64().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' must be an unsigned integer"),
        )
    })
}

fn expect_usize(key: &str, value: &Value) -> Result<usize> {
    let value = value.as_u64().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' must be an unsigned integer"),
        )
    })?;
    usize::try_from(value).map_err(|_| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' is too large for this platform"),
        )
    })
}

fn expect_string_array(key: &str, value: &Value) -> Result<Vec<String>> {
    let Value::Array(items) = value else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("operation option '{key}' must be an array of strings"),
        ));
    };
    let mut strings = Vec::new();
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("operation option '{key}' must contain only strings"),
            ));
        };
        strings.push(s.to_string());
    }
    Ok(strings)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactMode {
    Vacuum,
    Migrate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactRequest {
    Drawer {
        drawer_name: String,
        mode: CompactMode,
    },
}

impl CompactRequest {
    pub fn drawer(drawer_name: impl Into<String>) -> Self {
        Self::Drawer {
            drawer_name: drawer_name.into(),
            mode: CompactMode::Vacuum,
        }
    }

    pub fn drawer_with_mode(drawer_name: impl Into<String>, mode: CompactMode) -> Self {
        Self::Drawer {
            drawer_name: drawer_name.into(),
            mode,
        }
    }
}

impl From<&str> for CompactRequest {
    fn from(drawer_name: &str) -> Self {
        Self::drawer(drawer_name)
    }
}

impl From<String> for CompactRequest {
    fn from(drawer_name: String) -> Self {
        Self::drawer(drawer_name)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CreateRequest {
    Wardrobe {
        wardrobe_name: String,
    },
    Bay {
        wardrobe_name: String,
        bay_name: String,
    },
    Drawer {
        wardrobe_name: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay_name: String,
        drawer_name: String,
    },
    TenantRoute {
        tenant_id: String,
        wardrobe_name: String,
        location: String,
    },
    User {
        payload: Value,
    },
}

impl CreateRequest {
    pub fn wardrobe(wardrobe_name: impl Into<String>) -> Self {
        Self::Wardrobe {
            wardrobe_name: wardrobe_name.into(),
        }
    }

    pub fn bay(wardrobe_name: impl Into<String>, bay_name: impl Into<String>) -> Self {
        Self::Bay {
            wardrobe_name: wardrobe_name.into(),
            bay_name: bay_name.into(),
        }
    }

    pub fn drawer(
        wardrobe_name: impl Into<String>,
        bay_name: impl IntoBayName,
        drawer_name: impl Into<String>,
    ) -> Self {
        Self::Drawer {
            wardrobe_name: wardrobe_name.into(),
            bay_name: bay_name.into_bay_name(),
            drawer_name: drawer_name.into(),
        }
    }

    pub fn tenant_route(
        tenant_id: impl Into<String>,
        wardrobe_name: impl Into<String>,
        location: impl Into<String>,
    ) -> Self {
        Self::TenantRoute {
            tenant_id: tenant_id.into(),
            wardrobe_name: wardrobe_name.into(),
            location: location.into(),
        }
    }

    pub fn user(payload: Value) -> Self {
        Self::User { payload }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CreateResult {
    StorageInventory(StorageInventory),
    Admin(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AlterRequest {
    SchemaRule {
        drawer_name: String,
        action: String,
        kind: String,
        field_name: String,
        payload: Value,
    },
}

impl AlterRequest {
    pub fn schema_rule(
        drawer_name: impl Into<String>,
        action: impl Into<String>,
        kind: impl Into<String>,
        field_name: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self::SchemaRule {
            drawer_name: drawer_name.into(),
            action: action.into(),
            kind: kind.into(),
            field_name: field_name.into(),
            payload,
        }
    }

    pub fn relationship(
        drawer_name: impl Into<String>,
        field_name: impl Into<String>,
        target_drawer: impl Into<String>,
    ) -> Self {
        Self::schema_rule(
            drawer_name,
            "add",
            "relationship",
            field_name,
            serde_json::json!({
                "type": "M:1",
                "target_drawer": target_drawer.into()
            }),
        )
    }

    pub fn relationship_with_options(
        drawer_name: impl Into<String>,
        field_name: impl Into<String>,
        target_drawer: impl Into<String>,
        inverse_tracking: bool,
    ) -> Self {
        Self::schema_rule(
            drawer_name,
            "add",
            "relationship",
            field_name,
            serde_json::json!({
                "type": "M:1",
                "target_drawer": target_drawer.into(),
                "inverse_tracking": inverse_tracking
            }),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DropRequest {
    Wardrobe {
        wardrobe_name: String,
    },
    Bay {
        wardrobe_name: String,
        bay_name: String,
    },
    Drawer {
        wardrobe_name: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay_name: String,
        drawer_name: String,
    },
    SchemaRule {
        drawer_name: String,
        kind: String,
        field_name: String,
        payload: Value,
    },
    User {
        username: String,
    },
}

impl DropRequest {
    pub fn wardrobe(wardrobe_name: impl Into<String>) -> Self {
        Self::Wardrobe {
            wardrobe_name: wardrobe_name.into(),
        }
    }

    pub fn bay(wardrobe_name: impl Into<String>, bay_name: impl Into<String>) -> Self {
        Self::Bay {
            wardrobe_name: wardrobe_name.into(),
            bay_name: bay_name.into(),
        }
    }

    pub fn drawer(
        wardrobe_name: impl Into<String>,
        bay_name: impl IntoBayName,
        drawer_name: impl Into<String>,
    ) -> Self {
        Self::Drawer {
            wardrobe_name: wardrobe_name.into(),
            bay_name: bay_name.into_bay_name(),
            drawer_name: drawer_name.into(),
        }
    }

    pub fn schema_rule(
        drawer_name: impl Into<String>,
        kind: impl Into<String>,
        field_name: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self::SchemaRule {
            drawer_name: drawer_name.into(),
            kind: kind.into(),
            field_name: field_name.into(),
            payload,
        }
    }

    pub fn user(username: impl Into<String>) -> Self {
        Self::User {
            username: username.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub username: String,
    pub permission_scope: String,
    pub scope: Option<PermissionScopeDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionScopeDescriptor {
    pub path: String,
    pub rights: String,
}

impl PermissionRequest {
    pub fn new(username: impl Into<String>, permission_scope: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            permission_scope: permission_scope.into(),
            scope: None,
        }
    }

    pub fn with_scope(
        username: impl Into<String>,
        permission_scope: impl Into<String>,
        path: impl Into<String>,
        rights: impl Into<String>,
    ) -> Self {
        Self {
            username: username.into(),
            permission_scope: permission_scope.into(),
            scope: Some(PermissionScopeDescriptor {
                path: path.into(),
                rights: rights.into(),
            }),
        }
    }

    pub fn into_payload(self) -> Value {
        let mut payload = serde_json::json!({
            "username": self.username,
            "permission_scope": self.permission_scope,
        });
        if let Some(scope) = self.scope {
            payload["scope"] = serde_json::json!({
                "path": scope.path,
                "rights": scope.rights,
            });
        }
        payload
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StatusRequest {
    Tenants,
    Wardrobes,
    Bays {
        wardrobe_name: String,
    },
    Drawers {
        wardrobe_name: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay_name: String,
    },
    Wal {
        wardrobe_name: Option<String>,
    },
    Storage,
    Path {
        path: String,
    },
    DrawerNames,
    CachedDrawerCount,
    Revisions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Cache {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

impl StatusRequest {
    pub fn access_requirement(&self) -> CommandAccess {
        match self {
            Self::Tenants => CommandAccess::STATUS_TENANTS,
            Self::Wardrobes => CommandAccess::STATUS_WARDROBES,
            Self::Bays { .. } => CommandAccess::STATUS_BAYS,
            Self::Drawers { .. } => CommandAccess::STATUS_DRAWERS,
            Self::Wal { .. } => CommandAccess::STATUS_WAL,
            Self::Storage => CommandAccess::STATUS_STORAGE,
            Self::Path { .. } => CommandAccess::STATUS_PATH,
            Self::DrawerNames => CommandAccess::STATUS_DRAWER_NAMES,
            Self::CachedDrawerCount => CommandAccess::STATUS_CACHED_DRAWER_COUNT,
            Self::Revisions { .. } => CommandAccess::STATUS_REVISIONS,
            Self::Cache { .. } => CommandAccess::STATUS_CACHE,
        }
    }

    pub fn tenants() -> TypedStatusRequest<Vec<String>> {
        TypedStatusRequest::new(Self::Tenants)
    }

    pub fn wardrobes() -> TypedStatusRequest<Vec<StorageInventory>> {
        TypedStatusRequest::new(Self::Wardrobes)
    }

    pub fn bays(wardrobe_name: impl Into<String>) -> TypedStatusRequest<Vec<String>> {
        TypedStatusRequest::new(Self::Bays {
            wardrobe_name: wardrobe_name.into(),
        })
    }

    pub fn drawers(
        wardrobe_name: impl Into<String>,
        bay_name: impl IntoBayName,
    ) -> TypedStatusRequest<Vec<StorageInventory>> {
        TypedStatusRequest::new(Self::Drawers {
            wardrobe_name: wardrobe_name.into(),
            bay_name: bay_name.into_bay_name(),
        })
    }

    pub fn wal(wardrobe_name: Option<impl Into<String>>) -> TypedStatusRequest<WalVerification> {
        TypedStatusRequest::new(Self::Wal {
            wardrobe_name: wardrobe_name.map(Into::into),
        })
    }

    pub fn storage() -> TypedStatusRequest<StorageDiagnosis> {
        TypedStatusRequest::new(Self::Storage)
    }

    pub fn path(path: impl Into<String>) -> TypedStatusRequest<CheckReport> {
        TypedStatusRequest::new(Self::Path { path: path.into() })
    }

    pub fn drawer_names() -> TypedStatusRequest<Vec<String>> {
        TypedStatusRequest::new(Self::DrawerNames)
    }

    pub fn cached_drawer_count() -> TypedStatusRequest<usize> {
        TypedStatusRequest::new(Self::CachedDrawerCount)
    }

    pub fn revisions(path: Option<impl Into<String>>) -> TypedStatusRequest<Value> {
        TypedStatusRequest::new(Self::Revisions {
            path: path.map(Into::into),
        })
    }

    pub fn cache(path: Option<impl Into<String>>) -> TypedStatusRequest<Value> {
        TypedStatusRequest::new(Self::Cache {
            path: path.map(Into::into),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypedStatusRequest<T> {
    request: StatusRequest,
    output: PhantomData<fn() -> T>,
}

impl<T> TypedStatusRequest<T> {
    fn new(request: StatusRequest) -> Self {
        Self {
            request,
            output: PhantomData,
        }
    }

    pub fn into_request(self) -> StatusRequest {
        self.request
    }
}

impl<T> From<TypedStatusRequest<T>> for StatusRequest {
    fn from(request: TypedStatusRequest<T>) -> Self {
        request.into_request()
    }
}

pub trait StatusRequestOutput {
    type Output;

    fn into_status_request(self) -> StatusRequest;
    fn decode_status_payload(payload: Value) -> Result<Self::Output>;
}

impl<T> StatusRequestOutput for TypedStatusRequest<T>
where
    T: DeserializeOwned,
{
    type Output = T;

    fn into_status_request(self) -> StatusRequest {
        self.into_request()
    }

    fn decode_status_payload(payload: Value) -> Result<Self::Output> {
        serde_json::from_value(payload).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Wardrobe status returned an invalid payload: {error}"),
            )
        })
    }
}

impl StatusRequestOutput for StatusRequest {
    type Output = Value;

    fn into_status_request(self) -> StatusRequest {
        self
    }

    fn decode_status_payload(payload: Value) -> Result<Self::Output> {
        Ok(payload)
    }
}

#[doc(hidden)]
pub fn encode_status_payload<T>(payload: T) -> Result<Value>
where
    T: Serialize,
{
    serde_json::to_value(payload).map_err(|error| {
        Error::new(
            ErrorKind::InvalidData,
            format!("Failed to serialize Wardrobe status payload: {error}"),
        )
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchResult {
    pub results: Vec<CommandResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionStatus {
    Active,
    Committed,
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionResult {
    pub transaction_id: String,
    pub status: TransactionStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Upsert {
        payload: DocumentValue,
        filter: OperationFilter,
        options: OperationOptions,
    },
    Read {
        filter: OperationFilter,
        options: OperationOptions,
    },
    Delete {
        filter: OperationFilter,
        options: OperationOptions,
    },
    Inspect {
        filter: OperationFilter,
        options: OperationOptions,
    },
    Count {
        filter: OperationFilter,
        options: OperationOptions,
    },
    Compact(CompactRequest),
    Create(CreateRequest),
    Alter(AlterRequest),
    Drop(DropRequest),
    Backup {
        source_path: String,
    },
    Restore {
        destination_path: String,
        archive: BackupArchive,
    },
    Grant(PermissionRequest),
    Revoke(PermissionRequest),
    Status(StatusRequest),
    Batch {
        commands: Vec<Command>,
    },
    BeginTransaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<StorageScope>,
    },
    ExecuteInTransaction {
        transaction_id: String,
        command: Box<Command>,
    },
    CommitTransaction {
        transaction_id: String,
    },
    RollbackTransaction {
        transaction_id: String,
    },
    ExecuteForTenant {
        tenant_id: String,
        wardrobe_name: String,
        #[serde(deserialize_with = "deserialize_bay_name")]
        bay_name: String,
        command: Box<Command>,
    },
    Execute {
        coordinate: StorageCoordinate,
        command: Box<Command>,
    },
    ExecuteInScope {
        scope: StorageScope,
        command: Box<Command>,
    },
}

impl Command {
    pub fn access_requirement(&self) -> CommandAccess {
        match self {
            Self::Read { .. } => CommandAccess::READ,
            Self::Inspect { .. } => CommandAccess::INSPECT,
            Self::Count { .. } => CommandAccess::COUNT,
            Self::Backup { .. } => CommandAccess::BACKUP,
            Self::Upsert { .. } => CommandAccess::UPSERT,
            Self::Delete { .. } => CommandAccess::DELETE,
            Self::Create(_) => CommandAccess::CREATE,
            Self::Alter(_) => CommandAccess::ALTER,
            Self::Drop(_) => CommandAccess::DROP,
            Self::Compact(_) => CommandAccess::COMPACT,
            Self::Restore { .. } => CommandAccess::RESTORE,
            Self::Grant(_) => CommandAccess::GRANT,
            Self::Revoke(_) => CommandAccess::REVOKE,
            Self::Status(request) => request.access_requirement(),
            Self::Batch { commands } => {
                if commands
                    .iter()
                    .any(|command| command.access_requirement().required_mode() == AccessMode::ReadWrite)
                {
                    CommandAccess::BATCH
                } else {
                    CommandAccess::BATCH_READ
                }
            }
            Self::BeginTransaction { .. }
            | Self::CommitTransaction { .. }
            | Self::RollbackTransaction { .. } => CommandAccess::TRANSACTION,
            Self::ExecuteInTransaction { command, .. } => {
                if command.access_requirement().required_mode() == AccessMode::ReadWrite {
                    CommandAccess::TRANSACTION
                } else {
                    command.access_requirement()
                }
            }
            Self::Execute { command, .. }
            | Self::ExecuteInScope { command, .. }
            | Self::ExecuteForTenant { command, .. } => command.access_requirement(),
        }
    }

    pub fn validate_access_mode(&self, configured_mode: AccessMode) -> Result<()> {
        self.access_requirement().validate(configured_mode)
    }

    pub fn contains_binary(&self) -> bool {
        match self {
            Self::Upsert {
                payload, filter, ..
            } => payload.contains_binary() || filter.contains_binary(),
            Self::Read { filter, .. }
            | Self::Delete { filter, .. }
            | Self::Inspect { filter, .. }
            | Self::Count { filter, .. } => filter.contains_binary(),
            Self::Batch { commands } => commands.iter().any(Self::contains_binary),
            Self::ExecuteInTransaction { command, .. }
            | Self::Execute { command, .. }
            | Self::ExecuteInScope { command, .. }
            | Self::ExecuteForTenant { command, .. } => command.contains_binary(),
            _ => false,
        }
    }

    pub fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).map_err(|error| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Failed to deserialize JSON command: {error}"),
            )
        })
    }

    pub fn to_json_vec(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Failed to serialize command to JSON: {error}"),
            )
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match normalize_payload_bytes(bytes)? {
            NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            NormalizedPayload::Json(value) => {
                let doc_value = DocumentValue::from_json_value(value)?;
                Self::from_document_value(doc_value)
            }
        }
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = parse_json_str(json, false)?;
        let doc_value = DocumentValue::from_json_value(value)?;
        Self::from_document_value(doc_value)
    }

    pub fn from_bson_slice(bytes: &[u8]) -> Result<Self> {
        let document = decode_bson_document_slice(bytes)?;
        Self::from_bson_document(document)
    }

    pub fn from_bson_document(document: Document) -> Result<Self> {
        let (variant, inner) = take_single_bson_entry(document, "command")?;
        match variant.as_str() {
            "upsert" => {
                let mut fields = expect_bson_document("upsert", inner)?;
                let payload = DocumentValue::try_from_bson(take_required_bson_field(
                    &mut fields,
                    "payload",
                    "upsert",
                )?)?;
                let filter = OperationFilter::from_bson(take_required_bson_field(
                    &mut fields,
                    "filter",
                    "upsert",
                )?)?;
                let options: OperationOptions = match fields.remove("options") {
                    Some(options) => deserialize_struct_from_bson(options)?,
                    None => OperationOptions::default(),
                };
                reject_extra_bson_fields(&fields, "upsert")?;
                Ok(Self::Upsert {
                    payload,
                    filter,
                    options,
                })
            }
            "read" => {
                let (filter, options) = parse_filter_and_options("read", inner)?;
                Ok(Self::Read { filter, options })
            }
            "delete" => {
                let (filter, options) = parse_filter_and_options("delete", inner)?;
                Ok(Self::Delete { filter, options })
            }
            "inspect" => {
                let (filter, options) = parse_filter_and_options("inspect", inner)?;
                Ok(Self::Inspect { filter, options })
            }
            "count" => {
                let (filter, options) = parse_filter_and_options("count", inner)?;
                Ok(Self::Count { filter, options })
            }
            "compact" => Ok(Self::Compact(deserialize_struct_from_bson(inner)?)),
            "create" => Ok(Self::Create(deserialize_struct_from_bson(inner)?)),
            "alter" => Ok(Self::Alter(deserialize_struct_from_bson(inner)?)),
            "drop" => Ok(Self::Drop(deserialize_struct_from_bson(inner)?)),
            "backup" => {
                let mut fields = expect_bson_document("backup", inner)?;
                let source_path = expect_bson_string(
                    "source_path",
                    take_required_bson_field(&mut fields, "source_path", "backup")?,
                )?;
                reject_extra_bson_fields(&fields, "backup")?;
                Ok(Self::Backup { source_path })
            }
            "restore" => {
                let mut fields = expect_bson_document("restore", inner)?;
                let destination_path = expect_bson_string(
                    "destination_path",
                    take_required_bson_field(&mut fields, "destination_path", "restore")?,
                )?;
                let archive: BackupArchive = deserialize_struct_from_bson(
                    take_required_bson_field(&mut fields, "archive", "restore")?,
                )?;
                reject_extra_bson_fields(&fields, "restore")?;
                Ok(Self::Restore {
                    destination_path,
                    archive,
                })
            }
            "grant" => Ok(Self::Grant(deserialize_struct_from_bson(inner)?)),
            "revoke" => Ok(Self::Revoke(deserialize_struct_from_bson(inner)?)),
            "status" => Ok(Self::Status(deserialize_struct_from_bson(inner)?)),
            "batch" => {
                let mut fields = expect_bson_document("batch", inner)?;
                let Bson::Array(raw_commands) =
                    take_required_bson_field(&mut fields, "commands", "batch")?
                else {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Command::Batch commands must be a BSON array",
                    ));
                };
                reject_extra_bson_fields(&fields, "batch")?;
                let mut commands = Vec::with_capacity(raw_commands.len());
                for item in raw_commands {
                    let doc = expect_bson_document("batch command", item)?;
                    commands.push(Self::from_bson_document(doc)?);
                }
                Ok(Self::Batch { commands })
            }
            "begin_transaction" => {
                let mut fields = match inner {
                    Bson::Null => Document::new(),
                    other => expect_bson_document("begin_transaction", other)?,
                };
                let scope = match fields.remove("scope") {
                    Some(Bson::Null) | None => None,
                    Some(value) => Some(deserialize_struct_from_bson(value)?),
                };
                reject_extra_bson_fields(&fields, "begin_transaction")?;
                Ok(Self::BeginTransaction { scope })
            }
            "execute_in_transaction" => {
                let mut fields = expect_bson_document("execute_in_transaction", inner)?;
                let transaction_id = expect_bson_string(
                    "transaction_id",
                    take_required_bson_field(
                        &mut fields,
                        "transaction_id",
                        "execute_in_transaction",
                    )?,
                )?;
                let command_doc = expect_bson_document(
                    "command",
                    take_required_bson_field(&mut fields, "command", "execute_in_transaction")?,
                )?;
                reject_extra_bson_fields(&fields, "execute_in_transaction")?;
                Ok(Self::ExecuteInTransaction {
                    transaction_id,
                    command: Box::new(Self::from_bson_document(command_doc)?),
                })
            }
            "commit_transaction" => {
                let mut fields = expect_bson_document("commit_transaction", inner)?;
                let transaction_id = expect_bson_string(
                    "transaction_id",
                    take_required_bson_field(&mut fields, "transaction_id", "commit_transaction")?,
                )?;
                reject_extra_bson_fields(&fields, "commit_transaction")?;
                Ok(Self::CommitTransaction { transaction_id })
            }
            "rollback_transaction" => {
                let mut fields = expect_bson_document("rollback_transaction", inner)?;
                let transaction_id = expect_bson_string(
                    "transaction_id",
                    take_required_bson_field(
                        &mut fields,
                        "transaction_id",
                        "rollback_transaction",
                    )?,
                )?;
                reject_extra_bson_fields(&fields, "rollback_transaction")?;
                Ok(Self::RollbackTransaction { transaction_id })
            }
            "execute_for_tenant" => {
                let mut fields = expect_bson_document("execute_for_tenant", inner)?;
                let tenant_id = expect_bson_string(
                    "tenant_id",
                    take_required_bson_field(&mut fields, "tenant_id", "execute_for_tenant")?,
                )?;
                let wardrobe_name = expect_bson_string(
                    "wardrobe_name",
                    take_required_bson_field(&mut fields, "wardrobe_name", "execute_for_tenant")?,
                )?;
                let bay_name = match take_required_bson_field(
                    &mut fields,
                    "bay_name",
                    "execute_for_tenant",
                )? {
                    Bson::Null => String::new(),
                    value => expect_bson_string("bay_name", value)?,
                };
                let command_doc = expect_bson_document(
                    "command",
                    take_required_bson_field(&mut fields, "command", "execute_for_tenant")?,
                )?;
                reject_extra_bson_fields(&fields, "execute_for_tenant")?;
                Ok(Self::ExecuteForTenant {
                    tenant_id,
                    wardrobe_name,
                    bay_name,
                    command: Box::new(Self::from_bson_document(command_doc)?),
                })
            }
            "execute" => {
                let mut fields = expect_bson_document("execute", inner)?;
                let coordinate: StorageCoordinate = deserialize_struct_from_bson(
                    take_required_bson_field(&mut fields, "coordinate", "execute")?,
                )?;
                let command_doc = expect_bson_document(
                    "command",
                    take_required_bson_field(&mut fields, "command", "execute")?,
                )?;
                reject_extra_bson_fields(&fields, "execute")?;
                Ok(Self::Execute {
                    coordinate,
                    command: Box::new(Self::from_bson_document(command_doc)?),
                })
            }
            "execute_in_scope" => {
                let mut fields = expect_bson_document("execute_in_scope", inner)?;
                let scope: StorageScope = deserialize_struct_from_bson(take_required_bson_field(
                    &mut fields,
                    "scope",
                    "execute_in_scope",
                )?)?;
                let command_doc = expect_bson_document(
                    "command",
                    take_required_bson_field(&mut fields, "command", "execute_in_scope")?,
                )?;
                reject_extra_bson_fields(&fields, "execute_in_scope")?;
                Ok(Self::ExecuteInScope {
                    scope,
                    command: Box::new(Self::from_bson_document(command_doc)?),
                })
            }
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Unsupported command variant '{other}'"),
            )),
        }
    }

    pub fn to_bson_document(&self) -> Result<Document> {
        let mut root = Document::new();
        match self {
            Self::Upsert {
                payload,
                filter,
                options,
            } => {
                let mut body = Document::new();
                body.insert("payload", payload.to_bson()?);
                body.insert("filter", filter.to_bson()?);
                body.insert("options", serialize_struct_to_bson(options)?);
                root.insert("upsert", Bson::Document(body));
            }
            Self::Read { filter, options } => {
                root.insert("read", encode_filter_and_options(filter, options)?);
            }
            Self::Delete { filter, options } => {
                root.insert("delete", encode_filter_and_options(filter, options)?);
            }
            Self::Inspect { filter, options } => {
                root.insert("inspect", encode_filter_and_options(filter, options)?);
            }
            Self::Count { filter, options } => {
                root.insert("count", encode_filter_and_options(filter, options)?);
            }
            Self::Compact(request) => {
                root.insert("compact", serialize_struct_to_bson(request)?);
            }
            Self::Create(request) => {
                root.insert("create", serialize_struct_to_bson(request)?);
            }
            Self::Alter(request) => {
                root.insert("alter", serialize_struct_to_bson(request)?);
            }
            Self::Drop(request) => {
                root.insert("drop", serialize_struct_to_bson(request)?);
            }
            Self::Backup { source_path } => {
                let mut body = Document::new();
                body.insert("source_path", Bson::String(source_path.clone()));
                root.insert("backup", Bson::Document(body));
            }
            Self::Restore {
                destination_path,
                archive,
            } => {
                let mut body = Document::new();
                body.insert("destination_path", Bson::String(destination_path.clone()));
                body.insert("archive", serialize_struct_to_bson(archive)?);
                root.insert("restore", Bson::Document(body));
            }
            Self::Grant(request) => {
                root.insert("grant", serialize_struct_to_bson(request)?);
            }
            Self::Revoke(request) => {
                root.insert("revoke", serialize_struct_to_bson(request)?);
            }
            Self::Status(request) => {
                root.insert("status", serialize_struct_to_bson(request)?);
            }
            Self::Batch { commands } => {
                let mut encoded = Vec::with_capacity(commands.len());
                for command in commands {
                    encoded.push(Bson::Document(command.to_bson_document()?));
                }
                let mut body = Document::new();
                body.insert("commands", Bson::Array(encoded));
                root.insert("batch", Bson::Document(body));
            }
            Self::BeginTransaction { scope } => {
                let mut body = Document::new();
                if let Some(scope) = scope {
                    body.insert("scope", serialize_struct_to_bson(scope)?);
                }
                root.insert("begin_transaction", Bson::Document(body));
            }
            Self::ExecuteInTransaction {
                transaction_id,
                command,
            } => {
                let mut body = Document::new();
                body.insert("transaction_id", Bson::String(transaction_id.clone()));
                body.insert("command", Bson::Document(command.to_bson_document()?));
                root.insert("execute_in_transaction", Bson::Document(body));
            }
            Self::CommitTransaction { transaction_id } => {
                let mut body = Document::new();
                body.insert("transaction_id", Bson::String(transaction_id.clone()));
                root.insert("commit_transaction", Bson::Document(body));
            }
            Self::RollbackTransaction { transaction_id } => {
                let mut body = Document::new();
                body.insert("transaction_id", Bson::String(transaction_id.clone()));
                root.insert("rollback_transaction", Bson::Document(body));
            }
            Self::ExecuteForTenant {
                tenant_id,
                wardrobe_name,
                bay_name,
                command,
            } => {
                let mut body = Document::new();
                body.insert("tenant_id", Bson::String(tenant_id.clone()));
                body.insert("wardrobe_name", Bson::String(wardrobe_name.clone()));
                body.insert("bay_name", Bson::String(bay_name.clone()));
                body.insert("command", Bson::Document(command.to_bson_document()?));
                root.insert("execute_for_tenant", Bson::Document(body));
            }
            Self::Execute {
                coordinate,
                command,
            } => {
                let mut body = Document::new();
                body.insert("coordinate", serialize_struct_to_bson(coordinate)?);
                body.insert("command", Bson::Document(command.to_bson_document()?));
                root.insert("execute", Bson::Document(body));
            }
            Self::ExecuteInScope { scope, command } => {
                let mut body = Document::new();
                body.insert("scope", serialize_struct_to_bson(scope)?);
                body.insert("command", Bson::Document(command.to_bson_document()?));
                root.insert("execute_in_scope", Bson::Document(body));
            }
        }
        Ok(root)
    }

    pub fn to_bson_vec(&self) -> Result<Vec<u8>> {
        encode_bson_document_vec(&self.to_bson_document()?)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandResult {
    Upsert(UpsertResult),
    Read(ReadResult),
    Delete(DeleteResult),
    Inspect(InspectResult),
    Count(usize),
    Compact(VacuumReport),
    Create(CreateResult),
    Alter(Value),
    Drop(Value),
    Backup(BackupArchive),
    Restore(RestoreReport),
    Grant(Value),
    Revoke(Value),
    Status(Value),
    Batch(BatchResult),
    Transaction(TransactionResult),
}

impl CommandResult {
    pub fn to_json_vec(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Failed to serialize command result to JSON: {error}"),
            )
        })
    }

    pub fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Failed to deserialize command result from JSON: {error}"),
            )
        })
    }

    pub fn to_bson_document(&self) -> Result<Document> {
        let mut root = Document::new();
        match self {
            Self::Upsert(result) => {
                root.insert("upsert", serialize_struct_to_bson(result)?);
            }
            Self::Read(result) => {
                root.insert("read", result.to_bson()?);
            }
            Self::Delete(result) => {
                root.insert("delete", serialize_struct_to_bson(result)?);
            }
            Self::Inspect(result) => {
                root.insert("inspect", result.to_bson()?);
            }
            Self::Count(count) => {
                let count_i64 = i64::try_from(*count).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "Count exceeds standard BSON signed 64-bit integer range",
                    )
                })?;
                root.insert("count", Bson::Int64(count_i64));
            }
            Self::Compact(report) => {
                root.insert("compact", serialize_struct_to_bson(report)?);
            }
            Self::Create(result) => {
                root.insert("create", serialize_struct_to_bson(result)?);
            }
            Self::Alter(value) => {
                root.insert("alter", serialize_struct_to_bson(value)?);
            }
            Self::Drop(value) => {
                root.insert("drop", serialize_struct_to_bson(value)?);
            }
            Self::Backup(archive) => {
                root.insert("backup", serialize_struct_to_bson(archive)?);
            }
            Self::Restore(report) => {
                root.insert("restore", serialize_struct_to_bson(report)?);
            }
            Self::Grant(value) => {
                root.insert("grant", serialize_struct_to_bson(value)?);
            }
            Self::Revoke(value) => {
                root.insert("revoke", serialize_struct_to_bson(value)?);
            }
            Self::Status(value) => {
                root.insert("status", serialize_struct_to_bson(value)?);
            }
            Self::Batch(batch) => {
                let mut encoded = Vec::with_capacity(batch.results.len());
                for item in &batch.results {
                    encoded.push(Bson::Document(item.to_bson_document()?));
                }
                let mut body = Document::new();
                body.insert("results", Bson::Array(encoded));
                root.insert("batch", Bson::Document(body));
            }
            Self::Transaction(result) => {
                root.insert("transaction", serialize_struct_to_bson(result)?);
            }
        }
        Ok(root)
    }

    pub fn to_bson_vec(&self) -> Result<Vec<u8>> {
        encode_bson_document_vec(&self.to_bson_document()?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match normalize_payload_bytes(bytes)? {
            NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            NormalizedPayload::Json(value) => {
                serde_json::from_value(value).map_err(|error| {
                    Error::new(
                        ErrorKind::InvalidData,
                        format!("Failed to deserialize command result from JSON: {error}"),
                    )
                })
            }
        }
    }

    pub fn from_bson_slice(bytes: &[u8]) -> Result<Self> {
        let document = decode_bson_document_slice(bytes)?;
        Self::from_bson_document(document)
    }

    pub fn from_bson_document(document: Document) -> Result<Self> {
        let (variant, inner) = take_single_bson_entry(document, "command result")?;
        match variant.as_str() {
            "upsert" => Ok(Self::Upsert(deserialize_struct_from_bson(inner)?)),
            "read" => Ok(Self::Read(ReadResult::from_bson(inner)?)),
            "delete" => Ok(Self::Delete(deserialize_struct_from_bson(inner)?)),
            "inspect" => Ok(Self::Inspect(InspectResult::from_bson(inner)?)),
            "count" => {
                let raw = match inner {
                    Bson::Int32(value) => i64::from(value),
                    Bson::Int64(value) => value,
                    _ => {
                        return Err(Error::new(
                            ErrorKind::InvalidData,
                            "CommandResult::Count must be an integer",
                        ));
                    }
                };
                let count = usize::try_from(raw).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidData,
                        "CommandResult::Count is out of range",
                    )
                })?;
                Ok(Self::Count(count))
            }
            "compact" => Ok(Self::Compact(deserialize_struct_from_bson(inner)?)),
            "create" => Ok(Self::Create(deserialize_struct_from_bson(inner)?)),
            "alter" => Ok(Self::Alter(deserialize_struct_from_bson(inner)?)),
            "drop" => Ok(Self::Drop(deserialize_struct_from_bson(inner)?)),
            "backup" => Ok(Self::Backup(deserialize_struct_from_bson(inner)?)),
            "restore" => Ok(Self::Restore(deserialize_struct_from_bson(inner)?)),
            "grant" => Ok(Self::Grant(deserialize_struct_from_bson(inner)?)),
            "revoke" => Ok(Self::Revoke(deserialize_struct_from_bson(inner)?)),
            "status" => Ok(Self::Status(deserialize_struct_from_bson(inner)?)),
            "batch" => {
                let mut fields = expect_bson_document("batch", inner)?;
                let Bson::Array(raw_results) =
                    take_required_bson_field(&mut fields, "results", "batch")?
                else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "CommandResult::Batch results must be a BSON array",
                    ));
                };
                reject_extra_bson_fields(&fields, "batch")?;
                let mut results = Vec::with_capacity(raw_results.len());
                for item in raw_results {
                    let doc = expect_bson_document("batch result", item)?;
                    results.push(Self::from_bson_document(doc)?);
                }
                Ok(Self::Batch(BatchResult { results }))
            }
            "transaction" => Ok(Self::Transaction(deserialize_struct_from_bson(inner)?)),
            other => Err(Error::new(
                ErrorKind::InvalidData,
                format!("Unsupported CommandResult variant '{other}'"),
            )),
        }
    }

    pub fn to_document_value(&self) -> Result<DocumentValue> {
        let mut root = DocumentMap::new();
        match self {
            Self::Upsert(result) => {
                root.insert("upsert".to_string(), serialize_struct_to_document_value(result)?);
            }
            Self::Read(result) => {
                root.insert("read".to_string(), result.to_document_value()?);
            }
            Self::Delete(result) => {
                root.insert("delete".to_string(), serialize_struct_to_document_value(result)?);
            }
            Self::Inspect(result) => {
                root.insert("inspect".to_string(), result.to_document_value()?);
            }
            Self::Count(count) => {
                root.insert("count".to_string(), DocumentValue::UInt64(*count as u64));
            }
            Self::Compact(report) => {
                root.insert("compact".to_string(), serialize_struct_to_document_value(report)?);
            }
            Self::Create(result) => {
                root.insert("create".to_string(), serialize_struct_to_document_value(result)?);
            }
            Self::Alter(value) => {
                root.insert("alter".to_string(), DocumentValue::from_json_value(value.clone())?);
            }
            Self::Drop(value) => {
                root.insert("drop".to_string(), DocumentValue::from_json_value(value.clone())?);
            }
            Self::Backup(archive) => {
                root.insert("backup".to_string(), serialize_struct_to_document_value(archive)?);
            }
            Self::Restore(report) => {
                root.insert("restore".to_string(), serialize_struct_to_document_value(report)?);
            }
            Self::Grant(value) => {
                root.insert("grant".to_string(), DocumentValue::from_json_value(value.clone())?);
            }
            Self::Revoke(value) => {
                root.insert("revoke".to_string(), DocumentValue::from_json_value(value.clone())?);
            }
            Self::Status(value) => {
                root.insert("status".to_string(), DocumentValue::from_json_value(value.clone())?);
            }
            Self::Batch(batch) => {
                let mut results = Vec::with_capacity(batch.results.len());
                for item in &batch.results {
                    results.push(item.to_document_value()?);
                }
                let mut body = DocumentMap::new();
                body.insert("results".to_string(), DocumentValue::Array(results));
                root.insert("batch".to_string(), DocumentValue::Object(body));
            }
            Self::Transaction(result) => {
                root.insert(
                    "transaction".to_string(),
                    serialize_struct_to_document_value(result)?,
                );
            }
        }
        Ok(DocumentValue::Object(root))
    }
}

impl Command {
    pub fn from_document_value(value: DocumentValue) -> Result<Self> {
        let map = expect_doc_object("command", value)?;
        let (variant, inner) = take_single_doc_entry(map, "command")?;
        match variant.as_str() {
            "upsert" => {
                let mut fields = expect_doc_object("upsert", inner)?;
                let payload = take_required_doc_field(&mut fields, "payload", "upsert")?;
                let filter = OperationFilter::from_document_value(take_required_doc_field(
                    &mut fields,
                    "filter",
                    "upsert",
                )?)?;
                let options = match fields.remove("options") {
                    Some(options) => deserialize_struct_from_document_value(options)?,
                    None => OperationOptions::default(),
                };
                reject_extra_doc_fields(&fields, "upsert")?;
                Ok(Self::Upsert {
                    payload,
                    filter,
                    options,
                })
            }
            "read" => {
                let (filter, options) = parse_doc_filter_and_options("read", inner)?;
                Ok(Self::Read { filter, options })
            }
            "delete" => {
                let (filter, options) = parse_doc_filter_and_options("delete", inner)?;
                Ok(Self::Delete { filter, options })
            }
            "inspect" => {
                let (filter, options) = parse_doc_filter_and_options("inspect", inner)?;
                Ok(Self::Inspect { filter, options })
            }
            "count" => {
                let (filter, options) = parse_doc_filter_and_options("count", inner)?;
                Ok(Self::Count { filter, options })
            }
            "compact" => Ok(Self::Compact(deserialize_struct_from_document_value(inner)?)),
            "create" => Ok(Self::Create(deserialize_struct_from_document_value(inner)?)),
            "alter" => Ok(Self::Alter(deserialize_struct_from_document_value(inner)?)),
            "drop" => Ok(Self::Drop(deserialize_struct_from_document_value(inner)?)),
            "backup" => {
                let mut fields = expect_doc_object("backup", inner)?;
                let source_path = expect_doc_string(
                    "source_path",
                    take_required_doc_field(&mut fields, "source_path", "backup")?,
                )?;
                reject_extra_doc_fields(&fields, "backup")?;
                Ok(Self::Backup { source_path })
            }
            "restore" => {
                let mut fields = expect_doc_object("restore", inner)?;
                let destination_path = expect_doc_string(
                    "destination_path",
                    take_required_doc_field(&mut fields, "destination_path", "restore")?,
                )?;
                let archive: BackupArchive = deserialize_struct_from_document_value(
                    take_required_doc_field(&mut fields, "archive", "restore")?,
                )?;
                reject_extra_doc_fields(&fields, "restore")?;
                Ok(Self::Restore {
                    destination_path,
                    archive,
                })
            }
            "grant" => Ok(Self::Grant(deserialize_struct_from_document_value(inner)?)),
            "revoke" => Ok(Self::Revoke(deserialize_struct_from_document_value(inner)?)),
            "status" => Ok(Self::Status(deserialize_struct_from_document_value(inner)?)),
            "batch" => {
                let mut fields = expect_doc_object("batch", inner)?;
                let DocumentValue::Array(raw_commands) =
                    take_required_doc_field(&mut fields, "commands", "batch")?
                else {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Command::Batch commands must be an array",
                    ));
                };
                reject_extra_doc_fields(&fields, "batch")?;
                let mut commands = Vec::with_capacity(raw_commands.len());
                for item in raw_commands {
                    commands.push(Self::from_document_value(item)?);
                }
                Ok(Self::Batch { commands })
            }
            "begin_transaction" => {
                let mut fields = match inner {
                    DocumentValue::Null => DocumentMap::new(),
                    other => expect_doc_object("begin_transaction", other)?,
                };
                let scope = match fields.remove("scope") {
                    Some(DocumentValue::Null) | None => None,
                    Some(value) => Some(deserialize_struct_from_document_value(value)?),
                };
                reject_extra_doc_fields(&fields, "begin_transaction")?;
                Ok(Self::BeginTransaction { scope })
            }
            "execute_in_transaction" => {
                let mut fields = expect_doc_object("execute_in_transaction", inner)?;
                let transaction_id = expect_doc_string(
                    "transaction_id",
                    take_required_doc_field(
                        &mut fields,
                        "transaction_id",
                        "execute_in_transaction",
                    )?,
                )?;
                let command_value =
                    take_required_doc_field(&mut fields, "command", "execute_in_transaction")?;
                reject_extra_doc_fields(&fields, "execute_in_transaction")?;
                Ok(Self::ExecuteInTransaction {
                    transaction_id,
                    command: Box::new(Self::from_document_value(command_value)?),
                })
            }
            "commit_transaction" => {
                let mut fields = expect_doc_object("commit_transaction", inner)?;
                let transaction_id = expect_doc_string(
                    "transaction_id",
                    take_required_doc_field(&mut fields, "transaction_id", "commit_transaction")?,
                )?;
                reject_extra_doc_fields(&fields, "commit_transaction")?;
                Ok(Self::CommitTransaction { transaction_id })
            }
            "rollback_transaction" => {
                let mut fields = expect_doc_object("rollback_transaction", inner)?;
                let transaction_id = expect_doc_string(
                    "transaction_id",
                    take_required_doc_field(
                        &mut fields,
                        "transaction_id",
                        "rollback_transaction",
                    )?,
                )?;
                reject_extra_doc_fields(&fields, "rollback_transaction")?;
                Ok(Self::RollbackTransaction { transaction_id })
            }
            "execute_for_tenant" => {
                let mut fields = expect_doc_object("execute_for_tenant", inner)?;
                let tenant_id = expect_doc_string(
                    "tenant_id",
                    take_required_doc_field(&mut fields, "tenant_id", "execute_for_tenant")?,
                )?;
                let wardrobe_name = expect_doc_string(
                    "wardrobe_name",
                    take_required_doc_field(&mut fields, "wardrobe_name", "execute_for_tenant")?,
                )?;
                let bay_name = match take_required_doc_field(
                    &mut fields,
                    "bay_name",
                    "execute_for_tenant",
                )? {
                    DocumentValue::Null => String::new(),
                    value => expect_doc_string("bay_name", value)?,
                };
                let command_value =
                    take_required_doc_field(&mut fields, "command", "execute_for_tenant")?;
                reject_extra_doc_fields(&fields, "execute_for_tenant")?;
                Ok(Self::ExecuteForTenant {
                    tenant_id,
                    wardrobe_name,
                    bay_name,
                    command: Box::new(Self::from_document_value(command_value)?),
                })
            }
            "execute" => {
                let mut fields = expect_doc_object("execute", inner)?;
                let coordinate: StorageCoordinate = deserialize_struct_from_document_value(
                    take_required_doc_field(&mut fields, "coordinate", "execute")?,
                )?;
                let command_value = take_required_doc_field(&mut fields, "command", "execute")?;
                reject_extra_doc_fields(&fields, "execute")?;
                Ok(Self::Execute {
                    coordinate,
                    command: Box::new(Self::from_document_value(command_value)?),
                })
            }
            "execute_in_scope" => {
                let mut fields = expect_doc_object("execute_in_scope", inner)?;
                let scope: StorageScope = deserialize_struct_from_document_value(
                    take_required_doc_field(&mut fields, "scope", "execute_in_scope")?,
                )?;
                let command_value =
                    take_required_doc_field(&mut fields, "command", "execute_in_scope")?;
                reject_extra_doc_fields(&fields, "execute_in_scope")?;
                Ok(Self::ExecuteInScope {
                    scope,
                    command: Box::new(Self::from_document_value(command_value)?),
                })
            }
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Unsupported command variant '{other}'"),
            )),
        }
    }
}

impl OperationFilter {
    pub(crate) fn from_document_value(value: DocumentValue) -> Result<Self> {
        match value {
            DocumentValue::String(variant) if variant == "None" => Ok(Self::None),
            DocumentValue::Object(map) => {
                let (variant, inner) = take_single_doc_entry(map, "operation filter")?;
                match variant.as_str() {
                    "Drawer" => Ok(Self::Drawer(expect_doc_string("Drawer", inner)?)),
                    "Pointer" => Ok(Self::Pointer(expect_doc_string("Pointer", inner)?)),
                    "Query" => Ok(Self::Query(inner)),
                    "Many" => {
                        let DocumentValue::Array(items) = inner else {
                            return Err(Error::new(
                                ErrorKind::InvalidInput,
                                "OperationFilter::Many must be an array",
                            ));
                        };
                        let mut filters = Vec::with_capacity(items.len());
                        for item in items {
                            filters.push(Self::from_document_value(item)?);
                        }
                        Ok(Self::Many(filters))
                    }
                    other => Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("Unsupported operation filter variant '{other}'"),
                    )),
                }
            }
            _ => Err(Error::new(
                ErrorKind::InvalidInput,
                "Invalid operation filter representation",
            )),
        }
    }
}

impl ReadResult {
    pub(crate) fn to_document_value(&self) -> Result<DocumentValue> {
        let mut root = DocumentMap::new();
        match self {
            Self::Records(records) => {
                root.insert("Records".to_string(), DocumentValue::Array(records.clone()));
            }
            Self::Page(page) => {
                let mut body = DocumentMap::new();
                body.insert(
                    "records".to_string(),
                    DocumentValue::Array(page.records.clone()),
                );
                body.insert(
                    "pagination".to_string(),
                    serialize_struct_to_document_value(&page.pagination)?,
                );
                root.insert("Page".to_string(), DocumentValue::Object(body));
            }
            Self::Record(record) => {
                root.insert(
                    "Record".to_string(),
                    record.clone().unwrap_or(DocumentValue::Null),
                );
            }
            Self::Pointers(pointers) => {
                root.insert(
                    "Pointers".to_string(),
                    DocumentValue::Array(
                        pointers
                            .iter()
                            .cloned()
                            .map(DocumentValue::String)
                            .collect(),
                    ),
                );
            }
            Self::Exists(exists) => {
                root.insert("Exists".to_string(), DocumentValue::Bool(*exists));
            }
            Self::Unchanged {
                source_id,
                revision,
            } => {
                let mut body = DocumentMap::new();
                body.insert(
                    "source_id".to_string(),
                    DocumentValue::String(source_id.clone()),
                );
                body.insert(
                    "revision".to_string(),
                    DocumentValue::Int64(*revision as i64),
                );
                root.insert("Unchanged".to_string(), DocumentValue::Object(body));
            }
        }
        Ok(DocumentValue::Object(root))
    }
}

impl InspectResult {
    pub(crate) fn to_document_value(&self) -> Result<DocumentValue> {
        let mut root = DocumentMap::new();
        match self {
            Self::Drawer(metrics) => {
                root.insert(
                    "Drawer".to_string(),
                    serialize_struct_to_document_value(metrics)?,
                );
            }
            Self::Record(record) => {
                root.insert(
                    "Record".to_string(),
                    record.clone().unwrap_or(DocumentValue::Null),
                );
            }
            Self::Query(records) => {
                root.insert("Query".to_string(), DocumentValue::Array(records.clone()));
            }
            Self::Storage(diagnosis) => {
                root.insert(
                    "Storage".to_string(),
                    serialize_struct_to_document_value(diagnosis)?,
                );
            }
            Self::Path(report) => {
                root.insert(
                    "Path".to_string(),
                    serialize_struct_to_document_value(report)?,
                );
            }
        }
        Ok(DocumentValue::Object(root))
    }
}

fn take_single_doc_entry(map: DocumentMap, label: &str) -> Result<(String, DocumentValue)> {
    let mut entries = map.into_iter();
    let Some(first) = entries.next() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{label} object must contain exactly one entry"),
        ));
    };
    if entries.next().is_some() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{label} object must contain exactly one entry"),
        ));
    }
    Ok(first)
}

fn expect_doc_object(field: &str, value: DocumentValue) -> Result<DocumentMap> {
    match value {
        DocumentValue::Object(map) => Ok(map),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Field '{field}' must be an object"),
        )),
    }
}

fn expect_doc_string(field: &str, value: DocumentValue) -> Result<String> {
    match value {
        DocumentValue::String(string) => Ok(string),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Field '{field}' must be a string"),
        )),
    }
}

fn take_required_doc_field(
    fields: &mut DocumentMap,
    field: &str,
    context: &str,
) -> Result<DocumentValue> {
    fields.remove(field).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Missing required field '{field}' in {context}"),
        )
    })
}

fn reject_extra_doc_fields(fields: &DocumentMap, context: &str) -> Result<()> {
    if let Some(extra) = fields.keys().next() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Unexpected field '{extra}' in {context}"),
        ));
    }
    Ok(())
}

fn parse_doc_filter_and_options(
    context: &str,
    inner: DocumentValue,
) -> Result<(OperationFilter, OperationOptions)> {
    let mut fields = expect_doc_object(context, inner)?;
    let filter = OperationFilter::from_document_value(take_required_doc_field(
        &mut fields,
        "filter",
        context,
    )?)?;
    let options = match fields.remove("options") {
        Some(options) => deserialize_struct_from_document_value(options)?,
        None => OperationOptions::default(),
    };
    reject_extra_doc_fields(&fields, context)?;
    Ok((filter, options))
}

fn serialize_struct_to_document_value<T>(value: &T) -> Result<DocumentValue>
where
    T: Serialize,
{
    let json = serde_json::to_value(value).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to serialize value: {error}"),
        )
    })?;
    DocumentValue::from_json_value(json)
}

fn deserialize_struct_from_document_value<T>(value: DocumentValue) -> Result<T>
where
    T: DeserializeOwned,
{
    let json = value.to_json_value()?;
    serde_json::from_value(json).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to deserialize value: {error}"),
        )
    })
}

fn decode_bson_document_slice(bytes: &[u8]) -> Result<Document> {
    if bytes.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "BSON payload cannot be empty",
        ));
    }
    let mut cursor = Cursor::new(bytes);
    let document = Document::from_reader(&mut cursor).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid BSON payload: {error}"),
        )
    })?;
    if cursor.position() as usize != bytes.len() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "BSON payload contains trailing bytes",
        ));
    }
    Ok(document)
}

fn encode_bson_document_vec(document: &Document) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    document.to_writer(&mut bytes).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to encode BSON document: {error}"),
        )
    })?;
    Ok(bytes)
}

fn take_single_bson_entry(document: Document, label: &str) -> Result<(String, Bson)> {
    let mut entries = document.into_iter();
    let Some(first) = entries.next() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("BSON {label} document must contain exactly one entry"),
        ));
    };
    if entries.next().is_some() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("BSON {label} document must contain exactly one entry"),
        ));
    }
    Ok(first)
}

fn expect_bson_document(field: &str, value: Bson) -> Result<Document> {
    match value {
        Bson::Document(document) => Ok(document),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("BSON field '{field}' must be a document"),
        )),
    }
}

fn expect_bson_string(field: &str, value: Bson) -> Result<String> {
    match value {
        Bson::String(string) => Ok(string),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("BSON field '{field}' must be a string"),
        )),
    }
}

fn take_required_bson_field(document: &mut Document, field: &str, context: &str) -> Result<Bson> {
    document.remove(field).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Missing required BSON field '{field}' in '{context}'"),
        )
    })
}

fn reject_extra_bson_fields(document: &Document, context: &str) -> Result<()> {
    if let Some(key) = document.keys().next() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Unexpected BSON field '{key}' in '{context}'"),
        ));
    }
    Ok(())
}

fn parse_filter_and_options(
    context: &str,
    inner: Bson,
) -> Result<(OperationFilter, OperationOptions)> {
    let mut fields = expect_bson_document(context, inner)?;
    let filter = OperationFilter::from_bson(take_required_bson_field(
        &mut fields,
        "filter",
        context,
    )?)?;
    let options: OperationOptions = match fields.remove("options") {
        Some(options) => deserialize_struct_from_bson(options)?,
        None => OperationOptions::default(),
    };
    reject_extra_bson_fields(&fields, context)?;
    Ok((filter, options))
}

fn encode_filter_and_options(
    filter: &OperationFilter,
    options: &OperationOptions,
) -> Result<Bson> {
    let mut body = Document::new();
    body.insert("filter", filter.to_bson()?);
    body.insert("options", serialize_struct_to_bson(options)?);
    Ok(Bson::Document(body))
}

fn serialize_struct_to_bson<T>(value: &T) -> Result<Bson>
where
    T: Serialize,
{
    bson::to_bson(value).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to serialize value to BSON: {error}"),
        )
    })
}

fn deserialize_struct_from_bson<T>(value: Bson) -> Result<T>
where
    T: DeserializeOwned,
{
    bson::from_bson(value).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to deserialize value from BSON: {error}"),
        )
    })
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTlsConfig {
    pub ca_cert: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
}

impl ClientTlsConfig {
    pub fn new(
        ca_cert: impl Into<PathBuf>,
        client_cert: impl Into<PathBuf>,
        client_key: impl Into<PathBuf>,
    ) -> Self {
        Self {
            ca_cert: ca_cert.into(),
            client_cert: client_cert.into(),
            client_key: client_key.into(),
        }
    }

    pub fn from_profile(profile_path: impl AsRef<Path>) -> Result<Self> {
        Self::load_profile(profile_path.as_ref()).map(|(config, _)| config)
    }

    pub(crate) fn load_profile(profile_path: &Path) -> Result<(Self, Option<String>)> {
        let content = std::fs::read_to_string(profile_path)?;
        let parsed: Value = toml::from_str(&content).map_err(|err| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Invalid client profile TOML: {err}"),
            )
        })?;

        let dir = profile_path.parent().unwrap_or_else(|| Path::new("."));
        let ca_cert = resolve_path(dir, parsed.get("ca_cert").and_then(Value::as_str))?;
        let client_cert = resolve_path(dir, parsed.get("client_cert").and_then(Value::as_str))?;
        let client_key = resolve_path(dir, parsed.get("client_key").and_then(Value::as_str))?;

        let server_name = parsed
            .get("server_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok((
            Self {
                ca_cert,
                client_cert,
                client_key,
            },
            server_name,
        ))
    }
}

fn resolve_path(base_dir: &Path, raw_path: Option<&str>) -> Result<PathBuf> {
    let raw = raw_path.ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "Missing certificate path in client profile",
        )
    })?;
    let path = PathBuf::from(raw);
    // On Windows, rooted paths like "/ca.pem" or "\ca.pem" are not absolute
    // (they lack a drive letter). Treat them as already resolved so profile
    // absolute paths are not rewritten against the profile directory drive.
    if path.is_absolute() || path.has_root() {
        Ok(path)
    } else {
        Ok(base_dir.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn access_mode_defaults_to_read_write_and_uses_snake_case() {
        assert_eq!(AccessMode::default(), AccessMode::ReadWrite);
        assert_ne!(AccessMode::ReadOnly, AccessMode::ReadWrite);

        for (mode, serialized) in [
            (AccessMode::ReadOnly, r#""read_only""#),
            (AccessMode::ReadWrite, r#""read_write""#),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), serialized);
            assert_eq!(
                serde_json::from_str::<AccessMode>(serialized).unwrap(),
                mode
            );
        }

        for invalid in [r#""unknown""#, r#""ReadOnly""#, "null", "0"] {
            assert!(serde_json::from_str::<AccessMode>(invalid).is_err());
        }
    }

    #[test]
    fn access_mode_permission_matrix() {
        assert!(AccessMode::ReadOnly.permits(AccessMode::ReadOnly));
        assert!(!AccessMode::ReadOnly.permits(AccessMode::ReadWrite));
        assert!(AccessMode::ReadWrite.permits(AccessMode::ReadOnly));
        assert!(AccessMode::ReadWrite.permits(AccessMode::ReadWrite));
    }

    #[test]
    fn access_mode_rejection_wraps_a_distinct_error() {
        let error = CommandAccess::COMPACT
            .validate(AccessMode::ReadOnly)
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<AccessModeError>()),
            Some(&AccessModeError {
                operation: "compact",
                configured_mode: AccessMode::ReadOnly,
                required_mode: AccessMode::ReadWrite,
            }),
        );
        assert_eq!(
            error.to_string(),
            "compact requires ReadWrite access but the configured mode is ReadOnly",
        );
    }

    #[test]
    fn test_client_profile_parsing() {
        let temp_dir = std::env::temp_dir();
        let profile_file = temp_dir.join(format!("test_profile_{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(
            &profile_file,
            r#"
ca_cert = "ca.crt"
client_cert = "client.crt"
client_key = "client.key"
"#,
        )
        .unwrap();

        let profile = ClientTlsConfig::from_profile(&profile_file).unwrap();
        assert_eq!(profile.ca_cert, temp_dir.join("ca.crt"));
        assert_eq!(profile.client_cert, temp_dir.join("client.crt"));
        assert_eq!(profile.client_key, temp_dir.join("client.key"));

        let _ = std::fs::remove_file(profile_file);
    }

    #[test]
    fn test_client_profile_validation_errors_and_absolute_paths() {
        let temp_dir = std::env::temp_dir();
        let suffix = uuid::Uuid::new_v4();
        let invalid_profile = temp_dir.join(format!("invalid_profile_{suffix}.toml"));
        let missing_path_profile = temp_dir.join(format!("missing_path_profile_{suffix}.toml"));
        let absolute_profile = temp_dir.join(format!("absolute_profile_{suffix}.toml"));

        std::fs::write(&invalid_profile, "not = [valid").unwrap();
        assert_eq!(
            ClientTlsConfig::from_profile(&invalid_profile)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        std::fs::write(&missing_path_profile, "ca_cert = \"ca.pem\"").unwrap();
        assert_eq!(
            ClientTlsConfig::from_profile(&missing_path_profile)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        std::fs::write(
            &absolute_profile,
            "ca_cert = \"/ca.pem\"\nclient_cert = \"/client.pem\"\nclient_key = \"/client.key\"\n",
        )
        .unwrap();
        let tls = ClientTlsConfig::from_profile(&absolute_profile).unwrap();
        assert_eq!(tls.ca_cert, PathBuf::from("/ca.pem"));
        assert_eq!(tls.client_cert, PathBuf::from("/client.pem"));
        assert_eq!(tls.client_key, PathBuf::from("/client.key"));

        let _ = std::fs::remove_file(invalid_profile);
        let _ = std::fs::remove_file(missing_path_profile);
        let _ = std::fs::remove_file(absolute_profile);
    }

    fn encode_bson_doc(doc: &BsonDocument) -> Vec<u8> {
        let mut bytes = Vec::new();
        doc.to_writer(&mut bytes).expect("bson encode");
        bytes
    }

    fn make_123_byte_bson_doc(id: &str, title: &str, count: i64) -> (BsonDocument, Vec<u8>) {
        let mut base = BsonDocument::new();
        base.insert("_id", id);
        base.insert("title", title);
        base.insert("count", count);
        base.insert("pad", "");
        let base_len = encode_bson_doc(&base).len();
        assert!(base_len <= 123, "base doc length {base_len} exceeds 123");
        let pad = "p".repeat(123 - base_len);
        base.insert("pad", pad);
        let bytes = encode_bson_doc(&base);
        assert_eq!(bytes.len(), 123);
        assert_eq!(bytes[0], 0x7B);
        assert_eq!(bytes[bytes.len() - 1], 0x00);
        (base, bytes)
    }

    #[test]
    fn payload_normalizer_auto_detects_bson_including_123_byte_0x7b_prefix_and_json() {
        let (doc_123, bytes_123) = make_123_byte_bson_doc("book-123", "Brace Prefix", 7);
        assert_eq!(detect_payload_encoding(&bytes_123).unwrap(), PayloadEncoding::Bson);
        let normalized_bson = normalize_payload_bytes(&bytes_123).unwrap();
        assert_eq!(normalized_bson, NormalizedPayload::Bson(doc_123.clone()));

        let json_str = serde_json::to_string(&Bson::Document(doc_123.clone()).into_relaxed_extjson()).unwrap();
        let mut bom_json = vec![0xEF, 0xBB, 0xBF, b' ', b'\t', b'\n'];
        bom_json.extend_from_slice(json_str.as_bytes());
        assert_eq!(detect_payload_encoding(&bom_json).unwrap(), PayloadEncoding::Json);
        let normalized_json = normalize_payload_bytes(&bom_json).unwrap();
        assert_eq!(
            normalized_payload_to_json_value(normalized_bson).unwrap(),
            normalized_payload_to_json_value(normalized_json).unwrap()
        );

        let ext_json = br#"  {"_id":"b1","blob":{"$binary":{"base64":"AAEC/w==","subType":"00"}},"n":{"$numberInt":"5"}} "#;
        assert_eq!(detect_payload_encoding(ext_json).unwrap(), PayloadEncoding::Json);
        let ext_val = normalized_payload_to_json_value(normalize_payload_bytes(ext_json).unwrap()).unwrap();
        assert_eq!(ext_val["_id"], "b1");
        assert_eq!(ext_val["blob"]["$binary"]["base64"], "AAEC/w==");

        assert_eq!(
            normalized_payload_to_json_value(normalize_filter_bytes(br#"  "@books:1" "#).unwrap()).unwrap(),
            serde_json::json!("@books:1")
        );
        assert!(normalize_payload_bytes(br#""@books:1""#).is_err());

        for invalid in [
            &[][..],
            &b"   \r\n "[..],
            &[0x05, 0x00, 0x00, 0x00, 0x01][..],
            &[0x10, 0x00, 0x00, 0x00, 0x00][..],
            &b"not-json-or-bson"[..],
            &[0x7B, 0xFF, 0xFE][..],
            &b"{invalid"[..],
        ] {
            let err = normalize_payload_bytes(invalid).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }

        let mut with_trailing = bytes_123.clone();
        with_trailing.push(0x00);
        assert_eq!(
            normalize_payload_bytes(&with_trailing).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn record_and_maintenance_commands_have_explicit_access_requirements() {
        let drawer = OperationFilter::drawer("book");
        let query = OperationFilter::query_in("book", json!({"isbn": "123"}));
        let pointer = OperationFilter::pointer("@book:one");
        let options = OperationOptions::default();

        for filter in [&drawer, &query, &pointer] {
            let commands = [
                Command::Read {
                    filter: filter.clone(),
                    options: options.clone().hydrate(false),
                },
                Command::Count {
                    filter: filter.clone(),
                    options: options.clone(),
                },
                Command::Inspect {
                    filter: filter.clone(),
                    options: options.clone(),
                },
            ];
            for command in commands {
                assert_access(&command, AccessMode::ReadOnly);
            }
            let mutations = [
                Command::Upsert {
                    payload: DocumentValue::from(json!({"title": "Book"})),
                    filter: filter.clone(),
                    options: options.clone().create_if_missing(false),
                },
                Command::Delete {
                    filter: filter.clone(),
                    options: options.clone(),
                },
            ];
            for command in mutations {
                assert_access(&command, AccessMode::ReadWrite);
            }
        }

        for mode in [CompactMode::Vacuum, CompactMode::Migrate] {
            let command = Command::Compact(CompactRequest::drawer_with_mode("book", mode));
            assert_access(&command, AccessMode::ReadWrite);
        }
        for path in ["catalog", "catalog/public", "catalog/public/book"] {
            assert_access(
                &Command::Backup {
                    source_path: path.to_string(),
                },
                AccessMode::ReadOnly,
            );
        }
        assert_access(
            &Command::Restore {
                destination_path: "catalog".to_string(),
                archive: BackupArchive {
                    format: "wardrobe-cli-backup-v1".to_string(),
                    source_path: "catalog".to_string(),
                    scope: "wardrobe".to_string(),
                    files: Vec::new(),
                },
            },
            AccessMode::ReadWrite,
        );
    }

    #[test]
    fn structural_and_permission_commands_require_read_write() {
        for request in [
            CreateRequest::wardrobe("catalog"),
            CreateRequest::bay("catalog", "public"),
            CreateRequest::drawer("catalog", "public", "book"),
            CreateRequest::tenant_route("tenant", "catalog", "tenant/catalog"),
            CreateRequest::user(json!({"username": "reader"})),
        ] {
            assert_access(&Command::Create(request), AccessMode::ReadWrite);
        }
        for request in [
            DropRequest::wardrobe("catalog"),
            DropRequest::bay("catalog", "public"),
            DropRequest::drawer("catalog", "public", "book"),
            DropRequest::schema_rule("book", "index", "isbn", Value::Null),
            DropRequest::user("reader"),
        ] {
            assert_access(&Command::Drop(request), AccessMode::ReadWrite);
        }
        for action in ["add", "remove", "rebuild", "unknown"] {
            let command = Command::Alter(AlterRequest::schema_rule(
                "book",
                action,
                "index",
                "isbn",
                Value::Null,
            ));
            assert_access(&command, AccessMode::ReadWrite);
        }
        for command in [
            Command::Grant(PermissionRequest::new("reader", "catalog:r")),
            Command::Revoke(PermissionRequest::new("reader", "catalog:r")),
        ] {
            assert_access(&command, AccessMode::ReadWrite);
        }
    }

    #[test]
    fn all_status_requests_permit_read_only_access() {
        for request in [
            StatusRequest::Tenants,
            StatusRequest::Wardrobes,
            StatusRequest::bays("catalog").into_request(),
            StatusRequest::drawers("catalog", "public").into_request(),
            StatusRequest::Wal {
                wardrobe_name: None,
            },
            StatusRequest::wal(Some("catalog")).into_request(),
            StatusRequest::CachedDrawerCount,
            StatusRequest::Storage,
            StatusRequest::path("catalog/public/book").into_request(),
            StatusRequest::DrawerNames,
            StatusRequest::revisions(None::<String>).into_request(),
            StatusRequest::cache(None::<String>).into_request(),
        ] {
            assert_access(&Command::Status(request), AccessMode::ReadOnly);
        }
    }

    #[test]
    fn routed_commands_inherit_the_nested_requirement() {
        let read = Command::Read {
            filter: OperationFilter::drawer("book"),
            options: OperationOptions::default(),
        };
        let create = Command::Create(CreateRequest::wardrobe("catalog"));
        assert_access(
            &Command::Execute {
                coordinate: StorageCoordinate::new("tenant", "catalog", "public"),
                command: Box::new(read.clone()),
            },
            AccessMode::ReadOnly,
        );
        assert_access(
            &Command::ExecuteForTenant {
                tenant_id: "tenant".to_string(),
                wardrobe_name: "catalog".to_string(),
                bay_name: "public".to_string(),
                command: Box::new(read.clone()),
            },
            AccessMode::ReadOnly,
        );
        for scope in [
            StorageScope::tenant("tenant", "catalog", "public"),
            StorageScope::wardrobe("catalog"),
            StorageScope::bay("catalog", "public"),
            StorageScope::drawer("public"),
        ] {
            assert_access(
                &Command::ExecuteInScope {
                    scope,
                    command: Box::new(create.clone()),
                },
                AccessMode::ReadWrite,
            );
        }
    }

    #[test]
    fn command_access_preserves_wire_format_and_rejects_unknown_commands() {
        for (payload, mode) in [
            (
                json!({"backup": {"source_path": "catalog/public"}}),
                AccessMode::ReadOnly,
            ),
            (
                json!({"status": {"Path": {"path": "catalog/public"}}}),
                AccessMode::ReadOnly,
            ),
            (json!({"status": "Wardrobes"}), AccessMode::ReadOnly),
        ] {
            let command: Command = serde_json::from_value(payload.clone()).unwrap();
            assert_access(&command, mode);
            assert_eq!(serde_json::to_value(&command).unwrap(), payload);
        }

        for unknown in [
            json!({"unknown": {}}),
            json!({"status": "Unknown"}),
            json!({"execute_in_scope": {
                "scope": {"Wardrobe": {"wardrobe": "catalog"}},
                "command": {"unknown": {}}
            }}),
        ] {
            assert!(serde_json::from_value::<Command>(unknown).is_err());
        }
    }

    fn assert_access(command: &Command, required_mode: AccessMode) {
        assert_eq!(
            command.access_requirement().required_mode(),
            required_mode,
            "{command:?}"
        );
        assert!(command.validate_access_mode(AccessMode::default()).is_ok());
        let validation = command.validate_access_mode(AccessMode::ReadOnly);
        match required_mode {
            AccessMode::ReadOnly => assert!(validation.is_ok(), "{command:?}"),
            AccessMode::ReadWrite => {
                let error = validation.unwrap_err();
                let violation = error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<crate::AccessModeError>())
                    .expect("access violation should carry a typed error");
                assert_eq!(violation.configured_mode, AccessMode::ReadOnly);
                assert_eq!(violation.required_mode, AccessMode::ReadWrite);
            }
        }
    }

    #[test]
    fn storage_diagnosis_defaults_missing_storage_bytes_for_older_payloads() {
        let payload = r#"{
            "storage_directory": "/srv/wardrobe",
            "drawer_count": 0,
            "status": "empty",
            "drawers": []
        }"#;

        let diagnosis: StorageDiagnosis =
            serde_json::from_str(payload).expect("legacy diagnosis should deserialize");

        assert_eq!(diagnosis.storage_directory, "/srv/wardrobe");
        assert_eq!(diagnosis.storage_bytes, 0);
        assert_eq!(diagnosis.data_bytes, 0);
        assert_eq!(diagnosis.index_bytes, 0);
        assert_eq!(diagnosis.metadata_bytes, 0);
        assert_eq!(diagnosis.logical_wal_bytes, 0);
        assert_eq!(diagnosis.transaction_wal_bytes, 0);
        assert_eq!(diagnosis.other_bytes, 0);
        assert_eq!(diagnosis.drawer_count, 0);
        assert_eq!(diagnosis.status, "empty");
        assert!(diagnosis.drawers.is_empty());
    }

    #[test]
    fn canonical_operation_filters_normalize_supported_inputs() {
        assert_eq!(OperationFilter::none(), OperationFilter::None);
        assert_eq!(
            OperationFilter::drawer("@gem"),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(
            OperationFilter::pointer("@gem"),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(
            OperationFilter::pointer("@gem:ruby"),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(OperationFilter::query(json!({})), OperationFilter::None);
        assert_eq!(
            OperationFilter::query_in("gem", json!({"color": "red"})),
            OperationFilter::Many(vec![
                OperationFilter::Drawer("gem".to_string()),
                OperationFilter::Query(DocumentValue::from(json!({"color": "red"}))),
            ])
        );
        assert_eq!(OperationFilter::many(Vec::new()), OperationFilter::None);
        assert_eq!(OperationFilter::from(()), OperationFilter::None);
        assert_eq!(
            OperationFilter::from(Some(OperationFilter::drawer("gem"))),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(
            OperationFilter::from("@gem:ruby"),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(
            OperationFilter::from("gem".to_string()),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(
            OperationFilter::from(&"gem".to_string()),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(OperationFilter::from(Value::Null), OperationFilter::None);
        assert_eq!(
            OperationFilter::from(json!("@gem:ruby")),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(
            OperationFilter::from(json!(["gem", {"color": "red"}])),
            OperationFilter::Many(vec![
                OperationFilter::Drawer("gem".to_string()),
                OperationFilter::Query(DocumentValue::from(json!({"color": "red"}))),
            ])
        );
        assert_eq!(
            OperationFilter::from(json!({"_id": "@gem:ruby"})),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(
            OperationFilter::from(json!({"drawer": "@gem"})),
            OperationFilter::Drawer("gem".to_string())
        );
        assert_eq!(
            OperationFilter::from(StorageLocator::Explicit {
                drawer: "@gem".to_string(),
                id: "lnk_ruby".to_string(),
            }),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(
            OperationFilter::from(("gem", "ruby")),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
        assert_eq!(
            OperationFilter::from(("gem".to_string(), "ruby".to_string())),
            OperationFilter::Pointer("@gem:ruby".to_string())
        );
    }

    #[test]
    fn operation_options_parse_builders_and_validation_paths() {
        let options = OperationOptions::new()
            .multi(true)
            .atomic(false)
            .create_if_missing(false)
            .return_shape(ReturnShape::Pointers)
            .hydrate(false)
            .limit(10)
            .offset(2)
            .order_by("power")
            .order_direction(OrderDirection::Descending)
            .include_diagnostics(true);

        assert_eq!(options.multi, Some(true));
        assert_eq!(options.atomic_enabled(), false);
        assert_eq!(
            options.query_modifiers().expect("modifiers").limit,
            Some(10)
        );

        let parsed = OperationOptions::from_json(json!({
            "multi": true,
            "atomic": false,
            "create_if_missing": true,
            "return_shape": "record",
            "hydrate": true,
            "limit": 3,
            "offset": 1,
            "order_by": "name",
            "order_direction": "asc",
            "include_diagnostics": false
        }))
        .expect("options parse");
        assert_eq!(parsed.return_shape, Some(ReturnShape::Record));
        assert_eq!(parsed.order_direction, Some(OrderDirection::Ascending));

        let from_modifiers = OperationOptions::from(QueryModifiers {
            limit: Some(1),
            offset: Some(0),
            order_by: Some("name".to_string()),
            order_direction: Some(OrderDirection::Ascending),
            ..QueryModifiers::default()
        });
        assert_eq!(from_modifiers.limit, Some(1));
        assert_eq!(OperationOptions::from(()), OperationOptions::default());
        assert_eq!(
            OperationOptions::from(Some(OperationOptions::new().multi(true))).multi,
            Some(true)
        );

        for invalid in [
            json!(true),
            json!({"multi": "yes"}),
            json!({"return_shape": "bag"}),
            json!({"order_direction": "sideways"}),
            json!({"limit": -1}),
            json!({"unknown": true}),
        ] {
            assert!(OperationOptions::from_json(invalid).is_err());
        }
    }

    #[test]
    fn canonical_request_constructors_cover_all_variants() {
        assert_eq!(
            CompactRequest::drawer("gem"),
            CompactRequest::Drawer {
                drawer_name: "gem".to_string(),
                mode: CompactMode::Vacuum
            }
        );
        assert_eq!(
            CompactRequest::drawer_with_mode("gem", CompactMode::Migrate),
            CompactRequest::Drawer {
                drawer_name: "gem".to_string(),
                mode: CompactMode::Migrate
            }
        );
        assert_eq!(CompactRequest::from("gem"), CompactRequest::drawer("gem"));
        assert_eq!(
            CompactRequest::from("gem".to_string()),
            CompactRequest::drawer("gem")
        );

        assert_eq!(
            CreateRequest::wardrobe("wardrobe"),
            CreateRequest::Wardrobe {
                wardrobe_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            CreateRequest::bay("wardrobe", "bay"),
            CreateRequest::Bay {
                wardrobe_name: "wardrobe".to_string(),
                bay_name: "bay".to_string()
            }
        );
        assert_eq!(
            CreateRequest::drawer("wardrobe", "bay", "drawer"),
            CreateRequest::Drawer {
                wardrobe_name: "wardrobe".to_string(),
                bay_name: "bay".to_string(),
                drawer_name: "drawer".to_string()
            }
        );
        assert_eq!(
            CreateRequest::tenant_route("tenant", "wardrobe", "wardrobe/bay"),
            CreateRequest::TenantRoute {
                tenant_id: "tenant".to_string(),
                wardrobe_name: "wardrobe".to_string(),
                location: "wardrobe/bay".to_string()
            }
        );
        assert_eq!(
            CreateRequest::user(json!({"username": "alice"})),
            CreateRequest::User {
                payload: json!({"username": "alice"})
            }
        );

        assert_eq!(
            AlterRequest::schema_rule("w/b/d", "add", "index", "field", json!({"x": true})),
            AlterRequest::SchemaRule {
                drawer_name: "w/b/d".to_string(),
                action: "add".to_string(),
                kind: "index".to_string(),
                field_name: "field".to_string(),
                payload: json!({"x": true})
            }
        );
        assert_eq!(
            AlterRequest::relationship("w/b/character", "item_map", "w/b/item"),
            AlterRequest::SchemaRule {
                drawer_name: "w/b/character".to_string(),
                action: "add".to_string(),
                kind: "relationship".to_string(),
                field_name: "item_map".to_string(),
                payload: json!({"type": "M:1", "target_drawer": "w/b/item"})
            }
        );

        assert_eq!(
            DropRequest::wardrobe("wardrobe"),
            DropRequest::Wardrobe {
                wardrobe_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            DropRequest::bay("wardrobe", "bay"),
            DropRequest::Bay {
                wardrobe_name: "wardrobe".to_string(),
                bay_name: "bay".to_string()
            }
        );
        assert_eq!(
            DropRequest::drawer("wardrobe", "bay", "drawer"),
            DropRequest::Drawer {
                wardrobe_name: "wardrobe".to_string(),
                bay_name: "bay".to_string(),
                drawer_name: "drawer".to_string()
            }
        );
        assert_eq!(
            DropRequest::schema_rule("w/b/d", "index", "field", json!({})),
            DropRequest::SchemaRule {
                drawer_name: "w/b/d".to_string(),
                kind: "index".to_string(),
                field_name: "field".to_string(),
                payload: json!({})
            }
        );
        assert_eq!(
            DropRequest::user("alice"),
            DropRequest::User {
                username: "alice".to_string()
            }
        );
    }

    #[test]
    fn canonical_results_permissions_and_status_helpers_round_trip() {
        let result = UpsertResult::Pointers(vec!["@gem:ruby".to_string()]);
        assert_eq!(result.pointers(), &["@gem:ruby".to_string()]);
        assert_eq!(*result, ["@gem:ruby".to_string()]);
        assert_eq!(result.clone(), vec!["@gem:ruby".to_string()]);
        assert_eq!(vec!["@gem:ruby".to_string()], result.clone());
        assert_eq!(result.into_pointers(), vec!["@gem:ruby".to_string()]);

        let deleted = DeleteResult { deleted: 2 };
        assert_eq!(deleted.to_string(), "2");
        assert_eq!(usize::from(deleted.clone()), 2);
        assert_eq!(deleted, 2);
        assert_eq!(2, deleted);

        assert_eq!(
            PermissionRequest::new("alice", "wardrobe:read").into_payload(),
            json!({"username": "alice", "permission_scope": "wardrobe:read"})
        );
        assert_eq!(
            PermissionRequest::with_scope("alice", "scoped", "w/b", "rud").into_payload(),
            json!({
                "username": "alice",
                "permission_scope": "scoped",
                "scope": {"path": "w/b", "rights": "rud"}
            })
        );

        assert_eq!(
            StatusRequest::tenants().into_request(),
            StatusRequest::Tenants
        );
        assert_eq!(
            StatusRequest::wardrobes().into_request(),
            StatusRequest::Wardrobes
        );
        assert_eq!(
            StatusRequest::bays("wardrobe").into_request(),
            StatusRequest::Bays {
                wardrobe_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            StatusRequest::drawers("wardrobe", "bay").into_request(),
            StatusRequest::Drawers {
                wardrobe_name: "wardrobe".to_string(),
                bay_name: "bay".to_string()
            }
        );
        assert_eq!(
            StatusRequest::wal(Some("wardrobe")).into_request(),
            StatusRequest::Wal {
                wardrobe_name: Some("wardrobe".to_string())
            }
        );
        assert_eq!(
            StatusRequest::wal(None::<String>).into_request(),
            StatusRequest::Wal {
                wardrobe_name: None
            }
        );
        assert_eq!(
            StatusRequest::storage().into_request(),
            StatusRequest::Storage
        );
        assert_eq!(
            StatusRequest::path("wardrobe/bay").into_request(),
            StatusRequest::Path {
                path: "wardrobe/bay".to_string()
            }
        );
        assert_eq!(
            StatusRequest::drawer_names().into_request(),
            StatusRequest::DrawerNames
        );
        assert_eq!(
            StatusRequest::cached_drawer_count().into_request(),
            StatusRequest::CachedDrawerCount
        );
        assert_eq!(
            StatusRequest::revisions(Some("shop/public/book")).into_request(),
            StatusRequest::Revisions {
                path: Some("shop/public/book".to_string())
            }
        );
        assert_eq!(
            StatusRequest::cache(None::<String>).into_request(),
            StatusRequest::Cache { path: None }
        );

        let databases = json!([{
            "name": "catalog",
            "record_count": 1,
            "disk_size_bytes": 512,
            "register_file_count": 3
        }]);
        let status = CommandResult::Status(databases.clone());
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json!({"status": databases})
        );
        assert_eq!(
            serde_json::from_value::<CommandResult>(json!({"status": ["public"]})).unwrap(),
            CommandResult::Status(json!(["public"]))
        );
    }

    #[test]
    fn batch_and_transaction_commands_round_trip_json_bson_and_document_value() {
        let commands = vec![
            Command::Batch {
                commands: vec![
                    Command::Upsert {
                        payload: json!({"_id": "u1", "name": "Ada"}).into(),
                        filter: OperationFilter::drawer("users"),
                        options: OperationOptions::default(),
                    },
                    Command::Count {
                        filter: OperationFilter::drawer("users"),
                        options: OperationOptions::default(),
                    },
                ],
            },
            Command::BeginTransaction { scope: None },
            Command::BeginTransaction {
                scope: Some(StorageScope::drawer("ns")),
            },
            Command::ExecuteInTransaction {
                transaction_id: "tx-1".to_string(),
                command: Box::new(Command::Count {
                    filter: OperationFilter::drawer("users"),
                    options: OperationOptions::default(),
                }),
            },
            Command::CommitTransaction {
                transaction_id: "tx-1".to_string(),
            },
            Command::RollbackTransaction {
                transaction_id: "tx-1".to_string(),
            },
        ];

        for command in commands {
            let json_bytes = command.to_json_vec().unwrap();
            assert_eq!(Command::from_json_slice(&json_bytes).unwrap(), command);
            assert_eq!(Command::from_bytes(&json_bytes).unwrap(), command);
            let bson_bytes = command.to_bson_vec().unwrap();
            assert_eq!(Command::from_bson_slice(&bson_bytes).unwrap(), command);
            assert_eq!(Command::from_bytes(&bson_bytes).unwrap(), command);
        }

        let results = vec![
            CommandResult::Batch(BatchResult {
                results: vec![
                    CommandResult::Upsert(UpsertResult::Pointers(vec!["@users:u1".to_string()])),
                    CommandResult::Count(1),
                ],
            }),
            CommandResult::Transaction(TransactionResult {
                transaction_id: "tx-1".to_string(),
                status: TransactionStatus::Active,
            }),
            CommandResult::Transaction(TransactionResult {
                transaction_id: "tx-1".to_string(),
                status: TransactionStatus::Committed,
            }),
            CommandResult::Transaction(TransactionResult {
                transaction_id: "tx-1".to_string(),
                status: TransactionStatus::RolledBack,
            }),
        ];

        for result in results {
            let json_bytes = result.to_json_vec().unwrap();
            assert_eq!(CommandResult::from_json_slice(&json_bytes).unwrap(), result);
            let bson_bytes = result.to_bson_vec().unwrap();
            assert_eq!(CommandResult::from_bson_slice(&bson_bytes).unwrap(), result);
            assert_eq!(CommandResult::from_bytes(&bson_bytes).unwrap(), result);
            assert!(result.to_document_value().is_ok());
        }

        assert_eq!(
            Command::Batch {
                commands: vec![Command::Count {
                    filter: OperationFilter::drawer("users"),
                    options: OperationOptions::default(),
                }],
            }
            .access_requirement()
            .required_mode(),
            AccessMode::ReadOnly
        );
        assert_eq!(
            Command::BeginTransaction { scope: None }
                .access_requirement()
                .required_mode(),
            AccessMode::ReadWrite
        );
        assert_eq!(
            Command::ExecuteInTransaction {
                transaction_id: "tx-1".to_string(),
                command: Box::new(Command::Upsert {
                    payload: json!({"_id": "1"}).into(),
                    filter: OperationFilter::drawer("users"),
                    options: OperationOptions::default(),
                }),
            }
            .access_requirement()
            .required_mode(),
            AccessMode::ReadWrite
        );
    }
}
