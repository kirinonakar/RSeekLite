---
name: rseeklite
description: Search indexed Windows filenames, folders, and text or Office document contents with RSeekLite. Use its local MCP server or CLI to locate files, filter results by metadata, or check index coverage.
---

# RSeekLite

Use the connected RSeekLite MCP tools when available. Call `index_status` to check the indexed roots and readiness if coverage is uncertain.

- In MCP calls, always use an absolute Windows path in a `path:` filter. For a workspace or folder search, include the filter in the `query` argument of every `search_files` and `search_content` call.
- Use one backslash per separator in the decoded `query` string. When writing raw JSON, write each backslash as `\\` and each quote around the path as `\"`. Pass the decoded string directly when the client serializes structured arguments.
- Call `search_files` with `{"query":"file: ext:pdf path:\"D:\\Projects\\*\" dm:today","limit":25}` to locate PDFs modified today.
- Call `search_content` with `{"text":"quarterly revenue","types":"office","query":"path:\"D:\\Projects\\*\" ext:xlsx;docx dc:>=yesterday","limit":25}` to search the contents of Office files created yesterday or later.
- Use `"types":"pdf"` to search the text layer of PDFs.
- Choose `types: "custom"` and `extensions: "toml;json"` for a custom extension list. Use the returned `next_offset` as the next request’s `offset` when more results are needed. Each page uses the current index.
- Treat `skipped_files` as incomplete coverage. Locked, encrypted, unsupported, and oversized documents can contribute to this count.

## Search query options

Use these options in the `query` argument of `search_files` or `search_content`. For `search_content`, put the literal text to find inside files in `text`.

| Option | Matches |
| --- | --- |
| `dc:today` | Entries created today |
| `dm:yesterday` | Entries last modified yesterday |
| `dm:>=2026-01-01 dm:<2026-02-01` | Entries last modified in January 2026 |
| `file:` or `folder:` | Files only or folders only |
| `ext:pdf;docx` | Files with any listed extension |
| `drive:D` | Entries on drive D |
| `size:>=10MB` | Entries at least 10 MiB in size |
| `hidden:no` or `system:yes` | Entries without the Windows Hidden attribute or with the System attribute, respectively |

Dates use the local calendar. Both `dc:` and `dm:` accept `YYYY-MM-DD`, `today`, or `yesterday`, optionally preceded by `=`, `>`, `>=`, `<`, or `<=`. A bare date or `=` matches the whole day. `>=` and `<=` include that day. The same comparison operators apply to `size:`. Sizes default to bytes, and `KB`, `MB`, `GB`, and `TB` use powers of 1024.

Plain terms match filenames. Double quotes keep spaces together, and `*` and `?` are wildcards. Spaces or `AND` require all terms, `OR` or `|` matches either group, and `!` or `NOT` excludes a term. For a folder-scoped `OR` query, repeat the `path:` filter in each group.

## CLI

For CLI use, locate `RSeekLite.exe` in the installation, portable directory, or repository’s `dist` directory. Pass arguments individually and read UTF-8 JSON from stdout.

```powershell
& $exe --search 'file: ext:pdf size:>1MB' --json --limit 25
& $exe --content 'quarterly revenue' --types office --json --limit 25
& $exe --search 'path:Projects' --content 'timeout' --ext 'toml;json' --json
& $exe --status
```

Use `--data-dir` with the same absolute profile directory as the tray host when searching a portable profile. Connect a stdio MCP client by setting its command to the absolute executable path and its argument list to `["--mcp"]`. Opening the GUI is unnecessary.

File sizes are bytes. Modification times are Unix seconds. For a path containing an unpaired UTF-16 surrogate, use the returned `path_utf16` array for lossless reconstruction.

