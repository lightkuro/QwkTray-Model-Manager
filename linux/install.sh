#!/bin/sh
# Installs QwkTray and QwkChat for this user only: no administrator rights, nothing outside the home folder.
#   ./install.sh               install, or update what's there
#   ./install.sh --no-chat     without QwkChat
#   ./install.sh --remove      take the programs off again. Settings, chats and models stay
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${HOME:?isn't set}"
data=${XDG_DATA_HOME:-$HOME/.local/share}
config=${XDG_CONFIG_HOME:-$HOME/.config}
bin=$HOME/.local/bin
chat=1
remove=

for a in "$@"; do
    case "$a" in
        --no-chat) chat= ;;
        --remove) remove=1 ;;
        *) sed -n '2,5s/^# \{0,1\}//p' "$0"; exit 2 ;;
    esac
done
if [ "$(id -u)" = 0 ] && [ -n "${SUDO_USER:-}" ]; then
    echo "Run this without sudo: it installs for you alone." >&2
    exit 1
fi

# an older tray has to be gone before its file is replaced; the model it started goes on
if [ -x "$bin/qwktray" ] && pgrep -u "$(id -u)" -x qwktray >/dev/null 2>&1; then
    "$bin/qwktray" --quit >/dev/null 2>&1 || true
    sleep 1
fi

refresh() {
    if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$data/applications" || true; fi
    if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t "$data/icons/hicolor" 2>/dev/null || true; fi
}

if [ -n "$remove" ]; then
    # (":?" stops the script should one of these ever be empty)
    rm -f "${bin:?}/qwktray" "${bin:?}/qwkchat"
    rm -f "${data:?}/applications/qwktray.desktop" "${data:?}/applications/qwkchat.desktop"
    rm -f "${data:?}/icons/hicolor/128x128/apps/qwktray.png"
    for s in 32x32 48x48 192x192; do
        rm -f "${data:?}/icons/hicolor/${s:?}/apps/qwkchat.png"
    done
    rm -f "${config:?}/autostart/qwktray.desktop"
    refresh
    echo "Removed. What you made with it is still there, should you want that gone too:"
    for d in "$config/qwktray" "$data/qwktray" "$data/qwkchat" "${XDG_STATE_HOME:-$HOME/.local/state}/qwktray" "$HOME/QwkTray"; do
        if [ -e "$d" ]; then echo "  $d"; fi
    done
    exit 0
fi

names=qwktray
if [ -n "$chat" ] && [ -f "$here/bin/qwkchat" ]; then names="qwktray qwkchat"; fi

mkdir -p "$bin" "$data/applications"
for n in $names; do
    # beside the old one first, then in its place: a program that runs keeps its own copy
    cp "$here/bin/$n" "$bin/.$n.new"
    chmod 755 "$bin/.$n.new"
    mv -f "$bin/.$n.new" "$bin/$n"
    # (the full path, as ~/.local/bin isn't on every desktop's PATH)
    sed "s|^Exec=$n|Exec=\"$bin/$n\"|" "$here/share/applications/$n.desktop" > "$data/applications/$n.desktop"
    for i in "$here"/share/icons/hicolor/*/apps/"$n".png; do
        to=$data/icons/hicolor/$(basename "$(dirname "$(dirname "$i")")")/apps
        mkdir -p "$to"
        cp "$i" "$to/"
    done
done
refresh

missing=$(for n in $names; do ldd "$bin/$n" 2>/dev/null | sed -n 's/^[[:space:]]*\([^ ]*\) => not found.*/  \1/p'; done | sort -u)
if [ -n "$missing" ]; then
    echo "Installed, but these system libraries are missing:"
    echo "$missing"
    echo "On Ubuntu and Debian: sudo apt install libasound2t64 libfontconfig1   (libasound2 on older ones)"
    echo "On Fedora: sudo dnf install alsa-lib fontconfig"
    exit 1
fi
echo "Installed. Open QwkTray from your apps, or run: $bin/qwktray"
