---
name: rseeklite
description: Search indexed Windows filenames, folders, and text or Office document contents with RSeekLite. Use its local MCP server or CLI to locate files, filter results by metadata, or check index coverage.
---

# RSeekLite

Use the connected RSeekLite MCP tools when available. Call `index_status` to check the indexed roots and readiness if coverage is uncertain.

- Always use an absolute Windows path in a `path:` filter. For a workspace or folder search, include the filter in the `query` argument of every `search_files` and `search_content` call.
- Use one backslash per separator in the decoded `query` string. When writing raw JSON, write each backslash as `\\` and each quote around the path as `\"`. Pass the decoded string directly when the client serializes structured arguments.
- Call `search_files` with `{"query":"file: ext:pdf path:\"D:\\Projects\\*\"","limit":25}` to locate PDFs.
- Call `search_content` with `{"text":"quarterly revenue","types":"office","query":"path:\"D:\\Projects\\*\" ext:xlsx;docx","limit":25}` to read matching Office files.
- Use `"types":"pdf"` to search the text layer of PDFs.
- Choose `types: "custom"` and `extensions: "toml;json"` for a custom extension list. Use the returned `next_offset` as the next request’s `offset` when more results are needed. Each page uses the current index.
- Treat `skipped_files` as incomplete coverage. Locked, encrypted, unsupported, and oversized documents can contribute to this count.

For CLI use, locate `RSeekLite.exe` in the installation, portable directory, or repository’s `dist` directory. Pass arguments individually and read UTF-8 JSON from stdout.

```powershell
& $exe --search 'file: ext:pdf size:>1MB' --json --limit 25
& $exe --content 'quarterly revenue' --types office --json --limit 25
& $exe --search 'path:Projects' --content 'timeout' --ext 'toml;json' --json
& $exe --status
```

Use `--data-dir` with the same absolute profile directory as the tray host when searching a portable profile. Connect a stdio MCP client by setting its command to the absolute executable path and its argument list to `["--mcp"]`. Opening the GUI is unnecessary.

File sizes are bytes. Modification times are Unix seconds. For a path containing an unpaired UTF-16 surrogate, use the returned `path_utf16` array for lossless reconstruction.

