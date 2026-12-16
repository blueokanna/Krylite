import CSQLite

struct SQLiteFailure: Error, CustomStringConvertible {
    let description: String
}

func check(_ code: Int32, _ db: OpaquePointer?) throws {
    guard code == SQLITE_OK else {
        let message = db.map { String(cString: sqlite3_errmsg($0)) }
            ?? String(cString: sqlite3_errstr(code))
        throw SQLiteFailure(description: "SQLite \(code): \(message)")
    }
}

func execute(_ db: OpaquePointer, _ sql: String) throws {
    try check(sqlite3_exec(db, sql, nil, nil, nil), db)
}

func withStatement<T>(_ db: OpaquePointer, _ sql: String, _ body: (OpaquePointer) throws -> T) throws -> T {
    var statement: OpaquePointer?
    try check(sqlite3_prepare_v2(db, sql, -1, &statement, nil), db)
    guard let statement else { throw SQLiteFailure(description: "missing SQLite statement") }
    defer { sqlite3_finalize(statement) }
    return try body(statement)
}

func run(_ path: String) throws {
    var connection: OpaquePointer?
    let result = sqlite3_open_v2(path, &connection, SQLITE_OPEN_READWRITE, nil)
    defer { if let connection { sqlite3_close(connection) } }
    try check(result, connection)
    guard let db = connection else { throw SQLiteFailure(description: "missing SQLite connection") }
    try check(sqlite3_busy_timeout(db, 5000), db)
    try execute(db, "PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF;")

    let put = """
        INSERT INTO readings(client, value) VALUES (?, ?)
        ON CONFLICT(client) DO UPDATE SET value = excluded.value
        """
    try "swift".withCString { client in
        for (value, finish) in [(Int32(42), "COMMIT"), (99, "ROLLBACK")] {
            try execute(db, "BEGIN IMMEDIATE")
            do {
                try withStatement(db, put) { statement in
                    try check(sqlite3_bind_text(statement, 1, client, -1, nil), db)
                    try check(sqlite3_bind_int(statement, 2, value), db)
                    let step = sqlite3_step(statement)
                    if step != SQLITE_DONE { try check(step, db) }
                }
                try execute(db, finish)
            } catch {
                if sqlite3_get_autocommit(db) == 0 { try? execute(db, "ROLLBACK") }
                throw error
            }
        }
        try withStatement(db, "SELECT value FROM readings WHERE client = ?") { statement in
            try check(sqlite3_bind_text(statement, 1, client, -1, nil), db)
            guard sqlite3_step(statement) == SQLITE_ROW, sqlite3_column_int(statement, 0) == 42 else {
                throw SQLiteFailure(description: "swift: expected 42")
            }
        }
    }
    print("swift = 42")
}

guard CommandLine.arguments.count == 2 else {
    throw SQLiteFailure(description: "usage: swift-connect PATH")
}
try run(CommandLine.arguments[1])
