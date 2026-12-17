# Native engine bridge

The bridge exposes Krylite’s native database through a shared library and a C ABI. The native engine keeps its tables in memory. File-backed connections recover and persist those tables through Krylite’s WAL and checkpoint format. Use the [SQLite file interfaces](sqlite.md) to exchange data with a SQLite driver.

## Build and link

From the repository root, use Rust 1.89 or later and the host platform’s linker.

```sh
cargo build --release --locked --manifest-path bridge/Cargo.toml
```

| Host | Shared library in `bridge/target/release` | C and C++ link input |
| :--- | :--- | :--- |
| Windows MSVC | `krylite_bridge.dll` | `krylite_bridge.dll.lib` |
| Linux | `libkrylite_bridge.so` | `-lkrylite_bridge` |
| macOS | `libkrylite_bridge.dylib` | `-lkrylite_bridge` |

Include [krylite.h](../bridge/include/krylite.h) from `bridge/include` and make the shared library available to the loader. The library and client must target the same architecture. Compare `krylite_abi_version()` with `KRYLITE_ABI_VERSION` before using the interface. For C and C++ call sequences, see the [ABI regression](../bridge/tests/native.c).

The `bridge` crate builds the host library with `std` and enables the core’s `native-file` feature. The default Rust core uses `no_std + alloc` with zero third-party dependencies. Build the host library from this source tree.

## Transactions and storage

Pass a dedicated database directory as UTF-8 to `krylite_open`. Krylite keeps the log, checkpoint, staging file and checkpoint lock in that directory. The adapter takes exclusive, nonblocking file locks for the lifetime of the connection. A competing opener receives `KRYLITE_BUSY`. Keep the directory and its contents in place while open. Database entries must be regular files. The adapter rejects unexpected directories and symbolic links at database file paths before opening them. Use a local filesystem that supports the host’s locking and rename semantics. The in-memory entry point, `krylite_open_memory`, creates a separate volatile database each time.

`krylite_prepare` parses one supported statement. A statement can be reused across executions and connections. Bind the exact number of positional values returned by `krylite_parameter_count`. The five value kinds are NULL, signed 64-bit integer, double, UTF-8 text and binary data. Empty text and BLOB values retain their own kinds even when their data pointer is NULL. Byte spans preserve embedded zero bytes.

Without an explicit transaction, each successful modifying statement commits during `krylite_execute`. `krylite_begin` starts one transaction per connection and makes staged writes visible to later queries on that connection. `krylite_commit` consumes the transaction and returns its commit sequence on success. `krylite_rollback` discards it. Closing a connection with an active transaction also discards it. Checkpointing requires an idle connection and is explicit. The WAL can grow between checkpoints. The bridge uses the core's default limit of 256 KiB of encoded WAL payload per transaction. Large imports can commit in batches.

Completed file commits synchronize the WAL. Checkpoint publication replaces the checkpoint in the same directory. The Unix adapter syncs the containing directory before the engine resets the WAL. Provision the database directory on durable storage before relying on recovery across a hardware power loss. Process-exit recovery and hardware power loss require different verification. In particular, the Windows adapter does not explicitly sync directory metadata during replacement. [Storage contract](storage.md)

## Status, ownership and threading

- The low 32 bits of each status hold the error code. The high 32 bits carry a SQL byte offset on `KRYLITE_SYNTAX` or an OS or adapter code for `KRYLITE_STORAGE` and `KRYLITE_INDETERMINATE`. On failure, valid scalar output objects are cleared. Failed commits end the transaction.
- An indeterminate commit may have reached storage. Close, reopen and reconcile the intended change before retrying. A failed storage checkpoint or a panic during a connection operation may also require reopening the connection.
- Valid pointers must address initialized input or writable output memory for the entire call. Output memory must not overlap input or other memory accessed by the call. Import code can append a terminator for its own use, but the ABI reads the exact span length.
- Connection operations serialize per handle. Coordinate an entire explicit transaction at the application level if multiple threads share the handle. Close releases the file locks after it acquires the connection state. Prepared statements and results have independent lifetimes and their own release calls. After forking a process, use the library in the child only after exec.
- Results materialize all projected rows. Keep projections and result sizes bounded for large datasets. `krylite_result_row` fills one caller-provided row array with a single ABI call. On success the array contains as many values as there are projected columns. Text, BLOB and column-name spans point into the owning result. Copy any bytes you intend to keep after release and synchronize release with all readers. Row and column indices are zero-based.

## Go

The [Go module](../bridge/go/go.mod) uses cgo and exposes `Open`, `OpenMemory`, `Conn.Execute`, `Conn.Begin` and typed values. An active transaction owns the connection until `Tx.Commit` or `Tx.Rollback`. Results are copied into Go memory. Status failures can be inspected with `errors.As` and `*krylite.Error`.

Use Go 1.20 or later and a C toolchain. With the library built, run these commands from the repository root on Linux or macOS.

```sh
lib="$PWD/bridge/target/release"
cd bridge/go
CGO_ENABLED=1 CGO_LDFLAGS="-L \"$lib\" \"-Wl,-rpath,$lib\"" go test ./...
```

On Windows x64, use Clang and LLD with an installed Windows SDK and the MSVC import library.

```powershell
$lib = (Resolve-Path bridge\target\release).Path
$env:CGO_ENABLED = '1'
$env:CC = 'clang -fuse-ld=lld'
$env:CGO_LDFLAGS = '"' + (Join-Path $lib 'krylite_bridge.dll.lib') + '"'
$env:Path = "$lib;$env:Path"
Set-Location bridge\go
go test ./...
```

From a Go project next to a Krylite checkout, add the module locally, then import `github.com/blueokanna/Krylite/bridge/go`. Set the same cgo link flags when building the application.

```sh
go mod edit -require=github.com/blueokanna/Krylite/bridge/go@v0.0.0 \
  -replace=github.com/blueokanna/Krylite/bridge/go=../Krylite/bridge/go
```

## Swift

Add `bridge/include` to the Clang module search path and link the host library. The module map exposes the C types and functions through `import KryliteNative`. The [Swift regression](../bridge/tests/native.swift) exercises bound binary data and reads a complete result row. On macOS, build and run it from the repository root.

```sh
swiftc -I bridge/include bridge/tests/native.swift -L bridge/target/release \
  -lkrylite_bridge -Xlinker -rpath -Xlinker "$PWD/bridge/target/release" \
  -o bridge/target/release/native-swift
bridge/target/release/native-swift
```

## Python

Place `bridge/python` on the module search path and set `KRYLITE_BRIDGE_LIBRARY` to the absolute library path. The client uses `ctypes` from the Python standard library. `execute` copies result rows before releasing the native result and `KryliteError` exposes the status code and detail.

```python
import os
from krylite import connect

with connect(os.environ["KRYLITE_BRIDGE_LIBRARY"], "./krylite-data") as db:
    with db.transaction():
        db.execute("CREATE TABLE IF NOT EXISTS readings (id INTEGER PRIMARY KEY, value REAL)")
        db.execute("INSERT INTO readings(value) VALUES (?)", (18.5,))
    rows = db.execute("SELECT id, value FROM readings ORDER BY id").rows
    db.checkpoint()
```

Set `KRYLITE_BRIDGE_LIBRARY` to the built library and run `python -B -m unittest discover -s bridge/python -v` from the repository root. The tests cover typed values, rollback, checkpoints, reopening persisted state and competing processes.
