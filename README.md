# RSeekLite

RSeekLite is a lightweight Windows app for finding files by name, path, or contents. It keeps a local index of filenames and metadata up to date in the background and uses a low-memory tray mode between searches.

[Download for Windows](https://github.com/kirinonakar/RSeekLite/releases/latest) · [NTFS service](#optional-ntfs-service) · [MCP setup](#mcp-setup) · [Full reference](REFERENCE.md)

![RSeekLite search window](screenshot.png)

## Features

- **File and folder search** with live index updates, configurable drive and folder exclusions, and optional NTFS change journal support.
- **On-demand content search** in plain text, source code, Microsoft Office and RTF, HWP and HWPX, OpenDocument, and PDFs with a text layer. Repeat searches can reuse cached document text.
- **Search filters** for file type, size, dates, and folder scope, with regex, Boolean operators, and Hangul initial matching. Save frequently used filters and export results as TSV.
- **Desktop shortcuts** with a global hotkey and an optional File Explorer context menu. The app has English and Korean interfaces and light and dark themes.
- **Scripting and agent access** through a JSON-capable CLI and a local, read-only MCP server.
- **Local operation** with no telemetry or ads.

## Getting started

1. On **Windows 11 x64**, download the RSeekLite ZIP from the [latest release](https://github.com/kirinonakar/RSeekLite/releases/latest) and extract it.
2. Run **RSeekLite.exe** as your regular Windows user. The first run builds an index of accessible files and folders on connected drives. Standard indexing requires no administrator rights. To set the indexing scope, open **Tools → Settings → Index**.
3. Once the index is ready, type a filename in the search box. Press **Ctrl+Alt+Space** to open search and **Esc** to return to the tray.

To search inside files, turn on **File contents**, enter a word or phrase, and expand a result to see matching lines. The **Match case**, **Whole word**, and **Regex** options apply to the content query as well. Scanned PDFs need a text layer added by OCR.

Search results, tooltips, and matching lines show Unicode direction controls as labels such as `[RLO]` (right-to-left override). An orange **!** marks a filename or path that contains a control. Hover over it for details. Opening, copying, and exporting results still use the original names and paths.

To search within a folder, use **Search in folder…**. To launch a scoped search directly from Explorer, enable **Add File Explorer context menu** under **Tools → Settings → Behavior**, save, and choose **Search with RSeekLite** from a folder’s context menu. On Windows 11, check **Show more options** if needed.

## Search examples

| Query | Finds |
|---|---|
| `report !draft` | Names containing report and excluding draft |
| `ext:pdf dm:today` | PDFs modified today |
| `ext:jpg;png;webp` | Images with any of those extensions |
| `path:"My Documents" size:>100MB` | Files over 100 MiB whose path contains My Documents |
| `ext:txt content:"release notes"` | TXT files containing the phrase release notes |

[Full search syntax and filters](REFERENCE.md#searching)

## Optional NTFS service

Windows uses the NTFS change journal to record events such as files and folders being created, renamed, or deleted. An **update sequence number (USN)** identifies a record's position in that journal. [Microsoft's change journal documentation](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-records)

Standard indexing works without the service. On indexed NTFS drives with a usable journal, the service lets RSeekLite resume from a saved journal position and catch up on changes made during indexing or while the app was closed. This can avoid a full drive scan at startup. The service starts on demand and also enables an explicit Master File Table (MFT) scan with `--reindex --scan mft`.

Choose **Tools → Install NTFS service (administrator)…** and approve the Windows UAC prompt. To install from PowerShell, run this command from the folder containing RSeekLite.

```powershell
.\RSeekLite.exe --install-service
```

For an existing index, use **Tools → Rebuild index** after installation to start tracking changes through the journal. When the NTFS service is available and the index has a saved journal position, the status bar appends `(USN)` to the indexed item count, as in `12,345 indexed (USN)`.

To uninstall the service, choose **Tools → Remove NTFS service (administrator)…** or run `.\RSeekLite.exe --uninstall-service`.

[NTFS indexing modes and service details](REFERENCE.md#ntfs-indexing-and-the-optional-windows-service)

## Command line

Keep **rsl.exe** next to **RSeekLite.exe**. The CLI uses the same index and settings as the desktop app. Run it without arguments for help.

```powershell
.\rsl.exe --search 'ext:pdf dm:today' --json
.\rsl.exe --content 'release notes' --folder 'D:\Projects' --ext 'txt;md'
.\rsl.exe --content '^(ERROR|WARN)\b' --rg --ext log
.\rsl.exe 'ERROR [0-9]+' --ext log
.\rsl.exe -s 'Foo' src tests -g '*.rs'
Get-Content .\server.log | .\rsl.exe '^ERROR'
.\rsl.exe -q 'TODO' src
$LASTEXITCODE
.\rsl.exe 'timeout' --folder 'D:\Projects' -C 2 -g '*.log' -g '!debug.log'
```

Add `--rg` to a `--content` search for ripgrep-style line output. The pattern is a regular expression by default; use `-F` or `--fixed-strings` to match a literal string. A bare pattern is shorthand, so `rsl 'ERROR [0-9]+' --ext log` is the same as `rsl --content 'ERROR [0-9]+' --rg --ext log`.

Line searches such as `rsl keyword` read piped or redirected text when available and otherwise search the current folder. Pass `.` to force a current-folder search or supply one or more files or folders after the pattern. Matching ignores case by default. Use `-s` for case-sensitive matching or `-S` for smart case.

All CLI searches use exit code `0` for a match, `1` for no match, and `2` for an error, including an invalid regular expression. In `--rg` mode, an implicit current-folder search with no files to scan also exits with `2`. Use `-q` or `--quiet` to stop at the first match and suppress standard output. Check `$LASTEXITCODE` in PowerShell.

Outside the index, workers walk the folder in parallel and print each file's results as they finish. Use `-w` for whole words, `-l` for file paths, `-c` for counts, `-v` for nonmatching lines, and `-o` for individual matches. Choose surrounding lines with `-A`, `-B`, or `-C` and filter paths with `-g`. Use `--hidden` to include hidden entries and `--no-ignore` to disable ignore files.

[CLI options, shell pipelines, and output formats](REFERENCE.md#command-line)

## MCP setup

RSeekLite runs as a local **stdio** MCP server. Build the index in the desktop app first, then open **Tools → MCP…** and copy the configuration into your MCP client.

For MCP clients that use an `mcpServers` JSON configuration, add the following entry. Set `command` to the full path to **RSeekLite.exe** and double each backslash in the JSON path. If `mcpServers` already exists in your client’s settings, add only the `rseeklite` entry inside it.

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

Reconnect the MCP client and use `index_status` to check index availability and coverage. `search_files` finds files and folders by name, path, or metadata. `search_content` searches for text inside files. Call `close_search` with `next_cursor` when you stop reading a paginated search early. Add `"--allow-root", "D:\\Projects"` to the `args` array to limit access to a folder and its descendants.

[MCP arguments, examples, and pagination](REFERENCE.md#mcp-and-agent-skill) · [Agent skill](skills/rseeklite/SKILL.md)

## Documentation and license

The interface is built with **Slint 1.19.0**, used under Slint's GPL option, so RSeekLite is distributed as **GPL-3.0-only** as a whole. Redistributing the app means complying with the GPL for Slint as well as for RSeekLite. Release builds embed the notices of the locked dependency graph, including Slint and the MIT notice for code adapted from rdocs2md. Extract them with `RSeekLite.exe --licenses notices.zip`. The rdocs2md notice is also in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt). [Slint licensing](https://slint.dev/get-started)

This product was developed with reference to Hancom's published documentation for the HWP document file format (.hwp).

[Build and packaging](REFERENCE.md#build-test-and-distribute) · [Benchmarks](REFERENCE.md#measurements) · [GPL-3.0-only](LICENSE)
