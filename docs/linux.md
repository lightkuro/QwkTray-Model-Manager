# QwkTray and QwkChat on Linux

Both apps run on Linux with the same features as on Windows, except the few [listed below](#whats-different-from-windows). They're made for GNOME (Ubuntu, Fedora) first. KDE Plasma, Cinnamon and XFCE show tray icons by themselves and should work too.

You need a 64-bit Intel or AMD PC with a distribution from 2022 or newer (C library 2.35, as in Ubuntu 22.04).

## Install

Get one of these from the [latest release](https://github.com/lightkuro/QwkTray-Model-Manager/releases/latest). Each has both apps.

| File | How |
|---|---|
| `qwktray_<version>_amd64.deb` | Ubuntu, Debian, Mint: open it, or `sudo apt install ./qwktray_<version>_amd64.deb` |
| `QwkTray-<version>-linux-x86_64.tar.gz` | Any distribution: unpack it and run `./install.sh`. It installs for you only, in `~/.local`, without administrator rights. `./install.sh --remove` takes it off again |
| `QwkTray-<version>-linux-x86_64.AppImage` | Nothing to install: make it executable and run it. `QwkTray-….AppImage qwkchat` opens the chat |

To update, install the newer one the same way. **Settings › General › Updates** says when there is one, and opens the download page.

## The icon in GNOME's top bar

Ubuntu shows tray icons. On Fedora, Debian and others with plain GNOME, install the extension [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/) for it. Without the icon everything works the same: open QwkTray from your apps to see the panel.

- **Click the icon** for the menu. **Double-click** or **middle-click** it for the panel.
- The panel opens under the icon and isn't in the dock. The settings window is, like any other window.

The panel uses XWayland, as Wayland itself lets no app place its own windows or keep one on top. With `QWKTRAY_WAYLAND=1` in its environment, or without XWayland, the panel is an ordinary window that the desktop places.

## Graphics cards

| Card | llama.cpp from Installs | Readings |
|---|---|---|
| NVIDIA | Vulkan. CUDA where NVIDIA's CUDA 13 libraries are installed, as llama.cpp's Linux build doesn't bring them | VRAM, load and temperature from the driver's own library, for the card and each model |
| AMD | Vulkan | The same, from the kernel (amdgpu) |
| Intel | Vulkan | VRAM for cards with memory of their own |

NVIDIA cards need NVIDIA's own driver. For CUDA, install the `cuda-libraries` package of [CUDA 13](https://developer.nvidia.com/cuda-downloads) before you press Get, or point `llama_dir` in [the settings](settings.md#settings-models-and-model-folders) at a llama.cpp of your own.

## Where things are

| Folder | What's in it |
|---|---|
| `~/.config/qwktray` | `tray-settings.json` |
| `~/.local/share/qwktray` | Model packs (`extensions`), add-ons, the paired PC (`two-pcs.json`), llama.cpp |
| `~/.local/state/qwktray/logs` | Logs |
| `~/QwkTray` | Downloaded models, made speech and pictures |
| `~/.config/autostart/qwktray.desktop` | Start at login |
| `~/.local/share/qwkchat` | QwkChat's settings and chats |

The other pages of these docs name the Windows folders. "Beside `QwkTray.exe`" is one of the first three here. For add-ons and plugins, `QWKTRAY_DIR` is the folder with `tray-settings.json`.

## What's different from Windows

- **Secrets are in your keyring.** Windows' "Windows login" encryption is "desktop login" here: the key is in GNOME Keyring or KWallet, which opens when you sign in. If you delete the keyring, chats encrypted that way can't be opened, so set a password too (Settings › Security). If you sign in without a password, the keyring asks for its own.
- **QwkChat's copies are marked as private.** KDE's clipboard history leaves them out. Some GNOME clipboard extensions don't look at the mark.
- **CPU temperature** needs nothing installed: the kernel has it. Turn it on in Settings › Extensions.
- **Sound and video files:** MP3, M4A, FLAC, OGG and WAV work by themselves. Opus, WMA and all videos need the `ffmpeg` package.
- **Running code on this PC** is Python and bash.
- **Full-screen programs** hold back the default model only if they run through X11 or XWayland, as most games do. A Wayland app doesn't say that it fills the screen.
- **Clicking the empty desktop** doesn't close the panel on GNOME, as that doesn't take the keyboard from it. Clicking another window does.

## If something doesn't work

- **No sound, or no microphone:** the apps use ALSA, which PipeWire answers for. Install `pipewire-alsa` if your distribution left it out.
- **"This desktop has no keyring that answers":** install and start `gnome-keyring`, or use a passphrase.
- **Other devices can't connect:** open the port in your firewall. QwkChat's Settings › Remote access has the command for yours. For QwkTray's sharing: `sudo ufw allow 8090/tcp` or `sudo firewall-cmd --add-port=8090/tcp`.
- **What QwkTray sees:** run `qwktray --probe`.

## Build it

```bash
sudo apt install build-essential pkg-config libasound2-dev libfontconfig1-dev
cargo build --release --bin QwkTray
```

The same in QwkChat's repository makes `QwkChat`. Fedora calls the last two packages `alsa-lib-devel` and `fontconfig-devel`.

`linux/build.sh` makes the three packages from both repositories, in `target/linux`. It also needs `dpkg-dev`, `squashfs-tools` and `curl`. A program only runs where the C library is as new as on the PC that built it, so make releases with `linux/build-in-docker.sh`, which does the same in Ubuntu 22.04. GitHub does that by itself for releases: see [building.md](building.md#what-github-does-by-itself).

`python tools/third_party_notices.py --linux` updates the license notices for the Linux programs.

## How the code is split

Everything for Linux alone is in `src/linux`, in both repositories. The Windows code isn't used on Linux, and the other way round. `main.rs` picks the file for the system where both have one of the same name:

| | Windows | Linux |
|---|---|---|
| QwkTray | `win.rs`, `tray.rs`, `cputemp.rs`, `tempget.rs` | the same names in `src/linux` |
| QwkChat | `audio.rs`, `video.rs`, `platform.rs` | the same names in `src/linux` |

A function added to one has to be added to the other. Shared files have small `#[cfg(windows)]` and `#[cfg(unix)]` parts where they call the system.

To check from Linux that the Windows version still compiles: `rustup target add x86_64-pc-windows-gnu`, install `mingw-w64`, then `cargo check --target x86_64-pc-windows-gnu`.
