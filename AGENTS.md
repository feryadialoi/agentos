# Coding Rules

Read `docs/wiki/INDEX.md` first, then the page for the feature you touch, and update that page when behaviour changes (see `docs/wiki/CONVENTIONS.md`).

## File editing

- Always use the edit tool to modify code. Do not substitute it with tricks like appending a buffer/string via a Python script, or piping text through `sed`, `awk`, `echo >>`, or similar shell workarounds.
- These workarounds bypass exact-match verification, don't respect the file's exact context, and are considered inelegant cheating. If an edit fails, fix the match (read the file, adjust context) rather than scripting around it.
- Use the write tool only for creating new files or fully replacing a file's content.
