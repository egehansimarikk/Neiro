#!/usr/bin/env bash
# Remove what install.sh put under ~/.local. Settings, sign-in and caches are kept.
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
    echo "Run uninstall.sh as your own user, not as root." >&2
    exit 1
fi

app_id=io.github.egehansimarikk.Neiro
data="${XDG_DATA_HOME:-$HOME/.local/share}"
applications="$data/applications"
icons="$data/icons/hicolor"

# .neiro.new is left behind only if an in-app update was interrupted.
rm -f "$HOME/.local/bin/neiro" "$HOME/.local/bin/.neiro.new" \
    "$applications/$app_id.desktop" "$icons/scalable/apps/$app_id.svg" \
    "$applications/io.github.egehansimarikk.neiro.desktop" \
    "$icons/scalable/apps/io.github.egehansimarikk.neiro.svg"

if [ -d "$applications" ] && command -v update-desktop-database >/dev/null; then
    update-desktop-database "$applications" || true
fi
if [ -f "$icons/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t "$icons" || true
fi
if [ -d "$icons" ]; then
    touch "$icons"
fi
if command -v kbuildsycoca6 >/dev/null; then
    kbuildsycoca6 >/dev/null 2>&1 || true
fi

echo "Neiro is removed. Your data is still in ${XDG_CONFIG_HOME:-$HOME/.config}/neiro"
echo "and ${XDG_CACHE_HOME:-$HOME/.cache}/neiro; delete those folders to remove it too."
