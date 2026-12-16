import 'dart:io';

import 'package:sqlite3/sqlite3.dart';

/// Runs a synchronous operation on an existing native SQLite file.
///
/// The connection closes when [operation] returns or throws. SQLite rolls back
/// any transaction still open at that point.
T withReadingsDatabase<T>(String path, T Function(Database db) operation) {
  if (path.isEmpty) {
    throw ArgumentError.value(path, 'path', 'Expected a filesystem path');
  }
  final db = sqlite3.open(File(path).absolute.path, mode: OpenMode.readWrite);
  try {
    db.execute('PRAGMA busy_timeout = 5000');
    db.execute('PRAGMA synchronous = FULL');
    db.execute('PRAGMA foreign_keys = ON');
    db.execute('PRAGMA trusted_schema = OFF');
    return operation(db);
  } finally {
    db.close();
  }
}

/// Inserts or updates a reading within the connection's current transaction.
void writeReading(Database db, String client, int value) {
  db.execute(
    '''
INSERT INTO readings(client, value) VALUES (?, ?)
ON CONFLICT(client) DO UPDATE SET value = excluded.value
''',
    [client, value],
  );
}

/// Returns the value for [client], or `null` if the client has no reading.
int? readReading(Database db, String client) {
  final rows = db.select('SELECT value FROM readings WHERE client = ?', [
    client,
  ]);
  return rows.isEmpty ? null : rows.single['value'] as int;
}
