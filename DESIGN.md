# Wardrobe Design

This document reflects workspace release `0.26.1221`.

## Purpose

Wardrobe is a document database platform designed to preserve one storage model and one client-facing programming model across multiple deployment shapes.

Wardrobe currently runs as:

- Embedded file-backed storage
- TCP server-backed storage
- Unix socket-backed storage

The architectural goal is still simple:

> One data model. One command model. One client surface.

`WardrobeEngine` owns local embedded behavior. `WardrobeClient` owns TCP and Unix-socket server connections.

When a local storage root contains a `[distributed]` section in `wardrobe.toml`, the unified `wardrobe_embedded::WardrobeClient` coordinates the existing local engine with a remote Wardrobe source. Phase I supports write-around writes and validate-on-read caching. Unconfigured drawers stay local-only. `WardrobeEngine` and `wardrobe-server` remain local-authoritative and do not open outbound cache connections.

---

## Product Family

The current workspace is organized around the following deliverables and supporting tools.

| Project | Purpose |
|---|---|
| `wardrobe-embedded` | Embedded storage engine and command model |
| `wardrobe-client` | TCP and Unix-socket client and protocol framing |
| `wardrobe-server` | Standalone daemon that executes the shared command surface remotely |
| `wardrobe-cli` crate / `wardrobe` binary | Administrative and operational command-line tooling |
| `@wardrobe/client` / `@wardrobe/embedded` | JavaScript and TypeScript server and embedded packages |
| `wardrobe-client` / `wardrobe-embedded` | Python server and embedded packages |
| `wardrobe-c` | C ABI bridge |
| `wardrobe-benchmark` | Cross-engine performance and storage comparison harness |

The language bindings build on the same engine and command surface rather than introducing separate storage authorities.

---

## Shared Structural Model

Wardrobe has four main structural layers plus an optional routing dimension:

- `tenant`
- `wardrobe`
- `bay`
- `drawer`
- `record`

The user-facing CLI uses `wardrobe` and `bay`. The Rust API uses the engine terms `database` and `schema`.

The mapping is direct:

- `wardrobe` = `database`
- `bay` = `schema`
- `drawer` = `drawer`

This vocabulary split is presentation-level only. The storage and routing model is the same.

### Tenant

A tenant is a routing scope for isolated execution. It is not the same thing as a filesystem path chosen by the caller.

### Wardrobe / Database

The top-level logical storage boundary for most lifecycle commands.

### Bay / Schema

A namespace inside a wardrobe. Bays are intentionally flat and cannot be nested.

### Drawer

The primary record container. A drawer is closest to a document collection, but it also carries indexes, relationship metadata, delete rules, and optional schema metadata.

### Record

A typed document (`DocumentValue`) stored inside a drawer, supporting null, booleans, signed and unsigned 64-bit integers, finite doubles, strings, native binary payloads with BSON binary subtypes, arrays, and nested objects. Record identifiers may be addressed directly or through fully qualified pointers.

---

## Capability Model

The CLI help output and `NOTES.txt` describe the current command families:

- Structural and lifecycle management: `create`, `alter`, `drop`
- Document mutations and queries: `read`, `upsert`, `delete`, `inspect`, `count`
- Maintenance: `compact`, `backup`, `restore`
- Server access control and runtime status: `create user`, `drop user`, `grant permission`, `revoke permission`, `status`

These are not CLI-only concepts. They map onto the same engine and protocol operations used by `WardrobeClient`, `WardrobeEngine`, and `wardrobe-server`.

---

## Command Model

Wardrobe uses the same operation vocabulary across embedded execution and remote transport.

- `WardrobeEngine` executes typed `Command` requests locally and produces `CommandResult` values
- `WardrobeClient` builds remote requests using its transport models
- `wardrobe-server` deserializes commands and hands them to its engine-backed executor
- the `wardrobe` CLI issues the same command families regardless of whether the target is embedded or remote

### Document Model and Interchange Boundaries

`wardrobe-embedded` uses a single canonical typed document representation, `DocumentValue` (`DocumentMap = BTreeMap<String, DocumentValue>`), throughout command execution, query filtering, hierarchical hydration, WAL persistence, and storage encoding. It reuses `bson::Binary` and `bson::spec::BinarySubtype` for native binary payloads while preserving unsigned 64-bit integers (`u64`) alongside signed 64-bit integers (`i64`).

- **BSON interchange**: `Command::from_bson_slice` / `from_bson_document` deserialize all canonical operation families directly from BSON into `Command` and `DocumentValue`, and `CommandResult::to_bson_vec` / `to_bson_document` serialize results directly to BSON without any intermediate JSON or Base64 conversion.
- **JSON interchange**: JSON commands and results deserialize into and serialize from the same `DocumentValue` model. Native binary values use standard BSON Extended JSON v2 (`{"$binary": {"base64": "<base64>", "subType": "<2-hex-digits>"}}`), keeping binary values strictly distinct from ordinary integer arrays, strings, empty arrays/objects, and null.
- **Numeric compatibility**: Full `u64` values are preserved internally, in WRDB version-2 records, and in JSON. At standard BSON boundaries, `UInt64` values `<= i64::MAX` encode losslessly as BSON `Int64`, while values `> i64::MAX` return an explicit `InvalidInput` error rather than truncating, overflowing, or converting to floating point.
- **Hierarchical, filter, and index semantics**: Native binary values are scalar document values (including inside nested objects and arrays) and are never decomposed into independent drawers or treated as relationships. Filters support typed binary equality (`$eq`, `$ne`, `$in`, comparing bytes and subtype) without defining arbitrary ordering for `$gt`/`$gte`/`$lt`/`$lte` or `order_by`. Secondary indexes skip binary values so large binary blobs are never indexed automatically.

### Access Mode Contract

`wardrobe-client` owns the shared `AccessMode`, `CommandAccess`, and `AccessModeError` types. `wardrobe-embedded` re-exports those types and exhaustively maps its existing `Command` and `StatusRequest` variants to the shared requirements. This follows the existing dependency direction and keeps the network client independent of storage. The validator works on classified requests in memory and reports a typed cause through Wardrobe's existing `std::io::Result` convention. See the [access mode API](API.md#access-modes) for the classification table and default.

The embedded engine applies the shared access requirements before dispatch and passes its immutable mode to routed databases and drawers. Read-only initialization loads the catalog, checks existing storage and WALs, and builds reverse relationship indexes in memory. Drawer loading uses read-only file descriptors, validates the primary index against the data, and reconstructs secondary indexes in memory when needed. Read-only queries and eviction skip migration, index repairs, metadata flushing, and checkpointing. Backup compacts private copies staged outside the source root.

Local access and the server take a shared operating-system lock for `ReadOnly` and an exclusive lock for `ReadWrite`. The lock stays held for the life of the engine and the operating system releases it when the process exits. Read-only access leaves database files unchanged. All processes using a storage root should run the same lock protocol.

The read-only WAL check shares transaction selection with ordinary recovery and rejects committed transactions beyond the checkpoint. It also rejects incomplete transaction records, truncated frames, and malformed checkpoint metadata. Read-write recovery processes the root WAL during open and processes routed WALs when opening those routes. A checked close syncs the written database files and checkpoints the root and open routes while retaining the exclusive lock.

---

## Addressing and Routing Rules

Wardrobe accepts either a filesystem path or a Wardrobe URI as the connection context.

Examples:

```text
./data
wardrobe://local/./data
wardrobe://localhost:24842
wardrobe+unix:///tmp/wardrobe.sock
```

Structural paths are expressed as:

```text
wardrobe/bay/drawer
```

The bay component is optional. An empty bay (`wardrobe//drawer`) identifies a drawer stored directly in the wardrobe directory (`<root>/wardrobe/drawer.drw`); a `null` bay in structured arguments means the same. The empty component is never collapsed or replaced by a `default` bay, the absent bay is never registered as a named bay, and a top-level drawer may share its name with a drawer inside a named bay.

Important routing rules:

- A drawer address without a bay (`wardrobe//drawer`) routes to the wardrobe directory itself; there is no default bay
- Fully qualified document pointers may bypass positional path arguments entirely:
  `@storage_root/wardrobe_name/bay_name/drawer_name:document_id`
- Cross-boundary traversal is allowed only when the executing context has direct clearance and the request uses explicit fully qualified paths
- When execution is scoped to a tenant, cross-tenant traversal is rejected
- Non-tenant structural inquiries such as `inspect` and `count` aggregate across active tenant sibling files for the targeted drawer

---

## Storage Architecture

Current on-disk storage uses versioned binary files owned by the embedded engine.

Primary artifacts:

- Drawer data files: `*.drw`
- Drawer index files: `*_index.drw`
- Drawer metadata files: `*_meta.drw`
- Catalog registry: `.catalog.drw`
- Logical and transaction WAL files
- Server access-control registry: `_wardrobe_access_control.json`

New data records use version-2 WRDB frames with a native positional value stream and presence bitmap keyed by the drawer field-name map. Native binary values use value tag `0x0B` encoded as `[0x0B][subtype: u8][varint byte length][raw contiguous bytes]`, preserving subtype metadata without Base64 or per-byte integer expansion. Because WRDB version 2 uses a self-describing tagged value stream, existing WRDB version-1 BSON-backed records, existing WRDB version-2 records, and existing field maps remain readable without mandatory migration, while older version-2 readers explicitly reject tag `0x0B` with `InvalidData` instead of silently misinterpreting binary payloads. Transaction and logical WAL entries carrying binary values use native binary framing (`\x00WDTX\x01` and `\x00WDCB\x01`) while keeping non-binary WAL entries compatible with existing JSON-encoded logs. Compaction rewrites live records using the current native format. Individual WRDB frames are bounded by the 32-bit frame length header (`u32::MAX` bytes), and standard BSON interchange documents are bounded by the signed 32-bit BSON document size limit (`i32::MAX` bytes).

Indexes use compact WIDX native binary frames. Current frames store the field token directly so extending the field map preserves existing index entries. Readers support older BSON-backed and WIDX version 1 entries. When a growing map can change the meaning of legacy secondary index positions, the engine derives those entries from the drawer records. Materialized secondary indexes use ordered B+ tree-style structures for equality and numeric or string range candidate lookup. Reverse relationship mappings are maintained inside drawer index storage rather than in a separate sidecar file.

The drawer remains the core persistence unit. Indexes, relationship metadata, delete rules, and schema metadata remain attached to that unit.

Tenant storage follows the current documented strategy:

- Tenant data may live in separate files beneath the drawer level
- Drawer-level indexes and metadata remain associated with the drawer namespace so uniqueness checks and aggregate inspection stay fast

The engine remains the source of truth for reading and mutating all of these artifacts.

---

## Inspection, Maintenance, and Recovery

Wardrobe now exposes a fuller operational surface through both the engine and the client:

- `inspect_drawer` for raw size, count, register, and fragmentation metrics
- `check_path` for physical presence and sanity checks
- `diagnose_storage` for high-level storage health summaries
- `compact` / `CompactRequest` for storage reclamation and migration maintenance
- `verify_wal` for write-ahead log inspection
- `backup_archive` and `restore_archive` for scope-aware archive workflows

Backup and restore are structural operations, not just filesystem copies. The engine produces and consumes archive envelopes that can move through the remote protocol as structured data.

---

## Observability

Wardrobe deliberately keeps operator-facing application logs separate from recovery artifacts.

- Application logs describe runtime behavior such as server startup, shutdown, config loading, listener binding, accepted connections, command start/end/failure, recovery activity, backup/restore, and compaction.
- Logical WAL records are durability and recovery data for storage mutations.
- Transaction WAL records are transaction atomicity and transaction recovery data.

Application logs are never replayed for recovery. WAL and transaction WAL files are never treated as human-facing application log streams.

`wardrobe-server` owns logging initialization for daemon mode. The `wardrobe` CLI can opt into the same logging controls while keeping command output on stdout and logs on stderr by default. Embedded `WardrobeEngine` construction does not install global logging; host applications either configure Wardrobe logging explicitly or install their own `tracing` subscriber.

Application events should include structured fields where possible, such as operation, command, drawer, wardrobe/database, bay/schema, tenant, duration, and success/failure state. Events must not log raw record payloads, credentials, tokens, permission payloads, or user records by default.

---

## Schema and Relationship Management

Wardrobe supports schema-adjacent control without abandoning the document model.

The current administrative surface can attach or remove:

- secondary indexes
- keys
- constraints
- triggers
- relationships
- cascade-delete rules

Those mutations flow through `alter` and `drop` in the Rust API and the matching CLI command families.

Nested JSON values without `_id` remain embedded in their parent record, including nested objects and array elements. Each nested object (or array element) is classified by its `_id`:

- no `_id` field: inlined, stored inside the parent record
- `_id` populated with no other fields: linked, the parent stores the pointer and the child record is not touched
- `_id` populated with other fields: updated, the child record is upserted and the parent stores the pointer
- `_id` present but blank (`null` or `""`): created, a new child record is written to the field's target drawer (the declared `target_drawer`, otherwise the drawer inferred from the field name, such as `line_items` → `line_item`) and its generated pointer replaces the element in the parent

A populated `_id` must be a drawer pointer (`@line_item:li1`) unless the field declares a relationship with a `target_drawer`; a plain `_id` string in an undeclared field stays inline as data. A field whose relationship rule sets `"inline": true` (or `"type": "inline"`) is never decomposed, even when its objects carry `_id`. Removing the field dissolves the relationship edge.

---

## Access Control

Embedded and remote modes intentionally differ here.

### Embedded Mode

Embedded mode relies on operating-system filesystem permissions. If the current process can read and write the target path, the engine treats that as sufficient authority for local execution.

### Remote Mode

Remote mode currently exposes built-in server-side authorization management through command execution and the access-control registry file `_wardrobe_access_control.json`.

The supported administrative operations are:

- create user
- drop user
- grant permission
- revoke permission

Permission scopes are normalized as:

```text
wardrobe[/bay[/drawer]]:rights
```

where `rights` is a non-empty combination of:

- `r` read
- `u` update
- `d` delete
- `i` inspect

`WardrobeClient` accepts only TCP and Unix-socket server targets. Remote clients reuse a bounded pool of connections. The default pool size is one connection. Pool identity is fixed to the target and certificate credentials. Transactions stay pinned to the connection that began them. Remote clients store the requested `ReadOnly` or `ReadWrite` mode and reject commands that the mode does not permit before dispatch. Shutdown stops new acquisitions, wakes waiters, releases idle connections, and lets in-flight requests finish. `WardrobeEngine` can execute access-control operations directly for local administration and server integration.

Transport authentication and hardening can be layered on top of this, but the current implementation's concrete built-in surface is the authorization registry and its command handlers.

---

## Discovery and Lifecycle

Wardrobe supports explicit discovery and provisioning.

Discovery surfaces:

- `status(StatusRequest::tenants())`
- `status(StatusRequest::wardrobes())`
- `status(StatusRequest::bays(...))`
- `status(StatusRequest::drawers(...))`

These typed Rust requests return their concrete values directly. Wardrobe and drawer discovery return `Vec<StorageInventory>`, while bay discovery returns `Vec<String>`. The serialized result is `{"status":[...]}`; status payloads do not carry `Wardrobes`, `Bays`, or `Drawers` result tags.

Lifecycle surfaces:

- `create(CreateRequest::wardrobe(...))`
- `create(CreateRequest::bay(...))`
- `create(CreateRequest::drawer(...))`
- `drop(DropRequest::wardrobe(...))`
- `drop(DropRequest::bay(...))`
- `drop(DropRequest::drawer(...))`
- `register_tenant_route`

The CLI presents these as `status`, `create`, and `drop` across wardrobes, bays, drawers, and tenants. The Rust API keeps the database/schema naming but executes the same structural intent.

---

## Transport Layer

The network protocol uses framed request and response messages carrying serialized `Command` and `CommandResult` payloads.

Frame writers emit the fixed header and payload directly. Persistent TCP clients keep `TCP_NODELAY` enabled, and direct socket paths avoid forcing an extra buffered flush per command while retaining magic, opcode, and payload-length validation.

Because Wardrobe is pre-stable, the protocol does not keep aliases for removed command names. Clients should send the canonical variants: `Read`, `Upsert`, `Delete`, `Inspect`, `Count`, `Compact`, `Create`, `Alter`, `Drop`, `Backup`, `Restore`, `Grant`, `Revoke`, and `Status`.

Supported transports:

- TCP
- Unix sockets

Client pools lease one connection per request. Unix sockets use the same pool limits and timeouts as TCP, without TLS. Server `--connection-pool-limit` caps active workers and is separate from the client pool size. `--idle-timeout-ms` disconnects idle clients, and `--handshake-timeout-ms` bounds TLS handshake and first-byte wait.

`DriverKind` currently has three concrete variants:

- `Embedded`
- `Network`
- `UnixSocket`

The client surface should remain stable even when the deployment target changes.

---

## Language Bindings and Tooling

The delivered bindings intentionally separate server-only packages from embedded native packages so network consumers do not have to load a native storage artifact:

- JavaScript/TypeScript: `@wardrobe/client` and `@wardrobe/embedded`
- Python: `wardrobe-client` and `wardrobe-embedded`
- C ABI: `wardrobe-c`

Both JavaScript/TypeScript packages expose `WardrobeClient`. Python exposes `WardrobeClient` for server connections and `WardrobeEmbedded` for in-process storage. All bindings serialize the shared command model and return flat status arrays for database, schema, and drawer discovery.

The embedded JavaScript, TypeScript, and Python samples run the same publishing-house workflow against repository-root `./wardrobe` storage, using separate `public_js`, `public_ts`, and `public_py` bays.

---

## Licensing Boundaries

The workspace does not use one repository-wide license:

- `wardrobe-embedded`, `wardrobe-client`, `wardrobe-cli`, language bindings, and samples use MIT.
- `wardrobe-server` uses Business Source License 1.1 with a July 22, 2030 change date to GPL version 2 or later.

Each component's license file is authoritative.

---

## Near-Term Direction

Current design priorities are:

- keep the command surface aligned across engine, client, CLI, and server
- continue shifting structural discovery and routing toward catalog-backed behavior
- preserve remote parity for inspection, recovery, schema management, and access control
- preserve binding parity as the package surfaces mature toward publication
- continue measuring equality, range, traversal, mutation, purge, compaction, and storage behavior across the benchmark matrix

The north star has not changed:

- one data model
- one command model
- one client surface
- multiple deployment modes
