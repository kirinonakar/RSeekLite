# RSeekLite

Fast, lightweight Windows file search built with Rust and Slint, designed for minimal idle memory usage.

![RSeekLite screenshot](screenshot.png)

## Features

- Indexed filename and path search with live updates, configurable drive and name exclusions, and optional NTFS USN journal support.
- Low-memory system tray with a global search hotkey.
- On-demand content search in text, source code, Office (DOC/DOCX, XLS/XLSX, PPT/PPTX, RTF), HWP (2.00, 2.10, 3.00, and 5), HWPX, OpenDocument (ODT/ODS/ODP), and PDF files with a text layer. Repeat searches can reuse compressed document text.
- Regex, Boolean operators, creation and modification date filters, folder scopes, saved filters, and TSV export.
- Folder-scoped search from File Explorer, an English and Korean UI, and light and dark themes.
- CLI with JSON output and a read-only MCP server that describes query syntax to clients.
- No telemetry or ads.

## Download

You can download the latest version from the [Releases Page](https://github.com/kirinonakar/RSeekLite/releases).

Run the application to build the index. Standard indexing requires no administrator rights. Press **Ctrl+Alt+Space** to open search and **Esc** to return to the tray.

To search an indexed folder from File Explorer, enable **Add File Explorer context menu** in **Tools → Settings → Behavior** and save. Right-click the folder and choose **Search with RSeekLite**.

## Search examples

| Query | Matches |
|---|---|
| `ext:pdf` | PDF files |
| `ext:jpg;png;webp` | Multiple extensions |
| `report !draft` | Report, excluding draft |
| `invoice OR receipt` | Either term |
| `path:"My Documents" drive:D` | Path and drive |
| `size:>100MB dm:today` | Large files modified today |
| `tip.txt dm:2026-01-01..2026-10-12` | `tip.txt` modified within the range, including both dates |
| `file: ext:pdf dc:>=yesterday` | PDFs created yesterday or later |
| `report <draft\|final> !old` | Reports containing draft or final and excluding old |
| `ext:txt content:"release notes"` | TXT files containing the phrase |

Enable **File contents** to search document text. Matching files start collapsed. Select the arrow before a filename to load and display its matching lines, then select it again to collapse them. RSeekLite reads file contents on demand and indexes filenames and metadata.

## CLI

Use `RSeekLite-cli.exe` in CMD and PowerShell. It runs the copy of `RSeekLite.exe` in the same directory and uses the same index and settings as the desktop app. Keep both executables together when using the portable distribution.

Run `RSeekLite-cli.exe` without arguments to display help.

```powershell
.\RSeekLite-cli.exe --search 'ext:pdf' --json | ConvertFrom-Json | Select-Object -ExpandProperty path
.\RSeekLite-cli.exe --search 'ext:pdf' --json > results.json
.\RSeekLite-cli.exe --search 'ext:pdf' >> paths.txt 2> errors.txt
.\RSeekLite-cli.exe --status > status.log 2>&1
.\RSeekLite-cli.exe --content '^(ERROR|WARN)\b' --rg --folder 'D:\Projects' --ext log
```

```bat
chcp 65001 >nul
.\RSeekLite-cli.exe --search "ext:pdf" | findstr /i "report"
.\RSeekLite-cli.exe --search "ext:pdf" --json > results.json
.\RSeekLite-cli.exe --search "ext:pdf" >> paths.txt 2> errors.txt
.\RSeekLite-cli.exe --status > status.log 2>&1
```

RSeekLite writes UTF-8 to a pipe. In PowerShell sessions that use another console encoding, run `[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)` before piping filenames or JSON with non-ASCII text.

`--rg` searches each line with a regular expression and prints `path:line:text`. Add `--ignore-case` (`-i`) to ignore case, or `--json` to include `matches` with `line_number` and `text` on each matching file. It searches the entire line and returns up to 256 KiB of its text, marking shortened lines with `…` in plain output and `truncated: true` in JSON. `--limit` counts files. For Office and PDF, line numbers refer to the extracted text.

Content searches default to `--types all`, including plain text, Office documents, and PDFs with a text layer. Use `--types text`, `office`, or `pdf`, or pass an extension list with `--ext` to narrow the search.

## MCP

Start the local stdio server with `RSeekLite.exe --mcp` or copy the client configuration from **Tools → MCP…**. Add `--allow-root "D:\Projects"` to restrict the server to that directory and its descendants.

To replay newline-delimited MCP requests from a file, use `RSeekLite-cli.exe --mcp < requests.jsonl > responses.jsonl` in CMD or `Get-Content requests.jsonl | .\RSeekLite-cli.exe --mcp > responses.jsonl` in PowerShell.

Use `search_files` for names and metadata, `search_content` for text inside files, and `index_status` to check indexed roots. Both search tools accept an absolute Windows directory in `folder` to search its descendants and filename or metadata filters in `query`. Use `dc:` for creation dates and `dm:` for modification dates.

For long searches, start with `"paginate":true` and follow `next_cursor` until it is null, including after an empty page. `index_status` distinguishes a readable index from a running tray host and reports the last index update in UTC.

Omit `types` in `search_content` to search all supported formats, including plain text, Office documents, and PDF text layers.

Pass `{"text":"^(ERROR|WARN)\\b","rg":true,"types":"custom","extensions":"log"}` to `search_content` for case-sensitive regex matching by line. Use `"case_sensitive":false` to ignore case. Each file includes `matches` with 1-based `line_number` and `text`. MCP returns up to 100 matches per file, with at most 4 KiB per line and 48 KiB of line text per file. `matches_truncated` marks omitted lines, and a line's `truncated` field marks shortened text. Cursor pagination counts files.

[MCP configuration](REFERENCE.md#mcp-and-agent-skill) · [Agent skill](skills/rseeklite/SKILL.md)

## Build

Requires stable Rust, the x64 MSVC toolchain, and the Windows SDK.

```powershell
cargo build --release --locked
```

## Documentation & License

[User and technical reference](REFERENCE.md) · [GPL-3.0-only](LICENSE)
