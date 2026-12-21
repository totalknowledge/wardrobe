<p align="center">
  <a href="https://totalknowledge.github.io/wardrobe/"><img src="website/assets/wardrobe.svg" alt="Wardrobe" width="112" height="112"></a>
</p>

<h1 align="center">Wardrobe</h1>

<p align="center"><strong>Documents that know their relationships.</strong><br>
A BSON document database with native relationships, embedded or server, written in Rust.</p>

<p align="center">
  <a href="https://github.com/totalknowledge/wardrobe/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/totalknowledge/wardrobe?label=release"></a>
  <a href="https://github.com/totalknowledge/wardrobe/actions/workflows/build-release.yml"><img alt="Build" src="https://github.com/totalknowledge/wardrobe/actions/workflows/build-release.yml/badge.svg"></a>
  <a href="https://github.com/totalknowledge/wardrobe/actions/workflows/coverage.yml"><img alt="Coverage" src="https://github.com/totalknowledge/wardrobe/actions/workflows/coverage.yml/badge.svg"></a>
  <a href="https://totalknowledge.github.io/wardrobe/"><img alt="Documentation" src="https://img.shields.io/badge/docs-website-46c2b4"></a>
  <a href="https://docs.rs/wardrobe-embedded"><img alt="docs.rs" src="https://img.shields.io/docsrs/wardrobe-embedded?label=docs.rs"></a>
  <a href="#licensing"><img alt="Licenses: MIT and BSL 1.1" src="https://img.shields.io/badge/license-MIT%20%2F%20BSL%201.1-e3a94f"></a>
</p>

<p align="center">
  <a href="https://totalknowledge.github.io/wardrobe/">Website</a> ·
  <a href="https://totalknowledge.github.io/wardrobe/getting-started.html">Get started</a> ·
  <a href="https://totalknowledge.github.io/wardrobe/api/index.html">API reference</a> ·
  <a href="https://totalknowledge.github.io/wardrobe/downloads.html">Downloads</a> ·
  <a href="https://totalknowledge.github.io/wardrobe/changelog.html">Changelog</a> ·
  <a href="#support-wardrobe">Support Wardrobe</a>
</p>

---

Wardrobe stores BSON documents and the links between them in one engine. Save a complex object as it is: Wardrobe keeps embedded values in place, stores related records in their own drawers, validates declared relationships and hydrates the graph when you read it back. It runs inside your application or as a standalone server, with the same commands either way.

## The data model in one minute

Data lives in **drawers**, which hold documents the way a collection or table holds rows. Drawers are grouped into **bays**, and bays into **wardrobes**. Wardrobes, bays and drawers are storage scopes for organization and permissions. They are not relationships between documents.

Relationships live inside the documents. A nested object's `_id` decides what happens to it:

```json
{
  "_id": "o-1001",
  "customer": { "_id": "c-42", "name": "Rowan Ellis" },
  "line_items": [ { "_id": "", "sku": "LAMP-01" } ],
  "ship_to": { "city": "Asheville" }
}
```

- `ship_to` has no `_id`, so it stays **embedded** in the order.
- `customer` has an `_id` and fields, so it is **upserted** into the `customer` drawer and stored as a pointer, `@customer:c-42`.
- Each line item has a blank `_id`, so a new record is **created** with a generated id and linked.
- An `_id` alone, or a pointer string, simply **links** an existing record.

Reading the order hydrates its pointers back into full documents, unless you ask for raw pointers. Read more in the [data model guide](https://totalknowledge.github.io/wardrobe/data-model.html).

## Why Wardrobe

| | Document databases | Relational databases | Graph databases | **Wardrobe** |
|---|---|---|---|---|
| Store nested objects as written | Yes | No, flattened into tables | No, split into nodes | **Yes** |
| References understood by the engine | No, plain strings | Foreign keys | Edges | **Typed pointers and relationship rules** |
| Related data returned with the record | Manual joins or lookups | Joins | Traversal queries | **Automatic hydration** |
| Cascading writes into related records | Application code | Application code or ORM | Separate statements | **One upsert** |

- **Native relationships.** Many-to-one, one-to-one, many-to-many, virtual one-to-many and inline rules, declared with `alter`.
- **BSON documents.** Typed integers, doubles, strings, arrays, nested objects and native binary values, accepted as values, JSON or raw BSON.
- **Hydration.** Pointers come back as the documents they reference, on by default.
- **Referential integrity.** Declared relationships validate the pointer's form and target drawer. Existence checks on write are on the [roadmap](https://totalknowledge.github.io/wardrobe/roadmap.html#known-gaps).
- **Cascades.** Nested upserts update or create related records; cascade-delete rules remove dependents.
- **Constraints and indexes.** Unique, non-null and secondary-key constraints on ordered secondary indexes.
- **Durability.** Write-ahead logging with strict or grouped commits, crash recovery, backups and compaction.
- **Deployment-neutral client.** One `WardrobeClient` opens a directory, a TCP address or a Unix socket and sends the same commands.

Wardrobe is a single-node database. It does not implement clustering or replication. See [capabilities](https://totalknowledge.github.io/wardrobe/capabilities.html) for what is released and what is planned, and the [changelog](https://totalknowledge.github.io/wardrobe/changelog.html) for what changed in 0.26.1221, including client connection pooling and Phase I embedded caching.

## Embedded or server

**Embedded.** Link the engine into your program and point it at a directory. There is no service to run. Read-only handles can be shared by many processes, including on read-only media.

**Server.** Run `wardrobe-server` and connect over TCP with mutual TLS or over a Unix socket. The server manages users, path-scoped permissions, certificate lifecycles and tenant isolation.

The [deployment guide](https://totalknowledge.github.io/wardrobe/deployment.html) covers both, including the step-by-step certificate setup.

## Languages

| Language | Package | Embedded | Server |
|---|---|---|---|
| Rust | [`wardrobe-embedded`](https://crates.io/crates/wardrobe-embedded), [`wardrobe-client`](https://crates.io/crates/wardrobe-client) | Yes | Yes |
| C and C++ | `libwardrobe-client` with `wardrobe-client.h` ([bindings/c](bindings/c/README.md)) | Yes | Yes |
| JavaScript and TypeScript | [`@wardrobe/client`](https://www.npmjs.com/package/@wardrobe/client), [`@wardrobe/embedded`](https://www.npmjs.com/package/@wardrobe/embedded) | Yes | Yes |
| Python | [`wardrobe-client`](https://pypi.org/project/wardrobe-client/), [`wardrobe-embedded`](https://pypi.org/project/wardrobe-embedded/) | Yes | Yes |
| Command line | `wardrobe` | Yes | Yes |

Rust crates, Python packages, and npm packages for this release are version 0.26.1221. See the [changelog](https://totalknowledge.github.io/wardrobe/changelog.html) and the [language bindings guide](https://totalknowledge.github.io/wardrobe/bindings.html).

## Download

Linux x86-64 packages from release [v0.26.1221](https://github.com/totalknowledge/wardrobe/releases/tag/v0.26.1221):

- **Wardrobe CLI** (MIT): [.deb](https://github.com/totalknowledge/wardrobe/releases/download/v0.26.1221/wardrobe-cli_0.26.1221_amd64.deb) · [.tar.gz](https://github.com/totalknowledge/wardrobe/releases/download/v0.26.1221/wardrobe-cli_0.26.1221_amd64.tar.gz)
- **Wardrobe Server** (BSL 1.1): [.deb](https://github.com/totalknowledge/wardrobe/releases/download/v0.26.1221/wardrobe-server_0.26.1221_amd64.deb) · [.tar.gz](https://github.com/totalknowledge/wardrobe/releases/download/v0.26.1221/wardrobe-server_0.26.1221_amd64.tar.gz)
- **Native client for C and C++** (MIT): [.tar.gz](https://github.com/totalknowledge/wardrobe/releases/download/v0.26.1221/wardrobe-client_0.26.1221_amd64.tar.gz)
- **Container image:** `docker pull totalknowledge/wardrobe-server:0.26.1221`

## Install a library

```bash
cargo add wardrobe-embedded        # Rust, embedded and remote
npm install @wardrobe/client       # JavaScript and TypeScript
pip install wardrobe-client        # Python
```

## Quick start

**Rust**, embedded:

```rust
use serde_json::json;
use wardrobe_embedded::{OperationFilter, OperationOptions, WardrobeClient};

let client = WardrobeClient::open("./shop")?;
client.upsert(json!({
    "_id": "o-1001",
    "customer": { "_id": "c-42", "name": "Rowan Ellis" },
    "ship_to": { "city": "Asheville" }
}), OperationFilter::drawer("order"), OperationOptions::default())?;

let order = client.read(OperationFilter::pointer("@order:o-1001"), OperationOptions::default())?;
client.close_checked()?;
```

**CLI:**

```bash
wardrobe ./shop upsert order '{"_id":"o-1001","customer":{"_id":"c-42","name":"Rowan Ellis"}}'
wardrobe ./shop read '@order:o-1001'
```

**Server**, with managed mutual TLS (the full walkthrough, including `wardrobe.toml`, is in the [deployment guide](https://totalknowledge.github.io/wardrobe/deployment.html#step-by-step-managed-connection-setup-with-locally-generated-certificates)):

```bash
wardrobe-server init --data-dir ./data --security-dir ./security \
  --server-name localhost --server-ip 127.0.0.1
wardrobe-server bootstrap-admin --data-dir ./data --security-dir ./security \
  --username adminuser --server-name localhost --output ./security/bootstrap/adminuser
wardrobe-server ./wardrobe.toml
wardrobe wardrobe://localhost:24842 \
  --profile ./security/bootstrap/adminuser/profile.toml status wardrobes
```

The [getting started guide](https://totalknowledge.github.io/wardrobe/getting-started.html) walks through each step, including connecting from TypeScript, Python and C.

## Documentation

- [Website](https://totalknowledge.github.io/wardrobe/): guides for the data model, deployment, architecture and benchmarks.
- [API reference](https://totalknowledge.github.io/wardrobe/api/index.html): searchable C, TypeScript and Python references, with Rust on [docs.rs](https://docs.rs/wardrobe-embedded).
- [CLI reference](https://totalknowledge.github.io/wardrobe/cli.html): every `wardrobe` and `wardrobe-server` command.
- [API.md](API.md) and [DESIGN.md](DESIGN.md): the canonical API guide and design notes.

## Contributing

Bug reports, documentation fixes, tests and code are welcome. Build and test with:

```bash
cargo build --workspace
cargo test --workspace
```

On Windows, use the MSVC toolchain (`x86_64-pc-windows-msvc`) with the Visual Studio C++ build tools. Unix domain sockets are unavailable on Windows (TCP and embedded paths work). The benchmark's RocksDB target is Unix-only because the native RocksDB crate needs libclang; other workspace members build on Windows.

Read the [contributing guide](https://totalknowledge.github.io/wardrobe/contributing.html) before opening a pull request, and report security issues privately through the repository's Security tab.

## Support Wardrobe

If you find Wardrobe useful, please consider making a donation to support its continued development. Your support helps fund new features, performance improvements, testing, documentation and ongoing maintenance.

**[Sponsor Wardrobe on GitHub ♥](https://github.com/sponsors/totalknowledge)**

Donations, code contributions, bug reports and GitHub stars are all greatly appreciated.

## Licensing

Wardrobe's components are licensed separately. The license file in each directory is authoritative.

| Component | License |
|---|---|
| Embedded engine ([`embedded/`](embedded/LICENSE)), client ([`client/`](client/LICENSE)), CLI ([`cli/`](cli/LICENSE)) | MIT |
| Bindings ([C](bindings/c/LICENSE), [JS/TS](bindings/js-ts/LICENSE), Python [client](bindings/python/wardrobe-client/LICENSE) and [embedded](bindings/python/wardrobe-embedded/LICENSE)) and [samples](samples/LICENSE) | MIT |
| Server ([`server/`](server/LICENSE)) | Business Source License 1.1, changing to GPL version 2 or later on July 22, 2030 |
| Armoire administration application (separate repository, not yet published) | Armoire Source-Available Evaluation License (ASEL) |

The server's license has no additional use grant, so production use of `wardrobe-server` needs a commercial license until its change date. The MIT-licensed embedded engine has no such restriction. See [licensing](https://totalknowledge.github.io/wardrobe/contributing.html#licensing) for a summary.
