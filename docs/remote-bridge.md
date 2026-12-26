# Remote mode

Run the cc-switch window on a Mac and everything else on a Linux server: settings, database, proxy,
format conversion, API calls and the command-line tools. This exists only in this fork.

## Setup

You need SSH access to the server without a password prompt (a key, or `ssh-agent`), and
[Rust](https://rustup.rs) on the server. Check with `ssh <host> true`.

On the Mac, with Xcode's command-line tools, Rust, Node and pnpm installed:

```sh
scripts/remote-bridge/build-mac.sh --install   # or without --install, to only build
```

Open the app, click the server icon in the bottom right corner, and enter a name from
`~/.ssh/config` or `user@address`. The app installs cc-switch on the server and connects. From then
on it reconnects whenever it is opened.

The first time:

- The server may need a few system packages. The app shows the command and opens a terminal for it,
  because `sudo` needs your password.
- cc-switch is compiled on the server. This continues if you close the app.
- cc-switch imports the existing settings of Claude Code, Codex and Gemini. Copies of the originals
  are in `~/.cc-switch-server/first-install-backup`.

## Updating

Build the app again and open it. If the Rust code changed, the server updates itself; until that is
done the old version keeps running. If the new version does not start, the server goes back to the
previous version and its database.

To take over changes from upstream:

```sh
git remote add upstream https://github.com/farion1231/cc-switch.git   # once
git fetch upstream && git merge upstream/main
(cd src-tauri && cargo test --lib remote_bridge)
scripts/remote-bridge/build-mac.sh --install
```

The tests name anything new that needs a decision: a command that may concern the Mac rather than
the server, an event, or a file the server needs to compile. The answers go into
`src-tauri/src/remote_bridge/routes.rs` and `scripts/remote-bridge/payload-paths.txt`.

"New version available" in the app refers to upstream's releases. Installing them from the app is
blocked, because that would replace this fork.

## What is different in remote mode

- **Folders on the server** are typed in, not picked. "Open folder" buttons are not available.
- **Terminals** open on the Mac, logged in to the server.
- **Signing in:** the browser is on the Mac but the sign-in happens on the server. For Codex choose
  the device code. For Claude paste the code, or the address the browser ends up on. DeepSeek
  sign-in does not work.
- **The server's own desktop:** opening cc-switch there shows no window while the service runs.

## On the server

Everything is in `~/.cc-switch-server`; cc-switch's own data is in `~/.cc-switch` as usual.

```sh
systemctl --user status cc-switch-remote           # is it running?
systemctl --user restart cc-switch-remote
journalctl --user -u cc-switch-remote -e           # its log
cat ~/.cc-switch-server/job/log                    # log of the last installation
sh ~/.cc-switch-server/bootstrap.sh uninstall      # remove it, keep cc-switch's data
```

`~/.cc-switch-server/env` is an optional shell file for local adjustments, for example
`export HTTPS_PROXY=...` for the build.

## How it works

Every action in the window goes through one Tauri handler. `remote_bridge/client.rs` wraps it and
sends commands over `ssh` to `remote_bridge/daemon.rs`, which runs them through Tauri's own
dispatcher (`server.rs`). A command therefore needs no changes to work remotely. `routes.rs` lists
the exceptions.

On the server cc-switch runs as a systemd user service on a virtual display, because Tauri needs
one. It listens on a Unix socket that only your user can open, so no network port is involved.

Two rules in `client.rs` must survive any change: in remote mode a command meant for the server
never runs on the Mac, and a command that may already have run is never sent again.

To try it with one machine, point `CC_SWITCH_REMOTE_SSH` at a script that runs its last argument
with a different `HOME`, and `CC_SWITCH_REMOTE_BUNDLE` at `release/remote-bridge` (made by
`build-mac.sh --pack`).
