# Wardrobe Rust Reference

Idiomatic Rust usage across `wardrobe-embedded` (`wardrobe_embedded`) and `wardrobe-client` (`wardrobe_client`) for release `0.26.1211`.

## Crate Selection & Imports

- **Embedded or hybrid local+remote**: depend on `wardrobe-embedded` (exports `WardrobeEngine`, `WardrobeEngineBuilder`, unified `WardrobeClient`, and re-exports the entire shared command/query/config surface).
- **Server-only (no local storage engine linked)**: depend on `wardrobe-client` (exports network/Unix `WardrobeClient`, `RemoteTransaction`, and the shared command model).

```rust
// Embedded / unified
use wardrobe_embedded::{
    AccessMode, AlterRequest, Command, CommandResult, CompactMode, CompactRequest,
    CreateRequest, DocumentMap, DocumentValue, DropRequest, OperationFilter,
    OperationOptions, OrderDirection, QueryModifiers, ReadResult, StatusRequest,
    StorageCoordinate, StorageScope, UpsertResult, WardrobeClient, WardrobeEngine,
};

// Server-only alternative
use wardrobe_client::{ClientTlsConfig, WardrobeClient as RemoteClient};
```

## Canonical Patterns (`WardrobeEngine` & `WardrobeClient`)

### Typed `StatusRequest` Constructors

Typed constructors implement `StatusRequestOutput` and return their concrete Rust types directly (no result enum wrapper):

```rust
let wardrobes: Vec<StorageInventory> = engine.status(StatusRequest::wardrobes())?;
let bays: Vec<String> = engine.status(StatusRequest::bays("publishing-house"))?;
let drawers: Vec<StorageInventory> =
    engine.status(StatusRequest::drawers("publishing-house", "public"))?;
let direct: Vec<StorageInventory> =
    engine.status(StatusRequest::drawers("publishing-house", None::<String>))?;
let tenants: Vec<String> = engine.status(StatusRequest::tenants())?;
let wal = engine.status(StatusRequest::wal(None::<String>))?;
let storage = engine.status(StatusRequest::storage())?;
let path = engine.status(StatusRequest::path("publishing-house/public/book"))?;
let drawer_names: Vec<String> = engine.status(StatusRequest::drawer_names())?;
let cached: usize = engine.status(StatusRequest::cached_drawer_count())?;
```

- Use `.into_request()` when embedding a typed status constructor inside `Command::Status(...)`.
- Passing a raw `StatusRequest` variant directly returns `serde_json::Value`.

### `UpsertResult` & `ReadResult` Handling

`read` returns `DocumentValue` records inside `ReadResult`, and `upsert` always returns `UpsertResult::Pointers(Vec<String>)`:

```rust
use serde_json::json;
use std::io::{self, Error, ErrorKind};
use wardrobe_embedded::{
    OperationFilter, OperationOptions, OrderDirection, ReadResult, WardrobeClient,
};

let pointer = client
    .upsert(
        json!({"_id": "book_001", "title": "The Quantum Horizon", "page_count": 420}),
        OperationFilter::drawer("book"),
        OperationOptions::default(),
    )?
    .into_pointers()
    .into_iter()
    .next()
    .ok_or_else(|| Error::new(ErrorKind::InvalidData, "upsert returned no pointer"))?;

// Single pointer -> ReadResult::Record(Option<DocumentValue>)
let single = match client.read(OperationFilter::pointer(&pointer), OperationOptions::default())? {
    ReadResult::Record(rec) => rec,
    _ => None,
};

// Paginated query -> ReadResult::Page(PaginatedReadResult)
let page = match client.read(
    OperationFilter::query_in("book", json!({"title": "The%"})),
    OperationOptions::new()
        .order_by("title")
        .order_direction(OrderDirection::Ascending)
        .page(1)
        .page_size(25),
)? {
    ReadResult::Page(p) => p,
    _ => return Err(Error::new(ErrorKind::InvalidData, "expected paginated result")),
};
```

Other `ReadResult` variants:
- `ReadResult::Records(Vec<DocumentValue>)` (drawer or query without pagination)
- `ReadResult::Pointers(Vec<String>)` (with `OperationOptions::new().return_shape(ReturnShape::Pointers)`)
- `ReadResult::Exists(bool)` (with `ReturnShape::Exists`)

### BSON, JSON, and Native Binary Intake

`PayloadInput` and `FilterInput` accept `serde_json::Value`, `DocumentValue`, `bson::Document`, or raw `&[u8]` (auto-detecting BSON vs. UTF-8 JSON). Explicit string helpers (`upsert_json`, `read_json`, `count_json`, `delete_json`, `inspect_json`, `execute_json`) parse UTF-8 JSON directly.

```rust
use wardrobe_embedded::{BinarySubtype, Command, DocumentMap, DocumentValue, OperationFilter, OperationOptions, WardrobeClient};

let client = WardrobeClient::open("./wardrobe-data")?;
let mut doc = DocumentMap::new();
doc.insert("_id".into(), DocumentValue::String("@resource:shader".into()));
doc.insert(
    "contents".into(),
    DocumentValue::binary_with_subtype(BinarySubtype::UserDefined(0x80), vec![0x00, 0xFF, 0x80]),
);
client.upsert(DocumentValue::Object(doc), OperationFilter::drawer("resource"), OperationOptions::default())?;

// Direct local BSON command execution (returns raw BSON bytes or BsonDocument)
let bson_bytes: Vec<u8> = client.execute_bson(&command_bson_bytes)?;
```

### Relationships, Batches & Transactions

```rust
// Declare an M:1 relationship
client.alter(AlterRequest::relationship("book", "author_id", "person"))?;

// Atomic batch
let batch = client.batch(vec![
    Command::Upsert {
        payload: DocumentValue::from(json!({"_id": "a1", "v": 1})),
        filter: OperationFilter::drawer("item"),
        options: OperationOptions::default(),
    },
    Command::Count {
        filter: OperationFilter::drawer("item"),
        options: OperationOptions::default(),
    },
])?;

// Interactive transaction (auto-rolls back on Drop if commit() is not called)
let tx = client.begin_transaction()?; // or begin_transaction_in_scope(scope)
tx.upsert(json!({"_id": "a2", "v": 2}), OperationFilter::drawer("item"), OperationOptions::default())?;
tx.commit()?;
```

## `samples/basic-usage` Pattern

Run with `cargo run -p basic-usage`. Key conventions from `samples/basic-usage/src/main.rs`:
1. Open the storage root (`WardrobeEngine::open("./wardrobe")`) to provision `CreateRequest::wardrobe`, `bay`, and `drawer` and query `StatusRequest::wardrobes()`, `bays()`, and `drawers()`.
2. Use `engine.execute_in_scope(StorageScope::bay(wardrobe, bay), Command::Upsert { ... })` or open a bay-scoped `WardrobeClient::open("./wardrobe/publishing-house/public")` for direct drawer RUDIC calls (`read`, `upsert`, `count`, `delete`).
3. Extract pointers with `.into_pointers().into_iter().next()` and pass `QueryModifiers` or `None::<OperationOptions>` (both implement `Into<OperationOptions>`).

## Gotchas

- `ReadResult` holds `DocumentValue` (not `serde_json::Value`); convert with `DocumentValue::from(json!(...))` when building `Command::Upsert` payloads directly.
- `wardrobe_client::WardrobeClient` rejects local filesystem paths; use `wardrobe_embedded::WardrobeClient` when one binary must support both local and remote targets.
- Call `close_checked()` on local writers before opening the same root `ReadOnly`.
