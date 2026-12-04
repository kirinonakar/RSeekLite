---
name: rseeklite
description: Search indexed Windows filenames, folders, and text or Office document contents with RSeekLite. Use its local MCP server or CLI to locate files, filter results by metadata, or check index coverage.
---

# RSeekLite

Use the connected RSeekLite MCP tools when available. Call `index_status` to check the indexed roots and readiness if coverage is uncertain.

- For a workspace or folder search, pass its absolute Windows directory in `folder` when starting `search_files` or `search_content`. The folder scopes every branch of the query. Escape each backslash once when writing raw JSON.
- Call `search_files` with `{"folder":"D:\\Projects","query":"file: ext:pdf dm:today","limit":25}` to locate PDFs modified today.
- Call `search_content` with `{"folder":"D:\\Projects","text":"quarterly revenue","types":"office","query":"ext:xlsx;docx dc:>=yesterday","limit":25}` to search the contents of Office files created yesterday or later.
- Use `"types":"pdf"` to search the text layer of PDFs.
- Choose `types: "custom"` and `extensions: "toml;json"` for a custom extension list.
- For multiple pages, pass `"paginate": true` on the first request, then pass `next_cursor` as `cursor` with an optional `limit` to the same tool. The cursor reuses the original index snapshot and expires after two minutes of inactivity. Restart the search if it expires. The final page reports `truncated: true` if the snapshot reaches its capacity.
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
| `ㅎㄱ` or `initial:ㅎㄱ` | Consecutive Hangul initials in a filename, such as 한글 and 한국 |
| `drive:D` | Entries on drive D |
| `size:>=10MB` | Entries at least 10 MiB in size |
| `hidden:no` or `system:yes` | Entries without the Windows Hidden attribute or with the System attribute, respectively |

Dates use the local calendar. Both `dc:` and `dm:` accept `YYYY-MM-DD`, `today`, or `yesterday`, optionally preceded by `=`, `>`, `>=`, `<`, or `<=`. A bare date or `=` matches the whole day. `>=` and `<=` include that day. The same comparison operators apply to `size:`. Sizes default to bytes, and `KB`, `MB`, `GB`, and `TB` use powers of 1024.

Plain terms match filenames. Double quotes keep spaces together, and `*` and `?` are wildcards. Spaces or `AND` require all terms, `OR` or `|` matches either group, and `!` or `NOT` excludes a term. Use `path:` to match path text or wildcards.

For filename relevance, pass `"sort":"relevance"` in MCP or `--sort relevance` on the CLI. Exact names and stems rank ahead of prefixes, whole words, and other substrings.

## CLI

For CLI use, locate `RSeekLite.exe` in the installation, portable directory, or repository’s `dist` directory. Pass arguments individually and read UTF-8 JSON from stdout.

```powershell
& $exe --search 'file: ext:pdf size:>1MB' --json --limit 25
& $exe --content 'quarterly revenue' --types office --json --limit 25
& $exe --search 'file:' --folder 'D:\Projects' --content 'timeout' --ext 'toml;json' --json
& $exe --status
```

Use `--data-dir` with the same absolute profile directory as the tray host when searching a portable profile. Connect a stdio MCP client by setting its command to the absolute executable path and its argument list to `["--mcp"]`. Opening the GUI is unnecessary.

File sizes are bytes. Modification times are Unix seconds. For a path containing an unpaired UTF-16 surrogate, use the returned `path_utf16` array for lossless reconstruction.

