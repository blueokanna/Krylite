import { readFile } from "node:fs/promises";

const modulePath = process.argv[2] ?? new URL(
  "./target/wasm32-unknown-unknown/release/krylite_wasm_test.wasm",
  import.meta.url,
);
const module = await WebAssembly.compile(await readFile(modulePath));
const imports = WebAssembly.Module.imports(module);
if (imports.length !== 0) {
  throw new Error(`Unexpected WebAssembly imports ${JSON.stringify(imports)}`);
}
const instance = await WebAssembly.instantiate(module);
const result = instance.exports.krylite_wasm_test();
if (result !== 0) {
  throw new Error(`Krylite WebAssembly integration test failed (${result})`);
}
console.log("Krylite WebAssembly integration test passed");
