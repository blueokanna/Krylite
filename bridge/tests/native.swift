import KryliteNative

func check(_ status: UInt64, line: UInt = #line) {
    precondition(status == 0, "Krylite status \(status) at line \(line)")
}

func prepare(_ sql: String) -> UInt64 {
    var statement: UInt64 = 0
    check(Array(sql.utf8).withUnsafeBufferPointer { bytes in
        krylite_prepare(bytes.baseAddress, bytes.count, &statement)
    })
    return statement
}

func execute(_ connection: UInt64, _ sql: String, _ values: [krylite_value] = []) -> UInt64 {
    let statement = prepare(sql)
    defer { check(krylite_statement_release(statement)) }
    var result: UInt64 = 0
    check(values.withUnsafeBufferPointer { parameters in
        krylite_execute(connection, statement, parameters.baseAddress, parameters.count, &result)
    })
    return result
}

func testNativeConnection() {
    precondition(krylite_abi_version() == KRYLITE_ABI_VERSION)
    var connection: UInt64 = 0
    check(krylite_open_memory(&connection))
    defer { check(krylite_close(connection)) }
    check(krylite_begin(connection))
    check(krylite_result_release(execute(connection, "CREATE TABLE t(id INTEGER PRIMARY KEY, data BLOB)")))
    let data: [UInt8] = [0, 255, 1, 0]
    data.withUnsafeBufferPointer { bytes in
        var value = krylite_value()
        value.kind = UInt32(KRYLITE_VALUE_BLOB.rawValue)
        value.data = bytes.baseAddress
        value.len = bytes.count
        check(krylite_result_release(execute(connection, "INSERT INTO t (data) VALUES (?)", [value])))
    }
    var sequence: UInt64 = 0
    check(krylite_commit(connection, &sequence))
    precondition(sequence == 1)

    let result = execute(connection, "SELECT id, data FROM t")
    defer { check(krylite_result_release(result)) }
    var info = krylite_result_info()
    check(krylite_result_get_info(result, &info))
    precondition(info.kind == KRYLITE_RESULT_ROWS.rawValue && info.rows == 1 && info.columns == 2)
    var row = Array(repeating: krylite_value(), count: info.columns)
    check(row.withUnsafeMutableBufferPointer { cells in
        krylite_result_row(result, 0, cells.baseAddress, cells.count)
    })
    precondition(row[0].kind == KRYLITE_VALUE_INTEGER.rawValue && row[0].integer == 1)
    precondition(row[1].kind == KRYLITE_VALUE_BLOB.rawValue && row[1].len == data.count)
    precondition(Array(UnsafeBufferPointer(start: row[1].data, count: row[1].len)) == data)
}

testNativeConnection()
