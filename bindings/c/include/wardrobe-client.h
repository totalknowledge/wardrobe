#ifndef WARDROBE_CLIENT_H
#define WARDROBE_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define WARDROBE_CLIENT_VERSION "0.26.1221"
#define WARDROBE_READ_WRITE 0
#define WARDROBE_READ_ONLY 1

typedef struct WardrobeCClient WardrobeCClient;

typedef struct WardrobeCStatus {
    int ok;
    size_t wardrobe_count;
} WardrobeCStatus;

/* All input strings must be readable, NUL-terminated UTF-8 for the call.
 * Use a local path or URI as target. Pass NULL for profile for local access;
 * a profile path supplies credentials for certificate-authenticated TCP.
 * Local ReadOnly requires existing storage that is ready to read. Readers share
 * a storage lock. Remote access accepts ReadWrite and ReadOnly. A remote
 * ReadOnly handle rejects writes before they are sent.
 *
 * On success, open returns a caller-owned handle, valid until close. On failure
 * it returns NULL. Pass NULL for out_error to skip error details, or a writable
 * pointer slot. Open sets that slot to NULL on success or an owned JSON error
 * string on failure when available. Release an earlier error before reusing
 * the slot. The client retains no pointers to the input strings or error slot.
 */
WardrobeCClient *wardrobe_open(const char *target, int access_mode,
                               const char *profile, char **out_error);

/* Open a remote client with explicit pool limits. Local targets ignore the
 * pool settings. Timeouts are milliseconds and must be greater than zero.
 * max_connections must be greater than zero. NULL pool values are rejected.
 */
WardrobeCClient *wardrobe_open_with_pool(const char *target, int access_mode,
                                         const char *profile, size_t max_connections,
                                         uint64_t acquisition_timeout_ms,
                                         uint64_t connect_timeout_ms, char **out_error);

/* Execute one canonical JSON Command against a live handle. The result is a
 * JSON CommandResult or an object with an "error" field. NULL means no string
 * could be returned. A NULL handle or command is reported as an error.
 *
 * A non-null handle must come from a successful open and still be live.
 * Callers must serialize calls on each handle, including close, using their
 * own synchronization if they share the handle across threads. Each result
 * has independent ownership and can outlive the handle.
 */
char *wardrobe_execute(WardrobeCClient *client, const char *command_json);
char *wardrobe_execute_json(WardrobeCClient *client, const char *command_json);

int wardrobe_execute_bson(WardrobeCClient *client,
                          const uint8_t *command_bson,
                          size_t command_length,
                          uint8_t **out_result,
                          size_t *out_result_length,
                          char **out_error);

int wardrobe_upsert(WardrobeCClient *client,
                    const uint8_t *payload,
                    size_t payload_length,
                    const uint8_t *filter,
                    size_t filter_length,
                    const uint8_t *options,
                    size_t options_length,
                    uint8_t **out_result,
                    size_t *out_result_length,
                    char **out_error);

int wardrobe_read(WardrobeCClient *client,
                  const uint8_t *filter,
                  size_t filter_length,
                  const uint8_t *options,
                  size_t options_length,
                  uint8_t **out_result,
                  size_t *out_result_length,
                  char **out_error);

int wardrobe_delete(WardrobeCClient *client,
                    const uint8_t *filter,
                    size_t filter_length,
                    const uint8_t *options,
                    size_t options_length,
                    uint8_t **out_result,
                    size_t *out_result_length,
                    char **out_error);

int wardrobe_inspect(WardrobeCClient *client,
                     const uint8_t *filter,
                     size_t filter_length,
                     const uint8_t *options,
                     size_t options_length,
                     uint8_t **out_result,
                     size_t *out_result_length,
                     char **out_error);

int wardrobe_count(WardrobeCClient *client,
                   const uint8_t *filter,
                   size_t filter_length,
                   const uint8_t *options,
                   size_t options_length,
                   uint8_t **out_result,
                   size_t *out_result_length,
                   char **out_error);

char *wardrobe_upsert_json(WardrobeCClient *client,
                           const char *payload_json,
                           const char *filter_json,
                           const char *options_json);

char *wardrobe_read_json(WardrobeCClient *client,
                         const char *filter_json,
                         const char *options_json);

char *wardrobe_delete_json(WardrobeCClient *client,
                           const char *filter_json,
                           const char *options_json);

char *wardrobe_inspect_json(WardrobeCClient *client,
                            const char *filter_json,
                            const char *options_json);

char *wardrobe_count_json(WardrobeCClient *client,
                          const char *filter_json,
                          const char *options_json);

/* Execute an array of canonical commands atomically as one transaction.
 * `commands_json` is a JSON array of canonical Command objects (or a JSON
 * Batch command). `wardrobe_batch` accepts BSON or JSON bytes encoding either
 * `{"commands":[...]}` or a JSON array of commands and writes BSON bytes for
 * `CommandResult::Batch` into `out_result`/`out_result_length`.
 */
char *wardrobe_batch_json(WardrobeCClient *client, const char *commands_json);

int wardrobe_batch(WardrobeCClient *client,
                   const uint8_t *commands,
                   size_t commands_length,
                   uint8_t **out_result,
                   size_t *out_result_length,
                   char **out_error);

/* Interactive transactions built on the shared transaction engine.
 * `wardrobe_begin_transaction` returns an owned transaction ID string on
 * success or NULL on failure (writing an owned JSON error into `out_error`
 * when non-null). Execute commands inside the transaction with
 * `wardrobe_transaction_execute_json` or `wardrobe_transaction_execute_bson`,
 * then finalize with `wardrobe_commit_transaction` or
 * `wardrobe_rollback_transaction` (returning 1 on success, 0 on failure).
 */
char *wardrobe_begin_transaction(WardrobeCClient *client, char **out_error);

char *wardrobe_transaction_execute_json(WardrobeCClient *client,
                                        const char *transaction_id,
                                        const char *command_json);

int wardrobe_transaction_execute_bson(WardrobeCClient *client,
                                      const char *transaction_id,
                                      const uint8_t *command_bson,
                                      size_t command_length,
                                      uint8_t **out_result,
                                      size_t *out_result_length,
                                      char **out_error);

int wardrobe_commit_transaction(WardrobeCClient *client,
                                const char *transaction_id,
                                char **out_error);

int wardrobe_rollback_transaction(WardrobeCClient *client,
                                  const char *transaction_id,
                                  char **out_error);

/* Close consumes a live handle and releases its resources, including the
 * local storage lock. Discard all copies of the pointer after close. Existing
 * durability guarantees apply to ReadWrite. ReadOnly preserves persistent
 * database contents. NULL is accepted as a no-op.
 */
void wardrobe_close(WardrobeCClient *client);
int wardrobe_close_checked(WardrobeCClient *client, char **out_error);

/* Treat owned strings as read-only and release each exactly once with this
 * function, using the same library instance that returned it. Pass an
 * outstanding pointer returned by Wardrobe or NULL. Arbitrary, interior,
 * foreign, or previously freed pointers are invalid. NULL is a no-op.
 */
void wardrobe_free_string(char *value);

/* Treat owned binary buffers as read-only and release each exactly once with
 * this function using the exact pointer and byte length returned by
 * wardrobe_execute_bson or the BSON RUDIC functions from the same library
 * instance. Passing NULL or a zero length is a no-op. Arbitrary, interior,
 * foreign, wrong-length, or previously freed buffers are invalid.
 */
void wardrobe_free_bytes(uint8_t *buffer, size_t length);

/* Borrowed NUL-terminated version string for the lifetime of the library.
 * Format: "wardrobe-cabi-" followed by WARDROBE_CLIENT_VERSION. Keep it
 * read-only and leave it allocated.
 */
const char *wardrobe_version(void);

/* Existing stateless helpers. Status and command execution open a default
 * ReadWrite client for each call. Status reports success as ok == 1 or failure
 * as {0, 0}. Execute returns an owned command result or JSON error, or NULL
 * for missing/invalid input strings or when no string is available.
 */
WardrobeCStatus wardrobe_status_wardrobes(const char *target);
char *wardrobe_execute_command(const char *target, const char *command_json);

/* Return an owned copy of a path or an owned serialized relationship command.
 * Both helpers return NULL on failure, including missing or invalid strings.
 */
char *wardrobe_duplicate_path(const char *value);
char *wardrobe_relationship_command(const char *drawer_name, const char *field_name,
                                    const char *target_drawer);

#ifdef __cplusplus
}
#endif

#endif
