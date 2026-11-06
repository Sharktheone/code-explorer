# Code Explorer

A native Rust desktop app for understanding the structure, languages, and code volume of a local folder or public HTTPS Git repository. The interface is built with [GPUI](https://gpui.rs).

![Code Explorer](screenshots/code-explorer.png)

## Explore

- Open a folder, drop one onto the window, or pass a folder/HTTPS URL on the command line.
- Clone public HTTPS repositories into the app cache. Reopen the cached copy or use **Reclone** for a fresh copy. A failed or cancelled reclone preserves the previous cache.
- Navigate collapsed directory chains, parent folders, and clickable breadcrumbs.
- View directories and files in a virtualized, sortable list, a language-colored treemap, or a resizable split view. Smaller windows use one pane at a time.
- Switch between total LOC, code LOC, and file count without rescanning.
- Inspect code, comments, blank lines, file counts, shares, and language breakdowns. Toggle language mini-bars on rows. Attention marks distinguish large directories and build/vendor folders.
- Adjust the map tile limit; remaining items retain their full area in an **Other** tile. File-only directories also have a map.
- Filter included/excluded extensions and languages, excluded directory paths, `.gitignore`, hidden files, and maximum depth. Edit several filters and **Apply changes** once; Enter also applies them. Language chips support isolate/exclude, and directory rows have an exclude button.
- Search file and directory paths across the scanned tree. Up to 500 matches are rendered, with the full match count shown.
- Inspect files, copy paths, reveal them in the file manager, copy a summary, or export the visible rows as CSV.
- Reopen recent sources and retain filters, sizing metric, row bars, tile limit, and light/dark appearance between launches.

## Loading and responsiveness

Filesystem traversal, language counting, cloning, directory indexing, preferences writes, CSV generation, and view preparation run away from the UI thread. A single indexing worker coalesces pending requests. Generation IDs reject stale results after cancellation or a newer request.

The first scan shows a skeleton layout, its current stage, file/line counters, the current path, elapsed time, and Cancel. Git transfers and checkout show percentages when their totals are known; directory scans show counters rather than an estimated percentage. Refreshes and filter changes keep the previous successful scan available for navigation until replacement data is ready. Errors include Retry, and skipped binary/unreadable files have bounded diagnostics.

Cancellation dismisses the active job immediately and retains previous results. Background cancellation is cooperative: an in-progress file parser or network operation must return to its next cancellation check before the worker can start the next scan.

Directory exclusions prune traversal. Tree construction indexes parent/child relationships once instead of repeatedly searching every file for each directory. List rows are virtualized, map size is bounded, and search/slider updates are debounced. Use a release build for large repositories; debug builds make the language parser substantially slower.

## Run

```sh
cargo run --release -p code-explorer -- .
cargo run --release -p code-explorer -- https://github.com/owner/repository.git
```

GPUI requires a working GPU/display backend. Linux supports Wayland and X11 with Vulkan. GPUI 0.2.2 and the matching GPUI Component 0.5.1 are pinned in the dependency lockfile.

On Ubuntu, install the native build dependencies:

```sh
sudo apt-get install pkg-config clang libssl-dev libfontconfig1-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-xcb-dev libvulkan-dev
```

Preferences live in the platform config directory under `code-explorer/preferences.json`. Repository clones live in the platform cache directory under `code-explorer/repos/`. No credentials or tokens are stored; SSH and private repositories are outside the app's scope.

Directory filter values match path text. Extension filters accept comma-, space-, or semicolon-separated values; language and directory filters use commas/semicolons so names containing spaces work. Maximum depth is relative to the scan root; blank means unlimited. Git metadata (`.git`) is always excluded. Symlink directories are not followed.

## Shortcuts

| Action | Shortcut |
| --- | --- |
| Open folder | Ctrl+O / Cmd+O |
| Find paths | Ctrl+F / Cmd+F |
| Refresh | Ctrl+R / Cmd+R |
| Parent directory | Alt+Left / Backspace |
| Select and open rows | Up / Down, then Enter |
| Total LOC / code LOC / files | 1 / 2 / 3 |
| Cancel active scan | Escape outside text fields, or Cancel |

Row navigation and metric shortcuts apply outside text fields.

## Development and testing

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p code-explorer
cargo run -p code-explorer-core --example scan_profile -- /path/to/repository
cargo run -p code-explorer-git --example clone_profile -- https://github.com/owner/repository.git
```

Tests cover scanner totals, directory pruning, hidden/ignored/depth filters, cancellation, bounded diagnostics, tree assembly, treemap area/aggregation and rendered tile bounds, ambiguous language extensions, search/navigation, metric shares, CSV escaping, preferences defaults, worker supersession/recovery, and GPUI state transitions for cancellation, invalid filters, and metric changes. GPUI tests use its test platform and do not require a live GPU. CI runs formatting, Clippy, workspace tests, and a desktop build on Linux.

A local release-mode stress run indexed 10,001 file paths and 20,002,000 lines in 7.51 seconds, emitting 76 progress updates. This synthetic fixture used hard-linked Rust files and a warm filesystem cache. A public HTTPS clone was also checked against a small GitHub repository.

For a native smoke check, run the app and verify folder navigation, file inspection, search, both appearances, list/map/split views, filter apply/reset, empty/error states, CSV export, and cancellation during a large scan. Existing results should remain interactive throughout a refresh. Check both a small folder and a large repository.

### Language definitions

`languages.yml` is local GitHub Linguist source data and is ignored by Git. Regenerate the tracked compact registry with:

```sh
cargo run -p convert-linguist-languages
```

The app uses Linguist colors and prefers the counting engine's conventional choice when several languages share an extension.
