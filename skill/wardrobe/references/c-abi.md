# Wardrobe C / C++ ABI Reference (`bindings/c`)

Native C11/C++ ABI (`0.26.1211`, MIT) provided by crate `wardrobe-c`, header `bindings/c/include/wardrobe-client.h`, and libraries `libwardrobe-client.so` / `libwardrobe-client.a`.

## Header, Artifacts & Linking

Both `libwardrobe-client.so` (shared) and `libwardrobe-client.a` (static) currently bundle `wardrobe-embedded`, supporting local storage and remote TCP/Unix server connections through one C API.

- Release archive (Linux x86-64): `wardrobe-client_0.26.1211_amd64.tar.gz` containing `include/wardrobe-client.h`, `lib/libwardrobe-client.so`, `lib/libwardrobe-client.a`, `BUILD-INFO`, `LICENSE`, and `licenses/`.
- Build/test from source:
  ```bash
  cargo build --locked --release -p wardrobe-c
  cargo test --locked -p wardrobe-c
  bash utilities/scripts/build-native-client.sh   # produces target/dist/ archive
  ```
- Linking a C/C++ consumer:
  ```bash
  # Shared
  cc -std=c11 -Iexternal/wardrobe/include client.c \
    -Lexternal/wardrobe/lib -lwardrobe-client \
    -Wl,-rpath,'$ORIGIN/external/wardrobe/lib' -o client-shared

  # Static (Linux glibc)
  cc -std=c11 -Iexternal/wardrobe/include client.c \
    external/wardrobe/lib/libwardrobe-client.a \
    -lm -lrt -pthread -lgcc_s -lutil -ldl -o client-static
  ```

## Constants, Handle & Lifecycle

```c
#include <wardrobe-client.h>

// WARDROBE_CLIENT_VERSION == "0.26.1211"
// WARDROBE_READ_WRITE == 0, WARDROBE_READ_ONLY == 1
char *error = NULL;
WardrobeCClient *client = wardrobe_open("./wardrobe", WARDROBE_READ_WRITE, NULL, &error);
if (!client) {
    fprintf(stderr, "open failed: %s\n", error ? error : "unknown");
    wardrobe_free_string(error);
    return 1;
}

// Prefer wardrobe_close_checked after local writes to fsync + checkpoint WALs
if (!wardrobe_close_checked(client, &error)) {
    fprintf(stderr, "close failed: %s\n", error ? error : "unknown");
    wardrobe_free_string(error);
}
// Or wardrobe_close(client) for ordinary release (NULL is a safe no-op)
```

- Pass `NULL` for `profile` on local paths, Unix sockets, or unsecured loopback TCP; pass a `profile.toml` path for mTLS TCP.
- Remote targets only support `WARDROBE_READ_WRITE`. Local `WARDROBE_READ_ONLY` acquires a shared storage lock; `WARDROBE_READ_WRITE` acquires an exclusive lock.
- Both `wardrobe_close` and `wardrobe_close_checked` **consume the handle even on failure**; discard all copies of the pointer afterward.

## Binary Buffer vs. `*_json` C-String Functions

The C API offers two symmetric families — **never pass BSON with embedded NUL bytes to `*_json` C-string functions**.

### 1. Explicit-Length Binary/Auto-Detected Functions (BSON output)

Accept `(const uint8_t *buf, size_t len)` inputs (auto-detecting BSON or UTF-8 JSON; preserving embedded `0x00` bytes). Return `1` on success (`*out_result`, `*out_result_length` hold caller-owned BSON bytes) or `0` on failure (`*out_result = NULL`, `*out_result_length = 0`, optional owned JSON error in `*out_error`):

- `wardrobe_execute_bson(client, cmd_bson, cmd_len, &out_res, &out_len, &out_err)`
- `wardrobe_upsert(client, payload, payload_len, filter, filter_len, opts, opts_len, &out_res, &out_len, &out_err)`
- `wardrobe_read(client, filter, filter_len, opts, opts_len, &out_res, &out_len, &out_err)`
- `wardrobe_delete(client, filter, filter_len, opts, opts_len, &out_res, &out_len, &out_err)`
- `wardrobe_inspect(client, filter, filter_len, opts, opts_len, &out_res, &out_len, &out_err)`
- `wardrobe_count(client, filter, filter_len, opts, opts_len, &out_res, &out_len, &out_err)`
- `wardrobe_batch(client, commands, commands_len, &out_res, &out_len, &out_err)`
- `wardrobe_transaction_execute_bson(client, tx_id, cmd_bson, cmd_len, &out_res, &out_len, &out_err)`

Pass `NULL, 0` for optional `filter` or `options` buffers.

```c
uint8_t *result = NULL;
size_t result_len = 0;
char *error = NULL;
if (wardrobe_execute_bson(client, cmd_bson, cmd_len, &result, &result_len, &error)) {
    /* Decode result[0..result_len] as a BSON CommandResult document */
    wardrobe_free_bytes(result, result_len);
} else {
    fprintf(stderr, "error: %s\n", error ? error : "unknown");
    wardrobe_free_string(error);
}
```

### 2. NUL-Terminated UTF-8 JSON Functions (JSON string output)

Return a caller-owned NUL-terminated JSON `CommandResult` string, or `{"error":"..."}` on failure (`NULL` only if no string could be allocated):

- `wardrobe_execute(client, command_json)` / `wardrobe_execute_json(client, command_json)`
- `wardrobe_upsert_json(client, payload_json, filter_json, options_json)`
- `wardrobe_read_json(client, filter_json, options_json)`
- `wardrobe_delete_json(client, filter_json, options_json)`
- `wardrobe_inspect_json(client, filter_json, options_json)`
- `wardrobe_count_json(client, filter_json, options_json)`
- `wardrobe_batch_json(client, commands_json)`
- `wardrobe_transaction_execute_json(client, tx_id, command_json)`

Pass `NULL` (or empty string) for optional `filter_json` / `options_json`.

### 3. Interactive Transactions & Helpers

- `char *tx_id = wardrobe_begin_transaction(client, &error)` — returns owned transaction ID string (free with `wardrobe_free_string`) or `NULL` on error.
- `wardrobe_commit_transaction(client, tx_id, &error)` / `wardrobe_rollback_transaction(client, tx_id, &error)` — return `1` on success, `0` on failure.
- `const char *wardrobe_version(void)` — returns **borrowed** static string `"wardrobe-cabi-0.26.1211"`; **do NOT free**.
- `wardrobe_relationship_command(drawer, field, target_drawer)` and `wardrobe_duplicate_path(value)` — return owned `char*` (free with `wardrobe_free_string`) or `NULL`.
- Stateless convenience helpers (open a default `ReadWrite` client per call): `wardrobe_status_wardrobes(target) -> WardrobeCStatus` and `wardrobe_execute_command(target, command_json) -> char*`.

## Memory Ownership, Thread Safety & Gotchas

1. **Free strings with `wardrobe_free_string(ptr)`**: Treat every owned `char*` as read-only and free it **exactly once** using the same library instance. Never call standard `free()` on Wardrobe-allocated pointers. `NULL` is a no-op.
2. **Free byte buffers with `wardrobe_free_bytes(buf, len)`**: Pass the **exact** pointer and byte length returned by the BSON functions. Passing a wrong length, interior pointer, or double-freeing is UB. `(NULL, _)` and `(_, 0)` are no-ops.
3. **Independent lifetimes**: Owned strings and byte buffers may safely outlive `WardrobeCClient*`.
4. **Reset error slots before reuse**: Always free a non-null `error` string before passing `&error` to another call.
5. **External synchronization**: Callers must serialize all calls on a single `WardrobeCClient*` (including `wardrobe_close` / `wardrobe_close_checked`) across threads.
6. **Remote BSON unsupported**: `wardrobe_execute_bson` and BSON RUDIC calls targeting remote TCP/Unix handles return `0` with an unsupported error in `out_error`.
7. **Canonical symbol names**: C API functions use the `wardrobe_*` prefix (the legacy `wardrobe_cabi_*` naming has been removed).
