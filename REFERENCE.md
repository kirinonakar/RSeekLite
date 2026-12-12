# RSeekLite Reference

[Back to README](README.md)

Detailed usage, implementation notes, benchmarks, and redistribution information.

[Desktop settings](#getting-started) · [Search syntax and formats](#searching) · [CLI](#command-line) · [NTFS indexing](#ntfs-indexing-and-the-optional-windows-service) · [Storage](#storage-and-memory) · [MCP](#mcp-and-agent-skill) · [Benchmarks](#measurements) · [Build and packaging](#build-test-and-distribute)

## Getting started

See [Getting started](README.md#getting-started) for the portable download and first run. The [packaging script](#build-test-and-distribute) can also produce **RSeekLite-Setup-x64.exe** for a per-user installation.

The window opens with an empty result table. Type a filename or turn on **File contents** and enter a phrase. Double-click a name to open the item. Double-click the **Path** column to open its containing folder. **Open location** selects the item in Explorer. Right-click a result for its Windows Shell menu.

Double-click the tray icon or press **Ctrl+Alt+Space** to open search. Closing the window or pressing Esc returns to the tray by default. **Start in tray at sign-in** registers the executable under the current user's Windows startup settings. The language follows the user's preferred Windows display language, selecting Korean on Korean Windows and English otherwise. Settings include explicit English and Korean choices, system/light/dark themes, and a themed application menu and title bar.

**Tools → Settings** has four tabs for **Index**, **Appearance**, **Behavior**, and **Performance**. **Save settings** and **Back** stay visible below every tab. In **Appearance**, choose an installed font. **Automatic** uses Noto Sans CJK JP when available and falls back to Segoe UI.

In **Index**, use **Index connected drives** and **Excluded drives** to control which drives are indexed. **Development folders to exclude** removes selected folders and their contents from the index wherever the exact folder name matches, ignoring ASCII letter case. Each option starts unchecked.

**Excluded paths/names** accepts absolute paths and exact file or folder names separated by `|`. For example, `"C:\My Temp" | temp | pagefile.sys` excludes the specified subtree and any entries named `temp` or `pagefile.sys` across all indexed locations. Names match at any depth, ignoring ASCII letter case, and an indexed root is skipped if any component matches an excluded name. Quoted paths copied from Explorer can be pasted directly. Name entries cannot contain `\`, `/`, or `:`. Saving changes to the indexing scope rebuilds the index.

In **Behavior**, enable **Add File Explorer context menu** and click **Save settings** to register the command for your Windows account. Right-click a folder in File Explorer and choose **Search with RSeekLite** (or **RSeekLite로 검색** in Korean). On Windows 11, look under **Show more options** if the command is in the classic menu. The search window opens scoped to that folder and its indexed subfolders. You can also open the same folder scope with `RSeekLite.exe --search-folder "D:\My Projects"`.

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
| `ㅎㄱ` or `initial:ㅎㄱ` | Filenames with consecutive Hangul initials, such as 한글 and 한국 |
| `size:>100MB dm:today` | Files over 100 MiB modified today |
| `dc:>=2026-01-01 hidden:false` | Entries created on or after the local date without the Hidden attribute |
| `dm:>=2026-01-01 dm:<2026-02-01` | Entries last modified in January 2026 |
| `tip.txt dm:2026-01-01..2026-10-12` | Entries with `tip.txt` in the name, including both dates |
| `file: ext:pdf dc:>=yesterday` | PDF files created yesterday or later |
| `dc:2026-01 da:7days` | Created in January 2026 and last accessed in the past seven days |
| `parent:"D:\Projects"` | Direct children of the folder. Use `ancestor:` for descendants |
| `size:1MB..10MB attr:a` | Size range and Archive attribute |
| `whole:tip.txt` or `case:stem:Readme` | Full filename or case-sensitive match on the stem |
| `width:1920..3840` | Image width reported by Windows |
| `ext:txt content:"release notes"` | TXT files containing the phrase |
| `ext:txt content:<release notes>` | TXT files containing both words |
| `file: system:yes` | Files with the Windows System attribute |

Spaces or `AND` require all terms. `!` or `NOT` excludes a term. `|` binds before spaces, so `report draft | final` requires `report` and either `draft` or `final`. Use `< >` to group terms explicitly. The textual `OR` alias keeps its lower precedence for saved queries. Use double quotes to keep spaces together and `*` or `?` for wildcards. Apply `regex:` to a single term, or turn on **Regex** to treat the filename query and the **File contents** query as regular expressions. **About → Help** lists the query syntax in the app.

Use `dc:` or `date-created:` for creation dates, `dm:` or `date-modified:` for modification dates, and `da:` or `date-accessed:` for access dates. Dates accept `YYYY-MM-DD`, `YYYY-MM`, `YYYY`, `today`, `yesterday`, `thisweek`, `thismonth`, `thisyear`, and rolling intervals such as `7days`. Day and month ranges use the local calendar and include the last day of the final period. Date and size filters accept `=`, `!=`, `>`, `>=`, `<`, and `<=`, with `..` for ranges and `;` for alternatives. Sizes default to bytes. `KB`, `MB`, `GB`, and `TB` use powers of 1024.

RSeekLite evaluates queries against its own index. Access dates and Windows document, media, and image properties are read from disk when available. Functions tied to Everything's own run history, index configuration, or window layout have no RSeekLite equivalent.

Select any combination of **Files**, **Folders**, **Text**, **Office**, **PDF**, and **Custom**. Results can match any selected type. **Files** includes every file type, and **All** clears the type selection. Text, Office, PDF, and Custom can work with an empty filename field. For **Custom**, enter extensions such as `md;log;toml`.

Enable **Skip dev folders** to hide folders named `venv`, `.venv`, `node_modules`, `.git`, `dist`, `obj`, `bin`, `build`, `target`, `__pycache__`, `.next`, `.nuxt`, `.gradle`, and `.vs` and their contents from search results.

Enable **Skip hidden** to omit entries with the Windows Hidden attribute.

Click **Search in folder…** beside the search field to limit filename and content searches to indexed entries in the selected folder and its subfolders. Use **Clear search folder** beside the folder path to search all indexed locations again. **Save filter** captures the filename and content queries, the folder scope, the file types and custom extensions, and the search options. Selecting an entry in **Saved filters** restores its search criteria and reruns the search. Older entries restore the filename query they originally saved.

Hover over a truncated filename or path to read the full text. Click a column header to sort and drag its edge to resize. Columns, sort order and window geometry are saved. Use Ctrl-click or Shift-click for multiple selection, Ctrl+A in the results for all matches, and **Edit** to copy names or paths. Export writes the ordered results to UTF-8 TSV.

### Searching inside files

Enable **File contents** and enter a phrase. The type checkboxes and filename input narrow candidates before files are opened. **All** searches supported documents and text files. **Text** includes plain text with uncommon extensions or no extension. Content matching uses literal text with the current case and whole-word settings, or a regular expression against each line when **Regex** is enabled. **Match case** and **Whole word** apply in both modes.

Cloud files participate in content searches when you select a folder or enter a filename or path keyword that narrows every branch of the query. RSeekLite skips files Windows marks offline or requiring recall, even in a narrowed search. Google Drive in streaming mode can fetch data during a narrowed search when its virtual drive reports the file as ordinary.

Matching files start collapsed. Select the arrow next to a filename to load and show its first 50 matching lines, or select the file and press **Space**. Use the same control to collapse it. Line numbers in Office and PDF results refer to the extracted text.

- Common binary extensions are excluded before opening the file. For unfamiliar extensions or files without an extension, the search checks the first read buffer for binary signatures and text encoding, then reuses that buffer for matching. Text is decoded in chunks with overlap for matches spanning a buffer boundary.
- Detection checks byte-order marks, UTF-16 byte patterns, declared HTML/XML encodings, JIS escape sequences, UTF-8 validity, and legacy decoding candidates. It supports UTF-8, UTF-16, UTF-32 with a BOM, Windows-949, Shift-JIS, ISO-2022-JP, Johab, GB18030, Big5, and a Western single-byte fallback. Short unmarked byte sequences can be ambiguous.
- Built-in readers extract text from DOCX/DOCM, XLSX/XLSM, PPTX/PPTM, Word 97–2003 DOC files, BIFF8 XLS files, binary PPT files, RTF, HWP 2.00/2.10/3.00/5, HWPX, ODT, ODS, and ODP. The RTF reader handles formatting groups, code pages, and Unicode escapes. Text in adjacent formatting runs is joined. Spreadsheet readers resolve referenced shared strings. Numbers are searched using stored or cached values.
- Built-in PDF search reads the page text layer, including Unicode font mappings. Image-only scans require a text layer from OCR. The PDF reader accepts files up to 1 GiB and handles PDFs that open without a password.
- Content searches share up to four active file scans per process. The GUI shows matches as they arrive and restores the selected sort order when the scan finishes. The CLI always preserves the requested order. DOC, XLS, PPT, HWP, and Office or PDF files of at least 32 MiB are parsed in a separate worker. A local Windows mutex serializes these worker parses.
- **Tools → Settings → Performance → Parser timeout (seconds)** controls the per-document parsing budget (`document_timeout_seconds` in `settings.json`, default 30, minimum 1). The timer starts after a worker acquires the mutex. On timeout the application kills that worker and continues with the next file. Smaller documents run in process and check the deadline between parsing steps. An individual library call can run past the deadline. The worker runs with the current user's permissions. The Windows job limits resources and lifetime but provides no security sandbox.
- During a long content scan, the search copies remaining candidates and result metadata into temporary SQLite storage and releases its read transaction on the main index. The search retains the paths and sort order from its original snapshot. Other index readers can still hold a WAL snapshot.
- The application can cache extracted Office and PDF text on disk with Zstandard level 1 compression for later searches, including after a restart. Existing uncompressed entries are compressed when reused. **Tools → Settings → Performance → Document text cache (MiB)** defaults to 200 MiB. Set it to 0 to disable the cache. The cache evicts least recently accessed entries, recording accesses in ten-minute intervals. New entries contain up to 8 MiB of extracted data before compression. On a cache miss, a phrase search can stop at the first match in documents of at least 1 MiB. The cache key includes a version for each extractor. Changed files and entries from an older extractor version are parsed again on demand. The cache is stored as `document-text-v1.db` in the application data directory.
- The application opens documents with the current user's permissions. Office, external converters and preview handlers are unnecessary. Limits are 512 MiB per Office container, 48 MiB per decoded part and 128 MiB of decoded parts per document. Unreadable or unsupported candidates are counted as skipped.
- File contents are read on demand. The persistent index stores filenames and metadata. The program performs no telemetry or advertising requests. Selecting a network drive can generate normal file-sharing traffic.

## Command line

Run `rsl.exe` from CMD or PowerShell. It starts the copy of `RSeekLite.exe` alongside it, uses the same index and settings, and displays help when invoked without arguments.

```powershell
.\rsl.exe --search 'report.pdf' --json
.\rsl.exe --search '*.hwp' --limit 100 --json
.\rsl.exe --search 'ext:rs' --sort date --desc --json
.\rsl.exe --search 'ext:pdf dm:today' --folder 'D:\Projects' --json
.\rsl.exe --content 'quarterly revenue' --types office --limit 30 --json
.\rsl.exe --content 'quarterly revenue' --types pdf --limit 30 --json
.\rsl.exe --content '^(ERROR|WARN)\b' --rg --folder 'D:\Projects' --ext log
.\rsl.exe --content 'ERROR [0-9]+' --rg -F --folder 'D:\Projects' --ext log
.\rsl.exe 'ERROR [0-9]+' --ext log
.\rsl.exe 'timeout' --folder 'D:\Projects' -C 2 -g '*.log' -g '!debug.log'
.\rsl.exe -s 'Foo' src tests -g '*.rs'
.\rsl.exe -S 'timeout' 'src\main.rs' 'test data'
.\rsl.exe --search 'file:' --folder 'D:\Projects' --content 'timeout' --ext 'toml;json' --json
.\rsl.exe --status
.\rsl.exe --reindex
.\rsl.exe --compact-index
.\RSeekLite.exe --search-folder 'D:\My Projects'
.\RSeekLite.exe --tray
.\RSeekLite.exe --ui
.\rsl.exe --hide
.\rsl.exe --quit
```

Pass `--diagnostics` to write a JSON object to stderr with `search_engine` (`mmap`, `sqlite`, `filesystem` or `stdin`), `first_match_ms` (null for no matches), `elapsed_ms`, `skipped_files`, `timed_out_files` and `skipped_directories`. The time includes opening the index or walking the folder, and writing results. Standard output retains the requested format.

Indexed CLI searches read a transactionally consistent snapshot of the active database. Filename searches can use the saved search cache. By default, the CLI prints one full path per line. With `--json`, the output is a UTF-8 array. Each object contains an ID, filename, full path, directory flag, optional byte size and optional Unix modification timestamp. A `path_utf16` array is included for paths with unpaired UTF-16 surrogates. Pass `--case`, `--word`, `--regex`, or `--path` to change filename matching. Content searches default to `--types all`. Use `--types text`, `office`, or `pdf` to select a preset, or `--ext 'toml;json'` to choose extensions.

Pass `--folder DIRECTORY` with `--search` or `--content` to restrict the search to a directory's descendants. The scope applies to every branch of an `OR` expression. File content searches default to the current directory. A standalone `--rg` pattern also accepts [standard input](#shell-pipelines-and-redirection). Use `--global` to search the whole index.

Add `--rg` to a `--content` search to match a regular expression against each line. Matching ignores case by default like `--content`, and `--case` makes it case-sensitive; `--word` applies word boundaries. Add `-F` or `--fixed-strings` to treat the pattern as a literal string while keeping the same line output. Plain output prints each path once above its matching `line:text` rows and keeps 100 characters on either side of the match, marking omitted text with `...`. On a terminal it colors the path, line numbers, and matched text; `NO_COLOR` disables colors. `--json` adds `matches` with 1-based `line_number` and `text` to each file record. For lines over 256 KiB, the preview includes up to 100 characters on each side of the first match and sets `"truncated":true`. Very large matches may show only a portion of the match. PDF matches carry a `page` number, and plain output labels them `page N:` instead of a line number, while Office line numbers refer to the extracted text. `--limit` counts files.

CLI JSON and MCP report zero-based byte offsets in the decoded UTF-8 text. A leading BOM is excluded. Line terminators count as decoded, so CRLF adds two bytes. For Office and PDF, offsets count bytes in the extracted text segments concatenated in search order. Only plain UTF-8 files without a BOM have a guaranteed direct mapping to raw file offsets.

| Field | Meaning |
| --- | --- |
| `match_start`, `match_end` | Start and exclusive end of the first match in the original line, or of the individual match with `-o`. |
| `byte_offset` | Start of the match measured from the beginning of the searched text. |
| `preview_start` | Start of `text` within the line. Defaults to zero when omitted. |

Subtract `preview_start` from both match positions to locate the match in the UTF-8 bytes of `text`. Clip the resulting range to the preview when only part of a match fits. Context and inverted results have no match positions.

Use `rsl PATTERN [PATH ...]` or `rsl --content PATTERN --rg [PATH ...]` to search one or more files or directories. For example, `rsl foo src/` searches the same directory as `rsl foo --folder src`. Quote paths containing spaces and put paths starting with a dash after `--`. The file limit and sort order apply across all inputs. Choose either explicit paths or `--global`.

For all searches (`--search`, `--content`, `--rg` and bare patterns), check `$LASTEXITCODE` in PowerShell or `%ERRORLEVEL%` in CMD.

| Code | Meaning |
| --- | --- |
| `0` | At least one match |
| `1` | No matches, including empty stdin or `--limit 0` |
| `2` | Invalid arguments or pattern, missing path, read error, or parser timeout |

When launching a separate `powershell.exe -Command` or `pwsh -Command` process, end the command with `exit $LASTEXITCODE` to pass the exact status to the caller. Otherwise the shell can return `1` for both a miss and an error.

```powershell
pwsh -NoProfile -Command 'rsl.exe --search "[" --regex; exit $LASTEXITCODE'
```

A read error takes precedence over a match. With `-q` or `--quiet`, the first match ends the search with code `0` even if another input failed. Quiet mode suppresses all stdout, including `--json`, `-c` and `-l`. Errors and requested diagnostics still go to stderr. Without quiet mode, `--json` prints `[]` on a clean miss. Skipping unsupported formats does not by itself count as a read error. Scripts that previously expected `0` for empty `--search` or `--content` results should now handle `1` as a normal miss.

In `--rg` mode, an implicit current-directory search exits with `2` when no files qualify for scanning. For example, if no Markdown files exist, `rsl foo -g '*.md'` exits with `2`. Passing an explicit path such as `rsl foo . -g '*.md'` gives `1` for the same empty selection.

Use `--search QUERY --regex` for a filename regex or `--content PATTERN --regex` for a line regex with file-level output. When combining `--search` and `--content`, `--regex` applies to the filename query. Add `--rg` to interpret the content pattern as a regex and return matching lines.

The default is case-insensitive. Use `-s` (`--case-sensitive` or `--case`) to match case, `-i` (`--ignore-case`) to ignore case, or `-S` (`--smart-case`) to ignore case only when the pattern contains at least one literal and none of its literals are uppercase. For example, `foo\D` ignores case with `-S`, while `Foo` matches case. The last case flag wins.

When all input folders are indexed, searches use the saved snapshot. If any input is a file or an unindexed folder, up to four workers search the supplied paths directly. File blocks arrive in completion order, and JSON IDs are local to the command. For direct searches, an explicit `--sort`, `--desc`, or a combined filename query with `--search` uses a temporary metadata snapshot for the requested ordering or query.

Both search paths read `.ignore` and `.rgignore` rules. In Git repositories they also apply `.gitignore`, `.git/info/exclude` and Git's global excludes file (`core.excludesFile`). Use `--no-ignore` to disable ignore files. By default, searches skip dotfiles, dot directories and entries with the Windows hidden attribute. Use `--hidden` to include them.

Pass `-g GLOB` or `--glob GLOB` to include matching paths and quote `-g '!GLOB'` to exclude them. Repeat the option as needed. The last matching glob wins, and explicit globs take precedence over ignore rules for entries the search reaches. Use forward slashes in path globs. Path globs are relative to the search folder, or to each indexed root with `--global`.

Use `-w` for whole words and `-v` to select nonmatching lines. Use `-l` to print each matching file's path once, `-c` to print the number of selected lines per file, or `-o` to print each matched substring on its own row. Combining `-c` and `-o` counts occurrences. In JSON, `-l` returns file metadata and `-c` adds `match_count`.

`-o` scans in overlapping windows when the regex has a maximum match length of at most 64 KiB, including fixed strings. Wider and unbounded patterns such as `a.*b` require buffering a complete decoded line, with a limit of 16 MiB per line. If a line exceeds this limit, file search skips that file, continues with other files and exits with code `2`. `--diagnostics` includes these files in both `skipped_files` and `overlong_files`. Standard input stops with an error. File searches buffer the returned rows for each file, so many occurrences can still use substantial memory. Use `-c -o` to count occurrences without storing rows.

Pass `-C NUM` or `--context NUM` to include that many lines before and after each match. Use `-B NUM` or `--before-context NUM` and `-A NUM` or `--after-context NUM` to set each side independently. Overlapping groups are merged. Plain output uses `line-text` for context, `line:text` for matches, and `--` between groups separated by omitted lines. In JSON, context lines appear in the same `matches` array with `"context":true`.

Choose **Search → Sort by filename relevance** in the search window, pass `--sort relevance` on the CLI, or send `"sort":"relevance"` in MCP. The best positive literal filename term determines the rank. Exact names and stems come first, followed by prefixes, whole words, and other substrings. Ties use filename order.

Settings and the generation pointer live under `%LOCALAPPDATA%\RSeekLite`. Supply `--data-dir D:\Portable\RSeekData` or set `RSEEKLITE_HOME` for a portable profile. Apply the same profile to tray, CLI and MCP processes. **Tools → Settings → Index** shows the current **Index folder**. Use **Open** to view it in File Explorer, or **Browse…** and **Save settings** to change it. Use a user-private location for the database and search history. `--reindex --root D:\Projects` saves an explicit folder scope and builds it synchronously.

### Shell pipelines and redirection

With no path, `rsl PATTERN` and `rsl --content PATTERN --rg` read text from a pipe or redirected file when available. Otherwise they search the current directory. Pass `-` as the sole input to read stdin explicitly. A file path, directory, `--folder`, `--global` or combined `--search` query selects file search even when stdin is redirected. Use `.` to search the current directory in a script that inherits a pipe.

Stdin searches stream text without opening the index. Plain output contains the selected lines without headings or line numbers. Use `-c` for a single count, `-l` for `<stdin>` on a match, or `--json` for a `<stdin>` record with line numbers. File filters such as `-g` and `--ext` do not filter stdin.

```powershell
Get-Content .\server.log | .\rsl.exe '^ERROR' -C 1
'OK', 'WARN timeout' | .\rsl.exe -q 'timeout'
$LASTEXITCODE
.\rsl.exe --search 'ext:pdf' --json | ConvertFrom-Json | Select-Object -ExpandProperty path
.\rsl.exe --search 'ext:pdf' --json > results.json
.\rsl.exe --search 'ext:pdf' >> paths.txt 2> errors.txt
.\rsl.exe --status > status.log 2>&1
```

```bat
chcp 65001 >nul
.\rsl.exe -c "ERROR" < server.log
.\rsl.exe --search "ext:pdf" | findstr /i "report"
.\rsl.exe --search "ext:pdf" --json > results.json
.\rsl.exe --search "ext:pdf" >> paths.txt 2> errors.txt
.\rsl.exe --status > status.log 2>&1
```

RSeekLite writes UTF-8 to a pipe. To send non-ASCII text from Windows PowerShell, set `$OutputEncoding = [Text.UTF8Encoding]::new($false)` before the pipeline. In PowerShell sessions that use another console encoding, run `[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)` before piping filenames or JSON with non-ASCII text.

## NTFS indexing and the optional Windows service

| Mode | Startup | Changes |
|---|---|---|
| Standard user | Enumerate accessible names and metadata in batches | Windows directory notifications, startup reconciliation, and a timed fallback for unavailable watches |
| Optional NTFS service | Add USN checkpoints to directory scans on eligible drives and support explicit MFT scans | Replay changes made during the scan and while the tray was closed |
| One-shot `--indexer` | Use the installed service for MFT scans or obtain a USN checkpoint for the directory scan through a temporary elevated helper | Replay changes made during construction before publishing the generation |

```powershell
.\RSeekLite.exe --install-service
.\RSeekLite.exe --reindex --scan directory
.\RSeekLite.exe --reindex --scan mft
.\RSeekLite.exe --indexer
.\RSeekLite.exe --uninstall-service
```

Service installation is optional. It copies the binary to **Program Files\RSeekLite Service** and registers **RSeekLiteNTFS** with the Windows Service Control Manager. The service starts on demand and exits after two seconds without active requests. Installation and removal require UAC. The tray and search window run as the interactive user. Remove the optional service separately when removing the portable or installed application.

The service uses a local-only named pipe. Clients verify the server PID against the SCM. The service opens fixed-format volume device paths and impersonates the requesting client before resolving directories or listing their entries. It accepts a drive letter and journal cursor. The tray owns the on-disk index. The service never starts Slint.

The service and temporary broker allow two seconds for a request header and up to 30 seconds for a pending response write or for the client to close after consuming the reply. Large replies can continue as long as each write completes within that interval.

First-run indexing and **Tools → Rebuild index** use the directory scan. A plain `--reindex` queues a rebuild when the tray is running. Pass `--scan directory` to run it synchronously. `--scan mft` requests Master File Table enumeration on indexed NTFS drive roots through the installed service. The service reads accessible directory entries in batches to include hard-link names and file metadata. RSeekLite uses directory scanning for folder roots and whenever MFT enumeration is unavailable or fails. Use `--status` to see the indexing source recorded for each root. Choose **Install NTFS service (administrator)…** to update an older service binary. [Windows MFT enumeration](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_enum_usn_data) · [Microsoft change journal documentation](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-operations)

With a usable USN checkpoint, RSeekLite replays changes made during indexing and while the tray was closed. If startup replay encounters a stale journal cursor, RSeekLite rolls back the partial replay and reconciles the existing index against the directory tree. The running tray follows Windows directory notifications and applies queued live updates during longer reconciliations. After an immediate retry, paths that still have I/O errors are retried after 1, 5 and 30 seconds.

**USB and removable drives** stay searchable. With **Index connected drives** enabled, the tray pauses background checks when a drive arrives. It adds the drive to the current index first, then publishes files and folders as it scans. Unfinished background checks resume afterward. Disconnecting a drive removes its entries and leaves the other drives indexed. Reconnecting a drive scans it again, including when another device takes the same drive letter.

The tray checks removable drives every five minutes so it can leave their folders closed between scans. This includes USB disks that Windows lists as fixed drives. The same schedule applies when RSeekLite cannot identify the local storage device or register a directory watch. If Windows reports that a drive is in use during indexing or a content search, wait for the operation to finish and try ejecting again.

## Storage and memory

A Win32 tray host owns the hotkey, notification icon, watchers, and index writer. It prepares a reusable, memory-mapped search cache in the background. The search window and CLI can reuse the saved cache and apply recent changes from the same SQLite snapshot used for result details. The cache supports folder scopes, Boolean and regex queries, extension and metadata filters, and sorting by name, path, size, or modification date. Path-sorted searches can reuse the saved path order. SQLite handles content search and serves filename searches when a usable cache is unavailable.

The GUI keeps at most 1 MiB of candidate positions for selective literal filename searches. Extending terms and adding AND terms can reuse those positions on the same revision with unchanged filters. Other queries use the regular search path. After a failed cache build, SQLite remains available. The GUI can retry on a later search or index update after two seconds, or after one minute for a memory budget failure.

The status bar shows the total number of indexed entries. Index updates that leave the current results unchanged keep the existing list and scroll position. After ten seconds in the tray, the window releases its search workers, mappings, and database handles. The search window process exits at that point by default. **Keep UI (seconds)** can retain the window process longer.

The application uses an application-specific SQLite schema with a statically linked engine, memory-mapped database pages, WAL transactions, parent IDs, losslessly stored native names and Unicode-aware search keys. The compact default omits the independent extension and trigram indexes. **Accelerate search (larger index)** enables both and can improve eligible queries. Existing indexes can be converted from their stored records when the configured scope and metadata match. [SQLite FTS5](https://www.sqlite.org/fts5.html)

Rebuilds create a new database and atomically replace the generation pointer after committing it. Startup retries temporary sharing violations and can rebuild a corrupt index. Live writes update individual entries and index terms in a transaction. Search results are spooled as 64-bit IDs. A custom Slint model requests visible pages and uses separate read and write handles for the result spool. Background refresh keeps unchanged rows and selection visible. Selecting all uses a compact selection representation.

The `.db` file is the SQLite index. The `.db.search-*` file is a disposable filename search cache. The cache refers to the directory entries already stored in it and assembles full paths in memory when a search needs path text. New database and cache files use transparent compression on volumes that support it. Windows shows the reduction under **Size on disk**. Use `RSeekLite.exe --compact-index` to reclaim unused SQLite space after many deletions, apply compression to an existing index, and regenerate its search cache from the stored records. The operation keeps the existing index available while it writes the compacted copy, so the index volume needs free space for that copy.

## MCP and agent skill

Start **RSeekLite.exe --mcp** as a local stdio server. It implements the MCP initialize handshake through protocol revision 2025-11-25. The server exposes three read-only tools and a tool to close a search session. It does not start the tray or rebuild the database. [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)

See [MCP setup](README.md#mcp-setup) for the client JSON. The configuration shown in **Tools → MCP…** includes the running executable's full path and the active portable data directory when configured. For a manually configured portable profile, add `"--data-dir", "D:\\Portable\\RSeekData"` to `args`, using the same data directory as the desktop app.

Run `RSeekLite.exe --mcp --allow-root "D:\Projects"` to restrict MCP searches and status to an existing directory and its descendants. The same restriction applies when `folder` is omitted, and the server rejects folders that resolve outside the allowed directory. Without `--allow-root`, the server can search all indexed roots.

To replay newline-delimited MCP requests from a file, run the server directly.

```powershell
Get-Content requests.jsonl | .\RSeekLite.exe --mcp > responses.jsonl
```

```bat
.\RSeekLite.exe --mcp < requests.jsonl > responses.jsonl
```

The `rsl.exe` launcher forwards the same arguments, so `rsl.exe --mcp` behaves identically.

| Tool | Example arguments |
|---|---|
| `search_files` | `{"folder":"D:\\Projects","query":"file: ext:pdf dm:today","limit":25}` |
| `search_content` | `{"folder":"D:\\Projects","text":"quarterly revenue","query":"ext:xlsx;docx dc:>=yesterday","limit":25}` |
| `index_status` | `{}` |
| `close_search` | `{"cursor":"<next_cursor>"}` |

Use `index_status` to check coverage, whether the index can be queried (`index_available`), whether the tray host is running (`host_running`), and when the profile's index last changed (`last_updated`, UTC). `ready` is true when the running tray reports `Ready` and the index is available. Both search tools accept filename, path, extension, date, size, and attribute filters in `query`. For `search_content`, put the literal phrase in `text`. The `types` argument defaults to `all`, which covers plain text, Office documents, and PDF text layers. Set `types` to `text`, `office`, `pdf`, or `custom` to restrict the search. With `custom`, pass a semicolon-separated list in `extensions`. See [Searching](#searching) for more query examples.

Set `"rg":true` on `search_content` to match `text` as a case-insensitive regular expression one line at a time; use `"case_sensitive":true` for a case-sensitive match. Set `"fixed":true` with `"rg":true` to match the text as a literal string. Results include up to 100 matches per file, numbered from one, with at most 4 KiB of text per line and 48 KiB per file. The byte offsets follow the [CLI convention](#command-line). A `matches_truncated` flag marks omitted lines, and a line's `truncated` flag marks shortened text. PDF matches also report a `page` number. Both offset and cursor pagination count files.

Pass an absolute Windows directory in `folder` to search its descendants. The scope applies to every branch of the query. A `search_files` call with just `folder` lists indexed descendants. Use `path:` in `query` to match path text or wildcards. In raw JSON, escape each backslash in a Windows path once.

MCP filename searches reuse the saved memory-mapped search cache across nearby requests and fall back to SQLite when required. The server releases its cached mapping after ten seconds without a request for that mapping. Each request reads its own consistent index snapshot. Closing stdin cancels active requests and gives workers up to one second to finish cleanup before the MCP process exits.

Clients negotiating 2025-06-18 or 2025-11-25 receive an `outputSchema` for each tool and `structuredContent` alongside the JSON text on success. Search responses include `results`, `elapsed_ms`, `search_engine`, `skipped_files`, `timed_out_files` and `next_offset`. Timeout counts are included in the skipped total. Counts and the engine can be null until a cursor search finishes. The default page size is 50 and the maximum is 200. If `next_offset` is a number, send it as `offset` with the same search arguments. Each page uses the current index. Connect only clients intended to access the current user's local search results. The repository includes an English [agent skill](skills/rseeklite/SKILL.md).

For long searches, start with `"paginate":true`. A cursor page waits up to about two seconds for results and can be partial or empty while the scan runs. Pass `next_cursor` as `cursor` with an optional `limit` to the same tool until `next_cursor` is null. An empty page can repeat the cursor. Cursor pages read the same snapshot, and the cursor expires after two minutes of inactivity. To stop early, call `close_search` with the latest non-null cursor. It cancels the remaining work and returns `{"closed":true}`. An expired or already closed cursor returns `{"closed":false}`.

For early matches, start `search_content` with `"paginate":true,"as_completed":true` and omit `sort` and `descending`. Pages return available matches in completion order, including in line mode. Cursor positions keep that order for the life of the snapshot. Use the default sorted mode when order matters. Completion-order pages always set `next_offset` to null. Continue with `next_cursor`.

## Measurements

The December 4, 2026 measurements used the RSeekLite 1.0.0 x64 release build from commit `1ecd3ea`. The test machine ran Windows 11 Pro x64 (build 26300) with an Intel Core i5-13600K and 64 GiB of RAM. The December 4 test fixtures were on the Samsung SSD 980 NVMe system drive (NTFS).

### RSeekLite synthetic SQLite benchmark

`RSeekLite.exe --benchmark COUNT` built a synthetic SQLite index with the optional acceleration indexes enabled. Each scale ran once. The `report` query used ascending filename order. The search timings measure time to the first matching ID and to the end of ID iteration.

| Synthetic files | Matches | Index build (s) | Database (MB) | Cold first / complete (ms) | Warm first / complete (ms) |
|---:|---:|---:|---:|---:|---:|
| 100,000 | 204 | 0.22 | 11.2 | 6.78 / 6.82 | 0.30 / 0.32 |
| 1,000,000 | 2,037 | 2.73 | 114.3 | 43.41 / 43.58 | 1.84 / 1.99 |
| 5,000,000 | 10,184 | 15.77 | 570.5 | 488.35 / 489.05 | 8.32 / 9.02 |
| 10,000,000 | 20,367 | 33.89 | 1,144.1 | 905.86 / 907.22 | 44.04 / 46.72 |
| 30,000,000 | 61,100 | 105.53 | 3,481.6 | 3,963.38 / 3,967.15 | 195.68 / 199.43 |

The cold trial opened a fresh database copy written with Windows unbuffered I/O. The warm trial repeated the query immediately on the same connection. Storage-controller caching and normal background activity were present. [100K records](benchmarks/100000.jsonl) · [1M](benchmarks/1000000.jsonl) · [5M](benchmarks/5000000.jsonl) · [10M](benchmarks/10000000.jsonl) · [30M](benchmarks/30000000.jsonl)

### Saved mmap benchmark

`RSeekLite.exe --benchmark COUNT --mmap` builds a compact index and a saved mmap file, then searches `report` on a fresh unbuffered copy of each file. The second pass uses a new SQLite connection and reuses the validated mapping. The JSON Lines output reports mapping time, time to the first matching ID, and time to finish iterating IDs.

Measured on Windows on December 4, 2026. The 100K and 1M rows are single runs. The 5M row is the median of three runs per implementation.

| Synthetic files | Matches | Cold first / complete (ms) | Warm first / complete (ms) |
|---:|---:|---:|---:|
| 100,000 | 204 | 11.59 / 11.62 | 1.02 / 1.05 |
| 1,000,000 | 2,037 | 65.60 / 65.99 | 4.61 / 5.03 |
| 5,000,000 | 10,184 | 295.48 / 298.61 | 23.42 / 26.80 |

The earlier mmap implementation returned the first ID in 359.47 ms cold and 70.96 ms warm at 5M records with the same query and result count. The current implementation validates the stored path order when a query uses it and keeps scanning contiguous filename bytes for sparse literal matches. Storage-controller caching and normal system activity can affect the timings.

### Everything CLI comparison

RSeekLite used its default compact index. Everything 1.4.1.1032 x64 ran as an isolated portable instance queried through ES 1.1.1.40 x64. Both tools indexed the same NTFS folders with file sizes, creation times, modification times, and attributes. The fixtures contained 16 folders with 64 empty files each and 250 folders with 200 empty files each. [Everything downloads](https://www.voidtools.com/downloads/) · [Comparison script](scripts/compare-everything.py)

Each search requested every matching path in ascending filename order. Wall time includes CLI process launch, search, and writing the full paths to a pipe. RSeekLite opened its saved index on each invocation, and ES queried the running Everything instance. Each tool ran one warm-up and nine timed trials per query and fixture, with alternating tool order. The script checked the returned paths against the fixture on every run.

| Files | Query | Matching paths | RSeekLite median (ms) | Everything / ES median (ms) |
|---:|---|---:|---:|---:|
| 1,024 | `report-5` | 176 | 12.86 | 39.56 |
| 1,024 | `report` | 1,024 | 13.50 | 39.83 |
| 50,000 | `report-5` | 2,750 | 34.01 | 49.42 |
| 50,000 | `report` | 50,000 | 87.86 | 156.96 |

| Files | RSeekLite main database (KiB) | Everything main database (KiB) |
|---:|---:|---:|
| 1,024 | 104.0 | 46.1 |
| 50,000 | 2,584.0 | 2,207.2 |

RSeekLite's median CLI wall time was 31% to 67% lower across the four searches. At 50,000 files its main database was 17.1% larger. The size rows report the logical sizes of the saved main database files. These results cover warmed CLI filename searches on folder indexes. [Comparison records](benchmarks/everything.jsonl)

### ripgrep-all CLI content search comparison

Measured on December 5, 2026 with the RSeekLite 1.0.3 x64 release build and ripgrep-all (`rga`) 0.10.9. The machine ran Windows on an Intel Core i5-13600K with the generated corpus on an NTFS Samsung SSD 860 EVO SATA drive. The mixed corpus included the PDF and DOCX fixtures plus 2,048 TXT files.

Each tool ran five timed, case-sensitive literal searches per corpus and cache condition in shuffled order and returned the paths of every matching file. Empty-cache trials started each run with a new document text cache. Cache-reuse trials used the cache populated by one untimed search of the same corpus. Wall time includes CLI startup, file traversal or index lookup, any text extraction and cache I/O, and result output. RSeekLite built its filename index before timing began. The operating system file cache was left in its normal state. Every run was checked against the expected matching paths.

| Corpus | Document text cache | Files | Matching paths | RSeekLite 1.0.3 median (ms) | rga 0.10.9 median (ms) |
|---|---|---:|---:|---:|---:|
| PDF | Empty | 128 | 12 | 175.4 | 1,439.1 |
| PDF | Reused | 128 | 12 | 30.7 | 815.1 |
| DOCX | Empty | 128 | 12 | 191.1 | 1,573.1 |
| DOCX | Reused | 128 | 12 | 30.2 | 788.7 |
| TXT, PDF, and DOCX | Empty | 2,304 | 46 | 307.7 | 2,970.7 |
| TXT, PDF, and DOCX | Reused | 2,304 | 46 | 109.8 | 1,526.9 |

Across these fixtures, rga took 8.2 to 9.7 times as long as RSeekLite with an empty cache and 13.9 to 26.6 times as long when reusing the cache.

### ripgrep CLI comparison

Measured on December 10, 2026 with the RSeekLite 1.0.8 x64 release build from commit `d39b283` and ripgrep (`rg`) 16.0.0. The test machine ran Windows 11 x64 (build 26300) with an Intel Core i5-13600K. The fixtures were on an NTFS Samsung SSD 860 EVO SATA drive. They included 51 Rust source files from the RSeekLite checkout and two synthetic plain-text log sets of 2,000 files (26.6 MiB) and 20,000 files (266.0 MiB).

RSeekLite built a separate folder index for each fixture before search timing began. `rg --files` with a filename glob handled filename searches, `rg -l -F` returned paths for literal content searches, and `rg --heading --line-number` returned matching lines for regex searches. RSeekLite used `--search`, `--content`, and `--content … --rg` for the corresponding workloads. Both tools matched content case-insensitively. The benchmark disabled ripgrep's configuration and ignore rules. Wall time includes launching each executable directly, searching, and writing results to a pipe. Each tool ran one warm-up and nine timed trials per workload with rotating tool order. Every run was checked against the expected paths and, for regex searches, line numbers and text. Comparisons allowed different result orderings.

For the synthetic logs, each cell shows the median wall time in ms for RSeekLite / `rg` with default thread settings.

| Workload | 2,000 log files | 20,000 log files |
|---|---:|---:|
| Filename search, 1% match | 10.4 / 12.1 | 16.3 / 20.5 |
| List all file paths | 12.5 / 11.1 | 31.9 / 21.0 |
| Literal content search, 1% match | 48.3 / 58.8 | 409.4 / 540.4 |
| Literal content search, 50% match | 48.8 / 55.8 | 410.0 / 500.2 |
| Literal content search, no matches | 48.7 / 57.6 | 393.5 / 511.0 |
| Regex content search, one matching line in 1% of files | 50.5 / 59.6 | 386.4 / 510.7 |
| Filename filter selects 1%, then literal content search | 12.4 / 12.1 | 25.1 / 24.1 |

On 20,000 logs, RSeekLite's median was 21% lower for the selective filename search and 18% to 24% lower for the content searches across all files. With ripgrep set to four threads (`rg -j4`), the median was 338.6 ms for the literal search with 1% matches and 326.7 ms for the regex line search, 17% and 15% below the corresponding RSeekLite times. A single RSeekLite index build for the 20,000-log fixture took 271 ms and produced a 1.13 MiB profile.

| Workload on 51 Rust files | Matches | RSeekLite median (ms) | `rg` median (ms) |
|---|---:|---:|---:|
| Filename contains `search` | 4 paths | 9.1 | 9.9 |
| Literal `pub fn ` in content | 17 paths | 16.7 | 11.9 |
| Regex for short `use` declarations | 66 lines in 32 files | 17.6 | 15.1 |

## Build, test and distribute

```powershell
cargo test --release --locked
cargo build --release --locked
python scripts/check-content.py
python scripts/check-client.py
python scripts/measure-windows.py
.\scripts\package.ps1 -Version 1.0.0
```

Use stable Rust with the x64 MSVC toolchain and Windows SDK. The Cargo target statically links the MSVC runtime and writes **RSeekLite.exe** and **rsl.exe** to **target/x86_64-pc-windows-msvc/release/**. The packaging script uses Inno Setup 6 and puts both executables, the per-user installer **RSeekLite-Setup-x64.exe**, and SHA-256 checksums under **dist**.

The tests cover live file changes, index generations and corruption recovery, query semantics, Unicode preservation, cancellation, raw journal bounds, hard-link directory records, content extraction, language selection, caption state, settings layout, and the MCP handshake and tool calls. Elevated service installation, full-volume MFT/USN operation, manual Explorer interactions and long-running production use need additional Windows verification.

RSeekLite is distributed under **GPL-3.0-only**, including Slint's GPL option. Preserve the license, source availability and applicable third-party notices when redistributing. The release embeds notices from the locked Windows dependency graph and the MIT notice for code adapted from rdocs2md. Extract them with `RSeekLite.exe --licenses notices.zip`. [License](LICENSE) · [Slint licensing](https://slint.dev/get-started)
