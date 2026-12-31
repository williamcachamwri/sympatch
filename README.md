# sympatch

AST-aware file editor for coding agents. It ships as a single Rust binary that runs as a CLI, an MCP server (JSON-RPC 2.0 over stdio), and a `PreToolUse` edit guard hook.

Instead of reading whole files and patching by brittle substring matching, `sympatch` addresses symbols by Tree-sitter AST spans, checks syntax before touching disk, and auto-merges concurrent edits to disjoint symbols under advisory file locks.

## Why pair it with built-in agent tools

Default coding-agent tools (such as Antigravity's built-in `read_file`, `edit_file`, and `write_file`) work on raw text. `sympatch` fixes the failure modes that show up in real repositories without giving up native IDE diff summaries (`Edited file +x -y`):

| Area | Built-in `read_file` / `edit_file` | With `sympatch` (hook + MCP) |
| --- | --- | --- |
| Context cost on large files | Reads whole files or guesses line ranges | Filtered `outline` (`query`/`kind`/`max_depth`) + scoped/sliced `read` cuts payload by `68.7%–84.9%` on `790–1,865`-line files |
| Broken syntax | Writes invalid syntax to disk; caught only after a build/lint cycle | Re-parses in memory before disk writes and blocks new syntax errors |
| Whitespace, CRLF, BOM drift | Exact-substring match fails on 1-space indent, EOL, or line-wrap drift | Auto-heals EOL, indentation, and unambiguous token-stream wrapping; keeps UTF-8 BOM |
| Parallel agents on one file | Stale-text failures or silent last-writer-wins overwrites | BLAKE3 per-symbol CAS + file locks auto-merge disjoint edits and `ensure_import`; rejects true collisions (`SYMBOL_CONFLICT`) |
| Renames and references | Text search/replace matches comments, strings, and substrings | `.gitignore`-aware parallel AST `refs` and cross-file atomic `rename_project` skip comments/strings and verify syntax across every file |
| Multi-file safety and undo | Sequential writes with no rollback boundary | All-or-nothing batches (`create_file` + `replace_lines` + AST ops) plus a unified 20-entry CAS undo journal covering both MCP and guarded `edit_file`/`write_file` |

Normal single-agent edits keep using native `edit_file` / `write_file` guarded by `PreToolUse`, so Antigravity keeps showing native `+x -y` diffs while gaining syntax checks and drift healing automatically.

## What it does

- **20 languages and formats**: Rust, TypeScript/TSX, JavaScript/JSX, Python, Go, C, C++, Java, C#, Bash, Ruby, PHP, HTML, CSS, JSON/JSONC, TOML, YAML, and Markdown. See [CAPABILITY_MATRIX.md](CAPABILITY_MATRIX.md) for exact per-language support and limits.
- **12 patch operations**: `replace_symbol`, `replace_body`, `replace_signature`, `insert_before`, `insert_after`, `insert_inside`, `delete_symbol`, `rename_symbol` (AST identifiers only, skips comments and strings), `ensure_import` / `remove_import` (idempotent, header-aware, commutative across agents), `create_file` (refuses overwrite, creates parent dirs, deleted cleanly on undo), and `replace_lines` (1-indexed inclusive fallback with syntax guard and CAS `base_file_hash`).
- **12 MCP tools**: `sympatch_outline`, `sympatch_read`, `sympatch_patch`, `sympatch_batch`, `sympatch_rename_project`, `sympatch_undo`, `sympatch_redo`, `sympatch_recover`, `sympatch_refs`, `sympatch_diff`, `sympatch_impact`, `sympatch_stats`.
- **Differential pre-write syntax guard**: compares diagnostics by `(kind, normalized_snippet)` before and after edits so replacing Error A with Error B is caught even when error counts match, while pure line shifts do not trigger false positives.
- **Bounded content-addressed AST cache & incremental parsing**: caches parsed outlines keyed by `(BLAKE3(source), language, path)` (bounded to 128 entries / 16 MiB) so warm MCP calls drop from `8.56 ms` to `0.15–0.27 ms` with zero stale-cache risk, plus verified incremental Tree-sitter re-parsing and `O(N log L)` line indexing (indexes a 5 MiB / 65,002-function Rust file in `1.00 s`).
- **Crash-recoverable WAL transactions, Redo & Idempotency**: writes a BLAKE3-checksummed `Prepared` WAL before modifying target files, supports crash recovery (`sympatch recover`), CAS-checked `undo` and `redo`, explicit `ROLLBACK_FAILED` reporting, and `idempotency_key` deduplication.
- **`.gitignore`-aware parallel `refs`, cross-file `rename_project`, AST `diff`, and `impact` / `context`**: reports true `total_hits` separately from paginated `returned_hits`, skips comments/strings/build folders, computes structural symbol/import/diagnostic diffs, and packs byte-budgeted caller-signature context bundles.
- **Optional zero-dependency LSP client**: lazily discovers installed external language servers (`sympatch lsp-check`: `rust-analyzer`, `typescript-language-server`, `pyright-langserver`, `gopls`, `clangd`) over stdio JSON-RPC with timeouts and returns explicit `SEMANTIC_UNAVAILABLE` when absent.
- **Configurable `PreToolUse` hook (`PERMISSIVE` / `BALANCED` / `STRICT`)**: pairs with native `edit_file` / `write_file` tools to keep native diffs while enforcing syntax guards, configurable `SYMPATCH_MAX_FILE_BYTES`, BOM/CRLF preservation, drift healing, and unified Hook+MCP undo snapshots.

## Benchmarks

Measured on Windows 10 x64 (Intel Core i5-14450HX, 16 logical cores, `rustc 1.100.1`, `--release` with `opt-level = 3`, thin LTO, `strip = "symbols"`, `panic = "abort"`), `N = 30` runs after warm-up via [scripts/benchmark.ps1](scripts/benchmark.ps1).

- **Single static binary**: `22.61 MB` (`23,709,184` bytes, 0 external runtime dependencies beyond bundled grammars + `ignore`)
- **MCP server memory**: `3.76 MB` idle RSS, `18.06 MB` peak RSS during benchmark workload
- **Large-file scaling (cold CLI)**: `1 MiB` (13,220 functions) in `222 ms`; `5 MiB` (65,002 functions) in `1,001.5 ms`
- **Test suite**: 116 tests passing across 12 test targets (unit, logic invariants, `proptest` property/differential/metamorphic, WAL crash recovery, 32-thread concurrency stress, 1 KiB–5 MiB large files, LSP stdio protocol, golden snapshots, 20-language roundtrips, CLI + MCP E2E)

### Warm persistent MCP latency (`N = 30`)

| MCP call | `v0.5.0` P50 | `v0.6.0` P50 | `v0.6.0` P95 | Speedup |
| --- | --- | --- | --- | --- |
| `ping` | `0.022 ms` | `0.023 ms` | `0.070 ms` | `1.0x` |
| `sympatch_outline` (`src/patch.rs`, 63 KB) | `8.560 ms` | `0.268 ms` | `0.377 ms` | `31.9x` |
| `sympatch_read` (`src/patch.rs`, 1 symbol) | `8.348 ms` | `0.145 ms` | `0.272 ms` | `57.6x` |
| `sympatch_patch` (`--dry-run`, `src/hash.rs`) | `1.058 ms` | `0.461 ms` | `0.562 ms` | `2.3x` |
| `sympatch_refs` (`src/`, parallel `.gitignore`, 20 files) | `17.884 ms` (16 files) | `19.107 ms` (20 files) | `23.789 ms` | `1.05 files/ms` |

### Cold CLI latency (includes OS process spawn, `N = 30`)

| Command | P50 | P95 | Mean |
| --- | --- | --- | --- |
| `sympatch --version` | `4.59 ms` | `5.61 ms` | `5.12 ms` |
| `sympatch hook pre-tool-use` (`edit_file` check) | `5.18 ms` | `6.25 ms` | `5.72 ms` |
| `sympatch patch --op ensure-import --dry-run` | `6.19 ms` | `15.83 ms` | `7.05 ms` |
| `sympatch patch --op replace-body --dry-run` | `6.21 ms` | `20.80 ms` | `7.26 ms` |
| `sympatch outline src/patch.rs --json` | `15.66 ms` | `21.76 ms` | `16.72 ms` |
| `sympatch refs src strip_utf8_bom --json` | `26.59 ms` | `40.08 ms` | `28.58 ms` |
| `sympatch rename-project src ... --dry-run` | `66.60 ms` | `69.77 ms` | `66.96 ms` |

### Context size reduction (UTF-8 bytes; model-specific BPE tokens not measured)

| File | Full file | `outline` + `read` (1 symbol) | Byte reduction |
| --- | --- | --- | --- |
| `src/patch.rs` (`do_ensure_import`) | `63,163 B` | `9,530 B` (`7,167 + 2,363`) | `84.9%` |
| `src/lang/code.rs` (`collect_python`) | `30,739 B` | `4,878 B` (`2,332 + 2,546`) | `84.1%` |
| `src/merge.rs` (`patch_file`) | `31,898 B` | `5,408 B` (`4,205 + 1,203`) | `83.0%` |
| `src/hook.rs` (`evaluate_edit_file`) | `44,655 B` | `13,963 B` (`7,073 + 6,890`) | `68.7%` |

## Setup

### Let your coding agent set it up

Paste this prompt into Antigravity (or another MCP-capable coding agent):

```text
Clone https://github.com/williamcachamwri/sympatch and build it with `cargo build --release`.
Install the compiled `sympatch` binary for my agent setup:
1. Register the MCP server running `sympatch mcp`.
2. Add a `PreToolUse` hook running `sympatch hook pre-tool-use` matched only to file edit/write tools (`edit_file|write_file|replace_file_content|multi_replace_file_content|write_to_file`, timeout 10s).
3. Add short instructions telling the agent to use `sympatch_outline`, `sympatch_read`, and `sympatch_refs` before editing large files, keep native `edit_file`/`write_file` for normal single-agent edits, and use `sympatch_patch`/`sympatch_batch`/`sympatch_undo` for concurrent edits, `ensure_import`, scoped renames, or atomic rollbacks.
4. Verify with `sympatch --version` and a dry-run test, then report the installed paths.
```

### Manual setup

Build the binary:

```bash
cargo build --release
cargo test --all-targets
```

#### 1. MCP server (`mcp_config.json`)

```json
{
  "mcpServers": {
    "sympatch": {
      "command": "/path/to/sympatch",
      "args": ["mcp"]
    }
  }
}
```

#### 2. `PreToolUse` edit guard hook (`hooks.json`)

Pair `sympatch hook pre-tool-use` with your native file edit tools. Restrict `matcher` to edit/write tools so read-only and shell tools add zero overhead:

```json
{
  "sympatch-edit-guard": {
    "PreToolUse": [
      {
        "matcher": "edit_file|write_file|replace_file_content|multi_replace_file_content|write_to_file",
        "hooks": [
          {
            "type": "command",
            "command": "/path/to/sympatch hook pre-tool-use",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
```

The hook reads `{ "toolCall": { "name": "...", "args": { ... } } }` on stdin and writes `{ "decision": "allow" | "deny", "reason"?: "...", "overwrite"?: { ... } }` on stdout. On unrecognized payloads or unsupported extensions it fails open (`allow`).

Telemetry (`sympatch stats`) and the 20-entry undo journal (`sympatch undo`) default to `$PLUGIN_DATA` when set, otherwise `~/.sympatch/`. Override them with `SYMPATCH_STATS_PATH` and `SYMPATCH_HISTORY_DIR` (or disable with `SYMPATCH_DISABLE_STATS=1` / `SYMPATCH_DISABLE_HISTORY=1`).

## Quick usage

```bash
# Symbol outline (optionally filtered by query, kind, or depth)
sympatch outline src/patch.rs --max-depth 0 --query ensure

# Read specific symbols (or slice long functions / raw line ranges)
sympatch read src/patch.rs do_ensure_import --json
sympatch read src/patch.rs --start-line 1 --end-line 25

# Find exact AST identifier references across a repo (parallel, .gitignore-aware)
sympatch refs src strip_utf8_bom

# Atomically rename an AST identifier across a repo with one unified undo
sympatch rename-project src old_name new_name --dry-run

# Create a new file or replace a line range with syntax verification
sympatch patch src/new_mod.rs --op create-file --content 'pub fn ok() -> bool { true }'
sympatch patch src/lib.rs --op replace-lines --start-line 1 --end-line 1 --content '// header'

# Patch a function body with dry-run diff preview
sympatch patch src/hash.rs --op replace-body --symbol file_hash \
  --content 'blake3::hash(content.as_bytes()).to_hex()[..16].to_string()' --dry-run

# Idempotently add an import
sympatch patch src/lib.rs --op ensure-import --content 'use std::sync::Arc;'

# Inspect or roll back recent transactions (MCP + guarded edit_file/write_file)
sympatch undo --list
sympatch undo --dry-run
sympatch undo
```

## Limitations

- `rename_symbol` and `refs` match Tree-sitter AST identifier nodes; they do not run full type-checked LSP symbol resolution.
- Files that already had syntax errors before an edit are allowed as long as the edit does not increase the error count.

## License

[MIT](LICENSE)
