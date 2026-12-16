#import <Foundation/Foundation.h>
#include <sqlite3.h>
#include <stdio.h>

static int writeReading(sqlite3 *db, NSString *client, sqlite3_int64 value, BOOL commit) {
    int rc = sqlite3_exec(db, "BEGIN IMMEDIATE", NULL, NULL, NULL);
    if (rc != SQLITE_OK) return rc;

    sqlite3_stmt *statement = NULL;
    rc = sqlite3_prepare_v2(db,
        "INSERT INTO readings(client, value) VALUES (?, ?) "
        "ON CONFLICT(client) DO UPDATE SET value = excluded.value", -1, &statement, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_bind_text(statement, 1, client.UTF8String, -1, SQLITE_TRANSIENT);
    if (rc == SQLITE_OK) rc = sqlite3_bind_int64(statement, 2, value);
    if (rc == SQLITE_OK) {
        rc = sqlite3_step(statement);
        if (rc == SQLITE_DONE) rc = SQLITE_OK;
    }
    int finalized = sqlite3_finalize(statement);
    if (rc == SQLITE_OK) rc = finalized;
    if (rc == SQLITE_OK) rc = sqlite3_exec(db, commit ? "COMMIT" : "ROLLBACK", NULL, NULL, NULL);
    return rc;
}

static int checkReading(sqlite3 *db, NSString *client, BOOL *matches) {
    sqlite3_stmt *statement = NULL;
    int rc = sqlite3_prepare_v2(db, "SELECT value FROM readings WHERE client = ?", -1, &statement, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_bind_text(statement, 1, client.UTF8String, -1, SQLITE_TRANSIENT);
    if (rc == SQLITE_OK) {
        rc = sqlite3_step(statement);
        *matches = rc == SQLITE_ROW && sqlite3_column_int64(statement, 0) == 42;
        if (rc == SQLITE_ROW || rc == SQLITE_DONE) rc = SQLITE_OK;
    }
    int finalized = sqlite3_finalize(statement);
    return rc == SQLITE_OK ? finalized : rc;
}

int main(void) {
    @autoreleasepool {
        NSArray<NSString *> *args = NSProcessInfo.processInfo.arguments;
        if (args.count != 2) {
            fputs("usage: sqlite-objc PATH\n", stderr);
            return 2;
        }

        const char *path = args[1].fileSystemRepresentation;
        if (path == NULL || *path == '\0') {
            fputs("objc: expected a filesystem path\n", stderr);
            return 2;
        }

        NSString *client = @"objc";
        BOOL matches = NO;
        sqlite3 *db = NULL;
        int rc = sqlite3_open_v2(path, &db, SQLITE_OPEN_READWRITE, NULL);
        if (rc == SQLITE_OK) rc = sqlite3_busy_timeout(db, 5000);
        if (rc == SQLITE_OK) rc = sqlite3_exec(db,
            "PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF;",
            NULL, NULL, NULL);
        if (rc == SQLITE_OK) rc = writeReading(db, client, 42, YES);
        if (rc == SQLITE_OK) rc = writeReading(db, client, 99, NO);
        if (rc == SQLITE_OK) rc = checkReading(db, client, &matches);
        if (rc != SQLITE_OK) {
            fprintf(stderr, "objc: SQLite error %d: %s\n", rc, db ? sqlite3_errmsg(db) : sqlite3_errstr(rc));
            if (db != NULL && !sqlite3_get_autocommit(db)) {
                sqlite3_exec(db, "ROLLBACK", NULL, NULL, NULL);
            }
        }
        int closed = sqlite3_close(db);
        if (rc != SQLITE_OK) return 1;
        if (closed != SQLITE_OK) {
            fprintf(stderr, "objc: close failed: %s\n", sqlite3_errstr(closed));
            return 1;
        }
        if (!matches) {
            fputs("objc: expected 42 after rollback\n", stderr);
            return 1;
        }
        puts("objc = 42");
        return 0;
    }
}
