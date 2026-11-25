# Fast File Search for GNOME Shell

A fast, Rust-powered file search provider for GNOME Shell Overview (`Super` key) paired with a lightweight GNOME Shell extension that adds a right-click context menu to search results.

## Features

- **Fast parallel indexing** using [`ignore`](https://crates.io/crates/ignore) (respects `~/.config/fd/ignore` and automatically skips `/proc`, `/sys`, `/dev`, `/run`, `/tmp`, and `/lost+found`).
- **In-memory search** with automatic background re-indexing every 5 minutes.
- **Right-click context menu** in GNOME Overview (GNOME 46–48):
  - **Copy Path**
  - **Open Location** (highlights the file in Files/Nautilus)
  - **Open in Terminal** (supports `ptyxis`, `kgx`, `gnome-terminal`, `x-terminal-emulator`)
  - **Open** (opens with default application)
- **Interactive fallback:** Clicking the **Fast File Search** icon on the left in Overview launches `fzf` over `/dev/shm/file_list`.

## Requirements

- GNOME Shell **46**, **47**, or **48**
- Rust & Cargo (`https://rustup.rs`)
- `sudo` access (to install `/usr/local/bin/file-search-provider` and the system search-provider `.ini`)
- Optional: `fzf` (for clicking the provider icon in Overview), `nautilus` (for selecting files in **Open Location**)

## Installation

```bash
git clone <your-repo-url>
cd fast-file-search
./install.sh
```

After `./install.sh` finishes, **log out and log back in** (required on Wayland for GNOME Shell to load the new search provider and extension).

You can adjust the display order of **Fast File Search** anytime in **Settings → Search**.

## Ignoring Directories

Add ignore patterns (one per line, `.gitignore` syntax) to `~/.config/fd/ignore`. They will be picked up automatically on the next index refresh or service restart:

```bash
systemctl --user restart file-search-provider.service
```

## Troubleshooting

Check that the background daemon is running and responding on D-Bus:

```bash
systemctl --user status file-search-provider.service
busctl --user call org.local.FileSearch \
  /org/local/FileSearch/SearchProvider \
  org.gnome.Shell.SearchProvider2 \
  GetInitialResultSet as 1 "bashrc"
```

Check GNOME Shell logs for the context-menu extension:

```bash
gnome-extensions info file-search-menu@local
journalctl --user -u org.gnome.Shell@wayland -f
```

## Uninstall

```bash
./uninstall.sh
```

Then log out and log back in.