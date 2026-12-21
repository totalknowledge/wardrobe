mod common;

use common::TempDatabase;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::SystemTime;
use wardrobe_embedded::wrdb_lib::core::reader::DatabaseReader;
use wardrobe_embedded::wrdb_lib::core::storage_format::{
    BsonBinaryFormat, NativeBinaryIndexFormat, StorageFormat,
};
use wardrobe_embedded::wrdb_lib::registry::CatalogRegistry;
use wardrobe_embedded::wrdb_lib::wal::{WalJournal, WalOperation};
use wardrobe_embedded::{
    AccessMode, AccessModeError, AlterRequest, BackupArchive, BackupArchiveFile, Command,
    CommandResult, CompactMode, CompactRequest, CreateRequest, CreateResult, DeleteResult,
    OperationFilter, OperationOptions, OrderDirection, PermissionRequest, QueryModifiers,
    ReadResult, RecoveryRequiredError, ReturnShape, StatusRequest, StorageCoordinate,
    StorageInventory, StorageLocator, StorageScope, UpsertResult, WAL_FILE_NAME, WardrobeClient,
    WardrobeConfig, WardrobeEngine, application_logging_is_configured,
    shutdown_application_logging,
};

const INDEX_FIELD_KEY: &str = "f";
const INDEX_VALUE_KEY: &str = "k";
const INDEX_OFFSET_KEY: &str = "o";
const INDEX_LENGTH_KEY: &str = "l";
const INDEX_SIZE_CLASS_KEY: &str = "c";
const INDEX_CRC_KEY: &str = "x";
const INDEX_STATUS_KEY: &str = "s";

fn upsert_command(payload: serde_json::Value, filter: impl Into<OperationFilter>) -> Command {
    Command::Upsert {
        payload: payload.into(),
        filter: filter.into(),
        options: OperationOptions::default(),
    }
}

fn read_command(filter: impl Into<OperationFilter>) -> Command {
    Command::Read {
        filter: filter.into(),
        options: OperationOptions::default(),
    }
}

fn read_record_command(filter: impl Into<OperationFilter>) -> Command {
    Command::Read {
        filter: filter.into(),
        options: OperationOptions::new().return_shape(ReturnShape::Record),
    }
}

fn count_command(filter: impl Into<OperationFilter>) -> Command {
    Command::Count {
        filter: filter.into(),
        options: OperationOptions::default(),
    }
}

fn delete_command(filter: impl Into<OperationFilter>) -> Command {
    Command::Delete {
        filter: filter.into(),
        options: OperationOptions::default(),
    }
}

fn write_cascade_delete_rules(database: &TempDatabase, drawer_name: &str, fields: &[&str]) {
    let cascade_delete_rules = fields
        .iter()
        .map(|field| ((*field).to_string(), json!(true)))
        .collect::<serde_json::Map<String, serde_json::Value>>();

    let mut metadata = json!({
        "format_version": 1,
        "primary_key": "_id",
        "unique_constraints": [],
        "relationship_constraints": {},
        "delete_rules": {},
        "cascade_delete_rules": cascade_delete_rules
    });
    preserve_existing_field_name_map(database, drawer_name, &mut metadata);

    fs::write(
        database.path.join(format!("{}_meta.drw", drawer_name)),
        serde_json::to_vec_pretty(&metadata).expect("metadata should serialize"),
    )
    .expect("metadata should write");
}

fn write_drawer_metadata(
    database: &TempDatabase,
    drawer_name: &str,
    mut metadata: serde_json::Value,
) {
    preserve_existing_field_name_map(database, drawer_name, &mut metadata);
    fs::write(
        database.path.join(format!("{}_meta.drw", drawer_name)),
        serde_json::to_vec_pretty(&metadata).expect("metadata should serialize"),
    )
    .expect("metadata should write");
}

fn preserve_existing_field_name_map(
    database: &TempDatabase,
    drawer_name: &str,
    metadata: &mut serde_json::Value,
) {
    if metadata.get("field_name_map").is_some() {
        return;
    }

    let metadata_path = database.path.join(format!("{}_meta.drw", drawer_name));
    let Ok(existing_metadata_contents) = fs::read(&metadata_path) else {
        return;
    };
    let Ok(existing_metadata) =
        serde_json::from_slice::<serde_json::Value>(&existing_metadata_contents)
    else {
        return;
    };
    let Some(field_name_map) = existing_metadata.get("field_name_map").cloned() else {
        return;
    };
    if let Some(metadata_map) = metadata.as_object_mut() {
        metadata_map.insert("field_name_map".to_string(), field_name_map);
    }
}

fn write_legacy_drawer_record(
    database: &TempDatabase,
    drawer_name: &str,
    record: serde_json::Value,
) {
    fs::create_dir_all(&database.path).expect("temp dir should create");

    let data_path = database.path.join(format!("{drawer_name}.drw"));
    let index_path = database.path.join(format!("{drawer_name}_index.drw"));
    let serialized_record =
        serde_json::to_vec(&record).expect("legacy record should serialize as json");
    let mut data_contents = serialized_record.clone();
    data_contents.push(b'\n');
    fs::write(&data_path, data_contents).expect("legacy data file should write");
    let data_offset = 0u64;

    let primary_key = record
        .get("_id")
        .and_then(|value| value.as_str())
        .expect("legacy record should include string primary key");
    let data_size_class = serialized_record.len() + 1;
    let mut index_record = serde_json::Map::new();
    index_record.insert(INDEX_FIELD_KEY.to_string(), json!("_id"));
    index_record.insert(INDEX_VALUE_KEY.to_string(), json!(primary_key));
    index_record.insert(INDEX_OFFSET_KEY.to_string(), json!(data_offset));
    index_record.insert(INDEX_LENGTH_KEY.to_string(), json!(serialized_record.len()));
    index_record.insert(INDEX_SIZE_CLASS_KEY.to_string(), json!(data_size_class));
    index_record.insert(INDEX_CRC_KEY.to_string(), json!(0));
    index_record.insert(INDEX_STATUS_KEY.to_string(), json!(1));
    let serialized_index = BsonBinaryFormat::serialize_record(
        &wardrobe_embedded::DocumentValue::from(serde_json::Value::Object(index_record)),
    )
    .expect("legacy fixture index should serialize using compact binary format");
    fs::write(&index_path, serialized_index).expect("legacy index file should write");

    write_drawer_metadata(
        database,
        drawer_name,
        json!({
            "format_version": 0,
            "primary_key": "_id",
            "record_count": 1,
            "unique_constraints": [],
            "relationship_constraints": {},
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
}

fn write_wal_record(database: &TempDatabase, record: serde_json::Value) {
    fs::create_dir_all(&database.path).expect("temp dir should create");
    let payload = serde_json::to_vec(&record).expect("wal record should serialize");
    WalJournal::at_database_path(&database.path)
        .append(wal_record_operation(&record), "transaction", &payload)
        .expect("wal record should append");
}

fn wal_records(database: &TempDatabase) -> Vec<serde_json::Value> {
    WalJournal::at_database_path(&database.path)
        .read_entries()
        .expect("wal should read")
        .into_iter()
        .filter(|entry| entry.scope == "transaction")
        .filter_map(|entry| serde_json::from_slice(&entry.payload).ok())
        .collect()
}

fn wal_record_operation(record: &serde_json::Value) -> WalOperation {
    match record.get("event").and_then(serde_json::Value::as_str) {
        Some("begin") => match record
            .get("operation")
            .and_then(|operation| operation.get("type"))
            .and_then(serde_json::Value::as_str)
        {
            Some("delete_by_id") | Some("delete_by_filter") => WalOperation::Delete,
            _ => WalOperation::Upsert,
        },
        _ => WalOperation::Maintenance,
    }
}

fn drawer_records_from_disk(path: &Path) -> Vec<serde_json::Value> {
    if !path.exists() {
        return Vec::new();
    }

    let is_index = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.ends_with("_index"));

    let native_field_name_map = drawer_field_name_map_from_disk(path).map(|field_name_map| {
        field_name_map
            .iter()
            .filter_map(|(token, logical_name)| {
                logical_name
                    .as_str()
                    .map(|logical_name| (token.clone(), logical_name.to_string()))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    let mut name_map = std::collections::BTreeMap::new();
    if is_index {
        if let Some(map) = native_field_name_map.as_ref() {
            for (k, v) in map {
                name_map.insert(k.clone(), v.clone());
            }
        }
    }

    let reader = DatabaseReader::open_drawer(path).expect("drawer should open");
    let mut records = Vec::new();
    reader
        .stream_with_offsets(|_offset, slot| {
            let is_dead =
                BsonBinaryFormat::is_tombstone(slot) || NativeBinaryIndexFormat::is_tombstone(slot);
            if !is_dead {
                let entry_opt = if BsonBinaryFormat::is_binary_frame(slot) {
                    BsonBinaryFormat::deserialize_record_with_map(
                        slot,
                        native_field_name_map.as_ref(),
                    )
                    .ok()
                    .flatten()
                    .and_then(|record| record.to_json_value().ok())
                } else if NativeBinaryIndexFormat::is_binary_frame(slot) {
                    NativeBinaryIndexFormat::deserialize_index_entry(slot, &name_map)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                if let Some(record) = entry_opt {
                    records.push(record);
                }
            }
        })
        .expect("drawer should stream");

    if is_index {
        return records;
    }

    let Some(field_name_map) = drawer_field_name_map_from_disk(path) else {
        return records;
    };
    records
        .into_iter()
        .map(|record| decode_drawer_record_from_disk(record, &field_name_map))
        .collect()
}

fn drawer_field_name_map_from_disk(
    path: &Path,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut drawer_name = path.file_stem()?.to_str()?.to_string();
    if drawer_name.ends_with("_index") {
        drawer_name = drawer_name.replace("_index", "");
    }
    let metadata_path = path.with_file_name(format!("{drawer_name}_meta.drw"));
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(metadata_path).ok()?).ok()?;
    metadata.get("field_name_map")?.as_object().cloned()
}

fn decode_drawer_record_from_disk(
    value: serde_json::Value,
    field_name_map: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(field_name, field_value)| {
                    let logical_field_name = field_name_map
                        .get(&field_name)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(field_name.as_str())
                        .to_string();
                    (
                        logical_field_name,
                        decode_drawer_record_from_disk(field_value, field_name_map),
                    )
                })
                .collect(),
        ),
        serde_json::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(|value| decode_drawer_record_from_disk(value, field_name_map))
                .collect(),
        ),
        other => other,
    }
}

fn drawer_tombstone_count(path: &Path) -> usize {
    if !path.exists() {
        return 0;
    }

    let reader = DatabaseReader::open_drawer(path).expect("drawer should open");
    let mut count = 0usize;
    reader
        .stream_with_offsets(|_offset, slot| {
            if BsonBinaryFormat::is_tombstone(slot) {
                count += 1;
            }
        })
        .expect("drawer should stream");
    count
}

fn backup_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn reverse_relationship_sidecar_exists(database: &TempDatabase) -> bool {
    database.path.join(".reverse_relationships.json").exists()
}

struct ReadTarget {
    filter: OperationFilter,
    options: OperationOptions,
}

impl From<OperationFilter> for ReadTarget {
    fn from(filter: OperationFilter) -> Self {
        Self {
            filter,
            options: OperationOptions::default(),
        }
    }
}

impl From<(OperationFilter, OperationOptions)> for ReadTarget {
    fn from((filter, options): (OperationFilter, OperationOptions)) -> Self {
        Self { filter, options }
    }
}

fn read_records<T>(engine: &WardrobeEngine, target: T) -> std::io::Result<Vec<serde_json::Value>>
where
    T: Into<ReadTarget>,
{
    let target = target.into();
    match engine.read(target.filter, target.options)? {
        ReadResult::Records(records) => records
            .into_iter()
            .map(|record| record.to_json_value())
            .collect(),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected records, got {other:?}"),
        )),
    }
}

fn read_record<T>(engine: &WardrobeEngine, target: T) -> std::io::Result<Option<serde_json::Value>>
where
    T: Into<ReadTarget>,
{
    let target = target.into();
    match engine.read(target.filter, target.options)? {
        ReadResult::Record(record) => record.map(|value| value.to_json_value()).transpose(),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected record, got {other:?}"),
        )),
    }
}

fn upsert_one(
    engine: &WardrobeEngine,
    drawer_name: &str,
    payload: serde_json::Value,
) -> std::io::Result<String> {
    engine
        .upsert(
            payload,
            OperationFilter::drawer(drawer_name),
            None::<OperationOptions>,
        )
        .map(|result| {
            result
                .into_pointers()
                .pop()
                .expect("single-object upsert should return one pointer")
        })
}

fn upsert_batch(
    engine: &WardrobeEngine,
    drawer_name: &str,
    records: Vec<serde_json::Value>,
) -> std::io::Result<Vec<String>> {
    engine
        .upsert(
            serde_json::Value::Array(records),
            OperationFilter::drawer(drawer_name),
            None::<OperationOptions>,
        )
        .map(|result| result.into_pointers())
}

fn create_inventory(result: CreateResult) -> StorageInventory {
    match result {
        CreateResult::StorageInventory(inventory) => inventory,
        other => panic!("expected storage inventory, got {other:?}"),
    }
}

fn status_tenants(engine: &WardrobeEngine) -> std::io::Result<Vec<String>> {
    engine.status(StatusRequest::tenants())
}

fn status_databases(engine: &WardrobeEngine) -> std::io::Result<Vec<StorageInventory>> {
    engine.status(StatusRequest::wardrobes())
}

fn status_schemas(engine: &WardrobeEngine, wardrobe_name: &str) -> std::io::Result<Vec<String>> {
    engine.status(StatusRequest::bays(wardrobe_name))
}

fn status_drawers(
    engine: &WardrobeEngine,
    wardrobe_name: &str,
    bay_name: &str,
) -> std::io::Result<Vec<StorageInventory>> {
    engine.status(StatusRequest::drawers(wardrobe_name, bay_name))
}

fn status_storage(engine: &WardrobeEngine) -> std::io::Result<wardrobe_embedded::StorageDiagnosis> {
    engine.status(StatusRequest::storage())
}

fn status_wal(
    engine: &WardrobeEngine,
    wardrobe_name: Option<&str>,
) -> std::io::Result<wardrobe_embedded::WalVerification> {
    engine.status(StatusRequest::wal(wardrobe_name))
}

fn status_cached_drawer_count(engine: &WardrobeEngine) -> std::io::Result<usize> {
    engine.status(StatusRequest::cached_drawer_count())
}

#[test]
fn embedded_engine_opens_direct_storage_path_and_writes_records() {
    let database = TempDatabase::new("embedded_engine_direct_storage_path");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let pointer = engine
        .upsert(
            json!({
                "_id": "@gem:lnk_embedded_target",
                "element": "Fire"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("embedded engine should write directly");

    assert_eq!(pointer, vec!["@gem:embedded_target".to_string()]);
    assert!(database.path.join("gem.drw").is_file());
    assert_eq!(
        engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("count should succeed"),
        1
    );
}

#[test]
fn diagnose_storage_reports_recursive_storage_bytes() {
    let database = TempDatabase::new("diagnose_storage_reports_recursive_bytes");
    let nested_directory = database.path.join("nested").join("storage");
    fs::create_dir_all(&nested_directory).expect("nested directory should create");
    fs::write(nested_directory.join("manual.bin"), [1_u8, 2, 3, 4])
        .expect("manual fixture should write");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "diagnose_fire",
                "element": "Fire"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("record should upsert");

    let diagnosis = status_storage(&engine).expect("diagnosis should be available");

    assert_eq!(diagnosis.storage_directory, database_directory);
    assert!(diagnosis.storage_bytes >= 4);
    assert_eq!(diagnosis.drawer_count, 1);
    assert_eq!(diagnosis.drawers, vec!["gem".to_string()]);
}

#[test]
fn find_all_loads_existing_drawer_files_after_restart() {
    let database = TempDatabase::new("find_all_loads_existing_drawer_files");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@weapon:lnk_test_weapon",
                    "name": "Test Sword",
                    "gem": {
                        "_id": "@gem:lnk_test_gem",
                        "element": "Light",
                        "potency": 9001
                    }
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("database should reinitialize");
    let weapons = read_records(&restarted_engine, OperationFilter::drawer("weapon"))
        .expect("weapons should load");

    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["name"], "Test Sword");
    assert_eq!(weapons[0]["gem"]["element"], "Light");
}

#[test]
fn upsert_rejects_non_object_payload() {
    let database = TempDatabase::new("upsert_rejects_non_object_payload");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");

    let error = engine
        .upsert(
            json!(["not", "an", "object"]),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect_err("non-object payload should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn find_by_id_returns_none_for_missing_drawer_and_does_not_create_files() {
    let database = TempDatabase::new("find_by_id_missing_drawer");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");

    let result = read_record(&engine, OperationFilter::pointer("@missing:lnk_any"))
        .expect("missing drawer lookup should not fail");

    assert!(result.is_none());
    assert!(!Path::new(&database_directory).join("missing.drw").exists());
    assert!(
        !Path::new(&database_directory)
            .join("missing_index.drw")
            .exists()
    );
}

#[test]
fn find_by_id_rejects_malformed_pointer() {
    let database = TempDatabase::new("find_by_id_rejects_malformed_pointer");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");

    let error = read_record(&engine, OperationFilter::pointer("not-a-pointer"))
        .expect_err("malformed pointer should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn find_by_id_hydrates_without_id_fields() {
    let database = TempDatabase::new("find_by_id_hydrates_without_id_fields");
    let database_directory = database.path.to_string_lossy().into_owned();

    let weapon_pointer = {
        let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");
        upsert_one(
            &engine,
            "weapon",
            json!({
                "name": "Edge",
                "gem": {
                    "element": "Arc",
                    "potency": 1234
                }
            }),
        )
        .expect("weapon should upsert")
    };

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("database should reinitialize");
    let found = read_record(&restarted_engine, OperationFilter::pointer(&weapon_pointer))
        .expect("lookup should succeed")
        .expect("record should exist");

    assert!(found.get("_id").is_none());
    assert!(found["gem"].get("_id").is_none());
    assert_eq!(found["gem"]["element"], "Arc");
}

#[test]
fn find_all_keeps_pointer_when_target_record_is_missing() {
    let database = TempDatabase::new("find_all_keeps_pointer_when_target_record_is_missing");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("database should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@weapon:lnk_has_missing_target",
                    "name": "Fragment",
                    "gem": "@gem:lnk_does_not_exist"
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("database should reinitialize");
    let weapons = read_records(&restarted_engine, OperationFilter::drawer("weapon"))
        .expect("find_all should succeed");

    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["gem"], "@gem:does_not_exist");
}

#[test]
fn us_013_find_all_auto_loads_drawers_and_hydrates_linked_drawers_on_demand() {
    let database = TempDatabase::new("us_013");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@weapon:lnk_lazy_weapon",
                    "name": "Moonblade",
                    "damage": 120,
                    "gem": {
                        "_id": "@gem:lnk_lazy_gem",
                        "element": "Void",
                        "potency": 4242
                    }
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon with nested gem should upsert");
    }

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");
    let weapons = read_records(&restarted_engine, OperationFilter::drawer("weapon"))
        .expect("find_all should auto-load weapon drawer from disk");

    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["name"].as_str(), Some("Moonblade"));
    assert_eq!(weapons[0]["gem"]["element"].as_str(), Some("Void"));
    assert_eq!(weapons[0]["gem"]["potency"].as_u64(), Some(4242));
}

#[test]
fn us_013_reads_do_not_auto_create_missing_drawers() {
    let database = TempDatabase::new("us_013_missing_drawers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let records = read_records(&engine, OperationFilter::drawer("missing"))
        .expect("find_all should succeed for missing drawers");
    assert!(records.is_empty());

    let by_id = read_record(&engine, OperationFilter::pointer("@missing:lnk_example"))
        .expect("find_by_id should succeed for missing drawers");
    assert!(by_id.is_none());

    assert!(!database.path.join("missing.drw").exists());
    assert!(!database.path.join("missing_index.drw").exists());
}

#[test]
fn us_014_safe_engine_hydration_resolves_nested_records_after_restart() {
    let database = TempDatabase::new("us_014");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@character:lnk_safe_character",
                    "name": "Grace",
                    "weapon": {
                        "_id": "@weapon:lnk_safe_weapon",
                        "name": "Spear",
                        "damage": 64,
                        "gem": {
                            "_id": "@gem:lnk_safe_gem",
                            "element": "Storm",
                            "potency": 8080
                        }
                    }
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("complex character should upsert");
    }

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");
    let characters = read_records(&restarted_engine, OperationFilter::drawer("character"))
        .expect("characters should hydrate after restart");

    assert_eq!(characters.len(), 1);
    assert_eq!(characters[0]["weapon"]["name"].as_str(), Some("Spear"));
    assert_eq!(
        characters[0]["weapon"]["gem"]["element"].as_str(),
        Some("Storm")
    );
    assert_eq!(
        characters[0]["weapon"]["gem"]["_id"].as_str(),
        Some("safe_gem")
    );
}

#[test]
fn us_018_id_only_subobject_normalizes_raw_ids_and_preserves_child_record() {
    let database = TempDatabase::new("us_018_id_only_raw_reference");
    let database_directory = database.path.to_string_lossy().into_owned();
    let application_gem_id = "existing_gem";
    let wardrobe_gem_id = "@gem:lnk_existing_gem";
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "gem": {
                    "type": "M:1",
                    "target_drawer": "gem"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": wardrobe_gem_id,
                "element": "Solar",
                "potency": 777
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_uses_existing_gem",
                "name": "Sun Pike",
                "gem": {
                    "_id": application_gem_id
                }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert with raw id-only gem reference");

    let gem_records = drawer_records_from_disk(&database.path.join("gem.drw"));
    assert_eq!(drawer_tombstone_count(&database.path.join("gem.drw")), 0);
    assert!(
        gem_records
            .iter()
            .any(|record| record["element"] == "Solar")
    );

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gem"] == "@gem:existing_gem")
    );

    let found_gem = read_record(&engine, OperationFilter::pointer(wardrobe_gem_id))
        .expect("gem lookup should succeed")
        .expect("gem should still exist");
    assert_eq!(found_gem["element"], "Solar");
    assert_eq!(found_gem["potency"], 777);

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapon lookup should succeed");
    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["gem"]["element"], "Solar");
}

#[test]
fn bug_018_command_read_hydrates_fully_qualified_plant_type_pointer() {
    let database = TempDatabase::new("bug_018_command_read_hydrates_plant_type");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    let plant_type_id = "fab3d886c9094b61bd6cbd1806daac0e";

    engine
        .create(CreateRequest::wardrobe("nispuk"))
        .expect("database should create");
    engine
        .create(CreateRequest::bay("nispuk", "default"))
        .expect("schema should create");
    engine
        .create(CreateRequest::drawer("nispuk", "default", "plant_types"))
        .expect("plant types drawer should create");
    engine
        .create(CreateRequest::drawer("nispuk", "default", "plants"))
        .expect("plants drawer should create");
    engine
        .alter(AlterRequest::schema_rule(
            "nispuk/default/plants",
            "add",
            "relationship",
            "plantType",
            json!({
                "type": "M:1",
                "target_drawer": "nispuk/default/plant_types"
            }),
        ))
        .expect("plant type relationship should create");
    engine
        .upsert(
            json!({
                "_id": plant_type_id,
                "name": "Aloha Mix",
                "scientificName": "Tropacolum majus",
                "category": "flower",
                "variety": "Hummingbird Nasturtium"
            }),
            OperationFilter::drawer("nispuk/default/plant_types"),
            None::<OperationOptions>,
        )
        .expect("plant type should upsert");
    engine
        .upsert(
            json!({
                "_id": "c21b0f6f-b6cb-4a34-a72b-c39568a7e0c5",
                "plantType": {
                    "_id": plant_type_id
                },
                "bed": "1",
                "quantity": 1
            }),
            OperationFilter::drawer("nispuk/default/plants"),
            None::<OperationOptions>,
        )
        .expect("plant should upsert");

    let hydrated = engine
        .execute_command(read_command(OperationFilter::drawer(
            "nispuk/default/plants",
        )))
        .expect("command read should succeed");
    let CommandResult::Read(ReadResult::Records(records)) = hydrated else {
        panic!("expected hydrated records");
    };
    assert_eq!(records[0]["plantType"]["name"], "Aloha Mix");
    assert_eq!(
        records[0]["plantType"]["_id"],
        "fab3d886c9094b61bd6cbd1806daac0e"
    );
}

#[test]
fn us_018_id_only_subobject_accepts_preformatted_pointers() {
    let database = TempDatabase::new("us_018_preformatted_reference");
    let database_directory = database.path.to_string_lossy().into_owned();
    let gem_id = "@gem:lnk_existing_gem";

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": gem_id,
                "element": "Nebula",
                "potency": 313
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_preformatted_reference",
                "name": "Star Lance",
                "gem": {
                    "_id": gem_id
                }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert with preformatted reference");

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gem"] == "@gem:existing_gem")
    );

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapon lookup should succeed");
    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["gem"]["element"], "Nebula");
}

#[test]
fn us_018_full_subobject_is_upserted_and_parent_stores_reference() {
    let database = TempDatabase::new("us_018_full_subobject");
    let database_directory = database.path.to_string_lossy().into_owned();

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_full_child",
                "name": "Moon Staff",
                "gem": {
                    "_id": "@gem:lnk_full_child_gem",
                    "element": "Lunar",
                    "potency": 123
                }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert with full child object");

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gem"] == "@gem:full_child_gem")
    );

    let found_gem = read_record(&engine, OperationFilter::pointer("@gem:lnk_full_child_gem"))
        .expect("gem lookup should succeed")
        .expect("gem should exist");
    assert_eq!(found_gem["element"], "Lunar");

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapon lookup should succeed");
    assert_eq!(weapons[0]["gem"]["potency"], 123);
}

#[test]
fn us_121_field_name_encoding_preserves_relationship_hydration() {
    let database = TempDatabase::new("us_121_encoded_relationship_hydration");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_one(
        &engine,
        "gem",
        json!({
            "_id": "encoded_fire",
            "element": "Fire",
            "clarity": "flawless"
        }),
    )
    .expect("gem should upsert");
    upsert_one(
        &engine,
        "weapon",
        json!({
            "_id": "encoded_blade",
            "name": "Encoded Blade",
            "gem": "@gem:encoded_fire"
        }),
    )
    .expect("weapon should upsert");

    let raw_weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        raw_weapon_records
            .iter()
            .any(|record| record["gem"] == "@gem:encoded_fire")
    );

    let weapon = read_record(&engine, OperationFilter::pointer("@weapon:encoded_blade"))
        .expect("weapon lookup should succeed")
        .expect("weapon should exist");
    assert_eq!(weapon["name"], "Encoded Blade");
    assert_eq!(weapon["gem"]["element"], "Fire");
    assert_eq!(weapon["gem"]["clarity"], "flawless");
}

#[test]
fn us_052_primary_ids_are_stored_clean_while_references_keep_drawer_routing() {
    let database = TempDatabase::new("us_052_clean_primary_ids");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let character_pointer = upsert_one(
        &engine,
        "character",
        json!({
            "_id": "@character:lnk_us_052_owner",
            "name": "Clean Owner"
        }),
    )
    .expect("character should upsert");
    assert_eq!(character_pointer, "@character:us_052_owner");

    let weapon_pointer = upsert_one(
        &engine,
        "weapon",
        json!({
            "_id": "lnk_us_052_weapon",
            "name": "Clean Blade",
            "character": { "_id": "@character:lnk_us_052_owner" }
        }),
    )
    .expect("weapon should upsert");
    assert_eq!(weapon_pointer, "@weapon:us_052_weapon");

    let character_records = drawer_records_from_disk(&database.path.join("character.drw"));
    assert!(
        character_records
            .iter()
            .any(|record| record["_id"] == "us_052_owner")
    );

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["_id"] == "us_052_weapon")
    );
    assert!(
        weapon_records
            .iter()
            .any(|record| record["character"] == "@character:us_052_owner")
    );

    let legacy_lookup = read_record(
        &engine,
        OperationFilter::pointer("@weapon:lnk_us_052_weapon"),
    )
    .expect("legacy lookup should succeed")
    .expect("weapon should exist");
    assert_eq!(legacy_lookup["name"], "Clean Blade");

    let clean_lookup = read_record(&engine, OperationFilter::pointer("@weapon:us_052_weapon"))
        .expect("clean lookup should succeed")
        .expect("weapon should exist");
    assert_eq!(clean_lookup["character"]["name"], "Clean Owner");
}

#[test]
fn us_053_inline_routing_registers_polymorphic_alias_and_hydrates_targets() {
    let database = TempDatabase::new("us_053_polymorphic_alias");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_053_fire",
                "element": "Fire"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "@rune:lnk_us_053_guard",
                "school": "Guard"
            }),
            OperationFilter::drawer("rune"),
            None::<OperationOptions>,
        )
        .expect("rune should upsert");
    engine
        .upsert(
            json!({
                "_id": "@artifact:lnk_us_053_satchel",
                "name": "Satchel",
                "attachments": [
                    "@gem:lnk_us_053_fire",
                    "@rune:lnk_us_053_guard"
                ]
            }),
            OperationFilter::drawer("artifact"),
            None::<OperationOptions>,
        )
        .expect("artifact should upsert");

    let metadata_contents = fs::read_to_string(database.path.join("artifact_meta.drw"))
        .expect("artifact metadata should be readable");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse");
    assert_eq!(
        metadata["relationship_constraints"]["attachments"]["type"],
        "polymorphic"
    );
    assert_eq!(
        metadata["relationship_constraints"]["attachments"]["target_drawers"],
        json!(["gem", "rune"])
    );

    let artifact_records = drawer_records_from_disk(&database.path.join("artifact.drw"));
    assert!(
        artifact_records.iter().any(
            |record| record["attachments"] == json!(["@gem:us_053_fire", "@rune:us_053_guard"])
        )
    );

    let artifacts = read_records(&engine, OperationFilter::drawer("artifact"))
        .expect("artifact lookup should succeed");
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0]["attachments"][0]["element"], "Fire");
    assert_eq!(artifacts[0]["attachments"][1]["school"], "Guard");
}

#[test]
fn us_053_self_referencing_alias_resolves_clean_string_keys() {
    let database = TempDatabase::new("us_053_self_reference_alias");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "spouse": {
                    "target_drawer": "character"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "alex",
                "name": "Alex"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("first character should upsert");
    engine
        .upsert(
            json!({
                "_id": "sam",
                "name": "Sam",
                "spouse": "alex"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("self-referencing character should upsert");

    let character_records = drawer_records_from_disk(&database.path.join("character.drw"));
    assert!(
        character_records
            .iter()
            .any(|record| record["spouse"] == "@character:alex")
    );

    let sam = read_record(&engine, OperationFilter::pointer("@character:sam"))
        .expect("lookup should succeed")
        .expect("sam should exist");
    assert_eq!(sam["name"], "Sam");
    assert_eq!(sam["spouse"]["name"], "Alex");
}

#[test]
fn us_019_scalar_arrays_are_preserved_on_upsert() {
    let database = TempDatabase::new("us_019_scalar_arrays");
    let database_directory = database.path.to_string_lossy().into_owned();

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@character:lnk_array_scalars",
                "name": "Array Keeper",
                "tags": ["tank", "support", "night-watch"],
                "scores": [10, 20, 30]
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert with scalar arrays");

    let character_records = drawer_records_from_disk(&database.path.join("character.drw"));
    assert!(character_records.iter().any(|record| record["tags"]
        == json!(["tank", "support", "night-watch"])
        && record["scores"] == json!([10, 20, 30])));

    let characters = read_records(&engine, OperationFilter::drawer("character"))
        .expect("character lookup should succeed");
    assert_eq!(
        characters[0]["tags"],
        json!(["tank", "support", "night-watch"])
    );
    assert_eq!(characters[0]["scores"], json!([10, 20, 30]));
}

#[test]
fn us_019_pointer_arrays_are_hydrated_in_order() {
    let database = TempDatabase::new("us_019_pointer_arrays");
    let database_directory = database.path.to_string_lossy().into_owned();

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_array_fire",
                "element": "Fire",
                "potency": 10
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("fire gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_array_water",
                "element": "Water",
                "potency": 20
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("water gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_pointer_array",
                "name": "Twin Wand",
                "gems": ["@gem:lnk_array_fire", "@gem:lnk_array_water"]
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert with pointer array");

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapon lookup should succeed");
    assert_eq!(weapons[0]["gems"][0]["element"], "Fire");
    assert_eq!(weapons[0]["gems"][1]["element"], "Water");
}

#[test]
fn us_019_id_only_object_arrays_are_normalized_to_references() {
    let database = TempDatabase::new("us_019_id_only_object_arrays");
    let database_directory = database.path.to_string_lossy().into_owned();
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "gems": {
                    "type": "M:M",
                    "target_drawer": "gem"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_array_existing_fire",
                "element": "Fire",
                "potency": 111
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("fire gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_array_existing_air",
                "element": "Air",
                "potency": 222
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("air gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_id_only_array",
                "name": "Reference Bow",
                "gems": [
                    { "_id": "array_existing_fire" },
                    { "_id": "@gem:lnk_array_existing_air" }
                ]
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert with id-only array references");

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(weapon_records.iter().any(|record| {
        record["gems"] == json!(["@gem:array_existing_fire", "@gem:array_existing_air"])
    }));

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapon lookup should succeed");
    assert_eq!(weapons[0]["gems"][0]["element"], "Fire");
    assert_eq!(weapons[0]["gems"][1]["element"], "Air");
}

#[test]
fn us_019_full_nested_object_arrays_are_upserted_and_hydrated() {
    let database = TempDatabase::new("us_019_full_nested_object_arrays");
    let database_directory = database.path.to_string_lossy().into_owned();

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@character:lnk_nested_array_owner",
                "name": "Grace",
                "weapons": [
                    {
                        "_id": "@weapon:lnk_array_spear",
                        "name": "Spear",
                        "gems": [
                            {
                                "_id": "@gem:lnk_array_storm",
                                "element": "Storm",
                                "potency": 8080
                            }
                        ]
                    },
                    {
                        "_id": "@weapon:lnk_array_shield",
                        "name": "Shield",
                        "gems": [
                            {
                                "_id": "@gem:lnk_array_earth",
                                "element": "Earth",
                                "potency": 4040
                            }
                        ]
                    }
                ]
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert with nested object arrays");

    let character_records = drawer_records_from_disk(&database.path.join("character.drw"));
    assert!(
        character_records
            .iter()
            .any(|record| record["weapons"]
                == json!(["@weapon:array_spear", "@weapon:array_shield"]))
    );

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gems"] == json!(["@gem:array_storm"]))
    );
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gems"] == json!(["@gem:array_earth"]))
    );

    let characters = read_records(&engine, OperationFilter::drawer("character"))
        .expect("character lookup should succeed");
    assert_eq!(characters[0]["weapons"][0]["name"], "Spear");
    assert_eq!(characters[0]["weapons"][0]["gems"][0]["element"], "Storm");
    assert_eq!(characters[0]["weapons"][1]["name"], "Shield");
    assert_eq!(characters[0]["weapons"][1]["gems"][0]["element"], "Earth");
}

#[test]
fn us_020_delete_by_id_tombstones_record_and_hides_future_lookups() {
    let database = TempDatabase::new("us_020_delete_by_id");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@gem:lnk_delete_engine",
                    "element": "Solar",
                    "potency": 777
                }),
                OperationFilter::drawer("gem"),
                None::<OperationOptions>,
            )
            .expect("gem should upsert");

        let deleted = engine
            .delete(
                OperationFilter::pointer("@gem:lnk_delete_engine"),
                None::<OperationOptions>,
            )
            .expect("delete should succeed");
        assert_eq!(deleted, 1);
        assert!(
            read_record(&engine, OperationFilter::pointer("@gem:lnk_delete_engine"))
                .expect("lookup should succeed")
                .is_none()
        );
        assert!(
            read_records(&engine, OperationFilter::drawer("gem"))
                .expect("find all should succeed")
                .is_empty()
        );
    }

    assert!(drawer_tombstone_count(&database.path.join("gem.drw")) >= 1);

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@gem:lnk_delete_engine")
        )
        .expect("lookup should succeed after restart")
        .is_none()
    );
}

#[test]
fn us_020_delete_by_id_returns_false_for_missing_record_in_existing_drawer() {
    let database = TempDatabase::new("us_020_delete_missing_record");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_existing",
                "element": "Solar"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    let deleted = engine
        .delete(
            OperationFilter::pointer("@gem:lnk_missing"),
            None::<OperationOptions>,
        )
        .expect("delete against existing drawer should succeed");

    assert_eq!(deleted, 0);
}

#[test]
fn us_020_delete_by_filter_deletes_matching_records_and_returns_count() {
    let database = TempDatabase::new("us_020_delete_by_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "lnk_delete_filter_fire",
                "element": "Fire"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("first gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "lnk_delete_filter_water",
                "element": "Water"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("second gem should upsert");

    let deleted = engine
        .delete(
            OperationFilter::query_in("gem", json!({ "element": "Fire" })),
            OperationOptions::new().multi(true),
        )
        .expect("delete by filter should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(
            &engine,
            OperationFilter::pointer("@gem:lnk_delete_filter_fire")
        )
        .expect("deleted record lookup should succeed")
        .is_none()
    );
    assert!(
        read_record(
            &engine,
            OperationFilter::pointer("@gem:lnk_delete_filter_water")
        )
        .expect("remaining record lookup should succeed")
        .is_some()
    );
}

#[test]
fn us_054_delete_accepts_explicit_storage_locator() {
    let database = TempDatabase::new("us_054_delete_explicit_locator");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_054_explicit",
                "element": "Locator"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    let deleted = engine
        .delete(
            StorageLocator::explicit("gem", "us_054_explicit"),
            None::<OperationOptions>,
        )
        .expect("explicit locator delete should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(&engine, OperationFilter::pointer("@gem:us_054_explicit"))
            .expect("lookup should succeed")
            .is_none()
    );
}

#[test]
fn us_054_delete_accepts_inline_storage_locator() {
    let database = TempDatabase::new("us_054_delete_inline_locator");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "us_054_inline",
                "element": "Inline"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    let deleted = engine
        .delete(
            StorageLocator::inline("@gem:us_054_inline"),
            None::<OperationOptions>,
        )
        .expect("inline locator delete should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(&engine, OperationFilter::pointer("@gem:us_054_inline"))
            .expect("lookup should succeed")
            .is_none()
    );
}

#[test]
fn delete_by_id_accepts_deep_structural_pointer() {
    let database = TempDatabase::new("bug_005_deep_structural_delete");
    let database_directory = database.path.to_string_lossy().into_owned();
    fs::create_dir_all(database.path.join("basic-usage").join("public"))
        .expect("nested storage path should exist");
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let pointer = engine
        .upsert(
            json!({
                "_id": "user-02",
                "name": "Marcus"
            }),
            OperationFilter::drawer("basic-usage/public/user"),
            None::<OperationOptions>,
        )
        .expect("nested user should upsert");
    assert_eq!(
        pointer,
        vec!["@basic-usage/public/user:user-02".to_string()]
    );

    let deleted = engine
        .delete(
            OperationFilter::pointer("basic-usage/public/user/user-02"),
            None::<OperationOptions>,
        )
        .expect("structural pointer delete should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(
            &engine,
            OperationFilter::pointer("@basic-usage/public/user:user-02")
        )
        .expect("lookup should succeed")
        .is_none()
    );
}

#[test]
fn us_054_delete_by_id_accepts_tuple_locator_conversion() {
    let database = TempDatabase::new("us_054_delete_tuple_locator");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_054_tuple",
                "element": "Tuple"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");

    let deleted = engine
        .delete(("gem", "lnk_us_054_tuple"), None::<OperationOptions>)
        .expect("tuple locator delete should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(&engine, OperationFilter::pointer("@gem:us_054_tuple"))
            .expect("lookup should succeed")
            .is_none()
    );
}

#[test]
fn us_020_delete_by_id_errors_for_missing_drawer() {
    let database = TempDatabase::new("us_020_delete_missing_drawer");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = engine
        .delete(
            OperationFilter::pointer("@missing:lnk_any"),
            None::<OperationOptions>,
        )
        .expect_err("missing drawer should error");

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn us_030_cascade_delete_uses_metadata_rules_leaf_first() {
    let database = TempDatabase::new("us_030_cascade_delete");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@character:lnk_cascade_owner",
                    "name": "Grace",
                    "weapons": [
                        {
                            "_id": "@weapon:lnk_cascade_spear",
                            "name": "Spear",
                            "gems": [
                                {
                                    "_id": "@gem:lnk_cascade_storm",
                                    "element": "Storm",
                                    "potency": 8080
                                }
                            ]
                        }
                    ]
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("character graph should upsert");
    }

    write_cascade_delete_rules(&database, "character", &["weapons"]);
    write_cascade_delete_rules(&database, "weapon", &["gems"]);

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");
    let deleted = restarted_engine
        .delete(
            OperationFilter::pointer("@character:lnk_cascade_owner"),
            None::<OperationOptions>,
        )
        .expect("cascade delete should succeed");

    assert_eq!(deleted, 1);
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@character:lnk_cascade_owner")
        )
        .expect("character lookup should succeed")
        .is_none()
    );
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@weapon:lnk_cascade_spear")
        )
        .expect("weapon lookup should succeed")
        .is_none()
    );
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@gem:lnk_cascade_storm")
        )
        .expect("gem lookup should succeed")
        .is_none()
    );
}

#[test]
fn us_030_delete_preserves_links_not_configured_for_cascade() {
    let database = TempDatabase::new("us_030_preserve_non_cascade_links");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@character:lnk_preserve_owner",
                    "name": "Grace",
                    "weapon": {
                        "_id": "@weapon:lnk_preserved_weapon",
                        "name": "Spear"
                    }
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("character graph should upsert");
    }

    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");
    restarted_engine
        .delete(
            OperationFilter::pointer("@character:lnk_preserve_owner"),
            None::<OperationOptions>,
        )
        .expect("delete should succeed");

    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@character:lnk_preserve_owner")
        )
        .expect("character lookup should succeed")
        .is_none()
    );
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@weapon:lnk_preserved_weapon")
        )
        .expect("weapon lookup should succeed")
        .is_some()
    );
}

#[test]
fn find_by_id_handles_cyclic_links_without_recursive_overflow() {
    let database = TempDatabase::new("find_by_id_handles_cyclic_links");
    let database_directory = database.path.to_string_lossy().into_owned();

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    engine
        .upsert(
            json!({
                "_id": "@node:lnk_a",
                "name": "Node A",
                "next": "@node:lnk_b"
            }),
            OperationFilter::drawer("node"),
            None::<OperationOptions>,
        )
        .expect("first node should upsert");
    engine
        .upsert(
            json!({
                "_id": "@node:lnk_b",
                "name": "Node B",
                "next": "@node:lnk_a"
            }),
            OperationFilter::drawer("node"),
            None::<OperationOptions>,
        )
        .expect("second node should upsert");

    let hydrated = read_record(&engine, OperationFilter::pointer("@node:lnk_a"))
        .expect("lookup should succeed")
        .expect("record should exist");

    assert_eq!(hydrated["name"], "Node A");
    assert_eq!(hydrated["next"]["name"], "Node B");
    assert_eq!(hydrated["next"]["next"], "@node:a");
}

#[test]
fn us_031_find_by_filter_matches_exact_properties_and_string_wildcards() {
    let database = TempDatabase::new("us_031_property_and_wildcard_matches");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_031_sunblade",
                "name": "Sunblade",
                "damage": 120
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("sunblade should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_031_moonblade",
                "name": "Moonblade",
                "damage": 90
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("moonblade should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_031_storm_spear",
                "name": "Storm Spear",
                "damage": 120
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("storm spear should upsert");

    let by_damage = read_records(
        &engine,
        OperationFilter::query_in("weapon", json!({ "damage": 120 })),
    )
    .expect("damage filter should succeed");
    assert_eq!(by_damage.len(), 2);

    let by_name = read_records(
        &engine,
        OperationFilter::query_in("weapon", json!({ "name": "%blade" })),
    )
    .expect("wildcard filter should succeed");
    assert_eq!(by_name.len(), 2);
    assert_eq!(by_name[0]["name"], "Sunblade");
    assert_eq!(by_name[1]["name"], "Moonblade");
}

#[test]
fn us_031_find_by_filter_matches_reference_ids_against_stored_pointers() {
    let database = TempDatabase::new("us_031_reference_matches");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_031_fire",
                "element": "Fire",
                "potency": 500
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("fire gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_031_ice",
                "element": "Ice",
                "potency": 300
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("ice gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_031_flare",
                "name": "Flare",
                "gem": { "_id": "@gem:lnk_us_031_fire" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("flare should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_031_frost",
                "name": "Frost",
                "gem": { "_id": "@gem:lnk_us_031_ice" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("frost should upsert");

    let matched = read_records(
        &engine,
        OperationFilter::query_in("weapon", json!({ "gem": { "_id": "us_031_fire" } })),
    )
    .expect("reference filter should succeed");

    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["name"], "Flare");
    assert_eq!(matched[0]["gem"]["element"], "Fire");
}

#[test]
fn us_031_find_by_filter_matches_numeric_range_operators() {
    let database = TempDatabase::new("us_031_numeric_range_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "book",
        vec![
            json!({ "_id": "range_low", "title": "Low", "quantity": 9 }),
            json!({ "_id": "range_mid", "title": "Mid", "quantity": 15 }),
            json!({ "_id": "range_high", "title": "High", "quantity": 21 }),
        ],
    )
    .expect("range fixtures should upsert");

    let matched = read_records(
        &engine,
        OperationFilter::query_in("book", json!({ "quantity": { "$gte": 10, "$lte": 20 } })),
    )
    .expect("numeric range filter should succeed");

    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["_id"], "range_mid");
}

#[test]
fn us_031_find_by_filter_rejects_non_object_filters() {
    let database = TempDatabase::new("us_031_rejects_non_object_filters");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = read_records(
        &engine,
        OperationFilter::query_in("weapon", json!(["not", "an", "object"])),
    )
    .expect_err("non-object filter should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn us_104_find_by_filter_intersects_declared_secondary_indexes() {
    let database = TempDatabase::new("us_104_indexed_filter_intersection");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "book",
        vec![
            json!({
                "_id": "book_a",
                "title": "Indexed Alpha",
                "author_id": "entity_a",
                "editor_id": "entity_a",
                "purge_bucket": 0
            }),
            json!({
                "_id": "book_b",
                "title": "Indexed Beta",
                "author_id": "entity_a",
                "editor_id": "entity_b",
                "purge_bucket": 0
            }),
            json!({
                "_id": "book_c",
                "title": "Indexed Gamma",
                "author_id": "entity_a",
                "editor_id": "entity_a",
                "purge_bucket": 1
            }),
            json!({
                "_id": "book_d",
                "title": "Other Delta",
                "author_id": "entity_b",
                "editor_id": "entity_a",
                "purge_bucket": 0
            }),
        ],
    )
    .expect("book batch should upsert");

    for field_name in ["author_id", "editor_id", "purge_bucket"] {
        engine
            .alter(AlterRequest::schema_rule(
                "book",
                "add",
                "index",
                field_name,
                json!({ "kind": "index" }),
            ))
            .expect("index should be registered");
    }

    let mut record_ids = read_records(
        &engine,
        OperationFilter::query_in(
            "book",
            json!({
                "author_id": "entity_a",
                "editor_id": "entity_a",
                "purge_bucket": 0
            }),
        ),
    )
    .expect("indexed filter should succeed")
    .into_iter()
    .map(|record| {
        record["_id"]
            .as_str()
            .expect("record id should be a string")
            .to_string()
    })
    .collect::<Vec<_>>();
    record_ids.sort();

    assert_eq!(record_ids, vec!["book_a".to_string()]);
    assert_eq!(
        engine
            .count(
                OperationFilter::query_in(
                    "book",
                    json!({
                        "author_id": "entity_a",
                        "editor_id": "entity_a",
                        "purge_bucket": 0
                    })
                ),
                None::<OperationOptions>
            )
            .expect("indexed count should succeed"),
        1
    );

    let wildcard_records = read_records(
        &engine,
        OperationFilter::query_in("book", json!({ "title": "Indexed %" })),
    )
    .expect("unsupported wildcard filter should fall back");
    assert_eq!(wildcard_records.len(), 3);
}

#[test]
fn us_032_count_uses_metadata_fast_path_when_no_filter_is_provided() {
    let database = TempDatabase::new("us_032_count_no_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_032_flare",
                "name": "Flare",
                "gem": "@missing:lnk_unresolved"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("first weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_032_frost",
                "name": "Frost"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("second weapon should upsert");

    let total = engine
        .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
        .expect("count without filter should succeed");

    assert_eq!(total, 2);
    assert!(!database.path.join("missing.drw").exists());
    assert!(!database.path.join("missing_index.drw").exists());
}

#[test]
fn us_032_count_matches_filter_semantics_without_hydrating_records() {
    let database = TempDatabase::new("us_032_count_filtered_matches");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_032_fire",
                "element": "Fire",
                "potency": 500
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("fire gem should upsert");
    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_032_ice",
                "element": "Ice",
                "potency": 300
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("ice gem should upsert");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_032_blaze",
                "name": "Blazeblade",
                "damage": 120,
                "gem": { "_id": "@gem:lnk_us_032_fire" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("blazeblade should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_032_frost",
                "name": "Frostblade",
                "damage": 90,
                "gem": { "_id": "@gem:lnk_us_032_ice" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("frostblade should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_032_storm",
                "name": "Storm Spear",
                "damage": 120,
                "gem": { "_id": "@gem:lnk_us_032_fire" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("storm spear should upsert");

    let wildcard_count = engine
        .count(
            OperationFilter::query_in("weapon", json!({ "name": "%blade" })),
            None::<OperationOptions>,
        )
        .expect("wildcard count should succeed");
    assert_eq!(wildcard_count, 2);

    let reference_count = engine
        .count(
            OperationFilter::query_in("weapon", json!({ "gem": { "_id": "us_032_fire" } })),
            None::<OperationOptions>,
        )
        .expect("reference count should succeed");
    assert_eq!(reference_count, 2);

    let exact_count = engine
        .count(
            OperationFilter::query_in("weapon", json!({ "damage": 90 })),
            None::<OperationOptions>,
        )
        .expect("exact count should succeed");
    assert_eq!(exact_count, 1);
}

#[test]
fn us_032_count_rejects_non_object_filters() {
    let database = TempDatabase::new("us_032_count_rejects_non_object_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = engine
        .count(
            OperationFilter::query_in("weapon", json!(["not", "an", "object"])),
            None::<OperationOptions>,
        )
        .expect_err("non-object filter should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn us_033_find_by_filter_applies_sorting_before_offset_and_limit() {
    let database = TempDatabase::new("us_033_sort_offset_limit");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    for (id, name, damage) in [
        ("low", "Training Blade", 10),
        ("high", "Sunblade", 40),
        ("mid", "Moonblade", 20),
        ("higher", "Stormblade", 30),
    ] {
        engine
            .upsert(
                json!({
                    "_id": format!("@weapon:lnk_us_033_{id}"),
                    "name": name,
                    "damage": damage
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let records = read_records(
        &engine,
        (
            OperationFilter::query_in("weapon", json!({ "name": "%blade" })),
            OperationOptions::from(QueryModifiers {
                order_by: Some("damage".to_string()),
                order_direction: Some(OrderDirection::Descending),
                offset: Some(1),
                limit: Some(2),
                ..QueryModifiers::default()
            }),
        ),
    )
    .expect("filtered query should succeed");

    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["name"], "Stormblade");
    assert_eq!(records[1]["name"], "Moonblade");
}

#[test]
fn us_033_sorting_pushes_missing_and_mixed_type_fields_to_the_end() {
    let database = TempDatabase::new("us_033_sort_missing_and_mixed");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    for payload in [
        json!({
            "_id": "@weapon:lnk_us_033_damage_20",
            "name": "Twenty",
            "damage": 20
        }),
        json!({
            "_id": "@weapon:lnk_us_033_damage_text",
            "name": "Text Damage",
            "damage": "unknown"
        }),
        json!({
            "_id": "@weapon:lnk_us_033_damage_missing",
            "name": "Missing Damage"
        }),
        json!({
            "_id": "@weapon:lnk_us_033_damage_30",
            "name": "Thirty",
            "damage": 30
        }),
    ] {
        engine
            .upsert(
                payload,
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let records = read_records(
        &engine,
        (
            OperationFilter::query_in("weapon", json!({})),
            OperationOptions::from(QueryModifiers {
                order_by: Some("damage".to_string()),
                order_direction: Some(OrderDirection::Descending),
                offset: None,
                limit: None,
                ..QueryModifiers::default()
            }),
        ),
    )
    .expect("query should succeed");

    let names = records
        .iter()
        .map(|record| record["name"].as_str().expect("name should be a string"))
        .collect::<Vec<_>>();

    assert_eq!(
        names,
        vec!["Thirty", "Twenty", "Text Damage", "Missing Damage"]
    );
}

#[test]
fn us_033_count_applies_query_pagination_modifiers() {
    let database = TempDatabase::new("us_033_count_ignores_modifiers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    for i in 0..3 {
        engine
            .upsert(
                json!({
                    "_id": format!("@weapon:lnk_us_033_count_{i}"),
                    "name": format!("Blade {i}"),
                    "damage": i
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let count = engine
        .count(
            OperationFilter::query_in("weapon", json!({ "name": "Blade %" })),
            OperationOptions::from(QueryModifiers {
                order_by: Some("damage".to_string()),
                order_direction: Some(OrderDirection::Descending),
                offset: Some(1),
                limit: Some(1),
                ..QueryModifiers::default()
            }),
        )
        .expect("count should succeed");

    assert_eq!(count, 1);
}

#[test]
fn us_145_cursor_and_page_pagination_are_deterministic() {
    let database = TempDatabase::new("us_145_cursor_and_page_pagination");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    for (id, rank) in [("beta", 10), ("alpha", 10), ("gamma", 20)] {
        engine
            .upsert(
                json!({"_id": format!("@book:{id}"), "rank": rank}),
                OperationFilter::drawer("book"),
                None::<OperationOptions>,
            )
            .expect("book should upsert");
    }

    let first_page = engine
        .read(
            OperationFilter::drawer("book"),
            OperationOptions::new()
                .order_by("rank")
                .page(1)
                .page_size(2),
        )
        .expect("first page should succeed");
    let ReadResult::Page(first_page) = first_page else {
        panic!("page options should return pagination metadata");
    };
    assert_eq!(
        first_page.records.iter().map(|record| record["_id"].as_str()).collect::<Vec<_>>(),
        vec![Some("alpha"), Some("beta")]
    );
    assert_eq!(first_page.pagination.page, Some(1));
    assert_eq!(first_page.pagination.page_size, 2);
    assert!(first_page.pagination.has_more);
    let cursor = first_page
        .pagination
        .next_cursor
        .expect("first page should provide a continuation cursor");

    let second_page = engine
        .read(
            OperationFilter::drawer("book"),
            OperationOptions::new()
                .order_by("rank")
                .cursor(cursor)
                .page_size(2),
        )
        .expect("cursor continuation should succeed");
    let ReadResult::Page(second_page) = second_page else {
        panic!("cursor options should return pagination metadata");
    };
    assert_eq!(second_page.records, vec![json!({"_id": "gamma", "rank": 20})]);
    assert_eq!(second_page.pagination.page, None);
    assert!(!second_page.pagination.has_more);
    assert_eq!(second_page.pagination.next_cursor, None);

    let count = engine
        .count(
            OperationFilter::drawer("book"),
            OperationOptions::new()
                .order_by("rank")
                .page(1)
                .page_size(2),
        )
        .expect("page-aware count should succeed");
    assert_eq!(count, 2);

    let error = engine
        .read(
            OperationFilter::drawer("book"),
            OperationOptions::new().page(1).page_size(2),
        )
        .expect_err("pagination without explicit ordering should fail");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn us_146_automatic_record_timestamps() {
    let database = TempDatabase::new("us_146_automatic_record_timestamps");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "@item:item1", "name": "Tool"}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("initial upsert");

    engine
        .alter(AlterRequest::schema_rule(
            "item",
            "add",
            "timestamp",
            "timestamps",
            json!({}),
        ))
        .expect("enable timestamp schema rule");

    engine
        .upsert(
            json!({"_id": "@item:item2", "name": "Hammer"}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("upsert item2");

    let read_res = engine
        .read(
            OperationFilter::pointer("@item:item2"),
            None::<OperationOptions>,
        )
        .expect("read item2");

    let ReadResult::Record(Some(item2)) = read_res else {
        panic!("expected record for item2");
    };

    let created_at = item2["created_at"].as_str().expect("created_at should be a string").to_string();
    let updated_at = item2["updated_at"].as_str().expect("updated_at should be a string").to_string();
    assert_eq!(created_at, updated_at);
    assert!(created_at.contains('T') && created_at.ends_with('Z'));

    std::thread::sleep(std::time::Duration::from_millis(10));

    engine
        .upsert(
            json!({"_id": "@item:item2", "name": "Heavy Hammer"}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("update item2");

    let read_res2 = engine
        .read(
            OperationFilter::pointer("@item:item2"),
            None::<OperationOptions>,
        )
        .expect("read updated item2");

    let ReadResult::Record(Some(updated_item2)) = read_res2 else {
        panic!("expected record for updated item2");
    };

    let new_created_at = updated_item2["created_at"].as_str().expect("created_at");
    let new_updated_at = updated_item2["updated_at"].as_str().expect("updated_at");

    assert_eq!(new_created_at, created_at, "created_at should be preserved on update");
    assert_ne!(new_updated_at, updated_at, "updated_at should be refreshed on update");
    assert_eq!(updated_item2["name"], "Heavy Hammer");

    let read_all = engine
        .read(
            OperationFilter::drawer("item"),
            OperationOptions::new().order_by("updated_at"),
        )
        .expect("query ordered by updated_at");

    let ReadResult::Records(records) = read_all else {
        panic!("expected records");
    };
    assert!(!records.is_empty());
}

#[test]
fn us_147_in_operator_filtering() {
    let database = TempDatabase::new("us_147_in_operator_filtering");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@book:b1",
                "title": "Rust Programming",
                "category": "tech",
                "copies": 10,
                "available": true,
                "meta": { "format": "paperback", "rating": 5 }
            }),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("upsert b1");

    engine
        .upsert(
            json!({
                "_id": "@book:b2",
                "title": "Ancient History",
                "category": "history",
                "copies": 5,
                "available": false,
                "meta": { "format": "hardcover", "rating": 4 }
            }),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("upsert b2");

    engine
        .upsert(
            json!({
                "_id": "@book:b3",
                "title": "Cookbook Basics",
                "category": "cooking",
                "copies": 2,
                "available": true,
                "meta": { "format": "paperback", "rating": 3 }
            }),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("upsert b3");

    let filter = OperationFilter::query_in(
        "book",
        json!({"category": {"$in": ["tech", "history"]}}),
    );
    let ReadResult::Records(records) = engine.read(filter, None::<OperationOptions>).unwrap() else {
        panic!("expected records");
    };
    assert_eq!(records.len(), 2);

    let filter_nested = OperationFilter::query_in(
        "book",
        json!({"meta.format": {"$in": ["hardcover"]}}),
    );
    let ReadResult::Records(records_nested) = engine.read(filter_nested, None::<OperationOptions>).unwrap() else {
        panic!("expected records");
    };
    assert_eq!(records_nested.len(), 1);
    assert_eq!(records_nested[0]["_id"], "b2");

    let filter_pk = OperationFilter::query_in(
        "book",
        json!({"_id": {"$in": ["@book:b1", "@book:b3"]}}),
    );
    let ReadResult::Records(records_pk) = engine.read(filter_pk, None::<OperationOptions>).unwrap() else {
        panic!("expected records");
    };
    assert_eq!(records_pk.len(), 2);

    let invalid_filter = OperationFilter::query_in(
        "book",
        json!({"category": {"$in": "not_an_array"}}),
    );
    let err = engine.read(invalid_filter, None::<OperationOptions>).expect_err("non-array $in must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("$in operator requires a JSON array payload"));

    engine
        .alter(AlterRequest::schema_rule(
            "book",
            "add",
            "index",
            "category",
            json!({}),
        ))
        .expect("add index on category");

    let filter_indexed = OperationFilter::query_in(
        "book",
        json!({"category": {"$in": ["tech", "cooking"]}}),
    );
    let ReadResult::Records(records_indexed) = engine.read(filter_indexed, None::<OperationOptions>).unwrap() else {
        panic!("expected records");
    };
    assert_eq!(records_indexed.len(), 2);
}

#[test]
fn us_149_conditional_relationship_hydration_control() {
    let database = TempDatabase::new("us_149_conditional_hydration");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "@thread:t1", "title": "Rust Forum Post"}),
            OperationFilter::drawer("thread"),
            None::<OperationOptions>,
        )
        .expect("upsert thread t1");

    engine
        .upsert(
            json!({"_id": "@author:a1", "name": "Alice Developer"}),
            OperationFilter::drawer("author"),
            None::<OperationOptions>,
        )
        .expect("upsert author a1");

    engine
        .upsert(
            json!({
                "_id": "@post:p1",
                "body": "First post content",
                "thread": "@thread:t1",
                "author": "@author:a1"
            }),
            OperationFilter::drawer("post"),
            None::<OperationOptions>,
        )
        .expect("upsert post p1");

    let ReadResult::Record(Some(full_read)) = engine
        .read(
            OperationFilter::pointer("@post:p1"),
            None::<OperationOptions>,
        )
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(full_read["thread"]["title"], "Rust Forum Post");
    assert_eq!(full_read["author"]["name"], "Alice Developer");

    let ReadResult::Record(Some(excluded_thread)) = engine
        .read(
            OperationFilter::pointer("@post:p1"),
            OperationOptions::new().exclude_hydration(["thread"]),
        )
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(excluded_thread["thread"], "@thread:t1");
    assert_eq!(excluded_thread["author"]["name"], "Alice Developer");

    let options_json = json!({"exclude_hydration": ["thread", "author"]});
    let options = OperationOptions::from_json(options_json).expect("parse options");
    let ReadResult::Record(Some(excluded_both)) = engine
        .read(OperationFilter::pointer("@post:p1"), options)
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(excluded_both["thread"], "@thread:t1");
    assert_eq!(excluded_both["author"], "@author:a1");
}

#[test]
fn us_150_field_projections_and_subdocument_selection() {
    let database = TempDatabase::new("us_150_projections");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@book:b1",
                "title": "Rust In Action",
                "isbn": "978-1617294556",
                "price": 49.99,
                "secret_notes": "Internal revision",
                "author": {
                    "name": "Tim McNamara",
                    "email": "tim@example.com"
                }
            }),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("upsert book b1");

    let ReadResult::Record(Some(projected)) = engine
        .read(
            OperationFilter::pointer("@book:b1"),
            OperationOptions::new().projection(["title", "author.name"]),
        )
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(projected["title"], "Rust In Action");
    assert_eq!(projected["author"]["name"], "Tim McNamara");
    assert!(projected.get("isbn").is_none());
    assert!(projected.get("price").is_none());
    assert!(projected.get("secret_notes").is_none());
    assert!(projected["author"].get("email").is_none());

    // Drawer query read retains _id
    let ReadResult::Records(drawer_records) = engine
        .read(
            OperationFilter::drawer("book"),
            OperationOptions::new().projection(["title", "author.name"]),
        )
        .unwrap()
    else {
        panic!("expected records");
    };
    assert_eq!(drawer_records[0]["_id"], "b1");
    assert_eq!(drawer_records[0]["title"], "Rust In Action");
    assert_eq!(drawer_records[0]["author"]["name"], "Tim McNamara");

    let ReadResult::Record(Some(excluded)) = engine
        .read(
            OperationFilter::pointer("@book:b1"),
            OperationOptions::new().projection(["-secret_notes"]),
        )
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(excluded["title"], "Rust In Action");
    assert_eq!(excluded["isbn"], "978-1617294556");
    assert_eq!(excluded["price"], 49.99);
    assert_eq!(excluded["author"]["email"], "tim@example.com");
    assert!(excluded.get("secret_notes").is_none());

    let options_json = json!({"select": ["title", "isbn"]});
    let options = OperationOptions::from_json(options_json).expect("parse options");
    let ReadResult::Record(Some(selected)) = engine
        .read(OperationFilter::pointer("@book:b1"), options)
        .unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(selected["title"], "Rust In Action");
    assert_eq!(selected["isbn"], "978-1617294556");
    assert!(selected.get("price").is_none());
}

#[test]
fn us_151_bay_level_hidden_non_replicated_relationships() {
    let database = TempDatabase::new("us_151_inverse_tracking");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "@actor:a1", "name": "Event System Bot"}),
            OperationFilter::drawer("actor"),
            None::<OperationOptions>,
        )
        .expect("upsert actor a1");

    engine
        .upsert(
            json!({
                "_id": "@event:e1",
                "type": "login",
                "actor": "@actor:a1"
            }),
            OperationFilter::drawer("event"),
            None::<OperationOptions>,
        )
        .expect("upsert event e1");

    engine
        .alter(AlterRequest::relationship_with_options(
            "event",
            "actor",
            "actor",
            false,
        ))
        .expect("alter relationship with inverse_tracking false should succeed");

    let ReadResult::Record(Some(event_read)) = engine
        .read(
            OperationFilter::pointer("@event:e1"),
            None::<OperationOptions>,
        )
        .unwrap()
    else {
        panic!("expected event record");
    };
    assert_eq!(event_read["actor"]["name"], "Event System Bot");

    let ReadResult::Record(Some(actor_read)) = engine
        .read(
            OperationFilter::pointer("@actor:a1"),
            None::<OperationOptions>,
        )
        .unwrap()
    else {
        panic!("expected actor record");
    };
    assert_eq!(actor_read["name"], "Event System Bot");
}

#[test]
fn us_034_execute_routes_commands_to_nested_tenant_database_schema_paths() {
    let database = TempDatabase::new("us_034_execute_routes_nested_paths");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
    let coordinate = StorageCoordinate::new("tenant_1", "production_db", "core_schema");

    let result = engine
        .execute(
            coordinate.clone(),
            upsert_command(
                json!({
                    "_id": "@weapon:lnk_us_034_blade",
                    "name": "Tenant Blade"
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("routed upsert should succeed");

    assert_eq!(
        result,
        CommandResult::Upsert(UpsertResult::Pointers(vec![
            "@weapon:us_034_blade".to_string()
        ]))
    );

    assert!(
        database
            .path
            .join("tenant_1")
            .join("production_db")
            .join("core_schema")
            .join("weapon.drw")
            .is_file()
    );
    assert!(!database.path.join("weapon.drw").exists());

    let result = engine
        .execute(coordinate, read_command(OperationFilter::drawer("weapon")))
        .expect("routed find all should succeed");

    let CommandResult::Read(ReadResult::Records(records)) = result else {
        panic!("expected records result");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["name"], "Tenant Blade");
}

#[test]
fn us_034_storage_coordinates_isolate_neighboring_tenants() {
    let database = TempDatabase::new("us_034_isolates_neighboring_tenants");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
    let tenant_a = StorageCoordinate::new("tenant_a", "production_db", "core_schema");
    let tenant_b = StorageCoordinate::new("tenant_b", "production_db", "core_schema");

    for (coordinate, name) in [
        (tenant_a.clone(), "Tenant A Blade"),
        (tenant_b.clone(), "Tenant B Blade"),
    ] {
        engine
            .execute(
                coordinate,
                upsert_command(
                    json!({
                        "_id": "@weapon:lnk_shared_key",
                        "name": name
                    }),
                    OperationFilter::drawer("weapon"),
                ),
            )
            .expect("routed upsert should succeed");
    }

    let deleted = engine
        .execute(
            tenant_a.clone(),
            delete_command(OperationFilter::pointer("@weapon:lnk_shared_key")),
        )
        .expect("routed delete should succeed");
    assert_eq!(deleted, CommandResult::Delete(DeleteResult { deleted: 1 }));

    let tenant_a_count = engine
        .execute(tenant_a, count_command(OperationFilter::drawer("weapon")))
        .expect("tenant a count should succeed");
    let tenant_b_count = engine
        .execute(
            tenant_b.clone(),
            count_command(OperationFilter::drawer("weapon")),
        )
        .expect("tenant b count should succeed");

    assert_eq!(tenant_a_count, CommandResult::Count(0));
    assert_eq!(tenant_b_count, CommandResult::Count(1));

    let tenant_b_record = engine
        .execute(
            tenant_b,
            read_record_command(OperationFilter::pointer("@weapon:lnk_shared_key")),
        )
        .expect("tenant b lookup should succeed");

    let CommandResult::Read(ReadResult::Record(Some(record))) = tenant_b_record else {
        panic!("expected tenant b record");
    };
    assert_eq!(record["name"], "Tenant B Blade");
}

#[test]
fn us_034_routed_nested_objects_and_hydration_stay_inside_coordinate() {
    let database = TempDatabase::new("us_034_nested_hydration_stays_routed");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
    let coordinate = StorageCoordinate::new("tenant_nested", "production_db", "core_schema");

    engine
        .execute(
            coordinate.clone(),
            upsert_command(
                json!({
                    "_id": "@weapon:lnk_us_034_staff",
                    "name": "Routed Staff",
                    "gem": {
                        "_id": "@gem:lnk_us_034_gem",
                        "element": "Route",
                        "potency": 700
                    }
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("routed nested upsert should succeed");

    assert!(
        database
            .path
            .join("tenant_nested")
            .join("production_db")
            .join("core_schema")
            .join("gem.drw")
            .is_file()
    );
    assert!(!database.path.join("gem.drw").exists());

    let result = engine
        .execute(
            coordinate,
            read_command(OperationFilter::query_in(
                "weapon",
                json!({ "gem": { "_id": "us_034_gem" } }),
            )),
        )
        .expect("routed filtered query should succeed");

    let CommandResult::Read(ReadResult::Records(records)) = result else {
        panic!("expected records result");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["gem"]["element"], "Route");
}

#[test]
fn us_034_storage_coordinate_rejects_path_traversal_segments() {
    let database = TempDatabase::new("us_034_rejects_path_traversal");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    let error = engine
        .execute(
            StorageCoordinate::new("tenant", "..", "schema"),
            count_command(OperationFilter::drawer("weapon")),
        )
        .expect_err("path traversal coordinate should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn us_036_database_level_isolation_uses_independent_open_paths() {
    let tenant_a_database = TempDatabase::new("us_036_database_tenant_a");
    let tenant_b_database = TempDatabase::new("us_036_database_tenant_b");
    let tenant_a_directory = tenant_a_database.path.to_string_lossy().into_owned();
    let tenant_b_directory = tenant_b_database.path.to_string_lossy().into_owned();

    let tenant_a_engine =
        WardrobeEngine::open(&tenant_a_directory).expect("tenant a should initialize");
    let tenant_b_engine =
        WardrobeEngine::open(&tenant_b_directory).expect("tenant b should initialize");

    tenant_a_engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_shared_database_key",
                "name": "Tenant A Blade"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("tenant a weapon should upsert");
    tenant_b_engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_shared_database_key",
                "name": "Tenant B Blade"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("tenant b weapon should upsert");

    let tenant_a_record = read_record(
        &tenant_a_engine,
        OperationFilter::pointer("@weapon:lnk_shared_database_key"),
    )
    .expect("tenant a lookup should succeed")
    .expect("tenant a record should exist");
    let tenant_b_record = read_record(
        &tenant_b_engine,
        OperationFilter::pointer("@weapon:lnk_shared_database_key"),
    )
    .expect("tenant b lookup should succeed")
    .expect("tenant b record should exist");

    assert_eq!(tenant_a_record["name"], "Tenant A Blade");
    assert_eq!(tenant_b_record["name"], "Tenant B Blade");
    assert!(tenant_a_database.path.join("weapon.drw").is_file());
    assert!(tenant_b_database.path.join("weapon.drw").is_file());
}

#[test]
fn us_036_schema_level_isolation_uses_nested_database_schema_folders() {
    let database = TempDatabase::new("us_036_schema_level");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let schema_scope = StorageScope::bay("main_db", "tenant_1");

    {
        let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
        engine
            .execute_in_scope(
                schema_scope.clone(),
                upsert_command(
                    json!({
                        "_id": "@gem:lnk_schema_fire",
                        "element": "Schema Fire"
                    }),
                    OperationFilter::drawer("gem"),
                ),
            )
            .expect("schema-scoped upsert should succeed");
    }

    assert!(
        database
            .path
            .join("main_db")
            .join("tenant_1")
            .join("gem.drw")
            .is_file()
    );
    assert!(!database.path.join("gem.drw").exists());
    assert!(!database.path.join("main_db").join("gem.drw").exists());

    let restarted_engine = WardrobeEngine::open(&storage_pool).expect("engine should reinitialize");
    let count = restarted_engine
        .execute_in_scope(
            schema_scope.clone(),
            count_command(OperationFilter::drawer("gem")),
        )
        .expect("schema-scoped count should succeed");
    assert_eq!(count, CommandResult::Count(1));

    let records = restarted_engine
        .execute_in_scope(schema_scope, read_command(OperationFilter::drawer("gem")))
        .expect("schema-scoped find_all should succeed");

    let CommandResult::Read(ReadResult::Records(records)) = records else {
        panic!("expected records result");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["element"], "Schema Fire");
}

#[test]
fn us_036_drawer_level_isolation_uses_prefixed_drawer_files() {
    let database = TempDatabase::new("us_036_drawer_level");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let tenant_a_scope = StorageScope::drawer("tenant1");
    let tenant_b_scope = StorageScope::drawer("tenant2");
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    for (scope, name) in [
        (tenant_a_scope.clone(), "Tenant 1 Gem"),
        (tenant_b_scope.clone(), "Tenant 2 Gem"),
    ] {
        engine
            .execute_in_scope(
                scope,
                upsert_command(
                    json!({
                        "_id": "@gem:lnk_shared_drawer_key",
                        "element": name
                    }),
                    OperationFilter::drawer("gem"),
                ),
            )
            .expect("drawer-scoped upsert should succeed");
    }

    assert!(database.path.join("tenant1_gem.drw").is_file());
    assert!(database.path.join("tenant2_gem.drw").is_file());
    assert!(!database.path.join("gem.drw").exists());

    let tenant_a_record = engine
        .execute_in_scope(
            tenant_a_scope,
            read_record_command(OperationFilter::pointer("@gem:lnk_shared_drawer_key")),
        )
        .expect("tenant 1 lookup should succeed");
    let tenant_b_record = engine
        .execute_in_scope(
            tenant_b_scope,
            read_record_command(OperationFilter::pointer("@gem:lnk_shared_drawer_key")),
        )
        .expect("tenant 2 lookup should succeed");

    let CommandResult::Read(ReadResult::Record(Some(tenant_a_record))) = tenant_a_record else {
        panic!("expected tenant 1 record");
    };
    let CommandResult::Read(ReadResult::Record(Some(tenant_b_record))) = tenant_b_record else {
        panic!("expected tenant 2 record");
    };

    assert_eq!(tenant_a_record["element"], "Tenant 1 Gem");
    assert_eq!(tenant_b_record["element"], "Tenant 2 Gem");
}

#[test]
fn us_036_drawer_level_nested_records_and_filters_stay_namespaced() {
    let database = TempDatabase::new("us_036_drawer_level_nested");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let scope = StorageScope::drawer("tenant_graph");
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    engine
        .execute_in_scope(
            scope.clone(),
            upsert_command(
                json!({
                    "_id": "@weapon:lnk_graph_staff",
                    "name": "Graph Staff",
                    "gem": {
                        "_id": "@gem:lnk_graph_fire",
                        "element": "Graph Fire",
                        "potency": 999
                    }
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("drawer-scoped nested upsert should succeed");

    assert!(database.path.join("tenant_graph_weapon.drw").is_file());
    assert!(database.path.join("tenant_graph_gem.drw").is_file());
    assert!(!database.path.join("weapon.drw").exists());
    assert!(!database.path.join("gem.drw").exists());

    let weapon_records = drawer_records_from_disk(&database.path.join("tenant_graph_weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gem"] == "@tenant_graph_gem:graph_fire")
    );

    let result = engine
        .execute_in_scope(
            scope,
            read_command(OperationFilter::query_in(
                "weapon",
                json!({ "gem": { "_id": "graph_fire" } }),
            )),
        )
        .expect("drawer-scoped reference filter should succeed");

    let CommandResult::Read(ReadResult::Records(records)) = result else {
        panic!("expected records result");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["name"], "Graph Staff");
    assert_eq!(records[0]["gem"]["element"], "Graph Fire");
}

#[test]
fn us_048_show_tenants_discovers_active_tenant_namespaces() {
    let database = TempDatabase::new("us_048_show_tenants");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    for coordinate in [
        StorageCoordinate::new("tenant_alpha", "production", "core"),
        StorageCoordinate::new("tenant_beta", "production", "core"),
    ] {
        engine
            .execute(
                coordinate,
                upsert_command(
                    json!({
                        "_id": "route_seed",
                        "element": "Routed"
                    }),
                    OperationFilter::drawer("gem"),
                ),
            )
            .expect("coordinate-scoped upsert should succeed");
    }

    engine
        .execute_in_scope(
            StorageScope::bay("main_db", "tenant_schema"),
            upsert_command(
                json!({
                    "_id": "schema_seed",
                    "name": "Schema Blade"
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("schema-scoped upsert should succeed");

    engine
        .execute_in_scope(
            StorageScope::drawer("tenant_drawer"),
            upsert_command(
                json!({
                    "_id": "drawer_seed",
                    "name": "Drawer Tenant"
                }),
                OperationFilter::drawer("character"),
            ),
        )
        .expect("drawer-scoped upsert should succeed");

    engine
        .upsert(
            json!({
                "_id": "root_seed",
                "element": "Root"
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("unscoped root drawer should not create a tenant namespace");

    let tenants = status_tenants(&engine).expect("tenants should be discovered");

    assert_eq!(
        tenants,
        vec![
            "tenant_alpha".to_string(),
            "tenant_beta".to_string(),
            "tenant_drawer".to_string(),
            "tenant_schema".to_string()
        ]
    );

    let command_result = engine
        .execute_command(Command::Status(StatusRequest::tenants().into_request()))
        .expect("show tenants command should succeed");
    assert_eq!(command_result, CommandResult::Status(json!(tenants)));
}

#[test]
fn us_049_show_databases_discovers_database_footprints_with_inventory() {
    let database = TempDatabase::new("us_049_show_databases");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    engine
        .execute_in_scope(
            StorageScope::wardrobe("main_db"),
            upsert_command(
                json!({
                    "_id": "main_seed",
                    "element": "Main"
                }),
                OperationFilter::drawer("gem"),
            ),
        )
        .expect("database-scoped upsert should succeed");

    engine
        .execute_in_scope(
            StorageScope::bay("analytics_db", "tenant_schema"),
            upsert_command(
                json!({
                    "_id": "schema_seed",
                    "name": "Schema Blade"
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("schema-scoped upsert should succeed");

    engine
        .execute(
            StorageCoordinate::new("tenant_alpha", "production", "core"),
            upsert_command(
                json!({
                    "_id": "coordinate_seed",
                    "name": "Routed Character"
                }),
                OperationFilter::drawer("character"),
            ),
        )
        .expect("coordinate-scoped upsert should succeed");

    fs::create_dir_all(database.path.join("empty_db")).expect("empty folder should be created");
    fs::create_dir_all(database.path.join("metadata_only"))
        .expect("metadata-only folder should be created");
    fs::write(
        database.path.join("metadata_only").join("orphan_meta.drw"),
        "{}",
    )
    .expect("metadata-only file should write");

    let databases = status_databases(&engine).expect("databases should be discovered");
    let names: Vec<String> = databases
        .iter()
        .map(|inventory| inventory.name.clone())
        .collect();

    assert_eq!(
        names,
        vec![
            "analytics_db".to_string(),
            "main_db".to_string(),
            "tenant_alpha/production".to_string()
        ]
    );

    for expected_name in &names {
        let inventory = databases
            .iter()
            .find(|inventory| &inventory.name == expected_name)
            .expect("inventory should exist for database");
        assert_eq!(inventory.record_count, 1);
        assert!(
            inventory.disk_size_bytes > 0,
            "database should report disk usage for {expected_name}"
        );
        assert!(
            inventory.register_file_count >= 3,
            "database should report Wardrobe files for {expected_name}"
        );
    }

    let command_result = engine
        .execute_command(Command::Status(StatusRequest::wardrobes().into_request()))
        .expect("show databases command should succeed");
    assert_eq!(command_result, CommandResult::Status(json!(databases)));
}

#[test]
fn us_050_show_schemas_discovers_nested_and_flat_namespaces() {
    let database = TempDatabase::new("us_050_show_schemas");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    for schema_name in ["audit_schema", "tenant_schema"] {
        engine
            .execute_in_scope(
                StorageScope::bay("main_db", schema_name),
                upsert_command(
                    json!({
                        "_id": format!("{schema_name}_seed"),
                        "element": schema_name
                    }),
                    OperationFilter::drawer("gem"),
                ),
            )
            .expect("schema-scoped upsert should succeed");
    }

    engine
        .execute_in_scope(
            StorageScope::wardrobe("main_db"),
            upsert_command(
                json!({
                    "_id": "flat_seed",
                    "element": "Flat"
                }),
                OperationFilter::drawer("flat_schema.gem"),
            ),
        )
        .expect("flat schema-prefixed drawer should upsert");

    engine
        .execute_in_scope(
            StorageScope::wardrobe("main_db"),
            upsert_command(
                json!({
                    "_id": "loose_seed",
                    "element": "Loose"
                }),
                OperationFilter::drawer("loose_gem"),
            ),
        )
        .expect("plain database drawer should upsert");

    engine
        .execute(
            StorageCoordinate::new("tenant_alpha", "production", "core"),
            upsert_command(
                json!({
                    "_id": "coordinate_seed",
                    "name": "Coordinate Blade"
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("coordinate-scoped upsert should succeed");

    let schemas = status_schemas(&engine, "main_db").expect("schemas should be discovered");
    assert_eq!(
        schemas,
        vec![
            "audit_schema".to_string(),
            "flat_schema".to_string(),
            "tenant_schema".to_string()
        ]
    );

    let routed_schemas = status_schemas(&engine, "tenant_alpha/production")
        .expect("routed schemas should be discovered");
    assert_eq!(routed_schemas, vec!["core".to_string()]);

    let command_result = engine
        .execute_command(Command::Status(
            StatusRequest::bays("main_db").into_request(),
        ))
        .expect("show schemas command should succeed");
    assert_eq!(command_result, CommandResult::Status(json!(schemas)));
}

#[test]
fn us_051_show_drawers_discovers_scoped_drawers_with_live_counts() {
    let database = TempDatabase::new("us_051_show_drawers");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
    let schema_scope = StorageScope::bay("main_db", "tenant_schema");

    for (id, element) in [
        ("schema_gem_live", "Live"),
        ("schema_gem_deleted", "Deleted"),
    ] {
        engine
            .execute_in_scope(
                schema_scope.clone(),
                upsert_command(
                    json!({
                        "_id": id,
                        "element": element
                    }),
                    OperationFilter::drawer("gem"),
                ),
            )
            .expect("schema gem should upsert");
    }

    engine
        .execute_in_scope(
            schema_scope.clone(),
            delete_command(OperationFilter::pointer("@gem:schema_gem_deleted")),
        )
        .expect("schema gem should delete");

    engine
        .execute_in_scope(
            schema_scope,
            upsert_command(
                json!({
                    "_id": "schema_weapon",
                    "name": "Schema Blade"
                }),
                OperationFilter::drawer("weapon"),
            ),
        )
        .expect("schema weapon should upsert");

    engine
        .execute_in_scope(
            StorageScope::wardrobe("main_db"),
            upsert_command(
                json!({
                    "_id": "flat_artifact",
                    "kind": "Flat"
                }),
                OperationFilter::drawer("flat_schema.artifact"),
            ),
        )
        .expect("flat schema drawer should upsert");

    engine
        .execute(
            StorageCoordinate::new("tenant_alpha", "production", "core"),
            upsert_command(
                json!({
                    "_id": "routed_character",
                    "name": "Routed"
                }),
                OperationFilter::drawer("character"),
            ),
        )
        .expect("routed drawer should upsert");

    let drawers = status_drawers(&engine, "main_db", "tenant_schema")
        .expect("schema drawers should be discovered");
    let drawer_names: Vec<String> = drawers
        .iter()
        .map(|inventory| inventory.name.clone())
        .collect();

    assert_eq!(drawer_names, vec!["gem".to_string(), "weapon".to_string()]);

    let gem_inventory = drawers
        .iter()
        .find(|inventory| inventory.name == "gem")
        .expect("gem drawer should be inventoried");
    assert_eq!(gem_inventory.record_count, 1);
    assert!(gem_inventory.disk_size_bytes > 0);
    assert_eq!(gem_inventory.register_file_count, 3);

    let weapon_inventory = drawers
        .iter()
        .find(|inventory| inventory.name == "weapon")
        .expect("weapon drawer should be inventoried");
    assert_eq!(weapon_inventory.record_count, 1);
    assert_eq!(weapon_inventory.register_file_count, 3);

    let flat_drawers = status_drawers(&engine, "main_db", "flat_schema")
        .expect("flat schema drawers should be discovered");
    assert_eq!(flat_drawers.len(), 1);
    assert_eq!(flat_drawers[0].name, "artifact");
    assert_eq!(flat_drawers[0].record_count, 1);

    let routed_drawers = status_drawers(&engine, "tenant_alpha/production", "core")
        .expect("routed drawers should be discovered");
    assert_eq!(routed_drawers.len(), 1);
    assert_eq!(routed_drawers[0].name, "character");
    assert_eq!(routed_drawers[0].record_count, 1);

    let command_result = engine
        .execute_command(Command::Status(
            StatusRequest::drawers("main_db", "tenant_schema").into_request(),
        ))
        .expect("show drawers command should succeed");
    assert_eq!(command_result, CommandResult::Status(json!(drawers)));
}

#[test]
fn us_063_engine_bootstraps_registry_from_catalog_and_validates_locations() {
    let database = TempDatabase::new("us_063_catalog_bootstrap");
    let storage_pool = database.path.to_string_lossy().into_owned();

    let mut registry = CatalogRegistry::new();
    registry.register_drawer(
        "catalog_db",
        "core",
        "gem",
        database
            .path
            .join("catalog_db")
            .join("core")
            .join("gem.drw")
            .to_string_lossy()
            .into_owned(),
    );
    registry.register_drawer(
        "tenant_alpha/production",
        "inventory",
        "weapon",
        database
            .path
            .join("tenant_alpha")
            .join("production")
            .join("inventory")
            .join("weapon.drw")
            .to_string_lossy()
            .into_owned(),
    );
    registry
        .persist_to_root(&database.path)
        .expect("catalog should persist");

    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    let databases = status_databases(&engine).expect("catalog databases should load");
    let database_names: Vec<String> = databases
        .iter()
        .map(|inventory| inventory.name.clone())
        .collect();
    assert_eq!(
        database_names,
        vec![
            "catalog_db".to_string(),
            "tenant_alpha/production".to_string()
        ]
    );

    assert_eq!(
        status_schemas(&engine, "catalog_db").expect("catalog schemas should load"),
        vec!["core".to_string()]
    );
    assert_eq!(
        status_drawers(&engine, "catalog_db", "core")
            .expect("catalog drawers should load")
            .into_iter()
            .map(|inventory| inventory.name)
            .collect::<Vec<_>>(),
        vec!["gem".to_string()]
    );

    let error = engine
        .execute_in_scope(
            StorageScope::bay("catalog_db", "core"),
            read_command(OperationFilter::drawer("missing")),
        )
        .expect_err("unregistered drawer should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(error.to_string().contains("InvalidLocation"));
}

#[test]
fn us_037_one_to_one_blocks_duplicate_pointer_and_many_to_one_allows_shared_targets() {
    let database = TempDatabase::new("us_037_relationship_cardinality");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "gem_slot": {
                    "type": "1:1",
                    "target_drawer": "gem"
                },
                "faction_id": {
                    "type": "M:1",
                    "target_drawer": "faction"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_037_sword",
                "name": "Constraint Sword",
                "gem_slot": { "_id": "us_037_fire" },
                "faction_id": "@faction:lnk_us_037_order"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("first constrained weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_037_spear",
                "name": "Constraint Spear",
                "gem_slot": { "_id": "us_037_water" },
                "faction_id": "@faction:lnk_us_037_order"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("many-to-one faction target should allow duplicate references");

    let weapon_records = drawer_records_from_disk(&database.path.join("weapon.drw"));
    assert!(
        weapon_records
            .iter()
            .any(|record| record["gem_slot"] == "@gem:us_037_fire")
    );

    let duplicate_error = engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_037_axe",
                "name": "Constraint Axe",
                "gem_slot": "@gem:lnk_us_037_fire",
                "faction_id": "@faction:lnk_us_037_order"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect_err("duplicate one-to-one pointer should fail");

    assert_eq!(duplicate_error.kind(), std::io::ErrorKind::InvalidData);
    assert!(duplicate_error.to_string().contains("1:1 relationship"));
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("count should succeed"),
        2
    );
}

#[test]
fn us_037_relationship_constraints_reject_wrong_target_drawer_pointers() {
    let database = TempDatabase::new("us_037_wrong_target_drawer");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "faction_id": {
                    "type": "M:1",
                    "target_drawer": "faction"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_037_wrong_target",
                "name": "Wrong Target",
                "faction_id": "@gem:lnk_us_037_not_a_faction"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect_err("wrong target drawer should fail validation");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        error
            .to_string()
            .contains("expected target drawer 'faction'")
    );
}

#[test]
fn us_038_one_to_many_virtual_relationships_populate_child_arrays_on_read() {
    let database = TempDatabase::new("us_038_virtual_one_to_many");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "equipped_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_038_mech",
                "name": "Mech Pilot"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_038_lance",
                "name": "Pilot Lance",
                "character": { "_id": "@character:lnk_us_038_mech" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("first child weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_038_blade",
                "name": "Pilot Blade",
                "character": { "_id": "@character:lnk_us_038_mech" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("second child weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_038_other",
                "name": "Other Blade",
                "character": { "_id": "@character:lnk_us_038_other" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("unrelated child weapon should upsert");

    let characters = read_records(&engine, OperationFilter::drawer("character"))
        .expect("characters should read with virtual relationships");

    assert_eq!(characters.len(), 1);
    let equipped_weapons = characters[0]["equipped_weapons"]
        .as_array()
        .expect("virtual relationship should hydrate as an array");
    let weapon_names = equipped_weapons
        .iter()
        .map(|weapon| weapon["name"].as_str().expect("weapon should have name"))
        .collect::<Vec<_>>();

    assert_eq!(weapon_names, vec!["Pilot Lance", "Pilot Blade"]);
}

#[test]
fn bug_021_implicit_reverse_fields_are_payload_stored_and_hidden_on_yield() {
    let database = TempDatabase::new("bug_021_hidden_implicit_reverse_fields");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "equipped_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@character:bug_021_parent",
                    "name": "Hidden Parent",
                    "equipped_weapons": [
                        {
                            "_id": "@weapon:bug_021_child",
                            "name": "Hidden Child Blade"
                        }
                    ]
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("nested child should upsert with an implicit back-link");

        let stored_weapons = drawer_records_from_disk(&database.path.join("weapon.drw"));
        assert_eq!(stored_weapons.len(), 1);
        assert_eq!(stored_weapons[0]["character"], "@character:bug_021_parent");

        let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
            .expect("weapons should read without hidden internals");
        assert_eq!(weapons.len(), 1);
        assert!(weapons[0].get("character").is_none());

        let characters = read_records(&engine, OperationFilter::drawer("character"))
            .expect("characters should hydrate virtual children");
        assert_eq!(
            characters[0]["equipped_weapons"][0]["name"],
            "Hidden Child Blade"
        );
        assert!(
            characters[0]["equipped_weapons"][0]
                .get("character")
                .is_none()
        );
    }

    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 1,
            "unique_constraints": [],
            "relationship_constraints": {},
            "delete_rules": {},
            "cascade_delete_rules": {},
            "hidden_fields": ["character"],
            "schema": {
                "type": "object",
                "properties": {
                    "character": { "type": "string" }
                }
            }
        }),
    );

    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");
    let visible_weapons = read_records(&reopened, OperationFilter::drawer("weapon"))
        .expect("schema-declared hidden fields should be visible");
    assert_eq!(visible_weapons[0]["character"]["name"], "Hidden Parent");
}

#[test]
fn us_038_many_to_many_pointer_arrays_validate_targets_and_hydrate() {
    let database = TempDatabase::new("us_038_many_to_many");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "shared_skills": {
                    "type": "M:M",
                    "target_drawer": "skill"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    for (id, name) in [("dash", "Dash"), ("guard", "Guard")] {
        engine
            .upsert(
                json!({
                    "_id": format!("@skill:lnk_us_038_{id}"),
                    "name": name
                }),
                OperationFilter::drawer("skill"),
                None::<OperationOptions>,
            )
            .expect("skill should upsert");
    }

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_038_skilled",
                "name": "Skilled Character",
                "shared_skills": [
                    "@skill:lnk_us_038_dash",
                    "@skill:lnk_us_038_guard"
                ]
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("many-to-many pointer array should upsert");

    let error = engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_038_wrong_skill",
                "name": "Wrong Skill Character",
                "shared_skills": [
                    "@gem:lnk_us_038_wrong_target"
                ]
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect_err("wrong many-to-many pointer target should fail");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("expected target drawer 'skill'"));

    let characters = read_records(&engine, OperationFilter::drawer("character"))
        .expect("character should read with hydrated many-to-many pointers");
    assert_eq!(characters.len(), 1);
    assert_eq!(characters[0]["shared_skills"][0]["name"], "Dash");
    assert_eq!(characters[0]["shared_skills"][1]["name"], "Guard");
}

#[test]
fn us_039_cascade_delete_rule_removes_child_records_tracking_parent_pointer() {
    let database = TempDatabase::new("us_039_cascade_delete_rule");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "equipped_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "equipped_weapons": {
                    "action": "Cascade"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_039_cascade_parent",
                "name": "Cascade Parent"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    for (id, name) in [("blade", "Cascade Blade"), ("lance", "Cascade Lance")] {
        engine
            .upsert(
                json!({
                    "_id": format!("@weapon:lnk_us_039_cascade_{id}"),
                    "name": name,
                    "character": { "_id": "@character:lnk_us_039_cascade_parent" }
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    let deleted = engine
        .delete(
            OperationFilter::pointer("@character:lnk_us_039_cascade_parent"),
            None::<OperationOptions>,
        )
        .expect("cascade delete should succeed");

    assert_eq!(deleted, 1);
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("character"),
                None::<OperationOptions>
            )
            .expect("character count should succeed"),
        0
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("weapon count should succeed"),
        0
    );
}

#[test]
fn us_039_restrict_delete_rule_aborts_before_cascade_mutations() {
    let database = TempDatabase::new("us_039_restrict_delete_rule");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "equipped_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                },
                "critical_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "equipped_weapons": {
                    "action": "Cascade"
                },
                "critical_weapons": {
                    "action": "Restrict"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_039_restrict_parent",
                "name": "Restrict Parent"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_039_restrict_child",
                "name": "Restrict Child",
                "character": { "_id": "@character:lnk_us_039_restrict_parent" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");

    let error = engine
        .delete(
            OperationFilter::pointer("@character:lnk_us_039_restrict_parent"),
            None::<OperationOptions>,
        )
        .expect_err("restrict rule should block delete");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("Delete restricted"));
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("character"),
                None::<OperationOptions>
            )
            .expect("character count should succeed"),
        1
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("weapon count should succeed"),
        1
    );
}

#[test]
fn us_039_set_null_delete_rule_clears_child_pointer_and_preserves_child_record() {
    let database = TempDatabase::new("us_039_set_null_delete_rule");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "assigned_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "assigned_weapons": {
                    "action": "SetNull"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_039_set_null_parent",
                "name": "SetNull Parent"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_039_set_null_child",
                "name": "SetNull Child",
                "character": { "_id": "@character:lnk_us_039_set_null_parent" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");

    let deleted = engine
        .delete(
            OperationFilter::pointer("@character:lnk_us_039_set_null_parent"),
            None::<OperationOptions>,
        )
        .expect("set-null delete should succeed");

    assert_eq!(deleted, 1);
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("character"),
                None::<OperationOptions>
            )
            .expect("character count should succeed"),
        0
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("weapon count should succeed"),
        1
    );

    let weapon = read_record(
        &engine,
        OperationFilter::pointer("@weapon:lnk_us_039_set_null_child"),
    )
    .expect("weapon lookup should succeed")
    .expect("weapon should remain");
    assert_eq!(weapon["name"], "SetNull Child");
    assert!(weapon.get("character").is_none());
}

#[test]
fn us_129_reverse_relationship_index_tracks_insert_update_delete_and_restart() {
    let database = TempDatabase::new("us_129_reverse_index_lifecycle");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "book",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "author_id": {
                    "type": "M:1",
                    "target_drawer": "entity",
                    "reverse": true
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        upsert_one(
            &engine,
            "entity",
            json!({"_id": "entity_a", "display_name": "Author A"}),
        )
        .expect("first entity should upsert");
        upsert_one(
            &engine,
            "entity",
            json!({"_id": "entity_b", "display_name": "Author B"}),
        )
        .expect("second entity should upsert");
        upsert_one(
            &engine,
            "book",
            json!({
                "_id": "book_001",
                "title": "Reverse Index Book",
                "author_id": "@entity:entity_a"
            }),
        )
        .expect("book should upsert");

        assert!(!reverse_relationship_sidecar_exists(&database));
        let first_book = read_record(&engine, OperationFilter::pointer("@book:book_001"))
            .expect("book should read")
            .expect("book should exist");
        assert_eq!(first_book["author_id"]["display_name"], "Author A");

        upsert_one(
            &engine,
            "book",
            json!({
                "_id": "book_001",
                "title": "Reverse Index Book",
                "author_id": "@entity:entity_b"
            }),
        )
        .expect("book update should upsert");

        assert!(!reverse_relationship_sidecar_exists(&database));
        let updated_book = read_record(&engine, OperationFilter::pointer("@book:book_001"))
            .expect("updated book should read")
            .expect("updated book should exist");
        assert_eq!(updated_book["author_id"]["display_name"], "Author B");
    }

    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");
    assert!(!reverse_relationship_sidecar_exists(&database));
    let reopened_book = read_record(&reopened, OperationFilter::pointer("@book:book_001"))
        .expect("reopened book should read")
        .expect("reopened book should exist");
    assert_eq!(reopened_book["author_id"]["display_name"], "Author B");
    assert_eq!(
        reopened
            .delete(
                OperationFilter::pointer("@book:book_001"),
                None::<OperationOptions>
            )
            .expect("book delete should succeed"),
        1
    );
    assert!(!reverse_relationship_sidecar_exists(&database));
}

#[test]
fn us_129_set_null_delete_rule_updates_reverse_relationship_index() {
    let database = TempDatabase::new("us_129_reverse_index_set_null");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "entity",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "authored_books": {
                    "type": "1:M",
                    "target_drawer": "book",
                    "mapped_by": "author_id",
                    "reverse": true
                }
            },
            "delete_rules": {
                "authored_books": {
                    "action": "SetNull"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        upsert_one(
            &engine,
            "entity",
            json!({"_id": "entity_parent", "display_name": "Parent"}),
        )
        .expect("entity should upsert");
        upsert_one(
            &engine,
            "book",
            json!({
                "_id": "book_child",
                "title": "SetNull Child",
                "author_id": "@entity:entity_parent"
            }),
        )
        .expect("book should upsert");
        assert!(!reverse_relationship_sidecar_exists(&database));
    }

    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");

    assert_eq!(
        reopened
            .delete(
                OperationFilter::pointer("@entity:entity_parent"),
                None::<OperationOptions>
            )
            .expect("set-null parent delete should succeed"),
        1
    );

    assert!(!reverse_relationship_sidecar_exists(&database));
    let book = read_record(&reopened, OperationFilter::pointer("@book:book_child"))
        .expect("book should read")
        .expect("book should remain");
    assert!(book.get("author_id").is_none());
}

#[test]
fn us_129_reverse_relationship_index_survives_compaction() {
    let database = TempDatabase::new("us_129_reverse_index_compaction");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_one(
        &engine,
        "entity",
        json!({"_id": "entity_compact", "display_name": "Compact Parent"}),
    )
    .expect("entity should upsert");
    upsert_one(
        &engine,
        "book",
        json!({
            "_id": "book_compact",
            "title": "Compaction Child",
            "author_id": "@entity:entity_compact"
        }),
    )
    .expect("book should upsert");
    upsert_one(
        &engine,
        "book",
        json!({
            "_id": "book_compact",
            "title": "Compaction Child Updated",
            "author_id": "@entity:entity_compact"
        }),
    )
    .expect("book update should upsert");

    engine
        .compact(CompactRequest::drawer("book"))
        .expect("book compaction should succeed");

    assert!(!reverse_relationship_sidecar_exists(&database));

    drop(engine);
    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");
    let book = read_record(&reopened, OperationFilter::pointer("@book:book_compact"))
        .expect("book should read")
        .expect("book should remain");
    assert_eq!(book["author_id"]["display_name"], "Compact Parent");
}

#[test]
fn us_112_delete_by_filter_runs_as_single_transaction_and_updates_metadata() {
    let database = TempDatabase::new("us_112_single_transaction_delete_by_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "gem",
        vec![
            json!({"_id": "fire_a", "element": "Fire"}),
            json!({"_id": "fire_b", "element": "Fire"}),
            json!({"_id": "water", "element": "Water"}),
            json!({"_id": "earth", "element": "Earth"}),
        ],
    )
    .expect("records should seed");

    let wal_record_count_before_delete = wal_records(&database).len();
    let deleted = engine
        .delete(
            OperationFilter::query_in("gem", json!({"element": "Fire"})),
            OperationOptions::new().multi(true),
        )
        .expect("delete-by-filter should succeed");

    assert_eq!(deleted, 2);
    assert_eq!(
        engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("remaining count should succeed"),
        2
    );

    let metadata_contents =
        fs::read_to_string(database.path.join("gem_meta.drw")).expect("metadata should read");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse");
    assert_eq!(metadata["record_count"], 2);

    let new_wal_records = wal_records(&database)
        .into_iter()
        .skip(wal_record_count_before_delete)
        .collect::<Vec<_>>();
    let begin_records = new_wal_records
        .iter()
        .filter(|record| record["event"] == "begin")
        .collect::<Vec<_>>();
    let commit_records = new_wal_records
        .iter()
        .filter(|record| record["event"] == "commit")
        .collect::<Vec<_>>();

    assert_eq!(begin_records.len(), 1);
    assert_eq!(commit_records.len(), 1);
    assert_eq!(begin_records[0]["operation"]["type"], "delete_by_filter");
    assert_eq!(begin_records[0]["operation"]["drawer_name"], "gem");
    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("gem", json!({"element": "Void"})),
                OperationOptions::new().multi(true)
            )
            .expect("no-match delete should succeed"),
        0
    );
}

#[test]
fn us_112_delete_by_empty_filter_deletes_all_records_in_drawer() {
    let database = TempDatabase::new("us_112_delete_empty_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "gem",
        vec![
            json!({"_id": "ruby", "element": "Fire"}),
            json!({"_id": "sapphire", "element": "Water"}),
        ],
    )
    .expect("records should seed");

    let deleted = engine
        .delete(
            OperationFilter::many(vec![
                OperationFilter::drawer("gem"),
                OperationFilter::Query(json!({}).into()),
            ]),
            OperationOptions::new().multi(true),
        )
        .expect("delete by empty filter should succeed");

    assert_eq!(deleted, 2);
    assert_eq!(
        engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("remaining count should succeed"),
        0
    );
}

#[test]
fn us_112_delete_by_filter_uses_materialized_index_and_keeps_it_current() {
    let database = TempDatabase::new("us_112_indexed_delete_by_filter");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "gem",
        vec![
            json!({"_id": "fire_a", "element": "Fire"}),
            json!({"_id": "fire_b", "element": "Fire"}),
            json!({"_id": "water", "element": "Water"}),
        ],
    )
    .expect("records should seed");
    engine
        .execute_command(Command::Alter(AlterRequest::schema_rule(
            "gem",
            "add",
            "index",
            "element",
            json!({"kind": "index"}),
        )))
        .expect("index should be declared");

    assert_eq!(
        engine
            .count(
                OperationFilter::query_in("gem", json!({"element": "Fire"})),
                None::<OperationOptions>
            )
            .expect("first indexed count should materialize index"),
        2
    );

    let metadata_before: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(database.path.join("gem_meta.drw"))
            .expect("metadata should read before delete"),
    )
    .expect("metadata should parse before delete");
    let generation_before = metadata_before["secondary_index_generation"]
        .as_u64()
        .expect("generation should be present");
    assert_eq!(
        metadata_before["materialized_secondary_indexes"]["element"].as_u64(),
        Some(generation_before)
    );

    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("gem", json!({"element": "Fire"})),
                OperationOptions::new().multi(true)
            )
            .expect("indexed delete-by-filter should succeed"),
        2
    );

    let metadata_after: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(database.path.join("gem_meta.drw"))
            .expect("metadata should read after delete"),
    )
    .expect("metadata should parse after delete");
    assert_eq!(
        metadata_after["secondary_index_generation"].as_u64(),
        Some(generation_before)
    );
    assert_eq!(
        metadata_after["materialized_secondary_indexes"]["element"].as_u64(),
        Some(generation_before)
    );
    assert_eq!(
        engine
            .count(
                OperationFilter::query_in("gem", json!({"element": "Fire"})),
                None::<OperationOptions>
            )
            .expect("post-delete count should succeed"),
        0
    );
}

#[test]
fn us_112_delete_by_filter_replays_from_transaction_wal() {
    let database = TempDatabase::new("us_112_delete_by_filter_wal_replay");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        upsert_batch(
            &engine,
            "gem",
            vec![
                json!({"_id": "fire", "element": "Fire"}),
                json!({"_id": "water", "element": "Water"}),
            ],
        )
        .expect("records should seed");
    }

    write_wal_record(
        &database,
        json!({
            "event": "begin",
            "tx_id": "manual-delete-by-filter",
            "operation": {
                "type": "delete_by_filter",
                "drawer_name": "gem",
                "filter": {
                    "element": "Fire"
                }
            }
        }),
    );
    write_wal_record(
        &database,
        json!({
            "event": "commit",
            "tx_id": "manual-delete-by-filter"
        }),
    );

    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");
    assert_eq!(
        reopened
            .count(
                OperationFilter::query_in("gem", json!({"element": "Fire"})),
                None::<OperationOptions>
            )
            .expect("fire count should succeed"),
        0
    );
    assert_eq!(
        reopened
            .count(
                OperationFilter::query_in("gem", json!({"element": "Water"})),
                None::<OperationOptions>
            )
            .expect("water count should succeed"),
        1
    );
}

#[test]
fn us_112_delete_by_filter_preserves_cascade_rules() {
    let database = TempDatabase::new("us_112_delete_by_filter_cascade");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
        engine
            .upsert(
                json!({
                    "_id": "@character:lnk_us_112_cascade_owner",
                    "name": "Cascade Target",
                    "weapons": [
                        {
                            "_id": "@weapon:lnk_us_112_cascade_weapon",
                            "name": "Cascade Weapon"
                        }
                    ]
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("character graph should upsert");
    }

    write_cascade_delete_rules(&database, "character", &["weapons"]);
    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reinitialize");

    assert_eq!(
        restarted_engine
            .delete(
                OperationFilter::query_in("character", json!({"name": "Cascade Target"})),
                OperationOptions::new().multi(true)
            )
            .expect("cascade delete-by-filter should succeed"),
        1
    );
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@character:lnk_us_112_cascade_owner")
        )
        .expect("character lookup should succeed")
        .is_none()
    );
    assert!(
        read_record(
            &restarted_engine,
            OperationFilter::pointer("@weapon:lnk_us_112_cascade_weapon")
        )
        .expect("weapon lookup should succeed")
        .is_none()
    );
}

#[test]
fn us_112_delete_by_filter_preserves_restrict_rules() {
    let database = TempDatabase::new("us_112_delete_by_filter_restrict");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "critical_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "critical_weapons": {
                    "action": "Restrict"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_112_restrict_parent",
                "name": "Restrict Target"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_112_restrict_child",
                "name": "Restrict Child",
                "character": { "_id": "@character:lnk_us_112_restrict_parent" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");

    let error = engine
        .delete(
            OperationFilter::query_in("character", json!({"name": "Restrict Target"})),
            OperationOptions::new().multi(true),
        )
        .expect_err("restrict rule should block delete-by-filter");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("Delete restricted"));
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("character"),
                None::<OperationOptions>
            )
            .expect("character count should succeed"),
        1
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("weapon count should succeed"),
        1
    );
}

#[test]
fn us_112_delete_by_filter_preserves_set_null_rules() {
    let database = TempDatabase::new("us_112_delete_by_filter_set_null");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "assigned_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "assigned_weapons": {
                    "action": "SetNull"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@character:lnk_us_112_set_null_parent",
                "name": "SetNull Target"
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_us_112_set_null_child",
                "name": "SetNull Child",
                "character": { "_id": "@character:lnk_us_112_set_null_parent" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");

    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("character", json!({"name": "SetNull Target"})),
                OperationOptions::new().multi(true)
            )
            .expect("set-null delete-by-filter should succeed"),
        1
    );

    let weapon = read_record(
        &engine,
        OperationFilter::pointer("@weapon:lnk_us_112_set_null_child"),
    )
    .expect("weapon lookup should succeed")
    .expect("weapon should remain");
    assert_eq!(weapon["name"], "SetNull Child");
    assert!(weapon.get("character").is_none());
}

#[test]
fn us_040_shared_engine_allows_concurrent_reader_threads() {
    let database = TempDatabase::new("us_040_concurrent_readers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = Arc::new(WardrobeEngine::open(&database_directory).expect("engine should open"));

    for i in 0..12 {
        engine
            .upsert(
                json!({
                    "_id": format!("@gem:lnk_us_040_reader_{i}"),
                    "element": if i % 2 == 0 { "Fire" } else { "Water" },
                    "potency": i
                }),
                OperationFilter::drawer("gem"),
                None::<OperationOptions>,
            )
            .expect("seed gem should upsert");
    }

    let reader_count = 8;
    let barrier = Arc::new(Barrier::new(reader_count));
    let handles = (0..reader_count)
        .map(|thread_index| {
            let engine = Arc::clone(&engine);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();

                let total = engine
                    .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
                    .expect("count should succeed concurrently");
                assert_eq!(total, 12);

                let filtered = read_records(
                    &engine,
                    OperationFilter::query_in("gem", json!({ "element": "Fire" })),
                )
                .expect("filter should succeed concurrently");
                assert_eq!(filtered.len(), 6);

                let found = read_record(
                    &engine,
                    OperationFilter::pointer(format!(
                        "@gem:lnk_us_040_reader_{}",
                        thread_index % 4
                    )),
                )
                .expect("find_by_id should succeed concurrently")
                .expect("gem should exist");
                assert!(found["element"] == "Fire" || found["element"] == "Water");
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("reader thread should not panic");
    }
}

#[test]
fn us_040_shared_engine_serializes_competing_writer_threads() {
    let database = TempDatabase::new("us_040_competing_writers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = Arc::new(WardrobeEngine::open(&database_directory).expect("engine should open"));

    for i in 0..10 {
        engine
            .upsert(
                json!({
                    "_id": format!("@gem:lnk_us_040_delete_{i}"),
                    "element": "Old",
                    "potency": i
                }),
                OperationFilter::drawer("gem"),
                None::<OperationOptions>,
            )
            .expect("seed gem should upsert");
    }

    let writer_count = 20;
    let barrier = Arc::new(Barrier::new(writer_count));
    let handles = (0..writer_count)
        .map(|thread_index| {
            let engine = Arc::clone(&engine);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();

                if thread_index < 10 {
                    let deleted = engine
                        .delete(
                            OperationFilter::pointer(format!(
                                "@gem:lnk_us_040_delete_{thread_index}"
                            )),
                            None::<OperationOptions>,
                        )
                        .expect("delete should succeed concurrently");
                    assert_eq!(deleted, 1);
                } else {
                    engine
                        .upsert(
                            json!({
                                "_id": format!("@gem:lnk_us_040_insert_{thread_index}"),
                                "element": "New",
                                "potency": thread_index
                            }),
                            OperationFilter::drawer("gem"),
                            None::<OperationOptions>,
                        )
                        .expect("upsert should succeed concurrently");
                }
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("writer thread should not panic");
    }

    let total = engine
        .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
        .expect("final count should succeed");
    assert_eq!(total, 10);

    let new_records = read_records(
        &engine,
        OperationFilter::query_in("gem", json!({ "element": "New" })),
    )
    .expect("new records should query");
    assert_eq!(new_records.len(), 10);
}

#[test]
fn us_041_mutations_append_durable_wal_begin_and_commit_records() {
    let database = TempDatabase::new("us_041_mutation_wal");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should open");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_us_041_logged",
                "element": "Logged",
                "potency": 41
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("logged upsert should succeed");

    let records = wal_records(&database);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["event"], "begin");
    assert_eq!(records[0]["operation"]["type"], "upsert");
    assert_eq!(records[0]["operation"]["drawer_name"], "gem");
    assert_eq!(
        records[0]["operation"]["payload"]["_id"],
        "@gem:lnk_us_041_logged"
    );
    assert_eq!(records[1]["event"], "commit");
    assert_eq!(records[1]["tx_id"], records[0]["tx_id"]);
}

#[test]
fn us_074_transaction_coordinator_commits_wal_and_hardens_drawer_state() {
    let database = TempDatabase::new("us_074_transaction_coordinator_commit");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let pointer = engine
        .upsert(
            json!({"_id": "coordinated_fire", "element": "Fire"}),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("coordinated upsert should succeed");

    assert_eq!(pointer, vec!["@gem:coordinated_fire".to_string()]);
    let records = wal_records(&database);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["event"], "begin");
    assert_eq!(records[1]["event"], "commit");

    let metadata_contents = fs::read_to_string(database.path.join("gem_meta.drw"))
        .expect("metadata should be readable after commit");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse after commit");
    assert_eq!(metadata["record_count"], 1);

    let data_records = drawer_records_from_disk(&database.path.join("gem.drw"));
    assert_eq!(data_records.len(), 1);
    assert_eq!(data_records[0]["_id"], "coordinated_fire");

    let index_records = drawer_records_from_disk(&database.path.join("gem_index.drw"));
    assert!(
        index_records
            .iter()
            .any(|record| record["f"] == "_" && record["k"] == "coordinated_fire")
    );
}

#[test]
fn us_103_open_ignores_uncommitted_upsert_transaction_from_wal() {
    let database = TempDatabase::new("us_103_ignore_uncommitted_upsert");
    write_wal_record(
        &database,
        json!({
            "event": "begin",
            "tx_id": "manual-upsert",
            "operation": {
                "type": "upsert",
                "drawer_name": "gem",
                "payload": {
                    "_id": "@gem:lnk_us_041_replayed",
                    "element": "Replay",
                    "potency": 4100
                }
            }
        }),
    );

    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should recover");
    let found = read_record(
        &engine,
        OperationFilter::pointer("@gem:lnk_us_041_replayed"),
    )
    .expect("lookup should succeed");

    assert!(found.is_none());

    let records = wal_records(&database);
    assert_eq!(records.len(), 1);
}

#[test]
fn us_103_open_replays_committed_upsert_transaction_from_wal() {
    let database = TempDatabase::new("us_103_replay_committed_upsert");
    write_wal_record(
        &database,
        json!({
            "event": "begin",
            "tx_id": "manual-upsert",
            "operation": {
                "type": "upsert",
                "drawer_name": "gem",
                "payload": {
                    "_id": "@gem:lnk_us_103_replayed",
                    "element": "Replay",
                    "potency": 4100
                }
            }
        }),
    );
    write_wal_record(
        &database,
        json!({
            "event": "commit",
            "tx_id": "manual-upsert"
        }),
    );

    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should recover");
    let found = read_record(
        &engine,
        OperationFilter::pointer("@gem:lnk_us_103_replayed"),
    )
    .expect("lookup should succeed")
    .expect("replayed record should exist");

    assert_eq!(found["element"], "Replay");
    assert_eq!(found["potency"], 4100);
    assert!(wal_records(&database).is_empty());
}

#[test]
fn us_103_open_replays_committed_cascading_delete_transaction_from_wal() {
    let database = TempDatabase::new("us_103_replay_cascade_delete");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "character",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "equipped_weapons": {
                    "type": "1:M",
                    "target_drawer": "weapon",
                    "mapped_by": "character"
                }
            },
            "delete_rules": {
                "equipped_weapons": {
                    "action": "Cascade"
                }
            },
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should open");
        engine
            .upsert(
                json!({
                    "_id": "@character:lnk_us_041_cascade_parent",
                    "name": "Wal Cascade Parent"
                }),
                OperationFilter::drawer("character"),
                None::<OperationOptions>,
            )
            .expect("character should upsert");
        engine
            .upsert(
                json!({
                    "_id": "@weapon:lnk_us_041_cascade_child",
                    "name": "Wal Cascade Child",
                    "character": { "_id": "@character:lnk_us_041_cascade_parent" }
                }),
                OperationFilter::drawer("weapon"),
                None::<OperationOptions>,
            )
            .expect("weapon should upsert");
    }

    write_wal_record(
        &database,
        json!({
            "event": "begin",
            "tx_id": "manual-cascade-delete",
            "operation": {
                "type": "delete_by_id",
                "pointer": "@character:lnk_us_041_cascade_parent"
            }
        }),
    );
    write_wal_record(
        &database,
        json!({
            "event": "commit",
            "tx_id": "manual-cascade-delete"
        }),
    );

    let recovered_engine =
        WardrobeEngine::open(&database_directory).expect("engine should recover delete");

    assert_eq!(
        recovered_engine
            .count(
                OperationFilter::drawer("character"),
                None::<OperationOptions>
            )
            .expect("character count should succeed"),
        0
    );
    assert_eq!(
        recovered_engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("weapon count should succeed"),
        0
    );

    assert!(wal_records(&database).is_empty());
}

#[test]
fn us_041_failed_mutations_append_abort_and_do_not_replay_on_open() {
    let database = TempDatabase::new("us_041_abort_failed_mutation");
    let database_directory = database.path.to_string_lossy().into_owned();

    {
        let engine = WardrobeEngine::open(&database_directory).expect("engine should open");
        let error = engine
            .upsert(
                json!(["not", "an", "object"]),
                OperationFilter::drawer("gem"),
                None::<OperationOptions>,
            )
            .expect_err("invalid mutation should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    let records = wal_records(&database);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["event"], "begin");
    assert_eq!(records[1]["event"], "abort");
    assert_eq!(records[1]["tx_id"], records[0]["tx_id"]);

    let recovered_engine =
        WardrobeEngine::open(&database_directory).expect("aborted wal should not replay");
    assert_eq!(
        recovered_engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("count should succeed"),
        0
    );
}

#[test]
fn us_035_engine_rejects_schema_violations_as_invalid_data() {
    let database = TempDatabase::new("us_035_engine_schema_invalid_data");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "weapon",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {},
            "delete_rules": {},
            "cascade_delete_rules": {},
            "schema": {
                "type": "object",
                "required": ["_id", "name", "damage"],
                "properties": {
                    "_id": { "type": "string" },
                    "name": { "type": "string" },
                    "damage": { "type": "integer" }
                }
            }
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_schema_invalid",
                "name": "Schema Blade",
                "damage": "heavy"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect_err("schema violation should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error
            .to_string()
            .contains("$.damage must be of type integer")
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("count should succeed"),
        0
    );

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_schema_valid",
                "name": "Schema Blade",
                "damage": 42
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("valid schema record should write");
    assert_eq!(
        engine
            .count(OperationFilter::drawer("weapon"), None::<OperationOptions>)
            .expect("count should succeed"),
        1
    );
}

#[test]
fn us_042_engine_vacuum_drawer_compacts_storage_and_preserves_hydration() {
    let database = TempDatabase::new("us_042_engine_vacuum_drawer");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_vacuum_keep",
                "name": "Very Long Vacuum Blade Name",
                "description": "large payload that should leave dead padded space after update",
                "gem": {
                    "_id": "@gem:lnk_vacuum_gem",
                    "element": "Light",
                    "potency": 9001
                }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_vacuum_delete",
                "name": "Deleted Blade"
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("second weapon should upsert");
    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_vacuum_keep",
                "name": "Compact Blade",
                "gem": { "_id": "@gem:lnk_vacuum_gem" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should update");
    engine
        .delete(
            OperationFilter::pointer("@weapon:lnk_vacuum_delete"),
            None::<OperationOptions>,
        )
        .expect("weapon should delete");

    let data_path = database.path.join("weapon.drw");
    let before_len = fs::metadata(&data_path)
        .expect("weapon data metadata should read")
        .len();
    assert!(drawer_tombstone_count(&data_path) >= 1);

    let report = engine
        .compact(CompactRequest::drawer("weapon"))
        .expect("vacuum should succeed");

    let after_len = fs::metadata(&data_path)
        .expect("weapon data metadata should read")
        .len();

    assert_eq!(report.records_rewritten, 1);
    assert_eq!(report.data_bytes_before, before_len);
    assert_eq!(report.data_bytes_after, after_len);
    assert!(report.bytes_reclaimed > 0);
    assert!(after_len < before_len);
    assert_eq!(drawer_tombstone_count(&data_path), 0);

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("weapons should read after vacuum");
    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["name"], "Compact Blade");
    assert_eq!(weapons[0]["gem"]["element"], "Light");

    drop(engine);
    let restarted_engine =
        WardrobeEngine::open(&database_directory).expect("engine should reopen after vacuum");
    let weapon = read_record(
        &restarted_engine,
        OperationFilter::pointer("@weapon:lnk_vacuum_keep"),
    )
    .expect("lookup should succeed")
    .expect("weapon should exist");
    assert_eq!(weapon["gem"]["potency"], 9001);
}

#[test]
fn us_042_vacuum_command_compacts_routed_drawer_scope() {
    let database = TempDatabase::new("us_042_routed_vacuum_command");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");
    let coordinate = StorageCoordinate::new("tenant_vacuum", "prod", "core");

    engine
        .execute(
            coordinate.clone(),
            upsert_command(
                json!({
                    "_id": "@gem:lnk_routed_keep",
                    "element": "Long Element Value",
                    "potency": 1
                }),
                OperationFilter::drawer("gem"),
            ),
        )
        .expect("routed gem should upsert");
    engine
        .execute(
            coordinate.clone(),
            upsert_command(
                json!({
                    "_id": "@gem:lnk_routed_keep",
                    "element": "Air",
                    "potency": 2
                }),
                OperationFilter::drawer("gem"),
            ),
        )
        .expect("routed gem should update");

    let scoped_data_path = database
        .path
        .join("tenant_vacuum")
        .join("prod")
        .join("core")
        .join("gem.drw");
    assert!(drawer_tombstone_count(&scoped_data_path) >= 1);

    let result = engine
        .execute(
            coordinate.clone(),
            Command::Compact(CompactRequest::drawer("gem")),
        )
        .expect("routed vacuum should succeed");

    let CommandResult::Compact(report) = result else {
        panic!("expected vacuum report");
    };

    assert_eq!(report.records_rewritten, 1);
    assert!(report.bytes_reclaimed > 0);
    assert!(!database.path.join("gem.drw").exists());
    assert!(drawer_tombstone_count(&scoped_data_path) == 0);

    let result = engine
        .execute(coordinate, read_command(OperationFilter::drawer("gem")))
        .expect("routed find should succeed");
    let CommandResult::Read(ReadResult::Records(records)) = result else {
        panic!("expected records");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["element"], "Air");
}

#[test]
fn us_072_find_all_rejects_legacy_newline_record_layout() {
    let database = TempDatabase::new("us_044_lazy_schema_evolution");
    let database_directory = database.path.to_string_lossy().into_owned();
    write_legacy_drawer_record(
        &database,
        "gem",
        json!({
            "_id": "@gem:lnk_lazy_fire",
            "element": "Fire",
            "socket": "@socket:lnk_alpha"
        }),
    );

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    let error = read_records(&engine, OperationFilter::drawer("gem"))
        .expect_err("legacy newline records should be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error
            .to_string()
            .contains("Legacy newline-delimited records are no longer supported")
    );
}

#[test]
fn us_072_batch_migration_rejects_legacy_newline_storage_partition() {
    let database = TempDatabase::new("us_044_batch_schema_evolution");
    let database_directory = database.path.to_string_lossy().into_owned();
    write_legacy_drawer_record(
        &database,
        "weapon",
        json!({
            "_id": "@weapon:lnk_batch_blade",
            "name": "Batch Blade",
            "gem": "@gem:lnk_batch_gem"
        }),
    );

    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    let error = engine
        .compact(CompactRequest::drawer_with_mode(
            "weapon",
            CompactMode::Migrate,
        ))
        .expect_err("legacy newline records should be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error
            .to_string()
            .contains("Legacy newline-delimited records are no longer supported")
    );
}

#[test]
fn us_043_engine_reloads_evicted_drawers_from_disk_with_cache_limit() {
    let database = TempDatabase::new("us_043_engine_lru_reloads_evicted_drawers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open_with_drawer_cache_limit(&database_directory, 1)
        .expect("engine should initialize");

    engine
        .upsert(
            json!({
                "_id": "@gem:lnk_lru_gem",
                "element": "Light",
                "potency": 9001
            }),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("gem should upsert");
    assert_eq!(
        status_cached_drawer_count(&engine).expect("cache count should read"),
        1
    );

    engine
        .upsert(
            json!({
                "_id": "@weapon:lnk_lru_weapon",
                "name": "Cache Blade",
                "gem": { "_id": "@gem:lnk_lru_gem" }
            }),
            OperationFilter::drawer("weapon"),
            None::<OperationOptions>,
        )
        .expect("weapon should upsert");
    assert_eq!(
        status_cached_drawer_count(&engine).expect("cache count should read"),
        1
    );

    let gem = read_record(&engine, OperationFilter::pointer("@gem:lnk_lru_gem"))
        .expect("evicted gem drawer should reload")
        .expect("gem should exist");
    assert_eq!(gem["element"], "Light");
    assert_eq!(
        status_cached_drawer_count(&engine).expect("cache count should read"),
        1
    );

    let weapons = read_records(&engine, OperationFilter::drawer("weapon"))
        .expect("evicted weapon drawer should reload");
    assert_eq!(weapons.len(), 1);
    assert_eq!(weapons[0]["name"], "Cache Blade");
    assert_eq!(weapons[0]["gem"]["potency"], 9001);
    assert_eq!(
        status_cached_drawer_count(&engine).expect("cache count should read"),
        1
    );
}

#[test]
fn us_043_engine_rejects_zero_drawer_cache_limit() {
    let database = TempDatabase::new("us_043_engine_rejects_zero_limit");
    let database_directory = database.path.to_string_lossy().into_owned();

    let Err(error) = WardrobeEngine::open_with_drawer_cache_limit(&database_directory, 0) else {
        panic!("zero cache limit should fail");
    };

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn engine_appends_to_wal_on_write() -> std::io::Result<()> {
    let database = TempDatabase::new("engine_wal");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine opens");
    let _ = engine.upsert(
        json!({"name":"hero"}),
        OperationFilter::drawer("character"),
        None::<OperationOptions>,
    )?;
    let wal_path = database.path.join(WAL_FILE_NAME);
    assert!(wal_path.exists());
    let metadata = fs::metadata(&wal_path)?;
    assert!(metadata.len() > 0);
    Ok(())
}

#[test]
fn us_127_open_with_config_applies_cache_and_wal_settings_without_global_logging() {
    shutdown_application_logging();
    let database = TempDatabase::new("us_127_open_with_config");
    let mut config = WardrobeConfig::default();
    config.data.directory = database.path.clone();
    config.cache.max_cached_drawers = Some(2);
    config.wal.checkpoint_size_bytes = 2048;
    config.wal.checkpoint_ops = 3;
    config.wal.durability = wardrobe_embedded::DurabilityPolicy::Grouped {
        commit_window_ms: 9,
        max_batch_size: 11,
    };
    config.logging.level = wardrobe_embedded::ApplicationLogLevel::Info;

    let engine = WardrobeEngine::open_with_config(config).expect("engine should open with config");

    assert_eq!(engine.configured_max_cached_drawers(), Some(2));
    assert_eq!(engine.configured_wal_thresholds(), (2048, 3));
    assert_eq!(
        engine.configured_durability_policy(),
        wardrobe_embedded::DurabilityPolicy::Grouped {
            commit_window_ms: 9,
            max_batch_size: 11
        }
    );
    assert!(!application_logging_is_configured());
}

#[test]
fn us_127_engine_builder_opens_with_explicit_config() {
    let database = TempDatabase::new("us_127_engine_builder");
    let engine = WardrobeEngine::builder()
        .directory(database.path.clone())
        .max_cached_drawers(4)
        .wal_checkpoint_thresholds(4096, 5)
        .open()
        .expect("builder should open engine");

    assert_eq!(engine.configured_max_cached_drawers(), Some(4));
    assert_eq!(engine.configured_wal_thresholds(), (4096, 5));
}

#[test]
fn us_060_ops_threshold_triggers_checkpoint_and_truncates_wal() -> std::io::Result<()> {
    let database = TempDatabase::new("us_060_ops_threshold_checkpoint");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine =
        WardrobeEngine::open_with_wal_checkpoint_thresholds(&database_directory, 1_048_576, 2)
            .expect("engine opens with WAL thresholds");

    let pointer = engine.upsert(
        json!({"_id": "fire", "element": "Fire"}),
        OperationFilter::drawer("gem"),
        None::<OperationOptions>,
    )?;
    assert_eq!(pointer, vec!["@gem:fire".to_string()]);

    let wal_path = database.path.join(WAL_FILE_NAME);
    let wal_meta_path = database.path.join(".wal.meta");
    assert!(wal_path.exists());
    assert!(wal_meta_path.exists());
    assert_eq!(fs::metadata(&wal_path)?.len(), 0);

    drop(engine);
    let reopened = WardrobeEngine::open(&database_directory).expect("engine reopens");
    let record = read_record(&reopened, OperationFilter::pointer("@gem:fire"))
        .expect("record lookup succeeds")
        .expect("record should survive checkpoint");
    assert_eq!(record["element"], "Fire");
    Ok(())
}

#[test]
fn us_060_byte_threshold_triggers_checkpoint_and_truncates_wal() -> std::io::Result<()> {
    let database = TempDatabase::new("us_060_byte_threshold_checkpoint");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open_with_wal_checkpoint_thresholds(&database_directory, 1, 1000)
        .expect("engine opens with WAL thresholds");

    engine.upsert(
        json!({"_id": "water", "element": "Water"}),
        OperationFilter::drawer("gem"),
        None::<OperationOptions>,
    )?;

    let wal_path = database.path.join(WAL_FILE_NAME);
    let wal_meta_path = database.path.join(".wal.meta");
    assert!(wal_path.exists());
    assert!(wal_meta_path.exists());
    assert_eq!(fs::metadata(&wal_path)?.len(), 0);

    drop(engine);
    let reopened = WardrobeEngine::open(&database_directory).expect("engine reopens");
    let record = read_record(&reopened, OperationFilter::pointer("@gem:water"))
        .expect("record lookup succeeds")
        .expect("record should survive checkpoint");
    assert_eq!(record["element"], "Water");
    Ok(())
}

#[test]
fn us_060_wal_checkpoint_thresholds_reject_zero_values() {
    let database = TempDatabase::new("us_060_zero_threshold_rejected");
    let database_directory = database.path.to_string_lossy().into_owned();

    let zero_size =
        match WardrobeEngine::open_with_wal_checkpoint_thresholds(&database_directory, 0, 1000) {
            Ok(_) => panic!("zero byte threshold should fail"),
            Err(error) => error,
        };
    assert_eq!(zero_size.kind(), std::io::ErrorKind::InvalidInput);

    let zero_ops = match WardrobeEngine::open_with_wal_checkpoint_thresholds(
        &database_directory,
        1_048_576,
        0,
    ) {
        Ok(_) => panic!("zero operation threshold should fail"),
        Err(error) => error,
    };
    assert_eq!(zero_ops.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn us_064_managed_database_schema_and_drawer_lifecycle_updates_catalog() {
    let database = TempDatabase::new("us_064_managed_lifecycle");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    let database_inventory = create_inventory(
        engine
            .create(CreateRequest::wardrobe("managed_db"))
            .expect("database should be created"),
    );
    assert_eq!(database_inventory.name, "managed_db");
    assert!(database.path.join("managed_db").exists());

    let missing_parent = engine
        .create(CreateRequest::bay("missing_db", "core"))
        .expect_err("schema creation should require a registered database");
    assert_eq!(missing_parent.kind(), std::io::ErrorKind::NotFound);

    let schema_inventory = create_inventory(
        engine
            .create(CreateRequest::bay("managed_db", "core"))
            .expect("schema should be created"),
    );
    assert_eq!(schema_inventory.name, "core");
    assert!(database.path.join("managed_db").join("core").exists());

    let drawer_inventory = create_inventory(
        engine
            .create(CreateRequest::drawer("managed_db", "core", "gem"))
            .expect("drawer should be created"),
    );
    assert_eq!(drawer_inventory.name, "gem");
    assert!(
        database
            .path
            .join("managed_db")
            .join("core")
            .join("gem.drw")
            .exists()
    );

    let command_result = engine
        .execute_command(Command::Create(CreateRequest::drawer(
            "managed_db",
            "core",
            "weapon",
        )))
        .expect("define drawer command should route through engine boundary");
    assert!(matches!(
        command_result,
        CommandResult::Create(CreateResult::StorageInventory(inventory)) if inventory.name == "weapon"
    ));

    drop(engine);
    let reopened = WardrobeEngine::open(&storage_pool).expect("engine should reopen");
    let databases = status_databases(&reopened).expect("catalog databases should load");
    assert_eq!(
        databases
            .iter()
            .map(|inventory| inventory.name.as_str())
            .collect::<Vec<_>>(),
        vec!["managed_db"]
    );
    assert_eq!(
        status_schemas(&reopened, "managed_db").expect("catalog schemas should load"),
        vec!["core".to_string()]
    );
    assert_eq!(
        status_drawers(&reopened, "managed_db", "core")
            .expect("catalog drawers should load")
            .iter()
            .map(|inventory| inventory.name.as_str())
            .collect::<Vec<_>>(),
        vec!["gem", "weapon"]
    );
}

#[test]
fn bug_017_implicit_drawer_upsert_registers_catalog_entry() {
    let database = TempDatabase::new("bug_017_implicit_drawer_catalog");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .create(CreateRequest::wardrobe("nispuk"))
        .expect("database should be created");
    engine
        .create(CreateRequest::bay("nispuk", "default"))
        .expect("schema should be created");
    engine
        .execute_command(upsert_command(
            json!({
                "_id": "basil",
                "name": "Basil"
            }),
            OperationFilter::drawer("nispuk/default/plants"),
        ))
        .expect("qualified upsert should succeed");

    engine
        .create(CreateRequest::wardrobe("garden"))
        .expect("database should be created");
    engine
        .create(CreateRequest::bay("garden", "default"))
        .expect("schema should be created");
    engine
        .execute_in_scope(
            StorageScope::bay("garden", "default"),
            upsert_command(
                json!({
                    "_id": "cosmos",
                    "name": "Cosmos"
                }),
                OperationFilter::drawer("flowers"),
            ),
        )
        .expect("schema-scoped implicit drawer upsert should succeed");

    let registry = CatalogRegistry::load_from_root(&database.path).expect("catalog should load");
    assert!(registry.contains_drawer("nispuk", "default", "plants"));
    assert!(registry.contains_drawer("garden", "default", "flowers"));

    drop(engine);
    let reopened = WardrobeEngine::open(&storage_pool).expect("engine should reopen");
    assert_eq!(
        status_drawers(&reopened, "nispuk", "default")
            .expect("nispuk drawers should load")
            .into_iter()
            .map(|inventory| inventory.name)
            .collect::<Vec<_>>(),
        vec!["plants".to_string()]
    );
    assert_eq!(
        status_drawers(&reopened, "garden", "default")
            .expect("garden drawers should load")
            .into_iter()
            .map(|inventory| inventory.name)
            .collect::<Vec<_>>(),
        vec!["flowers".to_string()]
    );
}

#[test]
fn bug_020_drawerless_read_lists_structural_children() {
    let database = TempDatabase::new("bug_020_drawerless_read");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .create(CreateRequest::wardrobe("nispuk"))
        .expect("database should create");
    engine
        .create(CreateRequest::bay("nispuk", "default"))
        .expect("schema should create");
    engine
        .create(CreateRequest::drawer("nispuk", "default", "plant_types"))
        .expect("plant_types drawer should create");
    engine
        .create(CreateRequest::drawer("nispuk", "default", "plants"))
        .expect("plants drawer should create");
    engine
        .upsert(
            json!({
                "_id": "basil",
                "name": "Basil"
            }),
            OperationFilter::drawer("nispuk/default/plants"),
            None::<OperationOptions>,
        )
        .expect("plant should upsert");

    let wardrobes = read_records(&engine, OperationFilter::none()).expect("wardrobes should list");
    assert!(
        wardrobes
            .iter()
            .any(|wardrobe| wardrobe["name"] == "nispuk")
    );

    let bays = read_records(&engine, OperationFilter::drawer("nispuk")).expect("bays should list");
    assert_eq!(bays, vec![json!({ "name": "default" })]);

    let drawers =
        read_records(&engine, OperationFilter::drawer("nispuk/default")).expect("drawers list");
    let drawer_names = drawers
        .iter()
        .map(|drawer| drawer["name"].as_str().expect("drawer should have name"))
        .collect::<Vec<_>>();
    assert!(drawer_names.contains(&"plant_types"));
    assert!(drawer_names.contains(&"plants"));

    let plants = read_records(&engine, OperationFilter::drawer("nispuk/default/plants"))
        .expect("drawer read should return records");
    assert_eq!(plants.len(), 1);
    assert_eq!(plants[0]["name"], "Basil");

    let command_result = engine
        .execute_command(read_command(OperationFilter::none()))
        .expect("command read should list wardrobes");
    assert!(matches!(
        command_result,
        CommandResult::Read(ReadResult::Records(records))
            if records.iter().any(|wardrobe| wardrobe["name"] == "nispuk")
    ));
}

#[test]
fn bug_023_backup_omits_tombstoned_records() {
    let database = TempDatabase::new("bug_023_backup_omits_tombstones");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .create(CreateRequest::wardrobe("garden"))
        .expect("database should create");
    engine
        .create(CreateRequest::bay("garden", "default"))
        .expect("schema should create");
    engine
        .create(CreateRequest::drawer("garden", "default", "plants"))
        .expect("drawer should create");
    upsert_batch(
        &engine,
        "garden/default/plants",
        vec![
            json!({"_id": "basil", "name": "Basil"}),
            json!({"_id": "mint", "name": "Mint"}),
        ],
    )
    .expect("plants should upsert");

    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("garden/default/plants", json!({"_id": "mint"})),
                None::<OperationOptions>,
            )
            .expect("delete should succeed"),
        1
    );
    let source_data = database
        .path
        .join("garden")
        .join("default")
        .join("plants.drw");
    assert!(drawer_tombstone_count(&source_data) >= 1);

    let archive = engine
        .backup("garden/default/plants")
        .expect("backup should succeed");
    engine
        .restore("garden/default/plants_backup", archive)
        .expect("restore should succeed");

    let restored_data = database
        .path
        .join("garden")
        .join("default")
        .join("plants_backup.drw");
    assert_eq!(drawer_tombstone_count(&restored_data), 0);
    let restored = read_records(
        &engine,
        OperationFilter::drawer("garden/default/plants_backup"),
    )
    .expect("restored drawer should read");
    assert_eq!(restored, vec![json!({"_id": "basil", "name": "Basil"})]);
}

#[test]
fn bug_023_restore_rebuilds_indexes_from_raw_tombstoned_archive() {
    let database = TempDatabase::new("bug_023_restore_rebuilds_indexes");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .create(CreateRequest::wardrobe("garden"))
        .expect("database should create");
    engine
        .create(CreateRequest::bay("garden", "default"))
        .expect("schema should create");
    engine
        .create(CreateRequest::drawer("garden", "default", "plants"))
        .expect("drawer should create");
    upsert_batch(
        &engine,
        "garden/default/plants",
        vec![
            json!({"_id": "basil", "name": "Basil"}),
            json!({"_id": "mint", "name": "Mint"}),
        ],
    )
    .expect("plants should upsert");

    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("garden/default/plants", json!({"_id": "mint"})),
                None::<OperationOptions>,
            )
            .expect("delete should succeed"),
        1
    );

    let source_dir = database.path.join("garden").join("default");
    let raw_archive = BackupArchive {
        format: "wardrobe-cli-backup-v1".to_string(),
        source_path: "garden/default/plants".to_string(),
        scope: "drawer".to_string(),
        files: ["plants.drw", "plants_index.drw", "plants_meta.drw"]
            .into_iter()
            .map(|path| BackupArchiveFile {
                path: path.to_string(),
                bytes_hex: backup_hex(
                    &fs::read(source_dir.join(path)).expect("raw drawer file should read"),
                ),
            })
            .collect(),
    };

    engine
        .restore("garden/default/plants_restored", raw_archive)
        .expect("raw restore should succeed");

    let restored_data = database
        .path
        .join("garden")
        .join("default")
        .join("plants_restored.drw");
    assert_eq!(drawer_tombstone_count(&restored_data), 0);
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("garden/default/plants_restored"),
                None::<OperationOptions>,
            )
            .expect("restored count should succeed"),
        1
    );
    assert!(
        read_record(
            &engine,
            OperationFilter::pointer("@garden/default/plants_restored:mint")
        )
        .expect("deleted record lookup should succeed")
        .is_none()
    );
}

#[test]
fn us_065_logical_tenant_routes_to_catalog_defined_location() {
    let database = TempDatabase::new("us_065_logical_tenant_route");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let routed_database = database
        .path
        .join("shards")
        .join("tenant_a")
        .join("production");
    let routed_drawer = routed_database.join("core").join("gem.drw");
    std::fs::create_dir_all(routed_database.join("core"))
        .expect("tenant schema directory should exist");
    std::fs::File::create(&routed_drawer).expect("tenant drawer should exist");
    std::fs::File::create(routed_database.join("core").join("gem_index.drw"))
        .expect("tenant index should exist");

    let mut registry = CatalogRegistry::new();
    registry.register_tenant_route("tenant_a", "production", "shards/tenant_a/production");
    registry.register_schema("production", "core");
    registry.register_drawer(
        "production",
        "core",
        "gem",
        routed_drawer.to_string_lossy().into_owned(),
    );
    registry
        .persist_to_root(&database.path)
        .expect("catalog should persist");

    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");
    assert_eq!(
        status_tenants(&engine).expect("tenants should load"),
        vec!["tenant_a".to_string()]
    );

    let result = engine
        .execute_in_scope(
            StorageScope::tenant("tenant_a", "production", "core"),
            upsert_command(
                json!({
                    "_id": "tenant_fire",
                    "element": "Fire"
                }),
                OperationFilter::drawer("gem"),
            ),
        )
        .expect("tenant scoped upsert should route");
    assert!(matches!(
        result,
        CommandResult::Upsert(UpsertResult::Pointers(pointers))
            if pointers == vec!["@gem:tenant_fire".to_string()]
    ));

    assert!(routed_drawer.exists());
    assert!(
        routed_drawer
            .metadata()
            .expect("tenant drawer metadata should load")
            .len()
            > 0
    );
    assert!(
        !database
            .path
            .join("production")
            .join("core")
            .join("gem.drw")
            .exists()
    );

    let records = engine
        .execute_command(Command::ExecuteForTenant {
            tenant_id: "tenant_a".to_string(),
            wardrobe_name: "production".to_string(),
            bay_name: "core".to_string(),
            command: Box::new(read_command(OperationFilter::drawer("gem"))),
        })
        .expect("tenant command should route");
    assert!(matches!(
        records,
        CommandResult::Read(ReadResult::Records(records))
            if records.len() == 1 && records[0]["_id"] == "tenant_fire"
    ));

    let missing_tenant = engine
        .execute_for_tenant(
            "tenant_b",
            "production",
            "core",
            read_command(OperationFilter::drawer("gem")),
        )
        .expect_err("missing tenant should fail");
    assert_eq!(missing_tenant.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn us_066_binary_wal_logs_mutating_commands() {
    let database = TempDatabase::new("us_066_binary_wal");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should initialize");

    let empty_verification = status_wal(&engine, None).expect("empty wal should verify");
    assert_eq!(empty_verification.entry_count, 0);
    assert_eq!(empty_verification.last_sequence, None);

    let result = engine
        .execute_command(upsert_command(
            json!({
                "_id": "wal_fire",
                "element": "Fire"
            }),
            OperationFilter::drawer("gem"),
        ))
        .expect("upsert command should succeed");
    assert!(matches!(
        result,
        CommandResult::Upsert(UpsertResult::Pointers(pointers))
            if pointers == vec!["@gem:wal_fire".to_string()]
    ));

    let root_wal = database.path.join(WAL_FILE_NAME);
    assert!(root_wal.exists());

    let verification = status_wal(&engine, None).expect("wal should verify");
    assert_eq!(verification.entry_count, 3);
    assert_eq!(verification.last_sequence, Some(3));

    let command_result = engine
        .execute_command(Command::Status(
            StatusRequest::wal(None::<String>).into_request(),
        ))
        .expect("wal verification command should succeed");
    assert_eq!(command_result, CommandResult::Status(json!(verification)));

    engine
        .execute(
            StorageCoordinate::new("tenant_wal", "production", "core"),
            upsert_command(
                json!({
                    "_id": "tenant_wal_fire",
                    "element": "Routed Fire"
                }),
                OperationFilter::drawer("gem"),
            ),
        )
        .expect("coordinate upsert should succeed");

    let routed_wal = database
        .path
        .join("tenant_wal")
        .join("production")
        .join("core")
        .join(WAL_FILE_NAME);
    assert!(routed_wal.exists());

    let routed_verification =
        status_wal(&engine, Some("tenant_wal/production/core")).expect("routed wal should verify");
    assert_eq!(routed_verification.entry_count, 3);
    assert_eq!(routed_verification.last_sequence, Some(3));
}

#[test]
fn us_101_bulk_upsert_returns_ordered_pointers() {
    let database = TempDatabase::new("us_101_bulk_upsert_ordered_pointers");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let result = engine
        .execute_command(upsert_command(
            json!([
                json!({"_id": "bulk_fire", "element": "Fire"}),
                json!({"_id": "bulk_water", "element": "Water"}),
            ]),
            OperationFilter::drawer("gem"),
        ))
        .expect("bulk upsert should succeed");

    assert_eq!(
        result,
        CommandResult::Upsert(UpsertResult::Pointers(vec![
            "@gem:bulk_fire".to_string(),
            "@gem:bulk_water".to_string()
        ]))
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("count should succeed"),
        2
    );
}

#[test]
fn us_101_bulk_upsert_normalizes_plain_relationship_ids() {
    let database = TempDatabase::new("us_101_bulk_upsert_relationship_ids");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "book",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {
                "author_id": {
                    "type": "M:1",
                    "target_drawer": "entity"
                },
                "editor_id": {
                    "type": "M:1",
                    "target_drawer": "entity"
                }
            },
            "delete_rules": {},
            "cascade_delete_rules": {}
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "entity",
        vec![
            json!({"_id": "entity_00000000", "display_name": "Author"}),
            json!({"_id": "entity_00000001", "display_name": "Editor"}),
        ],
    )
    .expect("entity batch should upsert");

    let pointers = upsert_batch(
        &engine,
        "book",
        vec![json!({
            "_id": "book_00000000",
            "title": "Bulk Relationship Book",
            "author_id": "entity_00000000",
            "editor_id": "entity_00000001"
        })],
    )
    .expect("book batch should normalize relationship ids");

    assert_eq!(pointers, vec!["@book:book_00000000".to_string()]);
    let book_records = drawer_records_from_disk(&database.path.join("book.drw"));
    assert_eq!(book_records[0]["author_id"], "@entity:entity_00000000");
    assert_eq!(book_records[0]["editor_id"], "@entity:entity_00000001");
}

#[test]
fn us_101_atomic_bulk_upsert_rejects_invalid_batch_without_writes() {
    let database = TempDatabase::new("us_101_atomic_bulk_upsert_rollback");
    fs::create_dir_all(&database.path).expect("temp dir should create");
    write_drawer_metadata(
        &database,
        "gem",
        json!({
            "format_version": 1,
            "primary_key": "_id",
            "record_count": 0,
            "unique_constraints": [],
            "relationship_constraints": {},
            "delete_rules": {},
            "cascade_delete_rules": {},
            "schema": {
                "type": "object",
                "required": ["element"],
                "properties": {
                    "_id": { "type": "string" },
                    "element": { "type": "string" }
                },
                "additionalProperties": false
            }
        }),
    );
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let error = upsert_batch(
        &engine,
        "gem",
        vec![
            json!({"_id": "bulk_fire", "element": "Fire"}),
            json!({"_id": "bulk_broken"}),
        ],
    )
    .expect_err("invalid atomic batch should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        engine
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("count should succeed"),
        0
    );

    drop(engine);
    let reopened = WardrobeEngine::open(&database_directory).expect("engine should reopen");
    assert_eq!(
        reopened
            .count(OperationFilter::drawer("gem"), None::<OperationOptions>)
            .expect("count should succeed"),
        0
    );
}

#[test]
fn us_102_engine_transactions_flush_dirty_metadata_on_commit() {
    let database = TempDatabase::new("us_102_engine_metadata_commit_flush");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "gem",
        vec![
            json!({"_id": "fire", "element": "Fire"}),
            json!({"_id": "water", "element": "Water"}),
        ],
    )
    .expect("bulk upsert should commit");

    let metadata_contents = fs::read_to_string(database.path.join("gem_meta.drw"))
        .expect("metadata should read after bulk upsert");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse after bulk upsert");
    assert_eq!(metadata["record_count"], 2);

    engine
        .upsert(
            json!({"_id": "fire", "element": "Flame"}),
            OperationFilter::drawer("gem"),
            None::<OperationOptions>,
        )
        .expect("update should commit");
    let metadata_contents = fs::read_to_string(database.path.join("gem_meta.drw"))
        .expect("metadata should read after update");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse after update");
    assert_eq!(metadata["record_count"], 2);

    assert_eq!(
        engine
            .delete(
                OperationFilter::pointer("@gem:water"),
                None::<OperationOptions>
            )
            .expect("delete should commit"),
        1
    );
    let metadata_contents = fs::read_to_string(database.path.join("gem_meta.drw"))
        .expect("metadata should read after delete");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_contents).expect("metadata should parse after delete");
    assert_eq!(metadata["record_count"], 1);
}

#[test]
fn us_141_plain_maps_and_nested_arrays_round_trip_inline() {
    let database = TempDatabase::new("us_141_inline_maps");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    let attributes = json!({
        "strength": 18,
        "dexterity": 14,
        "details": {
            "proficiencies": ["athletics", "arcana"],
            "modifiers": [{"source": "ancestry", "amount": 2}]
        }
    });

    engine
        .upsert(
            json!({
                "_id": "hero",
                "name": "Bob",
                "attributes": attributes
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");

    let hydrated = read_record(&engine, OperationFilter::pointer("@character:hero"))
        .expect("hydrated read should succeed")
        .expect("character should exist");
    let unhydrated = read_record(
        &engine,
        (
            OperationFilter::pointer("@character:hero"),
            OperationOptions::new()
                .hydrate(false)
                .return_shape(ReturnShape::Record),
        ),
    )
    .expect("unhydrated read should succeed")
    .expect("character should exist");

    assert_eq!(hydrated["attributes"], attributes);
    assert_eq!(unhydrated["attributes"], attributes);
    assert!(!database.path.join("attributes.drw").exists());
    let metadata: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(database.path.join("character_meta.drw"))
            .expect("metadata should read"),
    )
    .expect("metadata should parse");
    assert!(metadata["relationship_constraints"]["attributes"].is_null());
}

#[test]
fn us_141_reference_maps_preserve_keys_and_apply_strict_and_cascade_semantics() {
    let database = TempDatabase::new("us_141_reference_maps");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "sword", "name": "Original Sword", "damage": 6}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("strict target should seed");
    engine
        .upsert(
            json!({
                "_id": "hero",
                "item_map": {
                    "main_hand": {"_id": "@item:sword"},
                    "off_hand": {
                        "_id": "@item:shield",
                        "name": "Shield",
                        "armor": 2
                    },
                    "future": {"_id": "@item:missing"}
                }
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("relationship map should upsert");

    let raw = drawer_records_from_disk(&database.path.join("character.drw"))
        .into_iter()
        .find(|record| record["_id"] == "hero")
        .expect("raw parent should exist");
    assert_eq!(
        raw["item_map"],
        json!({
            "main_hand": "@item:sword",
            "off_hand": "@item:shield",
            "future": "@item:missing"
        })
    );

    let sword = read_record(&engine, OperationFilter::pointer("@item:sword"))
        .expect("strict target should read")
        .expect("strict target should exist");
    assert_eq!(sword["name"], "Original Sword");
    assert_eq!(sword["damage"], 6);
    let shield = read_record(&engine, OperationFilter::pointer("@item:shield"))
        .expect("cascade target should read")
        .expect("cascade target should exist");
    assert_eq!(shield["name"], "Shield");
    assert_eq!(shield["armor"], 2);
    assert!(
        read_record(&engine, OperationFilter::pointer("@item:missing"))
            .expect("missing strict target lookup should succeed")
            .is_none()
    );
}

#[test]
fn us_141_declared_relationship_resolves_ids_and_rejects_conflicts_before_mutation() {
    let database = TempDatabase::new("us_141_declared_relationship");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "seed", "name": "Seed"}),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character drawer should seed");
    engine
        .alter(AlterRequest::relationship(
            "character",
            "favorite_item",
            "item",
        ))
        .expect("relationship should declare");
    engine
        .upsert(
            json!({"_id": "sword", "name": "Sword"}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("item should seed");
    engine
        .upsert(
            json!({
                "_id": "hero",
                "favorite_item": {"_id": "sword"}
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("unqualified relationship should resolve");

    let raw = drawer_records_from_disk(&database.path.join("character.drw"))
        .into_iter()
        .find(|record| record["_id"] == "hero")
        .expect("raw parent should exist");
    assert_eq!(raw["favorite_item"], "@item:sword");

    let metadata_before =
        fs::read(database.path.join("character_meta.drw")).expect("metadata should read");
    let error = engine
        .upsert(
            json!({
                "_id": "villain",
                "favorite_item": {
                    "_id": "@spell:fireball",
                    "name": "Fireball"
                }
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect_err("conflicting pointer target should fail");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("favorite_item"));
    assert!(
        read_record(&engine, OperationFilter::pointer("@character:villain"))
            .expect("parent lookup should succeed")
            .is_none()
    );
    assert!(!database.path.join("spell.drw").exists());
    assert_eq!(
        fs::read(database.path.join("character_meta.drw")).expect("metadata should read"),
        metadata_before
    );
}

#[test]
fn us_141_nested_indexes_and_constraints_resolve_fixed_inline_paths() {
    let database = TempDatabase::new("us_141_nested_indexes_constraints");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    upsert_batch(
        &engine,
        "character",
        vec![
            json!({"_id": "hero", "attributes": {"strength": 18}}),
            json!({"_id": "rogue", "attributes": {"strength": 14}}),
        ],
    )
    .expect("characters should seed");
    engine
        .alter(AlterRequest::schema_rule(
            "character",
            "add",
            "index",
            "attributes.strength",
            json!({"kind": "index"}),
        ))
        .expect("nested index should declare");

    assert_eq!(
        engine
            .count(
                OperationFilter::query_in("character", json!({"attributes.strength": 18})),
                None::<OperationOptions>
            )
            .expect("nested indexed count should succeed"),
        1
    );
    let metadata: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(database.path.join("character_meta.drw"))
            .expect("metadata should read"),
    )
    .expect("metadata should parse");
    assert!(
        metadata["materialized_secondary_indexes"]["attributes.strength"]
            .as_u64()
            .is_some()
    );

    engine
        .upsert(
            json!({"_id": "hero", "attributes": {"strength": 20}}),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("indexed nested value should update");
    assert_eq!(
        engine
            .count(
                OperationFilter::query_in("character", json!({"attributes.strength": 18})),
                None::<OperationOptions>
            )
            .expect("old nested value count should succeed"),
        0
    );
    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("character", json!({"attributes.strength": 20})),
                None::<OperationOptions>
            )
            .expect("nested indexed delete should succeed"),
        1
    );
    assert_eq!(
        engine
            .count(
                OperationFilter::query_in("character", json!({"attributes.strength": 20})),
                None::<OperationOptions>
            )
            .expect("deleted nested value count should succeed"),
        0
    );

    engine
        .upsert(
            json!({"_id": "first", "attributes": {"strength": 12}}),
            OperationFilter::drawer("profile"),
            None::<OperationOptions>,
        )
        .expect("profile should seed");
    engine
        .alter(AlterRequest::schema_rule(
            "profile",
            "add",
            "constraint",
            "attributes.strength",
            json!({"constraint": "unique"}),
        ))
        .expect("nested unique constraint should declare");
    let unique_error = engine
        .upsert(
            json!({"_id": "second", "attributes": {"strength": 12}}),
            OperationFilter::drawer("profile"),
            None::<OperationOptions>,
        )
        .expect_err("duplicate nested value should fail");
    assert_eq!(unique_error.kind(), std::io::ErrorKind::InvalidData);

    engine
        .alter(AlterRequest::schema_rule(
            "profile",
            "add",
            "constraint",
            "attributes.constitution",
            json!({"constraint": "non-null"}),
        ))
        .expect("nested non-null constraint should declare");
    let missing_error = engine
        .upsert(
            json!({"_id": "missing", "attributes": {"strength": 13}}),
            OperationFilter::drawer("profile"),
            None::<OperationOptions>,
        )
        .expect_err("missing nested value should fail");
    assert_eq!(missing_error.kind(), std::io::ErrorKind::InvalidData);
    let null_error = engine
        .upsert(
            json!({
                "_id": "null",
                "attributes": {"strength": 13, "constitution": null}
            }),
            OperationFilter::drawer("profile"),
            None::<OperationOptions>,
        )
        .expect_err("null nested value should fail");
    assert_eq!(null_error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn us_142_keeps_idless_objects_and_mixed_array_elements_inline() {
    let database = TempDatabase::new("us_142_inline_objects_arrays");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");
    let stats = json!({
        "strength": 18,
        "dexterity": 14,
        "intelligence": 12,
        "details": {"bonuses": [1, {"source": "ancestry", "amount": 2}]}
    });
    let inventory_summary = json!([
        {"slot": "head", "item_name": "Iron Helm"},
        {"_id": "@item:helm"},
        {"_id": "@item:armor", "name": "Leather Armor", "armor": 2},
        "@item:helm",
        null,
        7,
        {"slot": "chest", "item_name": "Travel Cloak"}
    ]);

    engine
        .upsert(
            json!({"_id": "helm", "name": "Iron Helm", "armor": 1}),
            OperationFilter::drawer("item"),
            None::<OperationOptions>,
        )
        .expect("strict target should seed");
    engine
        .upsert(
            json!({
                "_id": "hero",
                "name": "Bob",
                "stats": stats,
                "inventory_summary": inventory_summary
            }),
            OperationFilter::drawer("character"),
            None::<OperationOptions>,
        )
        .expect("character should upsert");

    let raw = drawer_records_from_disk(&database.path.join("character.drw"))
        .into_iter()
        .find(|record| record["_id"] == "hero")
        .expect("raw parent should exist");
    assert_eq!(raw["stats"], stats);
    assert_eq!(
        raw["inventory_summary"],
        json!([
            {"slot": "head", "item_name": "Iron Helm"},
            "@item:helm",
            "@item:armor",
            "@item:helm",
            null,
            7,
            {"slot": "chest", "item_name": "Travel Cloak"}
        ])
    );
    assert!(!database.path.join("stat.drw").exists());
    assert!(!database.path.join("inventory_summary.drw").exists());

    let unhydrated = read_record(
        &engine,
        (
            OperationFilter::pointer("@character:hero"),
            OperationOptions::new()
                .hydrate(false)
                .return_shape(ReturnShape::Record),
        ),
    )
    .expect("unhydrated read should succeed")
    .expect("character should exist");
    assert_eq!(unhydrated["stats"], stats);
    assert_eq!(unhydrated["inventory_summary"], raw["inventory_summary"]);

    let hydrated = read_record(&engine, OperationFilter::pointer("@character:hero"))
        .expect("hydrated read should succeed")
        .expect("character should exist");
    assert_eq!(hydrated["stats"], stats);
    assert_eq!(hydrated["inventory_summary"][0], raw["inventory_summary"][0]);
    assert_eq!(hydrated["inventory_summary"][4], json!(null));
    assert_eq!(hydrated["inventory_summary"][5], json!(7));
    assert_eq!(
        hydrated["inventory_summary"][6],
        raw["inventory_summary"][6]
    );
    assert_eq!(hydrated["inventory_summary"][1]["name"], "Iron Helm");
    assert_eq!(hydrated["inventory_summary"][2]["name"], "Leather Armor");
}

type StorageSnapshot = BTreeMap<PathBuf, Option<(u64, u64, SystemTime)>>;

fn snapshot_storage(root: &Path) -> StorageSnapshot {
    fn visit(root: &Path, directory: &Path, snapshot: &mut StorageSnapshot) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_path_buf();
            let metadata = fs::metadata(&path).unwrap();
            if metadata.is_dir() {
                snapshot.insert(name, None);
                visit(root, &path, snapshot);
            } else {
                let mut hash = DefaultHasher::new();
                fs::read(&path).unwrap().hash(&mut hash);
                snapshot.insert(
                    name,
                    Some((metadata.len(), hash.finish(), metadata.modified().unwrap())),
                );
            }
        }
    }

    let mut snapshot = StorageSnapshot::new();
    visit(root, root, &mut snapshot);
    snapshot
}

fn open_read_only(directory: &Path) -> io::Result<WardrobeEngine> {
    WardrobeEngine::builder()
        .directory(directory)
        .access_mode(AccessMode::ReadOnly)
        .max_cached_drawers(1)
        .open()
}

fn assert_read_only_rejection<T>(result: io::Result<T>, operation: &str) {
    let error = result.err().expect("read-only mutation should fail");
    let violation = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<AccessModeError>())
        .expect("access mode violation should be typed");
    assert_eq!(violation.operation, operation);
    assert_eq!(violation.configured_mode, AccessMode::ReadOnly);
    assert_eq!(violation.required_mode, AccessMode::ReadWrite);
}

#[test]
fn read_only_engine_queries_and_rejections_preserve_storage() {
    let database = TempDatabase::new("read_only_lifecycle");
    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .wal_checkpoint_thresholds(u64::MAX, 2)
        .open()
        .unwrap();
    assert_eq!(writer.access_mode(), AccessMode::ReadWrite);
    for name in ["catalog", "reference"] {
        writer.create(CreateRequest::wardrobe(name)).unwrap();
        writer
            .create(CreateRequest::bay(name, "public"))
            .unwrap();
        writer
            .create(CreateRequest::drawer(name, "public", "titles"))
            .unwrap();
        writer
            .execute_in_scope(
                StorageScope::bay(name, "public"),
                upsert_command(json!({"_id": "one", "subject": name}), "titles"),
            )
            .unwrap();
    }
    writer
        .create(CreateRequest::tenant_route(
            "branch",
            "archive",
            "branch-data",
        ))
        .unwrap();
    writer
        .create(CreateRequest::bay("archive", "public"))
        .unwrap();
    writer
        .create(CreateRequest::drawer("archive", "public", "titles"))
        .unwrap();
    writer
        .execute_for_tenant(
            "branch",
            "archive",
            "public",
            upsert_command(json!({"_id": "one", "subject": "tenant"}), "titles"),
        )
        .unwrap();
    writer
        .upsert(
            json!({"_id": "one", "name": "Ada"}),
            "author",
            None::<OperationOptions>,
        )
        .unwrap();
    writer
        .upsert(
            json!({"_id": "one", "author": "@author:one", "details": {"isbn": "123"}}),
            "book",
            None::<OperationOptions>,
        )
        .unwrap();
    writer
        .alter(AlterRequest::relationship("book", "author", "author"))
        .unwrap();
    writer
        .alter(AlterRequest::schema_rule(
            "book",
            "add",
            "index",
            "details.isbn",
            json!({}),
        ))
        .unwrap();
    writer
        .upsert(json!({"_id": "one"}), "shelf", None::<OperationOptions>)
        .unwrap();
    drop(writer);

    #[cfg(unix)]
    for name in [
        "book.drw",
        "book_index.drw",
        "book_meta.drw",
        "catalog/public/titles.drw",
        "catalog/public/titles_index.drw",
        "catalog/public/titles_meta.drw",
        ".catalog.drw",
        ".wal",
    ] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(database.path.join(name), fs::Permissions::from_mode(0o444)).unwrap();
    }
    let before = snapshot_storage(&database.path);

    let reader = open_read_only(&database.path).unwrap();
    assert_eq!(reader.access_mode(), AccessMode::ReadOnly);
    let book = read_record(&reader, OperationFilter::pointer("@book:one"))
        .unwrap()
        .unwrap();
    assert_eq!(book["author"]["name"], "Ada");
    assert_eq!(book["details"]["isbn"], "123");

    let indexed_filter = OperationFilter::query_in("book", json!({"details.isbn": "123"}));
    for _ in 0..2 {
        assert_eq!(
            reader
                .count(indexed_filter.clone(), None::<OperationOptions>)
                .unwrap(),
            1
        );
    }
    assert_eq!(reader.count("shelf", None::<OperationOptions>).unwrap(), 1);
    assert_eq!(
        reader.status(StatusRequest::cached_drawer_count()).unwrap(),
        1
    );
    assert_eq!(reader.count("book", None::<OperationOptions>).unwrap(), 1);
    assert_eq!(
        reader.status(StatusRequest::cached_drawer_count()).unwrap(),
        1
    );
    assert_eq!(
        reader
            .status(StatusRequest::wardrobes())
            .unwrap()
            .iter()
            .filter(|db| db.name == "catalog" || db.name == "reference")
            .count(),
        2,
    );
    assert!(
        reader
            .status(StatusRequest::storage())
            .unwrap()
            .drawers
            .iter()
            .any(|name| name.ends_with("book"))
    );
    assert!(matches!(
        reader.inspect("catalog/public/titles", None::<OperationOptions>).unwrap(),
        wardrobe_embedded::InspectResult::Drawer(metrics) if metrics.record_count == 1
    ));
    for name in ["catalog", "reference"] {
        assert!(matches!(
            reader.execute_in_scope(StorageScope::bay(name, "public"), read_record_command("@titles:one")).unwrap(),
            CommandResult::Read(ReadResult::Record(Some(record))) if record["subject"] == name
        ));
    }
    assert!(matches!(
        reader
            .execute_command(Command::ExecuteForTenant {
                tenant_id: "branch".to_string(),
                wardrobe_name: "archive".to_string(),
                bay_name: "public".to_string(),
                command: Box::new(count_command("titles")),
            })
            .unwrap(),
        CommandResult::Count(1)
    ));
    assert_eq!(reader.count("absent", None::<OperationOptions>).unwrap(), 0);
    assert!(
        read_record(&reader, OperationFilter::pointer("@absent:one"))
            .unwrap()
            .is_none()
    );
    assert!(
        reader
            .execute_in_scope(StorageScope::wardrobe("absent"), count_command("titles"))
            .is_err()
    );
    let archive = reader.backup("catalog/public/titles").unwrap();
    assert!(archive.files.iter().any(|file| file.path == "titles.drw"));
    let cached_before_rejections = reader.status(StatusRequest::cached_drawer_count()).unwrap();

    let payload = json!({"_id": "blocked"});
    let create = CreateRequest::wardrobe("blocked");
    let alter = AlterRequest::schema_rule("book", "add", "index", "author", json!({}));
    let drop = wardrobe_embedded::DropRequest::drawer("catalog", "public", "titles");
    let compact = CompactRequest::drawer("book");
    let permission = PermissionRequest::new("reader", "catalog:r");
    assert_read_only_rejection(
        reader.upsert(payload.clone(), "book", None::<OperationOptions>),
        "upsert",
    );
    assert_read_only_rejection(reader.delete("book", None::<OperationOptions>), "delete");
    assert_read_only_rejection(reader.create(create.clone()), "create");
    assert_read_only_rejection(reader.alter(alter.clone()), "alter");
    assert_read_only_rejection(reader.drop(drop.clone()), "drop");
    assert_read_only_rejection(reader.compact(compact.clone()), "compact");
    assert_read_only_rejection(
        reader.restore("catalog/public/titles", archive.clone()),
        "restore",
    );
    assert_read_only_rejection(reader.grant(permission.clone()), "grant");
    assert_read_only_rejection(reader.revoke(permission.clone()), "revoke");

    for (operation, command) in [
        ("upsert", upsert_command(payload, "book")),
        ("delete", delete_command("book")),
        ("create", Command::Create(create)),
        ("alter", Command::Alter(alter)),
        ("drop", Command::Drop(drop)),
        ("compact", Command::Compact(compact)),
        (
            "restore",
            Command::Restore {
                destination_path: "catalog/public/titles".into(),
                archive,
            },
        ),
        ("grant", Command::Grant(permission.clone())),
        ("revoke", Command::Revoke(permission)),
    ] {
        let bytes = serde_json::to_vec(&command).unwrap();
        assert_read_only_rejection(
            reader.execute_command(serde_json::from_slice(&bytes).unwrap()),
            operation,
        );
    }
    assert_read_only_rejection(
        reader.execute(
            StorageCoordinate::new("branch", "archive", "public"),
            delete_command("book"),
        ),
        "delete",
    );
    assert_read_only_rejection(
        reader.execute_in_scope(StorageScope::wardrobe("absent"), delete_command("book")),
        "delete",
    );
    assert_read_only_rejection(
        reader.execute_for_tenant("branch", "archive", "public", delete_command("book")),
        "delete",
    );
    assert_eq!(
        reader.status(StatusRequest::cached_drawer_count()).unwrap(),
        cached_before_rejections
    );
    assert_eq!(reader.count("book", None::<OperationOptions>).unwrap(), 1);
    std::mem::drop(reader);

    assert_eq!(snapshot_storage(&database.path), before);
    for _ in 0..2 {
        let reader = open_read_only(&database.path).unwrap();
        assert_eq!(reader.count("book", None::<OperationOptions>).unwrap(), 1);
    }
    assert_eq!(snapshot_storage(&database.path), before);
}

#[test]
fn read_only_open_reports_missing_and_inconsistent_storage_without_repairing_it() {
    let database = TempDatabase::new("read_only_invalid_storage");
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    assert!(!database.path.exists());

    fs::create_dir(&database.path).unwrap();
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    assert!(snapshot_storage(&database.path).is_empty());

    // Writable open installs platform lock state (including Windows
    // `.wardrobe-shared.lock`) before we corrupt the catalog for the check.
    {
        let _writer = WardrobeEngine::builder()
            .directory(&database.path)
            .open()
            .unwrap();
    }
    let catalog = database.path.join(wardrobe_embedded::CATALOG_FILE_NAME);
    fs::write(&catalog, b"invalid catalog").unwrap();
    let original = snapshot_storage(&database.path);
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(snapshot_storage(&database.path), original);
    fs::remove_file(catalog).unwrap();
    let file_root = database.path.join("file");
    fs::write(&file_root, b"not a directory").unwrap();
    assert_eq!(
        open_read_only(&file_root).err().unwrap().kind(),
        ErrorKind::NotADirectory
    );
    fs::remove_file(file_root).unwrap();

    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .wal_checkpoint_thresholds(u64::MAX, 2)
        .open()
        .unwrap();
    writer
        .upsert(json!({"_id": "one"}), "book", None::<OperationOptions>)
        .unwrap();
    drop(writer);

    for file in ["book.drw", "book_index.drw", "book_meta.drw"] {
        let path = database.path.join(file);
        let contents = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let original = snapshot_storage(&database.path);
        assert_eq!(
            open_read_only(&database.path).err().unwrap().kind(),
            ErrorKind::NotFound,
            "{file}"
        );
        assert_eq!(snapshot_storage(&database.path), original);
        fs::write(path, contents).unwrap();
    }
    fs::write(database.path.join("book_index.drw"), b"").unwrap();
    let original = snapshot_storage(&database.path);
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(snapshot_storage(&database.path), original);

    let other = TempDatabase::new("read_only_independent_root");
    drop(
        WardrobeEngine::builder()
            .directory(&other.path)
            .open()
            .unwrap(),
    );
    let first = open_read_only(&other.path).unwrap();
    assert_eq!(first.access_mode(), AccessMode::ReadOnly);
    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .open()
        .unwrap();
    assert_eq!(writer.access_mode(), AccessMode::ReadWrite);
}

#[test]
fn read_only_opens_checkpointed_drawer_after_nested_field_names_grow() -> io::Result<()> {
    let database = TempDatabase::new("read_only_shader_field_tokens");
    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .wal_checkpoint_thresholds(u64::MAX, 2)
        .open()?;
    let attributes: serde_json::Map<_, _> = (0..24)
        .map(|index| (format!("field{index:02}"), json!(index)))
        .collect();
    let original = json!({"_id": "original", "attributes": attributes});
    writer.upsert(original.clone(), "shader", None::<OperationOptions>)?;

    let mut expanded = attributes;
    expanded.extend([
        ("probeA".to_string(), json!(1)),
        ("probeB".to_string(), json!(2)),
        ("probeC".to_string(), json!(3)),
    ]);
    let added = json!({"_id": "added", "attributes": expanded});
    writer.upsert(added.clone(), "shader", None::<OperationOptions>)?;
    drop(writer);

    let reader = open_read_only(&database.path)?;
    for (id, expected) in [("original", original), ("added", added)] {
        let record = read_record(&reader, OperationFilter::pointer(format!("@shader:{id}")))?.unwrap();
        assert_eq!(record["attributes"], expected["attributes"]);
    }
    Ok(())
}

#[test]
fn read_only_checks_wal_recovery_and_reopens_after_read_write_replay() {
    let database = TempDatabase::new("read_only_recovery");
    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .open()
        .unwrap();
    writer
        .upsert(
            json!({"_id": "one", "name": "first"}),
            "book",
            None::<OperationOptions>,
        )
        .unwrap();
    drop(writer);

    for record_id in ["one", "two"] {
        let committed_wal = fs::read(database.path.join(WAL_FILE_NAME)).unwrap();
        let original = snapshot_storage(&database.path);
        let error = open_read_only(&database.path).err().unwrap();
        assert!(
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<RecoveryRequiredError>()
                .is_some()
        );
        assert!(error.to_string().contains("ReadWrite"));
        assert_eq!(snapshot_storage(&database.path), original);

        let writer = WardrobeEngine::builder()
            .directory(&database.path)
            .open()
            .unwrap();
        drop(writer);
        if record_id == "one" {
            fs::write(database.path.join(WAL_FILE_NAME), committed_wal).unwrap();
        }
        let wal = WalJournal::at_database_path(&database.path);
        wal.append(WalOperation::Define, "database", b"logical entry")
            .unwrap();
        drop(wal);
        let original = snapshot_storage(&database.path);
        let reader = open_read_only(&database.path).unwrap();
        assert!(
            read_record(
                &reader,
                OperationFilter::pointer(format!("@book:{record_id}"))
            )
            .unwrap()
            .is_some()
        );
        drop(reader);
        assert_eq!(snapshot_storage(&database.path), original);

        if record_id == "one" {
            let writer = WardrobeEngine::builder()
                .directory(&database.path)
                .open()
                .unwrap();
            writer
                .upsert(json!({"_id": "two"}), "book", None::<OperationOptions>)
                .unwrap();
        }
    }

    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(database.path.join(WAL_FILE_NAME))
        .unwrap()
        .write_all(b"WD")
        .unwrap();
    let original = snapshot_storage(&database.path);
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(snapshot_storage(&database.path), original);
}

#[test]
fn read_only_storage_lock_excludes_readers_writers_and_server() {
    const CHILD_ROOT: &str = "WARDROBE_ENGINE_READ_ONLY_LOCK_TEST_ROOT";
    const CHILD_EXPECT_SHARED: &str = "WARDROBE_ENGINE_READ_ONLY_LOCK_TEST_SHARED";
    if let Some(path) = std::env::var_os(CHILD_ROOT) {
        let reader = open_read_only(Path::new(&path));
        if std::env::var_os(CHILD_EXPECT_SHARED).is_some() {
            assert_eq!(reader.unwrap().access_mode(), AccessMode::ReadOnly);
        } else {
            assert_eq!(reader.err().unwrap().kind(), ErrorKind::WouldBlock);
        }
        assert_eq!(
            WardrobeEngine::builder()
                .directory(&path)
                .open()
                .err()
                .unwrap()
                .kind(),
            ErrorKind::WouldBlock
        );
        return;
    }

    let database = TempDatabase::new("read_only_lock");
    let directory = database.path.to_str().unwrap();
    let run_child = |shared: bool| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "read_only_storage_lock_excludes_readers_writers_and_server",
            ])
            .env(CHILD_ROOT, &database.path)
            .env_remove(CHILD_EXPECT_SHARED);
        if shared {
            command.env(CHILD_EXPECT_SHARED, "1");
        }
        let child = command.output().unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
    };

    let writer = WardrobeEngine::open(directory).unwrap();
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        WardrobeEngine::open(directory).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    run_child(false);
    drop(writer);

    let config = WardrobeConfig::from_toml_str(&format!(
        "[data]\ndirectory = {directory:?}\naccess_mode = 'read_only'"
    ))
    .unwrap();
    config.validate_for_server().unwrap();
    let before = snapshot_storage(&database.path);
    let modified = fs::metadata(&database.path).unwrap().modified().unwrap();
    let reader = WardrobeEngine::open_for_server_with_config(config.clone()).unwrap();
    let other_reader = open_read_only(&database.path).unwrap();
    assert_eq!(reader.access_mode(), AccessMode::ReadOnly);
    assert_read_only_rejection(
        reader.execute_command(upsert_command(json!({"_id": "blocked"}), "book")),
        "upsert",
    );
    assert_eq!(
        WardrobeEngine::open(directory).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        WardrobeEngine::open_for_server(directory)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    run_child(true);
    drop(reader);
    assert_eq!(
        WardrobeEngine::open(directory).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    drop(other_reader);
    assert_eq!(snapshot_storage(&database.path), before);
    assert_eq!(fs::metadata(&database.path).unwrap().modified().unwrap(), modified);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(&database.path).unwrap().permissions();
        fs::set_permissions(&database.path, fs::Permissions::from_mode(0o555)).unwrap();
        let reader = open_read_only(&database.path);
        fs::set_permissions(&database.path, permissions).unwrap();
        assert_eq!(reader.unwrap().access_mode(), AccessMode::ReadOnly);
    }

    let server = WardrobeEngine::open_for_server(directory).unwrap();
    assert_eq!(
        open_read_only(&database.path).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        WardrobeEngine::open_for_server_with_config(config)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    drop(server);
    let writer = WardrobeEngine::open(directory).unwrap();
    assert_eq!(writer.access_mode(), AccessMode::ReadWrite);
}

#[test]
fn client_keeps_local_storage_open_until_close() {
    let database = TempDatabase::new("persistent_client");
    let other = TempDatabase::new("persistent_client_other");
    let root = database.path.to_str().unwrap();
    let uri = format!("file://{root}");
    let writer = WardrobeClient::open(&uri).unwrap();
    assert_eq!(writer.access_mode(), AccessMode::ReadWrite);
    assert!(WardrobeClient::open(root).is_err());

    writer
        .execute_command(upsert_command(json!({"_id": "one", "isbn": "123"}), "book"))
        .unwrap();
    writer
        .execute_command(Command::Alter(AlterRequest::schema_rule(
            "book",
            "add",
            "index",
            "isbn",
            json!({}),
        )))
        .unwrap();
    let query = count_command(OperationFilter::query_in("book", json!({"isbn": "123"})));
    for _ in 0..2 {
        assert_eq!(
            writer.execute_command(query.clone()).unwrap(),
            CommandResult::Count(1)
        );
        assert_eq!(
            writer
                .execute_command(Command::Status(
                    StatusRequest::cached_drawer_count().into_request()
                ))
                .unwrap(),
            CommandResult::Status(json!(1))
        );
    }

    let independent = WardrobeClient::open(other.path.to_str().unwrap()).unwrap();
    assert_eq!(
        independent
            .execute_command(Command::Status(
                StatusRequest::drawer_names().into_request()
            ))
            .unwrap(),
        CommandResult::Status(json!([]))
    );
    writer.close_checked().unwrap();

    let contents = snapshot_storage(&database.path);
    let reader = WardrobeClient::open_with_mode(&uri, AccessMode::ReadOnly).unwrap();
    assert_eq!(reader.access_mode(), AccessMode::ReadOnly);
    assert_eq!(
        reader.execute_command(query).unwrap(),
        CommandResult::Count(1)
    );
    assert_read_only_rejection(reader.execute_command(delete_command("book")), "delete");
    assert!(WardrobeClient::open(root).is_err());
    reader.close();
    assert_eq!(snapshot_storage(&database.path), contents);
}

#[test]
fn checked_close_checkpoints_root_and_routed_transactions() -> io::Result<()> {
    let database = TempDatabase::new("checked_close_routed");
    let writer = WardrobeEngine::builder()
        .directory(&database.path)
        .max_cached_drawers(1)
        .wal_checkpoint_thresholds(u64::MAX, u64::MAX)
        .open()?;
    writer.create(CreateRequest::wardrobe("catalog"))?;
    writer.create(CreateRequest::bay("catalog", "public"))?;
    for drawer in ["books", "titles"] {
        writer.upsert(json!({"_id": "one"}), drawer, None::<OperationOptions>)?;
        writer.execute_in_scope(
            StorageScope::bay("catalog", "public"),
            upsert_command(json!({"_id": "two", "attributes": {"title": "Wardrobe"}}), drawer),
        )?;
    }
    for path in [&database.path, &database.path.join("catalog/public")] {
        assert!(fs::metadata(path.join(WAL_FILE_NAME))?.len() > 0);
    }

    writer.close_checked()?;

    let reader = open_read_only(&database.path)?;
    for path in [&database.path, &database.path.join("catalog/public")] {
        assert_eq!(fs::metadata(path.join(WAL_FILE_NAME))?.len(), 0);
    }
    for drawer in ["books", "titles"] {
        assert_eq!(reader.count(drawer, None::<OperationOptions>)?, 1);
        assert_eq!(
            reader.execute_in_scope(
                StorageScope::bay("catalog", "public"),
                count_command(drawer),
            )?,
            CommandResult::Count(1)
        );
    }
    Ok(())
}

#[test]
fn client_reuses_remote_connection_and_enforces_read_only() {
    use std::io::Read;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("wardrobe://{}", listener.local_addr().unwrap());
    let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dispatched_clone = std::sync::Arc::clone(&dispatched);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        for _ in 0..2 {
            let frame = wardrobe_embedded::ProtocolFrame::read_from_stream(&mut stream).unwrap();
            dispatched_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(frame.opcode, wardrobe_embedded::ProtocolOpcode::Command);
            assert_eq!(
                serde_json::from_slice::<Command>(&frame.payload).unwrap(),
                count_command("book")
            );
            wardrobe_embedded::ProtocolFrame::new(
                wardrobe_embedded::ProtocolOpcode::Result,
                br#"{"count":1}"#.to_vec(),
            )
            .write_to_stream(&mut stream)
            .unwrap();
        }
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let client = WardrobeClient::open_with_mode(&uri, AccessMode::ReadOnly).unwrap();
    assert_eq!(client.access_mode(), AccessMode::ReadOnly);
    for _ in 0..2 {
        assert_eq!(
            client.execute_command(count_command("book")).unwrap(),
            CommandResult::Count(1)
        );
    }
    assert_read_only_rejection(client.execute_command(delete_command("book")), "delete");
    assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 2);
    client.close();
    server.join().unwrap();
}

#[test]
fn local_client_handles_are_safe_for_concurrent_reads_and_checked_close() {
    let database = TempDatabase::new("local_concurrent_client");
    let writer = WardrobeClient::open(database.path.to_str().unwrap()).unwrap();
    writer
        .upsert(
            json!({"_id": "book-1", "title": "Concurrent"}),
            "book",
            None::<OperationOptions>,
        )
        .unwrap();
    writer.close_checked().unwrap();

    let reader = Arc::new(
        WardrobeClient::open_with_mode(database.path.to_str().unwrap(), AccessMode::ReadOnly)
            .unwrap(),
    );
    let workers = (0..4)
        .map(|_| {
            let reader = Arc::clone(&reader);
            thread::spawn(move || reader.count("book", None::<OperationOptions>).unwrap())
        })
        .collect::<Vec<_>>();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), 1);
    }
    assert_read_only_rejection(
        reader.upsert(json!({"_id": "book-2"}), "book", None::<OperationOptions>),
        "upsert",
    );
    drop(reader);

    let writer = WardrobeClient::open(database.path.to_str().unwrap()).unwrap();
    assert_eq!(writer.count("book", None::<OperationOptions>).unwrap(), 1);
    writer.close_checked().unwrap();
    let reader =
        WardrobeClient::open_with_mode(database.path.to_str().unwrap(), AccessMode::ReadOnly)
            .unwrap();
    assert_eq!(reader.count("book", None::<OperationOptions>).unwrap(), 1);
    reader.close();
}

fn encode_bson_doc(document: &bson::Document) -> Vec<u8> {
    let mut bytes = Vec::new();
    document
        .to_writer(&mut bytes)
        .expect("bson document should encode");
    bytes
}

fn read_typed_record(
    engine: &WardrobeEngine,
    filter: OperationFilter,
) -> io::Result<Option<wardrobe_embedded::DocumentValue>> {
    match engine.read(filter, None::<OperationOptions>)? {
        ReadResult::Record(record) => Ok(record),
        other => panic!("expected single typed record, got {other:?}"),
    }
}

fn read_typed_records(
    engine: &WardrobeEngine,
    filter: OperationFilter,
) -> io::Result<Vec<wardrobe_embedded::DocumentValue>> {
    match engine.read(filter, None::<OperationOptions>)? {
        ReadResult::Records(records) => Ok(records),
        other => panic!("expected typed records, got {other:?}"),
    }
}

#[test]
fn issue_19_bson_execution_hierarchical_updates_and_dual_serialization() {
    use bson::{Binary, Bson, Document, doc, spec::BinarySubtype};

    let database = TempDatabase::new("issue_19_bson_execution");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .upsert(
            json!({"_id": "@author:a1", "name": "Ada"}),
            "author",
            None::<OperationOptions>,
        )
        .expect("author upsert should succeed");

    let mut contents_bytes: Vec<u8> = (0u8..=255u8).collect();
    contents_bytes.extend_from_slice(&[0x00, 0xFF, 0xFE, 0x80, 0x00]);
    let checksum_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C];
    let thumb_bytes = vec![0x00, 0x89, 0x50, 0x4E, 0x47, 0xFF];

    let upsert_bson = encode_bson_doc(&doc! {
        "upsert": {
            "payload": {
                "_id": "@resource:shader_01",
                "name": "water.spv",
                "content_type": "application/octet-stream",
                "version": 1_i64,
                "checksum": Binary {
                    subtype: BinarySubtype::Md5,
                    bytes: checksum_bytes.clone(),
                },
                "metadata": {
                    "lod": 0_i64,
                    "tags": ["water", "pbr"],
                    "thumbnail": Binary {
                        subtype: BinarySubtype::Generic,
                        bytes: thumb_bytes.clone(),
                    },
                    "chunks": [
                        Binary {
                            subtype: BinarySubtype::Generic,
                            bytes: vec![1, 0, 2],
                        }
                    ]
                },
                "contents": Binary {
                    subtype: BinarySubtype::UserDefined(0x80),
                    bytes: contents_bytes.clone(),
                },
                "byte_list": [0_i64, 1_i64, 2_i64, 255_i64],
                "author": "@author:a1",
            },
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    });

    let command = Command::from_bson_slice(&upsert_bson).expect("bson upsert command should parse");
    engine
        .execute_command(command)
        .expect("bson upsert should execute");

    let drw_files: Vec<String> = fs::read_dir(&database.path)
        .expect("database directory should be readable")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with(".drw").then_some(name)
        })
        .collect();
    assert!(drw_files.contains(&"resource.drw".to_string()));
    assert!(drw_files.contains(&"author.drw".to_string()));
    assert!(
        !drw_files.iter().any(|name| name.contains("contents") || name.contains("checksum")),
        "binary fields must not create independent drawers: {drw_files:?}"
    );

    let read_bson = encode_bson_doc(&doc! {
        "read": {
            "filter": { "Pointer": "@resource:shader_01" },
            "options": {},
        }
    });
    let read_result = engine
        .execute_command(Command::from_bson_slice(&read_bson).expect("bson read should parse"))
        .expect("bson read should execute");

    let result_bson_bytes = read_result
        .to_bson_vec()
        .expect("command result should serialize directly to BSON");
    let result_bson_doc = Document::from_reader(&mut io::Cursor::new(&result_bson_bytes))
        .expect("result BSON should be valid");
    let record_doc = result_bson_doc
        .get_document("read")
        .expect("read envelope")
        .get_document("Record")
        .expect("record payload");
    assert_eq!(
        record_doc.get("contents"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::UserDefined(0x80),
            bytes: contents_bytes.clone(),
        }))
    );
    assert_eq!(
        record_doc.get("checksum"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::Md5,
            bytes: checksum_bytes.clone(),
        }))
    );
    assert_eq!(
        record_doc
            .get_document("metadata")
            .expect("metadata")
            .get("thumbnail"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: thumb_bytes.clone(),
        }))
    );
    assert!(matches!(record_doc.get("byte_list"), Some(Bson::Array(_))));
    assert_eq!(
        record_doc
            .get_document("author")
            .expect("hydrated author")
            .get_str("name")
            .expect("author name"),
        "Ada"
    );

    let result_json_bytes = read_result
        .to_json_vec()
        .expect("command result should serialize to JSON");
    let result_json: serde_json::Value =
        serde_json::from_slice(&result_json_bytes).expect("valid JSON");
    assert!(result_json["read"]["Record"]["contents"]["$binary"]["base64"].is_string());
    assert_eq!(
        result_json["read"]["Record"]["contents"]["$binary"]["subType"],
        "80"
    );
    assert_eq!(result_json["read"]["Record"]["byte_list"], json!([0, 1, 2, 255]));

    engine
        .upsert(
            json!({"version": 2}),
            OperationFilter::query_in("resource", json!({"name": "water.spv"})),
            None::<OperationOptions>,
        )
        .expect("filtered update of unrelated field should succeed");
    let after_unrelated_update = read_typed_record(
        &engine,
        OperationFilter::pointer("@resource:shader_01"),
    )
    .expect("read after unrelated update")
    .expect("record should exist");
    assert_eq!(after_unrelated_update["version"], 2);
    assert_eq!(
        after_unrelated_update["contents"]
            .as_binary()
            .expect("contents must remain native binary after unrelated update")
            .bytes,
        contents_bytes
    );
    assert_eq!(
        after_unrelated_update["contents"]
            .as_binary()
            .expect("binary")
            .subtype,
        BinarySubtype::UserDefined(0x80)
    );

    let updated_contents = vec![0xFE, 0x00, 0xDC, 0xBA];
    let update_bin_bson = encode_bson_doc(&doc! {
        "upsert": {
            "payload": {
                "contents": Binary {
                    subtype: BinarySubtype::UserDefined(0x85),
                    bytes: updated_contents.clone(),
                },
            },
            "filter": {
                "Many": [
                    { "Drawer": "resource" },
                    { "Query": { "name": "water.spv" } }
                ]
            },
            "options": {},
        }
    });
    engine
        .execute_command(
            Command::from_bson_slice(&update_bin_bson).expect("bson binary update should parse"),
        )
        .expect("bson binary update should execute");
    let after_bin_update = read_typed_record(
        &engine,
        OperationFilter::pointer("@resource:shader_01"),
    )
    .expect("read after binary update")
    .expect("record should exist");
    assert_eq!(after_bin_update["name"], "water.spv");
    assert_eq!(after_bin_update["version"], 2);
    assert_eq!(
        after_bin_update["contents"].as_binary().expect("binary"),
        &Binary {
            subtype: BinarySubtype::UserDefined(0x85),
            bytes: updated_contents,
        }
    );

    let batch_bson = encode_bson_doc(&doc! {
        "upsert": {
            "payload": [
                {
                    "_id": "@resource:b1",
                    "name": "batch1",
                    "contents": Binary { subtype: BinarySubtype::Generic, bytes: vec![10, 20] }
                },
                {
                    "_id": "@resource:b2",
                    "name": "batch2",
                    "contents": Binary { subtype: BinarySubtype::Generic, bytes: vec![30, 40] }
                }
            ],
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    });
    engine
        .execute_command(Command::from_bson_slice(&batch_bson).expect("batch bson should parse"))
        .expect("batch bson upsert should execute");

    let count_result = engine
        .execute_command(
            Command::from_bson_slice(&encode_bson_doc(&doc! {
                "count": { "filter": { "Drawer": "resource" }, "options": {} }
            }))
            .expect("bson count"),
        )
        .expect("count should execute");
    assert_eq!(count_result, CommandResult::Count(3));

    let inspect_result = engine
        .execute_command(
            Command::from_bson_slice(&encode_bson_doc(&doc! {
                "inspect": { "filter": { "Pointer": "@resource:b1" }, "options": {} }
            }))
            .expect("bson inspect"),
        )
        .expect("inspect should execute");
    let inspect_bson = inspect_result.to_bson_vec().expect("inspect -> bson");
    assert_eq!(
        CommandResult::from_bson_slice(&inspect_bson).expect("inspect bson round-trip"),
        inspect_result
    );

    let delete_result = engine
        .execute_command(
            Command::from_bson_slice(&encode_bson_doc(&doc! {
                "delete": { "filter": { "Pointer": "@resource:b2" }, "options": {} }
            }))
            .expect("bson delete"),
        )
        .expect("delete should execute");
    assert_eq!(
        delete_result,
        CommandResult::Delete(DeleteResult { deleted: 1 })
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("resource"), None::<OperationOptions>)
            .expect("count after delete"),
        2
    );
}

#[test]
fn issue_19_binary_filtering_and_indexing_restrictions() {
    use bson::{Binary, doc, spec::BinarySubtype};

    let database = TempDatabase::new("issue_19_binary_filter_index");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    engine
        .create(CreateRequest::wardrobe("media"))
        .expect("create db");
    engine
        .create(CreateRequest::bay("media", "default"))
        .expect("create schema");
    engine
        .create(CreateRequest::drawer("media", "default", "items"))
        .expect("create drawer");
    engine
        .alter(AlterRequest::schema_rule(
            "media/default/items",
            "add",
            "index",
            "blob",
            json!({"kind": "index"}),
        ))
        .expect("secondary index on blob field should succeed");

    let target_bytes = vec![1, 2, 3];
    let batch = encode_bson_doc(&doc! {
        "upsert": {
            "payload": [
                {
                    "_id": "bin_generic",
                    "blob": Binary { subtype: BinarySubtype::Generic, bytes: target_bytes.clone() }
                },
                {
                    "_id": "bin_custom",
                    "blob": Binary { subtype: BinarySubtype::UserDefined(0x80), bytes: target_bytes.clone() }
                },
                {
                    "_id": "base64_string",
                    "blob": "AQID"
                },
                {
                    "_id": "int_array",
                    "blob": [1_i64, 2_i64, 3_i64]
                }
            ],
            "filter": { "Drawer": "media/default/items" },
            "options": {},
        }
    });
    engine
        .execute_command(Command::from_bson_slice(&batch).expect("batch parse"))
        .expect("batch upsert with secondary index should skip binary values without failing");

    let eq_query = encode_bson_doc(&doc! {
        "read": {
            "filter": {
                "Many": [
                    { "Drawer": "media/default/items" },
                    {
                        "Query": {
                            "blob": Binary { subtype: BinarySubtype::Generic, bytes: target_bytes.clone() }
                        }
                    }
                ]
            },
            "options": {},
        }
    });
    let eq_res = engine
        .execute_command(Command::from_bson_slice(&eq_query).expect("eq query parse"))
        .expect("eq query execute");
    match eq_res {
        CommandResult::Read(ReadResult::Records(records)) => {
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["_id"], "bin_generic");
        }
        other => panic!("unexpected result: {other:?}"),
    }

    let in_query = encode_bson_doc(&doc! {
        "read": {
            "filter": {
                "Many": [
                    { "Drawer": "media/default/items" },
                    {
                        "Query": {
                            "blob": {
                                "$in": [
                                    Binary { subtype: BinarySubtype::Generic, bytes: target_bytes.clone() },
                                    Binary { subtype: BinarySubtype::UserDefined(0x80), bytes: target_bytes.clone() }
                                ]
                            }
                        }
                    }
                ]
            },
            "options": {},
        }
    });
    let in_res = engine
        .execute_command(Command::from_bson_slice(&in_query).expect("in query parse"))
        .expect("in query execute");
    match in_res {
        CommandResult::Read(ReadResult::Records(records)) => {
            assert_eq!(records.len(), 2);
            let ids: Vec<&str> = records.iter().filter_map(|r| r["_id"].as_str()).collect();
            assert!(ids.contains(&"bin_generic"));
            assert!(ids.contains(&"bin_custom"));
        }
        other => panic!("unexpected result: {other:?}"),
    }

    let ne_query = encode_bson_doc(&doc! {
        "read": {
            "filter": {
                "Many": [
                    { "Drawer": "media/default/items" },
                    {
                        "Query": {
                            "blob": {
                                "$ne": Binary { subtype: BinarySubtype::Generic, bytes: target_bytes.clone() }
                            }
                        }
                    }
                ]
            },
            "options": {},
        }
    });
    let ne_res = engine
        .execute_command(Command::from_bson_slice(&ne_query).expect("ne query parse"))
        .expect("ne query execute");
    match ne_res {
        CommandResult::Read(ReadResult::Records(records)) => {
            assert_eq!(records.len(), 3);
            assert!(records.iter().all(|r| r["_id"] != "bin_generic"));
        }
        other => panic!("unexpected result: {other:?}"),
    }

    let gt_query = encode_bson_doc(&doc! {
        "read": {
            "filter": {
                "Many": [
                    { "Drawer": "media/default/items" },
                    {
                        "Query": {
                            "blob": {
                                "$gt": Binary { subtype: BinarySubtype::Generic, bytes: vec![0] }
                            }
                        }
                    }
                ]
            },
            "options": {},
        }
    });
    let gt_res = engine
        .execute_command(Command::from_bson_slice(&gt_query).expect("gt query parse"))
        .expect("gt query must not fail");
    assert_eq!(gt_res, CommandResult::Read(ReadResult::Records(Vec::new())));

    let str_records = read_records(
        &engine,
        OperationFilter::query_in("media/default/items", json!({"blob": "AQID"})),
    )
    .expect("string equality must still match indexed string only");
    assert_eq!(str_records.len(), 1);
    assert_eq!(str_records[0]["_id"], "base64_string");

    let sorted = engine
        .read(
            OperationFilter::drawer("media/default/items"),
            Some(OperationOptions::new().order_by("blob")),
        )
        .expect("order_by on drawer with binary field must succeed safely");
    match sorted {
        ReadResult::Records(records) => assert_eq!(records.len(), 4),
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn issue_19_binary_persistence_reopen_wal_recovery_compaction_backup_restore() {
    use bson::{Binary, doc, spec::BinarySubtype};

    let database = TempDatabase::new("issue_19_persistence");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let payload_keep: Vec<u8> = (0u8..=255u8)
        .chain([0x00, 0xFF, 0x00, 0x80, 0xAA, 0x55])
        .collect();
    let payload_delete = vec![0x11, 0x22, 0x00, 0xFF];

    {
        let engine = WardrobeEngine::builder()
            .directory(&database.path)
            .open()
            .expect("engine should open");
        let cmd = Command::from_bson_slice(&encode_bson_doc(&doc! {
            "upsert": {
                "payload": {
                    "_id": "@resource:keep",
                    "name": "mesh.bin",
                    "contents": Binary {
                        subtype: BinarySubtype::UserDefined(0x83),
                        bytes: payload_keep.clone(),
                    }
                },
                "filter": { "Drawer": "resource" },
                "options": {},
            }
        }))
        .expect("bson upsert parse");
        engine.execute_command(cmd).expect("upsert keep");
    }

    let wal_bytes = fs::read(database.path.join(WAL_FILE_NAME)).expect("wal should exist");
    assert!(
        wal_bytes.windows(6).any(|w| w == b"\x00WDTX\x01"),
        "WAL must store binary transaction payloads natively"
    );
    assert!(
        wal_bytes
            .windows(payload_keep.len())
            .any(|w| w == payload_keep.as_slice()),
        "WAL must contain contiguous raw binary bytes rather than Base64"
    );

    let replay_dir = TempDatabase::new("issue_19_wal_replay");
    fs::create_dir_all(&replay_dir.path).expect("replay dir");
    fs::write(replay_dir.path.join(WAL_FILE_NAME), &wal_bytes).expect("seed wal");
    {
        let recovered = WardrobeEngine::builder()
            .directory(&replay_dir.path)
            .open()
            .expect("WAL recovery should replay binary transaction");
        let rec = read_typed_record(&recovered, OperationFilter::pointer("@resource:keep"))
            .expect("read recovered")
            .expect("recovered record must exist");
        assert_eq!(
            rec["contents"].as_binary().expect("binary"),
            &Binary {
                subtype: BinarySubtype::UserDefined(0x83),
                bytes: payload_keep.clone(),
            }
        );
    }

    {
        let ro = open_read_only(&replay_dir.path).expect("reopen ReadOnly after recovery");
        let rec = read_typed_record(&ro, OperationFilter::pointer("@resource:keep"))
            .expect("read only read")
            .expect("record exists in ReadOnly");
        assert_eq!(
            rec["contents"].as_binary().expect("binary"),
            &Binary {
                subtype: BinarySubtype::UserDefined(0x83),
                bytes: payload_keep.clone(),
            }
        );
    }

    let engine = WardrobeEngine::open(&storage_pool).expect("reopen ReadWrite");
    engine
        .create(CreateRequest::wardrobe("assets"))
        .expect("create db");
    engine
        .create(CreateRequest::bay("assets", "default"))
        .expect("create schema");
    engine
        .create(CreateRequest::drawer("assets", "default", "blobs"))
        .expect("create drawer");
    for (id, bytes, subtype) in [
        ("keep", payload_keep.clone(), BinarySubtype::UserDefined(0x83)),
        ("drop_me", payload_delete, BinarySubtype::Generic),
    ] {
        let cmd = Command::from_bson_slice(&encode_bson_doc(&doc! {
            "upsert": {
                "payload": {
                    "_id": id,
                    "contents": Binary { subtype, bytes }
                },
                "filter": { "Drawer": "assets/default/blobs" },
                "options": {},
            }
        }))
        .expect("parse");
        engine.execute_command(cmd).expect("upsert");
    }
    assert_eq!(
        engine
            .delete(
                OperationFilter::query_in("assets/default/blobs", json!({"_id": "drop_me"})),
                None::<OperationOptions>,
            )
            .expect("delete"),
        1
    );

    engine
        .compact(CompactRequest::drawer_with_mode(
            "assets/default/blobs",
            CompactMode::Vacuum,
        ))
        .expect("vacuum compaction should succeed");
    let after_compact =
        read_typed_records(&engine, OperationFilter::drawer("assets/default/blobs"))
            .expect("read after compact");
    assert_eq!(after_compact.len(), 1);
    assert_eq!(
        after_compact[0]["contents"].as_binary().expect("binary"),
        &Binary {
            subtype: BinarySubtype::UserDefined(0x83),
            bytes: payload_keep.clone(),
        }
    );

    let archive = engine
        .backup("assets/default/blobs")
        .expect("backup should succeed");
    engine
        .restore("assets/default/blobs_restored", archive)
        .expect("restore should succeed");
    let restored = read_typed_records(
        &engine,
        OperationFilter::drawer("assets/default/blobs_restored"),
    )
    .expect("read restored");
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0]["contents"].as_binary().expect("binary"),
        &Binary {
            subtype: BinarySubtype::UserDefined(0x83),
            bytes: payload_keep,
        }
    );
}

#[test]
fn issue_19_multi_megabyte_binary_resource_stored_contiguously() {
    use bson::{Binary, Bson, Document, doc, spec::BinarySubtype};

    let database = TempDatabase::new("issue_19_large_binary");
    let storage_pool = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_pool).expect("engine should open");

    let payload_size = 4 * 1024 * 1024;
    let mut large_payload = Vec::with_capacity(payload_size);
    for idx in 0..payload_size {
        let byte = if idx % 257 == 0 {
            0x00
        } else {
            ((idx.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8
        };
        large_payload.push(byte);
    }

    let upsert_bson = encode_bson_doc(&doc! {
        "upsert": {
            "payload": {
                "_id": "@resource:large_tex",
                "name": "albedo_4k.ktx2",
                "contents": Binary {
                    subtype: BinarySubtype::UserDefined(0x80),
                    bytes: large_payload.clone(),
                }
            },
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    });
    engine
        .execute_command(Command::from_bson_slice(&upsert_bson).expect("large bson upsert parse"))
        .expect("large bson upsert execute");

    let drw_size = fs::metadata(database.path.join("resource.drw"))
        .expect("resource.drw should exist")
        .len() as usize;
    assert!(
        drw_size >= payload_size && drw_size < payload_size + 256 * 1024,
        "expected compact contiguous storage near {payload_size} bytes, got {drw_size} bytes"
    );

    let read_res = engine
        .execute_command(
            Command::from_bson_slice(&encode_bson_doc(&doc! {
                "read": {
                    "filter": { "Pointer": "@resource:large_tex" },
                    "options": {},
                }
            }))
            .expect("large bson read parse"),
        )
        .expect("large bson read execute");

    let result_bson = read_res.to_bson_vec().expect("large result -> bson");
    let result_doc =
        Document::from_reader(&mut io::Cursor::new(&result_bson)).expect("valid result bson");
    let returned = result_doc
        .get_document("read")
        .expect("read")
        .get_document("Record")
        .expect("record")
        .get("contents");
    assert_eq!(
        returned,
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::UserDefined(0x80),
            bytes: large_payload,
        }))
    );
}

#[test]
fn issue_18_rust_client_supports_local_bson_and_rejects_remote_binary_explicitly() {
    use bson::{Binary, Bson, doc, spec::BinarySubtype};
    use std::net::TcpListener;

    let database = TempDatabase::new("issue_18_rust_client_bson");
    let target = database.path.to_string_lossy().into_owned();
    let client = WardrobeClient::open(&target).expect("local client should open");

    let payload_bytes: Vec<u8> = (0u8..=255u8).chain([0x00, 0xFF, 0x00]).collect();
    let upsert_doc = doc! {
        "upsert": {
            "payload": {
                "_id": "@resource:r1",
                "name": "sound.ogg",
                "contents": Binary {
                    subtype: BinarySubtype::UserDefined(0x80),
                    bytes: payload_bytes.clone(),
                },
                "ints": [1_i64, 2_i64, 3_i64],
            },
            "filter": { "Drawer": "resource" },
            "options": {},
        }
    };
    let upsert_res = client
        .execute_bson_document(upsert_doc)
        .expect("local execute_bson_document should succeed");
    assert!(upsert_res.contains_key("upsert"));

    let read_bytes = encode_bson_doc(&doc! {
        "read": {
            "filter": { "Pointer": "@resource:r1" },
            "options": {},
        }
    });
    let result_bytes = client
        .execute_bson(&read_bytes)
        .expect("local execute_bson should succeed");
    let result_doc = bson::Document::from_reader(&mut io::Cursor::new(&result_bytes))
        .expect("valid bson result");
    let record = result_doc
        .get_document("read")
        .expect("read")
        .get_document("Record")
        .expect("Record");
    assert_eq!(
        record.get("contents"),
        Some(&Bson::Binary(Binary {
            subtype: BinarySubtype::UserDefined(0x80),
            bytes: payload_bytes,
        }))
    );
    assert!(matches!(record.get("ints"), Some(Bson::Array(_))));
    client.close();

    WardrobeClient::open(&target)
        .expect("reopen ReadWrite to checkpoint WAL")
        .close();

    let ro_client =
        WardrobeClient::open_with_mode(&target, AccessMode::ReadOnly).expect("ro open");
    assert!(ro_client.execute_bson(&read_bytes).is_ok());
    let ro_err = ro_client
        .execute_bson(&encode_bson_doc(&doc! {
            "delete": {
                "filter": { "Pointer": "@resource:r1" },
                "options": {},
            }
        }))
        .expect_err("ReadOnly must reject BSON delete");
    assert!(
        ro_err
            .get_ref()
            .and_then(|err| err.downcast_ref::<AccessModeError>())
            .is_some()
    );
    assert!(ro_err.to_string().contains("ReadOnly"));
    ro_client.close();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("wardrobe://{}", listener.local_addr().unwrap());
    let accept_handle = thread::spawn(move || {
        let _ = listener.accept();
    });
    let remote = WardrobeClient::open(&uri).expect("remote client should connect");
    assert_eq!(
        remote
            .execute_bson(&read_bytes)
            .expect_err("remote execute_bson must return Unsupported")
            .kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        remote
            .execute_bson_document(doc! { "count": { "filter": { "Drawer": "resource" }, "options": {} } })
            .expect_err("remote execute_bson_document must return Unsupported")
            .kind(),
        ErrorKind::Unsupported
    );
    let binary_cmd = Command::Upsert {
        payload: wardrobe_embedded::DocumentValue::binary(vec![1, 2, 3]),
        filter: OperationFilter::drawer("resource"),
        options: OperationOptions::default(),
    };
    assert_eq!(
        remote
            .execute_command(binary_cmd)
            .expect_err("remote execute_command with binary must return Unsupported")
            .kind(),
        ErrorKind::Unsupported
    );
    remote.close();
    let _ = accept_handle.join();
}

fn document_value_from_json(value: serde_json::Value) -> wardrobe_embedded::DocumentValue {
    wardrobe_embedded::DocumentValue::from_json_value(value).expect("json should convert")
}

#[test]
fn command_document_values_round_trip_every_variant() {
    let count = || Command::Count {
        filter: OperationFilter::drawer("resource"),
        options: OperationOptions::default(),
    };
    let commands = vec![
        Command::Upsert {
            payload: document_value_from_json(json!({"_id": "r1", "name": "one"})),
            filter: OperationFilter::drawer("resource"),
            options: OperationOptions::new().atomic(true),
        },
        Command::Read {
            filter: OperationFilter::Many(vec![
                OperationFilter::drawer("resource"),
                OperationFilter::pointer("@resource:r1"),
            ]),
            options: OperationOptions::new().hydrate(false),
        },
        Command::Delete {
            filter: OperationFilter::pointer("@resource:r1"),
            options: OperationOptions::default(),
        },
        Command::Inspect {
            filter: OperationFilter::drawer("resource"),
            options: OperationOptions::default(),
        },
        count(),
        Command::Create(CreateRequest::wardrobe("assets")),
        Command::Alter(AlterRequest::schema_rule(
            "resource",
            "add",
            "index",
            "name",
            json!({"kind": "index"}),
        )),
        Command::Drop(wardrobe_embedded::DropRequest::drawer(
            "assets", "default", "resource",
        )),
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
            command: Box::new(count()),
        },
        Command::ExecuteInScope {
            scope: StorageScope::bay("assets", "default"),
            command: Box::new(count()),
        },
        Command::ExecuteForTenant {
            tenant_id: "blue_lava".to_string(),
            wardrobe_name: "assets".to_string(),
            bay_name: "default".to_string(),
            command: Box::new(count()),
        },
    ];

    for command in commands {
        let json_value: serde_json::Value =
            serde_json::from_slice(&command.to_json_vec().expect("command should encode"))
                .expect("command json should parse");
        let reparsed = Command::from_document_value(document_value_from_json(json_value))
            .unwrap_or_else(|error| panic!("{command:?} should round-trip: {error}"));
        assert_eq!(reparsed, command);
    }

    let none_filter = Command::from_document_value(document_value_from_json(
        json!({"count": {"filter": "None"}}),
    ))
    .expect("None filter should parse");
    assert_eq!(
        none_filter,
        Command::Count {
            filter: OperationFilter::None,
            options: OperationOptions::default(),
        }
    );
}

#[test]
fn command_document_values_reject_malformed_shapes() {
    let invalid = [
        json!("count"),
        json!({}),
        json!({"count": {"filter": {"Drawer": "a"}}, "read": {"filter": {"Drawer": "a"}}}),
        json!({"unknown": {}}),
        json!({"count": "not-an-object"}),
        json!({"count": {}}),
        json!({"count": {"filter": {"Drawer": "a"}, "extra": true}}),
        json!({"count": {"filter": {"Drawer": 7}}}),
        json!({"count": {"filter": {"Many": "not-an-array"}}}),
        json!({"count": {"filter": {"Unknown": "a"}}}),
        json!({"count": {"filter": 42}}),
        json!({"count": {"filter": {"Drawer": "a"}, "options": {"limit": "x"}}}),
        json!({"upsert": {"filter": {"Drawer": "a"}}}),
        json!({"upsert": {"payload": {}, "filter": {"Drawer": "a"}, "extra": 1}}),
        json!({"backup": {}}),
        json!({"backup": {"source_path": 1}}),
        json!({"backup": {"source_path": "a", "extra": 1}}),
        json!({"restore": {"destination_path": "a"}}),
        json!({"restore": {"destination_path": "a", "archive": "bad"}}),
        json!({"execute_for_tenant": {"tenant_id": "t"}}),
        json!({"execute_for_tenant": {"tenant_id": "t", "wardrobe_name": "d", "bay_name": "s", "command": {"count": {"filter": {"Drawer": "a"}}}, "extra": 1}}),
        json!({"execute": {"coordinate": "bad", "command": {}}}),
        json!({"execute_in_scope": {"command": {}}}),
        json!({"create": "bad"}),
    ];

    for value in invalid {
        assert!(
            Command::from_document_value(document_value_from_json(value.clone())).is_err(),
            "{value} should be rejected"
        );
    }
}

#[test]
fn command_results_convert_to_document_values_and_bson() {
    let database = TempDatabase::new("command_result_document_values");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    let mut results = vec![
        engine
            .execute_command(Command::Create(CreateRequest::wardrobe("assets")))
            .expect("create should succeed"),
        engine
            .execute_command(Command::Create(CreateRequest::bay("assets", "default")))
            .expect("schema should create"),
        engine
            .execute_command(Command::Upsert {
                payload: document_value_from_json(json!({"_id": "r1", "name": "one"})),
                filter: OperationFilter::drawer("assets/default/resource"),
                options: OperationOptions::default(),
            })
            .expect("upsert should succeed"),
        engine
            .execute_command(read_command(OperationFilter::drawer("assets/default/resource")))
            .expect("read should succeed"),
        engine
            .execute_command(Command::Inspect {
                filter: OperationFilter::drawer("assets/default/resource"),
                options: OperationOptions::default(),
            })
            .expect("inspect should succeed"),
        engine
            .execute_command(Command::Count {
                filter: OperationFilter::drawer("assets/default/resource"),
                options: OperationOptions::default(),
            })
            .expect("count should succeed"),
        engine
            .execute_command(Command::Alter(AlterRequest::schema_rule(
                "assets/default/resource",
                "add",
                "index",
                "name",
                json!({}),
            )))
            .expect("alter should succeed"),
        engine
            .execute_command(Command::Compact(CompactRequest::drawer_with_mode(
                "assets/default/resource",
                CompactMode::Vacuum,
            )))
            .expect("compact should succeed"),
        engine
            .execute_command(Command::Status(StatusRequest::Wardrobes))
            .expect("status should succeed"),
        engine
            .execute_command(Command::Delete {
                filter: OperationFilter::pointer("@assets/default/resource:r1"),
                options: OperationOptions::default(),
            })
            .expect("delete should succeed"),
    ];
    let backup = engine
        .execute_command(Command::Backup {
            source_path: "assets/default/resource".to_string(),
        })
        .expect("backup should succeed");
    if let CommandResult::Backup(archive) = &backup {
        results.push(
            engine
                .execute_command(Command::Restore {
                    destination_path: "assets/default/resource_copy".to_string(),
                    archive: archive.clone(),
                })
                .expect("restore should succeed"),
        );
    }
    results.push(backup);
    results.push(
        engine
            .execute_command(Command::Drop(wardrobe_embedded::DropRequest::drawer(
                "assets",
                "default",
                "resource_copy",
            )))
            .expect("drop should succeed"),
    );
    for command in [
        Command::Create(CreateRequest::wardrobe("scratch")),
        Command::Create(CreateRequest::bay("scratch", "main")),
        Command::Create(CreateRequest::drawer("scratch", "main", "note")),
        Command::Drop(wardrobe_embedded::DropRequest::drawer("scratch", "main", "note")),
        Command::Drop(wardrobe_embedded::DropRequest::drawer("scratch", "main", "note")),
        Command::Drop(wardrobe_embedded::DropRequest::bay("scratch", "main")),
        Command::Drop(wardrobe_embedded::DropRequest::bay("scratch", "main")),
        Command::Drop(wardrobe_embedded::DropRequest::wardrobe("scratch")),
        Command::Drop(wardrobe_embedded::DropRequest::wardrobe("scratch")),
    ] {
        results.push(
            engine
                .execute_command(command.clone())
                .unwrap_or_else(|error| panic!("{command:?} should succeed: {error}")),
        );
    }
    for invalid in [
        Command::Drop(wardrobe_embedded::DropRequest::wardrobe("bad\\name")),
        Command::Drop(wardrobe_embedded::DropRequest::bay("scratch", "bad\\name")),
        Command::Drop(wardrobe_embedded::DropRequest::drawer("scratch", "main", "bad\\name")),
    ] {
        assert!(engine.execute_command(invalid).is_err());
    }
    for permission in [
        Command::Grant(PermissionRequest::new("reader", "database")),
        Command::Revoke(PermissionRequest::new("reader", "database")),
    ] {
        if let Ok(result) = engine.execute_command(permission) {
            results.push(result);
        }
    }
    results.extend([
        CommandResult::Grant(json!({"granted": true})),
        CommandResult::Revoke(json!({"revoked": true})),
        CommandResult::Read(ReadResult::Pointers(vec!["@assets/default/resource:r1".to_string()])),
        CommandResult::Read(ReadResult::Exists(true)),
        CommandResult::Read(ReadResult::Record(None)),
        CommandResult::Inspect(wardrobe_embedded::InspectResult::Record(None)),
        CommandResult::Inspect(wardrobe_embedded::InspectResult::Query(vec![document_value_from_json(
            json!({"_id": "r1"}),
        )])),
    ]);

    for result in results {
        let document_value = result
            .to_document_value()
            .unwrap_or_else(|error| panic!("{result:?} should convert: {error}"));
        assert!(matches!(
            document_value,
            wardrobe_embedded::DocumentValue::Object(_)
        ));
        let bson = result.to_bson_document().expect("result should encode to bson");
        let reparsed = CommandResult::from_bson_document(bson).expect("bson should decode");
        assert_eq!(
            reparsed.to_json_vec().expect("json"),
            result.to_json_vec().expect("json")
        );
    }

    for invalid in [
        bson::doc! {"count": "x"},
        bson::doc! {"count": -1_i64},
        bson::doc! {"unknown": 1},
    ] {
        assert!(CommandResult::from_bson_document(invalid).is_err());
    }
    assert!(CommandResult::from_bson_document(bson::doc! {"count": 3_i32}).is_ok());
}

fn read_raw_records(engine: &WardrobeEngine, filter: OperationFilter) -> Vec<serde_json::Value> {
    match engine
        .read(filter, OperationOptions::new().hydrate(false))
        .expect("read should succeed")
    {
        ReadResult::Records(records) => records
            .into_iter()
            .map(|record| serde_json::to_value(record).expect("record should serialize"))
            .collect(),
        ReadResult::Record(record) => {
            vec![serde_json::to_value(record).expect("record should serialize")]
        }
        other => panic!("unexpected read result: {other:?}"),
    }
}

#[test]
fn array_object_ids_inline_link_update_or_create_children() {
    let database = TempDatabase::new("array_object_id_rule");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "@line_item:linked", "sku": "LINKED", "qty": 9}),
            OperationFilter::drawer("line_item"),
            None::<OperationOptions>,
        )
        .expect("linked line item should upsert");
    engine
        .upsert(
            json!({"_id": "@line_item:updated", "sku": "OLD", "qty": 1}),
            OperationFilter::drawer("line_item"),
            None::<OperationOptions>,
        )
        .expect("updated line item should upsert");

    engine
        .upsert(
            json!({
                "_id": "@order:o1",
                "tags": ["rush", "gift"],
                "line_items": [
                    {"_id": null, "sku": "NEW-NULL", "qty": 2},
                    {"_id": "", "sku": "NEW-EMPTY", "qty": 3},
                    {"sku": "INLINE", "qty": 4},
                    {"_id": "@line_item:linked"},
                    {"_id": "@line_item:updated", "sku": "NEW", "qty": 5}
                ]
            }),
            OperationFilter::drawer("order"),
            None::<OperationOptions>,
        )
        .expect("order should upsert");

    let order = read_raw_records(&engine, OperationFilter::pointer("@order:o1"))
        .pop()
        .expect("order should exist");
    assert_eq!(order["tags"], json!(["rush", "gift"]));
    let line_items = order["line_items"].as_array().expect("line items array");
    assert_eq!(line_items.len(), 5);
    let created: Vec<&str> = line_items[..2]
        .iter()
        .map(|value| value.as_str().expect("created element should be a pointer"))
        .collect();
    assert!(
        created
            .iter()
            .all(|pointer| pointer.starts_with("@line_item:"))
    );
    assert_ne!(created[0], created[1]);
    assert_eq!(line_items[2], json!({"sku": "INLINE", "qty": 4}));
    assert_eq!(line_items[3], "@line_item:linked");
    assert_eq!(line_items[4], "@line_item:updated");

    let children = read_raw_records(&engine, OperationFilter::drawer("line_item"));
    assert_eq!(children.len(), 4);
    let sku_for = |pointer: &str| {
        read_raw_records(&engine, OperationFilter::pointer(pointer))
            .pop()
            .expect("child should exist")["sku"]
            .clone()
    };
    assert_eq!(sku_for(created[0]), "NEW-NULL");
    assert_eq!(sku_for(created[1]), "NEW-EMPTY");
    assert_eq!(sku_for("@line_item:linked"), "LINKED");
    assert_eq!(sku_for("@line_item:updated"), "NEW");

    let hydrated = match engine
        .read(
            OperationFilter::pointer("@order:o1"),
            None::<OperationOptions>,
        )
        .expect("hydrated read should succeed")
    {
        ReadResult::Record(record) => serde_json::to_value(record).expect("serialize"),
        ReadResult::Records(mut records) => {
            serde_json::to_value(records.remove(0)).expect("serialize")
        }
        other => panic!("unexpected read result: {other:?}"),
    };
    assert_eq!(hydrated["line_items"][0]["sku"], "NEW-NULL");
    assert_eq!(hydrated["line_items"][3]["qty"], 9);
}

#[test]
fn inline_relationship_rule_keeps_identified_objects_in_the_parent() {
    let database = TempDatabase::new("inline_relationship_rule");
    let database_directory = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&database_directory).expect("engine should initialize");

    engine
        .upsert(
            json!({"_id": "@order:seed"}),
            OperationFilter::drawer("order"),
            None::<OperationOptions>,
        )
        .expect("seed order should upsert");
    engine
        .alter(AlterRequest::schema_rule(
            "order",
            "add",
            "relationship",
            "gift_wraps",
            json!({"type": "inline", "inline": true}),
        ))
        .expect("inline rule should save");

    let wraps = json!([
        {"_id": "@gift_wrap:gw1", "color": "red"},
        {"_id": null, "color": "blue"}
    ]);
    engine
        .upsert(
            json!({"_id": "@order:o2", "gift_wraps": wraps.clone()}),
            OperationFilter::drawer("order"),
            None::<OperationOptions>,
        )
        .expect("order with inline field should upsert");

    let order = read_raw_records(&engine, OperationFilter::pointer("@order:o2"))
        .pop()
        .expect("order should exist");
    assert_eq!(order["gift_wraps"], wraps);
    assert!(
        engine
            .read(
                OperationFilter::drawer("gift_wrap"),
                None::<OperationOptions>
            )
            .map(|result| matches!(result, ReadResult::Records(records) if records.is_empty()))
            .unwrap_or(true),
        "an inline field must not create a gift_wrap drawer"
    );
}

#[test]
fn engine_and_client_accept_bson_extjson_and_json_identically_across_all_intake_methods() {
    use wardrobe_embedded::bson::{Binary, Bson, Document, doc, spec::BinarySubtype};

    fn to_bson(doc: &Document) -> Vec<u8> {
        let mut out = Vec::new();
        doc.to_writer(&mut out).expect("encode bson");
        out
    }

    let mut doc_123 = doc! {
        "_id": "rec-bson",
        "kind": "artifact",
        "rank": 11_i64,
        "blob": Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![0x00, 0x7B, 0xFF],
        },
        "pad": "",
    };
    let pad = "z".repeat(123 - to_bson(&doc_123).len());
    doc_123.insert("pad", pad.clone());
    let bson_123 = to_bson(&doc_123);
    assert_eq!(bson_123.len(), 123);
    assert_eq!(bson_123[0], 0x7B);

    let mut ext_json_bytes = vec![0xEF, 0xBB, 0xBF, b' '];
    ext_json_bytes.extend_from_slice(
        serde_json::to_vec(&json!({
            "_id": "rec-ext",
            "kind": "artifact",
            "rank": { "$numberLong": "11" },
            "blob": { "$binary": { "base64": "AHv/", "subType": "00" } },
            "pad": pad,
        }))
        .unwrap()
        .as_slice(),
    );

    let std_json_str = serde_json::to_string(&json!({
        "_id": "rec-std",
        "kind": "artifact",
        "rank": 11,
        "blob": { "$binary": { "base64": "AHv/", "subType": "00" } },
        "pad": pad,
    }))
    .unwrap();

    let temp_db = common::TempDatabase::new("dual_bson_json_intake");
    let storage_dir = temp_db.path.clone();
    let engine = WardrobeEngine::open(&storage_dir.to_string_lossy()).expect("open engine");

    let filter_drawer_bson = to_bson(&doc! { "Drawer": "items" });
    let filter_drawer_json = br#"  {"Drawer":"items"} "#;

    engine
        .upsert(bson_123.as_slice(), filter_drawer_bson.as_slice(), None::<OperationOptions>)
        .expect("bson upsert");
    engine
        .upsert(ext_json_bytes.as_slice(), filter_drawer_json.as_slice(), None::<OperationOptions>)
        .expect("extjson upsert");
    engine
        .upsert_json(&std_json_str, "items", None::<OperationOptions>)
        .expect("json wrapper upsert");

    let query_bson = to_bson(&doc! {
        "Many": [
            { "Drawer": "items" },
            { "Query": { "kind": "artifact", "rank": 11_i64 } }
        ]
    });
    let query_extjson = br#"[{"Drawer":"items"},{"Query":{"kind":"artifact","rank":{"$numberInt":"11"}}}]"#;
    let query_stdjson = r#"["items", {"kind": "artifact", "rank": 11}]"#;

    let count_bson = engine.count(query_bson.as_slice(), None::<OperationOptions>).unwrap();
    let count_ext = engine.count(query_extjson.as_slice(), None::<OperationOptions>).unwrap();
    let count_std = engine.count_json(query_stdjson, None::<OperationOptions>).unwrap();
    assert_eq!(count_bson, 3);
    assert_eq!(count_ext, 3);
    assert_eq!(count_std, 3);

    let read_bson = engine.read(query_bson.as_slice(), None::<OperationOptions>).unwrap();
    let read_ext = engine.read(query_extjson.as_slice(), None::<OperationOptions>).unwrap();
    let read_std = engine.read_json(query_stdjson, None::<OperationOptions>).unwrap();
    assert_eq!(read_bson, read_ext);
    assert_eq!(read_bson, read_std);

    let ReadResult::Records(records) = read_bson else {
        panic!("expected records");
    };
    for record in &records {
        assert_eq!(record["kind"], "artifact");
        assert_eq!(record["rank"], 11);
        assert_eq!(record["pad"], pad);
        assert_eq!(record["blob"].as_binary().unwrap().bytes, vec![0x00, 0x7B, 0xFF]);
    }

    let inspect_bson = engine.inspect(filter_drawer_bson.as_slice(), None::<OperationOptions>).unwrap();
    let inspect_json = engine.inspect_json(r#"{"Drawer":"items"}"#, None::<OperationOptions>).unwrap();
    assert_eq!(inspect_bson, inspect_json);

    let exec_cmd = Command::Count {
        filter: OperationFilter::drawer("items"),
        options: OperationOptions::default(),
    };
    let exec_cmd_bson = exec_cmd.to_bson_vec().unwrap();
    let exec_cmd_json = exec_cmd.to_json_vec().unwrap();
    assert_eq!(engine.execute_bytes(&exec_cmd_bson).unwrap(), CommandResult::Count(3));
    assert_eq!(engine.execute_bytes(&exec_cmd_json).unwrap(), CommandResult::Count(3));
    assert_eq!(
        engine.execute_json(std::str::from_utf8(&exec_cmd_json).unwrap()).unwrap(),
        CommandResult::Count(3)
    );
    assert_eq!(
        CommandResult::from_bson_slice(&engine.execute_bson(&exec_cmd_json).unwrap()).unwrap(),
        CommandResult::Count(3)
    );

    let del_bson = to_bson(&doc! { "Pointer": "@items:rec-bson" });
    assert_eq!(engine.delete(del_bson.as_slice(), None::<OperationOptions>).unwrap().deleted, 1);
    assert_eq!(engine.delete_json(r#""@items:rec-ext""#, None::<OperationOptions>).unwrap().deleted, 1);
    assert_eq!(engine.count("items", None::<OperationOptions>).unwrap(), 1);

    assert!(engine.upsert(b"not-valid-payload".as_slice(), "items", None::<OperationOptions>).is_err());
    assert!(engine.read(b"not-valid-filter".as_slice(), None::<OperationOptions>).is_err());

    let _ = Bson::Null;
    drop(engine);

    let client = wardrobe_embedded::WardrobeClient::open(storage_dir.to_string_lossy()).expect("open client");
    assert_eq!(client.count(filter_drawer_bson.as_slice(), None::<OperationOptions>).unwrap(), 1);
    assert_eq!(client.count_json(r#"{"Drawer":"items"}"#, None::<OperationOptions>).unwrap(), 1);
    assert_eq!(client.execute_bytes(&exec_cmd_bson).unwrap(), CommandResult::Count(1));
    assert_eq!(client.execute_bytes(&exec_cmd_json).unwrap(), CommandResult::Count(1));
    client.close();
    let _ = fs::remove_dir_all(storage_dir);
}

#[test]
fn issue_2_embedded_and_client_compile_against_identical_public_api_types_and_signatures() {
    use std::any::TypeId;

    assert_eq!(TypeId::of::<wardrobe_client::Command>(), TypeId::of::<wardrobe_embedded::Command>());
    assert_eq!(TypeId::of::<wardrobe_client::CommandResult>(), TypeId::of::<wardrobe_embedded::CommandResult>());
    assert_eq!(TypeId::of::<wardrobe_client::BatchResult>(), TypeId::of::<wardrobe_embedded::BatchResult>());
    assert_eq!(TypeId::of::<wardrobe_client::TransactionResult>(), TypeId::of::<wardrobe_embedded::TransactionResult>());
    assert_eq!(TypeId::of::<wardrobe_client::TransactionStatus>(), TypeId::of::<wardrobe_embedded::TransactionStatus>());
    assert_eq!(TypeId::of::<wardrobe_client::OperationFilter>(), TypeId::of::<wardrobe_embedded::OperationFilter>());
    assert_eq!(TypeId::of::<wardrobe_client::OperationOptions>(), TypeId::of::<wardrobe_embedded::OperationOptions>());
    assert_eq!(TypeId::of::<wardrobe_client::DocumentValue>(), TypeId::of::<wardrobe_embedded::DocumentValue>());
    assert_eq!(TypeId::of::<wardrobe_client::ReadResult>(), TypeId::of::<wardrobe_embedded::ReadResult>());
    assert_eq!(TypeId::of::<wardrobe_client::UpsertResult>(), TypeId::of::<wardrobe_embedded::UpsertResult>());
    assert_eq!(TypeId::of::<wardrobe_client::DeleteResult>(), TypeId::of::<wardrobe_embedded::DeleteResult>());
    assert_eq!(TypeId::of::<wardrobe_client::InspectResult>(), TypeId::of::<wardrobe_embedded::InspectResult>());
    assert_eq!(TypeId::of::<wardrobe_client::CreateRequest>(), TypeId::of::<wardrobe_embedded::CreateRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::CreateResult>(), TypeId::of::<wardrobe_embedded::CreateResult>());
    assert_eq!(TypeId::of::<wardrobe_client::AlterRequest>(), TypeId::of::<wardrobe_embedded::AlterRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::DropRequest>(), TypeId::of::<wardrobe_embedded::DropRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::CompactRequest>(), TypeId::of::<wardrobe_embedded::CompactRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::StatusRequest>(), TypeId::of::<wardrobe_embedded::StatusRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::StorageInventory>(), TypeId::of::<wardrobe_embedded::StorageInventory>());
    assert_eq!(TypeId::of::<wardrobe_client::StorageCoordinate>(), TypeId::of::<wardrobe_embedded::StorageCoordinate>());
    assert_eq!(TypeId::of::<wardrobe_client::StorageScope>(), TypeId::of::<wardrobe_embedded::StorageScope>());
    assert_eq!(TypeId::of::<wardrobe_client::StorageLocator>(), TypeId::of::<wardrobe_embedded::StorageLocator>());
    assert_eq!(TypeId::of::<wardrobe_client::PermissionRequest>(), TypeId::of::<wardrobe_embedded::PermissionRequest>());
    assert_eq!(TypeId::of::<wardrobe_client::VacuumReport>(), TypeId::of::<wardrobe_embedded::VacuumReport>());
    assert_eq!(TypeId::of::<wardrobe_client::WalVerification>(), TypeId::of::<wardrobe_embedded::WalVerification>());
    assert_eq!(TypeId::of::<wardrobe_client::BackupArchive>(), TypeId::of::<wardrobe_embedded::BackupArchive>());
    assert_eq!(TypeId::of::<wardrobe_client::RestoreReport>(), TypeId::of::<wardrobe_embedded::RestoreReport>());
    assert_eq!(TypeId::of::<wardrobe_client::StorageDiagnosis>(), TypeId::of::<wardrobe_embedded::StorageDiagnosis>());
    assert_eq!(TypeId::of::<wardrobe_client::CheckReport>(), TypeId::of::<wardrobe_embedded::CheckReport>());

    #[allow(dead_code)]
    fn assert_canonical_surface_signatures(
        engine: &wardrobe_embedded::WardrobeEngine,
        embedded_client: &wardrobe_embedded::WardrobeClient,
        network_client: &wardrobe_client::WardrobeClient,
    ) -> io::Result<()> {
        macro_rules! verify_target {
            ($target:expr) => {{
                let _: UpsertResult = $target.upsert(json!({"_id": "1"}), "book", OperationOptions::default())?;
                let _: UpsertResult = $target.upsert_json(r#"{"_id":"1"}"#, "book", OperationOptions::default())?;
                let _: ReadResult = $target.read("book", OperationOptions::default())?;
                let _: ReadResult = $target.read_json(r#""book""#, OperationOptions::default())?;
                let _: usize = $target.count("book", OperationOptions::default())?;
                let _: usize = $target.count_json(r#""book""#, OperationOptions::default())?;
                let _: DeleteResult = $target.delete("@book:1", OperationOptions::default())?;
                let _: DeleteResult = $target.delete_json(r#""@book:1""#, OperationOptions::default())?;
                let _: wardrobe_embedded::InspectResult = $target.inspect("book", OperationOptions::default())?;
                let _: wardrobe_embedded::InspectResult = $target.inspect_json(r#""book""#, OperationOptions::default())?;
                let _: wardrobe_embedded::VacuumReport = $target.compact(CompactRequest::drawer("book"))?;
                let _: CreateResult = $target.create(CreateRequest::wardrobe("catalog"))?;
                let _: serde_json::Value = $target.alter(AlterRequest::relationship("book", "author", "person"))?;
                let _: serde_json::Value = $target.drop(wardrobe_embedded::DropRequest::wardrobe("catalog"))?;
                let archive: BackupArchive = $target.backup("catalog")?;
                let _: wardrobe_embedded::RestoreReport = $target.restore("catalog", archive)?;
                let _: serde_json::Value = $target.grant(PermissionRequest::new("alice", "catalog:r"))?;
                let _: serde_json::Value = $target.revoke(PermissionRequest::new("alice", "catalog:r"))?;
                let _: Vec<StorageInventory> = $target.status(StatusRequest::wardrobes())?;
                let _: Vec<String> = $target.status(StatusRequest::bays("catalog"))?;
                let _: Vec<StorageInventory> = $target.status(StatusRequest::drawers("catalog", "public"))?;
                let _: Vec<String> = $target.status(StatusRequest::tenants())?;
                let _: wardrobe_embedded::WalVerification = $target.status(StatusRequest::wal(Some("catalog")))?;
                let _: wardrobe_embedded::StorageDiagnosis = $target.status(StatusRequest::storage())?;
                let _: wardrobe_embedded::CheckReport = $target.status(StatusRequest::path("catalog"))?;
                let _: Vec<String> = $target.status(StatusRequest::drawer_names())?;
                let _: usize = $target.status(StatusRequest::cached_drawer_count())?;
                let _: serde_json::Value = $target.status(StatusRequest::Wardrobes)?;
                let _: CommandResult = $target.execute(
                    StorageCoordinate::new("t1", "catalog", "public"),
                    Command::Status(StatusRequest::Wardrobes),
                )?;
                let _: CommandResult = $target.execute_in_scope(
                    StorageScope::bay("catalog", "public"),
                    Command::Status(StatusRequest::Wardrobes),
                )?;
                let _: CommandResult = $target.execute_for_tenant(
                    "t1",
                    "catalog",
                    "public",
                    Command::Status(StatusRequest::Wardrobes),
                )?;
                let _: CommandResult = $target.execute_command(Command::Status(StatusRequest::Wardrobes))?;
                let _: CommandResult = $target.execute_bytes(br#"{"status":"Wardrobes"}"#)?;
                let _: CommandResult = $target.execute_json(r#"{"status":"Wardrobes"}"#)?;
                let _: wardrobe_client::BatchResult = $target.batch(Vec::new())?;
                let tx = $target.begin_transaction()?;
                let _: wardrobe_client::TransactionResult = tx.rollback()?;
            }};
        }

        verify_target!(engine);
        verify_target!(embedded_client);
        verify_target!(network_client);
        Ok(())
    }
    let _ = assert_canonical_surface_signatures;

    let db = TempDatabase::new("issue_2_parity");
    {
        let engine = WardrobeEngine::open(db.path.to_str().unwrap()).expect("engine open");
        engine.create(CreateRequest::wardrobe("catalog")).unwrap();
        engine.create(CreateRequest::bay("catalog", "public")).unwrap();
        engine.create(CreateRequest::drawer("catalog", "public", "book")).unwrap();

        let engine_wardrobes: Vec<StorageInventory> = engine.status(StatusRequest::wardrobes()).unwrap();
        let engine_bays: Vec<String> = engine.status(StatusRequest::bays("catalog")).unwrap();
        let engine_drawers: Vec<StorageInventory> =
            engine.status(StatusRequest::drawers("catalog", "public")).unwrap();
        assert_eq!(engine_wardrobes.len(), 1);
        assert_eq!(engine_wardrobes[0].name, "catalog");
        assert_eq!(engine_bays, vec!["public".to_string()]);
        assert_eq!(engine_drawers.len(), 1);
        assert_eq!(engine_drawers[0].name, "book");
        engine.close_checked().unwrap();
    }

    let client = WardrobeClient::open(db.path.to_str().unwrap()).expect("client open");
    let client_wardrobes: Vec<StorageInventory> = client.status(StatusRequest::wardrobes()).unwrap();
    let client_bays: Vec<String> = client.status(StatusRequest::bays("catalog")).unwrap();
    let client_drawers: Vec<StorageInventory> =
        client.status(StatusRequest::drawers("catalog", "public")).unwrap();
    assert_eq!(client_wardrobes.len(), 1);
    assert_eq!(client_wardrobes[0].name, "catalog");
    assert_eq!(client_bays, vec!["public".to_string()]);
    assert_eq!(client_drawers.len(), 1);
    assert_eq!(client_drawers[0].name, "book");
    client.close();
}

#[test]
fn issue_32_single_command_atomicity_rolls_back_nested_objects_on_parent_failure() {
    let database = TempDatabase::new("issue_32_single_cmd_nested_rollback");
    let engine =
        WardrobeEngine::open(&database.path.to_string_lossy()).expect("engine should initialize");

    engine
        .upsert(
            json!({ "_id": "u1", "email": "alice@example.com" }),
            OperationFilter::drawer("users"),
            None::<OperationOptions>,
        )
        .expect("seed user should upsert");
    engine
        .alter(AlterRequest::schema_rule(
            "users",
            "add",
            "constraint",
            "email",
            json!({ "type": "unique" }),
        ))
        .expect("unique constraint should be added");

    let error = engine
        .upsert(
            json!({
                "_id": "u2",
                "email": "alice@example.com",
                "profile": {
                    "_id": "@profiles:p2",
                    "bio": "should be rolled back"
                }
            }),
            OperationFilter::drawer("users"),
            None::<OperationOptions>,
        )
        .expect_err("duplicate email should fail parent upsert");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

    assert_eq!(
        engine
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        1
    );
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("profiles"),
                None::<OperationOptions>
            )
            .unwrap(),
        0
    );
    assert!(!database.path.join("profiles.drw").exists());
}

#[test]
fn issue_32_atomic_command_batch_commits_and_rolls_back_across_drawers() {
    let database = TempDatabase::new("issue_32_atomic_batch");
    let storage_dir = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_dir).expect("engine should initialize");

    engine
        .upsert(
            json!({ "_id": "u1", "email": "seed@example.com", "role": "member" }),
            OperationFilter::drawer("users"),
            None::<OperationOptions>,
        )
        .expect("seed user should upsert");
    engine
        .alter(AlterRequest::schema_rule(
            "users",
            "add",
            "constraint",
            "email",
            json!({ "type": "unique" }),
        ))
        .expect("unique constraint should register");

    let empty = engine.batch(Vec::new()).expect("empty batch should succeed");
    assert!(empty.results.is_empty());

    let committed = engine
        .batch(vec![
            Command::Upsert {
                payload: json!({
                    "_id": "u2",
                    "email": "bob@example.com",
                    "profile": { "_id": "@profiles:p2", "bio": "builder" }
                })
                .into(),
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
            Command::Read {
                filter: OperationFilter::pointer("@users:u2"),
                options: OperationOptions::default(),
            },
            Command::Count {
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
            Command::Inspect {
                filter: OperationFilter::drawer("profiles"),
                options: OperationOptions::default(),
            },
            Command::Upsert {
                payload: json!({
                    "_id": "ord1",
                    "owner": "@users:u2",
                    "total": 42
                })
                .into(),
                filter: OperationFilter::drawer("orders"),
                options: OperationOptions::default(),
            },
        ])
        .expect("valid atomic batch should commit");

    assert_eq!(committed.results.len(), 5);
    assert!(matches!(committed.results[0], CommandResult::Upsert(_)));
    let CommandResult::Read(ReadResult::Record(Some(ref read_u2))) = committed.results[1] else {
        panic!("expected hydrated user read inside batch");
    };
    assert_eq!(read_u2["email"], "bob@example.com");
    assert_eq!(read_u2["profile"]["bio"], "builder");
    assert_eq!(committed.results[2], CommandResult::Count(2));
    assert!(matches!(committed.results[3], CommandResult::Inspect(_)));
    assert!(matches!(committed.results[4], CommandResult::Upsert(_)));

    assert_eq!(
        engine
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        2
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("orders"), None::<OperationOptions>)
            .unwrap(),
        1
    );

    let failed = engine
        .batch(vec![
            Command::Upsert {
                payload: json!({
                    "_id": "u1",
                    "email": "seed@example.com",
                    "role": "mutated-before-rollback"
                })
                .into(),
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
            Command::Upsert {
                payload: json!({
                    "_id": "n1",
                    "label": "transient-drawer-record"
                })
                .into(),
                filter: OperationFilter::drawer("ephemeral"),
                options: OperationOptions::default(),
            },
            Command::Delete {
                filter: OperationFilter::pointer("@orders:ord1"),
                options: OperationOptions::default(),
            },
            Command::Upsert {
                payload: json!({
                    "_id": "u3",
                    "email": "bob@example.com"
                })
                .into(),
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
        ])
        .expect_err("duplicate email in 4th command must roll back entire batch");
    assert_eq!(failed.kind(), std::io::ErrorKind::InvalidData);

    let seed_after = read_record(&engine, OperationFilter::pointer("@users:u1"))
        .unwrap()
        .expect("u1 must remain intact");
    assert_eq!(seed_after["role"], "member");
    assert_eq!(
        engine
            .count(OperationFilter::drawer("users"), None::<OperationOptions>)
            .unwrap(),
        2
    );
    assert_eq!(
        engine
            .count(OperationFilter::drawer("orders"), None::<OperationOptions>)
            .unwrap(),
        1
    );
    assert_eq!(
        engine
            .count(
                OperationFilter::drawer("ephemeral"),
                None::<OperationOptions>
            )
            .unwrap(),
        0
    );
    assert!(!database.path.join("ephemeral.drw").exists());

    let nested_err = engine
        .batch(vec![Command::Batch {
            commands: Vec::new(),
        }])
        .expect_err("nested batch must be rejected");
    assert_eq!(nested_err.kind(), std::io::ErrorKind::InvalidInput);

    let admin_err = engine
        .batch(vec![Command::Create(CreateRequest::wardrobe("nope"))])
        .expect_err("non-data command inside batch must be rejected");
    assert_eq!(admin_err.kind(), std::io::ErrorKind::InvalidInput);

    engine.close_checked().expect("engine should finalize cleanly");

    let ro_engine = WardrobeEngine::builder()
        .directory(&storage_dir)
        .access_mode(AccessMode::ReadOnly)
        .open()
        .expect("read-only engine should open");

    let ro_batch = ro_engine
        .batch(vec![
            Command::Count {
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            },
            Command::Read {
                filter: OperationFilter::pointer("@users:u2"),
                options: OperationOptions::default(),
            },
        ])
        .expect("read-only batch should succeed on ReadOnly handle");
    assert_eq!(ro_batch.results[0], CommandResult::Count(2));

    let ro_write_err = ro_engine
        .batch(vec![Command::Upsert {
            payload: json!({ "_id": "u9", "email": "ro@example.com" }).into(),
            filter: OperationFilter::drawer("users"),
            options: OperationOptions::default(),
        }])
        .expect_err("mutating batch must be rejected on ReadOnly handle");
    assert!(ro_write_err.to_string().contains("ReadWrite"));

    let ro_tx_err = ro_engine
        .begin_transaction()
        .err()
        .expect("write transaction must be rejected on ReadOnly handle");
    assert!(ro_tx_err.to_string().contains("ReadWrite"));
}

#[test]
fn issue_32_batch_bson_and_wal_crash_recovery_replays_committed_multi_op_transaction() {
    use wardrobe_embedded::{Binary, BinarySubtype, DocumentMap, DocumentValue};

    let database = TempDatabase::new("issue_32_wal_batch_recovery");
    let storage_dir = database.path.to_string_lossy().into_owned();

    let mut blob_doc = DocumentMap::new();
    blob_doc.insert("_id".to_string(), DocumentValue::String("b1".to_string()));
    blob_doc.insert(
        "raw".to_string(),
        DocumentValue::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
        }),
    );

    let batch_cmd = Command::Batch {
        commands: vec![
            Command::Upsert {
                payload: DocumentValue::Object(blob_doc),
                filter: OperationFilter::drawer("blobs"),
                options: OperationOptions::default(),
            },
            Command::Upsert {
                payload: json!({ "_id": "m1", "blob": "@blobs:b1", "tag": "durable" }).into(),
                filter: OperationFilter::drawer("manifests"),
                options: OperationOptions::default(),
            },
        ],
    };

    let bson_bytes = batch_cmd.to_bson_vec().expect("batch should encode to BSON");
    let roundtrip = Command::from_bson_slice(&bson_bytes).expect("batch should decode from BSON");
    assert_eq!(roundtrip, batch_cmd);

    {
        let engine = WardrobeEngine::builder()
            .directory(&storage_dir)
            .wal_checkpoint_thresholds(64 * 1024 * 1024, 10_000)
            .open()
            .expect("engine should open");
        let result = engine
            .execute_bytes(&bson_bytes)
            .expect("BSON batch should commit");
        let CommandResult::Batch(batch_res) = result else {
            panic!("expected Batch result");
        };
        assert_eq!(batch_res.results.len(), 2);
        drop(engine);
    }

    assert!(database.path.join(".wal").exists());
    for file in [
        "blobs.drw",
        "blobs_index.drw",
        "blobs_meta.drw",
        "manifests.drw",
        "manifests_index.drw",
        "manifests_meta.drw",
    ] {
        let path = database.path.join(file);
        if path.exists() {
            fs::remove_file(path).expect("simulate missing drawer files before crash recovery");
        }
    }

    let recovered = WardrobeEngine::open(&storage_dir).expect("WAL recovery should succeed");
    let ReadResult::Record(Some(manifest)) = recovered
        .read(
            OperationFilter::pointer("@manifests:m1"),
            None::<OperationOptions>,
        )
        .unwrap()
    else {
        panic!("manifest must be recovered from committed batch WAL");
    };
    assert_eq!(manifest["tag"], "durable");
    assert_eq!(
        manifest["blob"]["raw"].as_binary().unwrap().bytes,
        vec![0xDE, 0xAD, 0xBE, 0xEF]
    );
}

#[test]
fn issue_32_interactive_transactions_isolation_commit_rollback_drop_and_conflict() {
    use wardrobe_embedded::InspectResult;
    let database = TempDatabase::new("issue_32_interactive_tx");
    let storage_dir = database.path.to_string_lossy().into_owned();
    let engine = WardrobeEngine::open(&storage_dir).expect("engine should initialize");

    engine
        .upsert(
            json!({ "_id": "acct1", "balance": 100 }),
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .expect("seed account should upsert");
    engine
        .alter(AlterRequest::schema_rule(
            "accounts",
            "add",
            "constraint",
            "code",
            json!({ "type": "unique" }),
        ))
        .expect("unique constraint should add");

    let tx = engine
        .begin_transaction()
        .expect("begin_transaction should succeed");
    let tx_id = tx.transaction_id().to_string();

    tx.upsert(
        json!({
            "_id": "acct2",
            "code": "A2",
            "balance": 250,
            "owner": { "_id": "@owners:o2", "name": "Cara" }
        }),
        OperationFilter::drawer("accounts"),
        None::<OperationOptions>,
    )
    .expect("tx upsert should succeed");
    tx.upsert(
        json!({ "_id": "acct1", "code": "A1", "balance": 50 }),
        OperationFilter::drawer("accounts"),
        None::<OperationOptions>,
    )
    .expect("tx update should succeed");

    let inside_read = tx
        .read(OperationFilter::pointer("@accounts:acct2"), None::<OperationOptions>)
        .expect("read-your-own-writes inside tx should succeed");
    let ReadResult::Record(Some(acct2)) = inside_read else {
        panic!("expected acct2 inside tx");
    };
    assert_eq!(acct2["balance"], 250);
    assert_eq!(acct2["owner"]["name"], "Cara");
    assert_eq!(
        tx.count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        2
    );

    assert_eq!(
        engine
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        1
    );
    let outside_acct1 = read_record(&engine, OperationFilter::pointer("@accounts:acct1"))
        .unwrap()
        .expect("acct1 exists outside tx");
    assert_eq!(outside_acct1["balance"], 100);

    let failed_step = tx
        .upsert(
            json!({
                "_id": "acct3",
                "code": "A2",
                "owner": { "_id": "@owners:o3", "name": "should-undo-in-staging" }
            }),
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .expect_err("duplicate code inside tx should fail cleanly");
    assert_eq!(failed_step.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        tx.count(OperationFilter::drawer("owners"), None::<OperationOptions>)
            .unwrap(),
        1
    );

    let committed = tx.commit().expect("tx commit should succeed");
    assert_eq!(committed.transaction_id, tx_id);
    assert_eq!(committed.status, wardrobe_embedded::TransactionStatus::Committed);

    assert_eq!(
        engine
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        2
    );
    let committed_acct1 = read_record(&engine, OperationFilter::pointer("@accounts:acct1"))
        .unwrap()
        .unwrap();
    assert_eq!(committed_acct1["balance"], 50);

    let reuse_err = engine
        .execute_command(Command::CommitTransaction {
            transaction_id: tx_id.clone(),
        })
        .expect_err("re-committing closed transaction must fail");
    assert_eq!(reuse_err.kind(), std::io::ErrorKind::NotFound);

    let tx_rollback = engine.begin_transaction().unwrap();
    tx_rollback
        .upsert(
            json!({ "_id": "acct_rb", "code": "RB", "balance": 999 }),
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .unwrap();
    let rb = tx_rollback.rollback().expect("rollback should succeed");
    assert_eq!(rb.status, wardrobe_embedded::TransactionStatus::RolledBack);
    assert_eq!(
        engine
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        2
    );

    {
        let tx_drop = engine.begin_transaction().unwrap();
        tx_drop
            .delete(OperationFilter::pointer("@accounts:acct2"), None::<OperationOptions>)
            .unwrap();
        assert_eq!(
            tx_drop
                .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
                .unwrap(),
            1
        );
    }
    assert_eq!(
        engine
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        2
    );

    let tx_a = engine.begin_transaction().unwrap();
    let tx_b = engine.begin_transaction().unwrap();
    tx_a.upsert(
        json!({ "_id": "acct_a", "code": "CA", "balance": 10 }),
        OperationFilter::drawer("accounts"),
        None::<OperationOptions>,
    )
    .unwrap();
    tx_b.upsert(
        json!({ "_id": "acct_b", "code": "CB", "balance": 20 }),
        OperationFilter::drawer("accounts"),
        None::<OperationOptions>,
    )
    .unwrap();
    tx_a.commit().expect("first concurrent tx commits");
    let conflict = tx_b
        .commit()
        .expect_err("second concurrent tx must fail with conflict");
    assert_eq!(conflict.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(
        engine
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        3
    );

    let scoped_tx = engine
        .begin_transaction_in_scope(StorageScope::drawer("tenant_tx"))
        .expect("scoped tx should start");
    scoped_tx
        .upsert(
            json!({ "_id": "item1", "name": "Scoped" }),
            OperationFilter::drawer("items"),
            None::<OperationOptions>,
        )
        .unwrap();
    scoped_tx.commit().expect("scoped tx should commit");

    let scoped_count = engine
        .execute_in_scope(
            StorageScope::drawer("tenant_tx"),
            Command::Count {
                filter: OperationFilter::drawer("items"),
                options: OperationOptions::default(),
            },
        )
        .unwrap();
    assert_eq!(scoped_count, CommandResult::Count(1));

    drop(engine);

    let client =
        wardrobe_embedded::WardrobeClient::open(&storage_dir).expect("embedded client opens");
    let client_tx = client.begin_transaction().expect("client tx starts");
    assert!(!client_tx.transaction_id().is_empty());
    client_tx
        .upsert_json(
            r#"{"_id":"acct_c","code":"CC","balance":77}"#,
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .unwrap();
    let read_c = client_tx
        .read_json(r#""@accounts:acct_c""#, None::<OperationOptions>)
        .unwrap();
    assert!(matches!(read_c, ReadResult::Record(Some(_))));
    let read_all = client_tx
        .read(OperationFilter::drawer("accounts"), None::<OperationOptions>)
        .unwrap();
    assert!(matches!(read_all, ReadResult::Records(ref recs) if recs.len() == 4));
    assert_eq!(
        client_tx
            .count_json(r#"{"Drawer":"accounts"}"#, None::<OperationOptions>)
            .unwrap(),
        4
    );
    let insp = client_tx
        .inspect(OperationFilter::drawer("accounts"), None::<OperationOptions>)
        .unwrap();
    assert!(matches!(insp, InspectResult::Drawer(_)));
    let insp_j = client_tx
        .inspect_json(r#"{"Drawer":"accounts"}"#, None::<OperationOptions>)
        .unwrap();
    assert!(matches!(insp_j, InspectResult::Drawer(_)));
    client_tx
        .upsert(
            json!([
                {"_id": "bulk1", "code": "B1", "balance": 1},
                {"_id": "bulk2", "code": "B2", "balance": 2}
            ]),
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .unwrap();
    client_tx
        .delete_json(r#""@accounts:bulk2""#, None::<OperationOptions>)
        .unwrap();
    client_tx
        .delete(
            OperationFilter::query_in("accounts", json!({"code": "B1"})),
            None::<OperationOptions>,
        )
        .unwrap();
    client_tx.commit().expect("client tx commits");
    assert_eq!(
        client
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        4
    );

    let client_tx_rb = client
        .begin_transaction_in_scope(StorageScope::drawer("client_ns"))
        .unwrap();
    client_tx_rb
        .upsert(
            json!({"_id": "x1", "name": "discard"}),
            OperationFilter::drawer("things"),
            None::<OperationOptions>,
        )
        .unwrap();
    let rb_res = client_tx_rb.rollback().unwrap();
    assert_eq!(rb_res.status, wardrobe_embedded::TransactionStatus::RolledBack);

    {
        let client_tx_drop = client.begin_transaction().unwrap();
        client_tx_drop
            .upsert(
                json!({"_id": "drop1", "code": "DR1", "balance": 0}),
                OperationFilter::drawer("accounts"),
                None::<OperationOptions>,
            )
            .unwrap();
    }
    assert_eq!(
        client
            .count(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        4
    );
    client.close_checked().unwrap();

    let engine2 = WardrobeEngine::open(&storage_dir).unwrap();
    let tx_json = engine2.begin_transaction().unwrap();
    tx_json
        .upsert_json(
            r#"{"_id":"acct_j","code":"JJ","balance":5}"#,
            OperationFilter::drawer("accounts"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert!(matches!(
        tx_json
            .read_json(r#""@accounts:acct_j""#, None::<OperationOptions>)
            .unwrap(),
        ReadResult::Record(Some(_))
    ));
    assert_eq!(
        tx_json
            .count_json(r#"{"Drawer":"accounts"}"#, None::<OperationOptions>)
            .unwrap(),
        5
    );
    assert!(matches!(
        tx_json
            .inspect(OperationFilter::drawer("accounts"), None::<OperationOptions>)
            .unwrap(),
        InspectResult::Drawer(_)
    ));
    assert!(matches!(
        tx_json
            .inspect_json(r#"{"Drawer":"accounts"}"#, None::<OperationOptions>)
            .unwrap(),
        InspectResult::Drawer(_)
    ));
    assert_eq!(
        tx_json
            .delete_json(r#""@accounts:acct_j""#, None::<OperationOptions>)
            .unwrap()
            .deleted,
        1
    );
    tx_json.commit().unwrap();

    engine2
        .create(CreateRequest::wardrobe("tx_db"))
        .expect("create wardrobe");
    engine2
        .create(CreateRequest::bay("tx_db", "tx_bay"))
        .expect("create bay");
    let db_tx = engine2
        .begin_transaction_in_scope(StorageScope::wardrobe("tx_db"))
        .unwrap();
    db_tx
        .upsert(
            json!({"_id": "d1", "val": 1}),
            OperationFilter::drawer("docs"),
            None::<OperationOptions>,
        )
        .unwrap();
    db_tx.commit().unwrap();

    let schema_tx = engine2
        .begin_transaction_in_scope(StorageScope::bay("tx_db", "tx_bay"))
        .unwrap();
    schema_tx
        .upsert(
            json!({"_id": "s1", "val": 2}),
            OperationFilter::drawer("docs"),
            None::<OperationOptions>,
        )
        .unwrap();
    schema_tx.commit().unwrap();
    assert_eq!(
        engine2
            .execute_in_scope(
                StorageScope::bay("tx_db", "tx_bay"),
                Command::Count {
                    filter: OperationFilter::drawer("docs"),
                    options: OperationOptions::default(),
                },
            )
            .unwrap(),
        CommandResult::Count(1)
    );
    engine2.close_checked().unwrap();
}
