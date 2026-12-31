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
- **13 patch operations**: `replace_symbol`, `replace_body`, `replace_signature`, `insert_before`, `insert_after`, `insert_inside`, `delete_symbol`, `rename_symbol` (AST identifiers only, skips comments and strings), `ensure_import` / `remove_import` / `organize_imports` (idempotent, header-aware, commutative across agents), `create_file` (refuses overwrite, creates parent dirs, deleted cleanly on undo), and `replace_lines` (1-indexed inclusive fallback with syntax guard and CAS `base_file_hash`).
- **13 MCP tools**: `sympatch_outline`, `sympatch_read`, `sympatch_patch`, `sympatch_batch`, `sympatch_rename_project`, `sympatch_refactor`, `sympatch_undo`, `sympatch_redo`, `sympatch_recover`, `sympatch_refs`, `sympatch_diff`, `sympatch_impact`, `sympatch_stats`.
- **Differential pre-write syntax guard & optional compiler verification**: compares Tree-sitter diagnostics by `(kind, normalized_snippet)` before and after edits so replacing Error A with Error B is caught even when error counts match, while pure line shifts do not trigger false positives. Pass `--verify-compiler` / `verify_compiler: true` to run differential compiler checks (`cargo check --message-format=json`, `tsc --noEmit`, `go vet`, or `SYMPATCH_COMPILER_CMD`) and automatically roll back on `SEMANTIC_REGRESSION` (catching cross-symbol signature-vs-caller semantic merge conflicts).
- **Safe structural refactorings (`sympatch_refactor`)**: cross-file atomic `move_symbol` (preserves leading docs/attributes/decorators with unified WAL undo/redo), `organize_imports` (deduplicates and sorts import blocks preserving BOM/EOL/Go groups), `unused_imports` (Tree-sitter AST identifier report with explicit structural limits), and `compiler_check`.
- **Bounded content-addressed AST cache & incremental parsing**: caches parsed outlines keyed by `(BLAKE3(source), language, path)` (bounded to 128 entries / 16 MiB) so warm MCP calls drop from `8.56 ms` to `0.15–0.32 ms` with zero stale-cache risk, plus verified incremental Tree-sitter re-parsing and `O(N log L)` line indexing (indexes a 10 MiB / 209,961-function Rust file in `2.46 s`).
- **Crash-recoverable WAL transactions, Redo & Idempotency**: writes a BLAKE3-checksummed `Prepared` WAL before modifying target files, supports crash recovery (`sympatch recover`), CAS-checked `undo` and `redo`, explicit `ROLLBACK_FAILED` reporting, and `idempotency_key` deduplication.
- **`.gitignore`-aware parallel `refs`, cross-file `rename_project`, AST `diff`, and `impact` / `context`**: reports true `total_hits` separately from paginated `returned_hits`, skips comments/strings/build folders, computes structural symbol/import/diagnostic diffs, and packs byte-budgeted caller-signature context bundles.
- **Pooled zero-dependency LSP client**: lazily spawns and reuses external language servers (`sympatch lsp-check`: `rust-analyzer`, `typescript-language-server`, `pyright-langserver`, `gopls`, `clangd`) with idle eviction, `didOpen`/`didChange` document versioning, clean EOF shutdown, and atomic WAL-backed semantic rename (`--semantic` / `semantic: true` on `refs` and `rename_project`). Returns explicit `SEMANTIC_UNAVAILABLE` when absent—never silently falls back to textual rename.
- **MCP cancellation & runtime observability**: handles `$/cancelRequest` and `notifications/cancelled` (`-32800`), tracks in-process P50/P95/P99/Max latency histograms in `sympatch_stats`, and emits optional single-line JSON logs strictly to `stderr` when `SYMPATCH_LOG=info` is set (never touching `stdout` or logging source code).
- **Configurable `PreToolUse` hook (`PERMISSIVE` / `BALANCED` / `STRICT`)**: pairs with native `edit_file` / `write_file` tools to keep native diffs while enforcing syntax guards, configurable `SYMPATCH_MAX_FILE_BYTES`, BOM/CRLF preservation, drift healing, and unified Hook+MCP undo snapshots.

## Benchmarks

Measured on Windows 10 x64 (Intel Core i5-14450HX, 16 logical cores, `rustc 1.100.1`, `--release` with `opt-level = 3`, thin LTO, `strip = "symbols"`, `panic = "abort"`), `N = 30` runs after warm-up via [scripts/benchmark.ps1](scripts/benchmark.ps1).

- **Single static binary**: `23.07 MiB` (`24,191,488` bytes, 0 external runtime dependencies beyond bundled grammars + `ignore`)
- **MCP server memory**: `3.90 MiB` idle RSS, `17.32 MiB` peak RSS during benchmark workload
- **Large-file scaling (cold CLI)**: `1 MiB` (21,853 functions) in `250.9 ms`; `5 MiB` (107,159 functions) in `1,237.6 ms`; `10 MiB` (209,961 functions) in `2,456.7 ms`
- **500-request warm MCP soak**: `183.76 ms` total (`0.368 ms/req` avg, `97.0%` AST cache hit rate)
- **Test suite**: 124 tests passing across 13 test targets (unit, logic invariants, `proptest` property/differential/metamorphic, WAL crash recovery, 32-thread concurrency stress, 1 KiB–5 MiB large files, real `cargo check` rollback, pooled LSP PID reuse & atomic rename, `move_symbol`, `organize_imports`, `unused_imports`, MCP cancellation/logging, golden snapshots, 20-language roundtrips, CLI + MCP E2E)

### Warm persistent MCP latency (`N = 30`)

| MCP call | `v0.5.0` P50 | `v0.7.0` P50 | `v0.7.0` P95 | Speedup |
| --- | --- | --- | --- | --- |
| `ping` | `0.022 ms` | `0.021 ms` | `0.120 ms` | `1.0x` |
| `sympatch_outline` (`src/patch.rs`, 72 KB) | `8.560 ms` | `0.319 ms` | `0.452 ms` | `26.8x` |
| `sympatch_read` (`src/patch.rs`, 1 symbol) | `8.348 ms` | `0.146 ms` | `0.310 ms` | `57.2x` |
| `sympatch_patch` (`--dry-run`, `src/hash.rs`) | `1.058 ms` | `0.468 ms` | `0.608 ms` | `2.3x` |
| `sympatch_refs` (`src/`, parallel `.gitignore`, 22 files) | `17.884 ms` (16 files) | `31.174 ms` (22 files) | `33.580 ms` | `0.71 files/ms` |

### Cold CLI latency (includes OS process spawn, `N = 30`)

| Command | P50 | P95 | Mean |
| --- | --- | --- | --- |
| `sympatch --version` | `4.80 ms` | `17.45 ms` | `5.87 ms` |
| `sympatch hook pre-tool-use` (`edit_file` check) | `5.54 ms` | `17.32 ms` | `6.50 ms` |
| `sympatch patch --op replace-body --dry-run` | `6.31 ms` | `20.40 ms` | `7.67 ms` |
| `sympatch patch --op ensure-import --dry-run` | `6.56 ms` | `18.37 ms` | `7.44 ms` |
| `sympatch outline src/patch.rs --json` | `15.97 ms` | `25.38 ms` | `17.42 ms` |
| `sympatch refs src strip_utf8_bom --json` | `39.69 ms` | `48.24 ms` | `40.88 ms` |
| `sympatch rename-project src ... --dry-run` | `79.11 ms` | `87.90 ms` | `80.30 ms` |

### Context size reduction (UTF-8 bytes; nightly CI also measures `tiktoken` `cl100k_base` & `o200k_base` on `ripgrep@14.1.1`)

| File | Full file | `outline` + `read` (1 symbol) | Byte reduction |
| --- | --- | --- | --- |
| `src/patch.rs` (`do_ensure_import`) | `72,098 B` | `10,054 B` (`7,691 + 2,363`) | `86.1%` |
| `src/lang/code.rs` (`collect_python`) | `30,739 B` | `4,878 B` (`2,332 + 2,546`) | `84.1%` |
| `src/merge.rs` (`patch_file`) | `41,188 B` | `8,495 B` (`4,212 + 4,283`) | `79.4%` |
| `src/hook.rs` (`evaluate_edit_file`) | `47,925 B` | `15,830 B` (`8,000 + 7,830`) | `67.0%` |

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

- Built-in `rename_symbol`, `refs`, `rename_project`, `unused_imports`, and `impact` default to Tree-sitter structural AST matching (`resolution_mode: "structural_ast"`). Pass `--semantic --line L --column C` (or `semantic: true` in MCP) when type-checked LSP resolution is required, and pass `--verify-compiler` / `verify_compiler: true` when you want post-commit compiler diff rollback (`cargo check` / `tsc` / `go vet`).
- Files that already had syntax errors before an edit are allowed as long as the edit does not introduce any new `(kind, snippet)` syntax diagnostic (replacing Error A with Error B is blocked).

## License

[MIT](LICENSE)
