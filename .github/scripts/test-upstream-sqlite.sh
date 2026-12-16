#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
repo_root=$PWD

# Canonical source archive from https://www.sqlite.org/download.html.
archive=sqlite-src-3550000.zip
archive_url="https://www.sqlite.org/2026/$archive"
archive_sha3=1f452f4ec87773effe57e6cb21a437383b90837d4ad68873de3cecca3c193f0f
# sqlite3.c SHA3-256 from https://www.sqlite.org/releaselog/3_55_0.html.
amalgamation_sha3=0ec0baba5c3f7d2a1b50193495f90d4336bf218d7d10ee29af0c7dedf16d3156

cargo metadata --locked --format-version 1 --features sqlite-file | python3 -c '
import hashlib
import json
from pathlib import Path
import sys

metadata = json.load(sys.stdin)
packages = [p for p in metadata["packages"] if p["name"] == "libsqlite3-sys"]
if len(packages) != 1:
    sys.exit("Expected exactly one libsqlite3-sys in the locked sqlite-file graph")
package = packages[0]
node = next(n for n in metadata["resolve"]["nodes"] if n["id"] == package["id"])
if "bundled" not in node["features"]:
    sys.exit("Expected the bundled libsqlite3-sys feature in the sqlite-file graph")
version = package["version"]
source = Path(package["manifest_path"]).parent / "sqlite3" / "sqlite3.c"
actual = hashlib.sha3_256(source.read_bytes()).hexdigest()
print(f"libsqlite3-sys {version} bundled sqlite3.c SHA3-256: {actual}")
if actual != sys.argv[1]:
    sys.exit(f"Bundled SQLite differs from the pinned release (expected {sys.argv[1]})")
' "$amalgamation_sha3"

mkdir -p target/upstream-sqlite
run_dir="$PWD/target/upstream-sqlite/run-$(date -u +%Y%m%dT%H%M%SZ)-$$"
mkdir "$run_dir"
cd "$run_dir"

printf 'Downloading %s\n' "$archive_url"
curl --fail --location --silent --show-error --proto '=https' --proto-redir '=https' \
    --retry 3 --connect-timeout 15 --max-time 300 --output "$archive" "$archive_url"
python3 - "$archive" "$archive_sha3" <<'PY'
import hashlib
from pathlib import Path
import sys

archive, expected = sys.argv[1:]
actual = hashlib.sha3_256(Path(archive).read_bytes()).hexdigest()
print(f"{archive} SHA3-256: {actual}")
if actual != expected:
    sys.exit(f"Official SQLite archive checksum mismatch (expected {expected})")
PY

unzip -q "$archive"
source_dir="$PWD/${archive%.zip}"
source_version=$(cat "$source_dir/VERSION")
source_checkin=$(cat "$source_dir/manifest.uuid")
printf 'SQLite %s, source check-in %s\n' "$source_version" "$source_checkin"
mkdir build
cd build

printf '\n=== Upstream SQLite development suite ===\n'
"$source_dir/configure"
make test

(
    printf '\n=== Krylite interoperability with upstream SQLite CLI ===\n'
    make sqlite3
    sqlite_cli="$PWD/sqlite3"
    cli_version=$("$sqlite_cli" --version)
    printf 'SQLite CLI: %s\n' "$cli_version"
    if [[ "$cli_version" != "$source_version "* || "$cli_version" != *" $source_checkin "* ]]; then
        printf 'SQLite CLI version or check-in differs from the pinned source\n' >&2
        exit 1
    fi

    cd "$repo_root"
    CARGO_TARGET_DIR="$run_dir/cargo-target" KRYLITE_SQLITE3="$sqlite_cli" \
        cargo test --locked --release --features sqlite-file --test sql --test sqlite_format
) 2>&1 | tee "$run_dir/krylite-interop.log"
