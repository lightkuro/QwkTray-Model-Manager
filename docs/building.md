# Building, testing and releasing QwkTray

Run `cargo build --release`. The app is `target\release\QwkTray.exe`. Put it in a folder of its own, because it keeps its settings and logs beside itself.

For how the code works, see [how-it-works.md](how-it-works.md). Commands below are for PowerShell, from the repository root.

## What you need to build

- Windows. For Linux, see [linux.md](linux.md#build-it).
- A recent stable [Rust](https://rustup.rs) with the Microsoft C++ build tools. The crate uses the 2024 edition.
- PowerShell 7 for the release and installer scripts.
- Only for releases: Python (license notices) and [Inno Setup](https://jrsoftware.org/isinfo.php) (installer).
- Only to redraw the images: Python with Pillow (`tools\make_assets.py`).

## Debug and release builds

```powershell
cargo build              # target\debug
cargo build --release    # target\release
```

The release profile optimizes for size (`opt-level = "s"`, LTO, one codegen unit, `panic = "abort"`, stripped).

## Cargo features and profiles

| Name | Kind | What it is for |
|---|---|---|
| `snapshot` | feature | Adds `--snapshot`, which renders the interface to PNG files. Never in a build you share |
| `self-test` | feature | Adds `--self-test`, which tries the panel's windows without a mouse and writes the result to the log |
| `release` | profile | What you ship |
| `snap` | profile | Like release but quick to build, for the offscreen checks. Not for installing |

## The second program: QwkTemp.exe

A normal build also makes `QwkTemp.exe` (`src/bin/qwktemp.rs`), the optional CPU temperature helper. It must sit beside `QwkTray.exe`, because the tray looks for it there when the user presses Get under Settings › Extensions. The installer ships both.

## Run your own build beside an installed one

You cannot run two trays at once. `win::single_instance` uses the mutex `Local\QwkTray`. A second launch hands its command to the running tray and exits, so quit the installed one first. Press Stop before quitting: quitting does not stop a llama.cpp or Strata server.

`--probe`, `--mcp` and `--snapshot` start without the mutex.

What your build has of its own, beside its exe: `tray-settings.json`, `logs`, `extensions`, `addons` and the pairing file `two-pcs.json`. A new folder therefore starts as a fresh install, with every extension off except the gateway.

What is still shared or clashes:

- **Ports.** Both use the same defaults: gateway 8090, Ollama's 11434, sharing between PCs 8097, Strata 8080, and each model server's port.
- **Start with Windows.** One registry value, `QwkTray`, under the user's `Run` key. Turning the option on in your build points it at your build.
- **The CPU temperature service.** There is one per PC.
- **Files outside the folder,** such as Strata's launch settings, downloads under `%LOCALAPPDATA%\QwkTray`, and the output folder for speech and pictures.

## Run the tests

```powershell
cargo test
```

Tests marked `#[ignore]` need something real and are run on request:

```powershell
cargo test -- --ignored --nocapture <name>
```

| Test name filter | Needs |
|---|---|
| `the_image_pages_addon` | `QWK_ADDON`: a folder with an add-on's `addon.json` |
| `jan_on_this_pc` | A Jan models folder (read only) |
| `layouts`, `vram_estimates_vs_measured`, `context_choices` | `QWEN_TRAY_DEV`: a folder with `data\measurements.json`. Without it they do nothing |
| `get::live` | Internet access to Hugging Face and GitHub |
| `the_check_works_on_a_real_one` | `QWK_LLAMA`: a folder with an installed llama.cpp |
| `a_real_model_over_the_link` | `QWK_TWO_PORT`: the port of a running llama-server |
| `live_strata_preset` | `QWK_PRESET`: the name of a Strata preset. It loads that model |
| `the_files_are_still_there` | Internet access: it downloads the CPU temperature files to check them, and runs nothing |
| `a_real_qwkchat` | `QWK_CHAT_EXE`: a `QwkChat.exe`, and `QWK_CHAT_IS`: what it should be recognized as, like `Own` |
| `a_release_folder` | `QWK_RELEASE_DIR`: a folder with a signed release, like `target\installer` |

Running `--ignored` with no filter runs all of them, and some fail without their variable.

The update tests use the signed sample in `tests\release`.

## Check the interface without a screen

```powershell
cargo build --profile snap --features snapshot --bin QwkTray --target-dir target-snap
.\target-snap\snap\QwkTray.exe --snapshot target-snap\shots | Out-String
```

It writes PNG pictures of the panel, settings pages and tray icons to the folder you name. Add `--list` to draw only the model list window. The pictures use example data.

It also prints checks: `hover-test`, `click-test`, `drag-test` and `slider-test`, each `ok` or `FAIL`. Lines that say "expected to fail" or "control" are normal. They show that the test would catch the old bug.

The program is a windows-subsystem program, so pipe its output (as above) to see it and to wait for it.

A build you share must not have the `snapshot` feature.

## Check the readings from a shell

```powershell
.\target\release\QwkTray.exe --probe | Out-String
```

It reads everything once and prints what the panel would show.

## Make a build you can share

Do not share a plain `cargo build`. It contains full source paths, which include your Windows user name. Use:

```powershell
tools\release.ps1
```

It builds with `--locked` into `target\public`, rewrites the paths, then searches each program for your user folder, user name and computer name. It fails if one is still there, and prints each file's size and SHA-256. `-Project` points it at another Cargo project and `-Features` passes features.

## Third-party license notices

```powershell
python tools\third_party_notices.py
```

Run it after changing dependencies. It rewrites [THIRD-PARTY-NOTICES.txt](../THIRD-PARTY-NOTICES.txt) from `cargo metadata` and the license files in Cargo's copies of the crates, for normal (not build or test) dependencies on 64-bit Windows. It runs Cargo offline, so build once first. Options: `--project`, `--features`, `--out`.

## Build the installer

```powershell
installer\build.ps1
installer\build.ps1 -ChatProject <folder>
```

It needs Inno Setup 6 or 7 and QwkChat's source. Without `-ChatProject` it looks for a folder named `QwkChat-Multimodal` or `qwen-chat` beside this one. It runs `release.ps1` for both apps, then Inno Setup (`installer\qwk.iss`). The output is `target\installer\QwkSetup.exe`.

The installer installs for the current user only, to `%LOCALAPPDATA%\Programs\QwkTray`, without administrator rights. It ships `QwkTray.exe`, `QwkTemp.exe`, the license and notices, the `docs` pages, and optionally QwkChat.

`-Test` is for trying the installer while your own tray runs: it does not ask to close QwkTray, and it does not sign. It keeps the same install folder and identity as the real installer.

## Publish a release and sign it

1. Raise `version` in `Cargo.toml`.
2. Run `installer\build.ps1`. It also runs `installer\sign.ps1`.
3. Attach `QwkSetup.exe`, `latest.json` and `latest.json.sig` to a GitHub release tagged `v<version>`.
4. The Linux packages come by themselves: GitHub makes them when the release is published and adds them, which takes a while. See [below](#what-github-does-by-itself).

**Settings › General › Updates** only installs what was signed with the release key. Make the key once with `installer\new-key.ps1`. It is written to `%USERPROFILE%\.qwk-release\key.pem`. Keep a copy somewhere safe and never upload it. If it is lost, publish a version with a new key, which people have to install by hand.

The programs are not code-signed, so Windows SmartScreen may warn users.

## What GitHub does by itself

| File in `.github/workflows` | When | What |
|---|---|---|
| `tests.yml` | Pull requests, and changes to `dev` | Runs the tests on Windows and Linux |
| `linux-packages.yml` | A release is published | Runs the tests, makes the Linux packages with QwkChat's `main`, and adds them to the release |
| `linux-packages.yml` | `main` changes (not for the docs alone) | The same, for the release of the version in `Cargo.toml`: its Linux packages are replaced. Without such a release they stay on the run's page for 14 days |

So `main` should only have what may reach users. A change to QwkChat alone doesn't start it: use **Run workflow** under Actions › Linux packages.

The Windows installer isn't made there, because the release key stays on your PC.

## What a fork must change

| Where | What |
|---|---|
| `src/update.rs` | `RELEASES` (your releases page) and `KEY` (your public key, printed by `new-key.ps1`) |
| `installer/sign.ps1` | The default `-Url` of the installer |
| `installer/qwk.iss` | `AppId`, `AppPublisher`, `AppPublisherURL`. A new `AppId` keeps your installer from replacing the original |
| `README.md` | Download links and names |

To run a fork alongside the original, you also need your own mutex name, window class, registry value and ports. The license is [GPL-3.0](../LICENSE).

## Rules for changes

- **No telemetry, and no network use the user did not ask for.** Updates and downloads happen on a click.
- **Never log what was said.** The log holds the app, model, path, result and time.
- **Sharing stays off by default,** both over the network and between PCs.
- **Keep idle CPU and memory low.** The README makes this a selling point.
- **Keep details behind (?) in the interface.** `SettingRow` has a `tip` for this.
- **Keep chats off the disk.** llama-server is started without disk caches.
- **The tray never runs as administrator.** Work that needs it goes in the helper.
