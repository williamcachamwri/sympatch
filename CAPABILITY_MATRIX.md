# Language Capability Matrix (`sympatch` v0.6.0)

Every capability listed below is backed by automated tests in `tests/`. `sympatch` separates **structural AST guarantees** (Tree-sitter / TOML / YAML / Markdown parsers bundled in the binary) from **semantic type-checked guarantees** (optional external LSP servers).

| Language | Extensions | Parser | Outline & Scoped Read | Pre-write Syntax Guard (Differential) | Structural Ops (`replace_*`, `insert_*`, `delete_symbol`, `replace_lines`) | `replace_signature` | `ensure_import` / `remove_import` | `rename_symbol` / `refs` / `rename_project` (AST) | Optional External LSP Backend |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Rust | `.rs` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `rust-analyzer` (optional) |
| TypeScript / TSX | `.ts`, `.mts`, `.cts`, `.tsx` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `typescript-language-server` (optional) |
| JavaScript / JSX | `.js`, `.mjs`, `.cjs`, `.jsx` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `typescript-language-server` (optional) |
| Python | `.py`, `.pyi` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `pyright-langserver` (optional) |
| Go | `.go` | Tree-sitter | Full | Full | Full | Full | Full (grouped & single) | Structural AST | `gopls` (optional) |
| C | `.c`, `.h` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `clangd` (optional) |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | `clangd` (optional) |
| Java | `.java` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | Not mapped |
| C# | `.cs` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | Not mapped |
| Bash / Shell | `.sh`, `.bash`, `.zsh` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | Not mapped |
| Ruby | `.rb`, `.rake`, `.gemspec` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | Not mapped |
| PHP | `.php`, `.phtml` | Tree-sitter | Full | Full | Full | Full | Full | Structural AST | Not mapped |
| HTML | `.html`, `.htm` | Tree-sitter | Landmarks & `#id` | Full | Full | Unsupported | Unsupported | Structural AST | Not mapped |
| CSS | `.css` | Tree-sitter | Rules & `@`-blocks | Full | Full | Full | Unsupported | Structural AST | Not mapped |
| JSON / JSONC | `.json` | Tree-sitter | Top-level keys | Full (JSONC skipped) | Section-level | Unsupported | Unsupported | Structural AST | Not mapped |
| TOML | `.toml` | `toml` crate | Tables & array tables | Full | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |
| YAML | `.yaml`, `.yml` | `yaml-rust2` | Top-level keys | Full (Helm/Jinja skipped) | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |
| Markdown | `.md`, `.markdown` | Line/fence parser | ATX headings | Prose-safe (no false reject) | Section-level | Unsupported | Unsupported | Unsupported | Not mapped |

## Honest Boundaries

1. **Structural AST vs Semantic LSP**: Built-in `refs`, `rename_symbol`, `rename_project`, `diff`, and `impact` operate on Tree-sitter AST nodes (`resolution_mode: "structural_ast"`). They skip comments, string literals, and partial identifier substrings, but they do **not** run a compiler type-checker (e.g., two unrelated types defining a method named `run` both appear in AST `refs("run")` with their distinct `enclosing_symbol` paths). Use the optional external LSP backend (`src/lsp.rs`, inspectable via `sympatch lsp-check`) when type-checked resolution is required; if unavailable, `sympatch` returns `SEMANTIC_UNAVAILABLE` rather than faking semantic results.
2. **Crash Recovery Scope**: `sympatch` writes a BLAKE3-checksummed `Prepared` WAL entry (`sync_all`) before modifying target files and supports recovery (`sympatch recover` / `sympatch_recover`) for partial mid-batch crashes. On ordinary filesystems without kernel-level multi-file atomic rename, multi-file visibility during commit is crash-recoverable (rollback or promote on recovery), not hardware-atomic across files simultaneously.
3. **Hook Policy Scope**: `SYMPATCH_HOOK_POLICY=strict` denies unvalidated edits passing through the `PreToolUse` hook (e.g., files over `SYMPATCH_MAX_FILE_BYTES`), but cannot intercept edits executed outside the agent's hook path (such as shell scripts).
