# wardrobe-client

MIT-licensed Python client bindings for Wardrobe. Current version: `0.26.1211`; Python 3.10 or newer is required.

This package uses Python sockets for remote connections. Install `wardrobe-embedded` for local access. The native binding loads on the first local open.

## Usage

```python
from wardrobe_client import WardrobeClient, relationship_request

with WardrobeClient.open("wardrobe://localhost:24842") as client:
    client.alter(
        relationship_request(
            "publishing-house/public/character",
            "item_map",
            "publishing-house/public/item",
        )
    )
    client.upsert(
        {
            "_id": "hero",
            "attributes": {"strength": 18, "proficiencies": ["athletics"]},
        },
        "publishing-house/public/character",
    )
    wardrobes = client.status("Wardrobes")
    bays = client.status({"Bays": {"wardrobe_name": "publishing-house"}})
    drawers = client.status(
        {
            "Drawers": {
                "wardrobe_name": "publishing-house",
                "bay_name": "public",
            }
        }
    )
    records = client.read(["book", {"page_count": 420}])
```

Wardrobe, bay, and drawer status requests return lists directly.

A drawer can also live directly in a wardrobe without a bay. Pass `"bay_name": None` in structured requests, for example `{"Drawer": {"wardrobe_name": "publishing-house", "bay_name": None, "drawer_name": "book"}}`, and address it as `"publishing-house//book"` (empty bay component). `{"Drawers": {"wardrobe_name": "publishing-house", "bay_name": None}}` lists those drawers.

## Local and certificate-authenticated access

```python
def inventory(target, **options):
    with WardrobeClient.open(target, **options) as client:
        print(client.status("Wardrobes"))
        print(client.status("Storage"))

try:
    inventory("./wardrobe")
    inventory("file://./wardrobe", access_mode="read_only")
    inventory("wardrobe://127.0.0.1:24842", profile="./profiles/admin/profile.toml")
except (OSError, RuntimeError, ValueError) as error:
    print(f"Wardrobe operation failed: {error}")
```

The context manager closes the client on exit. Call `client.close()` when opening outside a context manager. Operations after close raise `RuntimeError`.

Access defaults to `read_write`. Remote `read_only` opens succeed and reject writes before they are sent. Use a profile for mutual TLS or pass `tls` with `ca_cert`, `client_cert`, `client_key`, and an optional `server_name`. Use plain TCP only for an explicitly unsecured loopback server. Unix sockets are available on supported platforms. One client serializes calls with a lock. `close()` waits for the current call, then releases idle connections and wakes pool waiters. In-flight requests finish before their sockets are discarded.

Remote clients accept `pool=ClientPoolConfig(...)` or a mapping with `max_connections`, `acquisition_timeout`, `connect_timeout`, and `io_timeout`. The default pool keeps one reusable connection. `timeout` still sets connect and I/O deadlines when provided.

`compact(request)` executes the canonical compaction command. The existing `clean(request)` method remains available.

## Native Binary Values and BSON

Local clients (`wardrobe-embedded`) accept native Python `bytes`, `bytearray`, and `memoryview` values directly inside document fields (including nested dicts and lists) and return `bytes` when reading binary fields, without JSON byte-array or Base64 conversion. Ordinary integer lists remain lists of integers.

Call `client.execute_bson(command_bson)` with `bytes`, `bytearray`, or `memoryview` to execute a raw BSON command and receive a raw BSON `bytes` result (preserving all BSON binary subtypes). Remote TCP and Unix-socket transport currently supports JSON frames only and raises `NotImplementedError` for native binary payloads or `execute_bson`.

```python
from wardrobe_client import WardrobeClient

with WardrobeClient.open("./wardrobe") as client:
    client.upsert(
        {
            "_id": "@resource:mesh_01",
            "name": "hero.glb",
            "contents": b"\x00\xff\x80binary-payload",
            "slice": memoryview(bytearray(b"\x01\x02\x03")),
        },
        "resource",
    )
    record = client.read("@resource:mesh_01")["Record"]
    assert isinstance(record["contents"], bytes)
```
