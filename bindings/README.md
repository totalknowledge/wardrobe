# Wardrobe Language Bindings

Current binding version: `0.26.1211`.

Wardrobe clients open a local storage root or a remote connection based on the connection target. One open client can execute multiple commands and retain its engine or socket until close.

| Ecosystem | Client entry point | Local storage dependency |
|---|---|---|
| Rust | `wardrobe_embedded::WardrobeClient` | Included in the crate |
| JavaScript/TypeScript | `WardrobeClient` from `@wardrobe/client` | Install `@wardrobe/embedded` |
| Python | `wardrobe_client.WardrobeClient` | Install `wardrobe-embedded` |
| C and C++ | `wardrobe_open` from the Wardrobe Client | Wardrobe Engine included |

Rust server-only applications can still use the standalone `wardrobe-client` crate. The JavaScript and Python clients load the native binding when opening a local target. Their remote TCP, mutual TLS, and Unix socket paths use the host language's socket APIs.

Local clients accept direct paths, `wardrobe://local/path/to/data`, `wardrobe+file://path/to/data`, or `file://path/to/data`. Remote clients accept `wardrobe://host:port` with default port 24842 and `wardrobe+unix:///path/to/socket` where supported. Access defaults to `ReadWrite`. `ReadOnly` applies throughout a local or remote client's lifetime and rejects writes before dispatch. The server still enforces certificate authentication, storage access mode, and authorization.

- [Rust lifecycle](../API.md#client-lifecycle)
- [C declarations and ownership](c/README.md)
- [Python lifecycle](python/wardrobe-client/README.md)
- [JavaScript and TypeScript lifecycle](js-ts/client/README.md)

## Shared Contract

All bindings use the shared serialized `Command` and `CommandResult` model. Rust uses `AlterRequest::relationship`, JavaScript and TypeScript use `relationshipRequest`, Python uses `relationship_request`, and C uses `wardrobe_relationship_command` to construct the same relationship declaration. Wardrobe, bay, and drawer status requests return their arrays directly. JavaScript and TypeScript convenience methods unwrap read results. Python convenience methods preserve the read payload variant. The serialized command interface returns the canonical result envelope in each binding.

Objects and array elements without `_id` remain inline values in the parent record. An `_id`-only object is a strict reference; an object with `_id` and additional fields cascade-upserts its target. Each mixed-array element is classified independently, and non-hydrated reads preserve stored reference pointers.

## Native Wardrobe Client

Use `wardrobe-client.h` with `libwardrobe-client.so` or `libwardrobe-client.a`. The persistent handle accepts local and remote targets through the same open, execute, and close functions. The header also declares the existing stateless functions. [Native release archive and example](c/README.md)

## JavaScript/TypeScript Binding

The JavaScript/TypeScript publish-readiness package lives under `bindings/js-ts`.

These packages are prepared for validation, not publication. Use `npm publish --dry-run` from each package root to inspect package contents without uploading to npm.

The binding provides a client package and a native local dependency:

- client package: `@wardrobe/client`
- embedded package: `@wardrobe/embedded`
- Rust validation crate: `wardrobe-js-ts`
- package roots: `bindings/js-ts/client` and `bindings/js-ts/embedded`

Both packages require Node.js 24 or newer. Do not run `npm publish`, add npm credentials, or add registry tokens unless a release story explicitly approves publication.

## Python Bindings

The Python binding packages live under `bindings/python`.

The current Python direction intentionally uses two package names:

- `wardrobe-client` for pure Python TCP and Unix socket client access
- `wardrobe-embedded` for native embedded local storage access through a dedicated PyO3 extension

These packages are bindings only. Do not publish to PyPI, add credentials, or create release automation until a release story explicitly approves publication.

Both packages require Python 3.10 or newer. `wardrobe-embedded` is built with PyO3 and maturin; it does not use the C ABI.

## Samples

The repository includes equivalent non-trivial embedded examples under `samples/javascript`, `samples/typescript`, and `samples/python`. Each creates publishing structures, stores related records, queries and verifies them, performs cleanup, and uses ignored repository-root `./wardrobe` storage.

## Licensing

The C, JavaScript/TypeScript, and Python bindings are MIT licensed. Each distributable package includes its own `LICENSE` file.
