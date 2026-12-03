# Wardrobe C ABI

The `wardrobe-c` library accepts local paths, TCP and Unix socket URIs through the same opaque client handle. Build with `cargo build -p wardrobe-c` and link against `wardrobe_c`.

These declarations cover the persistent client API:

```c
typedef struct WardrobeCClient WardrobeCClient;

#define WARDROBE_READ_WRITE 0
#define WARDROBE_READ_ONLY 1

WardrobeCClient *wardrobe_cabi_open(const char *target, int access_mode,
                                    const char *profile, char **out_error);
char *wardrobe_cabi_execute(WardrobeCClient *client, const char *command_json);
void wardrobe_cabi_close(WardrobeCClient *client);
void wardrobe_cabi_free_string(char *value);
```

`wardrobe_cabi_open` returns a live handle on success and a null pointer on failure. Pass a profile path for certificate-authenticated TCP. Pass null for local access, Unix sockets, or explicitly unsecured loopback TCP. Remote `WARDROBE_READ_ONLY` returns an unsupported-mode error.

When provided, `out_error` must point to writable storage for one pointer. Open writes null on success or a caller-owned JSON error string on failure. `wardrobe_cabi_execute` accepts the canonical serialized `Command` and returns an owned JSON string containing the canonical `CommandResult` or an object with an `error` field. Check for a null return before reading it. Treat returned strings as read-only and release each string once with `wardrobe_cabi_free_string`. Returned strings can outlive the client. The free and close functions accept null.

All non-null input strings must point to readable, NUL-terminated UTF-8 storage for the duration of the call. Serialize operations on each handle and synchronize access with close. Close consumes the handle and releases the engine or socket. Discard all copies of the handle after close. Only live handles from this library and outstanding result pointers from this library satisfy the pointer contract.

```c
#include <stdio.h>

int inventory(const char *target, int mode, const char *profile) {
    char *error = NULL;
    WardrobeCClient *client = wardrobe_cabi_open(target, mode, profile, &error);
    if (client == NULL) {
        fputs(error ? error : "Client initialization failed", stderr);
        wardrobe_cabi_free_string(error);
        return 1;
    }

    const char *commands[] = {
        "{\"status\":\"Databases\"}",
        "{\"status\":\"Storage\"}"
    };
    for (size_t i = 0; i < sizeof(commands) / sizeof(commands[0]); ++i) {
        char *result = wardrobe_cabi_execute(client, commands[i]);
        if (result == NULL) {
            wardrobe_cabi_close(client);
            return 1;
        }
        puts(result); /* Decode the JSON and handle an error field in application code. */
        wardrobe_cabi_free_string(result);
    }
    wardrobe_cabi_close(client);
    return 0;
}
```

Call `inventory("./wardrobe", WARDROBE_READ_WRITE, NULL)` to open a local writer. Use `WARDROBE_READ_ONLY` on an initialized root that requires no WAL recovery. Call `inventory("wardrobe://127.0.0.1:24842", WARDROBE_READ_WRITE, "./profiles/admin/profile.toml")` for a certificate-authenticated client.

Existing stateless exports remain available. `wardrobe_cabi_status_databases` and `wardrobe_cabi_execute_command` open and close a client per call. The relationship-command, path duplication, and version exports retain their C signatures.
