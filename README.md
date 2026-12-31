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

- **20 languages and formats**: Rust, TypeScript/TSX, JavaScript/JSX, Python, Go, C, C++, Java, C#, Bash, Ruby, PHP, HTML, CSS, JSON/JSONC, TOML, YAML, and Markdown.
- **10 patch operations**: `replace_symbol`, `replace_body`, `insert_before`, `insert_after`, `insert_inside`, `delete_symbol`, `rename_symbol` (AST identifiers only, skips comments and strings), `ensure_import` (idempotent, header-aware, commutative across agents), `create_file` (refuses overwrite, creates parent dirs, deleted cleanly on undo), and `replace_lines` (1-indexed inclusive fallback with syntax guard and CAS `base_file_hash`).
- **8 MCP tools**: `sympatch_outline`, `sympatch_read`, `sympatch_patch`, `sympatch_batch`, `sympatch_rename_project`, `sympatch_undo`, `sympatch_refs`, `sympatch_stats`.
- **Filtered outlines & line-sliced reads**: filter `outline` by `query`, `kind`, or `max_depth`; slice long symbols or read raw top-level line ranges via `start_line`/`end_line` while preserving `file_hash` and full `symbol_hash`.
- **Pre-write syntax guard**: re-parses the patched result in memory before writing; rejects edits that add new `ERROR` or `MISSING` nodes and leaves disk untouched.
- **Concurrent CAS auto-merge**: tracks 16-hex BLAKE3 `file_hash` and per-symbol `symbol_hash`. Disjoint edits and `ensure_import` calls from parallel agents rebase and merge cleanly; edits to the same symbol return `SYMBOL_CONFLICT` with the current disk version.
- **Atomic multi-file batches & unified Hook+MCP undo**: locks paths in sorted canonical order to avoid deadlocks, rolls back modified or newly created files on I/O failure, and keeps a 20-entry CAS-checked undo journal (`sympatch undo`) covering MCP patches, batches, cross-file renames, and `PreToolUse`-guarded `edit_file`/`write_file` edits.
- **`.gitignore`-aware parallel `refs` & cross-file `rename_project`**: walks repositories in parallel respecting `.gitignore` and skipping comments, strings, files over 512 KiB, and build folders; `rename_project` renames exact AST identifiers across an entire repo with syntax verification and one unified `undo_id`.
- **`PreToolUse` hook (`sympatch hook pre-tool-use`)**: pairs with native `edit_file` / `write_file` tools to keep native diffs while blocking syntax errors, preserving UTF-8 BOM and CRLF/LF, healing indentation or line-wrapping drift, and recording CAS undo snapshots. Skips files > 512 KiB and minified bundles (> 8 KiB/line).

## Benchmarks

Measured on Windows 10 x64 (`rustc 1.100.1`, `--release` with `opt-level = 3`, thin LTO, `strip = "symbols"`, `panic = "abort"`). Timings are the average of 20 cold CLI runs including Windows process spawn.

- **Single static binary**: `22.24 MB` (`23,323,136` bytes, bundling 15 Tree-sitter grammars + `toml` + `yaml-rust2` + `.gitignore` walker)
- **Test suite**: 85 tests passing (unit, regression, 20-language roundtrips, concurrency/BOM/undo/v0.5 hardening, CLI + MCP E2E)

### Latency

| Command | Workload | Avg (20 runs) |
| --- | --- | --- |
| `sympatch hook pre-tool-use` | `edit_file` syntax + drift + undo check on `src/hash.rs` | `6.64 ms` |
| `sympatch patch --op ensure-import --dry-run` | Idempotent import check + unified diff | `7.56 ms` |
| `sympatch patch --op replace-body --dry-run` | Parse + patch + syntax re-parse + diff (`src/hash.rs`) | `8.07 ms` |
| `sympatch outline src/patch.rs --query ensure` | Filtered outline on 1,865 lines (63.2 KB) | `15.24 ms` |
| `sympatch read src/patch.rs do_ensure_import` | Scoped read of one symbol with hashes | `16.63 ms` |
| `sympatch outline src/patch.rs` | Full outline on 1,865 lines (63.2 KB) | `17.69 ms` |
| `sympatch refs src strip_utf8_bom --json` | Parallel `.gitignore` scan of 16 files, 5 parsed, 12 AST hits | `26.52 ms` |
| `sympatch rename-project src ... --dry-run` | Parallel scan + syntax check + unified diffs across 5 files | `60.18 ms` |

### Context size reduction (`outline` + scoped `read` vs full file)

| File | Full file | `outline` + `read` (1 symbol) | Reduction |
| --- | --- | --- | --- |
| `src/patch.rs` (`do_ensure_import`, 1,865 lines) | `63,163 B` | `9,530 B` (`7,167 + 2,363`) | `84.9%` |
| `src/lang/code.rs` (`collect_python`, 793 lines) | `30,739 B` | `4,878 B` (`2,332 + 2,546`) | `84.1%` |
| `src/merge.rs` (`patch_file`, 918 lines) | `31,898 B` | `5,408 B` (`4,205 + 1,203`) | `83.0%` |
| `src/hook.rs` (`evaluate_edit_file`, 1,336 lines) | `44,655 B` | `13,963 B` (`7,073 + 6,890`) | `68.7%` |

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
