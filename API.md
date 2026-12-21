# Wardrobe API

This document describes the canonical public Rust API exposed by `wardrobe-embedded` and `wardrobe-client` in workspace release `0.26.1211`.

The current operation vocabulary is:

- read
- upsert
- delete
- inspect
- count
- compact
- create
- alter
- drop
- backup
- restore
- grant
- revoke
- status

The public API should use the same operation names as the CLI and server command protocol. Internal helper functions may use more specific names, but public-facing Rust methods, CLI commands, and command variants should follow this vocabulary.

The command protocol is still pre-stable. Serialized `Command` and `CommandResult` payloads use the canonical names above, and removed protocol names such as `FindAll`, `FindById`, `FindByFilter`, `DeleteByFilter`, `BulkUpsert`, `Vacuum`, and `Migrate` are not compatibility aliases.

## Entry Points

WardrobeEngine executes directly against an embedded storage root.

WardrobeClient connects to a Wardrobe server over TCP or a Unix socket. It does not include the embedded storage engine.

```rust
impl WardrobeEngine {
pub fn open(directory: &str) -> Result<Self>
pub fn open_with_config(config: WardrobeConfig) -> Result<Self>
pub fn builder() -> WardrobeEngineBuilder
}

impl WardrobeClient {
pub fn open(connection_string: impl AsRef<str>) -> Result<Self>
pub fn open_with_pool(connection_string: impl AsRef<str>, pool: ClientPoolConfig) -> Result<Self>
}
```

Remote clients keep a bounded connection pool. `ClientPoolConfig` defaults to one reusable connection, a 30 second acquisition timeout, a 10 second connect timeout, and a 30 second I/O timeout. `max_connections`, acquisition timeout, connect timeout, and I/O timeout must be greater than zero and the timeouts must not exceed 24 hours. These client settings are independent of the server `--connection-pool-limit`. Each pool is bound to one target and certificate identity. A lease covers one request and response. Broken or desynchronized connections are discarded and replaced for later requests; operations are never replayed automatically. If a connection fails after transmission begins, the client reports that the outcome is unknown.

C callers can open the same pool with `wardrobe_open_with_pool`. Python accepts `pool=ClientPoolConfig(...)` or a mapping with `max_connections`, `acquisition_timeout`, `connect_timeout`, and `io_timeout`. JavaScript and TypeScript accept `pool: { maxConnections, acquisitionTimeoutMs, connectTimeoutMs, ioTimeoutMs }`.

WardrobeClient also exposes connection metadata:

```rust
pub fn connection_target(&self) -> &ConnectionTarget
pub fn driver_kind(&self) -> DriverKind
pub fn requires_embedded_engine(&self) -> bool
pub fn uses_socket_transport(&self) -> bool
```

## Access Modes

`WardrobeEngine::open` defaults to `AccessMode::ReadWrite`. To open an existing root for reading, set `AccessMode::ReadOnly` through the builder or set `data.access_mode` in `WardrobeConfig`. TOML accepts `"read_only"` and `"read_write"` under `[data]`. Read the selected mode with `engine.access_mode()`. To change modes, drop the engine and reopen the root.

```rust
use wardrobe_embedded::{AccessMode, OperationOptions, WardrobeEngine};

fn main() -> std::io::Result<()> {
    let engine = WardrobeEngine::builder()
        .directory("./wardrobe-data")
        .access_mode(AccessMode::ReadOnly)
        .open()?;

    let books = engine.read("book", None::<OperationOptions>)?;
    let count = engine.count("book", None::<OperationOptions>)?;
    println!("{books:?} ({count} books)");
    Ok(())
}
```

For a typed `Command`, call `command.access_requirement().required_mode()` to inspect the requirement or `command.validate_access_mode(mode)` to check it in memory. `CommandAccess` exposes the same requirements for callers that already know the operation and request variant.

| Minimum mode | Commands and request variants |
| --- | --- |
| `ReadOnly` | `Read`, `Count`, `Inspect`, and all `Status` requests. |
| `ReadOnly` | `Backup` at wardrobe, bay, or drawer scope. The operating system temporary directory must be outside the storage root. |
| `ReadWrite` | `Upsert`, `Delete`, `Create`, `Alter`, `Drop`, `Compact`, `Restore`, `Grant`, and `Revoke`. |
| Inherited | `Execute`, `ExecuteInScope`, and `ExecuteForTenant` use the nested command's mode. The existing scope still determines which commands can execute there. |

A rejected command returns a `std::io::Error` carrying `AccessModeError`. Use `error.get_ref()` and `downcast_ref::<AccessModeError>()` to inspect its `operation`, `configured_mode`, and `required_mode`.

Read-only open requires an existing catalog and consistent data and index files. Nonempty drawers also require current-format metadata. Missing required files report `NotFound`. Inconsistent storage or unsupported formats report storage validation errors. A WAL with committed operations beyond its checkpoint returns a typed `RecoveryRequiredError`. Open and close the root with a `ReadWrite` engine to replay and checkpoint it. For WALs below the root, open the affected route with the write engine before closing it. Complete logical WAL records alone do not require replay. Malformed or incomplete WAL state can require separate storage inspection.

Local clients and servers share an operating-system lock on the storage root. Multiple `ReadOnly` handles can hold it across threads and processes. `ReadWrite` takes an exclusive lock. Conflicting opens fail with `WouldBlock`. Read-only open and close leave database files unchanged and work on read-only storage.

On Unix, Wardrobe locks the root directory. On Windows, open the database once with the updated writable engine to install the permanent `.wardrobe-shared.lock` file, and include that file when packaging the database. Upgrade all processes using a root together so they use the same lock protocol.

Access mode enforcement is available on the local engine and through the client lifecycle. A remote client opened with `ReadOnly` rejects writes, mutating batches, and transactions before those commands are sent. A remote client opened with `ReadWrite` can send writes, and the server still applies its configured storage access mode, certificate authentication, and existing authorization rules. Client `ReadWrite` does not grant extra rights.

New `Command` and `StatusRequest` variants need an explicit classification. Review all execution paths for persistent side effects before assigning `ReadOnly`. Unknown serialized command variants fail deserialization.

## Client Lifecycle

Open one `WardrobeClient` for each storage root or remote connection. A path or file URI opens a persistent local engine. A TCP or Unix socket URI opens a persistent server connection. Local clients retain the engine's lock, catalog, drawer cache, indexes, and WAL resources. Remote clients retain their connection and its authentication state.

```rust
use wardrobe_embedded::{AccessMode, Command, StatusRequest, WardrobeClient};

fn inventory(client: &WardrobeClient) -> std::io::Result<()> {
    for request in [
        StatusRequest::wardrobes().into_request(),
        StatusRequest::storage().into_request(),
    ] {
        println!("{:?}", client.execute_command(Command::Status(request))?);
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    let writer = WardrobeClient::open("./wardrobe")?;
    inventory(&writer)?;
    writer.close_checked()?;

    let reader = WardrobeClient::open_with_mode("file://./wardrobe", AccessMode::ReadOnly)?;
    inventory(&reader)?;
    reader.close();

    let remote = WardrobeClient::open_with_profile(
        "wardrobe://127.0.0.1:24842",
        "./profiles/admin/profile.toml",
    )?;
    inventory(&remote)?;
    remote.close();

    let remote_reader = WardrobeClient::open_with_mode(
        "wardrobe://127.0.0.1:24842",
        AccessMode::ReadOnly,
    )?;
    inventory(&remote_reader)?;
    remote_reader.close();
    Ok(())
}
```

Use `WardrobeClient::open("wardrobe+unix:///tmp/wardrobe.sock")` for a Unix socket or `WardrobeClient::open("wardrobe://127.0.0.1:24842")` for explicitly unsecured loopback TCP. With a certificate profile, certificate paths are relative to the profile file and the profile's server name is used for verification. The server remains responsible for authenticating and authorizing each connection.

`ReadWrite` is the default. Use `WardrobeClient::close_checked` or `WardrobeEngine::close_checked` to finalize a writable local database before reopening it read-only or packaging it. Checked close consumes the handle, syncs drawer files and metadata, and checkpoints committed WAL entries for the root and routes opened by the writer before releasing its lock. A returned error means finalization failed, and the handle has closed. For native clients, `wardrobe_close_checked` provides the same checked close.

Rust's `close` and dropping the client release resources. Remote `shutdown` stops new pool acquisitions, wakes waiters, and releases idle connections. In-flight requests finish, and their connections are discarded when those requests return. Later commands fail because the pool is closed. For an existing database that reports pending recovery, open the affected routes with a writable engine to replay their WALs. Python supports context managers, and JavaScript and TypeScript provide an asynchronous `close`. [Binding examples](bindings/README.md)

Rust local and remote client handles can execute commands from multiple threads. Python serializes calls on one client with a lock. JavaScript and TypeScript run commands in submission order on one client. C handles require the caller to serialize calls, including close. Closing a C handle while another thread still uses it is undefined, and the ABI does not promise dangling-pointer safety.

## Shared Operation Shape

The canonical data-operation shape is:

```rust
read(filter, options)
upsert(payload, filter, options)
delete(filter, options)
inspect(filter, options)
count(filter, options)
```

Where:

- payload is the data being written.
- filter identifies a drawer, record, candidate key, query criteria, or structural target.
- options modifies execution behavior, return shape, safety rules, traversal, hydration, sorting, limits, or diagnostic depth.

upsert is the only RUDIC operation whose first argument is payload.

read, delete, inspect, and count use filter as their first argument.

options is always optional.

## Record Operations

```rust
pub fn upsert<P, F, O>(&self, payload: P, filter: F, options: O) -> Result<UpsertResult>
where
P: Into<Value>,
F: Into<OperationFilter>,
O: Into<OperationOptions>

pub fn read<F, O>(&self, filter: F, options: O) -> Result<ReadResult>
where
F: Into<OperationFilter>,
O: Into<OperationOptions>

pub fn delete<F, O>(&self, filter: F, options: O) -> Result<DeleteResult>
where
F: Into<OperationFilter>,
O: Into<OperationOptions>

pub fn inspect<F, O>(&self, filter: F, options: O) -> Result<InspectResult>
where
F: Into<OperationFilter>,
O: Into<OperationOptions>

pub fn count<F, O>(&self, filter: F, options: O) -> Result<usize>
where
F: Into<OperationFilter>,
O: Into<OperationOptions>
```

Convenience conversions are implemented, but the public model remains payload, filter, and options.

## Upsert

upsert accepts either a single JSON object or a JSON array of objects.

```rust
client.upsert(
json!({"_id": "@book:123", "title": "The Hobbit"}),
OperationFilter::none(),
None::<OperationOptions>,
)?;
```

```rust
client.upsert(
json!({"title": "The Hobbit"}),
OperationFilter::drawer("book"),
None::<OperationOptions>,
)?;
```

```rust
client.upsert(
json!([
{"_id": "@book:123", "title": "The Hobbit"},
{"_id": "@book:456", "title": "Dune"}
]),
OperationFilter::none(),
None::<OperationOptions>,
)?;
```

upsert returns stored pointers in input order.

```rust
pub enum UpsertResult {
Pointers(Vec<String>),
}
```

A single-object upsert still returns a one-item pointer list.

Wardrobe should not expose a separate public bulk_upsert method. Array payloads are bulk upserts.

## Pointer And ID Resolution

Wardrobe pointer parsing must distinguish:

```text
@book drawer-only pointer
@book:123 fully qualified record pointer
123 local record id
```

Internal parsing is centralized so upsert, read, delete, routing, and hydration use the same pointer semantics.

Resolution rules:

- _id: "@book:123" means update or create record 123 in drawer book.
- _id: "@book" means create a new record in drawer book.
- _id: "123" requires a drawer from the filter and means update or create record 123 in that drawer.
- Missing _id requires a drawer from the filter and means create a new record.
- Missing _id with no drawer context is invalid.
- Conflicting drawer information between payload and filter is invalid unless an explicit future option defines override behavior.

## OperationFilter

OperationFilter is the canonical target/filter input for read, upsert, delete, inspect, and count.

It may represent:

- no filter
- drawer target
- record pointer target
- candidate-key filter
- query filter
- multiple filters

Current public shape:

```rust
pub enum OperationFilter {
None,
Drawer(String),
Pointer(String),
Query(Value),
Many(Vec<OperationFilter>),
}
```

Common constructors:

```rust
OperationFilter::none()
OperationFilter::drawer("book")
OperationFilter::pointer("@book:123")
OperationFilter::query(json!({"isbn": "9780000000000"}))
OperationFilter::many(vec![
OperationFilter::pointer("@book:123"),
OperationFilter::pointer("@book:456"),
])
```

Supported JSON-equivalent filter shapes:

```json
"@book:123"
```

```json
"@book"
```

```json
"book"
```

```json
{ "_id": "@book:123" }
```

```json
{ "drawer": "book" }
```

```json
{ "isbn": "9780000000000" }
```

```json
[
"@book:123",
"@book:456"
]
```

```json
{}
```

```json
[]
```

Rules:

- String full pointer means exact record target.
- String drawer pointer means drawer target.
- Object with _id means exact or partial pointer target.
- Object with drawer means drawer target.
- Object without _id or drawer means query/candidate filter.
- Array means multiple filters.
- Empty object means no filter.
- Empty array means no filter.
- Empty filter is valid only when the operation can infer enough context elsewhere.

## OperationOptions

OperationOptions modifies execution without changing the operation verb.

Current public shape:

```rust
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
```

Serialized JSON equivalent:

```json
{
"multi": false,
"atomic": true,
"create_if_missing": true,
"return_shape": "default",
"hydrate": true,
"exclude_hydration": ["author"],
"projection": ["title", "author"],
"limit": 100,
"offset": 0,
"order_by": "name",
"order_direction": "asc",
"cursor": null,
"page": 1,
"page_size": 25,
"include_diagnostics": false
}
```

Rules:

- Missing options use documented defaults.
- Unknown options should produce a clear invalid input error.
- Options must be normalized before execution reaches drawer-level operations.
- Cursor and page pagination require `order_by` so ordering is deterministic; `_id` is the stable tie-breaker.
- `page` is one-based and `page_size` defaults to `100` when either cursor or page pagination is requested.
- Cursor/page pagination cannot be combined with `limit` or `offset`.

## Read

read retrieves records, record pointers, or existence-style results depending on options.

Examples:

```rust
client.read(OperationFilter::drawer("book"), None::<OperationOptions>)?;
client.read(OperationFilter::pointer("@book:123"), None::<OperationOptions>)?;
client.read(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
None::<OperationOptions>,
)?;
```

With options:

```rust
client.read(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
OperationOptions::new()
.limit(25)
.offset(0)
.order_by("title")
.order_direction(OrderDirection::Ascending),
)?;
```

Page-based navigation:

```rust
let page = client.read(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
OperationOptions::new()
.order_by("title")
.page(1)
.page_size(25),
)?;
```

Current result shape:

```rust
pub enum ReadResult {
Records(Vec<Value>),
Page(PaginatedReadResult),
Record(Option<Value>),
Pointers(Vec<String>),
Exists(bool),
}
```

`PaginatedReadResult` contains `records` and `pagination`. The metadata includes `next_cursor`, `has_more`, the effective page when page navigation was used, and `page_size`. Pass `next_cursor` back with the same `order_by` and `order_direction` to continue a cursor traversal. `count` applies the same query modifiers and returns the number of records in the selected page.

Rules:

- Full record pointer returns ReadResult::Record.
- Drawer target returns ReadResult::Records.
- Query filter returns ReadResult::Records.
- Options may request pointers instead of hydrated records.
- Hydration should default to the current public behavior unless explicitly changed by options.

## Upsert Rules

Single object:

- Object with _id: "@book:123" can resolve drawer and record without filter.
- Object with _id: "@book" can resolve drawer and create a new record.
- Object with _id: "123" requires a drawer filter.
- Object with no _id requires a drawer filter.

Array:

- Array with drawer filter applies that drawer to unqualified items.
- Array without drawer filter requires every item to resolve its own drawer.
- Mixed-drawer arrays are allowed when every item can resolve a drawer.
- Mixed-drawer arrays should preserve one logical operation boundary.
- If any item cannot resolve a drawer, the whole operation is invalid.

Candidate-key filter:

- If matching records exist, update matching records according to multi.
- If no records match, create only when create_if_missing permits it.
- If multiple records match and multi is false, return an error.

## Delete

delete removes records only. It does not remove wardrobes, bays, drawers, indexes, rules, users, permissions, or other structures.

Examples:

```rust
client.delete(OperationFilter::pointer("@book:123"), None::<OperationOptions>)?;
client.delete(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
OperationOptions::new().multi(true),
)?;
```

Current result shape:

```rust
pub struct DeleteResult {
pub deleted: usize,
}
```

Rules:

- Full record pointer deletes one record.
- Query filter deletes matching records according to safety options.
- Drawer-only target without a query is rejected unless a future explicit destructive option is added.
- Delete rules, cascades, restrict, and set-null behavior must remain equivalent to deleting the same records individually.
- delete returns the exact number of records removed.

## Inspect

inspect returns diagnostic information about records, filters, drawers, storage, indexes, metadata, or execution plans.

Examples:

```rust
client.inspect(OperationFilter::drawer("book"), None::<OperationOptions>)?;
client.inspect(OperationFilter::pointer("@book:123"), None::<OperationOptions>)?;
client.inspect(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
None::<OperationOptions>,
)?;
```

Current result shape:

```rust
pub enum InspectResult {
Drawer(DrawerInspectionMetrics),
Record(Option<Value>),
Query(Vec<Value>),
Storage(StorageDiagnosis),
Path(CheckReport),
}
```

Rules:

- Drawer target returns drawer/storage/index/metadata diagnostics.
- Record pointer may return record-level diagnostics where supported.
- Query filter may return query path, index usage, candidate count, or storage impact.
- Inspect must not mutate records.

## Count

count returns the number of records matching a drawer, pointer, or query filter.

Examples:

```rust
client.count(OperationFilter::drawer("book"), None::<OperationOptions>)?;
client.count(
OperationFilter::query_in("book", json!({"author": "Tolkien"})),
None::<OperationOptions>,
)?;
```

Rules:

- Drawer target counts records in that drawer.
- Query filter counts matching records.
- Pointer target returns 1 if present and 0 if missing.
- Count should use indexed candidate paths where possible.

## Execution Normalization

Before executing a RUDIC operation, Wardrobe normalizes filters and options into an explicit internal selection.

Rules:

- Public methods should normalize early.
- Drawer-level storage methods should receive explicit drawer/id/filter values.
- Pointer parsing and drawer inference should not be duplicated across command handlers.
- CLI, client, engine, and server protocol should all converge on the same normalized operation model.

## Structural Operations

Structural operations use CAD:

```rust
pub fn create<C: Into<CreateRequest>>(&self, request: C) -> Result<CreateResult>
pub fn alter<A: Into<AlterRequest>>(&self, request: A) -> Result<Value>
pub fn drop<D: Into<DropRequest>>(&self, request: D) -> Result<Value>
```

create creates structures and administrative resources.

alter modifies structures, schema rules, metadata, and administrative state.

drop removes structures and administrative resources.

delete is reserved for records.

## Drawers Without A Bay

A drawer address has three components: `wardrobe/bay/drawer`. The bay is optional. Leave the bay component empty to address a drawer stored directly within its wardrobe:

```text
garden/beds/flowers   drawer "flowers" in bay "beds"    -> <root>/garden/beds/flowers.drw
garden//flowers       drawer "flowers" without a bay    -> <root>/garden/flowers.drw
```

The empty component is kept, not collapsed, so `garden//flowers` and `garden/beds/flowers` are different drawers and can share a name. No `default` bay is created or substituted for an absent bay, and an absent bay is never listed by `StatusRequest::bays`. A bay that is explicitly named `default` is an ordinary named bay, and drawers already stored in it stay where they are.

In structured arguments an absent bay is an empty string or `null` (`None` in Rust):

```rust
CreateRequest::drawer("garden", None, "flowers")   // same as CreateRequest::drawer("garden", "", "flowers")
DropRequest::drawer("garden", None, "flowers")
StatusRequest::drawers("garden", None)              // drawers without a bay
StorageScope::bay("garden", "")                     // scope routed to the wardrobe directory
StorageCoordinate::new("tenant_a", "garden", "")    // coordinate routed to tenant_a/garden
```

```json
{"create": {"Drawer": {"wardrobe_name": "garden", "bay_name": null, "drawer_name": "flowers"}}}
{"status": {"Drawers": {"wardrobe_name": "garden", "bay_name": null}}}
```

Drawers without a bay take part in every drawer operation: implicit creation on upsert, read, upsert, delete, inspect, count, create, alter, drop, relationships and hydration (`"target_drawer": "garden//flowers"`), transactions, indexes, backup and restore (`backup("garden//flowers")`), compaction (`CompactRequest::drawer("garden//flowers")`), permission scopes (`garden//flowers:r`) and status. Their record pointers keep the empty bay, for example `@garden//flowers:rose`. A structural read of `garden//` lists the drawers stored directly in `garden`.

## Create Requests

Common creation requests:

```rust
CreateRequest::wardrobe("catalog")
CreateRequest::bay("catalog", "public")
CreateRequest::drawer("catalog", "public", "book")
CreateRequest::drawer("catalog", None, "book")    // drawer without a bay
CreateRequest::tenant_route("tenant_a", "catalog", "tenant_a/catalog/public")
CreateRequest::user(json!({"username": "admin"}))
```

Rust request types and the CLI use the same names: wardrobe, bay, and drawer. `schema_rule` names a drawer rule change, not a storage scope.

Current shape:

```rust
pub enum CreateRequest {
Wardrobe { wardrobe_name: String },
Bay { wardrobe_name: String, bay_name: String },
Drawer { wardrobe_name: String, bay_name: String, drawer_name: String },
TenantRoute { tenant_id: String, wardrobe_name: String, location: String },
User { payload: Value },
}
```

Creation returns `CreateResult::StorageInventory` for structural resources and `CreateResult::Admin` for administrative resources.

## Alter Requests

Schema rule changes use alter.

Examples:

```rust
AlterRequest::schema_rule(
"book",
"alter",
"index",
"author_id",
json!({"kind": "index"})
)
```

```rust
AlterRequest::schema_rule(
"book",
"alter",
"constraint",
"isbn",
json!({"kind": "unique"})
)
```

Current shape:

```rust
pub enum AlterRequest {
SchemaRule {
drawer_name: String,
action: String,
kind: String,
field_name: String,
payload: Value,
},
}
```

Rules:

- alter replaces public manage_schema.
- alter should cover indexes, keys, constraints, triggers, relationships, and cascade-delete rules.
- alter should not directly mutate records.

## Drop Requests

Examples:

```rust
DropRequest::wardrobe("catalog")
DropRequest::bay("catalog", "public")
DropRequest::drawer("catalog", "public", "book")
DropRequest::drawer("catalog", None, "book")
DropRequest::schema_rule("book", "index", "author_id", json!({}))
DropRequest::user("admin")
```

Current shape:

```rust
pub enum DropRequest {
Wardrobe { wardrobe_name: String },
Bay { wardrobe_name: String, bay_name: String },
Drawer { wardrobe_name: String, bay_name: String, drawer_name: String },
SchemaRule {
drawer_name: String,
kind: String,
field_name: String,
payload: Value,
},
User { username: String },
}
```

Rules:

- drop removes structures or admin resources.
- drop must not be used for record deletion.
- delete must not be used for structural deletion.

## Maintenance And Recovery

```rust
pub fn compact<C: Into<CompactRequest>>(&self, request: C) -> Result<VacuumReport>
pub fn backup(&self, source_path: &str) -> Result<BackupArchive>
pub fn restore(&self, destination_path: &str, archive: BackupArchive) -> Result<RestoreReport>
```

`compact` is the Rust maintenance operation. The CLI accepts a wardrobe, bay, or drawer path and fans broader scopes out to drawer compaction calls.

Compaction examples:

```rust
CompactRequest::drawer("book")
CompactRequest::drawer_with_mode("book", CompactMode::Migrate)
```

Current shape:

```rust
pub enum CompactRequest {
Drawer { drawer_name: String, mode: CompactMode },
}
```

```rust
pub enum CompactMode {
Vacuum,
Migrate,
}
```

Backup and restore examples:

```rust
let archive = client.backup("catalog/public")?;
client.restore("catalog/public-copy", archive)?;
```

## Administration

```rust
pub fn grant(&self, request: PermissionRequest) -> Result<Value>
pub fn revoke(&self, request: PermissionRequest) -> Result<Value>
```

Example:

```rust
PermissionRequest::new("admin", "catalog/public:rud")
```

Current shape:

```rust
pub struct PermissionRequest {
pub username: String,
pub permission_scope: String,
pub scope: Option<PermissionScopeDescriptor>,
}

pub struct PermissionScopeDescriptor {
pub path: String,
pub rights: String,
}
```

Rules:

- User creation uses create(CreateRequest::user(...)).
- User removal uses drop(DropRequest::user(...)).
- Permission grant uses grant.
- Permission revoke uses revoke.
- Embedded `WardrobeClient` calls reject server access-control administration.

## Status

```rust
pub fn status<S: StatusRequestOutput>(&self, request: S) -> Result<S::Output>
```

Common status requests:

```rust
StatusRequest::tenants()
StatusRequest::wardrobes()
StatusRequest::bays("catalog")
StatusRequest::drawers("catalog", "public")
StatusRequest::drawers("catalog", None)    // drawers without a bay
StatusRequest::wal(None::<String>)
StatusRequest::storage()
StatusRequest::path("catalog/public/book")
StatusRequest::drawer_names()
StatusRequest::cached_drawer_count()
StatusRequest::revisions(Some("book"))
StatusRequest::cache(Some("book"))
```

Current request variants:

```rust
pub enum StatusRequest {
Tenants,
Wardrobes,
Bays { wardrobe_name: String },
Drawers { wardrobe_name: String, bay_name: String },
Wal { wardrobe_name: Option<String> },
Storage,
Path { path: String },
DrawerNames,
CachedDrawerCount,
Revisions { path: Option<String> },
Cache { path: Option<String> },
}
```

Typed status requests return their payloads directly:

```text
tenants             -> Vec<String>
wardrobes           -> Vec<StorageInventory>
bays                -> Vec<String>
drawers             -> Vec<StorageInventory>
wal                 -> WalVerification
storage             -> StorageDiagnosis
path                -> CheckReport
drawer_names        -> Vec<String>
cached_drawer_count -> usize
revisions           -> JSON revision snapshot
cache               -> JSON cache and strategy diagnostics
```

The serialized command result uses a raw status payload, such as
`{"status":[...]}`, without `Wardrobes`, `Bays`, or `Drawers` variant tags.
Passing a raw `StatusRequest` rather than a typed constructor returns `serde_json::Value` for low-level protocol integration.

## Native Wardrobe Client

The public `wardrobe-client.h` header defines the C ABI for the Wardrobe Client. Open a local `ReadWrite` or `ReadOnly` handle with `wardrobe_open`, or open a remote handle with explicit pool limits using `wardrobe_open_with_pool`. Execute canonical JSON commands with `wardrobe_execute` or canonical BSON commands with `wardrobe_execute_bson`, and close the handle with `wardrobe_close`. Remote access to Wardrobe Server uses the same handle API and supports `ReadWrite` and `ReadOnly` JSON commands.

Serialize calls on each handle and synchronize close with any thread that uses it. Open can report an owned JSON error through its optional output pointer. `wardrobe_execute` returns an owned JSON result or an object with an `error` field; release it with `wardrobe_free_string`. `wardrobe_execute_bson` accepts an explicit command buffer pointer and byte length (preserving embedded zero bytes), writes a caller-owned BSON result buffer and byte length on success (returning `1`), or writes an owned JSON error string to `out_error` on failure (returning `0`). Release BSON result buffers with `wardrobe_free_bytes(result, result_length)` and error strings with `wardrobe_free_string`. Both owned results and error strings can outlive the handle. [Public header and pointer contract](bindings/c/include/wardrobe-client.h) · [Native distribution and linking](bindings/c/README.md)

## Native Binary and BSON Client Examples

Native binary values and BSON command execution are available on local persistent clients without converting binary payloads into JSON byte arrays or Base64 strings. Remote TCP and Unix-socket transport currently carries JSON frames only; remote BSON execution and remote commands containing native binary values return an explicit unsupported error rather than silently converting binary payloads into JSON.

### C

```c
uint8_t *result = NULL;
size_t result_length = 0;
char *error = NULL;
if (wardrobe_execute_bson(client, command_bson, command_length,
                          &result, &result_length, &error)) {
    /* Consume result[0..result_length] as a BSON CommandResult document. */
    wardrobe_free_bytes(result, result_length);
} else {
    fprintf(stderr, "Wardrobe error: %s\n", error ? error : "unknown");
    wardrobe_free_string(error);
}
```

### Rust

```rust
use wardrobe_embedded::{
    Binary, BinarySubtype, Command, DocumentMap, DocumentValue, OperationFilter,
    OperationOptions, ReadResult, WardrobeClient,
};

let client = WardrobeClient::open("./wardrobe-data")?;
let mut resource = DocumentMap::new();
resource.insert("_id".into(), DocumentValue::String("@resource:shader".into()));
resource.insert(
    "contents".into(),
    DocumentValue::binary_with_subtype(BinarySubtype::UserDefined(0x80), vec![0x00, 0xFF, 0x80]),
);
client.execute_command(Command::Upsert {
    payload: DocumentValue::Object(resource),
    filter: OperationFilter::drawer("resource"),
    options: OperationOptions::default(),
})?;
let bson_result = client.execute_bson(&read_command_bson)?;
```

### Python

```python
from wardrobe_client import WardrobeClient

with WardrobeClient.open("./wardrobe-data") as client:
    client.upsert(
        {"_id": "@resource:shader", "contents": b"\x00\xff\x80", "view": memoryview(b"\x01\x02")},
        "resource",
    )
    record = client.read("@resource:shader")["Record"]
    assert isinstance(record["contents"], bytes)
    raw_bson_result = client.execute_bson(read_command_bson)
```

### JavaScript

```javascript
const { WardrobeClient } = require('@wardrobe/client');

const client = await WardrobeClient.open('./wardrobe-data');
await client.upsert(
  { _id: '@resource:shader', contents: new Uint8Array([0x00, 0xff, 0x80]) },
  'resource'
);
const record = await client.read('@resource:shader');
const rawBsonResult = await client.executeBson(readCommandBson);
await client.close();
```

### TypeScript

```typescript
import { WardrobeClient, type WardrobeDocument } from '@wardrobe/client';

const client = await WardrobeClient.open('./wardrobe-data');
const doc: WardrobeDocument = {
  _id: '@resource:shader',
  contents: new Uint8Array([0x00, 0xff, 0x80]),
  raw: new ArrayBuffer(4)
};
await client.upsert(doc, 'resource');
const bsonResult: Uint8Array = await client.executeBson(readCommandBson);
await client.close();
```

## Language Binding Status Contract

JavaScript and TypeScript use `@wardrobe/client` for server connections and `@wardrobe/embedded` for local storage. Both packages expose `WardrobeClient` and accept the same serialized status requests:

```javascript
const wardrobes = await wardrobe.status('Wardrobes');
const bays = await wardrobe.status({ Bays: { wardrobe_name: 'catalog' } });
const drawers = await wardrobe.status({
  Drawers: { wardrobe_name: 'catalog', bay_name: 'public' }
});
```

TypeScript declares these as `StorageInventory[]`, `string[]`, and `StorageInventory[]` respectively. No result-side `Wardrobes`, `Bays`, or `Drawers` property is present.

Python uses `wardrobe-client` for server connections and `wardrobe-embedded` for local storage:

```python
wardrobes = wardrobe.status("Wardrobes")
bays = wardrobe.status({"Bays": {"wardrobe_name": "catalog"}})
drawers = wardrobe.status(
    {"Drawers": {"wardrobe_name": "catalog", "bay_name": "public"}}
)
```

Each value is returned as a Python list directly. The tagged objects above select the requested operation; they do not wrap the response payload.

An absent bay is `null` in JavaScript and TypeScript and `None` in Python. For example, `{ Drawers: { wardrobe_name: 'catalog', bay_name: null } }` and `{"Drawers": {"wardrobe_name": "catalog", "bay_name": None}}` list the drawers stored directly in `catalog`, and `{"create": {"Drawer": {"wardrobe_name": "catalog", "bay_name": None, "drawer_name": "book"}}}` creates one. The C ABI accepts the same JSON or BSON commands with `"bay_name": null`.

## Storage Format Compatibility

`wardrobe-client` and `wardrobe-embedded` publicly export `DocumentValue`, `DocumentMap`, `Binary`, and `BinarySubtype` for typed document execution and BSON/JSON interchange.

- **Canonical typed documents**: Internal command payloads, filters, execution results, and storage records use `DocumentValue`, supporting `Null`, `Bool`, `Int64`, `UInt64`, `Double`, `String`, `Binary(bson::Binary)`, `Array`, and `Object(DocumentMap)`.
- **BSON and JSON interchange**: `Command::from_bson_slice` / `Command::to_bson_vec` and `CommandResult::to_bson_vec` / `CommandResult::from_bson_slice` operate directly on BSON without JSON intermediaries. JSON serialization (`Command::from_json_slice` / `to_json_vec`, `CommandResult::from_json_slice` / `to_json_vec`, and `serde_json`) represents native binary values using standard BSON Extended JSON v2 (`{"$binary": {"base64": "...", "subType": "00"}}`) and never reinterprets ordinary arrays or strings as binary.
- **Numeric compatibility**: Unsigned 64-bit integers (`u64`) remain preserved internally, in WRDB version-2 records, and in JSON. At standard BSON boundaries, values `<= i64::MAX` encode as BSON `Int64`, and values `> i64::MAX` return an explicit `InvalidInput` error.
- **WRDB record encoding and compatibility**: Current record writes use version-2 WRDB frames with a field-count header, presence bitmap, and typed positional values resolved through the drawer field-name map. Native binary values use tag `0x0B` (`[0x0B][subtype: u8][varint len][raw contiguous bytes]`). Version-1 BSON-backed WRDB records and existing version-2 WRDB records remain readable without migration; older version-2 readers reject tag `0x0B` with `InvalidData`.
- **Binary filtering, indexing, and size limits**: Binary fields support typed equality (`$eq`, `$ne`, `$in`, matching both bytes and subtype), do not define range (`$gt`/`$gte`/`$lt`/`$lte`) or `order_by` ordering, and are skipped by secondary indexes. Single records are bounded by the WRDB 32-bit frame length (`u32::MAX`) and BSON's `i32::MAX` document size limit; oversized values are rejected explicitly rather than truncated.
- Current index writes use compact WIDX native binary frames; older BSON-backed index entries remain readable.
- Compaction rewrites live records and index entries into the current formats.
- Materialized secondary indexes provide ordered equality and numeric/string range candidates while preserving duplicate-key offsets.

## Configuration

Wardrobe exposes a shared configuration model used by server, CLI, and embedded engine.

The server loads TOML configuration files through `WardrobeConfig::from_toml_file` or `WardrobeConfig::from_toml_str`.

The embedded library accepts config structs and builders directly and does not automatically read global config files.

Current entry points:

```rust
pub fn open_with_config(config: WardrobeConfig) -> Result<Self>
pub fn builder() -> WardrobeEngineBuilder
```

Builder example:

```rust
WardrobeEngine::builder()
.directory("./data")
.max_cached_drawers(128)
.durability(DurabilityPolicy::Strict)
.open()?;
```

Current config surface:

```rust
pub struct WardrobeConfig {
pub data: DataConfig,
pub network: NetworkConfig,
pub cache: CacheConfig,
pub wal: WalConfig,
pub transactions: TransactionConfig,
pub security: SecurityConfig,
pub logging: ApplicationLoggingConfig,
}
```

TOML example:

```toml
[data]
directory = "./data"

[network]
tcp_enabled = true
tcp_bind = "127.0.0.1:24842"
unix_socket_enabled = false
unix_socket = "/tmp/wardrobe.sock"

[cache]
max_cached_drawers = 128

[wal]
durability = "strict"
checkpoint_size_bytes = 1048576
checkpoint_ops = 1000

[transactions]
enabled = true
log_directory = "./data/.transactions"
recovery = "automatic"

[security]
access_control_file = "_wardrobe_access_control.json"
auth_required = false

[logging]
level = "info"
format = "pretty"
destination = "stderr"
file = "./logs/wardrobe.log"
```

Distributed persistence is configured independently in the same `wardrobe.toml` file. `WardrobeConfig` ignores the `[distributed]` table; the unified embedded client loads it when opening a local path. The most specific layer wins, in order: storage root, wardrobe, bay, drawer. Remote source identity can be inherited separately from read, write, and validation settings. Drawers with no distributed strategy remain local-only.

```toml
[distributed]
remote_source = "wardrobe://127.0.0.1:24842"
source_id = "primary"
read_strategy = "validate_on_read"
write_strategy = "write_around"
validation_interval = "1s"
periodic_validation_interval = "30s"
offline_mode = "strict"
retry_delay = "200ms"

[distributed.drawers.book]
validation_interval = "0ms"
```

`validation_interval = "0ms"` always validates against the remote source. `offline_mode` is `strict` or `cached_fallback`. Conditional reads may send `if_source_id` and `if_revision`; an unchanged authoritative revision returns `ReadResult::Unchanged` without the record payload. Applications keep using the canonical `read`, `upsert`, `delete`, `count`, and `inspect` operations.

## Logging

Wardrobe distinguishes three log-like systems:

- WAL: durable command/write recovery log.
- Transaction log: atomicity and transaction recovery artifact.
- Application log: operator-facing observability stream.

Application logging is implemented as an explicit Wardrobe application logger plus `tracing` events. The server and CLI may initialize Wardrobe logging from command-line/config values. Embedded engine construction does not install or replace a global logger by default.

Current public logging hooks:

```rust
ApplicationLoggingConfig::from_parts(level, format, destination, file)?
init_application_logging(config)?
shutdown_application_logging()
application_logging_is_configured()
emit_application_log(ApplicationLogEvent::new(...))
```

Supported initial values:

```text
level: trace, debug, info, warn, error, off
format: pretty, json
destination: stderr, stdout, file
```

Logging configuration controls:

- level
- format
- destination
- file path

Application logs must not be used for recovery.

WAL and transaction logs must not be treated as operator-facing application logs.

Sensitive payload values, credentials, tokens, permissions, user records, and secrets should not be logged by default. Debug and trace logging remain redacted unless a future explicit unsafe diagnostic option is added.

The `wardrobe` CLI keeps command output and logs separated: command output remains stdout, while application logs default to stderr when enabled. `wardrobe-server` emits startup, shutdown, config, listener, connection, command execution, failure, recovery, backup/restore, and compaction events through the application logging stream.
