param(
    [Parameter(Mandatory=$true)][string]$BinaryPath,
    [Parameter(Mandatory=$true)][string]$RepoRoot,
    [Parameter(Mandatory=$true)][string]$OutJsonPath,
    [int]$Runs = 30
)

$ErrorActionPreference = 'Stop'
$env:SYMPATCH_DISABLE_STATS = '1'
$env:SYMPATCH_DISABLE_HISTORY = '1'

function Compute-Stats([double[]]$samples) {
    $sorted = $samples | Sort-Object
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
    for ($w = 0; $w -lt 3; $w++) { & $fn | Out-Null }
    $samples = New-Object System.Collections.Generic.List[double]
    for ($i = 0; $i -lt $count; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $fn | Out-Null
        $sw.Stop()
        $samples.Add($sw.Elapsed.TotalMilliseconds)
    }
    return Compute-Stats $samples.ToArray()
}

Set-Location $RepoRoot
$binItem = Get-Item $BinaryPath
$version = (& $BinaryPath --version | Out-String).Trim()
$commit = (git rev-parse HEAD | Out-String).Trim()

$hookPayload = '{"toolCall":{"name":"edit_file","args":{"Path":"' + ($RepoRoot.Replace('\','\\')) + '\\src\\hash.rs","Target":"    blake3::hash(content.as_bytes()).to_hex()[..16].to_string()","Replacement":"    blake3::hash(content.as_bytes()).to_hex()[..16].to_string()"}}}'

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
$proc.WaitForExit(5000) | Out-Null

# 3. Context byte savings (exact UTF-8 bytes)
$context = @()
foreach ($spec in @(
    @{ Path='src\patch.rs'; Sym='do_ensure_import' },
    @{ Path='src\hook.rs'; Sym='evaluate_edit_file' },
    @{ Path='src\lang\code.rs'; Sym='collect_python' },
    @{ Path='src\merge.rs'; Sym='patch_file' }
)) {
    $rawB = (Get-Item $spec.Path).Length
    $oTxt = (& $BinaryPath outline $spec.Path | Out-String)
    $rTxt = (& $BinaryPath read $spec.Path $spec.Sym | Out-String)
    $oB = [System.Text.Encoding]::UTF8.GetByteCount($oTxt)
    $rB = [System.Text.Encoding]::UTF8.GetByteCount($rTxt)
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
    rustc = (rustc --version | Out-String).Trim()
    os = (Get-CimInstance Win32_OperatingSystem | ForEach-Object { "$($_.Caption) ($($_.Version))" })
    cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)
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
    context_tokens_note = "NOT MEASURED with model-specific tokenizer (tiktoken not installed); byte metrics reported separately."
}

$jsonOut = $report | ConvertTo-Json -Depth 6
[System.IO.File]::WriteAllText($OutJsonPath, $jsonOut)
Write-Output $jsonOut
