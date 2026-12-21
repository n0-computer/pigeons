# Runs the lib test binary repeatedly and dumps all thread stacks when a run hangs.
$ErrorActionPreference = 'Stop'
$runs = [int]$env:RUNS
$testArgs = @(if ($env:TEST_ARGS) { $env:TEST_ARGS -split ' ' })

# Collected first: stopping the pipeline early would kill cargo.
$messages = cargo test --locked --all-features --lib --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { throw "build failed" }
$exe = $messages | ForEach-Object { $_ | ConvertFrom-Json } |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable -and $_.profile.test } |
    Select-Object -First 1 -ExpandProperty executable
if (-not $exe) { throw "no test binary in cargo output" }
"test binary: $exe"
"test args: $testArgs"

$cdb = 'C:\Program Files (x86)\Windows Kits\10\Debuggers\x64\cdb.exe'
if (-not (Test-Path $cdb)) { "::warning::cdb not found, no stack dumps"; $cdb = $null }

$hangs = 0; $fails = 0; $dumps = 0
for ($i = 1; $i -le $runs; $i++) {
    $out = Join-Path $env:RUNNER_TEMP "run-$i.out"
    $err = Join-Path $env:RUNNER_TEMP "run-$i.err"
    $start = @{ FilePath = $exe; NoNewWindow = $true; PassThru = $true
                RedirectStandardOutput = $out; RedirectStandardError = $err }
    if ($testArgs.Count -gt 0) { $start.ArgumentList = $testArgs }
    $p = Start-Process @start
    $null = $p.Handle
    $watch = [Diagnostics.Stopwatch]::StartNew()
    if ($p.WaitForExit(60000)) {
        $p.WaitForExit()
        "run ${i}: exit $($p.ExitCode) after $([int]$watch.Elapsed.TotalMilliseconds) ms"
        if ($p.ExitCode -ne 0) { $fails++; Get-Content $out -Tail 40 }
        continue
    }
    $hangs++
    "::warning::run $i hung"
    "::group::run $i output"
    Get-Content $out; Get-Content $err
    "::endgroup::"
    if ($cdb -and $dumps -lt 2) {
        $dumps++
        $stacks = Join-Path $env:RUNNER_TEMP "run-$i.stacks"
        $sym = "srv*$env:RUNNER_TEMP\sym*https://msdl.microsoft.com/download/symbols"
        $dbg = Start-Process -FilePath $cdb -NoNewWindow -PassThru -RedirectStandardOutput $stacks `
            -ArgumentList @('-pv', '-p', $p.Id, '-y', $sym, '-c', '".reload; ~*k 60; !locks; q"')
        if (-not $dbg.WaitForExit(600000)) { "cdb timed out"; Stop-Process -Id $dbg.Id -Force }
        "::group::run $i stacks"
        Get-Content $stacks
        "::endgroup::"
    }
    Stop-Process -Id $p.Id -Force
}
"RESULT experiment=$env:EXPERIMENT runs=$runs hangs=$hangs fails=$fails"
if ($hangs -gt 0 -or $fails -gt 0) { exit 1 }
