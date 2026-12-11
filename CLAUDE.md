# Cirrus

Two-way Google Drive sync for GNOME: Rust, GTK 4 + libadwaita, `rclone bisync` as a subprocess. Same layout and style as `nism`/`nidm`.

- `crates/core` (no GTK): `config.rs` settings and XDG paths, `account.rs` the rclone remote `gdrive` in Cirrus's own `rclone.conf`, `sync.rs` bisync args + JSON log parsing (`--use-json-log -v`), `watch.rs` inotify via `notify`, and the Drive change feed via `rclone test changenotify` (1 min poll).
- `crates/app`: `ui.rs` window, scheduler (5 s tick). A change on either side starts a quick sync 10 s later: `rclone copy --files-from-raw --update --no-traverse` of just the changed files, no listing. Deletes, renames' old names and Drive folder changes wait for the full bisync every `interval_min` (default 60). Changes a sync made itself are ignored (`pushed`/`pulled`), `tray.rs` StatusNotifierItem via `ksni` (blocking).
- Change direction comes from the log's `objectType`: the object is the copy source / delete target, `*local.*` = this computer.
- Normal bisync runs with `--check-sync=false`: the first sync matches by size and the Windows Drive app re-dates uploads, so the cross-check of the two listings fails every run.
- Each run's changes, warnings and errors go to `~/.local/state/cirrus/sync.log` (stats lines are left out).
- Never auto-run `--resync` or `--force`: both need the user's click (banner). `--resync` can bring back deleted files.
- Use only icon names that exist in Adwaita (`emblem-ok-symbolic` and `emblem-synchronizing-symbolic` don't).

## Testing

- `cargo test`, `cargo clippy --all-targets`.
- End to end without Google: an isolated `XDG_CONFIG_HOME`/`XDG_STATE_HOME`, `rclone --config <cfg>/cirrus/rclone.conf config create gdrive alias remote=<dir> token=x` (`is_connected` needs a token line), and `config.toml` with `folder` set. A `hasher` remote over a dir gives non-local `objectType`s to check upload/download labels.
- GUI: the `nested-gnome` skill. Its screenshots lag a step; take two.
