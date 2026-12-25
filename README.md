# Webstudio Desktop

Work on your Webstudio projects with or without a connection. Changes are kept
on your computer and sent to the server as soon as it can be reached.

The app does not contain the builder: it shows the one served by
[Webstudio Cloud](https://apps.webstudio.is) or by your own server, and keeps a
local copy. New builder features arrive without updating the app.

> Community project, not affiliated with Webstudio. Early version: keep backups.

## Install

Windows: download `webstudio-desktop-windows` from the latest successful
[CI run](https://github.com/webstudio-community/webstudio-desktop/actions/workflows/ci.yml).
The installer is not signed, so Windows SmartScreen shows a warning.

## How it works

`crates/relay` serves the builder on `http://localhost:47821` and sits between
it and the server.

- **Saving.** Each change is written to disk, then sent. Without a connection it
  waits in a queue, which survives a crash.
- **Opening.** Pages, scripts, images and project data come from the network, or
  from the local copy when the server cannot be reached.
- **Conflicts.** If a project changed on the server in the meantime, nothing is
  sent. You choose which version to keep, and the other one is saved.

`src-tauri` is the window around it. The relay also runs alone, with any
Chromium browser: `cargo run -- --data-dir ./data`.

## Limits

- A project is available offline once it has been opened online.
- Uploading files, creating projects and publishing need a connection.
- The control page can publish a project again with the settings last used in the
  builder. The first time, publish from the builder.
- Saved versions are JSON files. Nothing imports them back yet.
- The session is stored unencrypted in your user folder, and any program running
  on your computer can use the relay.

## Development

```bash
cargo test                      # relay
cargo build -p webstudio-desktop # window

docker compose -f e2e/instance/compose.yaml up -d
cargo build && cd e2e && npm ci && npm test
```

The end-to-end tests drive the published builder image with a real browser. They
also run every day, to notice when Webstudio changes its protocol.

## License

AGPL-3.0-or-later
