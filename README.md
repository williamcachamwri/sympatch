# sympatch

AST-symbol patch engine and conflict-free concurrent editor for coding agents, written in Rust. Ships as a single standalone CLI binary and native MCP (JSON-RPC 2.0 over stdio) server with statically linked Tree-sitter grammars.

## Why it exists

Coding agents typically edit source files by reading whole files and submitting exact-substring replacements. Two failure modes happen repeatedly:

1. **Fragile edits and unnecessary context reads**: A one-space indentation drift, line-ending mismatch, or stale line range causes string-based edits to fail, while reading a 1,000-line file to update one 25-line function wastes context.
2. **Concurrent edit collisions across multiple agents**: When two agents modify different functions in the same file concurrently without separate git worktrees, line- or string-based edits either fail outright or overwrite one another.

`sympatch` addresses both by addressing symbols through Tree-sitter AST spans, validating syntax before writing to disk, and performing symbol-level compare-and-swap (CAS) auto-merging under deterministic OS advisory file locks.

## Supported languages

| Language | Extensions | Indexed symbols |
| --- | --- | --- |
| Rust | `.rs` | `fn`, methods, `struct`, `enum`, `trait`, `impl` (inherent and trait), `mod`, `const`, `static`, `type`, `macro_rules!` |
| TypeScript / TSX | `.ts`, `.mts`, `.cts`, `.tsx` | `function`, arrow/function `const`, `class`, methods, `interface`, `type`, `enum` (including `export` wrappers) |
| JavaScript / JSX | `.js`, `.mjs`, `.cjs`, `.jsx` | `function`, arrow/function `const`, `class`, methods (including `export` wrappers) |
| Python | `.py`, `.pyi` | `def`, `async def`, `class`, methods (including `@decorator` blocks) |
| Go | `.go` | `func`, receiver methods (`Type.Method`), `type` (`struct`, `interface`, alias), single-spec `const`/`var` |
| C | `.c`, `.h` | functions (including pointer declarators), `struct`, `enum`, `typedef`, `#define` function macros |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx` | namespaces, `template` declarations, `class`/`struct` & methods, out-of-line `Class::method`, `enum`, `typedef`, macros |
| Java | `.java` | `class`, `interface`, `enum`, `record`, `@interface`, methods, constructors (with Javadoc) |
| C# | `.cs` | `namespace` (braced & file-scoped), `class`, `struct`, `record`, `interface`, `enum`, methods, constructors, properties |
| Bash / Shell | `.sh`, `.bash`, `.zsh` | `fn() { ... }` and `function fn { ... }` with `#` doc comments and shell syntax validation |
| Ruby | `.rb`, `.rake`, `.gemspec` | `module`, `class`, `def`, `def self.method` (`end`-delimited bodies) |
| PHP | `.php`, `.phtml` | `namespace`, `class`, `interface`, `trait`, `enum`, functions, methods |
| HTML | `.html`, `.htm` | landmark tags (`head`, `body`, `header`, `nav`, `main`, `footer`, `template`), `<script>`, `<style>`, any `#id` element (`div#app`, `section#hero`) |
| CSS | `.css` | rule sets (`.card`, `#app`, `:root`), `@media`, `@supports`, `@keyframes`, `@layer` |
| JSON | `.json` | top-level keys & object sections (with JSONC comment safety for `tsconfig*.json`, `plugin.json`, VS Code settings) |
| TOML | `.toml` | `[table]` and `[[array_table]]` sections with spec-compliant TOML syntax validation |
| YAML | `.yaml`, `.yml` | top-level mapping keys (multi-doc & block-scalar aware) with YAML 1.2 validation and Helm/Jinja template safety |
| Markdown | `.md`, `.markdown` | hierarchical ATX headings (`Parent > Child`, ignoring `#` inside fenced code blocks) with no false prose syntax rejections |

## Operations

All edits target symbols by qualified path (for example `Service::bump`, `impl Service`, `AuthService.refresh`, `Client.Ping`), unambiguous leaf name, or explicit ordinal (`name#0`, `name#1`):

- `replace_symbol` — replace a symbol, preserving leading doc comments/attributes/decorators by default unless replaced or overridden (`preserve_leading: false`).
- `replace_body` — replace only the function, method, or block body while preserving signature, generics, docs, attributes, and indentation.
- `insert_before` / `insert_after` — insert sibling items adjacent to a symbol with matched indentation and line endings.
- `insert_inside` — insert a member at `top` or `bottom` inside a container (`impl`, `struct`, `enum`, `trait`, `mod`, `class`, `interface`).
- `delete_symbol` — remove a symbol along with its attached leading docs/attributes and collapse excess blank lines.
- `rename_symbol` — rename identifier AST nodes across a file or within a single symbol `scope`, skipping comments and string literals.

## Safety and concurrency guarantees

- **Pre-write syntax guard**: Every patch is re-parsed in memory with Tree-sitter before writing. If the edit introduces any new `ERROR` or `MISSING` syntax nodes relative to the original file, the write is rejected with line/column diagnostics and the file on disk is untouched (override with `--allow-syntax-errors` / `allow_syntax_errors: true`).
- **EOL and indentation fidelity**: Detects `\r\n` vs `\n` and indentation width (`\t`, 2 spaces, or 4 spaces), normalizing inserted blocks so CRLF files stay CRLF and indentation drift does not break patches.
- **Ambiguity rejection**: If a short symbol name matches multiple nodes (for example `Alpha.run` and `Beta.run`), `sympatch` refuses to guess and returns the exact candidate paths and line numbers.
- **Concurrent symbol-level CAS auto-merge**:
  - `outline` and `read` return both `file_hash` and per-symbol `symbol_hash` (16-hex BLAKE3).
  - Under an exclusive OS advisory lock (`std::fs::File::lock`) plus atomic write-temp-and-rename:
    - If `base_file_hash` drifted because another agent edited a *different* symbol, and every symbol touched by the incoming patch still matches its `expected_symbol_hash`, `sympatch` rebases and applies the patch onto the latest file (`merged_concurrently: true`).
    - If the *same* symbol was modified or deleted concurrently, `sympatch` rejects with `SYMBOL_CONFLICT` and returns the current disk source and new `symbol_hash`.
    - If `base_file_hash` drifted and no `expected_symbol_hash` was supplied (or the op is an unscoped file-wide rename), `sympatch` rejects with `STALE_FILE` rather than risking a silent overwrite or partial rename.
- **Atomic multi-file batch transactions**: `apply` / `sympatch_batch` acquires locks in sorted canonical path order (preventing deadlocks), validates every file completely in memory before writing, and rolls back written files from original snapshots if a mid-commit I/O error occurs.

## Build

```bash
cargo build --release
cargo test --all-targets
```

## CLI usage

```bash
# Compact symbol outline with hashes
sympatch outline src/patch.rs
sympatch outline src/patch.rs --json

# Read specific symbol(s) without loading the entire file
sympatch read src/patch.rs do_replace_body --json

# Patch a single symbol with dry-run diff preview
sympatch patch src/hash.rs \
  --op replace-body \
  --symbol file_hash \
  --content 'blake3::hash(content.as_bytes()).to_hex()[..16].to_string()' \
  --dry-run

# Apply a single-file or multi-file JSON patch spec from stdin
sympatch apply - --json < patch_spec.json

# Start MCP JSON-RPC 2.0 stdio server
sympatch mcp

# Run as an Antigravity PreToolUse lifecycle hook (reads JSON on stdin)
sympatch hook pre-tool-use

# View or reset measured telemetry counters
sympatch stats
sympatch stats --json
sympatch stats --reset
```

### Example JSON patch spec (`apply` / `sympatch_batch`)

```json
{
  "files": [
    {
      "path": "src/auth.ts",
      "base_file_hash": "a1b2c3d4e5f60718",
      "ops": [
        {
          "op": "replace_body",
          "symbol": "AuthService.refresh",
          "content": "return this.issueToken(id);",
          "expected_symbol_hash": "9f8e7d6c5b4a3210"
        }
      ]
    }
  ]
}
```

## MCP configuration

Point any MCP-compatible client at the compiled binary with the `mcp` subcommand:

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

Exposed MCP tools:
- `sympatch_outline`
- `sympatch_read`
- `sympatch_patch`
- `sympatch_batch`
- `sympatch_stats`

## Antigravity `PreToolUse` hook

`sympatch hook pre-tool-use` pairs with native `edit_file` / `write_file` tools so native UI diff summaries stay intact while gaining:

- **Pre-write Tree-sitter / TOML syntax guard**: blocks edits introducing new syntax errors before disk writes, using lazy baseline parsing (skips baseline re-parse when the result is error-free).
- **Large / minified file guard**: automatically skips hook parsing on files larger than 512 KiB or minified bundles with lines over 8 KiB.
- **Layered drift auto-healing via `overwrite`**: heals `\r\n`/`\n` mismatches, indentation drift, and formatter line-wrapping drift via an unambiguous token-stream matcher (preserving internal string/comment whitespace and Rust lifetimes).
- **Local telemetry (`sympatch stats`)**: atomically records real byte savings, syntax blocks, concurrent auto-merges, and hook heals to `SYMPATCH_STATS_PATH`, `$PLUGIN_DATA/stats.json`, or `~/.sympatch/stats.json`.

## Measured performance

Measured on Windows 10 x64 (`rustc 1.100.1`, `--release` with thin LTO, average of 20 CLI runs including OS process spawn):

- Release binary size: **6.40 MB** (`6,710,272` bytes, statically linking all 5 Tree-sitter grammars).
- `outline` on `src/lang.rs` (1,204 lines, 41,806 B): **5,991 B** text (**85.7% reduction**), **11,753 B** JSON (**71.9% reduction**), **13.02 ms** avg.
- `outline` + `read do_replace_body` on `src/patch.rs` (1,095 lines, 35,133 B): **8,567 B** total vs 35,133 B full file (**75.6% byte reduction**), **10.95 ms** avg for `outline`.
- `patch --dry-run --json` on `src/hash.rs` (parse + patch + re-parse syntax check + unified diff): **7.15 ms** avg.

## Limitations

- Supports 20 language and document formats listed above. Other formats pass through native text tools untouched.
- `rename_symbol` operates on Tree-sitter AST identifier nodes within one file or symbol scope (for Tree-sitter languages); it does not perform cross-file semantic/type resolution like an LSP server.
- Files that already contain syntax errors before patching are permitted as long as the patch does not increase the error count.

## License

MIT
