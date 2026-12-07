use crate::wrdb_lib::core::storage_format::{DocumentMap, DocumentValue};
use crate::wrdb_lib::drawer::VacuumReport;
use crate::wrdb_lib::query::{OrderDirection, QueryModifiers};
use crate::wrdb_lib::storage::{StorageCoordinate, StorageInventory, StorageLocator, StorageScope};
use crate::wrdb_lib::wal::WalVerification;
use bson::{Bson, Document};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Error, ErrorKind, Result};
use std::marker::PhantomData;
use wardrobe_client::{AccessMode, CommandAccess};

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
        if wardrobe_client::starts_with_json_container(self) {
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
        let value = wardrobe_client::normalized_payload_to_json_value(
            wardrobe_client::normalize_payload_bytes(bytes)?,
        )?;
        Self::from_json(value)
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = wardrobe_client::parse_json_str(json, false)?;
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
    Database {
        database_name: String,
    },
    Schema {
        database_name: String,
        schema_name: String,
    },
    Drawer {
        database_name: String,
        schema_name: String,
        drawer_name: String,
    },
    TenantRoute {
        tenant_id: String,
        database_name: String,
        location: String,
    },
    User {
        payload: Value,
    },
}

impl CreateRequest {
    pub fn database(database_name: impl Into<String>) -> Self {
        Self::Database {
            database_name: database_name.into(),
        }
    }

    pub fn schema(database_name: impl Into<String>, schema_name: impl Into<String>) -> Self {
        Self::Schema {
            database_name: database_name.into(),
            schema_name: schema_name.into(),
        }
    }

    pub fn drawer(
        database_name: impl Into<String>,
        schema_name: impl Into<String>,
        drawer_name: impl Into<String>,
    ) -> Self {
        Self::Drawer {
            database_name: database_name.into(),
            schema_name: schema_name.into(),
            drawer_name: drawer_name.into(),
        }
    }

    pub fn tenant_route(
        tenant_id: impl Into<String>,
        database_name: impl Into<String>,
        location: impl Into<String>,
    ) -> Self {
        Self::TenantRoute {
            tenant_id: tenant_id.into(),
            database_name: database_name.into(),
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
    Database {
        database_name: String,
    },
    Schema {
        database_name: String,
        schema_name: String,
    },
    Drawer {
        database_name: String,
        schema_name: String,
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
    pub fn database(database_name: impl Into<String>) -> Self {
        Self::Database {
            database_name: database_name.into(),
        }
    }

    pub fn schema(database_name: impl Into<String>, schema_name: impl Into<String>) -> Self {
        Self::Schema {
            database_name: database_name.into(),
            schema_name: schema_name.into(),
        }
    }

    pub fn drawer(
        database_name: impl Into<String>,
        schema_name: impl Into<String>,
        drawer_name: impl Into<String>,
    ) -> Self {
        Self::Drawer {
            database_name: database_name.into(),
            schema_name: schema_name.into(),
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
    Databases,
    Schemas {
        database_name: String,
    },
    Drawers {
        database_name: String,
        schema_name: String,
    },
    Wal {
        database_name: Option<String>,
    },
    Storage,
    Path {
        path: String,
    },
    DrawerNames,
    CachedDrawerCount,
}

impl StatusRequest {
    pub(crate) fn access_requirement(&self) -> CommandAccess {
        match self {
            Self::Tenants => CommandAccess::STATUS_TENANTS,
            Self::Databases => CommandAccess::STATUS_DATABASES,
            Self::Schemas { .. } => CommandAccess::STATUS_SCHEMAS,
            Self::Drawers { .. } => CommandAccess::STATUS_DRAWERS,
            Self::Wal { .. } => CommandAccess::STATUS_WAL,
            Self::Storage => CommandAccess::STATUS_STORAGE,
            Self::Path { .. } => CommandAccess::STATUS_PATH,
            Self::DrawerNames => CommandAccess::STATUS_DRAWER_NAMES,
            Self::CachedDrawerCount => CommandAccess::STATUS_CACHED_DRAWER_COUNT,
        }
    }

    pub fn tenants() -> TypedStatusRequest<Vec<String>> {
        TypedStatusRequest::new(Self::Tenants)
    }

    pub fn databases() -> TypedStatusRequest<Vec<StorageInventory>> {
        TypedStatusRequest::new(Self::Databases)
    }

    pub fn schemas(database_name: impl Into<String>) -> TypedStatusRequest<Vec<String>> {
        TypedStatusRequest::new(Self::Schemas {
            database_name: database_name.into(),
        })
    }

    pub fn drawers(
        database_name: impl Into<String>,
        schema_name: impl Into<String>,
    ) -> TypedStatusRequest<Vec<StorageInventory>> {
        TypedStatusRequest::new(Self::Drawers {
            database_name: database_name.into(),
            schema_name: schema_name.into(),
        })
    }

    pub fn wal(database_name: Option<impl Into<String>>) -> TypedStatusRequest<WalVerification> {
        TypedStatusRequest::new(Self::Wal {
            database_name: database_name.map(Into::into),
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

pub(crate) fn encode_status_payload<T>(payload: T) -> Result<Value>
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
    ExecuteForTenant {
        tenant_id: String,
        database_name: String,
        schema_name: String,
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
            Self::Execute { command, .. }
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
        match wardrobe_client::normalize_payload_bytes(bytes)? {
            wardrobe_client::NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            wardrobe_client::NormalizedPayload::Json(value) => {
                let doc_value = DocumentValue::from_json_value(value)?;
                Self::from_document_value(doc_value)
            }
        }
    }

    pub fn from_json_str(json: &str) -> Result<Self> {
        let value = wardrobe_client::parse_json_str(json, false)?;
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
            "execute_for_tenant" => {
                let mut fields = expect_bson_document("execute_for_tenant", inner)?;
                let tenant_id = expect_bson_string(
                    "tenant_id",
                    take_required_bson_field(&mut fields, "tenant_id", "execute_for_tenant")?,
                )?;
                let database_name = expect_bson_string(
                    "database_name",
                    take_required_bson_field(&mut fields, "database_name", "execute_for_tenant")?,
                )?;
                let schema_name = expect_bson_string(
                    "schema_name",
                    take_required_bson_field(&mut fields, "schema_name", "execute_for_tenant")?,
                )?;
                let command_doc = expect_bson_document(
                    "command",
                    take_required_bson_field(&mut fields, "command", "execute_for_tenant")?,
                )?;
                reject_extra_bson_fields(&fields, "execute_for_tenant")?;
                Ok(Self::ExecuteForTenant {
                    tenant_id,
                    database_name,
                    schema_name,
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
            Self::ExecuteForTenant {
                tenant_id,
                database_name,
                schema_name,
                command,
            } => {
                let mut body = Document::new();
                body.insert("tenant_id", Bson::String(tenant_id.clone()));
                body.insert("database_name", Bson::String(database_name.clone()));
                body.insert("schema_name", Bson::String(schema_name.clone()));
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
        }
        Ok(root)
    }

    pub fn to_bson_vec(&self) -> Result<Vec<u8>> {
        encode_bson_document_vec(&self.to_bson_document()?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match wardrobe_client::normalize_payload_bytes(bytes)? {
            wardrobe_client::NormalizedPayload::Bson(document) => {
                Self::from_bson_document(document)
            }
            wardrobe_client::NormalizedPayload::Json(value) => {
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
            "execute_for_tenant" => {
                let mut fields = expect_doc_object("execute_for_tenant", inner)?;
                let tenant_id = expect_doc_string(
                    "tenant_id",
                    take_required_doc_field(&mut fields, "tenant_id", "execute_for_tenant")?,
                )?;
                let database_name = expect_doc_string(
                    "database_name",
                    take_required_doc_field(&mut fields, "database_name", "execute_for_tenant")?,
                )?;
                let schema_name = expect_doc_string(
                    "schema_name",
                    take_required_doc_field(&mut fields, "schema_name", "execute_for_tenant")?,
                )?;
                let command_value =
                    take_required_doc_field(&mut fields, "command", "execute_for_tenant")?;
                reject_extra_doc_fields(&fields, "execute_for_tenant")?;
                Ok(Self::ExecuteForTenant {
                    tenant_id,
                    database_name,
                    schema_name,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            CreateRequest::database("catalog"),
            CreateRequest::schema("catalog", "public"),
            CreateRequest::drawer("catalog", "public", "book"),
            CreateRequest::tenant_route("tenant", "catalog", "tenant/catalog"),
            CreateRequest::user(json!({"username": "reader"})),
        ] {
            assert_access(&Command::Create(request), AccessMode::ReadWrite);
        }
        for request in [
            DropRequest::database("catalog"),
            DropRequest::schema("catalog", "public"),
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
            StatusRequest::Databases,
            StatusRequest::schemas("catalog").into_request(),
            StatusRequest::drawers("catalog", "public").into_request(),
            StatusRequest::Wal {
                database_name: None,
            },
            StatusRequest::wal(Some("catalog")).into_request(),
            StatusRequest::CachedDrawerCount,
            StatusRequest::Storage,
            StatusRequest::path("catalog/public/book").into_request(),
            StatusRequest::DrawerNames,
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
        let create = Command::Create(CreateRequest::database("catalog"));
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
                database_name: "catalog".to_string(),
                schema_name: "public".to_string(),
                command: Box::new(read.clone()),
            },
            AccessMode::ReadOnly,
        );
        for scope in [
            StorageScope::tenant("tenant", "catalog", "public"),
            StorageScope::database("catalog"),
            StorageScope::schema("catalog", "public"),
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
            (json!({"status": "Databases"}), AccessMode::ReadOnly),
        ] {
            let command: Command = serde_json::from_value(payload.clone()).unwrap();
            assert_access(&command, mode);
            assert_eq!(serde_json::to_value(&command).unwrap(), payload);
        }

        for unknown in [
            json!({"unknown": {}}),
            json!({"status": "Unknown"}),
            json!({"execute_in_scope": {
                "scope": {"Database": {"database": "catalog"}},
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
            CreateRequest::database("wardrobe"),
            CreateRequest::Database {
                database_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            CreateRequest::schema("wardrobe", "bay"),
            CreateRequest::Schema {
                database_name: "wardrobe".to_string(),
                schema_name: "bay".to_string()
            }
        );
        assert_eq!(
            CreateRequest::drawer("wardrobe", "bay", "drawer"),
            CreateRequest::Drawer {
                database_name: "wardrobe".to_string(),
                schema_name: "bay".to_string(),
                drawer_name: "drawer".to_string()
            }
        );
        assert_eq!(
            CreateRequest::tenant_route("tenant", "wardrobe", "wardrobe/bay"),
            CreateRequest::TenantRoute {
                tenant_id: "tenant".to_string(),
                database_name: "wardrobe".to_string(),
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
            DropRequest::database("wardrobe"),
            DropRequest::Database {
                database_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            DropRequest::schema("wardrobe", "bay"),
            DropRequest::Schema {
                database_name: "wardrobe".to_string(),
                schema_name: "bay".to_string()
            }
        );
        assert_eq!(
            DropRequest::drawer("wardrobe", "bay", "drawer"),
            DropRequest::Drawer {
                database_name: "wardrobe".to_string(),
                schema_name: "bay".to_string(),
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
            StatusRequest::databases().into_request(),
            StatusRequest::Databases
        );
        assert_eq!(
            StatusRequest::schemas("wardrobe").into_request(),
            StatusRequest::Schemas {
                database_name: "wardrobe".to_string()
            }
        );
        assert_eq!(
            StatusRequest::drawers("wardrobe", "bay").into_request(),
            StatusRequest::Drawers {
                database_name: "wardrobe".to_string(),
                schema_name: "bay".to_string()
            }
        );
        assert_eq!(
            StatusRequest::wal(Some("wardrobe")).into_request(),
            StatusRequest::Wal {
                database_name: Some("wardrobe".to_string())
            }
        );
        assert_eq!(
            StatusRequest::wal(None::<String>).into_request(),
            StatusRequest::Wal {
                database_name: None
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
}
