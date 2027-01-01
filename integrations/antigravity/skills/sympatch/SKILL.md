---
name: sympatch
description: Use only for explicit SymPatch MCP requests such as transaction recovery, atomic batches, dry-run previews and semantic renames.
---

Ordinary reads, edits and file creation use Antigravity's native read_file, edit_file and write_file. SymPatch checks native edits automatically. Do not send a second write through MCP.

For an explicit MCP task, read current hashes via sympatch_outline or sympatch_read. Use the exact qualified symbol name with #ordinal for ambiguous results. Pass absolute paths in the path field.

Use sympatch_patch with path, base_file_hash and an ops array. For a symbol change, include op, symbol, content and expected_symbol_hash. To replace a raw range use replace_lines with inclusive 1-based start_line, end_line and content. For new files use create_file. Group related files in sympatch_batch. Retry a conflict only after reading fresh content.

Preview project renames and inspect completeness. Structural matches can include unrelated names. Use semantic mode with a file and 1-based line and UTF-16 column where a language server is available. Run relevant tests. Use sympatch_undo with a specific undo_id when authorized to revert.
