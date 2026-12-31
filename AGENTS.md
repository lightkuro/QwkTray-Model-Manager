# For coding agents

QwkTray: a tray app for Windows and Linux (Rust + Slint) that runs local AI models and shares them through a local gateway.

Read first:
- [docs/README.md](docs/README.md): index of the docs
- [docs/how-it-works.md](docs/how-it-works.md): design, source map, how to add things
- [docs/building.md](docs/building.md): build, test, pictures, release
- [docs/linux.md](docs/linux.md): the Linux version. Its code is in `src/linux`, apart from the Windows code

Commands (PowerShell):
```powershell
cargo build --release
cargo test
cargo build --profile snap --features snapshot --bin QwkTray --target-dir target-snap
.\target-snap\snap\QwkTray.exe --snapshot target-snap\shots | Out-String
```

Rules:
- A change to `win.rs`, `tray.rs` or another file with a twin in `src/linux` needs the same functions there.
- The code is the authority. Check it before you trust a comment or a page.
- No telemetry or network use the user did not ask for.
- Never log or write to disk what was said.
- Sharing stays off by default.
- Keep idle CPU and memory low. Do not block the UI thread.
- Keep details behind (?) in the interface.
- Share builds only through `tools\release.ps1`, never with `snapshot`.
