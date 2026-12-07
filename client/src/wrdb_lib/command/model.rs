use bson::{Bson, Document as BsonDocument};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Error, ErrorKind, Result};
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
    pub const STATUS_DATABASES: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_SCHEMAS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_DRAWERS: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_WAL: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_STORAGE: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_PATH: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_DRAWER_NAMES: Self = Self::new("status", AccessMode::ReadOnly);
    pub const STATUS_CACHED_DRAWER_COUNT: Self = Self::new("status", AccessMode::ReadOnly);
    pub const EXECUTE: Self = Self::new("execute", AccessMode::ReadWrite);
    pub const EXECUTE_IN_SCOPE: Self = Self::new("execute_in_scope", AccessMode::ReadWrite);
    pub const EXECUTE_FOR_TENANT: Self = Self::new("execute_for_tenant", AccessMode::ReadWrite);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderDirection {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct QueryModifiers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_direction: Option<OrderDirection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationFilter {
    pub database: String,
    pub schema: String,
    pub drawer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Value>,
}

impl OperationFilter {
    pub fn new(database: impl Into<String>, schema: impl Into<String>, drawer: impl Into<String>) -> Self {
        Self {
            database: database.into(),
            schema: schema.into(),
            drawer: drawer.into(),
            id: None,
            query: None,
        }
    }

    pub fn drawer(drawer: impl Into<String>) -> Self {
        Self::new("", "", drawer)
    }

    pub fn pointer(pointer: impl AsRef<str>) -> Self {
        let raw = pointer.as_ref();
        let id = raw.trim_start_matches('@');
        let (drawer, id) = id.split_once(':').unwrap_or(("", id));
        Self {
            database: String::new(),
            schema: String::new(),
            drawer: drawer.to_string(),
            id: Some(id.to_string()),
            query: None,
        }
    }

    pub fn query_in(drawer: impl Into<String>, query: impl Into<Value>) -> Self {
        Self {
            database: String::new(),
            schema: String::new(),
            drawer: drawer.into(),
            id: None,
            query: Some(query.into()),
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_query(mut self, query: impl Into<Value>) -> Self {
        self.query = Some(query.into());
        self
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value = normalized_payload_to_json_value(normalize_filter_bytes(bytes)?)?;
        Ok(Self::from_json_value(value))
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = parse_json_str(json, true)?;
        Ok(Self::from_json_value(value))
    }

    pub fn from_json_value(value: Value) -> Self {
        if let Value::Object(ref map) = value {
            if map.contains_key("database")
                && map.contains_key("schema")
                && map.contains_key("drawer")
                && let Ok(parsed) = serde_json::from_value::<Self>(value.clone())
            {
                return parsed;
            }
            if map.len() == 1 {
                if let Some(Value::String(drawer)) = map.get("Drawer") {
                    return Self::drawer(drawer);
                }
                if let Some(Value::String(pointer)) = map.get("Pointer") {
                    return Self::pointer(pointer);
                }
                if let Some(query) = map.get("Query") {
                    return Self {
                        database: String::new(),
                        schema: String::new(),
                        drawer: String::new(),
                        id: None,
                        query: Some(query.clone()),
                    };
                }
            }
            if let Some(Value::String(id)) = map.get("_id") {
                return Self::pointer(id);
            }
            if let Some(Value::String(drawer)) = map.get("drawer") {
                let mut filter = Self::drawer(drawer);
                if let Some(Value::String(database)) = map.get("database") {
                    filter.database = database.clone();
                }
                if let Some(Value::String(schema)) = map.get("schema") {
                    filter.schema = schema.clone();
                }
                if let Some(Value::String(id)) = map.get("id") {
                    filter.id = Some(id.clone());
                }
                if let Some(query) = map.get("query") {
                    filter.query = Some(query.clone());
                }
                return filter;
            }
            if map.is_empty() {
                return Self::new("", "", "");
            }
            return Self {
                database: String::new(),
                schema: String::new(),
                drawer: String::new(),
                id: None,
                query: Some(value),
            };
        }
        match value {
            Value::Null => Self::new("", "", ""),
            Value::String(text) => {
                if text == "None" {
                    Self::new("", "", "")
                } else if text.starts_with('@') {
                    Self::pointer(text)
                } else {
                    Self::drawer(text)
                }
            }
            other => Self {
                database: String::new(),
                schema: String::new(),
                drawer: String::new(),
                id: None,
                query: Some(other),
            },
        }
    }
}

pub trait ClientPayloadInput {
    fn into_payload_value(self) -> Result<Value>;
}

impl ClientPayloadInput for Value {
    fn into_payload_value(self) -> Result<Value> {
        Ok(self)
    }
}

impl ClientPayloadInput for BsonDocument {
    fn into_payload_value(self) -> Result<Value> {
        Ok(Bson::Document(self).into_relaxed_extjson())
    }
}

impl ClientPayloadInput for Bson {
    fn into_payload_value(self) -> Result<Value> {
        Ok(self.into_relaxed_extjson())
    }
}

impl ClientPayloadInput for &[u8] {
    fn into_payload_value(self) -> Result<Value> {
        normalized_payload_to_json_value(normalize_payload_bytes(self)?)
    }
}

impl ClientPayloadInput for Vec<u8> {
    fn into_payload_value(self) -> Result<Value> {
        self.as_slice().into_payload_value()
    }
}

impl ClientPayloadInput for &Vec<u8> {
    fn into_payload_value(self) -> Result<Value> {
        self.as_slice().into_payload_value()
    }
}

impl<const N: usize> ClientPayloadInput for [u8; N] {
    fn into_payload_value(self) -> Result<Value> {
        self.as_slice().into_payload_value()
    }
}

impl<const N: usize> ClientPayloadInput for &[u8; N] {
    fn into_payload_value(self) -> Result<Value> {
        self.as_slice().into_payload_value()
    }
}

impl ClientPayloadInput for &str {
    fn into_payload_value(self) -> Result<Value> {
        self.as_bytes().into_payload_value()
    }
}

impl ClientPayloadInput for String {
    fn into_payload_value(self) -> Result<Value> {
        self.as_bytes().into_payload_value()
    }
}

impl ClientPayloadInput for &String {
    fn into_payload_value(self) -> Result<Value> {
        self.as_bytes().into_payload_value()
    }
}

pub trait ClientFilterInput {
    fn into_operation_filter(self) -> Result<OperationFilter>;
}

impl ClientFilterInput for OperationFilter {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(self)
    }
}

impl<D, S, R> ClientFilterInput for (D, S, R)
where
    D: Into<String>,
    S: Into<String>,
    R: Into<String>,
{
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from(self))
    }
}

impl ClientFilterInput for Value {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from_json_value(self))
    }
}

impl ClientFilterInput for BsonDocument {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        Ok(OperationFilter::from_json_value(
            Bson::Document(self).into_relaxed_extjson(),
        ))
    }
}

impl ClientFilterInput for &[u8] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl ClientFilterInput for Vec<u8> {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(&self)
    }
}

impl ClientFilterInput for &Vec<u8> {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl<const N: usize> ClientFilterInput for [u8; N] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(&self)
    }
}

impl<const N: usize> ClientFilterInput for &[u8; N] {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        OperationFilter::from_bytes(self)
    }
}

impl ClientFilterInput for &str {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        if starts_with_json_container(self) {
            OperationFilter::from_bytes(self.as_bytes())
        } else if self.starts_with('@') {
            Ok(OperationFilter::pointer(self))
        } else {
            Ok(OperationFilter::drawer(self))
        }
    }
}

impl ClientFilterInput for String {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        self.as_str().into_operation_filter()
    }
}

impl ClientFilterInput for &String {
    fn into_operation_filter(self) -> Result<OperationFilter> {
        self.as_str().into_operation_filter()
    }
}

impl<D, S, R> From<(D, S, R)> for OperationFilter
where
    D: Into<String>,
    S: Into<String>,
    R: Into<String>,
{
    fn from((database, schema, drawer): (D, S, R)) -> Self {
        Self::new(database, schema, drawer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OperationOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydrate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_fields: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

impl OperationOptions {
    pub fn new() -> Self {
        Self::default()
    }
}

impl From<QueryModifiers> for OperationOptions {
    fn from(modifiers: QueryModifiers) -> Self {
        Self {
            hydrate: None,
            fields: None,
            exclude_fields: None,
            limit: modifiers.limit,
            offset: modifiers.offset,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadResult {
    pub records: Vec<Value>,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpsertResult {
    pub record: Value,
    pub created: bool,
    #[serde(default)]
    pub pointers: Vec<String>,
}

impl UpsertResult {
    pub fn into_pointers(self) -> Vec<String> {
        if self.pointers.is_empty() {
            if let Some(id) = self.record.get("_id").and_then(Value::as_str) {
                vec![format!("@{id}")]
            } else {
                vec![]
            }
        } else {
            self.pointers
        }
    }

    pub fn fmt_pointer(&self) -> Option<String> {
        self.pointers.first().cloned().or_else(|| {
            self.record.get("_id").and_then(Value::as_str).map(|id| format!("@{id}"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteResult {
    pub deleted_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InspectResult {
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VacuumReport {
    pub status: String,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateRequest {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

impl CreateRequest {
    pub fn database(name: impl Into<String>) -> Self {
        Self {
            kind: "database".to_string(),
            name: name.into(),
            database: None,
            schema: None,
        }
    }

    pub fn schema(database: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind: "schema".to_string(),
            name: name.into(),
            database: Some(database.into()),
            schema: None,
        }
    }

    pub fn drawer(database: impl Into<String>, schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind: "drawer".to_string(),
            name: name.into(),
            database: Some(database.into()),
            schema: Some(schema.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateResult {
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DropRequest {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlterRequest {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drawer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactRequest {
    pub database: String,
    pub schema: String,
    pub drawer: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupArchive {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub user: String,
    pub permission: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusRequestOutput {
    pub status: String,
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageInventory {
    pub name: String,
    pub record_count: usize,
    pub disk_size_bytes: u64,
    pub register_file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusRequest {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

impl StatusRequest {
    pub fn databases() -> Self {
        Self {
            kind: "databases".to_string(),
            database: None,
            schema: None,
        }
    }

    pub fn schemas(database: impl Into<String>) -> Self {
        Self {
            kind: "schemas".to_string(),
            database: Some(database.into()),
            schema: None,
        }
    }

    pub fn drawers(database: impl Into<String>, schema: impl Into<String>) -> Self {
        Self {
            kind: "drawers".to_string(),
            database: Some(database.into()),
            schema: Some(schema.into()),
        }
    }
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
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn test_operation_filter_builders() {
        let filter = OperationFilter::new("db1", "sch1", "drw1");
        assert_eq!(filter.database, "db1");
        assert_eq!(filter.schema, "sch1");
        assert_eq!(filter.drawer, "drw1");

        let drw_filter = OperationFilter::drawer("books");
        assert_eq!(drw_filter.drawer, "books");

        let ptr_filter = OperationFilter::pointer("@users:123");
        assert_eq!(ptr_filter.drawer, "users");
        assert_eq!(ptr_filter.id.unwrap(), "123");

        let q_filter = OperationFilter::query_in("books", serde_json::json!({"author": "Tolkien"}));
        assert_eq!(q_filter.drawer, "books");
        assert!(q_filter.query.is_some());

        let tuple_filter: OperationFilter = ("d", "s", "r").into();
        assert_eq!(tuple_filter.database, "d");
        assert_eq!(tuple_filter.schema, "s");
        assert_eq!(tuple_filter.drawer, "r");
    }

    #[test]
    fn test_operation_options_builders() {
        let options = OperationOptions {
            hydrate: Some(true),
            fields: Some(vec!["title".to_string()]),
            limit: Some(10),
            offset: Some(5),
            ..Default::default()
        };

        assert_eq!(options.hydrate, Some(true));
        assert_eq!(options.fields, Some(vec!["title".to_string()]));
        assert_eq!(options.limit, Some(10));
        assert_eq!(options.offset, Some(5));
    }

    #[test]
    fn test_model_constructors_and_pointer_fallbacks() {
        let filter = OperationFilter::drawer("books")
            .with_id("book-1")
            .with_query(serde_json::json!({"active": true}));
        assert_eq!(filter.id.as_deref(), Some("book-1"));
        assert_eq!(filter.query, Some(serde_json::json!({"active": true})));

        let pointer_without_drawer = OperationFilter::pointer("book-2");
        assert!(pointer_without_drawer.drawer.is_empty());
        assert_eq!(pointer_without_drawer.id.as_deref(), Some("book-2"));

        assert_eq!(OperationOptions::new(), OperationOptions::default());
        let options = OperationOptions::from(QueryModifiers {
            order_by: Some("title".to_string()),
            order_direction: Some(OrderDirection::Descending),
            limit: Some(12),
            offset: Some(4),
        });
        assert_eq!(options.limit, Some(12));
        assert_eq!(options.offset, Some(4));

        let explicit_pointer = UpsertResult {
            record: serde_json::json!({"_id": "books:1"}),
            created: true,
            pointers: vec!["@books:1".to_string()],
        };
        assert_eq!(
            explicit_pointer.fmt_pointer().as_deref(),
            Some("@books:1")
        );
        assert_eq!(
            explicit_pointer.clone().into_pointers(),
            vec!["@books:1".to_string()]
        );

        let record_pointer = UpsertResult {
            record: serde_json::json!({"_id": "books:2"}),
            created: true,
            pointers: Vec::new(),
        };
        assert_eq!(record_pointer.fmt_pointer().as_deref(), Some("@books:2"));
        assert_eq!(
            record_pointer.into_pointers(),
            vec!["@books:2".to_string()]
        );

        let no_pointer = UpsertResult {
            record: serde_json::json!({}),
            created: false,
            pointers: Vec::new(),
        };
        assert_eq!(no_pointer.fmt_pointer(), None);
        assert!(no_pointer.into_pointers().is_empty());

        let database = CreateRequest::database("library");
        let schema = CreateRequest::schema("library", "public");
        let drawer = CreateRequest::drawer("library", "public", "books");
        assert_eq!(database.kind, "database");
        assert_eq!(schema.database.as_deref(), Some("library"));
        assert_eq!(drawer.schema.as_deref(), Some("public"));

        let databases = StatusRequest::databases();
        let schemas = StatusRequest::schemas("library");
        let drawers = StatusRequest::drawers("library", "public");
        assert_eq!(databases.kind, "databases");
        assert_eq!(schemas.database.as_deref(), Some("library"));
        assert_eq!(drawers.schema.as_deref(), Some("public"));

        let tls = ClientTlsConfig::new("ca.pem", "client.pem", "client.key");
        assert_eq!(tls.ca_cert, PathBuf::from("ca.pem"));
        assert_eq!(tls.client_cert, PathBuf::from("client.pem"));
        assert_eq!(tls.client_key, PathBuf::from("client.key"));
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
}
