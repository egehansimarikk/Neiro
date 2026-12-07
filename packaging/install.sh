#!/usr/bin/env bash
# Install the portable build for the current user under ~/.local, without root (so it also works on
# immutable/atomic systems). Run from the unpacked tarball: ./install.sh
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
    echo "Run install.sh as your own user, not as root." >&2
    exit 1
fi

source_dir=$(cd "$(dirname "$0")" && pwd)
app_id=io.github.egehansimarikk.Neiro
bin="$HOME/.local/bin/neiro"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
applications="$data/applications"
icons="$data/icons/hicolor"

install -Dm755 "$source_dir/neiro" "$bin"
install -Dm644 "$source_dir/$app_id.svg" "$icons/scalable/apps/$app_id.svg"

# The menu entry starts this copy by its full path: ~/.local/bin may not be on the session's PATH.
mkdir -p "$applications"
while IFS= read -r line; do
    case $line in
        Exec=*) printf 'Exec="%s" %%F\n' "$bin" ;;
        *) printf '%s\n' "$line" ;;
    esac
done <"$source_dir/$app_id.desktop" >"$applications/$app_id.desktop"
chmod 644 "$applications/$app_id.desktop"
# Versions up to 0.1.2 used a lower-case name: remove those, or the menu would list Neiro twice.
rm -f "$applications/io.github.egehansimarikk.neiro.desktop" \
    "$icons/scalable/apps/io.github.egehansimarikk.neiro.svg"

# Tell the desktop about the new files. All of this is optional, so failures are ignored.
if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$applications" || true
fi
# Only refresh an icon cache that exists: a new one would go stale and hide icons added later.
if [ -f "$icons/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t "$icons" || true
fi
touch "$icons"
if command -v kbuildsycoca6 >/dev/null; then
    kbuildsycoca6 >/dev/null 2>&1 || true
fi

echo "Neiro is installed: $bin"
case ":$PATH:" in
    *":$HOME/.local/bin:"*) ;;
    *) echo "Add $HOME/.local/bin to your PATH to start it from a terminal." ;;
esac
