# SymPatch

SymPatch checks source edits before they reach disk and records confirmed changes for undo. Its Windows plugin works with Antigravity's built-in file tools, so you can review native **Created** and **Edited** rows while SymPatch runs in the background.

The same Rust binary provides a [CLI](#cli-examples) and a [stdio MCP server](#mcp-server-for-other-clients) for symbol reads, structural changes, project searches and recovery. See the [language matrix](CAPABILITY_MATRIX.md) for the 20 supported languages and formats.

[Install](#install-in-antigravity-on-windows) · [Verify a real edit](#verify-a-real-edit) · [Benchmarks](#benchmarks) · [Limits](#limits-and-safeguards)

## Install in Antigravity on Windows

### Build and install

Install [Antigravity](https://antigravity.google/), Git and [stable Rust](https://rustup.rs/). On Windows with the MSVC toolchain, install Visual Studio Build Tools with **Desktop development with C++** and a Windows SDK. The bundled Tree-sitter grammars need a C/C++ compiler.

Open PowerShell as your normal Windows user. If you already have the repository, start at the build command in its root directory.

```powershell
git clone https://github.com/williamcachamwri/sympatch.git
Set-Location .\sympatch
cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw "Build failed" }
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\install-antigravity.ps1
```

The [installer](scripts/install-antigravity.ps1) verifies the binary checksum and prints the installed version, binary path and backup directory. It installs one global plugin at `~/.gemini/config/plugins/sympatch/` with the two [edit hooks](integrations/antigravity/hooks.json), a [rule](integrations/antigravity/rules/AGENTS.md), an optional skill and an MCP server. You can use the same installation across projects. Registering a second server in the global MCP config is unnecessary.

### Load the plugin

Open **Plugins → Installed** in Antigravity and check that **SymPatch AST Editor** is enabled. Some versions call this section **Customizations**. Start a new chat. Restart Antigravity if the plugin is missing or the old binary is still active.

For ordinary edits, use a normal coding request. Antigravity calls `write_file` or `edit_file` and keeps its own review UI. Explicit MCP requests such as a batch, dry run, semantic rename or transaction recovery appear as MCP calls.

### Verify a real edit

Try this in an empty workspace or a new chat without a project.

> Create a new `demo_calculator.py` with add, subtract, multiply and divide. Stop if that file already exists. Then edit the same file to add type hints and handle division by zero. Leave all other files alone.

Look for **Created** and **Edited** in the expanded tool group. The counts come from Antigravity. To verify that SymPatch handled the writes, run this read-only check in PowerShell.

```powershell
$plugin = Join-Path $HOME '.gemini\config\plugins\sympatch'
$exe = (Get-Content -LiteralPath "$plugin\mcp_config.json" -Raw -Encoding UTF8 | ConvertFrom-Json).mcpServers.sympatch.command
& $exe --version

$data = Join-Path $HOME '.gemini\antigravity\plugin_data\sympatch'
Get-Content -LiteralPath "$data\stats.json" -Raw | ConvertFrom-Json |
    Select-Object hook_calls, hook_syntax_blocked, hook_tool_names

Get-ChildItem -LiteralPath "$data\history" -File -Filter '*.json' |
    Sort-Object LastWriteTime -Descending | Select-Object -First 5 |
    ForEach-Object { Get-Content -Raw -LiteralPath $_.FullName -Encoding UTF8 | ConvertFrom-Json } |
    Select-Object id, state, @{Name='File'; Expression={ $_.files.path -join ', ' }} |
    Format-List
```

For two separate successful writes, expect two recent `committed` entries for the same path. The hook counter includes rejected attempts as well. In a live Windows check, the two transactions matched the native creation (`+15 -0`) and edit (`+6 -4`), and the final snapshot matched the file on disk. Counts depend on the code generated.

### If native counts are missing

- Choose **Settings → General → Interface Layout → Developer**. Expand **Worked for…** and the tool group. **Appearance → Conversation steps → Verbose** expands active groups but cannot add missing diff data.
- Check the destination. In the tested Antigravity build, edits under `brain/<conversation-id>/scratch/` lacked the native `fileDiff` field. With no workspace or chosen directory, the plugin rule asks the agent to put new user-requested code in `~/.gemini/antigravity/scratch/<conversation-id>/`. This is an instruction to the agent. Hooks never redirect writes or move existing files.
- Check the plugin history if the UI only shows filenames. SymPatch leaves the native result untouched and adds no duplicate badges, chat messages or separate diff files.

### Upgrade or disable

Update your checkout with `git pull --ff-only`, then rerun the build and install commands. The installer keeps the previous binary and saves replaced configuration files under `~/.gemini/config/sympatch-backups/`. To roll back, restore the files from the printed backup directory to the plugin directory at their original relative paths, then restart Antigravity. To stop the hooks, disable the plugin in **Plugins → Installed**. Upgrades leave the undo journal in place.

## Benchmarks

**SymPatch 0.7.4** on Windows 10 x64, Intel Core i5-14450HX (16 logical processors), Windows PowerShell 5.1 and Rust 1.100.1. Measured on 2027-01-01 with the release build of [`d85ab25`](https://github.com/williamcachamwri/sympatch/commit/d85ab25dcf336a85ee75d2e8f1bc255d2d6d3b9d). The [JSON report](benchmarks/windows-0.7.4.json) includes the binary SHA-256, sample counts, percentiles and memory usage.

### Native edit hooks

| Operation on `src/hash.rs` | Median | P95 |
| --- | ---: | ---: |
| Pre-hook only, stats and history off | 5.910 ms | 15.943 ms |
| Pre-hook, file write and post-hook, stats and undo on | **19.477 ms** | **36.525 ms** |

The second row measures a local edit on a disposable copy of the 1,800-byte Rust file. PowerShell starts the two hook processes and writes the file between them. The script alternates a one-line change and its inverse, checks the hook decisions and verifies a real undo after timing. The measurement includes process startup and disk I/O. It excludes model generation, Antigravity scheduling and UI rendering.

### CLI and MCP latency

Each row uses 30 samples after warm-up. The CLI starts a new process for each call after three warm-ups. MCP uses one initialized stdio process with five warm-ups per operation. History and stats are disabled for these comparisons. All times are in milliseconds.

| Operation | CLI median | CLI P95 | MCP median | MCP P95 |
| --- | ---: | ---: | ---: | ---: |
| Outline `src/patch.rs` | 15.825 | 22.603 | 0.329 | 0.483 |
| Read `do_ensure_import` | 13.770 | 28.514 | 0.170 | 0.212 |
| Replace `file_hash` body, dry run | 6.647 | 15.267 | 0.602 | 0.738 |
| Find `strip_utf8_bom` references in `src/` | 31.804 | 40.862 | 22.430 | 27.608 |

The release binary was **23.33 MiB**. The MCP process used **4.02 MiB** of resident memory after initialization and peaked at **20.17 MiB** during this workload.

### Context size

The script compares each file on disk with the combined UTF-8 stdout of `outline` and one symbol `read` in text mode. The percentages describe bytes for these specific reads. Token counts and model costs depend on the client and tokenizer.

| File and symbol | Full file | Outline + read | Fewer bytes |
| --- | ---: | ---: | ---: |
| `src/patch.rs` · `do_ensure_import` | 59,400 | 6,686 | 88.74% |
| `src/hook.rs` · `evaluate_edit_file` | 54,990 | 17,230 | 68.67% |
| `src/lang/code.rs` · `collect_python` | 31,540 | 4,802 | 84.77% |
| `src/merge.rs` · `patch_file` | 40,131 | 6,443 | 83.95% |

### Reproduce the measurements

Run the [benchmark script](scripts/benchmark.ps1) from the repository root. The published run used LF source files. Checkout line endings, hardware and background activity can change the results.

```powershell
cargo build --release --locked
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\benchmark.ps1 `
    -BinaryPath .\target\release\sympatch.exe -RepoRoot . `
    -OutJsonPath .\target\benchmark.json -Runs 30
```

## CLI examples

Use `sympatch` from your PATH or replace it with the executable in `target/release/`. On Windows, `& $exe` from the verification step runs the installed binary. The examples below use a POSIX shell and leave source files unchanged.

```bash
sympatch outline src/patch.rs --max-depth 0 --query ensure
sympatch read src/patch.rs do_ensure_import --json
sympatch read src/patch.rs --start-line 1 --end-line 25
sympatch refs src strip_utf8_bom

sympatch patch src/hash.rs --op replace-body --symbol file_hash \
  --content 'blake3::hash(content.as_bytes()).to_hex()[..16].to_string()' --dry-run
sympatch patch src/lib.rs --op ensure-import --content 'use std::sync::Arc;' --dry-run
sympatch rename-project src strip_utf8_bom strip_bom_v2 --dry-run
```

Run `sympatch patch --help` for all 13 operations. These include replacing a symbol, body, signature or line range, inserting code, deleting or renaming a symbol, managing imports and creating files. Use `--base-file-hash` and `--expected-symbol-hash` with values from a fresh read to detect stale edits.

### Undo and recovery

Use `sympatch undo --list` to find a transaction, then preview with `sympatch undo --id <id> --dry-run`. Omit `--dry-run` to apply it. Use `sympatch redo` to reapply an undone change and `sympatch recover --dry-run` to inspect interrupted transactions.

The standalone CLI uses `~/.sympatch/history` by default. To inspect the Antigravity journal with the CLI, set `SYMPATCH_HISTORY_DIR` to the plugin's `history` directory for that command. The journal contains source snapshots. Keep it private.

## MCP server for other clients

Clients that support stdio MCP can start the release binary directly. Replace the command with an absolute path. Antigravity's installer already handles this configuration.

```json
{
  "mcpServers": {
    "sympatch": {
      "command": "/absolute/path/to/sympatch",
      "args": ["mcp"]
    }
  }
}
```

| Task | MCP tools |
| --- | --- |
| Inspect symbols, references and impact | `sympatch_outline`, `sympatch_read`, `sympatch_refs`, `sympatch_diff`, `sympatch_impact` |
| Apply edits and refactors | `sympatch_patch`, `sympatch_batch`, `sympatch_rename_project`, `sympatch_refactor` |
| Manage history and diagnostics | `sympatch_undo`, `sympatch_redo`, `sympatch_recover`, `sympatch_stats` |

A client with native edit hooks can pair `sympatch hook pre-tool-use` and `sympatch hook post-tool-use` on the same write tools. Both events need matching `conversationId`, `toolCall.id`, path arguments and working directory. The [Antigravity example](integrations/antigravity/hooks.json) shows the event matchers.

## Limits and safeguards

- **Native edits.** The pre-hook simulates supported writes and checks for new syntax diagnostics. The post-hook records undo only after a successful host result and a matching disk hash. Antigravity handles concurrency for its own writes. Direct shell writes, disabled plugins and hook failures or timeouts can bypass the guard.
- **Policy.** The default `balanced` policy skips unverified edits such as oversized files. Set `SYMPATCH_HOOK_POLICY=strict` to reject unverified edits on supported formats. `SYMPATCH_MAX_FILE_BYTES` defaults to 512 KiB. See [language-specific exceptions](CAPABILITY_MATRIX.md).
- **Structural edits.** A pre-existing syntax error is allowed if no new diagnostic appears. Tree-sitter matches identifiers structurally. Use `sympatch lsp-check` to check optional language servers and `--semantic --line L --column C` on `refs` or `rename-project` for type-aware resolution. Missing servers return `SEMANTIC_UNAVAILABLE`.
- **Compiler checks.** Supported patch operations accept `--verify-compiler` or `verify_compiler: true` for a before/after comparison using Cargo, TypeScript, Go or `SYMPATCH_COMPILER_CMD`. A new compiler regression triggers rollback.
- **Transactions.** CLI and MCP writes support a write-ahead journal, hash-checked undo and redo, and idempotency keys. Multi-file writes can be recovered after interruption. Other processes can see intermediate states during commit. Project rename rejects incomplete scans and unsupported workspace edits.
- **MCP runtime.** The process caches up to 128 outlines with a 16 MiB estimated limit. Cancellation is honored before the write phase. `sympatch_stats` exposes latency and cache counters. Set `SYMPATCH_LOG=info` for structured stderr logs. Context budgets cover selected source, imports and estimated caller content. JSON and transport overhead add bytes.

## Development

Run the checks from the repository root. The child process below isolates test activity from the user's normal history and stats. Journal tests use disposable locations. Library applications can opt into automatic journaling with `history::enable_default_history()`.

```powershell
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
powershell.exe -NoProfile -Command '$env:SYMPATCH_DISABLE_HISTORY=1; $env:SYMPATCH_DISABLE_STATS=1; cargo test --locked --all-targets'
```

The [audit](AUDIT.md) describes findings against version 0.7.0. See the [regression tests](tests/audit_regressions.rs) and [nightly workflow](.github/workflows/nightly.yml) for additional coverage.

## License

[MIT](LICENSE)
