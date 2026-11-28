# Fast File Search for GNOME Shell

A fast, Rust-powered file search provider for GNOME Shell Overview (`Super` key) with live `inotify` directory watchers, a compact disk-cached index, an interactive `fzf` companion UI, and a GNOME Shell context-menu + preferences extension.

## Features

- **Fast parallel indexing & compact memory layout:** Parallel walk using [`ignore`](https://crates.io/crates/ignore) with deduplicated directory storage, compressed startup cache (`~/.cache/fast-file-search/index.zst`), and background reconciliation every 2 hours (or on demand from Preferences).
- **Live `inotify` watchers (`LiveDelta`):** Instant updates for created, renamed, modified, and deleted files/directories inside configured watch roots without full rescans.
- **Right-click / keyboard context menu in GNOME Overview (GNOME 46–48):**
  - **Copy Path**
  - **Drag File** (via `ripdrag` / `dragon-drop`)
  - **Open Location** (highlights item via `org.freedesktop.FileManager1.ShowItems`)
  - **Open in Terminal** (`ptyxis`, `kgx`, `gnome-terminal`, `x-terminal-emulator`)
  - **Open** (default application)
- **Preferences UI (`gnome-extensions prefs file-search-menu@local`):**
  - Live index stats + **Rebuild Index** button + quick access to `~/.config/fast-file-search/ignore`
  - Lazy directory tree to choose watched roots, exclusions, watch depth limit (`2`–`5` or `Unlimited`), and pinned sub-roots (`watches.json`)
- **Interactive `fzf` fallback:** Clicking the **Fast File Search** icon in Overview exports up to 50,000 matches to `/dev/shm/file_search_launch_*.tsv` and opens `fast-file-search-fzf` with sorting (`Alt-M/S/N/P`), preview (`Ctrl-/`), Open (`Enter`), Files (`Ctrl-O`), Terminal (`Ctrl-T`), Drag (`Ctrl-D`), and Copy (`Ctrl-Y`).

## Requirements

- GNOME Shell **46**, **47**, or **48**
- Rust & Cargo (`https://rustup.rs`)
- `sudo` access (installs `/usr/local/bin/file-search-provider`, `/usr/local/bin/fast-file-search-fzf`, and the system search-provider `.ini`)
- Optional: `fzf`, `bat`/`eza` (for `fast-file-search-fzf`), `wl-copy`/`xclip` (clipboard in `fzf`), `ripdrag` (`cargo install ripdrag` for **Drag File**)

## Installation

```bash
git clone <your-repo-url>
cd fast-file-search
./install.sh
```

Log out and log back in after installing so GNOME Shell loads the search provider and extension. Adjust provider ranking anytime in **Settings → Search**.

## Ignoring Directories & Configuring Watchers

- Add ignore patterns (`.gitignore` syntax) to `~/.config/fast-file-search/ignore` (or `~/.config/fd/ignore`). Virtual/junk paths (`/proc`, `/sys`, `/dev`, `/run`, `/tmp`, `lost+found`, `.Trash-*`, `$RECYCLE.BIN`, etc.) are skipped automatically.
- Configure watched directories and depth limits via:
  ```bash
  gnome-extensions prefs file-search-menu@local
  ```

## Troubleshooting

```bash
systemctl --user status file-search-provider.service

busctl --user call org.local.FileSearch \
  /org/local/FileSearch/SearchProvider \
  org.gnome.Shell.SearchProvider2 \
  GetInitialResultSet as 1 "bashrc"

busctl --user call org.local.FileSearch \
  /org/local/FileSearch/SearchProvider \
  org.local.FileSearch.Manager \
  GetIndexStats
```

Check GNOME Shell logs for the extension:

```bash
gnome-extensions info file-search-menu@local
journalctl --user -u org.gnome.Shell@wayland -f
```

## Uninstall

```bash
./uninstall.sh          # keeps ~/.config/fast-file-search
./uninstall.sh --purge  # also removes ~/.config/fast-file-search
```

Then log out and log back in.
