# Wardrobe Client Reference (`wardrobe-client`)

Transport, connection target parsing, mutual-TLS profiles, lifecycle, and remote constraints shared across `wardrobe-client` and all language bindings (`0.26.1221`).

## Server-Only vs. Unified Client Crates

- **`wardrobe-client`** (Rust standalone crate): Connects over TCP or Unix sockets only. Does **not** link or bundle `wardrobe-embedded`. Owns shared `Command`, `CommandResult`, `AccessMode`, `ConnectionTarget`, `DriverKind`, and protocol framing.
- **`wardrobe_embedded::WardrobeClient`**: Unified client accepting both local paths/file URIs (backed by an in-process `WardrobeEngine`) and remote TCP/Unix URIs (backed by `wardrobe_client::WardrobeClient`).
- Language bindings follow the same split: `@wardrobe/client` + optional `@wardrobe/embedded` (JS/TS), `wardrobe-client` + optional `wardrobe-embedded` (Python), and `libwardrobe-client` (C/C++, bundles the engine).

## Connection Targets & Schemes

`ConnectionTarget::parse` / `classifyConnectionTarget` classifies connection strings into three `DriverKind` variants:

| Connection String | `DriverKind` | Notes |
| --- | --- | --- |
| `./wardrobe`, `/srv/data` | `Embedded` | Direct filesystem path (local engine) |
| `wardrobe://local/./data` | `Embedded` | Explicit local URI |
| `wardrobe+file:///path/to/data` | `Embedded` | File URI (local engine) |
| `file://./wardrobe` | `Embedded` | File URI (local engine) |
| `wardrobe://host:24842` | `Network` | TCP socket |
| `wardrobe://localhost` | `Network` | TCP socket using `DEFAULT_NETWORK_PORT` (`24842`) |
| `wardrobe+unix:///tmp/wardrobe.sock` | `UnixSocket` | Unix domain socket |
| `wardrobe://unix/tmp/wardrobe.sock` | `UnixSocket` | Alternate Unix domain socket form |

Rules:
- Network URIs (`wardrobe://host[:port]`) must **not** contain a path component.
- Unknown `scheme://` strings fail with `InvalidInput`.
- Passing a local path to standalone `wardrobe_client::WardrobeClient` is unsupported (use `wardrobe_embedded::WardrobeClient` or `WardrobeEngine`).

## Mutual-TLS Client Profiles (`profile.toml`)

Use a client certificate profile for all managed or external TCP connections:

```toml
identity = "wardrobe:user:adminuser"
server_name = "localhost"
ca_cert = "ca.crt"
client_cert = "client.crt"
client_key = "client.key"
```

- Relative paths in `profile.toml` resolve from the directory containing `profile.toml`.
- `server_name` is verified against the server certificate's DNS/IP SANs.
- Certificate profiles / TLS configs apply **only to TCP connections**; passing a profile to a local path or Unix socket fails with `InvalidInput` / `TypeError` / `ValueError`.
- Plain `WardrobeClient::open("wardrobe://127.0.0.1:24842")` without a profile is only for servers explicitly running in `disabled` loopback mode or for Unix sockets (`wardrobe+unix:///...`).

### Rust Connection Examples

```rust
use wardrobe_client::{ClientTlsConfig, WardrobeClient};

// Mutual-TLS TCP via profile.toml (recommended for remote)
let tcp = WardrobeClient::open_with_profile(
    "wardrobe://localhost:24842",
    "./profiles/adminuser/profile.toml",
)?;

// Explicit TLS paths
let tls = ClientTlsConfig::new("./ca.crt", "./client.crt", "./client.key");
let tcp_tls = WardrobeClient::open_with_tls("wardrobe://localhost:24842", tls)?;

// Unix domain socket (Unix platforms)
#[cfg(unix)]
let unix = WardrobeClient::open("wardrobe+unix:///tmp/wardrobe.sock")?;
```

Connection inspection helpers on `WardrobeClient`:
- `connection_target() -> &ConnectionTarget`
- `driver_kind() -> DriverKind`
- `requires_embedded_engine() -> bool`
- `uses_socket_transport() -> bool`
- `access_mode() -> AccessMode`

## Connection Lifecycle

1. **Open once and reuse**: Each remote `WardrobeClient` holds a bounded connection pool (default one reusable connection, `TCP_NODELAY` on TCP) and its TLS authentication state, or a persistent local `WardrobeEngine` (with lock, catalog, cache, and WALs). Do not open/close a client per query. Configure the pool with `ClientPoolConfig` / `open_with_pool` / `wardrobe_open_with_pool`. Client pool size is independent of the server `--connection-pool-limit`.
2. **Close cleanly**:
   - Rust: `client.close()` or drop releases resources; for local `WardrobeClient` from `wardrobe-embedded`, call `client.close_checked()?` to fsync and checkpoint WALs before releasing the lock.
   - Python: `with WardrobeClient.open(...) as client:` or `client.close()`.
   - JS/TS: `await client.close()` (waits for queued commands to drain).
   - C/C++: `wardrobe_close_checked(client, &err)` (for finalized local writes) or `wardrobe_close(client)`.
3. **Interactive transactions**: `begin_transaction()` / `begin_transaction_in_scope(scope)` returns a transaction handle (`RemoteTransaction` / `WardrobeClientTransaction`) that auto-rolls back on drop/exit if not explicitly committed.

## Remote Constraints & Gotchas

- **Remote `ReadOnly` is enforced before dispatch**: A TCP or Unix-socket client opened with `AccessMode::ReadOnly` / `read_only` can run reads, counts, inspects, status, and backups. Writes, mutating batches, and transactions fail locally with an access-mode error and are not sent. Client `ReadWrite` does not grant extra rights. Certificate profiles still authenticate the connection, and the server still enforces `_wardrobe_access_control.json` and its configured `access_mode`.
- **Shutdown**: Remote `shutdown` / `close` stops new pool acquisitions, wakes waiters, and releases idle connections. In-flight requests finish, and later commands fail because the pool is closed. Rust handles can run commands from multiple threads. Python serializes one client with a lock. JavaScript and TypeScript keep a per-client command queue. C callers must serialize calls, including close, and must not use a handle after close.
- **Wire framing is JSON-only over remote sockets**: Remote TCP/Unix frames carry binary headers (`PROTOCOL_MAGIC` `"WD"`, opcode `0x01` Command / `0x02` Result / `0x03` Error, big-endian `u32` payload length) with UTF-8 JSON payloads.
- **No remote native BSON / binary payloads**: Calling `execute_bson` or sending native binary values over a remote client returns an explicit unsupported error (`ErrorKind::Unsupported` / `NotImplementedError` / rejected promise) rather than silently converting binary blobs to JSON.
- **Access-control administration**: `create user`, `drop user`, `grant`, and `revoke` are intended for server-backed targets (`WardrobeClient` connected to `wardrobe-server`).
