#ifndef WARDROBE_CLIENT_H
#define WARDROBE_CLIENT_H

#include <stddef.h>
#include <stdint.h>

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
char *wardrobe_cabi_execute_json(WardrobeCClient *client, const char *command_json);

int wardrobe_cabi_execute_bson(WardrobeCClient *client,
                               const uint8_t *command_bson,
                               size_t command_length,
                               uint8_t **out_result,
                               size_t *out_result_length,
                               char **out_error);

int wardrobe_cabi_upsert(WardrobeCClient *client,
                         const uint8_t *payload,
                         size_t payload_length,
                         const uint8_t *filter,
                         size_t filter_length,
                         const uint8_t *options,
                         size_t options_length,
                         uint8_t **out_result,
                         size_t *out_result_length,
                         char **out_error);

int wardrobe_cabi_read(WardrobeCClient *client,
                       const uint8_t *filter,
                       size_t filter_length,
                       const uint8_t *options,
                       size_t options_length,
                       uint8_t **out_result,
                       size_t *out_result_length,
                       char **out_error);

int wardrobe_cabi_delete(WardrobeCClient *client,
                         const uint8_t *filter,
                         size_t filter_length,
                         const uint8_t *options,
                         size_t options_length,
                         uint8_t **out_result,
                         size_t *out_result_length,
                         char **out_error);

int wardrobe_cabi_inspect(WardrobeCClient *client,
                          const uint8_t *filter,
                          size_t filter_length,
                          const uint8_t *options,
                          size_t options_length,
                          uint8_t **out_result,
                          size_t *out_result_length,
                          char **out_error);

int wardrobe_cabi_count(WardrobeCClient *client,
                        const uint8_t *filter,
                        size_t filter_length,
                        const uint8_t *options,
                        size_t options_length,
                        uint8_t **out_result,
                        size_t *out_result_length,
                        char **out_error);

char *wardrobe_cabi_upsert_json(WardrobeCClient *client,
                                const char *payload_json,
                                const char *filter_json,
                                const char *options_json);

char *wardrobe_cabi_read_json(WardrobeCClient *client,
                              const char *filter_json,
                              const char *options_json);

char *wardrobe_cabi_delete_json(WardrobeCClient *client,
                                const char *filter_json,
                                const char *options_json);

char *wardrobe_cabi_inspect_json(WardrobeCClient *client,
                                 const char *filter_json,
                                 const char *options_json);

char *wardrobe_cabi_count_json(WardrobeCClient *client,
                               const char *filter_json,
                               const char *options_json);

/* Close consumes a live handle and releases its resources, including the
 * local storage lock. Discard all copies of the pointer after close. Existing
 * durability guarantees apply to ReadWrite. ReadOnly preserves persistent
 * database contents. NULL is accepted as a no-op.
 */
void wardrobe_cabi_close(WardrobeCClient *client);
int wardrobe_cabi_close_checked(WardrobeCClient *client, char **out_error);

/* Treat owned strings as read-only and release each exactly once with this
 * function, using the same library instance that returned it. Pass an
 * outstanding pointer returned by Wardrobe or NULL. Arbitrary, interior,
 * foreign, or previously freed pointers are invalid. NULL is a no-op.
 */
void wardrobe_cabi_free_string(char *value);

/* Treat owned binary buffers as read-only and release each exactly once with
 * this function using the exact pointer and byte length returned by
 * wardrobe_cabi_execute_bson from the same library instance. Passing NULL or a
 * zero length is a no-op. Arbitrary, interior, foreign, wrong-length, or
 * previously freed buffers are invalid.
 */
void wardrobe_cabi_free_bytes(uint8_t *buffer, size_t length);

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
