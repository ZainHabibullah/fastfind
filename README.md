# fastfind

Find files by name on Windows, instantly. fastfind indexes every fixed drive, keeps the index current
as files change, and answers queries over millions of names in milliseconds. It is read-only on the
file system: it never writes, moves or deletes your files, and it never creates a USN journal.

There is a command-line tool, `fastfind`, and a desktop window, `fastfind-gui`.

## Install

Run `fastfind-<version>-setup.exe` and approve the administrator prompt (it names the fastfind setup file).
It copies the two programs to `C:\Program Files\fastfind`, adds a Start menu shortcut and an "Apps & features"
entry, then opens fastfind. Uninstalling from Apps & features removes the programs, the shortcut and
fastfind's saved indexes and settings. `--quiet` installs or uninstalls without any message box.

The setup file is not code-signed, so Windows SmartScreen may show "Windows protected your PC" the first
time: choose More info, then Run anyway. Needs 64-bit Windows 10 or 11; nothing else has to be installed.

`fastfind-<version>-portable.zip` holds the same two programs without an installer.

## Build

Needs Windows 10/11 x64, stable Rust with the MSVC toolchain, and the Windows SDK (`rc.exe` embeds the icon).

```powershell
$env:CARGO_TARGET_DIR = "$env:USERPROFILE\.fastfind-target"   # avoids MAX_PATH link errors in deep folders
cargo build --release
```

The binaries are `fastfind.exe` and `fastfind-gui.exe` in `$env:CARGO_TARGET_DIR\release`.

To build the setup file and the zip: `powershell -File installer\build.ps1` (output in `dist\`).

## How drives are indexed

| Drive | Method | Kept current by |
|---|---|---|
| NTFS, run as Administrator | Reads the master file table with `FSCTL_ENUM_USN_DATA` (C: with 1.34M entries: 5.2 s) | The USN change journal, polled every 250 ms |
| NTFS, not elevated; FAT/exFAT; NTFS without a journal | Walks the folders with `FindFirstFileExW` (same C:, warm cache: 8–9 s) | Rescanning after a change is seen, at most every 30 s or 10× the walk time |

A walk only sees folders you can list. `fastfind stats` and the window's status bar show how each drive
was indexed. Indexes built as Administrator live in `%ProgramData%\fastfind\index`, those built without
admin rights in `%LOCALAPPDATA%\fastfind\index` (one `.ffidx` file per volume). `FASTFIND_INDEX_DIR`
overrides both for an unelevated process.

Administrator rights are only needed for the MFT fast path and the change journal. The window starts
without them and has a **Restart as administrator** button.

## Command line

```powershell
fastfind index                      # every fixed drive (MFT when elevated, otherwise a walk)
fastfind index --drive C --drive D
fastfind search "report ext:pdf" --limit 20
fastfind search "invoice" --sort path --json
fastfind stats                      # per drive: method, entries, memory, journal position
fastfind watch --query "*.log"      # keep drives current until Ctrl+C, printing what enters/leaves the results
```

Elevated, `search` first applies the journal changes made since the index was saved (a day of changes
on C: took 0.5 s to apply). Add `--verbose` for debug logging; `RUST_LOG` overrides the level.

## Query syntax

| Query | Matches |
|---|---|
| `foo bar` | names containing both (space = AND) |
| `foo \| bar` | either |
| `!tmp` | not containing `tmp` |
| `"two words"` | the phrase |
| `( a \| b ) c` | grouping |
| `*.rs`, `report??.txt` | glob over the whole name |
| `windows\system32` | a term with `\` matches the full path |
| `ext:rs;toml` | by extension |
| `path:src` | full path contains |
| `folder:` / `file:` | only folders / only files (optionally with text) |
| `drive:c` | one drive |
| `ww:word` | whole word |
| `case:Text` | case-sensitive term |
| `regex:"^a.*z$"` | regular expression over the name |

Modes for the whole query: `--regex`, `--glob`, `--fuzzy`, `--word`, `--case` (the window has the same
modes in a drop-down).

## The window

Type to search. Results appear in a table with Name, Path, Size and Modified; only the rows on screen
are drawn, so the empty query lists every file. The window follows the Windows 11 look. The left pane
picks the drive to search (with each drive's index state), the tabs above the list narrow results to
folders, documents, pictures or code, and the right pane shows the selected item with Open, Open file
location and Copy path. With nothing selected it shows search tips (click one to try it) or a summary of
the results: count, folders vs files, and hits per drive.

| Key | Action |
|---|---|
| ↑ ↓ PageUp PageDown Ctrl+Home Ctrl+End | move the selection (typing continues in the search box) |
| ← → | move between tiles in the icon and List views, after clicking a tile |
| Enter / double-click | open |
| Ctrl+Enter | show in Explorer |
| right-click | Open, Open containing folder, Copy full path, Copy name |
| Escape | clear the search |
| F12 | show frame times |

The sun/moon button next to **Aa** switches between light and dark; the choice is saved in
`%LOCALAPPDATA%\fastfind\gui-settings.txt` (otherwise the window follows the Windows setting). Rows
show the same icons as Explorer: per file type, and the file's own icon for programs and shortcuts.

Click the Name or Path header to sort, and click again to reverse.

The **View** button at the right of the tabs row picks the layout, with the same choices as Explorer:
Extra large icons (256 px), Large icons (96 px), Medium icons (48 px), Small icons, List (columns that
scroll sideways) and Details (the table). The choice is saved with the other settings. In the icon
layouts the arrow keys move between tiles; Left and Right do so once a tile has been clicked, since in the
search box they move the text cursor.

## Use it from Claude (MCP)

Setup also installs `fastfind-mcp.exe`, an MCP server that lets Claude search your files by name. Add it to
Claude Desktop by putting this in `%APPDATA%\Claude\claude_desktop_config.json` and restarting Claude:

```json
{ "mcpServers": { "fastfind": { "command": "C:\\Program Files\\fastfind\\fastfind-mcp.exe" } } }
```

For Claude Code: `claude mcp add fastfind -- "C:\Program Files\fastfind\fastfind-mcp.exe"`.

It offers two read-only tools, `search_files` and `index_status`, and searches the index fastfind last
saved (keep fastfind running as administrator to keep it fresh).

## Languages

The window and the setup program are available in English, Spanish, French, German, Portuguese (Brazil),
Chinese (Simplified and Traditional), Japanese, Finnish, Swedish, Turkish and Russian. fastfind follows the
Windows display language; the gear button in the top bar changes it. The translations have not yet been
reviewed by fluent speakers. The command-line tool is English only.

## Performance

Measured on the development machine: Intel Core i7-9700K (8 cores), 24 GB RAM, Kingston SATA SSD (C:, D:), Seagate
2 TB HDD (E:, F:, G:), Intel UHD 630, Windows 10 19045. Release builds.

| What | Result |
|---|---|
| Full MFT index, 5 drives, 1.81M entries (every hard-link name included) | 8.7–10.3 s |
| Warm start, a day of journal changes to apply | ready in 615 ms |
| A created, renamed or deleted file visible (MFT drive) | 5–292 ms |
| A new file visible (walked drive) | 33 s |
| Search, 2M synthetic entries, `report`, 1000 results (p50) | 7 ms |
| Search, real index, all 1.68M results, sorted by name (p50) | 47–62 ms |
| Window: UI-thread time per frame while typing (worst) | 3.9–6.1 ms |
| Window: keystroke to results on screen (p50 / p95) | 32 / 64 ms |
| Memory: index of 1.68M entries / whole window | 128 MiB / 320 MiB |

How each number was measured, and more, is in `SPEC.md`.

## Limitations

- Sizes and dates are read for visible rows only, so results cannot be sorted by size or date.
- Walked drives update after changes with a delay (at least 30 s), not instantly.
- Alternate data streams are not listed.
- Removable and network drives are not indexed.

## Development

```powershell
cargo test --workspace
cargo test --workspace -- --ignored    # admin-only tests: from an elevated terminal
cargo bench -p fastfind-core           # criterion, synthetic 2M index
```

Crates: `crates/core` (index, live updates, search, persistence; no Win32), `crates/ntfs` (MFT scan,
journal, walker, change watcher, shell helpers; all `unsafe` lives here), `crates/cli`, `crates/gui`.
Design and decisions: `SPEC.md`.

## Security notes

- Files you open from a window running as Administrator start as your normal user, not as Administrator.
- An elevated window shows type icons only and writes nothing but the index.
- An index built as Administrator holds every file name on the drives. It is stored in
  `%ProgramData%\fastfind\index`, where your account can read it but only administrators can change it,
  and other users cannot read it. Indexes built without admin rights stay in `%LOCALAPPDATA%\fastfind\index`.
- Install the binaries in a folder only administrators can write if you use "Restart as administrator".

Details, and what was tested: SPEC.md §17.
