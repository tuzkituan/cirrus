# Cirrus

Two-way Google Drive sync for GNOME. Google ships no Drive app for Linux; Cirrus keeps a local folder and your My Drive in step, like the Windows app in mirror mode. Written in Rust with GTK 4 and libadwaita, with [rclone](https://rclone.org) doing the transfers.

![Cirrus, up to date](docs/screenshots/main.png)

- **Two-way**: new, changed and deleted files go both ways. When a file changed on both sides, the newer one wins and the other is kept as `name.conflict1`.
- **Fast after the first sync**: Cirrus watches the folder and Drive's change feed, so it knows which files changed and copies just those, without listing the whole Drive. A file saved here reaches Drive in about 10 seconds; one added on Drive arrives within a minute. A full check (deletes, renames) runs every hour, adjustable.
- **In the background**: starts at login if you want, with a top bar icon that shows the state and has Sync Now, Pause and Open Folder.
- **Shares the folder with Windows**: on a dual-boot PC, point Cirrus at the same folder the Windows Drive app uses. Files already there are not downloaded again, and names Windows can't store (`:` `?` `*`...) are kept with lookalike characters, as rclone does on Windows.
- **Safe**: the first sync shows what it will download and upload, file by file with a preview, before doing anything, and deletes nothing. If more than half of one side disappears (a wrong folder, an unmounted disk), Cirrus stops and asks.
- Google Docs, Sheets and Slides are skipped (they are not real files), as are the `.gdoc`/`.gsheet` shortcuts and `desktop.ini` the Windows app leaves.

| First sync | Syncing |
|---|---|
| ![Choosing the folder and checking the first sync](docs/screenshots/setup.png) | ![A sync in progress](docs/screenshots/syncing.png) |

## Install

Needs rclone, GTK 4.12+ and libadwaita 1.6+. Download a package from the [latest release](https://github.com/tuzkituan/cirrus/releases/latest):

- Arch: `sudo pacman -U cirrus-*.pkg.tar.zst`
- Debian 13, Ubuntu 24.04 and later: `sudo apt install ./cirrus_*_amd64.deb`
- Fedora: `sudo dnf install ./cirrus-*.rpm`
- Anything else: unpack `cirrus-*-linux-x86_64.tar.gz` and run `scripts/install.sh` (installs to `~/.local`, no root)

From source (needs Rust): `scripts/install.sh`.

On a dual-boot PC with the folder on an NTFS disk, turn off Windows Fast Startup, or Linux can't write to the disk safely.

## Signing in

Cirrus opens Google's sign-in page in the browser. rclone's shared Google client is often rate-limited; if sign-in fails with `rate_limit_exceeded`, create your own OAuth client (Google Cloud Console, APIs & Services, Credentials, a Desktop app client with the Drive API enabled) and enter it under "Use your own Google client".

## Where things are

- Settings: `~/.config/cirrus/config.toml`
- Google sign-in (rclone remote `gdrive`): `~/.config/cirrus/rclone.conf`, separate from any rclone setup of your own
- Sync state: `~/.local/state/cirrus/bisync`
- What each sync did, and why one failed: `~/.local/state/cirrus/sync.log`
