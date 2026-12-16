import { statSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';

const path = process.argv[2];
if (!path) throw new Error('usage: node connect.mjs PATH');
if (!statSync(path).isFile()) throw new Error('Expected an existing SQLite file');

const db = new DatabaseSync(path);
try {
  db.exec(`
    PRAGMA busy_timeout = 5000;
    PRAGMA synchronous = FULL;
    PRAGMA foreign_keys = ON;
    PRAGMA trusted_schema = OFF;
  `);
  const put = db.prepare(`
    INSERT INTO readings(client, value) VALUES (?, ?)
    ON CONFLICT(client) DO UPDATE SET value = excluded.value
  `);
  for (const [value, finish] of [[42, 'COMMIT'], [99, 'ROLLBACK']]) {
    db.exec('BEGIN IMMEDIATE');
    try {
      put.run('node', value);
      db.exec(finish);
    } catch (error) {
      if (db.isTransaction) db.exec('ROLLBACK');
      throw error;
    }
  }
  const row = db.prepare('SELECT value FROM readings WHERE client = ?').get('node');
  if (row?.value !== 42) throw new Error(`node: expected 42, found ${row?.value}`);
  console.log('node = 42');
} finally {
  db.close();
}
