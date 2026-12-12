# Cirrus

Two-way Google Drive and OneDrive sync for GNOME, any number of accounts side by side: Rust, GTK 4 + libadwaita, `rclone bisync` as a subprocess. Same layout and style as `nism`/`nidm`.

- `crates/core` (no GTK): `config.rs` settings (`[[account]]` list; a 0.1 single-account config migrates into the account `gdrive`) and XDG paths, `account.rs` one rclone remote per account in Cirrus's own `rclone.conf`, its id also naming its bisync workdir `bisync/<id>`, `sync.rs` bisync args + JSON log parsing (`--use-json-log -v`), `watch.rs` inotify via `notify`, and the cloud change feed via `rclone test changenotify` (1 min poll).
- `crates/app`: `engine.rs` one account's sync state and watchers; `page.rs` its tab (setup or status, its own activity, banner, pause); `ui.rs` the window (an `AdwViewStack` tab per account, switcher in the header, at the bottom below 680sp; the header's account menu acts on the visible tab), welcome page, Add Account dialog, settings, scheduler (5 s tick over every engine). Pause, full-check interval and name are per account. Two accounts may not sync the same or nested folders (`Config::folder_overlap`). A change on either side starts a quick sync 10 s later: `rclone copy --files-from-raw --update --no-traverse` of just the changed files, no listing. Deletes, renames' old names and Drive folder changes wait for the full bisync every `interval_min` (default 60). Changes a sync made itself are ignored (`pushed`/`pulled`), `tray.rs` StatusNotifierItem via `ksni` (blocking).
- Change direction comes from the log's `objectType`: the object is the copy source / delete target, `*local.*` = this computer.
- Normal bisync runs with `--check-sync=false`: the first sync matches by size and the Windows Drive app re-dates uploads, so the cross-check of the two listings fails every run.
- Each run's changes, warnings and errors go to `~/.local/state/cirrus/sync.log` (stats lines are left out).
- Never auto-run `--resync` or `--force`: both need the user's click (banner). `--resync` can bring back deleted files.
- Use only icon names that exist in Adwaita (`emblem-ok-symbolic` and `emblem-synchronizing-symbolic` don't).

## Testing

- `cargo test`, `cargo clippy --all-targets`.
- End to end without Google: an isolated `XDG_CONFIG_HOME`/`XDG_STATE_HOME`, `rclone --config <cfg>/cirrus/rclone.conf config create gdrive alias remote=<dir> token=x` (`is_connected` needs a token line), and `config.toml` with an `[[account]]` (`id`, `provider`, `name`, `folder`, `remote`). An alias remote's files log as `*local.*`, so the check counts its downloads as uploads. A `hasher` remote over a dir gives non-local `objectType`s to check upload/download labels.
- GUI: the `nested-gnome` skill. Its screenshots lag a step; take two. Narrow layout: `key:Super+Left` at 1280 px. To see a sync's progress, launch with `RCLONE_BWLIMIT=100k`.
