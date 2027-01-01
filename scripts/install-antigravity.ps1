param([string]$PluginDir = (Join-Path $HOME '.gemini\config\plugins\sympatch'))
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$binary = Join-Path $root 'target\release\sympatch.exe'
$templates = Join-Path $root 'integrations\antigravity'
$version = (& $binary --version | Out-String).Trim().Split(' ')[-1]
if ($LASTEXITCODE -ne 0 -or $version -notmatch '^\d+\.\d+\.\d+$') { throw 'Build the release binary first.' }
$hash = (Get-FileHash -LiteralPath $binary).Hash
$exe = "sympatch-$version-$($hash.Substring(0,10)).exe"
$PluginDir = [IO.Path]::GetFullPath($PluginDir)
$command = Join-Path $PluginDir "bin\$exe"
$utf8 = [Text.UTF8Encoding]::new($false)

function Write-PluginFile([string]$RelativePath, [string]$Content) {
    $path = Join-Path $PluginDir $RelativePath
    $tmp = "$path.$PID.tmp"
    [IO.File]::WriteAllText($tmp, $Content, $utf8)
    if ([IO.File]::Exists($path)) {
        [IO.File]::Replace($tmp, $path, "$backup\$RelativePath")
    } else {
        [IO.File]::Move($tmp, $path)
    }
}

$manifest = [pscustomobject]@{name='sympatch'; displayName='SymPatch AST Editor'; version=$version}
$manifestPath = Join-Path $PluginDir 'plugin.json'
if (Test-Path -LiteralPath $manifestPath) {
    $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($manifest.name -ne 'sympatch') { throw 'The destination belongs to another plugin.' }
    $manifest.version = $version
}
$manifest | Add-Member -Force -NotePropertyName description -NotePropertyValue 'SymPatch checks native Antigravity file edits automatically and records confirmed changes for undo. Advanced MCP operations are available on request.'
$backup = Join-Path (Split-Path -Parent (Split-Path -Parent $PluginDir)) "sympatch-backups\$(Get-Date -Format yyyyMMdd-HHmmss)-$PID"
foreach ($dir in @($PluginDir,$backup)) {
    foreach ($part in @('bin','rules','skills\sympatch')) {
        [IO.Directory]::CreateDirectory((Join-Path $dir $part)) | Out-Null
    }
}
if (-not (Test-Path -LiteralPath $command)) { Copy-Item -LiteralPath $binary -Destination $command }
if ((Get-FileHash -LiteralPath $command).Hash -ne $hash) { throw 'Installed binary checksum mismatch.' }
$hooks = (Get-Content -LiteralPath (Join-Path $templates 'hooks.json') -Raw).Replace('sympatch.exe',$exe)
$null = $hooks | ConvertFrom-Json
$mcp = @{mcpServers=@{sympatch=@{command=$command;args=@('mcp')}}}
foreach ($file in @('rules\AGENTS.md','skills\sympatch\SKILL.md','README.md')) {
    $content = Get-Content -LiteralPath (Join-Path $templates $file) -Encoding UTF8 -Raw
    if ($file -eq 'rules\AGENTS.md') {
        $scratch = (Join-Path $HOME '.gemini\antigravity\scratch').Replace('\','/')
        $content = $content.Replace('~/.gemini/antigravity/scratch/', "$scratch/")
    }
    Write-PluginFile $file $content
}
Write-PluginFile 'mcp_config.json' ($mcp | ConvertTo-Json -Depth 8)
Write-PluginFile 'hooks.json' $hooks
Write-PluginFile 'plugin.json' ($manifest | ConvertTo-Json -Depth 8)
[pscustomobject]@{ Binary=$command; Backup=$backup; Version=$version } | Format-List
