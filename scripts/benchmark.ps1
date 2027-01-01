param(
    [Parameter(Mandatory=$true)][string]$BinaryPath,
    [Parameter(Mandatory=$true)][string]$RepoRoot,
    [Parameter(Mandatory=$true)][string]$OutJsonPath,
    [ValidateRange(1, 10000)][int]$Runs = 30
)

$ErrorActionPreference = 'Stop'
$env:SYMPATCH_DISABLE_STATS = '1'
$env:SYMPATCH_DISABLE_HISTORY = '1'
$OutputEncoding = [Text.UTF8Encoding]::new($false)

function Compute-Stats([double[]]$samples) {
    $sorted = @($samples | Sort-Object)
    $n = $sorted.Count
    $sum = 0.0
    foreach ($v in $sorted) { $sum += $v }
    $mean = $sum / $n
    $sq = 0.0
    foreach ($v in $sorted) { $sq += ($v - $mean) * ($v - $mean) }
    $stddev = [math]::Sqrt($sq / $n)
    function Pct([double]$p) {
        $idx = [math]::Ceiling(($p / 100.0) * $n) - 1
        if ($idx -lt 0) { $idx = 0 }
        if ($idx -ge $n) { $idx = $n - 1 }
        return [math]::Round($sorted[$idx], 3)
    }
    return [ordered]@{
        n = $n
        min_ms = [math]::Round($sorted[0], 3)
        p50_ms = Pct 50
        p90_ms = Pct 90
        p95_ms = Pct 95
        p99_ms = Pct 99
        max_ms = [math]::Round($sorted[$n - 1], 3)
        mean_ms = [math]::Round($mean, 3)
        stddev_ms = [math]::Round($stddev, 3)
    }
}

function Bench-Cli([string]$name, [scriptblock]$fn, [int]$count) {
    for ($w = 0; $w -lt 3; $w++) { & $fn | Out-Null; if ($LASTEXITCODE -ne 0) { throw "CLI failed for $name" } }
    $samples = New-Object System.Collections.Generic.List[double]
    for ($i = 0; $i -lt $count; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $fn | Out-Null; if ($LASTEXITCODE -ne 0) { throw "CLI failed for $name" }
        $sw.Stop()
        $samples.Add($sw.Elapsed.TotalMilliseconds)
    }
    return Compute-Stats $samples.ToArray()
}

$RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path
$binItem = Get-Item -LiteralPath $BinaryPath
$BinaryPath = $binItem.FullName
$OutJsonPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutJsonPath)
Set-Location -LiteralPath $RepoRoot
$version = (& $BinaryPath --version | Out-String).Trim()
$commit = (git rev-parse HEAD | Out-String).Trim()

$hookArgs = @{Path=(Join-Path $RepoRoot 'src\hash.rs'); Target='    let digest = blake3::hash(content.as_bytes());'; Replacement='    let digest = ;'}
$hookCall = @{toolCall=@{name='edit_file';args=$hookArgs}}
$probe = ($hookCall | ConvertTo-Json -Depth 5 -Compress) | & $BinaryPath hook pre-tool-use | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $probe.decision -ne 'deny') { throw 'Hook probe failed to catch a syntax error' }
$hookArgs.Replacement = '    let digest = blake3::hash(content.as_bytes()); // benchmark'
$hookPayload = $hookCall | ConvertTo-Json -Depth 5 -Compress
$probe = $hookPayload | & $BinaryPath hook pre-tool-use | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $probe.decision -ne 'allow') { throw 'Hook probe blocked a valid edit' }

# 1. Cold CLI benchmarks (include OS process spawn)
$cli = [ordered]@{
    cold_version = Bench-Cli 'cold_version' { & $BinaryPath --version } $Runs
    hook_edit_hash_rs = Bench-Cli 'hook_edit' { $hookPayload | & $BinaryPath hook pre-tool-use } $Runs
    outline_patch_rs = Bench-Cli 'outline_patch_rs' { & $BinaryPath outline 'src\patch.rs' --json } $Runs
    read_symbol_patch_rs = Bench-Cli 'read_symbol' { & $BinaryPath read 'src\patch.rs' do_ensure_import --json } $Runs
    patch_replace_body_dry = Bench-Cli 'patch_dry' { & $BinaryPath patch 'src\hash.rs' --op replace-body --symbol file_hash --content 'blake3::hash(content.as_bytes()).to_hex()[..16].to_string()' --dry-run --json } $Runs
    patch_ensure_import_dry = Bench-Cli 'ensure_import_dry' { & $BinaryPath patch 'src\hash.rs' --op ensure-import --content 'use std::sync::Arc;' --dry-run --json } $Runs
    refs_src = Bench-Cli 'refs_src' { & $BinaryPath refs 'src' 'strip_utf8_bom' --json } $Runs
    rename_project_dry = Bench-Cli 'rename_project_dry' { & $BinaryPath rename-project 'src' 'strip_utf8_bom' 'strip_bom_v2' --dry-run --json } $Runs
}

# Time the real hooks with persistence enabled. PowerShell stands in for the
# host, alternating a valid change and its inverse on a disposable copy.
$targetDir = [IO.Path]::GetFullPath((Join-Path $RepoRoot 'target'))
$scratch = Join-Path $targetDir ('benchmark-' + [guid]::NewGuid().ToString('N'))
$null = [IO.Directory]::CreateDirectory($scratch)
$env:SYMPATCH_HISTORY_DIR = Join-Path $scratch 'history'
$env:SYMPATCH_STATS_PATH = Join-Path $scratch 'stats.json'
$env:SYMPATCH_DISABLE_HISTORY = '0'
$env:SYMPATCH_DISABLE_STATS = '0'
try {
    $file = Join-Path $scratch 'hash.rs'
    $source = [IO.File]::ReadAllText($hookArgs.Path)
    $modified = $source.Replace($hookArgs.Target, $hookArgs.Replacement)
    if ($source -ceq $modified) { throw 'Missing native edit target' }
    [IO.File]::WriteAllText($file, $source)
    $samples = [Collections.Generic.List[double]]::new()
    for ($i = 0; $i -lt $Runs + 3; $i++) {
        $forward = $i % 2 -eq 0
        $argsMap = @{Path=$file; Target=$hookArgs.Target; Replacement=$hookArgs.Replacement}
        if (!$forward) { $argsMap.Target, $argsMap.Replacement = $argsMap.Replacement, $argsMap.Target }
        $body = if ($forward) { $modified } else { $source }
        $call = @{conversationId='benchmark'; cwd=$scratch; toolCall=@{id="edit-$i"; name='edit_file'; args=$argsMap}}
        $payload = $call | ConvertTo-Json -Depth 5 -Compress
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $before = $payload | & $BinaryPath hook pre-tool-use | ConvertFrom-Json
        if ($LASTEXITCODE -or $before.decision -ne 'allow' -or $before.overwrite) { throw 'Unexpected edit decision' }
        [IO.File]::WriteAllText($file, $body)
        $after = $payload | & $BinaryPath hook post-tool-use
        $sw.Stop()
        if ($LASTEXITCODE -or $after -ne '{}') { throw 'Unexpected post-hook response' }
        if ($i -ge 3) { $samples.Add($sw.Elapsed.TotalMilliseconds) }
    }
    $logged = Get-Content -LiteralPath $env:SYMPATCH_STATS_PATH -Raw | ConvertFrom-Json
    $undo = & $BinaryPath undo --json | ConvertFrom-Json
    $expected = if ($forward) { $source } else { $modified }
    if ($LASTEXITCODE -or $logged.hook_calls -ne ($Runs + 3) -or $undo.files_restored -ne 1 -or
        [IO.File]::ReadAllText($file) -cne $expected) {
        throw 'Hook statistics or undo verification failed'
    }
    $cli.guarded_edit_with_write = Compute-Stats $samples.ToArray()
} finally {
    $env:SYMPATCH_DISABLE_STATS = '1'
    $env:SYMPATCH_DISABLE_HISTORY = '1'
    if ([IO.Path]::GetDirectoryName((Resolve-Path -LiteralPath $scratch).Path) -eq $targetDir) {
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}

# 2. Warm persistent MCP stdio benchmarks + Idle & Peak RSS
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $BinaryPath
$psi.Arguments = 'mcp'
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.EnvironmentVariables['SYMPATCH_DISABLE_STATS'] = '1'
$psi.EnvironmentVariables['SYMPATCH_DISABLE_HISTORY'] = '1'
$proc = [System.Diagnostics.Process]::Start($psi)

function Send-Mcp([string]$reqJson) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $proc.StandardInput.WriteLine($reqJson)
    $proc.StandardInput.Flush()
    $resp = $proc.StandardOutput.ReadLine()
    $sw.Stop()
    if (-not $resp) { throw "MCP EOF" }
    $reply = $resp | ConvertFrom-Json
    if ($reply.error -or $null -eq $reply.result -or $reply.result.isError -or $reply.id -ne ($reqJson | ConvertFrom-Json).id) { throw "MCP request failed $resp" }
    return $sw.Elapsed.TotalMilliseconds
}

# Initialize MCP session
$null = Send-Mcp '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}'
$proc.Refresh()
$idleRssBytes = $proc.WorkingSet64

$patchAbs = (Join-Path $RepoRoot 'src\patch.rs').Replace('\','\\')
$hashAbs = (Join-Path $RepoRoot 'src\hash.rs').Replace('\','\\')
$srcAbs = (Join-Path $RepoRoot 'src').Replace('\','\\')

function Bench-Mcp([string]$reqTemplate, [int]$count) {
    for ($w = 0; $w -lt 5; $w++) {
        $null = Send-Mcp ($reqTemplate.Replace('__ID__', [string]($w + 10)))
    }
    $samples = New-Object System.Collections.Generic.List[double]
    for ($i = 0; $i -lt $count; $i++) {
        $ms = Send-Mcp ($reqTemplate.Replace('__ID__', [string]($i + 1000)))
        $samples.Add($ms)
    }
    return Compute-Stats $samples.ToArray()
}

$warmMcp = [ordered]@{
    ping = Bench-Mcp '{"jsonrpc":"2.0","id":__ID__,"method":"ping","params":{}}' $Runs
    outline_patch_rs = Bench-Mcp ('{"jsonrpc":"2.0","id":__ID__,"method":"tools/call","params":{"name":"sympatch_outline","arguments":{"path":"' + $patchAbs + '"}}}') $Runs
    read_symbol_patch_rs = Bench-Mcp ('{"jsonrpc":"2.0","id":__ID__,"method":"tools/call","params":{"name":"sympatch_read","arguments":{"path":"' + $patchAbs + '","symbols":["do_ensure_import"]}}}') $Runs
    patch_dry_hash_rs = Bench-Mcp ('{"jsonrpc":"2.0","id":__ID__,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":"' + $hashAbs + '","dry_run":true,"ops":[{"op":"replace_body","symbol":"file_hash","content":"blake3::hash(content.as_bytes()).to_hex()[..16].to_string()"}]}}}') $Runs
    refs_src = Bench-Mcp ('{"jsonrpc":"2.0","id":__ID__,"method":"tools/call","params":{"name":"sympatch_refs","arguments":{"path":"' + $srcAbs + '","identifier":"strip_utf8_bom"}}}') $Runs
}

$proc.Refresh()
$peakRssBytes = $proc.PeakWorkingSet64
$postRssBytes = $proc.WorkingSet64
$proc.StandardInput.Close()
if (!$proc.WaitForExit(5000) -or $proc.ExitCode -ne 0) { throw 'MCP did not exit cleanly' }

# 3. Count raw stdout bytes before PowerShell can convert encoding or line endings.
function Measure-OutputBytes([string]$arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new($BinaryPath, $arguments)
    $info.WorkingDirectory = $RepoRoot
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $child = [Diagnostics.Process]::Start($info)
    $output = [IO.MemoryStream]::new()
    $child.StandardOutput.BaseStream.CopyTo($output)
    $child.WaitForExit()
    if ($child.ExitCode -ne 0 -or !$output.Length) { throw "Failed to measure $arguments" }
    return $output.Length
}
$context = @()
foreach ($spec in @(
    @{ Path='src\patch.rs'; Sym='do_ensure_import' },
    @{ Path='src\hook.rs'; Sym='evaluate_edit_file' },
    @{ Path='src\lang\code.rs'; Sym='collect_python' },
    @{ Path='src\merge.rs'; Sym='patch_file' }
)) {
    $rawB = (Get-Item $spec.Path).Length
    $oB = Measure-OutputBytes "outline $($spec.Path)"
    $rB = Measure-OutputBytes "read $($spec.Path) $($spec.Sym)"
    $tot = $oB + $rB
    $context += [ordered]@{
        file = $spec.Path
        symbol = $spec.Sym
        full_file_bytes = $rawB
        outline_bytes = $oB
        read_symbol_bytes = $rB
        combined_bytes = $tot
        byte_reduction_pct = [math]::Round((1.0 - ($tot / $rawB)) * 100.0, 2)
    }
}

$report = [ordered]@{
    captured_at_utc = (Get-Date).ToUniversalTime().ToString('o')
    version = $version
    commit = $commit
    binary_sha256 = (Get-FileHash -LiteralPath $BinaryPath -Algorithm SHA256).Hash
    powershell = $PSVersionTable.PSVersion.ToString()
    rustc = (rustc --version | Out-String).Trim()
    os = [Environment]::OSVersion.VersionString
    cpu = $env:PROCESSOR_IDENTIFIER
    logical_cores = [Environment]::ProcessorCount
    binary_bytes = $binItem.Length
    binary_mb = [math]::Round($binItem.Length / 1MB, 3)
    mcp_memory = [ordered]@{
        idle_rss_bytes = $idleRssBytes
        idle_rss_mb = [math]::Round($idleRssBytes / 1MB, 3)
        post_bench_rss_bytes = $postRssBytes
        post_bench_rss_mb = [math]::Round($postRssBytes / 1MB, 3)
        peak_rss_bytes = $peakRssBytes
        peak_rss_mb = [math]::Round($peakRssBytes / 1MB, 3)
    }
    cli_cold_ms = $cli
    mcp_warm_ms = $warmMcp
    context_bytes = $context
    context_tokens_note = "Raw CLI stdout in UTF-8 bytes. Token counts were not measured."
}

$jsonOut = $report | ConvertTo-Json -Depth 6
[System.IO.File]::WriteAllText($OutJsonPath, $jsonOut)
Write-Output $jsonOut
