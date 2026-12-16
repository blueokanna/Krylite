import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:krylite_sqlite_connect/readings_connector.dart';

void main() {
  testWidgets('persists writes and rolls back an unfinished transaction', (
    _,
  ) async {
    final path = Platform.environment['KRYLITE_READINGS_DB'];
    if (path == null || path.isEmpty) {
      fail('Set KRYLITE_READINGS_DB to the Rust-created readings file');
    }

    const client = 'flutter';
    withReadingsDatabase(path, (db) => writeReading(db, client, 42));
    final cancelled = StateError('cancel the write');
    expect(
      () => withReadingsDatabase(path, (db) {
        db.execute('BEGIN IMMEDIATE');
        writeReading(db, client, 99);
        throw cancelled;
      }),
      throwsA(same(cancelled)),
    );
    expect(withReadingsDatabase(path, (db) => readReading(db, client)), 42);
  });
}
