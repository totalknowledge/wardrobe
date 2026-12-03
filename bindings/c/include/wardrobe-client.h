#ifndef WARDROBE_CLIENT_H
#define WARDROBE_CLIENT_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define WARDROBE_CLIENT_VERSION "0.26.725"
#define WARDROBE_READ_WRITE 0
#define WARDROBE_READ_ONLY 1

typedef struct WardrobeCClient WardrobeCClient;

typedef struct WardrobeCStatus {
    int ok;
    size_t database_count;
} WardrobeCStatus;

/* All input strings must be readable, NUL-terminated UTF-8 for the call.
 * Use a local path or URI as target. Pass NULL for profile for local access;
 * a profile path supplies credentials for certificate-authenticated TCP.
 * Local ReadOnly requires existing storage that is ready to read. Both local
 * modes acquire an exclusive storage lock. Remote access accepts ReadWrite.
 *
 * On success, open returns a caller-owned handle, valid until close. On failure
 * it returns NULL. Pass NULL for out_error to skip error details, or a writable
 * pointer slot. Open sets that slot to NULL on success or an owned JSON error
 * string on failure when available. Release an earlier error before reusing
 * the slot. The client retains no pointers to the input strings or error slot.
 */
WardrobeCClient *wardrobe_cabi_open(const char *target, int access_mode,
                                   const char *profile, char **out_error);

/* Execute one canonical JSON Command against a live handle. The result is a
 * JSON CommandResult or an object with an "error" field. NULL means no string
 * could be returned. A NULL handle or command is reported as an error.
 *
 * A non-null handle must come from a successful open and still be live.
 * Callers must serialize calls on each handle, including close, using their
 * own synchronization if they share the handle across threads. Each result
 * has independent ownership and can outlive the handle.
 */
char *wardrobe_cabi_execute(WardrobeCClient *client, const char *command_json);

/* Close consumes a live handle and releases its resources, including the
 * local storage lock. Discard all copies of the pointer after close. Existing
 * durability guarantees apply to ReadWrite. ReadOnly preserves persistent
 * database contents. NULL is accepted as a no-op.
 */
void wardrobe_cabi_close(WardrobeCClient *client);

/* Treat owned strings as read-only and release each exactly once with this
 * function, using the same library instance that returned it. Pass an
 * outstanding pointer returned by Wardrobe or NULL. Arbitrary, interior,
 * foreign, or previously freed pointers are invalid. NULL is a no-op.
 */
void wardrobe_cabi_free_string(char *value);

/* Borrowed NUL-terminated version string for the lifetime of the library.
 * Format: "wardrobe-cabi-" followed by WARDROBE_CLIENT_VERSION. Keep it
 * read-only and leave it allocated.
 */
const char *wardrobe_cabi_version(void);

/* Existing stateless helpers. Status and command execution open a default
 * ReadWrite client for each call. Status reports success as ok == 1 or failure
 * as {0, 0}. Execute returns an owned command result or JSON error, or NULL
 * for missing/invalid input strings or when no string is available.
 */
WardrobeCStatus wardrobe_cabi_status_databases(const char *target);
char *wardrobe_cabi_execute_command(const char *target, const char *command_json);

/* Return an owned copy of a path or an owned serialized relationship command.
 * Both helpers return NULL on failure, including missing or invalid strings.
 */
char *wardrobe_cabi_duplicate_path(const char *value);
char *wardrobe_cabi_relationship_command(const char *drawer_name, const char *field_name,
                                         const char *target_drawer);

#ifdef __cplusplus
}
#endif

#endif
