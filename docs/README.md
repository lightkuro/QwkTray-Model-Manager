# QwkTray's docs

QwkTray is a tray app for Windows and Linux that runs AI models on your own PC and shares them between your apps, through one local address: the gateway, `http://127.0.0.1:8090/v1`.

| Page | Read it to |
|---|---|
| [guide.md](guide.md) | Use the app: models, context, connecting apps, sharing. The same text is in the app, under Settings › Guide |
| [troubleshooting.md](troubleshooting.md) | Find out what went wrong and fix it |
| [settings.md](settings.md) | Look up a file QwkTray keeps, or a setting in it |
| [gateway.md](gateway.md) | Write an app that uses the gateway: every call, taking turns, context sizes, pictures |
| [addons.md](addons.md) | Write an add-on: a program that runs beside the tray |
| [how-it-works.md](how-it-works.md) | Understand the code before changing it |
| [building.md](building.md) | Build, test and release it |
| [linux.md](linux.md) | Install, use and build it on Linux, and what differs from Windows |

## Give them to an LLM
The pages are plain Markdown, and they come with the app: they always describe the version you have.

- **From the app:** Settings › Guide › More docs.
- **As files:** the `docs` folder beside `QwkTray.exe`, if you used the installer.
- **From the gateway, while it's on:** `http://127.0.0.1:8090/docs` is this page, `/docs/<file>` one of the others (like `/docs/gateway.md`), and `/docs/all.md` all of them in one.

For most questions one or two pages are enough: `troubleshooting.md` and `settings.md` when something doesn't work, `gateway.md` to connect an app of your own, `how-it-works.md` and `building.md` to change the code.
