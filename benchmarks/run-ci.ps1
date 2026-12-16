param(
    [Parameter(Mandatory)][ValidateSet('turso', 'turso-preview', 'steady')][string]$Suite,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateRange(1, 600)][int]$Seconds = 30
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$output = (New-Item -ItemType Directory -Force -Path $OutputDirectory).FullName
$work = Join-Path ([IO.Path]::GetTempPath()) ('krylite-ci-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$feature = if ($Suite -eq 'steady') { 'turso-preview' } else { $Suite }

function Test-ExitCode([string]$operation, [int]$code) {
    if ($code -ne 0) { throw "$operation exited with code $code" }
}

function Invoke-Capped([string]$exe, [string]$arguments, [long]$limit, [int]$timeout) {
    $code = [BenchmarkCap]::Run($exe, $arguments, $limit, $timeout)
    Test-ExitCode $arguments $code
}

try {
    "suite=$Suite"
    "cpu=$((Get-CimInstance Win32_Processor | Select-Object -First 1).Name.Trim())"
    "windows=$([Environment]::OSVersion.Version)"
    "runner_image=$env:ImageOS/$env:ImageVersion"
    & rustc --version
    Test-ExitCode 'rustc' $LASTEXITCODE
    & cargo build --release --locked --manifest-path $manifest --features $feature
    Test-ExitCode 'benchmark build' $LASTEXITCODE
    $target = (& cargo metadata --locked --no-deps --format-version 1 --manifest-path $manifest | ConvertFrom-Json).target_directory
    Test-ExitCode 'cargo metadata' $LASTEXITCODE
    $exe = (Resolve-Path (Join-Path $target 'release\krylite-benchmark.exe')).Path
    if ($Suite -eq 'steady') {
        Add-Type -Path (Join-Path $PSScriptRoot 'steady-memory.cs')
        $build = & cargo test --release --locked --manifest-path $manifest --features $feature --no-run --message-format=json
        Test-ExitCode 'recovery build' $LASTEXITCODE
        $testExe = $build | ConvertFrom-Json | Where-Object {
            $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'krylite-benchmark' -and $_.profile.test -and $_.executable
        } | Select-Object -ExpandProperty executable
        if (@($testExe).Count -ne 1) { throw 'Expected one benchmark test executable' }
        $testExe = (Resolve-Path $testExe).Path
        $image = Join-Path $work 'image.db'
        "phase=image"
        Invoke-Capped $exe ('steady image "{0}"' -f $image) 64MB 120000
        Remove-Item -LiteralPath $image

        $seed = Join-Path $work 'seed.db'
        "phase=seed"
        Invoke-Capped $exe ('steady seed "{0}"' -f $seed) 64MB 120000
        "phase=steady"
        $trial = 0
        foreach ($backend in 'krylite-file', 'sqlite', 'turso', 'sqlite', 'turso', 'krylite-file', 'turso', 'krylite-file', 'sqlite') {
            $trial++
            $copy = Join-Path $work "trial-$trial.db"
            Copy-Item -LiteralPath $seed -Destination $copy
            "trial=$trial,backend=$backend"
            Invoke-Capped $exe ('steady {0} "{1}" {2}' -f $backend, $copy, $Seconds) 192MB (($Seconds + 90) * 1000)
            Remove-Item -LiteralPath $copy
        }
        "phase=recovery"
        Invoke-Capped $testExe '--exact steady::recovery::recovers_before_and_after_commit_with_matched_wal_settings --nocapture' 192MB 120000
    } else {
        & cargo test --release --locked --manifest-path $manifest --features $feature
        Test-ExitCode 'benchmark tests' $LASTEXITCODE
        $env:KRYLITE_BENCH_DIR = $work
        $env:KRYLITE_WARMUPS = '1'
        $env:KRYLITE_TRIALS = '4'
        $cases = @(
            @{ Name = 'fixed-serial'; Scheduling = 'serial'; Workload = @('fixed','all','8','8','12','8','24') },
            @{ Name = 'fixed-adaptive'; Scheduling = 'adaptive'; Workload = @('fixed','all','8','8','12','8','24') },
            @{ Name = 'writes'; Scheduling = 'adaptive'; Workload = @('all','8','0','96','8','0') },
            @{ Name = 'reads'; Scheduling = 'adaptive'; Workload = @('all','0','8','0','1','4096') },
            @{ Name = 'visibility'; Scheduling = 'adaptive'; Workload = @('mixed','krylite','32','32','24','8','24') }
        )
        if ($Suite -eq 'turso-preview') { $cases = $cases | Where-Object { $_.Name -ne 'visibility' } }
        foreach ($case in $cases) {
            $env:KRYLITE_SCHEDULING = $case.Scheduling
            $env:KRYLITE_RESULTS = Join-Path $output ($case.Name + '.csv')
            $workload = $case.Workload
            & $exe @workload
            Test-ExitCode $case.Name $LASTEXITCODE
        }
        if ($Suite -eq 'turso-preview') {
            & $exe read-compute-write all all 256 |
                Set-Content -Encoding ascii (Join-Path $output 'read-compute-write.csv')
            Test-ExitCode 'read-compute-write' $LASTEXITCODE
        }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
