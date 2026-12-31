# Writing an add-on for QwkTray

An add-on is a program of yours that runs beside the tray, in a folder of its own. It isn't part of QwkTray, so updates leave it alone. For slash commands and tools for models, write a plugin for QwkChat instead.

1. In **Settings › Extensions › Add-ons**, click **Open folder**, and make a folder there with your program and an `addon.json`.
2. Click **Look again** and turn it on. The tray shows what it runs first.

```json
{"name": "Notes", "version": "1.0", "description": "Keeps notes on what ran when", "run": ["notes.exe"]}
```
`run` is the program and its arguments: a file in the folder, or a name such as `python`.

An add-on runs as you: it can read your files and use the network. The tray turns it off when any file in its folder changes, until you turn it on again.

## Working with the tray
Use the gateway for everything about models, like any app: [gateway.md](gateway.md). Two folders are in the add-on's environment:
- `QWKTRAY_ADDON_DATA`: its own, for settings and logs. Don't write to the add-on's folder.
- `QWKTRAY_DIR`: the tray's.

The tray writes lines of JSON to its input:
| Line | When |
|---|---|
| `{"gateway": 8090}` | At the start, and when the port changes. `0`: the gateway is off, or "Keep offline" is on |
| `{"toggle": {"key": "share", "on": true}}` | One of its switches was used |
| `{"off": true}` | It was turned off. It has 8 seconds to put things back in order |

When its input ends, the tray has quit, and the add-on should too. Whatever still runs is ended.

It can write lines of JSON to its output, each with one or both of these. A new list replaces the one before.
```json
{"rows": [{"key": "share", "title": "Open the notes from my devices", "text": "Your Tailscale devices only", "on": false, "link": "http://127.0.0.1:7900"}],
 "pages": [{"id": "notes", "name": "Notes", "running": true, "local": "http://127.0.0.1:7900", "url": null}]}
```
- `rows` are switches under the add-on in the settings. After a `toggle`, send them as they are then.
- `pages` are what `GET /x/pages` tells other apps.
