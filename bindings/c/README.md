# Wardrobe Client for C and C++

The Wardrobe Client provides local access through the Wardrobe Engine and remote access to the Wardrobe Server through the same C API. The Linux distribution includes the public `include/wardrobe-client.h` header, the shared `lib/libwardrobe-client.so` and static `lib/libwardrobe-client.a` libraries, `LICENSE`, and third-party notices under `licenses/`. Both libraries include the engine. Native applications consume the distribution with their C or C++ compiler and linker.

## Install and link

Download `wardrobe-client_<version>_<architecture>.tar.gz` as a standalone asset from a tagged Wardrobe release. Extract it directly into your application's dependency directory. [Wardrobe releases](https://github.com/totalknowledge/wardrobe/releases)

```bash
mkdir -p external/wardrobe
tar -xzf wardrobe-client_0.26.1221_amd64.tar.gz -C external/wardrobe
```

Save the C example as `client.c` in your application directory. Both builds use the same source and public header. The shared build below looks up `libwardrobe-client.so` relative to the executable, so keep `external/wardrobe/lib` in that location or configure the deployment's dynamic loader search path. [C example](../../samples/c-abi/client.c)

```bash
cc -std=c11 -Iexternal/wardrobe/include client.c \
  -Lexternal/wardrobe/lib -lwardrobe-client \
  -Wl,-rpath,'$ORIGIN/external/wardrobe/lib' -o client-shared

cc -std=c11 -Iexternal/wardrobe/include client.c \
  external/wardrobe/lib/libwardrobe-client.a \
  -lm -lrt -pthread -lgcc_s -lutil -ldl -o client-static

./client-shared write ./shared-db
./client-shared read ./shared-db
./client-static write ./static-db
./client-static read ./static-db
```

Use a fresh directory for each `write` invocation. Each `read` invocation reopens the database, reads the saved record, and verifies that the same upsert is rejected. The example checks known JSON responses. Use a JSON decoder to handle general command responses in an application.

## Client lifecycle

- Open with `wardrobe_open` and `WARDROBE_READ_WRITE` to create or write a local database. `WARDROBE_READ_ONLY` opens initialized local storage that needs no recovery and rejects mutations. Readers share a storage lock and can use read-only storage. A writer requires exclusive access.
- Pass a null profile for local access and for remote connections that use Unix sockets or explicitly unsecured loopback TCP. Pass a certificate profile path for authenticated TCP. Remote access supports `ReadWrite` and `ReadOnly`. A remote `ReadOnly` handle rejects writes before dispatch. The server still authenticates certificates and enforces its own authorization.
- Open a remote handle with `wardrobe_open_with_pool` to set `max_connections` and acquisition/connect timeouts in milliseconds. Local targets ignore the pool settings. The default `wardrobe_open` pool keeps one reusable connection.
- Reuse the returned opaque handle for multiple calls to `wardrobe_execute` (JSON) and `wardrobe_execute_bson` (BSON). For JSON, pass a NUL-terminated UTF-8 string containing a canonical JSON `Command`. For BSON, pass an explicit `(const uint8_t *command_bson, size_t command_length)` buffer; embedded zero bytes are preserved without JSON or Base64 conversion. Serialize calls on the same handle, including close, using caller-provided synchronization when sharing it across threads. Closing a handle while another thread still uses it is undefined, and the ABI does not promise dangling-pointer safety. [Wardrobe API](../../API.md)
- Check for a null handle on open. An optional writable `char **` receives an owned JSON error string on failure and null on success. `wardrobe_execute` returns an owned JSON `CommandResult` or an object with an `error` field. `wardrobe_execute_bson` returns `1` on success with a caller-owned BSON `CommandResult` buffer in `(*out_result, *out_result_length)`, or `0` on failure with `*out_result = NULL`, `*out_result_length = 0`, and an optional owned JSON error string in `*out_error`.
- Treat returned strings and binary buffers as read-only. Release each owned string with `wardrobe_free_string`, and release each owned binary buffer with `wardrobe_free_bytes(buffer, length)` using the exact pointer and byte length returned by the same library instance. Both strings and binary buffers can outlive the handle. Passing `NULL` to `wardrobe_free_string` or `(NULL, _)` / `(_, 0)` to `wardrobe_free_bytes` is a safe no-op. `wardrobe_version` returns a borrowed string valid for the lifetime of the loaded library.
- Native BSON execution is supported for local client handles (`ReadWrite` and `ReadOnly`). Remote TCP and Unix-socket transport currently supports JSON frames only and returns an explicit error if `wardrobe_execute_bson` is invoked on a remote handle.
- Use `wardrobe_close_checked(client, &error)` after local writes when preparing a database for immediate read-only use. It checkpoints the root and open routes before releasing the lock. It returns `1` on success or `0` on failure, with an optional owned JSON error string that you release with `wardrobe_free_string`. Use `wardrobe_close` for ordinary resource release. Both calls consume a live handle even on failure and accept a null handle as a no-op. Discard all copies of the handle after either call.

```c
uint8_t *result = NULL;
size_t result_length = 0;
char *error = NULL;
if (wardrobe_execute_bson(client, command_bson, command_length,
                          &result, &result_length, &error)) {
    /* Decode result[0..result_length] as a canonical BSON CommandResult. */
    wardrobe_free_bytes(result, result_length);
} else {
    fprintf(stderr, "Wardrobe BSON error: %s\n", error ? error : "unknown");
    wardrobe_free_string(error);
}
```

The public header lists every exported function, including the stateless compatibility helpers, and defines valid pointer usage. [wardrobe-client.h](include/wardrobe-client.h)

## Linux requirements

GitHub release archives target x86-64 GNU/Linux (`amd64`). Use a compiler, system libraries, and a Wardrobe archive for the same architecture. Each archive records its target, required glibc symbol version, runtime library names, build host glibc version, and compiler-reported static link flags in `BUILD-INFO`.

The shared library uses glibc, the GNU dynamic loader, and the GCC unwinder (`libgcc_s.so.1`). Use the archive's glibc symbol requirement as its minimum glibc version. The static application still links system libraries. The flags above supply the math, realtime, threading, unwind, utility, and dynamic loading libraries, and `cc` supplies libc. Use the archive's build host glibc version or newer to link the static archive. The static executable uses the system runtime selected by the consumer's linker.

## Build, test, and package from source

For development builds, use `cargo build --locked --release -p wardrobe-c`. Cargo builds the binding and resolves the engine and client from the source workspace. Run the binding unit tests with `cargo test --locked -p wardrobe-c`.

On GNU/Linux, install Rust with Cargo, Python 3, `dpkg`, GNU binutils and tar, and a native C and C++ compiler. Install the Rust standard library's redistribution notices before packaging.

```bash
rustup component add rust-docs
bash utilities/scripts/build-native-client.sh
```

The script builds both libraries in release mode, sets the shared library's ELF SONAME, checks the public exports, and tests C and C++ consumers from a clean temporary extraction. It places the validated archive in `target/dist/`. The existing release workflow attaches the archive to version tags alongside the Wardrobe CLI and Wardrobe Server downloads.
