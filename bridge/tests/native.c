#include "krylite.h"

#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const uint8_t item_text[] = {'c', 'a', 'f', 0xc3, 0xa9, 0, 'x'};
static const uint8_t item_blob[] = {0, 0xff, 0x7f, 0};
static const char select_items[] =
    "SELECT id, ratio, label, payload, note FROM native_items ORDER BY id";

static void expect_status(uint64_t status, uint32_t expected, const char *call,
                          int line)
{
    if (KRYLITE_STATUS_CODE(status) != expected ||
        (expected == KRYLITE_OK && status != 0)) {
        fprintf(stderr, "line %d: %s returned %" PRIu32 " (detail %" PRIu32
                        "), expected %" PRIu32 "\n",
                line, call, KRYLITE_STATUS_CODE(status),
                KRYLITE_STATUS_DETAIL(status), expected);
        exit(EXIT_FAILURE);
    }
}

#define EXPECT_STATUS(call, expected) \
    expect_status((call), (expected), #call, __LINE__)
#define OK(call) EXPECT_STATUS(call, KRYLITE_OK)
#define CHECK(condition)                                                   \
    do {                                                                   \
        if (!(condition)) {                                                \
            fprintf(stderr, "line %d: check failed: %s\n",                 \
                    __LINE__, #condition);                                 \
            exit(EXIT_FAILURE);                                            \
        }                                                                  \
    } while (0)

static uint64_t prepare(const char *sql)
{
    uint64_t stmt;
    OK(krylite_prepare((const uint8_t *)sql, strlen(sql), &stmt));
    CHECK(stmt != 0);
    return stmt;
}

static uint64_t execute(uint64_t conn, uint64_t stmt, const krylite_value *values,
                        size_t count)
{
    uint64_t result;
    OK(krylite_execute(conn, stmt, values, count, &result));
    CHECK(result != 0);
    return result;
}

static void expect_changes(uint64_t result, uint64_t changes)
{
    krylite_result_info info;
    OK(krylite_result_get_info(result, &info));
    CHECK(info.kind == KRYLITE_RESULT_CHANGES && info.changes == changes);
    OK(krylite_result_release(result));
}

static void expect_rows(uint64_t result, size_t rows)
{
    krylite_result_info info;
    OK(krylite_result_get_info(result, &info));
    CHECK(info.kind == KRYLITE_RESULT_ROWS && info.rows == rows);
    CHECK(info.columns == 5);
}

static void create_items(uint64_t conn)
{
    uint64_t stmt = prepare("CREATE TABLE native_items (id INTEGER PRIMARY KEY, "
                            "ratio REAL, label TEXT, payload BLOB, note TEXT)");
    expect_changes(execute(conn, stmt, NULL, 0), 0);
    OK(krylite_statement_release(stmt));
}

static uint64_t prepare_insert(void)
{
    uint64_t stmt = prepare("INSERT INTO native_items VALUES (?, ?, ?, ?, ?)");
    size_t count;
    OK(krylite_parameter_count(stmt, &count));
    CHECK(count == 5);
    return stmt;
}

static void insert_item(uint64_t conn, uint64_t stmt, int64_t id)
{
    const krylite_value values[] = {
        {KRYLITE_VALUE_INTEGER, 0, id, 0.0, NULL, 0},
        {KRYLITE_VALUE_REAL, 0, 0, 1.25, NULL, 0},
        {KRYLITE_VALUE_TEXT, 0, 0, 0.0, item_text, sizeof(item_text)},
        {KRYLITE_VALUE_BLOB, 0, 0, 0.0, item_blob, sizeof(item_blob)},
        {KRYLITE_VALUE_NULL, 0, 0, 0.0, NULL, 0}
    };
    expect_changes(execute(conn, stmt, values, sizeof(values) / sizeof(values[0])), 1);
}

static void expect_first_item(uint64_t result)
{
    krylite_bytes column;
    krylite_value value;
    expect_rows(result, 1);
    OK(krylite_result_column(result, 2, &column));
    CHECK(column.len == sizeof("label") - 1 && column.data != NULL);
    CHECK(memcmp(column.data, "label", column.len) == 0);
    OK(krylite_result_value(result, 0, 0, &value));
    CHECK(value.kind == KRYLITE_VALUE_INTEGER && value.integer == 1);
    OK(krylite_result_value(result, 0, 1, &value));
    CHECK(value.kind == KRYLITE_VALUE_REAL && value.real == 1.25);
    OK(krylite_result_value(result, 0, 2, &value));
    CHECK(value.kind == KRYLITE_VALUE_TEXT && value.len == sizeof(item_text));
    CHECK(value.data != NULL && memcmp(value.data, item_text, value.len) == 0);
    OK(krylite_result_value(result, 0, 3, &value));
    CHECK(value.kind == KRYLITE_VALUE_BLOB && value.len == sizeof(item_blob));
    CHECK(value.data != NULL && memcmp(value.data, item_blob, value.len) == 0);
    OK(krylite_result_value(result, 0, 4, &value));
    CHECK(value.kind == KRYLITE_VALUE_NULL);

    krylite_value row[5];
    OK(krylite_result_row(result, 0, row, 5));
    CHECK(row[0].kind == KRYLITE_VALUE_INTEGER && row[0].integer == 1);
    CHECK(row[1].kind == KRYLITE_VALUE_REAL && row[1].real == 1.25);
    CHECK(row[2].kind == KRYLITE_VALUE_TEXT && row[2].len == sizeof(item_text));
    CHECK(memcmp(row[2].data, item_text, row[2].len) == 0);
    CHECK(row[3].kind == KRYLITE_VALUE_BLOB && row[3].len == sizeof(item_blob));
    CHECK(memcmp(row[3].data, item_blob, row[3].len) == 0);
    CHECK(row[4].kind == KRYLITE_VALUE_NULL);
    EXPECT_STATUS(krylite_result_row(result, 0, row, 4), KRYLITE_INVALID_ARGUMENT);
    EXPECT_STATUS(krylite_result_row(result, 1, row, 5), KRYLITE_INVALID_ARGUMENT);
    EXPECT_STATUS(krylite_result_row(result, 0, NULL, 5), KRYLITE_INVALID_ARGUMENT);
    CHECK(row[0].integer == 1 && row[3].len == sizeof(item_blob));
}

static void test_memory(void)
{
    uint64_t conn;
    uint64_t sequence;
    uint64_t result;
    krylite_value borrowed_blob;
    size_t count;
    krylite_result_info info;
    OK(krylite_open_memory(&conn));
    CHECK(conn != 0);
    EXPECT_STATUS(krylite_begin(0), KRYLITE_INVALID_HANDLE);

    OK(krylite_begin(conn));
    create_items(conn);
    uint64_t insert = prepare_insert();
    uint64_t select = prepare(select_items);
    EXPECT_STATUS(krylite_execute(conn, insert, NULL, 0, &result), KRYLITE_BINDINGS);
    insert_item(conn, insert, 1);
    result = execute(conn, select, NULL, 0);
    expect_first_item(result);
    OK(krylite_result_value(result, 0, 3, &borrowed_blob));
    OK(krylite_commit(conn, &sequence));

    CHECK(conn != select && conn != result && select != result);
    EXPECT_STATUS(krylite_begin(select), KRYLITE_INVALID_HANDLE);
    EXPECT_STATUS(krylite_parameter_count(result, &count), KRYLITE_INVALID_HANDLE);
    EXPECT_STATUS(krylite_result_get_info(conn, &info), KRYLITE_INVALID_HANDLE);

    OK(krylite_begin(conn));
    insert_item(conn, insert, 2);
    uint64_t pending = execute(conn, select, NULL, 0);
    expect_rows(pending, 2);
    OK(krylite_rollback(conn));
    expect_rows(pending, 2);
    OK(krylite_result_release(pending));
    uint64_t rolled_back = execute(conn, select, NULL, 0);
    expect_first_item(rolled_back);
    OK(krylite_result_release(rolled_back));

    OK(krylite_statement_release(insert));
    OK(krylite_close(conn));
    EXPECT_STATUS(krylite_close(conn), KRYLITE_INVALID_HANDLE);
    OK(krylite_parameter_count(select, &count));
    CHECK(count == 0);
    OK(krylite_statement_release(select));
    EXPECT_STATUS(krylite_parameter_count(select, &count), KRYLITE_INVALID_HANDLE);

    expect_first_item(result);
    CHECK(borrowed_blob.len == sizeof(item_blob) && borrowed_blob.data != NULL);
    CHECK(memcmp(borrowed_blob.data, item_blob, sizeof(item_blob)) == 0);
    OK(krylite_result_release(result));
    EXPECT_STATUS(krylite_result_get_info(result, &info), KRYLITE_INVALID_HANDLE);
    EXPECT_STATUS(krylite_result_release(result), KRYLITE_INVALID_HANDLE);
}

static void test_file(const char *path)
{
    const uint8_t *path_bytes = (const uint8_t *)path;
    const size_t path_len = strlen(path);
    uint64_t conn;
    uint64_t sequence;
    OK(krylite_open(path_bytes, path_len, &conn));
    OK(krylite_begin(conn));
    create_items(conn);
    uint64_t insert = prepare_insert();
    insert_item(conn, insert, 1);
    OK(krylite_commit(conn, &sequence));
    CHECK(sequence > 0);

    /* Closing with an active transaction must discard this insert. */
    OK(krylite_begin(conn));
    insert_item(conn, insert, 2);
    OK(krylite_close(conn));
    OK(krylite_statement_release(insert));

    uint64_t select = prepare(select_items);
    OK(krylite_open(path_bytes, path_len, &conn));
    uint64_t rows = execute(conn, select, NULL, 0);
    expect_first_item(rows);
    OK(krylite_result_release(rows));
    OK(krylite_checkpoint(conn));
    OK(krylite_close(conn));

    OK(krylite_open(path_bytes, path_len, &conn));
    rows = execute(conn, select, NULL, 0);
    expect_first_item(rows);
    OK(krylite_result_release(rows));
    OK(krylite_statement_release(select));
    OK(krylite_close(conn));
}

int main(int argc, char **argv)
{
    if (argc != 2 || argv[1][0] == '\0') {
        fprintf(stderr, "Usage: %s <fresh UTF-8 scratch database directory>\n", argv[0]);
        return EXIT_FAILURE;
    }
    CHECK(krylite_abi_version() == KRYLITE_ABI_VERSION);
    test_memory();
    test_file(argv[1]);
    return EXIT_SUCCESS;
}
