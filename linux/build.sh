#!/bin/bash
# Makes the Linux packages of QwkTray and QwkChat: a .tar.gz with an installer, a .deb and an AppImage, in target/linux.
#
#   linux/build.sh [--chat <folder of QwkChat's source>] [--no-build]
#
# Without --chat it looks for QwkChat-Multimodal beside this repository. Needs Rust, a C compiler, pkg-config, the
# development files of ALSA and fontconfig (Ubuntu: libasound2-dev libfontconfig1-dev), dpkg-deb, mksquashfs and curl.
#
# A program runs on systems with the C library of the one it was built on, or a newer one. So build releases on the
# oldest one to be supported: linux/build-in-docker.sh does it in Ubuntu 22.04.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
chat=
build=1
while [ $# -gt 0 ]; do
    case "$1" in
        --chat) chat=$(cd "$2" && pwd); shift 2 ;;
        --no-build) build=; shift ;;
        *) sed -n '2,11s/^# \{0,1\}//p' "$0"; exit 2 ;;
    esac
done
if [ -z "$chat" ]; then
    for d in QwkChat-Multimodal qwen-chat; do
        if [ -f "$root/../$d/Cargo.toml" ]; then chat=$(cd "$root/../$d" && pwd); break; fi
    done
fi
[ -n "$chat" ] || { echo "QwkChat's source wasn't found: name its folder with --chat" >&2; exit 1; }

arch=$(uname -m)
[ "$arch" = x86_64 ] || { echo "Only x86_64 for now: the llama.cpp builds that Installs offers are for that" >&2; exit 1; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
out=$root/target/linux
target=${QWK_TARGET:-$out/build}
name=QwkTray-$version-linux-$arch
mkdir -p "$out"

# ---- the programs, without this PC's folder names in them (as tools/release.ps1 does on Windows)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
flags="" c=""
# (the last one that fits is used, so the most general comes first. The same for both, so that they share what's compiled)
for m in "$HOME=home" "$cargo_home=cargo" "$root=qwktray" "$chat=qwkchat" "$target=target"; do
    flags+="--remap-path-prefix=$m"$'\x1f'
    c+=" -ffile-prefix-map=$m"
done
make_one() { # <project> <program>
    CARGO_ENCODED_RUSTFLAGS=${flags%$'\x1f'} CFLAGS="${CFLAGS:-}$c" CXXFLAGS="${CXXFLAGS:-}$c" \
        cargo build --release --locked --manifest-path "$1/Cargo.toml" --target-dir "$target" --bin "$2"
}
if [ -n "$build" ]; then
    make_one "$root" QwkTray
    make_one "$chat" QwkChat
fi
for b in QwkTray QwkChat; do
    for d in "$cargo_home/" "$root/" "$chat/" "$target/"; do
        if grep -qaF "$d" "$target/release/$b"; then
            echo "$b still has $d in it" >&2
            exit 1
        fi
    done
done

# ---- one folder with everything, that the three packages are made from (a new one each time, gone at the end)
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
usr=$work/usr
install -Dm755 "$target/release/QwkTray" "$usr/bin/qwktray"
install -Dm755 "$target/release/QwkChat" "$usr/bin/qwkchat"
install -Dm644 "$root/linux/qwktray.desktop" -t "$usr/share/applications"
install -Dm644 "$chat/linux/qwkchat.desktop" -t "$usr/share/applications"
install -Dm644 "$root/assets/logo.png" "$usr/share/icons/hicolor/128x128/apps/qwktray.png"
for s in 32 48 192; do
    install -Dm644 "$chat/assets/icons/purple-$s.png" "$usr/share/icons/hicolor/${s}x$s/apps/qwkchat.png"
done
doc=$usr/share/doc/qwktray
install -Dm644 "$root/LICENSE" "$root/README.md" "$chat/assets/fonts/PaperMono-OFL.txt" -t "$doc"
install -Dm644 "$root/THIRD-PARTY-NOTICES-LINUX.txt" "$doc/THIRD-PARTY-NOTICES-QwkTray.txt"
install -Dm644 "$chat/THIRD-PARTY-NOTICES-LINUX.txt" "$doc/THIRD-PARTY-NOTICES-QwkChat.txt"

# ---- .tar.gz
mkdir "$work/$name"
cp -r "$usr/bin" "$usr/share" "$work/$name/"
install -m755 "$root/linux/install.sh" "$work/$name/"
tar -C "$work" --owner=0 --group=0 --sort=name -czf "$out/$name.tar.gz" "$name"

# ---- .deb
# (what's marked "w" is only used where it's there)
glibc=$(objdump -T "$usr/bin/qwktray" "$usr/bin/qwkchat" | grep -v '^[0-9a-f]*  w ' | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -1 | cut -d_ -f2)
mkdir -p "$work/deb/DEBIAN"
cp -r "$usr" "$work/deb/"
cat > "$work/deb/DEBIAN/control" <<CONTROL
Package: qwktray
Version: $version
Architecture: amd64
Maintainer: Lightkuro <37009769+lightkuro@users.noreply.github.com>
Section: utils
Priority: optional
Installed-Size: $(du -sk "$usr" | cut -f1)
Homepage: https://github.com/lightkuro/QwkTray-Model-Manager
Depends: libc6 (>= $glibc), libgcc-s1, libasound2t64 | libasound2, libfontconfig1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, xdg-utils
Recommends: gnome-shell-extension-appindicator | plasma-workspace | xfce4-panel | cinnamon | mate-panel, xdg-desktop-portal, gnome-keyring | kwalletmanager, libvulkan1, fontconfig
Suggests: ffmpeg, docker.io, tailscale
Description: Runs AI models on this PC and shares them between your apps
 QwkTray sits in the desktop's bar. It loads a model when an app asks for it and
 frees the memory when it's idle, and gives every app one address for all models.
 QwkChat, its private chat window, comes with it.
CONTROL
dpkg-deb --root-owner-group --build "$work/deb" "$out/qwktray_${version}_amd64.deb" >/dev/null

# ---- AppImage: its runtime (from the AppImage project), then the folder as a compressed disk image
runtime=$out/appimage-runtime-20251108-$arch
sum=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
if ! echo "$sum  $runtime" | sha256sum -c --quiet >/dev/null 2>&1; then
    curl -fsSL -o "$runtime" "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$arch"
    echo "$sum  $runtime" | sha256sum -c --quiet
fi
app=$work/AppDir
mkdir "$app"
cp -r "$usr" "$app/"
install -m755 "$root/linux/AppRun" "$app/AppRun"
cp "$root/linux/qwktray.desktop" "$app/"
cp "$root/assets/logo.png" "$app/qwktray.png"
ln -s qwktray.png "$app/.DirIcon"
mksquashfs "$app" "$work/app.squashfs" -root-owned -noappend -comp zstd -quiet -no-progress
cat "$runtime" "$work/app.squashfs" > "$out/$name.AppImage"
chmod 755 "$out/$name.AppImage"

echo "Runs with the C library $glibc or newer:"
cd "$out" && sha256sum "$name.tar.gz" "$name.AppImage" "qwktray_${version}_amd64.deb"
