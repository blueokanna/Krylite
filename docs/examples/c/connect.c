#include <sqlite3.h>
#include <stdio.h>

static int write_value(sqlite3 *db, const char *client, int value, const char *finish) {
    sqlite3_stmt *statement = NULL;
    int rc = sqlite3_exec(db, "BEGIN IMMEDIATE", NULL, NULL, NULL);
    if (rc != SQLITE_OK) return rc;

    rc = sqlite3_prepare_v2(db,
        "INSERT INTO readings(client, value) VALUES (?, ?) "
        "ON CONFLICT(client) DO UPDATE SET value = excluded.value", -1, &statement, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_bind_text(statement, 1, client, -1, SQLITE_STATIC);
    if (rc == SQLITE_OK) rc = sqlite3_bind_int(statement, 2, value);
    if (rc == SQLITE_OK) {
        rc = sqlite3_step(statement);
        if (rc == SQLITE_DONE) rc = SQLITE_OK;
    }
    int finalize = sqlite3_finalize(statement);
    if (rc == SQLITE_OK) rc = finalize;
    if (rc == SQLITE_OK) rc = sqlite3_exec(db, finish, NULL, NULL, NULL);
    if (rc != SQLITE_OK) {
        fprintf(stderr, "write: %s\n", sqlite3_errmsg(db));
        if (!sqlite3_get_autocommit(db)) sqlite3_exec(db, "ROLLBACK", NULL, NULL, NULL);
    }
    return rc;
}

static int read_value(sqlite3 *db, const char *client) {
    sqlite3_stmt *statement = NULL;
    int rc = sqlite3_prepare_v2(db, "SELECT value FROM readings WHERE client = ?", -1, &statement, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_bind_text(statement, 1, client, -1, SQLITE_STATIC);
    if (rc == SQLITE_OK) {
        rc = sqlite3_step(statement);
        if (rc == SQLITE_ROW && sqlite3_column_int(statement, 0) == 42) rc = SQLITE_OK;
    }
    int finalize = sqlite3_finalize(statement);
    return rc == SQLITE_OK ? finalize : rc;
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fputs("usage: connect PATH CLIENT\n", stderr);
        return 2;
    }

    sqlite3 *db = NULL;
    int rc = sqlite3_open_v2(argv[1], &db, SQLITE_OPEN_READWRITE, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_busy_timeout(db, 5000);
    if (rc == SQLITE_OK) rc = sqlite3_exec(db,
        "PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF;",
        NULL, NULL, NULL);
    if (rc == SQLITE_OK) rc = write_value(db, argv[2], 42, "COMMIT");
    if (rc == SQLITE_OK) rc = write_value(db, argv[2], 99, "ROLLBACK");
    if (rc == SQLITE_OK) rc = read_value(db, argv[2]);
    if (rc != SQLITE_OK) {
        fprintf(stderr, "%s: verification failed (%d, %s)\n", argv[2], rc, sqlite3_errstr(rc));
        sqlite3_close(db);
        return 1;
    }
    if (sqlite3_close(db) != SQLITE_OK) return 1;
    printf("%s = 42\n", argv[2]);
    return 0;
}
