#include <stdio.h>
#include <string.h>

#include <wardrobe-client.h>

static const char upsert[] =
    "{\"upsert\":{\"payload\":{\"_id\":\"@book:one\",\"title\":\"Native example\"},"
    "\"filter\":{\"Drawer\":\"book\"},\"options\":{}}}";
static const char read_book[] =
    "{\"read\":{\"filter\":{\"Pointer\":\"@book:one\"},\"options\":{}}}";

static int run(WardrobeCClient *client, const char *command,
               const char *expected_prefix, const char *expected_text)
{
    char *result = wardrobe_cabi_execute(client, command);
    /* The sample checks its known responses. Applications should decode JSON. */
    int matched = result && strncmp(result, expected_prefix, strlen(expected_prefix)) == 0
                  && (!expected_text || strstr(result, expected_text));
    if (matched) {
        puts(result);
    } else {
        fprintf(stderr, "Unexpected command result: %s\n", result ? result : "NULL");
    }
    wardrobe_cabi_free_string(result);
    return matched;
}

static int write_database(WardrobeCClient *client)
{
    return run(client, "{invalid", "{\"error\":", "deserialize")
        && run(client, "{\"create\":{\"Database\":{\"database_name\":\"catalog\"}}}",
               "{\"create\":", NULL)
        && run(client, "{\"create\":{\"Schema\":{\"database_name\":\"catalog\","
                       "\"schema_name\":\"public\"}}}", "{\"create\":", NULL)
        && run(client, "{\"create\":{\"Drawer\":{\"database_name\":\"catalog\","
                       "\"schema_name\":\"public\",\"drawer_name\":\"book\"}}}",
               "{\"create\":", NULL)
        && run(client, upsert, "{\"upsert\":", "@book:one")
        && run(client, read_book, "{\"read\":", "Native example");
}

static int read_database(WardrobeCClient *client)
{
    return run(client, read_book, "{\"read\":", "Native example")
        && run(client, upsert, "{\"error\":", "ReadOnly");
}

int main(int argc, char **argv)
{
    if (argc != 3 || (strcmp(argv[1], "write") != 0 && strcmp(argv[1], "read") != 0)) {
        fprintf(stderr, "Usage: %s write|read DATABASE_DIRECTORY\n", argv[0]);
        return 1;
    }

    const char *version = wardrobe_cabi_version();
    if (strcmp(version, "wardrobe-cabi-" WARDROBE_CLIENT_VERSION) != 0) {
        fprintf(stderr, "Unexpected Wardrobe library version: %s\n", version);
        return 1;
    }

    int mode = strcmp(argv[1], "write") == 0 ? WARDROBE_READ_WRITE : WARDROBE_READ_ONLY;
    char *error = NULL;
    WardrobeCClient *client = wardrobe_cabi_open(argv[2], mode, NULL, &error);
    if (!client) {
        fprintf(stderr, "Wardrobe initialization failed: %s\n", error ? error : "no details");
        wardrobe_cabi_free_string(error);
        return 1;
    }

    int ok = mode == WARDROBE_READ_WRITE ? write_database(client) : read_database(client);
    wardrobe_cabi_close(client);
    if (ok && mode == WARDROBE_READ_WRITE) {
        WardrobeCStatus status = wardrobe_cabi_status_databases(argv[2]);
        ok = status.ok == 1 && status.database_count == 1;
        if (!ok) {
            fputs("Wardrobe status failed after reopening the database\n", stderr);
        }
    }
    return ok ? 0 : 1;
}
