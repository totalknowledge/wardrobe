# Wardrobe Embedded Engine Reference (`wardrobe-embedded`)

Use `wardrobe-embedded` for in-process Rust storage (`WardrobeEngine`) or unified local/remote access (`wardrobe_embedded::WardrobeClient`).

## Crate & Key Exports

```toml
[dependencies]
wardrobe-embedded = "0.26.1221"
```

Primary exports from `wardrobe_embedded`:
- Engine & transactions: `WardrobeEngine`, `WardrobeEngineBuilder`, `WardrobeTransaction`, `WardrobeClient`, `WardrobeClientTransaction`
- Config: `WardrobeConfig`, `DataConfig`, `NetworkConfig`, `CacheConfig`, `WalConfig`, `TransactionConfig`, `TransactionRecoveryMode`, `SecurityConfig`, `SecurityMode`, `DurabilityPolicy`
- Access control & locking: `AccessMode`, `CommandAccess`, `AccessModeError`, `RecoveryRequiredError`
- Routing: `StorageCoordinate`, `StorageScope`, `StorageLocator`, `StorageInventory`, `IntoBayName`
- Operations & results: `OperationFilter`, `OperationOptions`, `ReturnShape`, `QueryModifiers`, `OrderDirection`, `ReadResult`, `PaginatedReadResult`, `PaginationMetadata`, `UpsertResult`, `DeleteResult`, `InspectResult`, `BatchResult`, `TransactionResult`, `TransactionStatus`
- Lifecycle/admin requests: `CreateRequest`, `CreateResult`, `AlterRequest`, `DropRequest`, `CompactRequest`, `CompactMode`, `StatusRequest`, `TypedStatusRequest`, `StatusRequestOutput`, `PermissionRequest`, `PermissionScopeDescriptor`
- Documents & intake: `DocumentValue`, `DocumentMap`, `Binary`, `BinarySubtype`, `PayloadInput`, `FilterInput`, `Command`, `CommandResult`
- Logging: `ApplicationLoggingConfig`, `ApplicationLogLevel`, `ApplicationLogFormat`, `ApplicationLogDestination`, `ApplicationLogEvent`, `init_application_logging`, `shutdown_application_logging`

## Opening & Configuration

```rust
use wardrobe_embedded::{AccessMode, DurabilityPolicy, WardrobeConfig, WardrobeEngine};

// Default ReadWrite open
let engine = WardrobeEngine::open("./wardrobe")?;

// Builder configuration
let engine = WardrobeEngine::builder()
    .directory("./data")
    .access_mode(AccessMode::ReadWrite)
    .max_cached_drawers(128)
    .durability(DurabilityPolicy::Strict)
    .wal_checkpoint_thresholds(1_048_576, 1_000)
    .open()?;

// From WardrobeConfig (e.g., loaded via WardrobeConfig::from_toml_file / from_toml_str)
let config = WardrobeConfig::from_toml_file("./wardrobe.toml")?;
let engine = WardrobeEngine::open_with_config(config)?;
```

Notes:
- `WardrobeEngine::open` does **not** read global config files or install a global application logger.
- `wardrobe_embedded::WardrobeClient` opening a local path **does** read `{root}/wardrobe.toml` `[distributed]` when present. Phase I strategies are `validate_on_read` and `write_around`. Unconfigured drawers remain local-only.
- `WardrobeEngine::new` is deprecated; always use `open`, `open_with_config`, or `builder()`.

## Access Modes, Shared Readers & Locking

- Default mode is `AccessMode::ReadWrite` (takes an **exclusive** OS lock on the storage root).
- `AccessMode::ReadOnly` takes a **shared** OS lock: multiple `ReadOnly` handles across threads and processes can read concurrently, including on read-only filesystems. Conflicting opens fail with `ErrorKind::WouldBlock`.
- Permitted operations in `ReadOnly`: `Read`, `Count`, `Inspect`, all `Status` variants, and `Backup` (OS temp dir must be outside the storage root).
- Rejected operations in `ReadOnly`: `Upsert`, `Delete`, `Create`, `Alter`, `Drop`, `Compact`, `Restore`, `Grant`, `Revoke`, and write transactions — return `io::Error` wrapping `AccessModeError` (inspect via `err.get_ref().and_then(|e| e.downcast_ref::<AccessModeError>())`).
- Pre-check any command in memory with `command.validate_access_mode(mode)` or `command.access_requirement().required_mode()`.

### Finalizing for Read-Only Use

`ReadOnly` open requires an existing `.catalog.drw`, consistent data/index/metadata files, and **no uncheckpointed committed WAL entries** (otherwise it returns `RecoveryRequiredError`).

```rust
// 1. Write and finalize before reopening ReadOnly or packaging
let writer = WardrobeEngine::open("./wardrobe-data")?;
// ... writes ...
writer.close_checked()?; // syncs files + checkpoints root & open routed WALs before releasing lock

// 2. Open ReadOnly (multiple concurrent readers allowed)
let reader = WardrobeEngine::builder()
    .directory("./wardrobe-data")
    .access_mode(AccessMode::ReadOnly)
    .open()?;
```

- On Unix, Wardrobe locks the root directory. On Windows, open once with a writable engine to create `.wardrobe-shared.lock` and include it when packaging read-only data.
- To switch modes on a root, drop/close the engine and reopen it.

## `OperationFilter` & `OperationOptions`

### `OperationFilter`

```rust
OperationFilter::none()
OperationFilter::drawer("book")
OperationFilter::pointer("@book:123")
OperationFilter::query(json!({"isbn": "9780000000000"}))
OperationFilter::query_in("book", json!({"author": "Tolkien"}))
OperationFilter::many(vec![
    OperationFilter::pointer("@book:123"),
    OperationFilter::pointer("@book:456"),
])
```

- Drawer target + single full pointer without query defaults `read` to `ReadResult::Record(Option<DocumentValue>)`.
- Drawer target, query, or multiple pointers default `read` to `ReadResult::Records(Vec<DocumentValue>)`.
- Conflicting drawers or multiple query objects inside `OperationFilter::many` return `InvalidInput`.

### `OperationOptions`

Fields (all `Option<...>` with builder methods on `OperationOptions::new()`):
- Mutation/safety: `multi`, `atomic`, `create_if_missing`
- Shape/graph: `return_shape` (`ReturnShape::Default | Record | Records | Pointers | Exists | Diagnostics`), `hydrate`, `exclude_hydration`, `projection`
- Ordering & slicing: `order_by`, `order_direction` (`OrderDirection::Ascending | Descending`), `limit`, `offset`
- Pagination: `cursor`, `page` (1-based), `page_size` (defaults to `100` when `cursor` or `page` is set)
- Diagnostics: `include_diagnostics`

Pagination rules:
- `cursor` and `page` **require `order_by`** (`_id` is the stable tie-breaker) and **cannot be combined with `limit` or `offset`**.
- Paginated reads return `ReadResult::Page(PaginatedReadResult { records, pagination })` where `pagination` has `next_cursor`, `has_more`, `page`, and `page_size`.

## Scoped & Multi-Tenant Execution

Use `StorageScope` (wardrobe/bay) or `StorageCoordinate` (tenant + wardrobe + bay) to route commands cleanly from a root `WardrobeEngine`:

```rust
use serde_json::json;
use wardrobe_embedded::{
    Command, DocumentValue, OperationFilter, OperationOptions,
    StorageCoordinate, StorageScope, WardrobeEngine,
};

let engine = WardrobeEngine::open("./wardrobe")?;

// Routed multi-tenant execution
let coord = StorageCoordinate::new("tenant_a", "production", "public");
engine.execute(
    coord,
    Command::Upsert {
        payload: DocumentValue::from(json!({"_id": "@account:acme", "name": "Acme"})),
        filter: OperationFilter::drawer("account"),
        options: OperationOptions::default(),
    },
)?;

// Scoped bay execution (non-tenant)
let scope = StorageScope::bay("publishing-house", "public");
engine.execute_in_scope(
    scope,
    Command::Count {
        filter: OperationFilter::drawer("book"),
        options: OperationOptions::default(),
    },
)?;

// Shorthand tenant routing
engine.execute_for_tenant("tenant_a", "production", "public", Command::Count {
    filter: OperationFilter::drawer("account"),
    options: OperationOptions::default(),
})?;

// Drawer stored directly in the wardrobe (empty bay, not a `default` bay)
engine.execute_in_scope(StorageScope::bay("publishing-house", ""), Command::Count {
    filter: OperationFilter::drawer("book"),
    options: OperationOptions::default(),
})?;
```

`CreateRequest::drawer`, `DropRequest::drawer`, and `StatusRequest::drawers` take `impl IntoBayName`. Pass `None`, `""`, or `null` in JSON for a drawer with no bay (`publishing-house//book`). Pointers keep the empty bay (`@publishing-house//book:id`).

Low-level dispatch methods on `WardrobeEngine`:
- `execute_command(Command)`
- `execute_bytes(&[u8])` (auto-detects BSON or UTF-8 JSON)
- `execute_json(&str)`
- `execute_bson(&[u8]) -> Result<Vec<u8>>`
- `execute_bson_document(bson::Document) -> Result<bson::Document>`

## Atomic Batches & Interactive Transactions

```rust
// Atomic batch (all-or-nothing)
let batch_result = engine.batch(vec![
    Command::Upsert {
        payload: DocumentValue::from(json!({"_id": "a1", "balance": 90})),
        filter: OperationFilter::drawer("account"),
        options: OperationOptions::default(),
    },
    Command::Upsert {
        payload: DocumentValue::from(json!({"_id": "a2", "balance": 110})),
        filter: OperationFilter::drawer("account"),
        options: OperationOptions::default(),
    },
])?;

// Interactive transaction (rolls back automatically on Drop if not committed)
let tx = engine.begin_transaction()?; // or engine.begin_transaction_in_scope(scope)
tx.upsert(json!({"_id": "order-1", "status": "pending"}), "order", OperationOptions::default())?;
let current = tx.read(OperationFilter::pointer("@order:order-1"), OperationOptions::default())?;
tx.commit()?; // or tx.rollback()?
```

## Gotchas

- **No network/TLS in embedded mode**: Embedded execution uses OS filesystem permissions as its authority boundary; `WardrobeClient::open_with_profile` rejects local paths with `InvalidInput`.
- **Routed WAL finalization**: `close_checked()` checkpoints the root database and routes opened by that engine instance. If an external pre-existing database has uncheckpointed routed WALs, open the affected route with a `ReadWrite` engine before closing.
- **Access control commands**: Embedded `WardrobeClient` rejects remote access-control operations; server integration uses `WardrobeEngine` directly.
