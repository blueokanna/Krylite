#ifndef KRYLITE_H_INCLUDED
#define KRYLITE_H_INCLUDED

#include <stddef.h>
#include <stdint.h>

#ifdef _WIN32
#define KRYLITE_CALL __cdecl
#else
#define KRYLITE_CALL
#endif

#ifdef __cplusplus
extern "C" {
#endif

#define KRYLITE_ABI_VERSION 1u

/* The low 32 bits contain the status code. The high 32 bits contain the
 * raw OS error code for STORAGE and INDETERMINATE, or the SQL byte offset
 * for SYNTAX.
 */
#define KRYLITE_STATUS_CODE(status) ((uint32_t)(status))
#define KRYLITE_STATUS_DETAIL(status) ((uint32_t)((uint64_t)(status) >> 32))

enum krylite_status_code {
    KRYLITE_OK = 0,
    KRYLITE_INVALID_ARGUMENT = 1,
    KRYLITE_INVALID_HANDLE = 2,
    KRYLITE_TRANSACTION_STATE = 3,
    KRYLITE_STORAGE = 4,
    KRYLITE_INDETERMINATE = 5,
    KRYLITE_POISONED = 6,
    KRYLITE_CORRUPT = 7,
    KRYLITE_CONFLICT = 8,
    KRYLITE_BUSY = 9,
    KRYLITE_BUFFER_TOO_SMALL = 10,
    KRYLITE_OUT_OF_MEMORY = 11,
    KRYLITE_LIMIT = 12,
    KRYLITE_INVALID_CONFIG = 13,
    KRYLITE_INVALID_SCHEMA = 14,
    KRYLITE_INVALID_VALUE = 15,
    KRYLITE_ALREADY_EXISTS = 16,
    KRYLITE_NO_SUCH_TABLE = 17,
    KRYLITE_NO_SUCH_COLUMN = 18,
    KRYLITE_CONSTRAINT = 19,
    KRYLITE_BINDINGS = 20,
    KRYLITE_UNSUPPORTED = 21,
    KRYLITE_SYNTAX = 22,
    KRYLITE_INTERNAL = 23
};

enum krylite_value_kind {
    KRYLITE_VALUE_NULL = 0,
    KRYLITE_VALUE_INTEGER = 1,
    KRYLITE_VALUE_REAL = 2,
    KRYLITE_VALUE_TEXT = 3,
    KRYLITE_VALUE_BLOB = 4
};

enum krylite_result_kind {
    KRYLITE_RESULT_CHANGES = 0,
    KRYLITE_RESULT_ROWS = 1
};

typedef struct krylite_bytes {
    const uint8_t *data;
    size_t len;
} krylite_bytes;

typedef struct krylite_value {
    uint32_t kind;
    uint32_t reserved; /* Set to zero for input values. */
    int64_t integer;
    double real;
    const uint8_t *data; /* UTF-8 for TEXT, arbitrary bytes for BLOB. */
    size_t len;
} krylite_value;

typedef struct krylite_result_info {
    uint32_t kind;
    uint32_t reserved;
    uint64_t changes;
    size_t rows;
    size_t columns;
} krylite_result_info;

/* Handles are opaque identifiers unique within the loaded library. Zero is invalid.
 * Pointers must refer to valid, aligned, nonoverlapping storage for the call.
 * Empty inputs may use NULL. Text and SQL byte lengths exclude any terminator.
 * Valid scalar output objects are zeroed on failure. After fork, use only after exec.
 */
uint32_t KRYLITE_CALL krylite_abi_version(void);

/* Open or create a durable database in a dedicated local directory.
 * The path is a UTF-8 byte span.
 */
uint64_t KRYLITE_CALL krylite_open(const uint8_t *path, size_t len,
                                  uint64_t *out);
uint64_t KRYLITE_CALL krylite_open_memory(uint64_t *out);

/* Close waits for in-flight connection operations, rolls back an active
 * transaction and invalidates the connection. Statements and results have
 * independent lifetimes and must be released separately.
 */
uint64_t KRYLITE_CALL krylite_close(uint64_t conn);
uint64_t KRYLITE_CALL krylite_begin(uint64_t conn);
uint64_t KRYLITE_CALL krylite_commit(uint64_t conn, uint64_t *sequence);
uint64_t KRYLITE_CALL krylite_rollback(uint64_t conn);
uint64_t KRYLITE_CALL krylite_checkpoint(uint64_t conn);

uint64_t KRYLITE_CALL krylite_prepare(const uint8_t *sql, size_t len,
                                     uint64_t *stmt);
uint64_t KRYLITE_CALL krylite_parameter_count(uint64_t stmt, size_t *out);
uint64_t KRYLITE_CALL krylite_execute(uint64_t conn, uint64_t stmt,
                                     const krylite_value *values, size_t count,
                                     uint64_t *result);
uint64_t KRYLITE_CALL krylite_statement_release(uint64_t stmt);

/* Row and column indices are zero-based. Column names and text/blob values
 * are borrowed byte spans valid until result release. Coordinate result
 * release with all readers, including those using previously returned spans.
 */
uint64_t KRYLITE_CALL krylite_result_get_info(uint64_t result,
                                             krylite_result_info *out);
uint64_t KRYLITE_CALL krylite_result_column(uint64_t result, size_t col,
                                           krylite_bytes *out);
uint64_t KRYLITE_CALL krylite_result_value(uint64_t result, size_t row,
                                          size_t col, krylite_value *out);
/* Fill an array with one row. Count must equal the number of projected
 * columns. The array is written on success only.
 */
uint64_t KRYLITE_CALL krylite_result_row(uint64_t result, size_t row,
                                        krylite_value *out, size_t count);
uint64_t KRYLITE_CALL krylite_result_release(uint64_t result);

#ifdef __cplusplus
}
#endif

#endif /* KRYLITE_H_INCLUDED */
