---
name: rseeklite
description: Search indexed Windows filenames, folders, and text or Office document contents with RSeekLite. Use its local MCP server or the CLI (rsl.exe) to locate files, filter results by metadata, or check index coverage.
---

# RSeekLite

Use the connected RSeekLite MCP tools when available. Call `index_status` to check indexed roots and `index_available`. Check `host_running` and `last_updated` when recency matters. The server can query a saved index while the tray is stopped.

- For a workspace or folder search, pass its absolute Windows directory in `folder` when starting `search_files` or `search_content`. The folder scopes every branch of the query. Escape each backslash once when writing raw JSON.
- Call `search_files` with `{"folder":"D:\\Projects","query":"file: ext:pdf dm:today","limit":25}` to locate PDFs modified today.
- Call `search_files` with `{"folder":"D:\\Projects","query":"tip.txt dm:2026-01-01..2026-10-12"}` to include both local dates in the modification range.
- Omit `types` in `search_content` to search all supported formats, including plain text, Office documents, and PDF text layers.
- Call `search_content` with `{"folder":"D:\\Projects","text":"quarterly revenue","query":"ext:xlsx;docx dc:>=yesterday","limit":25}` to search the contents of XLSX and DOCX files created yesterday or later.
- Pass `"rg":true` to `search_content` to treat `text` as a line-by-line regular expression and return 1-based `line_number` and `text` in each file's `matches`; PDF matches also report `page`. Matching is case-insensitive by default; use `"case_sensitive":true` for a case-sensitive match. Set `"fixed":true` with `"rg":true` to match `text` literally. `matches_truncated` marks omitted lines and a line's `truncated` field marks shortened text.
- For `rg` results, `match_start` and `match_end` give the first match's zero-based UTF-8 byte range in the original line, with an exclusive end. Subtract `preview_start` (default 0) to locate the match within `text`. `byte_offset` points to the match in the decoded or extracted UTF-8 text and excludes any leading BOM. A truncated preview can contain only part of a long match.
- Use `"types":"pdf"` to search the text layer of PDFs.
- Choose `types: "custom"` and `extensions: "toml;json"` for a custom extension list.
- For long searches, pass `"paginate": true` on the first request. Pages wait up to about two seconds and may be partial or empty. Pass `next_cursor` as `cursor` with an optional `limit` to the same tool until `next_cursor` is null. An empty page may repeat the cursor. The cursor reuses the original index snapshot and expires after two minutes of inactivity. The final page reports `truncated: true` if the snapshot reaches its capacity.
- For early matches, start `search_content` with `"paginate":true,"as_completed":true` and omit sorting options. Keep using the cursor because file order follows completion. If you stop early, pass the latest non-null `next_cursor` to `close_search` as `cursor`.
- Prefer `structuredContent` when available. Treat `skipped_files` as incomplete coverage. The total includes `timed_out_files`. Locked, encrypted, unsupported, and oversized documents can contribute to this count.

## Search query options

Use these options in the `query` argument of `search_files` or `search_content`. The `text` argument of `search_content` defaults to literal matching.

| Option | Matches |
| --- | --- |
| `dc:today` | Entries created today |
| `dm:yesterday` | Entries last modified yesterday |
| `date-modified:2026-01` | Entries last modified in January 2026 |
| `dc:2026-01-01..2026-10-12` | Created within the inclusive range |
| `da:7days` | Last accessed in the past seven days |
| `file:` or `folder:` | Files only or folders only |
| `ext:pdf;docx` | Files with any listed extension |
| `ㅎㄱ` or `initial:ㅎㄱ` | Consecutive Hangul initials in a filename, such as 한글 and 한국 |
| `drive:D` | Entries on drive D |
| `size:1MB..10MB` | A size range with binary units |
| `attr:hs` | Both Hidden and System attributes |
| `hidden:no` or `system:yes` | Entries without the Windows Hidden attribute or with the System attribute, respectively |
| `parent:"D:\Projects"` | Direct children. Use `ancestor:` for all descendants |
| `whole:tip.txt` or `case:stem:Readme` | Exact filename or case-sensitive match on the stem |
| `regex:^tip[0-9]+[.]txt$` | Filename regular expression |
| `ext:txt content:"release notes"` | Text within TXT files |
| `width:1920..3840` | Image width when Windows provides the property |

Use the local calendar for dates. Supply `YYYY-MM-DD`, `YYYY-MM`, `YYYY`, `today`, `yesterday`, `thismonth`, or `thisyear`. Use `..` for an inclusive range, `;` for alternatives, or `=`, `!=`, `>`, `>=`, `<`, and `<=` for comparisons. Use `date-created:` and `date-modified:` as aliases for `dc:` and `dm:`. Sizes default to bytes, and `KB`, `MB`, `GB`, and `TB` use powers of 1024.

Match filenames with plain terms, use double quotes to keep spaces together, and use `*` or `?` as wildcards. Combine terms with spaces or `AND`. Use `|` for OR and `!` or `NOT` for exclusion. `|` binds before spaces. Use `< >` to group terms explicitly, as in `<report draft>|receipt`. Use `path:` to match the full path.

For filename relevance, pass `"sort":"relevance"` in MCP or `--sort relevance` on the CLI. Exact names and stems rank ahead of prefixes, whole words, and other substrings.

## CLI

Use the first `rsl.exe` found on `PATH`. If it is absent from `PATH`, look for it alongside `RSeekLite.exe` in the installation, portable directory, or repository’s `dist` directory. Pass arguments individually and read UTF-8 JSON from stdout.

```powershell
$exe = Get-Command rsl.exe -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty Source
```

After resolving `$exe`, run the needed command.

```powershell
& $exe --search 'file: ext:pdf size:>1MB' --json --limit 25
& $exe --search 'tip.txt dm:2026-01-01..2026-10-12' --json
& $exe --content 'quarterly revenue' --types office --json --limit 25
& $exe --content '^(ERROR|WARN)\b' --rg --ext log --folder 'D:\Projects'
& $exe --content 'ERROR [0-9]+' --rg -F --ext log --folder 'D:\Projects'
& $exe 'timeout' --folder 'D:\Projects' -C 2 -g '*.log' -g '!debug.log'
& $exe -s 'Foo' src tests -g '*.rs' --json
& $exe -S 'timeout' 'src\main.rs' --json
& $exe 'ERROR [0-9]+' --ext log
& $exe --search 'file:' --folder 'D:\Projects' --content 'timeout' --ext 'toml;json' --json
& $exe --status
```

Use `--data-dir` with the same absolute profile directory as the tray host when searching a portable profile. Connect a stdio MCP client by setting its command to the full path of `RSeekLite.exe` and its argument list to `["--mcp"]`. Opening the GUI is unnecessary. The `rsl.exe` launcher forwards the same arguments, so `rsl.exe --mcp` behaves identically.

Use `["--mcp", "--allow-root", "D:\\Projects"]` with `RSeekLite.exe` to restrict the server to an existing directory and its descendants.

**Case sensitivity differs from ripgrep.** `rsl` ignores case by default. When translating a default case-sensitive `rg` command, pass `-s` (`--case-sensitive` or `--case`). Use `-i` to ignore case explicitly or `-S` (`--smart-case`) to match case for uppercase literals. The last case flag wins.

Use `rsl PATTERN [PATH ...]` as shorthand for `rsl --content PATTERN --rg [PATH ...]`. Pass one or more files or directories after the pattern, or use `--folder DIRECTORY`. Pass `.` to search the current directory when the host might redirect stdin. Without a path, a standalone pattern searches a pipe or redirected file if present and otherwise searches the current directory. Use `-` as the sole input to read stdin explicitly. Use `--global` alone to search the whole index. Omit `--types` to search all supported file formats.

For all CLI searches, including `--search` and `--content`, check `$LASTEXITCODE` in PowerShell. Code `0` means a match, `1` is a normal empty result, and `2` signals an error. An implicit current-folder search in `--rg` mode returns `2` if no files qualify for scanning. In `--rg` mode, use `-q` or `--quiet` to stop on the first match with no stdout, even with `--json`. Stdin searches print matching text directly and use `<stdin>` for the JSON path.

With `--rg`, plain file output prints each path above its `line:text` matches, keeps 100 characters around the match with `...` for omitted text, and colors the output on a terminal. Add `--json` for one record per file with `matches`. Patterns are regular expressions by default. Add `-F` or `--fixed-strings` to match a literal string. PDF matches show page numbers, and Office line numbers refer to extracted text.

In `--rg` mode, folders outside the index are searched in parallel. Use `--sort name` for a stable filename order. Both search paths honor `.ignore`, `.rgignore` and Git repository ignore rules. Use `--hidden` to include hidden entries and `--no-ignore` to disable ignore files. Repeat `-g GLOB` or `-g '!GLOB'` to filter paths. Use `-w` for whole words, `-l` for paths, `-c` for counts, `-v` for nonmatching lines, `-o` for individual matches and `-A NUM`, `-B NUM` or `-C NUM` for context lines, marked with `"context":true` in JSON.

File sizes are bytes. Modification times are Unix seconds. For a path containing an unpaired UTF-16 surrogate, use the returned `path_utf16` array for lossless reconstruction.
