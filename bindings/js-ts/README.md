# Wardrobe JavaScript/TypeScript Package

This directory contains the publish-readiness workspace for the Wardrobe JavaScript and TypeScript npm packages. Both packages require Node.js 24 or newer and are MIT licensed.

The package is intentionally validated with `npm publish --dry-run` only. Do not run `npm publish` until a release story explicitly approves publishing and registry credentials.

## Package Metadata

- server package: `@wardrobe/client`
- embedded package: `@wardrobe/embedded`
- Rust crate: `wardrobe-js-ts`
- version: `0.26.725`
- license: see `LICENSE`
- repository: `https://github.com/totalknowledge/wardrobe`
- TypeScript declarations: `index.d.ts`

## Validation Commands

Run these commands from the repository root:

```powershell
cargo fmt --manifest-path bindings/js-ts/Cargo.toml --package wardrobe-js-ts -- --check
cargo clippy --manifest-path bindings/js-ts/Cargo.toml --all-targets --all-features --no-deps -- -D warnings
cargo test --manifest-path bindings/js-ts/Cargo.toml --all-targets --all-features
npm publish --dry-run ./bindings/js-ts/client
npm publish --dry-run ./bindings/js-ts/embedded
```

The dry run verifies npm package contents without uploading anything to the registry.

## Client Lifecycle

Use `WardrobeClient.open(target, options)` from `@wardrobe/client` for local and remote access. Install `@wardrobe/embedded` for local targets. That package also retains its existing `WardrobeClient` export. Node and TypeScript share the [lifecycle and command API](client/README.md).

Database, schema, and drawer status calls return `StorageInventory[]`, `string[]`, and `StorageInventory[]` directly. Pass `{ hydrate: false }` in read options to retain stored pointer strings.

To link the two local packages for repository samples, run `npm install --prefix bindings/js-ts --no-package-lock` from the repository root before running the sample setup. Build the native addon with `cargo build --release -p wardrobe-js-ts`.
