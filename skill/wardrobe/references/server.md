# Wardrobe Server Reference (`wardrobe-server`)

Standalone TCP and Unix-socket daemon (`0.26.1211`, Business Source License 1.1) wrapping `WardrobeEngine` with mutual-TLS authentication and path-scoped authorization.

## Running the Daemon & CLI Flags

```bash
# Run with a TOML config file (positional or --config)
wardrobe-server ./wardrobe.toml
wardrobe-server --config ./wardrobe.toml

# Run from workspace source
cargo run -p wardrobe-server -- --data-dir ./data --tcp-bind 127.0.0.1:24842
```

### Daemon Flags

| Flag | Purpose |
| --- | --- |
| `<config.toml>` / `--config <path>` | Load TOML configuration (at most one config file) |
| `--data-dir <path>` | Root storage directory |
| `--tcp-bind <addr:port>` | Enable & bind TCP listener (default `127.0.0.1:24842`) |
| `--no-tcp` | Disable TCP listener |
| `--unix-socket <path>` | Enable & bind Unix domain socket listener (Unix only) |
| `--connection-pool-limit <count>` | Max active worker connections |
| `--idle-timeout-ms <ms>` | Disconnect idle client connections after this delay |
| `--handshake-timeout-ms <ms>` | Bound TLS handshake and first-byte wait |
| `--max-cached-drawers <count>` | Max cached drawers in the embedded engine |
| `--wal-checkpoint-size-bytes <bytes>` | WAL checkpoint byte threshold |
| `--wal-checkpoint-ops <count>` | WAL checkpoint operation threshold |
| `--durability <strict\|grouped>` | WAL durability mode |
| `--group-commit-window-ms <ms>` | Grouped WAL commit window (default `5`) |
| `--group-commit-max-batch <count>` | Grouped WAL max batch size (default `128`) |
| `--security-mode <managed\|external\|disabled>` | TLS / client-cert authentication mode |
| `--security-dir <path>` | Persistent managed PKI state directory |
| `--server-certificate <path>` | External mode server cert PEM |
| `--server-private-key <path>` | External mode server private key PEM |
| `--trusted-client-ca <path>` | External mode trusted client CA bundle PEM (repeatable) |
| `--unsafe-disable-auth` | Override loopback guard for `disabled` mode on non-local TCP bind |
| `--log-level <trace\|debug\|info\|warn\|error\|off>` | Application log level |
| `--log-format <pretty\|json>` | Application log format |
| `--log-destination <stderr\|stdout\|file>` | Application log sink |
| `--log-file <path>` | Log file path when destination is `file` |
| `--profile-commands` | Print per-command protocol and engine timings |
| `--check` | Initialize engine/config and exit without blocking |

## `wardrobe.toml` Configuration

```toml
[data]
directory = "./data"
access_mode = "read_write" # or "read_only"

[network]
tcp_enabled = true
tcp_bind = "127.0.0.1:24842"
unix_socket_enabled = false
unix_socket = "/tmp/wardrobe.sock"

[cache]
max_cached_drawers = 128

[wal]
durability = "strict" # or "grouped"
checkpoint_size_bytes = 1048576
checkpoint_ops = 1000

[transactions]
enabled = true
log_directory = "./data/.transactions"
recovery = "automatic" # "automatic" | "manual" | "disabled"

[security]
mode = "managed" # "managed" | "external" | "disabled"
security_dir = "./security"
server_names = ["localhost"]
server_ips = ["127.0.0.1"]
access_control_file = "_wardrobe_access_control.json"
auth_required = false

[logging]
level = "info"
format = "pretty"
destination = "stderr"
# file = "./logs/wardrobe.log"
```

## Security Modes & Authentication vs. Authorization

Wardrobe separates **authentication** from **authorization**:
- **Authentication (mTLS)**: Client TLS certificates carry exactly one stable URI SAN identity (`wardrobe:user:<name>` or `wardrobe:service:<name>`). Renewing a certificate preserves the URI SAN so authorization records remain intact.
- **Authorization (`_wardrobe_access_control.json`)**: Maps `certificate_identities` to Wardrobe users, roles, and path-scoped permissions (`wardrobe[/bay[/drawer]]:rights`, where `rights` is a non-empty subset of `r` read, `u` update, `d` delete, `i` inspect).

### Three TCP Security Modes

1. **`managed`**: `wardrobe-server` owns a local private CA under `security_dir` and signs server and client certificates. Startup only loads existing files — it never silently generates or replaces them.
2. **`external`**: Operator supplies `server_certificate`, `server_private_key`, and one or more `trusted_client_ca_bundles` (supports Vault, Smallstep, SPIFFE/SPIRE, Kubernetes issuers, ADCS). Wardrobe never reads a CA private key.
3. **`disabled`**: Plaintext TCP with no authentication. Rejected on non-loopback binds unless `unsafe_allow_remote_disabled = true` or `--unsafe-disable-auth` is explicitly set. Unix sockets always use disabled mode and rely on filesystem permissions.

## Managed PKI Setup & Certificate Lifecycle

### Initial Setup (`init` + `bootstrap-admin`)

```bash
# 1. Initialize local private CA + server certificate (fails if already initialized)
wardrobe-server init \
  --data-dir ./data \
  --security-dir ./security \
  --server-name localhost \
  --server-ip 127.0.0.1

# 2. Locally create first administrator + client profile (writes client.crt, client.key, ca.crt, profile.toml)
wardrobe-server bootstrap-admin \
  --data-dir ./data \
  --security-dir ./security \
  --username adminuser \
  --server-name localhost \
  --output ./security/bootstrap/adminuser

# 3. Start server
wardrobe-server ./wardrobe.toml
```

For `external` mode admin bootstrap, pass `--certificate /path/to/adminuser.crt` (must contain `wardrobe:user:adminuser`) instead of generating a managed cert.

### Client Identity & Certificate Commands (via `wardrobe` CLI)

Identity/certificate commands operate directly on the local `./security` directory (no server connection):

```bash
# Issue a per-device user or service cert (--service emits wardrobe:service:<name>)
wardrobe ./security identity create alice \
  --device laptop \
  --server-name localhost \
  --output ./profiles/alice-laptop

# Register identity in server's _wardrobe_access_control.json (admin connection)
wardrobe wardrobe://localhost:24842 \
  --profile ./security/bootstrap/adminuser/profile.toml \
  create user '{"username":"alice","role":"operator","certificate_identities":["wardrobe:user:alice"]}'

# Inspect & list
wardrobe ./security identity list
wardrobe ./security identity inspect adminuser
wardrobe ./security certificate list

# Renew (adds previous serial to revoked.json; keeps URI SAN unchanged)
wardrobe ./security identity renew alice --device laptop --server-name localhost --output ./profiles/alice-laptop
wardrobe ./security certificate renew <serial> --server-name localhost

# Revoke / remove (checked on each new TLS connection; disconnect active sessions for immediate cutoff)
wardrobe ./security certificate revoke <serial>
wardrobe ./security identity remove alice
```

### Server Certificate Reissue & CA Rotation

```bash
# Replace server certificate with updated DNS/IP SANs (restart server afterward)
wardrobe-server reissue-server-certificate \
  --security-dir ./security \
  --server-name localhost --server-name wardrobe \
  --server-ip 127.0.0.1 --server-ip ::1

# Rotate managed CA with overlapping trust (archives old CA, writes ca/ca-bundle.crt, reissues server cert)
wardrobe-server rotate-ca \
  --security-dir ./security \
  --server-name localhost --server-name wardrobe \
  --server-ip 127.0.0.1 --server-ip ::1
```

After `rotate-ca`, redistribute the updated `ca-bundle.crt` / refreshed profile `ca.crt` to remote clients before restarting the server, then renew clients under the new CA.

## Security Directory Layout & Operational Rules

```text
security/
  ca/            (ca.crt, ca.key, ca-bundle.crt, archive/)
  server/        (server.crt, server.key)
  bootstrap/     (<admin>/client.crt, client.key, ca.crt, profile.toml)
  clients/
  certificates.json
  revoked.json
```

- Never bake `security/` into container images or commit it to source control. Mount both `/data` and `/security` as persistent volumes in Docker.
- Never copy `ca.key` to any client. Issue one certificate/profile per user+device or service+device pair.
- **Common TLS failures**:
  - `certificate identity is not registered` -> bootstrap admin or add URI SAN to user's `certificate_identities`.
  - `certificate does not contain a URI SAN` -> client cert must have exactly one `wardrobe:user:<name>` or `wardrobe:service:<name>` URI SAN.
  - `certificate is not valid for name` -> `server_name` in `profile.toml` must match a DNS/IP SAN in `server.crt` (or reissue server cert).
  - `unknown issuer` / `bad certificate` -> verify client chains to `trusted_client_ca_bundles` and profile trusts server's CA.
  - `certificate has been revoked` -> renew/reissue a distinct device certificate and update `profile.toml`.
