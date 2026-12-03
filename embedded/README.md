# wardrobe-embedded

`wardrobe-embedded` is the in-process Wardrobe storage engine for Rust applications. It opens a local data directory directly and provides the same command model used by `wardrobe-server`.

Use [`wardrobe-client`](https://crates.io/crates/wardrobe-client) when the application only needs to connect to a running Wardrobe server and should not include the embedded storage engine.

## Installation

```text
cargo add wardrobe-embedded serde_json
```

## Quick Start

```rust
use serde_json::json;
use wardrobe_embedded::{
    OperationFilter, OperationOptions, ReadResult, WardrobeEngine,
};

fn main() -> std::io::Result<()> {
    let engine = WardrobeEngine::open("./wardrobe-data")?;

    let stored = engine.upsert(
        json!({
            "_id": "book-01",
            "title": "The Lantern Index"
        }),
        OperationFilter::drawer("book"),
        OperationOptions::default(),
    )?;

    println!("stored: {:?}", stored.into_pointers());

    if let ReadResult::Records(books) = engine.read(
        OperationFilter::drawer("book"),
        OperationOptions::default(),
    )? {
        println!("books: {}", books.len());
    }

    Ok(())
}
```

`WardrobeEngine` is the embedded entry point. Network and Unix-socket connections are provided separately by `wardrobe-client`.

Do not open the same data directory through an embedded process while `wardrobe-server` owns it.

## Read-only access

`WardrobeEngine::open` uses `AccessMode::ReadWrite`. Open an existing root with `WardrobeEngine::builder().directory(path).access_mode(AccessMode::ReadOnly).open()` to query, inspect, check status, and back up its contents. Use `engine.access_mode()` to check the selected mode.

The root directory must permit the transient exclusive lock marker. The database files can have read-only filesystem permissions. If open reports `RecoveryRequiredError`, open the affected storage with a read-write engine to complete recovery before retrying. Dropping the read-only engine releases the lock and cached resources.

## Operations

The embedded API exposes the canonical `read`, `upsert`, `delete`, `inspect`, `count`, `compact`, `create`, `alter`, `drop`, `backup`, `restore`, `grant`, `revoke`, and `status` operations.

## Native Typed Values and BSON Interchange

Documents flow through `WardrobeEngine`, `WardrobeClient`, and WRDB version-2 storage as `DocumentValue` values, supporting native binary payloads (`Binary` / `BinarySubtype`) alongside JSON-compatible types and unsigned 64-bit integers.

- Execute raw BSON commands directly on a persistent local `WardrobeClient` or `WardrobeEngine` with `execute_bson(&[u8]) -> Result<Vec<u8>>` or `execute_bson_document(BsonDocument) -> Result<BsonDocument>`, or execute typed `Command` values with `execute_command`.
- Deserialize and serialize BSON independently via `Command::from_bson_slice` / `Command::from_bson_document` and `CommandResult::to_bson_vec` / `CommandResult::to_bson_document` without JSON conversion.
- Remote `WardrobeClient` connections currently use JSON protocol frames only; calling `execute_bson`, `execute_bson_document`, or `execute_command` with native binary values on a remote target returns `ErrorKind::Unsupported`.
- JSON boundaries (`Command::from_json_slice`, `CommandResult::to_json_vec`, and `serde_json`) preserve native binary values using standard BSON Extended JSON v2 (`{"$binary": {"base64": "...", "subType": "00"}}`).
- See [Storage Format Compatibility](../API.md#storage-format-compatibility) for WRDB version-2 binary encoding (`0x0B`), `u64` BSON boundary rules, and binary filtering/indexing limits.

API documentation is available on [docs.rs](https://docs.rs/wardrobe-embedded).

## License

MIT

## Client lifecycle

`WardrobeClient` opens a local engine or a remote connection from the target string and accepts canonical `Command` values through `execute_command`. See [Client lifecycle](../API.md#client-lifecycle) for local ReadOnly and ReadWrite opens, certificate profiles, and shutdown. Applications that need direct storage configuration can continue to use `WardrobeEngine::builder`.
