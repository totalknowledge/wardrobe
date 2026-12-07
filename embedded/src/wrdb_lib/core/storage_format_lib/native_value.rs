use super::varint::{read_varint, write_varint};
use bson::{Bson, Document};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Error, ErrorKind};
use std::ops::Index;

pub use bson::Binary;
pub use bson::spec::BinarySubtype;

pub type DocumentMap = BTreeMap<String, DocumentValue>;

static NULL_DOCUMENT_VALUE: DocumentValue = DocumentValue::Null;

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
        match wardrobe_client::normalize_payload_bytes(bytes)? {
            wardrobe_client::NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            wardrobe_client::NormalizedPayload::Json(value) => Self::from_json_value(value),
        }
    }

    pub fn from_filter_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        match wardrobe_client::normalize_filter_bytes(bytes)? {
            wardrobe_client::NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            wardrobe_client::NormalizedPayload::Json(value) => Self::from_json_value(value),
        }
    }

    pub fn from_json_str(json: &str) -> std::io::Result<Self> {
        let value = wardrobe_client::parse_json_str(json, true)?;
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
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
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

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(DocumentValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(DocumentValue::Int64(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        if let Ok(signed) = i64::try_from(value) {
            Ok(DocumentValue::Int64(signed))
        } else {
            Ok(DocumentValue::UInt64(value))
        }
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        if value.is_finite() {
            Ok(DocumentValue::Double(value))
        } else {
            Err(E::custom("Non-finite floating-point value is not supported"))
        }
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(DocumentValue::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(DocumentValue::String(value))
    }

    fn visit_bytes<E>(self, value: &[u8]) -> Result<Self::Value, E> {
        Ok(DocumentValue::binary(value.to_vec()))
    }

    fn visit_byte_buf<E>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        Ok(DocumentValue::binary(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(DocumentValue::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(DocumentValue::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(item) = seq.next_element()? {
            values.push(item);
        }
        Ok(DocumentValue::Array(values))
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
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
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(DocumentValueVisitor)
    }
}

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
