import { readFile } from 'node:fs/promises';

const artifact = process.argv[2] ?? new URL(
  './target/wasm32-unknown-unknown/release/krylite_wasm_connect.wasm', import.meta.url,
);
const module = await WebAssembly.compile(await readFile(artifact));
if (WebAssembly.Module.imports(module).length !== 0) {
  throw new Error('Expected a self-contained WebAssembly module');
}
const instance = await WebAssembly.instantiate(module);
const value = instance.exports.run_transaction();
if (value !== 42) throw new Error(`Expected 42, received ${value}`);
console.log(`wasm = ${value}`);
