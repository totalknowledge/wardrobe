//! Drawers without a bay: `wardrobe//drawer` addresses a drawer stored directly
//! within its wardrobe, alongside the existing `wardrobe/bay/drawer` form.

mod common;

use common::TempDatabase;
use serde_json::json;
use std::path::Path;
use wardrobe_embedded::wrdb_lib::registry::CatalogRegistry;
use wardrobe_embedded::{
    AlterRequest, Command, CommandResult, CompactRequest, CreateRequest, DropRequest,
    InspectResult, OperationFilter, OperationOptions, PermissionRequest, ReadResult, StatusRequest,
    StorageCoordinate, StorageInventory, StorageScope, UpsertResult, WardrobeEngine,
};

fn open(database: &TempDatabase) -> WardrobeEngine {
    WardrobeEngine::open(&database.path.to_string_lossy()).expect("engine should open")
}

fn upsert(engine: &WardrobeEngine, drawer: &str, payload: serde_json::Value) -> Vec<String> {
    let UpsertResult::Pointers(pointers) = engine
        .upsert(
            payload,
            OperationFilter::drawer(drawer),
            None::<OperationOptions>,
        )
        .expect("upsert should succeed");
    pointers
}

fn execute_upsert(engine: &WardrobeEngine, drawer: &str, payload: serde_json::Value) {
    engine
        .execute_command(Command::Upsert {
            payload: payload.into(),
            filter: OperationFilter::drawer(drawer),
            options: OperationOptions::default(),
        })
        .expect("command upsert should succeed");
}

fn read(engine: &WardrobeEngine, filter: impl Into<OperationFilter>) -> Vec<serde_json::Value> {
    read_with(engine, filter, OperationOptions::default())
}

fn read_with(
    engine: &WardrobeEngine,
    filter: impl Into<OperationFilter>,
    options: OperationOptions,
) -> Vec<serde_json::Value> {
    match engine
        .read(filter.into(), options)
        .expect("read should succeed")
    {
        ReadResult::Records(records) => records
            .into_iter()
            .map(|record| record.to_json_value().expect("record should convert"))
            .collect(),
        other => panic!("expected records, got {other:?}"),
    }
}

fn count(engine: &WardrobeEngine, drawer: &str) -> usize {
    engine
        .count(OperationFilter::drawer(drawer), None::<OperationOptions>)
        .expect("count should succeed")
}

fn names(inventories: &[StorageInventory]) -> Vec<&str> {
    inventories
        .iter()
        .map(|inventory| inventory.name.as_str())
        .collect()
}

fn registry(database: &TempDatabase) -> CatalogRegistry {
    CatalogRegistry::load_from_root(&database.path).expect("catalog should load")
}

fn drawer_files_exist(directory: &Path, drawer: &str) -> bool {
    directory.join(format!("{drawer}.drw")).is_file()
        && directory.join(format!("{drawer}_index.drw")).is_file()
}

#[test]
fn explicit_creation_stores_drawer_directly_in_wardrobe() {
    let database = TempDatabase::new("top_level_explicit_create");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();

    engine
        .create(CreateRequest::drawer("garden", "", "flowers"))
        .expect("empty bay should create a top-level drawer");
    engine
        .create(CreateRequest::drawer("garden", None, "trees"))
        .expect("absent bay should create a top-level drawer");

    let wardrobe_path = database.path.join("garden");
    assert!(drawer_files_exist(&wardrobe_path, "flowers"));
    assert!(drawer_files_exist(&wardrobe_path, "trees"));
    assert!(!wardrobe_path.join("default").exists());

    let catalog = registry(&database);
    assert!(catalog.contains_drawer("garden", "", "flowers"));
    assert!(catalog.contains_drawer("garden", "", "trees"));
    assert!(catalog.schema_names("garden").is_empty());

    let bays: Vec<String> = engine.status(StatusRequest::bays("garden")).unwrap();
    assert!(
        bays.is_empty(),
        "the absent bay must not be listed as a bay"
    );
    let drawers = engine
        .status(StatusRequest::drawers("garden", None))
        .unwrap();
    assert_eq!(names(&drawers), vec!["flowers", "trees"]);
    assert_eq!(
        engine.status(StatusRequest::drawers("garden", "")).unwrap(),
        drawers
    );

    let structural = read(&engine, OperationFilter::drawer("garden//"));
    assert_eq!(structural.len(), 2);
    assert_eq!(structural[0]["name"], "flowers");

    assert!(
        engine
            .create(CreateRequest::drawer("missing", "", "flowers"))
            .is_err(),
        "a top-level drawer still requires a registered wardrobe"
    );
    assert!(engine.create(CreateRequest::bay("garden", "")).is_err());
    assert!(engine.drop(DropRequest::bay("garden", "")).is_err());
}

#[test]
fn implicit_creation_registers_top_level_drawer_without_registering_a_bay() {
    let database = TempDatabase::new("top_level_implicit_create");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();

    execute_upsert(
        &engine,
        "garden//flowers",
        json!({"_id": "rose", "petals": 5}),
    );

    assert!(drawer_files_exist(&database.path.join("garden"), "flowers"));
    let catalog = registry(&database);
    assert!(catalog.contains_drawer("garden", "", "flowers"));
    assert!(catalog.schema_names("garden").is_empty());
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden//flowers")),
        vec![json!({"_id": "rose", "petals": 5})]
    );
}

#[test]
fn top_level_drawers_persist_across_reopen() {
    let database = TempDatabase::new("top_level_reopen");
    {
        let engine = open(&database);
        engine.create(CreateRequest::wardrobe("garden")).unwrap();
        engine
            .create(CreateRequest::drawer("garden", None, "flowers"))
            .unwrap();
        let pointers = upsert(
            &engine,
            "garden//flowers",
            json!({"_id": "rose", "petals": 5}),
        );
        assert_eq!(pointers, vec!["@garden//flowers:rose".to_string()]);
        engine.close_checked().unwrap();
    }

    let engine = open(&database);
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden//flowers")),
        vec![json!({"_id": "rose", "petals": 5})]
    );
    match engine
        .read(
            OperationFilter::pointer("@garden//flowers:rose"),
            None::<OperationOptions>,
        )
        .expect("pointer read should succeed")
    {
        ReadResult::Record(Some(record)) => {
            assert_eq!(record.to_json_value().unwrap()["petals"], 5);
        }
        other => panic!("expected a record, got {other:?}"),
    }
    let drawers = engine
        .status(StatusRequest::drawers("garden", None))
        .unwrap();
    assert_eq!(names(&drawers), vec!["flowers"]);
    assert_eq!(drawers[0].record_count, 1);
    let drawer_names: Vec<String> = engine.status(StatusRequest::drawer_names()).unwrap();
    assert!(drawer_names.contains(&"garden//flowers".to_string()));
}

#[test]
fn top_level_drawers_support_data_and_structural_operations() {
    let database = TempDatabase::new("top_level_operations");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "flowers"))
        .unwrap();

    for (id, color) in [("rose", "red"), ("tulip", "yellow"), ("iris", "blue")] {
        upsert(
            &engine,
            "garden//flowers",
            json!({"_id": id, "color": color}),
        );
    }
    upsert(
        &engine,
        "garden//flowers",
        json!({"_id": "rose", "color": "white"}),
    );
    assert_eq!(count(&engine, "garden//flowers"), 3);
    assert_eq!(
        read(
            &engine,
            OperationFilter::query_in("garden//flowers", json!({"color": "white"}))
        ),
        vec![json!({"_id": "rose", "color": "white"})]
    );

    engine
        .alter(AlterRequest::schema_rule(
            "garden//flowers",
            "add",
            "index",
            "color",
            json!({"kind": "index"}),
        ))
        .expect("index should be added to a top-level drawer");
    assert_eq!(
        read(
            &engine,
            OperationFilter::query_in("garden//flowers", json!({"color": "blue"}))
        ),
        vec![json!({"_id": "iris", "color": "blue"})]
    );
    engine
        .drop(DropRequest::schema_rule(
            "garden//flowers",
            "index",
            "color",
            json!({"kind": "index"}),
        ))
        .expect("index should be dropped from a top-level drawer");

    assert_eq!(
        engine
            .delete(
                OperationFilter::pointer("@garden//flowers:tulip"),
                None::<OperationOptions>,
            )
            .unwrap()
            .deleted,
        1
    );
    assert_eq!(count(&engine, "garden//flowers"), 2);

    match engine
        .inspect(
            OperationFilter::drawer("garden//flowers"),
            None::<OperationOptions>,
        )
        .expect("inspect should succeed")
    {
        InspectResult::Drawer(metrics) => {
            assert_eq!(metrics.path, "garden//flowers");
            assert_eq!(metrics.record_count, 2);
            assert!(metrics.data_bytes > 0);
        }
        other => panic!("expected drawer metrics, got {other:?}"),
    }

    let report = engine
        .status(StatusRequest::path("garden//flowers"))
        .expect("status path should accept an absent bay");
    assert_eq!(report.kind, "drawer");
    assert_eq!(report.path, "garden//flowers");
    assert!(report.entries.iter().all(|entry| entry.exists));

    let compacted = engine
        .compact(CompactRequest::drawer("garden//flowers"))
        .expect("compaction should succeed");
    assert!(compacted.bytes_reclaimed > 0 || compacted.records_rewritten > 0);
    assert_eq!(count(&engine, "garden//flowers"), 2);

    engine
        .drop(DropRequest::drawer("garden", None, "flowers"))
        .expect("top-level drawer should drop");
    assert!(!database.path.join("garden").join("flowers.drw").exists());
    assert!(!registry(&database).contains_drawer("garden", "", "flowers"));
    assert!(registry(&database).contains_database("garden"));
}

#[test]
fn same_drawer_name_at_top_level_and_in_bays_does_not_collide() {
    let database = TempDatabase::new("top_level_same_name");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();
    engine
        .create(CreateRequest::bay("garden", "flowers"))
        .unwrap();
    engine
        .create(CreateRequest::bay("garden", "default"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "flowers"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "flowers", "flowers"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "default", "flowers"))
        .unwrap();

    upsert(
        &engine,
        "garden//flowers",
        json!({"_id": "a", "where": "top"}),
    );
    upsert(
        &engine,
        "garden/flowers/flowers",
        json!({"_id": "a", "where": "bay"}),
    );
    upsert(
        &engine,
        "garden/default/flowers",
        json!({"_id": "a", "where": "default"}),
    );

    assert_eq!(
        read(&engine, OperationFilter::drawer("garden//flowers")),
        vec![json!({"_id": "a", "where": "top"})]
    );
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden/flowers/flowers")),
        vec![json!({"_id": "a", "where": "bay"})]
    );
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden/default/flowers")),
        vec![json!({"_id": "a", "where": "default"})]
    );

    // The bay named "flowers" is still listed structurally, distinct from the
    // top-level drawer of the same name.
    let bay_listing = read(&engine, OperationFilter::drawer("garden/flowers"));
    assert_eq!(bay_listing.len(), 1);
    assert_eq!(bay_listing[0]["name"], "flowers");

    let catalog = registry(&database);
    assert!(catalog.contains_drawer("garden", "", "flowers"));
    assert!(catalog.contains_drawer("garden", "flowers", "flowers"));
    assert!(catalog.contains_drawer("garden", "default", "flowers"));
    assert_eq!(
        catalog.schema_names("garden"),
        vec!["default".to_string(), "flowers".to_string()]
    );

    engine
        .drop(DropRequest::drawer("garden", "", "flowers"))
        .unwrap();
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden/flowers/flowers")),
        vec![json!({"_id": "a", "where": "bay"})]
    );
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden/default/flowers")),
        vec![json!({"_id": "a", "where": "default"})]
    );
}

#[test]
fn existing_default_bay_drawers_are_not_relocated() {
    let database = TempDatabase::new("top_level_default_bay_compat");
    {
        let engine = open(&database);
        engine.create(CreateRequest::wardrobe("garden")).unwrap();
        engine
            .create(CreateRequest::bay("garden", "default"))
            .unwrap();
        engine
            .create(CreateRequest::drawer("garden", "default", "plants"))
            .unwrap();
        upsert(&engine, "garden/default/plants", json!({"_id": "basil"}));
        engine.close_checked().unwrap();
    }

    let engine = open(&database);
    let default_bay = database.path.join("garden").join("default");
    assert!(drawer_files_exist(&default_bay, "plants"));
    assert!(!database.path.join("garden").join("plants.drw").exists());
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden/default/plants")),
        vec![json!({"_id": "basil"})]
    );
    let bays: Vec<String> = engine.status(StatusRequest::bays("garden")).unwrap();
    assert_eq!(bays, vec!["default".to_string()]);
    assert!(
        engine
            .status(StatusRequest::drawers("garden", None))
            .unwrap()
            .is_empty(),
        "drawers in a named default bay are not top-level drawers"
    );
}

#[test]
fn relationships_resolve_between_top_level_and_bay_drawers() {
    let database = TempDatabase::new("top_level_relationships");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();
    engine
        .create(CreateRequest::bay("garden", "catalog"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "plants"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "catalog", "plant_types"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "beds"))
        .unwrap();

    engine
        .alter(AlterRequest::relationship(
            "garden//plants",
            "plantType",
            "garden/catalog/plant_types",
        ))
        .expect("top-level drawer should relate to a bay drawer");
    engine
        .alter(AlterRequest::relationship(
            "garden/catalog/plant_types",
            "favoriteBed",
            "garden//beds",
        ))
        .expect("bay drawer should relate to a top-level drawer");

    upsert(
        &engine,
        "garden//beds",
        json!({"_id": "bed1", "label": "North"}),
    );
    upsert(
        &engine,
        "garden/catalog/plant_types",
        json!({"_id": "nasturtium", "name": "Nasturtium", "favoriteBed": {"_id": "bed1"}}),
    );
    upsert(
        &engine,
        "garden//plants",
        json!({"_id": "p1", "plantType": {"_id": "nasturtium"}, "quantity": 3}),
    );

    let plants = read_with(
        &engine,
        OperationFilter::drawer("garden//plants"),
        OperationOptions::new().hydrate(true),
    );
    assert_eq!(plants.len(), 1);
    assert_eq!(plants[0]["plantType"]["name"], "Nasturtium");
    assert_eq!(plants[0]["plantType"]["favoriteBed"]["label"], "North");

    let types = read_with(
        &engine,
        OperationFilter::drawer("garden/catalog/plant_types"),
        OperationOptions::new().hydrate(true),
    );
    assert_eq!(types[0]["favoriteBed"]["label"], "North");
}

#[test]
fn backup_and_restore_cover_top_level_drawers() {
    let database = TempDatabase::new("top_level_backup_restore");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();
    engine.create(CreateRequest::bay("garden", "beds")).unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "flowers"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "beds", "flowers"))
        .unwrap();
    upsert(&engine, "garden//flowers", json!({"_id": "rose"}));
    upsert(&engine, "garden/beds/flowers", json!({"_id": "tulip"}));

    let drawer_archive = engine
        .backup("garden//flowers")
        .expect("top-level drawer backup should succeed");
    assert_eq!(drawer_archive.scope, "drawer");
    assert_eq!(drawer_archive.source_path, "garden//flowers");
    engine
        .restore("garden//flowers_copy", drawer_archive)
        .expect("top-level drawer restore should succeed");
    assert!(drawer_files_exist(
        &database.path.join("garden"),
        "flowers_copy"
    ));
    assert!(registry(&database).contains_drawer("garden", "", "flowers_copy"));
    assert_eq!(
        read(&engine, OperationFilter::drawer("garden//flowers_copy")),
        vec![json!({"_id": "rose"})]
    );

    let wardrobe_archive = engine.backup("garden").expect("wardrobe backup");
    assert!(
        wardrobe_archive
            .files
            .iter()
            .any(|file| file.path == "flowers.drw")
    );
    engine
        .restore("orchard", wardrobe_archive)
        .expect("wardrobe restore should succeed");
    let catalog = registry(&database);
    assert!(catalog.contains_drawer("orchard", "", "flowers"));
    assert!(catalog.contains_drawer("orchard", "", "flowers_copy"));
    assert!(catalog.contains_drawer("orchard", "beds", "flowers"));
    assert_eq!(catalog.schema_names("orchard"), vec!["beds".to_string()]);
    assert_eq!(
        read(&engine, OperationFilter::drawer("orchard//flowers")),
        vec![json!({"_id": "rose"})]
    );
    assert_eq!(
        read(&engine, OperationFilter::drawer("orchard/beds/flowers")),
        vec![json!({"_id": "tulip"})]
    );
}

#[test]
fn transactions_commit_and_roll_back_top_level_drawers() {
    let database = TempDatabase::new("top_level_transactions");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();

    let scoped = engine
        .begin_transaction_in_scope(StorageScope::bay("garden", ""))
        .expect("an absent bay scope should begin a transaction");
    scoped
        .upsert(
            json!({"_id": "rose"}),
            OperationFilter::drawer("flowers"),
            None::<OperationOptions>,
        )
        .unwrap();
    scoped.commit().unwrap();
    assert!(drawer_files_exist(&database.path.join("garden"), "flowers"));
    assert!(registry(&database).contains_drawer("garden", "", "flowers"));
    assert_eq!(count(&engine, "garden//flowers"), 1);

    let rolled_back = engine
        .begin_transaction_in_scope(StorageScope::bay("garden", ""))
        .unwrap();
    rolled_back
        .upsert(
            json!({"_id": "tulip"}),
            OperationFilter::drawer("flowers"),
            None::<OperationOptions>,
        )
        .unwrap();
    rolled_back.rollback().unwrap();
    assert_eq!(
        engine
            .execute_in_scope(
                StorageScope::bay("garden", ""),
                Command::Count {
                    filter: OperationFilter::drawer("flowers"),
                    options: OperationOptions::default(),
                },
            )
            .unwrap(),
        CommandResult::Count(1)
    );
}

#[test]
fn scoped_and_coordinate_execution_route_absent_bay_to_wardrobe() {
    let database = TempDatabase::new("top_level_scopes");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();
    engine
        .create(CreateRequest::wardrobe("acme/garden"))
        .unwrap();
    engine
        .create(CreateRequest::drawer("garden", "", "flowers"))
        .unwrap();

    engine
        .execute_in_scope(
            StorageScope::bay("garden", ""),
            Command::Upsert {
                payload: json!({"_id": "rose"}).into(),
                filter: OperationFilter::drawer("flowers"),
                options: OperationOptions::default(),
            },
        )
        .expect("scoped upsert should route to the wardrobe directory");
    assert_eq!(count(&engine, "garden//flowers"), 1);

    let unregistered = engine.execute_in_scope(
        StorageScope::bay("garden", ""),
        Command::Count {
            filter: OperationFilter::drawer("missing"),
            options: OperationOptions::default(),
        },
    );
    assert!(unregistered.is_err(), "catalog validation still applies");

    engine
        .execute(
            StorageCoordinate::new("acme", "garden", ""),
            Command::Upsert {
                payload: json!({"_id": "fern"}).into(),
                filter: OperationFilter::drawer("plants"),
                options: OperationOptions::default(),
            },
        )
        .expect("a coordinate without a bay should route to the wardrobe directory");
    assert!(drawer_files_exist(
        &database.path.join("acme").join("garden"),
        "plants"
    ));
    assert!(registry(&database).contains_drawer("acme/garden", "", "plants"));
}

#[test]
fn null_bay_in_structured_commands_means_absent_bay() {
    let database = TempDatabase::new("top_level_null_bay");
    let engine = open(&database);
    engine.create(CreateRequest::wardrobe("garden")).unwrap();

    let create = Command::from_json_str(
        r#"{"create":{"Drawer":{"wardrobe_name":"garden","bay_name":null,"drawer_name":"flowers"}}}"#,
    )
    .expect("null bay should parse");
    assert_eq!(
        create,
        Command::Create(CreateRequest::drawer("garden", "", "flowers"))
    );
    engine.execute_command(create).unwrap();
    assert!(drawer_files_exist(&database.path.join("garden"), "flowers"));

    let bson_command = Command::from_bson_document(wardrobe_embedded::bson::doc! {
        "status": { "Drawers": { "wardrobe_name": "garden", "bay_name": wardrobe_embedded::Bson::Null } }
    })
    .expect("null bay should parse from BSON");
    assert_eq!(
        bson_command,
        Command::Status(StatusRequest::drawers("garden", None).into_request())
    );

    let mut scoped_json: serde_json::Value = serde_json::from_slice(
        &Command::ExecuteInScope {
            scope: StorageScope::bay("garden", ""),
            command: Box::new(Command::Count {
                filter: OperationFilter::drawer("flowers"),
                options: OperationOptions::default(),
            }),
        }
        .to_json_vec()
        .unwrap(),
    )
    .unwrap();
    scoped_json["execute_in_scope"]["scope"]["Bay"]["bay"] = serde_json::Value::Null;
    let scoped =
        Command::from_json_str(&scoped_json.to_string()).expect("null scope bay should parse");
    assert_eq!(
        engine.execute_command(scoped).unwrap(),
        CommandResult::Count(0)
    );

    let drop = Command::from_json_str(
        r#"{"drop":{"Drawer":{"wardrobe_name":"garden","bay_name":null,"drawer_name":"flowers"}}}"#,
    )
    .unwrap();
    engine.execute_command(drop).unwrap();
    assert!(!database.path.join("garden").join("flowers.drw").exists());
}

#[test]
fn permissions_accept_top_level_drawer_scopes() {
    let database = TempDatabase::new("top_level_permissions");
    let engine = open(&database);
    engine
        .create(CreateRequest::user(
            json!({"username": "alice", "password": "pw"}),
        ))
        .unwrap();
    let granted = engine
        .grant(PermissionRequest::new("alice", "garden//flowers:RU"))
        .expect("permission scope should accept an absent bay");
    assert_eq!(granted["permission_scope"], "garden//flowers:ru");
    assert!(
        engine
            .grant(PermissionRequest::new("alice", "garden///flowers:r"))
            .is_err()
    );
}
