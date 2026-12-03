# wardrobe-client

MIT-licensed Python client bindings for Wardrobe. Current version: `0.26.725`; Python 3.10 or newer is required.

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
    databases = client.status("Databases")
    schemas = client.status({"Schemas": {"database_name": "publishing-house"}})
    drawers = client.status(
        {
            "Drawers": {
                "database_name": "publishing-house",
                "schema_name": "public",
            }
        }
    )
    records = client.read(["book", {"page_count": 420}])
```

Database, schema, and drawer status requests return lists directly.

## Local and certificate-authenticated access

```python
def inventory(target, **options):
    with WardrobeClient.open(target, **options) as client:
        print(client.status("Databases"))
        print(client.status("Storage"))

try:
    inventory("./wardrobe")
    inventory("file://./wardrobe", access_mode="read_only")
    inventory("wardrobe://127.0.0.1:24842", profile="./profiles/admin/profile.toml")
except (OSError, RuntimeError, ValueError) as error:
    print(f"Wardrobe operation failed: {error}")
```

The context manager closes the client on exit. Call `client.close()` when opening outside a context manager. Operations after close raise `RuntimeError`.

Access defaults to `read_write`. Remote `read_only` opens raise `ValueError`. Use a profile for mutual TLS or pass `tls` with `ca_cert`, `client_cert`, `client_key`, and an optional `server_name`. Use plain TCP only for an explicitly unsecured loopback server. Unix sockets are available on supported platforms.

`compact(request)` executes the canonical compaction command. The existing `clean(request)` method remains available.
