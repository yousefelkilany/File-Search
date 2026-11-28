#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

if ! command -v cargo >/dev/null 2>&1; then
	echo "Error: 'cargo' not found. Install Rust first (https://rustup.rs)." >&2
	exit 1
fi

echo "==> Building release binary..."
cargo build --release

echo "==> Installing binary and GNOME Shell search provider config (requires sudo)..."
sudo install -Dm755 target/release/file-search-provider /usr/local/bin/file-search-provider
sudo install -Dm755 data/file-search-fzf /usr/local/bin/fast-file-search-fzf
sudo install -Dm644 data/org.local.FileSearch.search-provider.ini \
	/usr/local/share/gnome-shell/search-providers/org.local.FileSearch.search-provider.ini

echo "==> Installing desktop entry, D-Bus service, and systemd user unit..."
install -Dm644 data/org.local.FileSearch.desktop \
	"$HOME/.local/share/applications/org.local.FileSearch.desktop"
install -Dm644 data/org.local.FileSearch.service \
	"$HOME/.local/share/dbus-1/services/org.local.FileSearch.service"
install -Dm644 data/file-search-provider.service \
	"$HOME/.config/systemd/user/file-search-provider.service"

if command -v update-desktop-database >/dev/null 2>&1; then
	update-desktop-database "$HOME/.local/share/applications" || true
fi

echo "==> Installing GNOME Shell extension..."
EXT_DIR="$HOME/.local/share/gnome-shell/extensions/file-search-menu@local"
rm -rf "$EXT_DIR"
mkdir -p "$EXT_DIR/lib" "$EXT_DIR/prefs"
install -Dm644 extension/metadata.json "$EXT_DIR/metadata.json"
install -Dm644 extension/extension.js "$EXT_DIR/extension.js"
install -Dm644 extension/prefs.js "$EXT_DIR/prefs.js"
install -m644 -t "$EXT_DIR/lib" extension/lib/*.js
install -m644 -t "$EXT_DIR/prefs" extension/prefs/*.js

echo "==> Enabling and starting systemd user service..."
systemctl --user daemon-reload
systemctl --user reenable file-search-provider.service
systemctl --user restart file-search-provider.service

if command -v gnome-extensions >/dev/null 2>&1; then
	gnome-extensions enable file-search-menu@local || true
fi

echo
echo "Installation complete!"
echo "Please log out and log back in so GNOME Shell loads the search provider and extension."
