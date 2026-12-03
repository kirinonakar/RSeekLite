# RSeekLite

Fast, lightweight Windows file search built with Rust and Slint, designed for minimal idle memory usage.

![RSeekLite screenshot](screenshot.png)

## Features

- Indexed filename and path search with live updates and optional NTFS USN journal support.
- Low-memory system tray with a global search hotkey.
- On-demand content search in text, source code, Office (DOC/DOCX, XLS/XLSX, PPT/PPTX), HWP/HWPX, OpenDocument (ODT/ODS/ODP), and PDF files with a text layer.
- Regex, Boolean operators, metadata filters, folder scopes, saved searches, and TSV export.
- Windows Explorer context menus, English/Korean UI, and light/dark themes.
- CLI with JSON output and a built-in read-only MCP server for AI agents.
- No telemetry or ads.

## Download

You can download the latest version from the [Releases Page](https://github.com/kirinonakar/RSeekLite/releases).

Run the application to build the index. Standard indexing requires no administrator rights. Press **Ctrl+Alt+Space** to open search and **Esc** to return to the tray.

## Search examples

| Query | Matches |
|---|---|
| `ext:pdf` | PDF files |
| `ext:jpg;png;webp` | Multiple extensions |
| `report !draft` | Report, excluding draft |
| `invoice OR receipt` | Either term |
| `path:"My Documents" drive:D` | Path and drive |
| `size:>100MB dm:today` | Large files modified today |

Enable **File contents** to search document text. Only filenames and metadata are indexed.

## Performance

- **2.60 MiB** tray private working set (3.38 MiB private bytes; 15.78 MiB total working set).
- **69–131 ms** search window activation.
- **234.5 MB** index for 3.38 million entries.

Filename search benchmark:

| Indexed entries | Cold | Warm |
|---:|---:|---:|
| 1 million | 126.44 ms | 1.69 ms |
| 10 million | 1,372.21 ms | 58.84 ms |
| 30 million | 5,775.80 ms | 459.66 ms |

Measured on Windows 11 x64, i5-13600K, ~64 GiB RAM. Tray memory and activation use a separate 1,024-file fixture without the NTFS service. Search timings use synthetic entries and exclude path formatting and display.

[Full benchmarks](benchmarks) · [Methodology](REFERENCE.md#measurements)

## CLI

```powershell
.\RSeekLite.exe --search 'ext:pdf' --limit 100 --json
.\RSeekLite.exe --content 'quarterly revenue' --types office --json
```

## MCP

Start the local stdio server with `RSeekLite.exe --mcp` or copy the client configuration from **Tools → MCP…**.

Tools: `search_files`, `search_content`, `index_status`.

[MCP configuration](REFERENCE.md#mcp-and-agent-skill) · [Agent skill](skills/rseeklite/SKILL.md)

## Build

Requires stable Rust, the x64 MSVC toolchain, and the Windows SDK.

```powershell
cargo build --release --locked
```

## Documentation & License

[User and technical reference](REFERENCE.md) · [GPL-3.0-only](LICENSE)