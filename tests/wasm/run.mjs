import { readFile } from "node:fs/promises";

const modulePath = process.argv[2] ?? new URL(
  "./target/wasm32-unknown-unknown/release/krylite_wasm_test.wasm",
  import.meta.url,
);
const { instance } = await WebAssembly.instantiate(await readFile(modulePath));
const result = instance.exports.krylite_wasm_test();
if (result !== 0) {
  throw new Error(`Krylite WebAssembly integration test failed (${result})`);
}
console.log("Krylite WebAssembly integration test passed");
