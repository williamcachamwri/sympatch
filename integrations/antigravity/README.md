# SymPatch for Antigravity

Use the built-in file tools for normal edits. Antigravity performs the write. SymPatch checks supported edits and records undo only when a successful post event matches the expected content. Native reads remain available.

Only Antigravity renders the file summary and any line counts. The plugin does not inject chat messages or create separate diff files.

When neither a project nor a destination is selected, the plugin rule asks the agent to create user-requested code under `~/.gemini/antigravity/scratch/<conversation-id>/`. The separate `brain/<conversation-id>/scratch/` directory stores temporary work. In the tested Antigravity build, edits there omit the native `fileDiff` field. Hooks never redirect paths or copy files to change the display.

The optional MCP tools are available for explicit advanced requests. These calls appear as MCP activity in Antigravity. They do not generate native edit cards.

To upgrade on Windows, build the release binary in the SymPatch repository and run scripts/install-antigravity.ps1. The installer prints the executable and configuration backup paths.
