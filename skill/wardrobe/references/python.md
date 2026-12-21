# Wardrobe Python Reference

Python 3.10+ bindings (`0.26.1211`, MIT): `wardrobe-client` and `wardrobe-embedded`.

## Packages & Imports

| Package | Role | Transport / Backend |
| --- | --- | --- |
| `wardrobe-client` | Primary client (`WardrobeClient`, `WardrobeTransaction`, `relationship_request`) | Pure Python TCP / mTLS / Unix sockets; auto-loads `wardrobe-embedded` on local paths |
| `wardrobe-embedded` | Native local storage (`WardrobeEmbedded`, PyO3/maturin extension — does **not** use C ABI) | In-process Rust `WardrobeEngine` |

Install `wardrobe-client` alone for server-only apps; install both `wardrobe-client` and `wardrobe-embedded` for local storage.

```python
from wardrobe_client import WardrobeClient, WardrobeTransaction, relationship_request
from wardrobe_embedded import WardrobeEmbedded
```

## Connection & Lifecycle

Always prefer context managers so sockets and local storage locks release cleanly on exit:

```python
# Local embedded (requires wardrobe-embedded)
with WardrobeClient.open("./wardrobe") as client:
    ...

# Local ReadOnly shared reader (after finalized ReadWrite close)
with WardrobeClient.open("file://./wardrobe", access_mode="read_only") as reader:
    ...

# Mutual-TLS TCP via profile.toml
with WardrobeClient.open(
    "wardrobe://127.0.0.1:24842",
    profile="./profiles/adminuser/profile.toml",
    timeout=10.0,
) as client:
    ...

# Explicit TLS dict
with WardrobeClient.open(
    "wardrobe://127.0.0.1:24842",
    tls={
        "ca_cert": "./ca.crt",
        "client_cert": "./client.crt",
        "client_key": "./client.key",
        "server_name": "localhost",
    },
) as client:
    ...

# Unix socket
with WardrobeClient.open("wardrobe+unix:///tmp/wardrobe.sock") as client:
    ...

# Direct embedded class
with WardrobeEmbedded.open("./wardrobe", access_mode="read_write") as engine:
    ...
```

- Calling any method after `close()` raises `RuntimeError`. `close()` does not checkpoint. Use Rust `close_checked` or C `wardrobe_close_checked` before a `ReadOnly` reopen or packaging.
- Opening a remote target with `access_mode="read_only"` succeeds. Writes then raise `PermissionError` before the command is sent. One client serializes calls with a lock. `close()` releases the pool after the current call finishes.
- Passing `profile` or `tls` with a local path or Unix socket raises `ValueError`.

## Status, RUDIC, Return Shapes & Intake

### Direct List Returns from `status`

Status calls return raw Python lists/values directly without `Wardrobes`/`Bays`/`Drawers` result wrappers:

```python
wardrobes = client.status("Wardrobes")  # list[dict] (StorageInventory)
bays = client.status({"Bays": {"wardrobe_name": "publishing-house"}})  # list[str]
drawers = client.status(
    {"Drawers": {"wardrobe_name": "publishing-house", "bay_name": "public_py"}}
)  # list[dict]
```

### Important: Python `read()` & `upsert()` Return Shapes

Unlike JavaScript/TypeScript, Python convenience methods **preserve the read/upsert variant dict**:

```python
res = client.upsert({"_id": "book_001", "title": "The Quantum Horizon"}, "book")
pointer = res["Pointers"][0]

# Single pointer read -> {"Record": dict | None}
book = client.read(pointer)["Record"]

# Drawer / query read -> {"Records": list[dict]} (or {"Page": {"records": ..., "pagination": ...}})
authors = client.read(
    ["person", {"role": "author"}],
    {"order_by": "name", "order_direction": "asc", "offset": 0, "limit": 10},
)["Records"]

total = client.count("book")  # int
deleted = client.delete(pointer)  # {"deleted": int}
```

### BSON/JSON Intake & Native Binary Fields

- `upsert`, `read`, `delete`, `inspect`, `count`, and `execute` accept Python dicts/lists, JSON strings, or raw BSON/UTF-8 JSON `bytes`/`bytearray`/`memoryview` (auto-detected).
- Explicit string helpers: `upsert_json`, `read_json`, `delete_json`, `inspect_json`, `count_json`, `execute_json`.
- **Native binary fields (local only)**: pass `bytes`, `bytearray`, or `memoryview` directly inside document dicts/lists; reads return `bytes`. Ordinary lists of ints stay lists of ints.
- **Raw BSON execution (local only)**: `raw_bson: bytes = client.execute_bson(command_bson)`.
- Remote TCP/Unix clients raise `NotImplementedError` for native binary payloads or `execute_bson`.

```python
with WardrobeClient.open("./wardrobe") as client:
    client.upsert(
        {"_id": "@resource:mesh_01", "contents": b"\x00\xff\x80", "view": memoryview(b"\x01\x02")},
        "resource",
    )
    record = client.read("@resource:mesh_01")["Record"]
    assert isinstance(record["contents"], bytes)
```

### Relationships, Maintenance, Batches & Transactions

```python
# Relationship
client.alter(relationship_request("book", "author_id", "person"))

# Structural lifecycle & compaction
client.create({"Wardrobe": {"wardrobe_name": "publishing-house"}})
client.create({"Bay": {"wardrobe_name": "publishing-house", "bay_name": "public_py"}})
client.create({"Drawer": {"wardrobe_name": "publishing-house", "bay_name": "public_py", "drawer_name": "book"}})
client.compact({"Drawer": {"drawer_name": "book", "mode": "Vacuum"}})
client.clean({"Drawer": {"drawer_name": "book", "mode": "Vacuum"}})  # alias of compact

# Atomic batch
client.batch([
    {"upsert": {"payload": {"_id": "a1", "v": 1}, "filter": {"Drawer": "item"}, "options": {}}},
    {"count": {"filter": {"Drawer": "item"}, "options": {}}},
])

# Interactive transaction (context manager rolls back automatically if commit() is not called)
with client.begin_transaction() as tx:
    tx.upsert({"_id": "o1", "status": "new"}, "order")
    tx.commit()
```

## `samples/python` Conventions & Local Builds

- `samples/python/main.py` uses repository-root `./wardrobe` with bay `public_py`, opening a root client for `create`/`status` and a bay-scoped client (`./wardrobe/publishing-house/public_py`) for drawer operations.
- Building the native extension locally from source:
  ```bash
  cargo build --release --manifest-path bindings/python/wardrobe-embedded/Cargo.toml
  ```
- Options keys in Python follow snake_case (`order_by`, `order_direction`, `page_size`, `hydrate`, `exclude_hydration`).
