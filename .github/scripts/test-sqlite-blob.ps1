$ErrorActionPreference = 'Stop'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3 -ErrorAction Stop).Source
$env:KRYLITE_SQLITE_BLOB_PYTHON = (Get-Command python -ErrorAction Stop).Source
$env:KRYLITE_SQLITE_BLOB_BYTES = (192MB).ToString()
Add-Type -Path (Join-Path $root 'benchmarks\steady-memory.cs')

$build = & cargo test --offline --locked --release --manifest-path (Join-Path $root 'Cargo.toml') `
    --test sqlite_blob_write --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { throw 'SQLite BLOB test build failed' }
$executables = @($build | ConvertFrom-Json | Where-Object {
    $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'sqlite_blob_write' -and
    $_.profile.test -and $_.executable
} | Select-Object -ExpandProperty executable)
if ($executables.Count -ne 1) { throw 'Expected one SQLite BLOB test executable' }

$scratch = Join-Path ([IO.Path]::GetTempPath()) ('krylite-blob-cap-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $scratch | Out-Null
$env:KRYLITE_SQLITE_BLOB_FIXTURE = $scratch
$testArguments = @('--ignored', '--exact', 'sqlite_blob_cap_worker', '--nocapture')
try {
    $env:KRYLITE_SQLITE_BLOB_PHASE = 'seed'
    & $executables[0] @testArguments
    if ($LASTEXITCODE -ne 0) { throw 'Independent SQLite fixture creation failed' }

    $env:KRYLITE_SQLITE_BLOB_PHASE = 'update'
    $exitCode = [BenchmarkCap]::Run($executables[0], ($testArguments -join ' '), 64MB, 240000)
    if ($exitCode -ne 0) { throw "Memory-capped Krylite BLOB write exited with code $exitCode" }

    $env:KRYLITE_SQLITE_BLOB_PHASE = 'verify'
    & $executables[0] @testArguments
    if ($LASTEXITCODE -ne 0) { throw 'Independent SQLite verification failed' }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
