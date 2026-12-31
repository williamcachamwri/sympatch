# sympatch

AST-aware file editor for coding agents. It ships as a single Rust binary that runs as a CLI, an MCP server (JSON-RPC 2.0 over stdio), and a `PreToolUse` edit guard hook.

Instead of reading whole files and patching by brittle substring matching, `sympatch` addresses symbols by Tree-sitter AST spans, checks syntax before touching disk, and auto-merges concurrent edits to disjoint symbols under advisory file locks.

## Why pair it with built-in agent tools

Default coding-agent tools (such as Antigravity's built-in `read_file`, `edit_file`, and `write_file`) work on raw text. `sympatch` fixes the failure modes that show up in real repositories without giving up native IDE diff summaries (`Edited file +x -y`):

| Area | Built-in `read_file` / `edit_file` | With `sympatch` (hook + MCP) |
| --- | --- | --- |
| Context cost on large files | Reads whole files or guesses line ranges | `outline` + scoped `read` cuts payload size by `69%–84%` on `700–1,600`-line files |
| Broken syntax | Writes invalid syntax to disk; caught only after a build/lint cycle | Re-parses in memory before disk writes and blocks new syntax errors |
| Whitespace, CRLF, BOM drift | Exact-substring match fails on 1-space indent, EOL, or line-wrap drift | Auto-heals EOL, indentation, and unambiguous token-stream wrapping; keeps UTF-8 BOM |
| Parallel agents on one file | Stale-text failures or silent last-writer-wins overwrites | BLAKE3 per-symbol CAS + file locks auto-merge disjoint edits and `ensure_import`; rejects true collisions (`SYMBOL_CONFLICT`) |
| Renames and references | Text search/replace matches comments, strings, and substrings | AST-only `rename_symbol` and `refs` skip comments/strings and return enclosing symbol hashes |
| Multi-file safety and undo | Sequential writes with no rollback boundary | All-or-nothing multi-file batches plus a 20-entry CAS-checked undo journal (`sympatch undo`) |

Normal single-agent edits keep using native `edit_file` / `write_file` guarded by `PreToolUse`, so Antigravity keeps showing native `+x -y` diffs while gaining syntax checks and drift healing automatically.

## What it does

- **20 languages and formats**: Rust, TypeScript/TSX, JavaScript/JSX, Python, Go, C, C++, Java, C#, Bash, Ruby, PHP, HTML, CSS, JSON/JSONC, TOML, YAML, and Markdown.
- **8 structural operations**: `replace_symbol`, `replace_body`, `insert_before`, `insert_after`, `insert_inside`, `delete_symbol`, `rename_symbol` (AST identifiers only, skips comments and strings), and `ensure_import` (idempotent, language header-aware, commutative across agents).
- **7 MCP tools**: `sympatch_outline`, `sympatch_read`, `sympatch_patch`, `sympatch_batch`, `sympatch_undo`, `sympatch_refs`, `sympatch_stats`.
- **Pre-write syntax guard**: re-parses the patched result in memory before writing; rejects edits that add new `ERROR` or `MISSING` nodes and leaves disk untouched.
- **Concurrent CAS auto-merge**: tracks 16-hex BLAKE3 `file_hash` and per-symbol `symbol_hash`. Disjoint edits and `ensure_import` calls from parallel agents rebase and merge cleanly; edits to the same symbol return `SYMBOL_CONFLICT` with the current disk version.
- **Atomic multi-file batches and rolling undo**: locks paths in sorted canonical order to avoid deadlocks, rolls back partial writes on I/O failure, and keeps a 20-entry CAS-checked undo journal (`sympatch undo`).
- **Cross-file AST reference search (`sympatch refs`)**: substring pre-filter before Tree-sitter parsing; skips comments, strings, files over 512 KiB, and build folders (`.git`, `target`, `node_modules`). Every hit includes `file_hash`, `enclosing_symbol`, and `enclosing_symbol_hash`.
- **`PreToolUse` hook (`sympatch hook pre-tool-use`)**: pairs with native `edit_file` / `write_file` tools to keep native diffs while blocking syntax errors, preserving UTF-8 BOM and CRLF/LF, and healing indentation or line-wrapping drift. Skips files > 512 KiB and minified bundles (> 8 KiB/line).

## Benchmarks

Measured on Windows 10 x64 (`rustc 1.100.1`, `--release` with `opt-level = 3`, thin LTO, `strip = "symbols"`, `panic = "abort"`). Timings are the average of 20 cold CLI runs including Windows process spawn.

- **Single static binary**: `20.64 MB` (`21,642,240` bytes, bundling 15 Tree-sitter grammars + `toml` + `yaml-rust2`)
- **Test suite**: 80 tests passing (unit, regression, 20-language roundtrips, concurrency/BOM/undo hardening, CLI + MCP E2E)

### Latency

| Command | Workload | Avg (20 runs) |
| --- | --- | --- |
| `sympatch hook pre-tool-use` | `edit_file` syntax + drift check on `src/hash.rs` | `5.60 ms` |
| `sympatch patch --op ensure-import --dry-run` | Idempotent import check + unified diff | `7.38 ms` |
| `sympatch patch --op replace-body --dry-run` | Parse + patch + syntax re-parse + diff (`src/hash.rs`) | `7.71 ms` |
| `sympatch outline src/patch.rs` | Index 1,615 lines (55.2 KB) | `14.09 ms` |
| `sympatch read src/patch.rs do_ensure_import` | Scoped read of one symbol with hashes | `14.29 ms` |
| `sympatch refs src strip_utf8_bom --json` | Scan 16 files, parse 5, return 11 AST hits | `49.87 ms` |

### Context size reduction (`outline` + scoped `read` vs full file)

| File | Full file | `outline` + `read` (1 symbol) | Reduction |
| --- | --- | --- | --- |
| `src/patch.rs` (`do_ensure_import`, 1,615 lines) | `55,241 B` | `8,716 B` (`6,353 + 2,363`) | `84.2%` |
| `src/lang/code.rs` (`collect_python`, 793 lines) | `30,739 B` | `4,863 B` (`2,317 + 2,546`) | `84.2%` |
| `src/merge.rs` (`patch_file`, 729 lines) | `25,762 B` | `4,254 B` (`3,185 + 1,069`) | `83.5%` |
| `src/hook.rs` (`evaluate_edit_file`, 1,263 lines) | `42,126 B` | `13,073 B` (`6,781 + 6,292`) | `69.0%` |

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
# Symbol outline with file_hash and per-symbol hashes
sympatch outline src/patch.rs

# Read only the symbols you need
sympatch read src/patch.rs do_ensure_import --json

# Find exact AST identifier references across a repo
sympatch refs src strip_utf8_bom

# Patch a function body with dry-run diff preview
sympatch patch src/hash.rs --op replace-body --symbol file_hash \
  --content 'blake3::hash(content.as_bytes()).to_hex()[..16].to_string()' --dry-run

# Idempotently add an import
sympatch patch src/lib.rs --op ensure-import --content 'use std::sync::Arc;'

# Inspect or roll back recent transactions
sympatch undo --list
sympatch undo --dry-run
sympatch undo
```

## Limitations

- `rename_symbol` and `refs` match Tree-sitter AST identifier nodes; they do not run full type-checked LSP symbol resolution.
- Files that already had syntax errors before an edit are allowed as long as the edit does not increase the error count.

## License

[MIT](LICENSE)
