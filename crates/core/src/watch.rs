//! Tells when files in the synced folder change, so a sync can follow.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use notify::{EventKind, RecursiveMode, Watcher as _};

/// Calls `on_change` with the paths of every create, edit, rename or delete under `folder`.
/// Dropping the returned watcher stops it.
pub fn watch(folder: &Path, on_change: impl Fn(Vec<PathBuf>) + Send + 'static) -> notify::Result<Watcher> {
    let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && matches!(
                ev.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            let paths: Vec<PathBuf> = ev.paths.into_iter().filter(|p| !ignored(p)).collect();
            if !paths.is_empty() {
                on_change(paths);
            }
        }
    })?;
    w.watch(folder, RecursiveMode::Recursive)?;
    Ok(w)
}

/// Changes to files the sync skips anyway.
fn ignored(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    name == "desktop.ini"
        || name == crate::sync::ONEDRIVE_MARKER
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || name.ends_with(".partial")
        || p.components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with(".tmp.drive"))
}

pub type Watcher = notify::RecommendedWatcher;

/// Asks the cloud for its list of changes this often. Cheap: no listing of files.
const DRIVE_POLL: &str = "1m";

/// Watches the cloud (Drive, OneDrive) through its change feed (`rclone test changenotify`). Dropping it stops rclone.
pub struct DriveWatcher {
    child: Child,
    alive: Arc<AtomicBool>,
}

impl DriveWatcher {
    /// False once rclone has stopped (no network, signed out), so the caller can start a new one.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for DriveWatcher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Calls `on_change` with the path (relative to the cloud root) of every file or folder that
/// changes in the cloud, and whether it is a file, a poll interval after it happens.
pub fn watch_drive(remote: &str, on_change: impl Fn(String, bool) + Send + 'static) -> std::io::Result<DriveWatcher> {
    let mut cmd = crate::account::rclone();
    // Stop with Cirrus even when it is killed and never drops the watcher.
    // SAFETY: prctl is async-signal-safe and touches only the child's own state.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd
        .args(["test", "changenotify", remote, "--poll-interval", DRIVE_POLL])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().expect("piped");
    let alive = Arc::new(AtomicBool::new(true));
    let a = alive.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some((path, file)) = changed_path(&line)
                && !ignored(Path::new(&path))
            {
                on_change(path, file);
            }
        }
        a.store(false, Ordering::Relaxed);
    });
    Ok(DriveWatcher { child, alive })
}

/// The path in a changenotify line, `... NOTICE: "dir/file.txt": 1`, and whether it is a file
/// (rclone's entry type: 0 a folder, 1 a file).
fn changed_path(line: &str) -> Option<(String, bool)> {
    let rest = line.split_once("NOTICE: \"")?.1;
    let (path, kind) = rest.rsplit_once("\": ")?;
    Some((path.to_owned(), kind.trim() == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_changenotify_lines() {
        assert_eq!(
            changed_path(r#"2026/12/11 11:08:48 NOTICE: "a b/c: d.txt": 1"#),
            Some(("a b/c: d.txt".into(), true))
        );
        assert_eq!(
            changed_path(r#"2026/12/11 11:08:48 NOTICE: "a b": 0"#),
            Some(("a b".into(), false))
        );
        assert_eq!(
            changed_path("2026/12/11 11:08:27 NOTICE: Waiting for changes, polling every 10s"),
            None
        );
    }
}
