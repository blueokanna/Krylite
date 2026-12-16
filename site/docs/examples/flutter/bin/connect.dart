import 'dart:io';

import 'package:krylite_sqlite_connect/readings_connector.dart';

void main(List<String> args) {
  if (args.length != 1 || args.single.isEmpty) {
    stderr.writeln('usage: dart run bin/connect.dart PATH');
    exitCode = 2;
    return;
  }

  try {
    const client = 'flutter';
    final value = withReadingsDatabase(args.single, (db) {
      db.execute('BEGIN IMMEDIATE');
      writeReading(db, client, 42);
      db.execute('COMMIT');
      db.execute('BEGIN IMMEDIATE');
      writeReading(db, client, 99);
      db.execute('ROLLBACK');
      final persisted = readReading(db, client);
      if (persisted != 42) {
        throw StateError(
          '$client: expected 42 after rollback, found $persisted',
        );
      }
      return persisted;
    });
    stdout.writeln('$client = $value');
  } catch (error) {
    stderr.writeln(error);
    exitCode = 1;
  }
}
