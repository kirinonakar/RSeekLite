# RSeekLite

**Fast file search. Minimal memory. Powered by Rust.**

A lightweight, high-speed Windows file search utility written in Rust and Slint, designed to minimize idle memory usage.

![screenshot](screenshot.png)

## Getting started

Download **RSeekLite.exe** for portable use or **RSeekLite-Setup-x64.exe** for a per-user installation on Windows 11 x64. Start the application as your normal Windows user. The first run indexes accessible files and folders on connected drives. In **Tools → Settings → Index**, choose which drives to exclude and separate excluded paths with `|`. Folder names can contain spaces, and paths copied with surrounding quotes can be pasted directly.

The window opens with an empty result table. Type a filename or turn on **File contents** and enter a phrase. Double-click a name to open the item. Double-click the **Path** column to open its containing folder. **Open location** selects the item in Explorer. Right-click a result for its Windows Shell menu.

Double-click the tray icon or press **Ctrl+Alt+Space** to open search. Closing the window or pressing Esc returns to the tray by default. **Start in tray at sign-in** registers the executable under the current user's Windows startup settings. The language follows the user's preferred Windows display language, selecting Korean on Korean Windows and English otherwise. Settings include explicit English and Korean choices, system/light/dark themes, and a themed application menu and title bar.

**Tools → Settings** has five tabs for Index, Drives, Appearance, Behavior, and Performance. The Drives tab displays the exclusion checkboxes in a grid. In **Appearance**, choose an installed font. **Automatic** uses Noto Sans CJK JP when available and falls back to Segoe UI. **Save settings** and **Back** stay visible below every tab.

In **Index**, select individual development folders to exclude from every indexed location. Each option starts unchecked. Saving a change rebuilds the index. The match uses the exact folder name, ignoring case, and excludes everything inside it.

## Searching

| Expression | Matches |
|---|---|
| `report` | A filename containing the term |
| `*.pdf` or `ext:pdf` | PDF files |
| `ext:jpg;png;webp` | Any listed extension |
| `folder: project` | Folders containing project |
| `file: report !draft` | Files containing report and excluding draft |
| `invoice OR receipt` | Either term |
| `path:"My Documents" drive:D` | Paths on the selected drive |
| `size:>100MB dm:today` | Files over 100 MiB modified today |
| `dc:>=2026-01-01 hidden:false` | Visible entries created on or after the local date |

Space-separated terms use AND. Use double quotes for spaces, `!` or `NOT` for negation, and `|` or `OR` for alternatives. Date filters accept local calendar dates, today, and yesterday. Size suffixes use powers of 1024. Regex mode treats the filename input as a single regular expression.

Select any combination of **Files**, **Folders**, **Text**, **Office**, **PDF**, and **Custom**. Results can match any selected type. **Files** includes every file type, and **All** clears the type selection. Text, Office, PDF, and Custom can work with an empty filename field. For **Custom**, enter extensions such as `md;log;toml`.

Enable **Exclude dev folders** to hide folders named `venv`, `.venv`, `node_modules`, `.git`, `dist`, `obj`, `bin`, `build`, `target`, `__pycache__`, `.next`, `.nuxt`, `.gradle`, and `.vs` and their contents from search results.

Enable **Exclude hidden files** to omit entries with the Windows Hidden attribute.

Click **Search in folder…** beside the search field to limit filename and content searches to indexed entries in the selected folder and its subfolders. Use **Clear** beside the folder path to search all indexed locations again. **Save filter** captures the filename and content queries, the folder scope, the file types and custom extensions, and the search options. Selecting an entry in **Saved filters** restores its search criteria and reruns the search. Older entries restore the filename query they originally saved.

Hover over a truncated filename or path to read the full text. Click a column header to sort and drag its edge to resize. Columns, sort order and window geometry are saved. Use Ctrl-click or Shift-click for multiple selection, Ctrl+A in the results for all matches, and **Edit** to copy names or paths. Export writes the ordered results to UTF-8 TSV.

### Searching inside files

Enable **File contents** and enter a phrase. The type checkboxes and filename input narrow candidates before files are opened. Leaving the type selection empty searches the built-in text, Office, and PDF formats. Content matching uses literal text with the current case and whole-word settings.

- Text presets include plain text, Markdown, logs, JSON, TOML, YAML, tabular data, markup, and common source files. Text is decoded in chunks with overlap for matches spanning a buffer boundary.
- Detection checks byte-order marks, UTF-16 byte patterns, declared HTML/XML encodings, JIS escape sequences, UTF-8 validity, and legacy decoding candidates. It supports UTF-8, UTF-16, UTF-32 with a BOM, Windows-949, Shift-JIS, ISO-2022-JP, Johab, GB18030, Big5, and a Western single-byte fallback. Short unmarked byte sequences can be ambiguous.
- Built-in readers extract text from DOCX/DOCM, XLSX/XLSM, PPTX/PPTM, Word 97–2003 DOC files, BIFF8 XLS files, binary PPT files, HWP 5, HWPX, ODT, ODS, and ODP. Text in adjacent formatting runs is joined. Spreadsheet readers resolve referenced shared strings. Numbers are searched using stored or cached values.
- Built-in PDF search reads the page text layer, including Unicode font mappings. Image-only scans require a text layer from OCR. The PDF reader accepts files up to 1 GiB and handles PDFs that open without a password.
- The application opens documents with the current user's permissions. Office, external converters and preview handlers are unnecessary. Limits are 512 MiB per Office container, 48 MiB per decoded part and 128 MiB of decoded parts per document. Unreadable or unsupported candidates are counted as skipped.
- File contents are read on demand. The persistent index stores filenames and metadata. The program performs no telemetry or advertising requests. Selecting a network drive can generate normal file-sharing traffic.

## Command line

```powershell
.\RSeekLite.exe --search 'report.pdf' --json
.\RSeekLite.exe --search '*.hwp' --limit 100 --json
.\RSeekLite.exe --search 'ext:rs' --sort date --desc --json
.\RSeekLite.exe --content 'quarterly revenue' --types office --limit 30 --json
.\RSeekLite.exe --content 'quarterly revenue' --types pdf --limit 30 --json
.\RSeekLite.exe --search 'path:Projects' --content 'timeout' --ext 'toml;json' --json
.\RSeekLite.exe --status
.\RSeekLite.exe --reindex
.\RSeekLite.exe --tray
.\RSeekLite.exe --ui
.\RSeekLite.exe --hide
.\RSeekLite.exe --quit
```

CLI search reads a transactionally consistent snapshot of the active database directly. JSON results are UTF-8 arrays. Each object contains an ID, filename, full path, directory flag, optional byte size and optional Unix modification timestamp. A `path_utf16` array is included for paths with unpaired UTF-16 surrogates. Pass `--case`, `--word`, `--regex`, or `--path` to change filename matching. When calling the GUI-subsystem executable from an interactive PowerShell session, piping to `Out-Host` makes the shell wait for textual output.

Settings and the generation pointer live under `%LOCALAPPDATA%\RSeekLite`. Supply `--data-dir D:\Portable\RSeekData` or set `RSEEKLITE_HOME` for a portable profile. Apply the same profile to tray, CLI and MCP processes. **Tools → Settings → Index** shows the current **Index folder**. Use **Open** to view it in File Explorer, or **Browse…** and **Save settings** to change it. Use a user-private location for the database and search history. `--reindex --root D:\Projects` saves an explicit folder scope and builds it synchronously.

## NTFS indexing and the optional Windows service

| Mode | Startup | Changes |
|---|---|---|
| Standard user | Enumerate accessible names and metadata in batches | Windows directory notifications, startup reconciliation and a timed fallback for unavailable watches |
| Service | Capture the USN checkpoint, then use the same batched directory scan | Replay changes made during the scan and while the tray was closed |
| One-shot elevated indexer | Obtain the USN checkpoint through a temporary broker after elevation | Replay changes made during construction before publishing the generation |

```powershell
.\RSeekLite.exe --install-service
.\RSeekLite.exe --indexer
.\RSeekLite.exe --uninstall-service
```

Service installation is optional. It copies the binary to **Program Files\RSeekLite Service** and registers **RSeekLiteNTFS** with the Windows Service Control Manager. The service starts on demand and exits after two seconds without active requests. Installation and removal require UAC. The tray and search window run as the interactive user. Remove the optional service separately when removing the portable or installed application.

The service uses a local-only named pipe. Clients verify the server PID against the SCM. The service opens fixed-format volume device paths and impersonates the requesting client before resolving directories or listing their entries. It accepts a drive letter and journal cursor. The tray owns the on-disk index. The service never starts Slint.

Initial builds use FindFirstFileExW with large fetch and reuse the metadata returned with each name. The NTFS option captures a USN checkpoint before scanning a selected drive and replays subsequent changes. While the tray is running it follows directory notifications. Offline reconciliation uses the persisted checkpoint wherever the journal is available. Run **Install NTFS service** from the new version to update an older service binary. Volume identity and journal continuity are checked before replay. [Windows directory enumeration](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-findfirstfileexw) · [Microsoft change journal documentation](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-operations)

## Storage and memory

A Win32 tray host owns the hotkey, notification icon, watchers and writer. It prepares a reusable filename search file in the background. The search window maps the file on startup and applies changes from the same SQLite snapshot it uses for result details. Path-sorted searches reuse the saved path order. SQLite handles advanced searches and covers periods when a search file is being prepared. The status bar shows the total indexed entry count. Index updates that leave the current results unchanged keep the existing list and scroll position. After ten seconds in the tray the window releases its search workers, mappings and database handles. The search window process exits at that point by default. **Keep UI (seconds)** can retain the window process longer.

The application uses an application-specific SQLite schema with a statically linked engine, memory-mapped database pages, WAL transactions, parent IDs, losslessly stored native names and Unicode-aware search keys. The compact default omits the independent extension and trigram indexes. **Accelerate search (larger index)** enables both and can improve eligible queries. Existing indexes can be converted from their stored records when the configured scope and metadata match. [SQLite FTS5](https://www.sqlite.org/fts5.html)

Rebuilds create a new database and atomically replace the generation pointer after committing it. Live writes update individual entries and index terms in a transaction. Search results are spooled as 64-bit IDs. A custom Slint model requests visible pages and uses separate read and write handles for the result spool. Background refresh keeps unchanged rows and selection visible. Selecting all uses a compact selection representation.

The `.db` file is the SQLite index. The `.db.search-*` file is a disposable filename search cache. New cache files use transparent compression on volumes that support it, and Windows shows the reduction under **Size on disk**. Use `RSeekLite.exe --compact-index` to reclaim unused SQLite space after many deletions and prepare a fresh search cache from the stored records. The operation keeps the existing index available while it writes the compacted copy, so the index volume needs free space for that copy.

## MCP and agent skill

Start **RSeekLite.exe --mcp** as a local stdio server. It implements the MCP initialize handshake through protocol revision 2025-11-25. The server exposes three read-only tools. It does not start the tray or rebuild the database. [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)

Open **Tools → MCP…** to view and copy the JSON configuration with the running executable's full path and, when configured, the active portable data directory.

```json
{
  "mcpServers": {
    "rseeklite": {
      "command": "C:\\Tools\\RSeekLite\\RSeekLite.exe",
      "args": ["--mcp"]
    }
  }
}
```

| Tool | Example arguments |
|---|---|
| `search_files` | `{"query":"file: ext:pdf path:\"D:\\Projects\\*\"","limit":25}` |
| `search_content` | `{"text":"quarterly revenue","types":"office","query":"path:\"D:\\Projects\\*\" ext:xlsx;docx","limit":25}` |
| `index_status` | `{}` |

Use absolute Windows paths in MCP `path:` filters. For a workspace or folder search, include its `path:` filter in the `query` argument on every search call.

Use one backslash per separator in the decoded `query` string. When writing raw JSON, write each backslash as `\\` and each quote around the path as `\"`. Pass the decoded string directly when the client serializes structured arguments.

Search responses include results, elapsed time, the number of skipped candidates, and the next offset if available. The default page size is 50 and the maximum is 200. Separate pages observe the current index. Connect only clients intended to access the current user's local search results. The repository includes an English [agent skill](skills/rseeklite/SKILL.md).

## Measurements

On this machine, converting a copy of an existing 3,380,344-entry index to the compact format reduced the database from 415.1 MB to 234.5 MB. The new generation became available in 6.1 seconds, followed by offline reconciliation. On a separate 50,101-entry NTFS folder tree with matching metadata settings, two reindex runs took 461–466 ms with the previous release and 223–224 ms with the new compact default. The optional elevated service was absent from both measurements.

These measurements are from one Windows 11 Pro x64 machine with an Intel Core i5-13600K and approximately 64 GiB of RAM. The scale benchmark generated synthetic entries and used the production schema and search planner. The query was `report`, sorted by name. Timings below measure the first matching ID and completion of ID iteration. They exclude path formatting and display.

| Files | Cold first / complete (ms) | Warm first / complete (ms) |
|---:|---:|---:|
| 100,000 | 15.13 / 15.16 | 0.49 / 0.52 |
| 1,000,000 | 126.25 / 126.44 | 1.55 / 1.69 |
| 5,000,000 | 645.64 / 646.25 | 20.17 / 20.76 |
| 10,000,000 | 1,370.87 / 1,372.21 | 57.65 / 58.84 |
| 30,000,000 | 5,768.18 / 5,775.80 | 453.14 / 459.66 |

The cold trial used a fresh copy populated with Windows unbuffered I/O. Storage-controller caching and background OS activity were uncontrolled. The warm trial immediately repeated the query. Raw results include build time, index size, process memory, I/O counters, one- and two-character searches, regular expressions, paths, and large result sorts. [Benchmark records](benchmarks) · [Windows unbuffered copy](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-copyfileexa)

A separate test used a real folder tree with 1,024 files. Four tray activations displayed the empty window in 69–131 ms. A file creation became searchable in 229 ms, including the observation CLI invocation. At 120 seconds after closing the UI, the tray process used 2.60 MiB of private working set, 3.38 MiB of private bytes and 15.78 MiB of total working set. The service was absent. These numbers describe that folder scope. Service memory, an all-drive workload and extended soak behavior require separate measurements. Total working sets across processes can double-count shared pages.

For the same small fixture, the hidden software-rendered UI retained about 16.8 MiB of private bytes. The hidden OpenGL UI retained about 118.3 MiB. Twenty requested redraws took approximately 311–323 ms across these trials, including event-loop and refresh pacing. New profiles default to GPU (OpenGL) rendering with UI-process exit on hide. The logs also include object destruction and recreation. [Windows lifecycle measurements](benchmarks/windows.jsonl)

An isolated Everything 1.4.1.1027 instance and RSeekLite each indexed the same 1,024 files with sizes, creation dates, modification dates and attributes enabled. Both CLIs returned 176 paths for `report-5`. Median end-to-end CLI time was approximately 38 ms for Everything/ES and 79 ms for RSeekLite across five runs. These include launching the CLI and formatting output. [Comparison data](benchmarks/everything.jsonl)

## Build, test and distribute

```powershell
cargo test --release --locked
cargo build --release --locked
python scripts/check-content.py
python scripts/check-client.py
python scripts/measure-windows.py
.\scripts\package.ps1
```

Use stable Rust with the x64 MSVC toolchain and Windows SDK. Packaging uses Inno Setup 6. The Cargo target statically links the MSVC runtime. The release executable is **target/x86_64-pc-windows-msvc/release/RSeekLite.exe**. The packaging script creates the portable EXE, the per-user installer and SHA-256 checksums under **dist**.

The tests cover live file changes, index generations and corruption recovery, query semantics, Unicode preservation, cancellation, raw journal bounds, hard-link directory records, content extraction, language selection, caption state, settings layout, and the MCP handshake and tool calls. Elevated service installation, full-volume MFT/USN operation, manual Explorer interactions and long-running production use need additional Windows verification.

RSeekLite is distributed under **GPL-3.0-only**, including Slint's GPL option. Preserve the license, source availability and applicable third-party notices when redistributing. The release embeds notices from the locked Windows dependency graph and the MIT notice for code adapted from rdocs2md. Extract them with `RSeekLite.exe --licenses notices.zip`. [License](LICENSE) · [Slint licensing](https://slint.dev/get-started)
