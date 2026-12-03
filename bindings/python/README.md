# Wardrobe Python Bindings

This directory contains the Python binding packages for Wardrobe.

Both packages are at version `0.26.725`, require Python 3.10 or newer, and use the MIT license.

These packages are binding scaffolds only. Do not publish them until a release story explicitly approves PyPI publication.

## Packages

- `wardrobe-client`: pure Python TCP and Unix socket client for server-backed Wardrobe connections.
- `wardrobe-embedded`: native Python extension for embedded local Wardrobe storage using `wardrobe-embedded` directly.

`WardrobeClient.open` selects access from the connection target. Install `wardrobe-embedded` for local access. Remote-only deployments can use the `wardrobe-client` package on its own. See [Python client lifecycle](wardrobe-client/README.md) for modes, shutdown, and certificate profiles.

Both expose the same serialized command operations and `relationship_request` constructor. Database, schema, and drawer status calls return Python lists directly without result-side variant wrappers.

Nested objects and array elements without `_id` are stored inline. An `_id`-only object is a strict reference, while an object with `_id` and additional fields cascade-upserts its target. Mixed arrays classify each element independently; pass `{"hydrate": False}` in read options to retain stored pointer strings.

## Local Validation

```powershell
python -m py_compile bindings/python/wardrobe-client/src/wardrobe_client/*.py
python -m py_compile bindings/python/wardrobe-embedded/src/wardrobe_embedded/*.py
```

The embedded package is configured for `maturin`, but this story does not publish wheels or upload artifacts.

The non-trivial sample under `samples/python` builds or loads the local embedded extension, stores related publishing data under repository-root `./wardrobe`, queries it, verifies pointers, and performs cleanup in the `public_py` bay.
