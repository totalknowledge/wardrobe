# Wardrobe General Reference

Core architecture, storage format, relationships, maintenance, CLI, and observability for Wardrobe (`0.26.1211`).

## Structural Vocabulary & Addressing

Wardrobe uses one structural hierarchy across API, CLI, protocol, and bindings:

- **`tenant`**: Isolated routing dimension (not a caller-chosen filesystem path). Cross-tenant traversal is rejected when scoped to a tenant. Non-tenant structural inquiries (`inspect`, `count`) aggregate across active tenant sibling files.
- **`wardrobe`**: Top-level logical storage scope (analogous to a database).
- **`bay`**: Flat namespace inside a wardrobe (analogous to a schema). Bays cannot be nested.
- **`drawer`**: Primary document container (analogous to a collection/table) carrying its own indexes, relationship metadata, delete rules, and schema metadata.
- **`record`**: Typed document (`DocumentValue`) stored inside a drawer.

### Addressing & Pointer Rules

- Structural path: `wardrobe/bay/drawer`.
- The bay is optional: `wardrobe//drawer` (empty bay, or `null`/`None` in structured arguments) is a drawer stored directly in the wardrobe directory. It is distinct from `wardrobe/bay/drawer`, is never moved into a `default` bay, and its pointers keep the empty bay (`@wardrobe//drawer:id`). `status drawers wardrobe//` lists such drawers.
- Canonical pointer forms:
  - `@drawer` — drawer-only pointer (create a new record in `drawer`).
  - `@drawer:record_id` — fully qualified record pointer within current scope.
  - `@storage_root/wardrobe_name/bay_name/drawer_name:document_id` — fully qualified cross-boundary pointer (requires direct clearance; rejected across tenants).
  - `record_id` — local ID (requires drawer from filter).
- Cross-boundary traversal (multi-wardrobe/cross-bay) requires explicit qualified paths and direct security clearance.

## Canonical Command Vocabulary

| Family | Operations |
| --- | --- |
| Document (RUDIC) | `read`, `upsert`, `delete`, `inspect`, `count` |
| Structural (CAD) | `create`, `alter`, `drop` |
| Maintenance | `compact`, `backup`, `restore` |
| Admin / Runtime | `grant`, `revoke`, `status` |
| Atomicity | `batch`, interactive transactions (`begin_transaction`, `execute_in_transaction`, `commit_transaction`, `rollback_transaction`) |

- `delete` removes **records only** (never structures, rules, or users). Drawer-only `delete` without a query is rejected.
- `drop` removes **structures, schema rules, and users** (never individual records).
- `upsert` accepts either one object or a top-level array (bulk upsert) and returns stored pointers in input order.
- Status payloads (`wardrobes`, `bays`, `drawers`, etc.) return raw arrays/values directly without `Wardrobes`/`Bays`/`Drawers` result-side wrapper keys.

## Storage Format (WRDB & WIDX) & Indexing

Primary on-disk artifacts owned by the embedded engine:

- Drawer data files: `*.drw` (tenant sibling files beneath drawer level, e.g., `drawername.tenant.drw`)
- Drawer index files: `*_index.drw` (drawer-level, including reverse relationship mappings — no separate sidecar)
- Drawer metadata files: `*_meta.drw`
- Catalog registry: `.catalog.drw` (`CATALOG_FILE_NAME`)
- Logical WAL & Transaction WAL files (`WAL_FILE_NAME`, `.transactions/`)
- Server access-control registry: `_wardrobe_access_control.json`

### Binary Record & Index Framing

- **WRDB v2**: Self-describing positional value stream with field-count header, presence bitmap, and drawer field-name map. WRDB v1 (BSON-backed) remains readable without mandatory migration.
- **Native binary values**: Value tag `0x0B` encoded as `[0x0B][subtype: u8][varint byte length][raw bytes]`. Preserves `bson::BinarySubtype` without Base64 or integer-array expansion. Older v2 readers reject `0x0B` with `InvalidData`.
- **JSON Extended JSON v2**: Native binary values serialize in JSON as `{"$binary": {"base64": "...", "subType": "<2-hex>"}}`.
- **Numeric rules**: `u64` is preserved internally, in WRDB v2, and in JSON. At standard BSON boundaries, `u64 <= i64::MAX` encodes as BSON `Int64`; `u64 > i64::MAX` returns `InvalidInput` rather than truncating.
- **Size bounds**: WRDB frame length header is `u32::MAX`; standard BSON documents are bounded by `i32::MAX`.
- **WIDX indexes**: Compact native binary frames storing field tokens directly (legacy BSON and WIDX v1 entries remain readable). Secondary indexes use ordered B+ tree-style structures supporting equality and numeric/string range candidates while preserving duplicate-key offsets.
- **Binary field query/index limits**: Binary fields support typed equality (`$eq`, `$ne`, `$in`, matching bytes + subtype), do not define range (`$gt`/`$gte`/`$lt`/`$lte`) or `order_by` ordering, and are skipped by secondary indexes.

## Relationships, Nested Objects, and Hydration

Each nested object or array element inside an `upsert` payload is classified independently by `_id`:

| Nested object shape | Engine behavior |
| --- | --- |
| No `_id` field | **Inlined**: stored as embedded value inside the parent record. |
| `_id` populated, no other fields | **Linked**: strict reference; parent stores pointer, child record untouched. |
| `_id` populated + additional fields | **Updated**: cascade-upserts the child record and stores pointer in parent. |
| `_id` present but blank (`null` or `""`) | **Created**: inserts new child in declared `target_drawer` (or inferred drawer, e.g., `line_items` -> `line_item`) and stores generated pointer. |
| Direct `@drawer:id` string | Stored as reference pointer. |

Important caveats:
- A populated non-pointer `_id` string in an undeclared field stays inline as data unless the field declares a relationship with `target_drawer`.
- A relationship rule with `"inline": true` (or `"type": "inline"`) is never decomposed even when nested objects carry `_id`.
- Removing a reference field dissolves the relationship edge.
- Reads hydrate referenced graphs by default; pass `hydrate: false` (or `exclude_hydration`) in options to keep stored pointer strings unresolved.
- Supported schema rules via `alter` / `drop`: `index`, `key`, `constraint` (e.g., `unique`, `non-null`), `relationship`, `cascade-delete`, and `trigger`.

## WAL, Durability, Compaction, Backup & Restore

- **Durability policies**: `DurabilityPolicy::Strict` (default, per-commit fsync) or grouped commit (`grouped` with window ms and max batch size).
- **WAL & Recovery**: Logical WAL records storage mutations; transaction WAL records multi-command atomicity. Both use native binary framing (`\x00WDTX\x01`, `\x00WDCB\x01`) when carrying binary values. `ReadWrite` open replays root WAL and replays routed WALs on route open. `ReadOnly` open rejects uncheckpointed committed transactions with `RecoveryRequiredError` — reopen with `ReadWrite` and call `close_checked` to replay and checkpoint.
- **Compaction (`compact`)**: Reclaims tombstone space and rewrites live records/indexes into current WRDB v2 / WIDX formats (`CompactMode::Vacuum` or `CompactMode::Migrate`).
- **Backup & Restore**: Structural archive operations (`BackupArchive`, `.wrb` in CLI) scoped to a wardrobe, bay, or drawer — not raw filesystem copies. `backup` works in `ReadOnly` mode (stages private copies outside the storage root); `restore` requires `ReadWrite`.

## Wardrobe CLI (`wardrobe-cli` crate / `wardrobe` binary)

The first positional argument is always the connection context (local directory path, `wardrobe://host:port`, `wardrobe+unix:///path.sock`, or local security directory for `identity`/`certificate` commands). Without a command, `wardrobe` enters an interactive REPL; piped stdin executes one command.

```bash
wardrobe <connection> [--pretty] [--profile <profile.toml>] \
  [--log-level <trace|debug|info|warn|error|off>] \
  [--log-format <pretty|json>] [--log-destination <stderr|stdout|file>] [--log-file <path>] \
  <command> [args...]
```

Common CLI commands (canonical names only — no compatibility aliases):

```bash
# Structural
wardrobe ./data create wardrobe inventory
wardrobe ./data create bay inventory/public
wardrobe ./data create drawer inventory/public/book
wardrobe ./data status wardrobes
wardrobe ./data status bays inventory
wardrobe ./data status drawers inventory/public
wardrobe ./data drop drawer inventory/public/book

# RUDIC + batch
wardrobe ./data upsert inventory/public/book '{"_id":"book-01","title":"The Lantern Index"}'
wardrobe ./data read inventory/public/book '{"title":"The Lantern Index"}'
wardrobe ./data count inventory/public/book
wardrobe ./data inspect inventory/public/book
wardrobe ./data delete inventory/public/book '{"_id":"book-01"}'
wardrobe ./data batch '[{"upsert":{"payload":{"_id":"u1","name":"Alice"},"filter":{"Drawer":"users"},"options":{}}}]'

# Schema rules
wardrobe ./data alter index inventory/public/book author_id
wardrobe ./data alter constraint inventory/public/book isbn unique
wardrobe ./data alter relationship inventory/public/book author_id inventory/public/person
wardrobe ./data alter cascade-delete inventory/public/book author_id
wardrobe ./data drop index inventory/public/book author_id

# Maintenance (compact fans out across wardrobe/bay/drawer)
wardrobe ./data compact inventory/public
wardrobe ./data backup inventory/public ./backups/public.wrb
wardrobe ./data restore inventory/public-copy ./backups/public.wrb

# Remote access control (requires server target)
wardrobe wardrobe://localhost:24842 --profile ./admin/profile.toml \
  create user '{"username":"alice","role":"operator","certificate_identities":["wardrobe:user:alice"]}'
wardrobe wardrobe://localhost:24842 --profile ./admin/profile.toml \
  grant permission alice inventory/public:rud
wardrobe wardrobe://localhost:24842 --profile ./admin/profile.toml \
  revoke permission alice inventory/public:d
wardrobe wardrobe://localhost:24842 --profile ./admin/profile.toml drop user alice
```

## Application Logging

Wardrobe has **three separate log-like systems**:
1. **Application logs**: Operator-facing structured diagnostics (`tracing` + Wardrobe logger). Never used for recovery.
2. **Logical WAL**: Durable storage recovery records.
3. **Transaction WAL**: Transaction atomicity and recovery records.

- Application logging is `off` by default in embedded and CLI usage; when enabled in CLI, logs write to `stderr` so `stdout` stays clean JSON.
- Embedded `WardrobeEngine::open` does not install or override a host's global logger; hosts can call `init_application_logging(config)` or subscribe via `tracing`.
- Raw record payloads, credentials, tokens, permission payloads, and user records are never logged by default.

## Licensing

- `wardrobe-embedded`, `wardrobe-client`, `wardrobe-cli`, all language bindings, and `samples/`: **MIT**.
- `wardrobe-server`: **Business Source License 1.1** (converting to GPLv2+ on July 22, 2030).
