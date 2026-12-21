---
name: wardrobe
description: Build, configure, query, administer, and integrate with Wardrobe — a BSON/graph-aware document database written in Rust with an embedded engine, standalone server, CLI, and Rust, Python, C/C++, and JavaScript/TypeScript bindings. Trigger on Wardrobe storage modeling, schema/relationship rules, RUDIC operations, client/server setup, TLS/PKI, CLI workflows, or language binding tasks.
---

# Wardrobe

Wardrobe (`0.26.1221`) preserves one data model, one command model, and one client surface across embedded files, TCP (mTLS), and Unix sockets.

## Core Best Practices

1. **Deployment-Neutral Architecture First**
   - Always use the canonical structural model (`tenant` -> `wardrobe` -> `bay` -> `drawer` -> document). Bays are flat and cannot be nested. A drawer may live directly in a wardrobe: `wardrobe//drawer`, or `null`/`None` for the bay. Do not invent a `default` bay.
   - Use canonical RUDIC data verbs (`read`, `upsert`, `delete`, `inspect`, `count`) alongside `status`, `create`, `alter`, `drop`, `compact`, `backup`, `restore`, `grant`, `revoke`, `batch`, and interactive transactions so code works identically across embedded and server-backed targets.
   - Never reintroduce removed legacy command names (`FindAll`, `FindById`, `FindByFilter`, `DeleteByFilter`, `BulkUpsert`, `Vacuum`, `Migrate`). Bulk upserts are top-level arrays passed to `upsert`.

2. **Embedded vs. Client Selection**
   - Default to `WardrobeEngine` (embedded) for single-process desktop tools, games, CLI utilities, and local caches. Local opens support `ReadWrite` (default, exclusive OS lock) and `ReadOnly` (shared OS lock across finalized/checkpointed storage).
   - Use `WardrobeClient` (`wardrobe://host:24842` with a `profile.toml` mTLS profile or `wardrobe+unix:///path.sock`) when multi-process or networked access is needed. Remote opens accept `ReadWrite` and `ReadOnly`. A remote `ReadOnly` handle rejects writes, mutating batches, and transactions before they are sent.
   - Open one handle/client, reuse it across operations, and close cleanly. After local writes that must be readable immediately as `ReadOnly` or packaged, call Rust `close_checked` or C `wardrobe_close_checked`. Python and JavaScript expose `close()` only; that release does not checkpoint.

3. **Relationship & Hydration Discipline**
   - Persist application objects directly. Nested objects and array elements without `_id` remain embedded values in the parent record — do not decompose ordinary fields into drawers or stringify objects/arrays into `*Json` fields.
   - `_id`-bearing nested objects express relationships:
     - `_id` only -> strict reference link (child untouched).
     - `_id` + fields -> cascade-upsert child and store pointer in parent.
     - blank `_id` (`null` or `""`) -> create child in declared/inferred target drawer and store generated pointer.
     - direct `@drawer:id` string -> stored reference pointer.
   - Set `hydrate: false` (`OperationOptions::hydrate(false)`) when reading stored pointers without resolving document graphs.

4. **Payload Intake & Logging**
   - Rely on Wardrobe's BSON/UTF-8 JSON auto-detection (and explicit `*_json` / `*JSON` wrappers where typed string APIs exist). Native binary payloads and raw BSON execution are supported on local embedded clients; remote transports carry JSON frames only.
   - Keep application logs strictly separate from recovery: application logs are operator diagnostics only (off by default in embedded/CLI, redacted of payloads/credentials). Logical WAL and transaction WAL handle durability and crash recovery.

5. **Verification**
   - Verify Rust workspace changes with `cargo test --workspace`.
   - Run targeted binding/sample checks when touching bindings or examples (`cargo test -p wardrobe-c`, `cargo run -p basic-usage`, Node/Python sample runs).

## On-Demand Reference Routing

Read **ONLY** the matching `references/*.md` file(s) needed for the current task before writing code or commands:

| Task / Subsystem | Read this file |
| --- | --- |
| Structural vocabulary (`wardrobe`/`bay`/`drawer`/`tenant`), WRDB/WIDX format, indexing, relationship/cascade rules, WAL/backup/compaction, `wardrobe` CLI, application logging | [references/general.md](references/general.md) |
| `wardrobe-embedded`: `WardrobeEngine`, `WardrobeEngineBuilder`, `WardrobeConfig`, `StorageCoordinate`/`StorageScope`, `OperationFilter`/`OperationOptions`, local `ReadOnly` shared readers, `execute`/`execute_in_scope`, batches & transactions | [references/embedded.md](references/embedded.md) |
| `wardrobe-server`: daemon CLI flags, `wardrobe.toml`, TCP/Unix listeners, TLS modes (`managed`, `external`, `disabled`), PKI lifecycle (`init`, `bootstrap-admin`, `identity`/`certificate`, `reissue-server-certificate`, `rotate-ca`), `_wardrobe_access_control.json` | [references/server.md](references/server.md) |
| `wardrobe-client`: connection targets (`wardrobe://`, `wardrobe+unix://`, local paths), `profile.toml` mTLS auth, lifecycle (open once, reuse, close/drop), remote `ReadWrite` constraints, protocol framing | [references/client.md](references/client.md) |
| Rust usage (`wardrobe_embedded` & `wardrobe_client`), typed `StatusRequest` constructors (`wardrobes()`, `bays()`, `drawers()`), `ReadResult`/`UpsertResult` handling, BSON/JSON intake, `samples/basic-usage` patterns | [references/rust.md](references/rust.md) |
| Python 3.10+ (`wardrobe-embedded`, `wardrobe-client`), context managers, direct list returns from `status`, dict/bytes BSON/JSON intake, `samples/python` conventions | [references/python.md](references/python.md) |
| C / C++ ABI (`bindings/c`, `wardrobe-client.h`, `libwardrobe-client.so`/`.a`), explicit-length binary vs. `*_json` functions, ownership & free rules, error handling, `samples/c-abi` | [references/c-abi.md](references/c-abi.md) |
| JavaScript & TypeScript (Node.js 24+, `@wardrobe/embedded`, `@wardrobe/client`), TS types, async lifecycle, direct status arrays, unwrapped reads, `samples/javascript` & `samples/typescript` | [references/js-ts.md](references/js-ts.md) |
