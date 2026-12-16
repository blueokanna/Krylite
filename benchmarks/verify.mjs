import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

// The benchmark writes a fixed CSV schema containing identifiers and numbers only.
const [path, ...options] = process.argv.slice(2);
assert.ok(options.length <= 1 && options.every(option => ['--comparisons-only', '--with-visibility'].includes(option)), 'unknown verifier option');
const directory = path ?? fileURLToPath(new URL('../docs/results/', import.meta.url));

function records(file) {
    const [header, ...lines] = readFileSync(join(directory, `${file}.csv`), 'utf8').trim().split(/\r?\n/);
    const split = line => line.split(',').map(field => field.replace(/^"([^"]*)"$/, '$1'));
    const names = split(header);
    return lines.map(line => {
        const fields = split(line);
        assert.equal(fields.length, names.length, `${file} has an incomplete record`);
        return Object.fromEntries(names.map((name, index) => {
            const value = fields[index];
            if (['engine', 'scheduling', 'pattern', 'version', 'change'].includes(name)) return [name, value];
            assert.match(value, /^\d+(\.\d+)?$/);
            assert.ok(Number.isFinite(Number(value)));
            return [name, Number(value)];
        }));
    });
}

function median(values) {
    const sorted = values.slice().sort((a, b) => a - b);
    return (sorted[Math.floor((sorted.length - 1) / 2)] + sorted[Math.floor(sorted.length / 2)]) / 2;
}

const engines = ['krylite', 'sqlite', 'turso', 'turso-mvcc'];
const cases = [
    ['fixed-serial', 'Fixed', 'Serial', 200, 200, 12, 8, 24],
    ['fixed-adaptive', 'Fixed', 'Adaptive', 200, 200, 12, 8, 24],
    ['writes', 'Free', 'Adaptive', 200, 0, 12, 8, 0],
    ['writes-256', 'Free', 'Adaptive', 200, 0, 12, 8, 0],
    ['writes-extended', 'Free', 'Adaptive', 200, 0, 120, 8, 0],
    ['reads', 'Free', 'Adaptive', 0, 200, 0, 1, 2000],
];

for (const [file, pattern, scheduling, writers, readers, rounds, size, reads] of cases) {
    const rows = records(file);
    assert.equal(rows.length, 16);
    const writeCount = writers * rounds * size;
    const readCount = readers * reads * (pattern === 'Fixed' ? rounds : 1);
    const points = Math.ceil(reads / 4);
    const returned = pattern === 'Fixed' ? readers * rounds * (points + (reads - points) * size) : readCount;
    for (let trial = 1; trial <= 4; trial++) {
        assert.deepEqual(rows.filter(row => row.trial === trial).map(row => row.position), [1, 2, 3, 4]);
    }
    console.log(file);
    for (const engine of engines) {
        const samples = rows.filter(row => row.engine === engine);
        assert.deepEqual(samples.map(row => row.trial), [1, 2, 3, 4]);
        assert.deepEqual(samples.map(row => row.position).sort(), [1, 2, 3, 4]);
        for (const row of samples) {
            assert.deepEqual([row.pattern, row.scheduling, row.writers, row.readers, row.batches, row.batch_size, row.reads],
                [pattern, scheduling, writers, readers, rounds, size, reads]);
            assert.equal(row.returned_rows, returned);
            assert.ok(row.elapsed_ns > 0);
            assert.ok(row.krylite_inside_sync <= row.overlap && row.overlap <= readCount);
            if (pattern === 'Fixed') assert.ok(row.overlap > 0);
            if (engine === 'krylite' && scheduling === 'Serial') assert.equal(row.krylite_groups, writers * rounds);
            for (const role of ['write', 'read']) {
                assert.ok(row[`${role}_p50_us`] <= row[`${role}_p95_us`]);
                assert.ok(row[`${role}_p95_us`] <= row[`${role}_p99_us`]);
            }
        }
        const rate = count => Math.round(median(samples.map(row => count * 1e9 / row.elapsed_ns)));
        const rates = samples.map(row => (writeCount || readCount) * 1e9 / row.elapsed_ns);
        const metric = key => median(samples.map(row => row[key]));
        const includingCheckpoint = median(samples.map(row => writeCount * 1e9 / (row.elapsed_ns + row.checkpoint_ns)));
        console.log(engine, rate(writeCount), rate(readCount), 'range', Math.round(Math.min(...rates)), Math.round(Math.max(...rates)),
            'p99 us', metric('write_p99_us').toFixed(2), metric('read_p99_us').toFixed(2),
            'checkpoint ms', (metric('checkpoint_ns') / 1e6).toFixed(3), 'rows/s with checkpoint', Math.round(includingCheckpoint));
    }
}

if (options.includes('--comparisons-only')) process.exit(0);

const visibility = records('visibility');
assert.equal(visibility.length, 3);
for (const [index, row] of visibility.entries()) {
    assert.equal(row.trial, index + 1);
    assert.deepEqual([row.engine, row.pattern, row.writers, row.readers, row.batches, row.batch_size, row.reads],
        ['krylite', 'Mixed', 200, 200, 120, 8, 24]);
    assert.ok(row.krylite_inside_sync > 0 && row.krylite_inside_sync <= row.overlap && row.overlap <= 576000);
    assert.ok(row.returned_rows >= 144000 && row.returned_rows <= 3600000);
}
console.log('visibility median', Math.round(median(visibility.map(row => 192000 * 1e9 / row.elapsed_ns))),
    'rows/s', median(visibility.map(row => row.krylite_inside_sync)), 'reads inside WAL sync');
if (options.includes('--with-visibility')) process.exit(0);

const validation = records('native-validation');
assert.equal(validation.length, 112);
for (const [index, version] of ['before', 'after', 'after', 'before'].entries()) {
    const run = validation.filter(row => row.run === index + 1);
    assert.equal(run.length, 28);
    assert.ok(run.every(row => row.version === version && row.ns_per_commit > 0));
    for (const [change, points, transactions] of [['one', 8, 4096], ['one', 64, 1024], ['one', 16384, 64], ['interleaved', 16384, 64]]) {
        const samples = run.filter(row => row.change === change && row.points === points && row.transactions === transactions);
        assert.deepEqual(samples.map(row => row.trial), [1, 2, 3, 4, 5, 6, 7]);
    }
}
for (const version of ['before', 'after']) {
    for (const [change, points] of [['one', 8], ['one', 64], ['one', 16384], ['interleaved', 16384]]) {
        const samples = validation.filter(row => row.version === version && row.change === change && row.points === points);
        console.log(version, change, points, (median(samples.map(row => row.ns_per_commit)) / 1e3).toFixed(4), 'µs per commit');
    }
    const samples = [1, 2].flatMap(pass => records(`native-${version}-${pass}`));
    assert.equal(samples.length, 14);
    for (const key of ['prepare_ns', 'commit_ns', 'replay_ns', 'point_ns', 'count_ns']) {
        assert.ok(samples.every(row => row[key] > 0));
        console.log(version, key, median(samples.map(row => row[key])) / 1e6, 'ms');
    }
}
