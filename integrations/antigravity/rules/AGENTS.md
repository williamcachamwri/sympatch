# SymPatch

Use Antigravity's native file tools in every chat. SymPatch runs automatically on native edits through PreToolUse and PostToolUse.

## Where to put code

* Honor the user's chosen directory and edit existing files in place. Otherwise use the active workspace for new code.
* With no workspace and no chosen directory, put new code the user asks for (including a single demo or test file) in `~/.gemini/antigravity/scratch/<conversation-id>/`. Replace `<conversation-id>` with the current ID from the artifact directory. Use the same absolute path for creation, edits, checks and links. Create only the files requested.
* The conversation's `brain/<conversation-id>/scratch/` is for temporary working files. Antigravity omits native diff counts there. Keep artifacts and internal scratch work there as usual. Do not move existing files to get counts.

## File tools

* Read with read_file or view_file. For routine work, skip MCP schema and skill discovery.
* Make actual changes with edit_file on existing files and write_file on new files, or the equivalent built-in file tools. Use these for multi-file tasks too. Leave the native Created and Edited rows to Antigravity. Do not add duplicate change badges or simulated diff counters. On rejection, re-read the file, correct the edit and retry with the native tool. Never bypass a rejection with a shell write.
* Reserve explicit SymPatch MCP calls for requested advanced operations such as dry-run previews, transaction undo or redo, atomic batches, or semantic renames. Return to native tools for ordinary changes. Never apply an edit twice.
