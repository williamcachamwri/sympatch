# Language Capability Matrix (`sympatch` v0.7.4)

`sympatch` separates **structural AST guarantees** (Tree-sitter / TOML / YAML / Markdown parsers bundled in the binary) from **semantic type-checked guarantees** (optional external LSP servers).

| Language | Extensions | Parser | Outline & Scoped Read | Pre-write Syntax Guard (Differential) | Structural Ops (`replace_*`, `insert_*`, `delete_symbol`, `replace_lines`) | `replace_signature` | `ensure_import` / `remove_import` | `rename_symbol` / `refs` / `rename_project` (AST) | Optional External LSP Backend |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Rust | `.rs` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `rust-analyzer` (optional) |
| TypeScript / TSX | `.ts`, `.mts`, `.cts`, `.tsx` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `typescript-language-server` (optional) |
| JavaScript / JSX | `.js`, `.mjs`, `.cjs`, `.jsx` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `typescript-language-server` (optional) |
| Python | `.py`, `.pyi` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `pyright-langserver` (optional) |
| Go | `.go` | Tree-sitter | Supported | Supported | Supported | Supported | Supported (grouped & single) | Structural AST | `gopls` (optional) |
| C | `.c`, `.h` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `clangd` (optional) |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`, `.ipp`, `.tpp` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | `clangd` (optional) |
| Java | `.java` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | Not mapped |
| C# | `.cs` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | Not mapped |
| Bash / Shell | `.sh`, `.bash`, `.zsh` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Limited, excludes command words | Not mapped |
| Ruby | `.rb`, `.rake`, `.gemspec` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | Not mapped |
| PHP | `.php`, `.phtml` | Tree-sitter | Supported | Supported | Supported | Supported | Supported | Structural AST | Not mapped |
| HTML | `.html`, `.htm` | Tree-sitter | Landmarks & `#id` | Supported | Supported | Unsupported | Unsupported | Excludes id strings | Not mapped |
| CSS | `.css` | Tree-sitter | Rules & `@`-blocks | Supported | Supported | Supported | Unsupported | Structural AST | Not mapped |
| JSON / JSONC | `.json`, `.jsonc` | Tree-sitter | Top-level keys | Supported (JSONC skipped) | Section-level | Unsupported | Unsupported | Excludes string keys | Not mapped |
| TOML | `.toml` | `toml` crate | Tables & array tables | Supported | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |
| YAML | `.yaml`, `.yml` | `yaml-rust2` | Top-level keys | Supported (Helm/Jinja skipped) | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |
| Markdown | `.md`, `.markdown` | Line/fence parser | ATX headings | Prose-safe (no false reject) | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |

## Scope

Support depends on the selected node. Expression-bodied TypeScript arrows lack a block body. Multi-name Go variables are skipped when an edit could alter adjacent bindings. Import editing requires a single top-level declaration. Organization is conservative and sorts only eligible Rust, Java, C# and grouped Go declarations.

The global Antigravity plugin runs the native edit guard before file changes and confirms matching writes afterward. Its default policy is balanced. The structural operations listed above are available separately via CLI or MCP.

1. **Structural AST vs Semantic LSP & Compiler Check**: Built-in `refs`, `rename_symbol`, `rename_project`, `diff`, `unused_imports`, and `impact` default to Tree-sitter AST nodes (`resolution_mode: "structural_ast"`). They skip comments, string literals, and partial identifier substrings, but do **not** run a compiler type-checker. For type-checked semantics, opt into `--semantic` / `semantic: true` (backed by the shared lazy LSP pool in `src/lsp.rs`, inspectable via `sympatch lsp-check`) or `--verify-compiler` / `verify_compiler: true` (`cargo check --message-format=json`, `tsc --noEmit`, `go vet`, or `SYMPATCH_COMPILER_CMD`, with automatic WAL rollback on `SEMANTIC_REGRESSION`). If an external LSP server is unavailable, `sympatch` returns `SEMANTIC_UNAVAILABLE` rather than faking semantic results.
2. **Crash Recovery Scope**: `sympatch` writes a BLAKE3-checksummed `Prepared` WAL entry (`sync_all`) before modifying target files and supports recovery (`sympatch recover` / `sympatch_recover`) for partial mid-batch crashes. On ordinary filesystems without kernel-level multi-file atomic rename, multi-file visibility during commit is crash-recoverable (rollback or promote on recovery), not hardware-atomic across files simultaneously.
3. **Hook Policy Scope**: `SYMPATCH_HOOK_POLICY=strict` denies unvalidated edits passing through the `PreToolUse` hook (e.g., files over `SYMPATCH_MAX_FILE_BYTES`), but cannot intercept edits executed outside the agent's hook path (such as shell scripts).
