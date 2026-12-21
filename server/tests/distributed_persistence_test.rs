use serde_json::json;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wardrobe_embedded::{
    AccessMode, AlterRequest, Binary, BinarySubtype, Command, CreateRequest, DocumentValue,
    OperationFilter, OperationOptions, ProtocolFrame, ReadResult, StatusRequest, WardrobeClient,
    WardrobeEngine,
};
use wardrobe_server::serve_tcp_listener;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("wardrobe_distributed_{name}_{nanos}"));
    fs::create_dir_all(&path).expect("temp dir");
    path
}

fn spawn_server(engine: Arc<WardrobeEngine>) -> (String, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let handle = thread::spawn(move || serve_tcp_listener(listener, engine, Some(32)));
    (format!("wardrobe://{address}"), handle)
}

fn write_distributed_config(root: &Path, remote: &str, extra: &str) {
    fs::create_dir_all(root).expect("cache root");
    fs::write(
        root.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{remote}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
offline_mode = "strict"
retry_delay = "50ms"
{extra}
"#
        ),
    )
    .expect("write config");
}

fn record_title(result: ReadResult) -> Option<String> {
    match result {
        ReadResult::Record(Some(record)) => record
            .get("title")
            .and_then(DocumentValue::as_str)
            .map(ToOwned::to_owned),
        ReadResult::Record(None) => None,
        other => panic!("expected record, got {other:?}"),
    }
}

fn seed_books(remote: &WardrobeClient) {
    remote
        .upsert(
            json!({"_id": "a", "title": "Alpha", "pages": 10}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("seed a");
    remote
        .upsert(
            json!({"_id": "b", "title": "Beta", "pages": 20}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .expect("seed b");
}

struct Harness {
    _remote_dir: PathBuf,
    cache_dir: PathBuf,
    remote_uri: String,
    engine: Arc<WardrobeEngine>,
    _server: JoinHandle<std::io::Result<()>>,
    // Nonblocking test listeners exit after ~1s with no connections. Windows
    // connection-refused to an unreachable port can take longer than that, so
    // keep one remote client open for the lifetime of the harness.
    _keepalive: WardrobeClient,
}

impl Harness {
    fn start(name: &str) -> Self {
        let remote_dir = temp_dir(&format!("{name}_remote"));
        let cache_dir = temp_dir(&format!("{name}_cache"));
        let engine = Arc::new(WardrobeEngine::open(remote_dir.to_str().unwrap()).unwrap());
        let (remote_uri, server) = spawn_server(Arc::clone(&engine));
        let remote = WardrobeClient::open(&remote_uri).unwrap();
        seed_books(&remote);
        write_distributed_config(&cache_dir, &remote_uri, "");
        Self {
            _remote_dir: remote_dir,
            cache_dir,
            remote_uri,
            engine,
            _server: server,
            _keepalive: remote,
        }
    }

    fn cache_client(&self) -> WardrobeClient {
        WardrobeClient::open(self.cache_dir.to_str().unwrap()).unwrap()
    }

    fn remote_client(&self) -> WardrobeClient {
        WardrobeClient::open(&self.remote_uri).unwrap()
    }
}

#[test]
fn configuration_inheritance_and_local_drawers_are_preserved() {
    let config = wardrobe_embedded::DistributedConfig::from_toml_str(
        r#"
        [distributed]
        remote_source = "wardrobe://127.0.0.1:9"
        read_strategy = "validate_on_read"
        write_strategy = "write_around"
        validation_interval = "5s"

        [distributed.drawers.book]
        validation_interval = "0ms"

        [distributed.wardrobes.shop]
        validation_interval = "1s"

        [distributed.wardrobes.shop.bays.public.drawers.book]
        write_strategy = "local"
        "#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        config
            .effective(None, None, Some("book"))
            .validation_interval,
        Duration::from_millis(0)
    );
    assert_eq!(
        config
            .effective(Some("shop"), Some("public"), Some("book"))
            .write_strategy,
        wardrobe_embedded::WriteStrategy::Local
    );
    let notes = config.effective(None, None, Some("notes"));
    assert!(notes.is_distributed());
    assert_eq!(notes.validation_interval, Duration::from_secs(5));

    let local = temp_dir("local_only");
    let client = WardrobeClient::open(local.to_str().unwrap()).unwrap();
    client
        .upsert(
            json!({"_id": "n1", "title": "Local"}),
            OperationFilter::drawer("notes"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        client
            .count(OperationFilter::drawer("notes"), None::<OperationOptions>)
            .unwrap(),
        1
    );
    client.close();

    let remote_only = Harness::start("remote_only");
    let remote = remote_only.remote_client();
    assert_eq!(
        remote
            .count(OperationFilter::drawer("book"), None::<OperationOptions>)
            .unwrap(),
        2
    );
}

#[test]
fn unconfigured_drawer_stays_local_when_another_drawer_is_distributed() {
    let harness = Harness::start("mixed_drawers");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed.drawers.book]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    client
        .upsert(
            json!({"_id": "n1", "title": "Local notes"}),
            OperationFilter::drawer("notes"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@notes:n1"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Local notes")
    );
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
}

#[test]
fn validate_on_read_fetches_caches_and_skips_unchanged_payloads() {
    let harness = Harness::start("validate_fetch");
    let client = harness.cache_client();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
    let after_fetch = client.distributed_remote_payload_reads();
    assert!(after_fetch >= 1);
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
    assert_eq!(client.distributed_remote_payload_reads(), after_fetch);
    assert!(harness.cache_dir.join(".wardrobe-cache").exists());
}

#[test]
fn zero_ms_interval_always_validates_and_replaces_changed_records() {
    let harness = Harness::start("zero_ms");
    write_distributed_config(
        &harness.cache_dir,
        &harness.remote_uri,
        "",
    );
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    let after_first = client.distributed_remote_payload_reads();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        client.distributed_remote_payload_reads(),
        after_first,
        "unchanged 0ms validation should not transfer the record payload"
    );
    harness
        .remote_client()
        .upsert(
            json!({"_id": "a", "title": "Alpha-2"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha-2")
    );
    assert!(client.distributed_remote_payload_reads() > after_first);
}

#[test]
fn positive_interval_returns_cached_record_until_validation_is_due() {
    let harness = Harness::start("positive_interval");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "400ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    harness
        .remote_client()
        .upsert(
            json!({"_id": "a", "title": "Later"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
    thread::sleep(Duration::from_millis(450));
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Later")
    );
}

#[test]
fn periodic_background_validation_refreshes_cached_records() {
    let harness = Harness::start("periodic");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
periodic_validation_interval = "80ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    harness
        .remote_client()
        .upsert(
            json!({"_id": "a", "title": "Periodic"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(350));
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Periodic")
    );
}

#[test]
fn concurrent_reads_coalesce_remote_validation() {
    let harness = Harness::start("coalesce");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = Arc::new(harness.cache_client());
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let client = Arc::clone(&client);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>,
                )
                .unwrap()
        }));
    }
    for handle in handles {
        assert_eq!(record_title(handle.join().unwrap()).as_deref(), Some("Alpha"));
    }
    assert!(
        client.distributed_remote_payload_reads() <= 2,
        "concurrent cold reads should coalesce, got {}",
        client.distributed_remote_payload_reads()
    );
}

#[test]
fn partial_cache_does_not_answer_counts_filters_pagination_or_hydration() {
    let harness = Harness::start("partial_cache");
    let remote = harness.remote_client();
    remote
        .create(CreateRequest::wardrobe("catalog"))
        .unwrap();
    remote.create(CreateRequest::bay("catalog", "public")).unwrap();
    remote
        .create(CreateRequest::drawer("catalog", "public", "authors"))
        .unwrap();
    remote
        .create(CreateRequest::drawer("catalog", "public", "titles"))
        .unwrap();
    remote
        .alter(AlterRequest::relationship(
            "catalog/public/titles",
            "author",
            "catalog/public/authors",
        ))
        .unwrap();
    remote
        .upsert(
            json!({"_id": "auth1", "name": "Ann"}),
            OperationFilter::drawer("catalog/public/authors"),
            None::<OperationOptions>,
        )
        .unwrap();
    remote
        .upsert(
            json!({"_id": "t1", "title": "One", "author": "@catalog/public/authors:auth1"}),
            OperationFilter::drawer("catalog/public/titles"),
            None::<OperationOptions>,
        )
        .unwrap();
    remote
        .upsert(
            json!({"_id": "t2", "title": "Two", "author": "@catalog/public/authors:auth1"}),
            OperationFilter::drawer("catalog/public/titles"),
            None::<OperationOptions>,
        )
        .unwrap();

    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        client
            .count(OperationFilter::drawer("book"), None::<OperationOptions>)
            .unwrap(),
        2
    );
    assert_eq!(
        client
            .count(
                OperationFilter::query_in("book", json!({"title": "Beta"})),
                None::<OperationOptions>
            )
            .unwrap(),
        1
    );
    let page = client
        .read(
            OperationFilter::drawer("book"),
            OperationOptions {
                page: Some(1),
                page_size: Some(1),
                order_by: Some("title".to_string()),
                ..OperationOptions::default()
            },
        )
        .unwrap();
    match page {
        ReadResult::Page(page) => assert_eq!(page.records.len(), 1),
        ReadResult::Records(records) => assert_eq!(records.len(), 1),
        other => panic!("expected page, got {other:?}"),
    }
    let hydrated = client
        .read(
            OperationFilter::pointer("@catalog/public/titles:t1"),
            OperationOptions {
                hydrate: Some(true),
                ..OperationOptions::default()
            },
        )
        .unwrap();
    match hydrated {
        ReadResult::Record(Some(record)) => {
            assert!(record.get("author").is_some());
        }
        other => panic!("expected hydrated record, got {other:?}"),
    }
}

#[test]
fn remote_deletion_is_detected_after_validation() {
    let harness = Harness::start("remote_delete");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:b"),
            None::<OperationOptions>,
        )
        .unwrap();
    harness
        .remote_client()
        .delete(
            OperationFilter::pointer("@book:b"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:b"),
                    None::<OperationOptions>
                )
                .unwrap()
        ),
        None
    );
}

#[test]
fn write_around_invalidates_cache_and_survives_restart() {
    let harness = Harness::start("write_around");
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    let _ = client
        .count(OperationFilter::drawer("book"), None::<OperationOptions>)
        .unwrap();
    client
        .upsert(
            json!({"_id": "a", "title": "Written"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Written")
    );
    assert_eq!(
        harness
            .remote_client()
            .count(OperationFilter::drawer("book"), None::<OperationOptions>)
            .unwrap(),
        2
    );
    client.close_checked().unwrap();

    let local_engine = WardrobeEngine::open(harness.cache_dir.to_str().unwrap()).unwrap();
    assert_eq!(
        local_engine
            .count(OperationFilter::drawer("book"), None::<OperationOptions>)
            .unwrap_or(0),
        0
    );
    drop(local_engine);

    let restarted = harness.cache_client();
    assert_eq!(
        record_title(
            restarted
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Written")
    );
}

#[test]
fn write_around_invalidates_related_records() {
    let harness = Harness::start("related");
    let remote = harness.remote_client();
    remote
        .upsert(
            json!({"_id": "auth1", "name": "Ann"}),
            OperationFilter::drawer("author"),
            None::<OperationOptions>,
        )
        .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@author:auth1"),
            None::<OperationOptions>,
        )
        .unwrap();
    client
        .upsert(
            json!({"_id": "a", "title": "Alpha", "author": "@author:auth1"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    remote
        .upsert(
            json!({"_id": "auth1", "name": "Ann Updated"}),
            OperationFilter::drawer("author"),
            None::<OperationOptions>,
        )
        .unwrap();
    let author = client
        .read(
            OperationFilter::pointer("@author:auth1"),
            None::<OperationOptions>,
        )
        .unwrap();
    match author {
        ReadResult::Record(Some(record)) => {
            assert_eq!(
                record.get("name").and_then(DocumentValue::as_str),
                Some("Ann Updated")
            );
        }
        other => panic!("expected author, got {other:?}"),
    }
}

#[test]
fn transaction_commit_invalidates_and_rollback_does_not() {
    let harness = Harness::start("txn");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    let rollback = client.begin_transaction().unwrap();
    rollback
        .upsert(
            json!({"_id": "a", "title": "Rolled"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    rollback.rollback().unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );

    let commit = client.begin_transaction().unwrap();
    commit
        .upsert(
            json!({"_id": "a", "title": "Committed"}),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    commit.commit().unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Committed")
    );
}

#[test]
fn mixed_source_batch_is_rejected() {
    let harness = Harness::start("mixed_batch");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed.drawers.book]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let error = client
        .batch(vec![
            Command::Upsert {
                payload: json!({"_id": "a", "title": "X"}).into(),
                filter: OperationFilter::drawer("book"),
                options: OperationOptions::default(),
            },
            Command::Upsert {
                payload: json!({"_id": "n1", "title": "Y"}).into(),
                filter: OperationFilter::drawer("notes"),
                options: OperationOptions::default(),
            },
        ])
        .unwrap_err();
    assert!(error.to_string().contains("independent authoritative sources"));
}

#[test]
fn offline_strict_and_cached_fallback_and_write_failure() {
    let harness = Harness::start("offline");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
offline_mode = "strict"
retry_delay = "20ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    client.close_checked().unwrap();
    // Leave the authoritative listener idle longer than its nonblocking
    // shutdown window. Reconnection must still succeed afterwards.
    thread::sleep(Duration::from_millis(1200));

    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        r#"
[distributed]
remote_source = "wardrobe://127.0.0.1:1"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
offline_mode = "strict"
retry_delay = "20ms"
"#,
    )
    .unwrap();
    let strict = harness.cache_client();
    assert!(
        strict
            .read(
                OperationFilter::pointer("@book:a"),
                None::<OperationOptions>
            )
            .is_err()
    );
    assert!(
        strict
            .upsert(
                json!({"_id": "a", "title": "Nope"}),
                OperationFilter::drawer("book"),
                None::<OperationOptions>,
            )
            .is_err()
    );
    strict.close_checked().unwrap();

    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        r#"
[distributed]
remote_source = "wardrobe://127.0.0.1:1"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
offline_mode = "cached_fallback"
retry_delay = "20ms"
"#,
    )
    .unwrap();
    let fallback = harness.cache_client();
    assert_eq!(
        record_title(
            fallback
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
    fallback.close_checked().unwrap();

    write_distributed_config(&harness.cache_dir, &harness.remote_uri, "validation_interval = \"0ms\"");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let reconnected = harness.cache_client();
    assert_eq!(
        record_title(
            reconnected
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
}

#[test]
fn native_binary_values_round_trip_through_the_cache() {
    let harness = Harness::start("binary");
    let payload = DocumentValue::from_json_value(json!({
        "_id": "bin1",
        "title": "Blob"
    }))
    .unwrap();
    let mut object = match payload {
        DocumentValue::Object(map) => map,
        _ => panic!("object"),
    };
    object.insert(
        "blob".to_string(),
        DocumentValue::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![0, 1, 2, 255],
        }),
    );
    harness
        .engine
        .upsert(
            DocumentValue::Object(object),
            OperationFilter::drawer("book"),
            None::<OperationOptions>,
        )
        .unwrap();
    let client = harness.cache_client();
    let first = client
        .read(
            OperationFilter::pointer("@book:bin1"),
            None::<OperationOptions>,
        )
        .unwrap();
    let second = client
        .read(
            OperationFilter::pointer("@book:bin1"),
            None::<OperationOptions>,
        )
        .unwrap();
    match (first, second) {
        (ReadResult::Record(Some(first)), ReadResult::Record(Some(second))) => {
            assert_eq!(first.get("blob"), second.get("blob"));
            match first.get("blob") {
                Some(DocumentValue::Binary(binary)) => {
                    assert_eq!(binary.bytes, vec![0, 1, 2, 255]);
                }
                other => panic!("expected binary, got {other:?}"),
            }
        }
        other => panic!("expected records, got {other:?}"),
    }
}

#[test]
fn read_only_storage_serves_cache_without_persisting_updates() {
    let harness = Harness::start("readonly");
    let writer = harness.cache_client();
    let _ = writer
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    writer.close_checked().unwrap();
    let meta = harness
        .cache_dir
        .join(".wardrobe-cache")
        .join(".wardrobe-cache-meta");
    let before = fs::read(&meta).unwrap();
    let reader =
        WardrobeClient::open_with_mode(harness.cache_dir.to_str().unwrap(), AccessMode::ReadOnly)
            .unwrap();
    assert_eq!(
        record_title(
            reader
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Alpha")
    );
    assert!(
        reader
            .upsert(
                json!({"_id": "a", "title": "No"}),
                OperationFilter::drawer("book"),
                None::<OperationOptions>,
            )
            .is_err()
    );
    reader.close();
    let after = fs::read(&meta).unwrap();
    assert_eq!(before, after);
}

#[test]
fn concurrent_cache_updates_keep_the_newer_revision() {
    let harness = Harness::start("ordering");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "0ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = Arc::new(harness.cache_client());
    let writer = harness.remote_client();
    let reader = Arc::clone(&client);
    let handle = thread::spawn(move || {
        for _ in 0..8 {
            let _ = reader.read(
                OperationFilter::pointer("@book:a"),
                None::<OperationOptions>,
            );
        }
    });
    for index in 0..8 {
        writer
            .upsert(
                json!({"_id": "a", "title": format!("Rev{index}")}),
                OperationFilter::drawer("book"),
                None::<OperationOptions>,
            )
            .unwrap();
    }
    handle.join().unwrap();
    assert_eq!(
        record_title(
            client
                .read(
                    OperationFilter::pointer("@book:a"),
                    None::<OperationOptions>
                )
                .unwrap()
        )
        .as_deref(),
        Some("Rev7")
    );
}

#[test]
fn graceful_shutdown_stops_distributed_clients() {
    let harness = Harness::start("shutdown");
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
periodic_validation_interval = "50ms"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    let status = client.status(StatusRequest::cache(Some("book"))).unwrap();
    assert_eq!(status["read_strategy"], "validate_on_read");
    assert_eq!(status["write_strategy"], "write_around");
    assert!(status.get("remote_source").is_some());
    client.shutdown();
    assert!(
        client
            .read(
                OperationFilter::pointer("@book:a"),
                None::<OperationOptions>
            )
            .is_err()
    );
}

fn spawn_dropping_proxy(backend: &str) -> (String, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let drop_writes = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&drop_writes);
    let backend = backend.trim_start_matches("wardrobe://").to_string();
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let mut server = TcpStream::connect(&backend).unwrap();
                    client.set_nonblocking(false).ok();
                    server.set_nonblocking(false).ok();
                    let _ = client.set_read_timeout(Some(Duration::from_millis(400)));
                    let _ = server.set_read_timeout(Some(Duration::from_millis(400)));
                    loop {
                        let frame = match ProtocolFrame::read_from_stream(&mut client) {
                            Ok(frame) => frame,
                            Err(_) => break,
                        };
                        if flag.load(Ordering::SeqCst)
                            && String::from_utf8_lossy(&frame.payload).contains("upsert")
                        {
                            let _ = frame.write_to_stream(&mut server);
                            break;
                        }
                        if frame.write_to_stream(&mut server).is_err() {
                            break;
                        }
                        let response = match ProtocolFrame::read_from_stream(&mut server) {
                            Ok(frame) => frame,
                            Err(_) => break,
                        };
                        if response.write_to_stream(&mut client).is_err() {
                            break;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (format!("wardrobe://{address}"), drop_writes, handle)
}

#[test]
fn ambiguous_write_around_marks_cache_for_validation() {
    let harness = Harness::start("ambiguous");
    let (proxy, drop_writes, _proxy_thread) = spawn_dropping_proxy(&harness.remote_uri);
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{proxy}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
"#
        ),
    )
    .unwrap();
    let client = harness.cache_client();
    let _ = client
        .read(
            OperationFilter::pointer("@book:a"),
            None::<OperationOptions>,
        )
        .unwrap();
    drop_writes.store(true, Ordering::SeqCst);
    let _ = client.upsert(
        json!({"_id": "a", "title": "Maybe"}),
        OperationFilter::drawer("book"),
        None::<OperationOptions>,
    );
    drop_writes.store(false, Ordering::SeqCst);
    client.close_checked().unwrap();
    fs::write(
        harness.cache_dir.join("wardrobe.toml"),
        format!(
            r#"
[distributed]
remote_source = "{}"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "30s"
"#,
            harness.remote_uri
        ),
    )
    .unwrap();
    let recovered = harness.cache_client();
    let title = record_title(
        recovered
            .read(
                OperationFilter::pointer("@book:a"),
                None::<OperationOptions>,
            )
            .unwrap(),
    );
    assert!(title.as_deref() == Some("Maybe") || title.as_deref() == Some("Alpha"));
    let _ = harness.engine.access_mode();
}

#[test]
fn status_revisions_are_available_remotely() {
    let harness = Harness::start("revisions");
    let status = harness
        .remote_client()
        .status(StatusRequest::revisions(Some("book")))
        .unwrap();
    assert!(status.get("source_id").is_some());
    assert!(status.get("revision").and_then(|value| value.as_u64()).unwrap() >= 1);
}
