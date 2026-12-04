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

Enable **File contents** to search document text. RSeekLite reads file contents on demand and indexes filenames and metadata.

## CLI

```powershell
.\RSeekLite.exe --search 'ext:pdf' --folder 'D:\Projects' --limit 100 --json
.\RSeekLite.exe --content 'quarterly revenue' --types office --json
```

## MCP

Start the local stdio server with `RSeekLite.exe --mcp` or copy the client configuration from **Tools → MCP…**.

Use `search_files` for names and metadata, `search_content` for literal text inside files, and `index_status` to check indexed roots. Both search tools accept an absolute Windows directory in `folder` to search its descendants and filename or metadata filters in `query`. Use `dc:` for creation dates and `dm:` for modification dates.

[MCP configuration](REFERENCE.md#mcp-and-agent-skill) · [Agent skill](skills/rseeklite/SKILL.md)

## Build

Requires stable Rust, the x64 MSVC toolchain, and the Windows SDK.

```powershell
cargo build --release --locked
```

## Documentation & License

[User and technical reference](REFERENCE.md) · [GPL-3.0-only](LICENSE)
