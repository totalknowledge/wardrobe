# wardrobe-embedded

MIT-licensed native Python bindings for embedded Wardrobe storage. Current version: `0.26.1211`; Python 3.10 or newer is required.

This package provides the PyO3 storage binding for local targets opened with `wardrobe_client.WardrobeClient`. The existing `WardrobeEmbedded.open(target, access_mode=...)` entry point also supports persistent local access and context managers.

## Usage

```python
from wardrobe_embedded import WardrobeEmbedded, relationship_request

root = WardrobeEmbedded.open("./wardrobe")
root.create({"Wardrobe": {"wardrobe_name": "publishing-house"}})
root.create(
    {"Bay": {"wardrobe_name": "publishing-house", "bay_name": "public"}}
)
root.create(
    {
        "Drawer": {
            "wardrobe_name": "publishing-house",
            "bay_name": "public",
            "drawer_name": "book",
        }
    }
)

engine = WardrobeEmbedded.open("./wardrobe/publishing-house/public")
engine.alter(relationship_request("character", "item_map", "item"))
engine.upsert(
    {
        "_id": "hero",
        "attributes": {"strength": 18, "proficiencies": ["athletics"]},
    },
    "character",
)
engine.upsert({"_id": "book-01", "title": "The Lantern Index"}, "book")
records = engine.read("book")
wardrobes = root.status("Wardrobes")
engine.close()
root.close()
```

Wardrobe, bay, and drawer status requests return lists directly.

See the [Python client lifecycle](../wardrobe-client/README.md) for context managers and certificate-authenticated connections.
