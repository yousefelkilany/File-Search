#!/usr/bin/env bash
set -euo pipefail

echo "==> Disabling GNOME Shell extension and systemd service..."
if command -v gnome-extensions >/dev/null 2>&1; then
	gnome-extensions disable file-search-menu@local || true
fi
systemctl --user disable --now file-search-provider.service 2>/dev/null || true

echo "==> Removing user files..."
rm -f "$HOME/.local/share/applications/org.local.FileSearch.desktop"
rm -f "$HOME/.local/share/dbus-1/services/org.local.FileSearch.service"
rm -f "$HOME/.config/systemd/user/file-search-provider.service"
rm -rf "$HOME/.local/share/gnome-shell/extensions/file-search-menu@local"

echo "==> Removing system files (requires sudo)..."
sudo rm -f /usr/local/bin/file-search-provider
sudo rm -f /usr/local/bin/fast-file-search-fzf
sudo rm -f /usr/local/share/gnome-shell/search-providers/org.local.FileSearch.search-provider.ini

rm -f /dev/shm/file_search_launch*.tsv /dev/shm/file_search_sort_state_*

rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/fast-file-search"

if [[ "${1:-}" == "--purge" ]]; then
	rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/fast-file-search"
else
	echo "Kept user config in ${XDG_CONFIG_HOME:-$HOME/.config}/fast-file-search (pass --purge to remove)."
fi

systemctl --user daemon-reload

echo "Uninstalled. Log out and log back in to finish unloading from GNOME Shell."
