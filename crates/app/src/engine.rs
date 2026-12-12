//! One account's sync state and watchers. Its widgets are in `page.rs`, the scheduling in `ui.rs`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cirrus_core::config::Account;
use cirrus_core::sync::{Change, Event, Outcome};
use cirrus_core::watch;
use gtk::glib;

use crate::page::Page;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Normal,
    /// Past the "too many deletes" check.
    Force,
    /// Dry run of the first sync, to show what it will do.
    Check,
    /// The first sync (or a rebuild after bisync lost track).
    First,
    /// Copies just the files the watchers saw change, without listing everything.
    Quick,
}

pub enum Msg {
    FileChanged(Vec<PathBuf>),
    /// A file (true) or folder changed in the cloud (path from the cloud root).
    RemoteChanged(String, bool),
    Sync(Event),
    Done(Kind, Outcome),
}

/// Messages to the main loop, with the id of the account they are about.
pub type Sender = async_channel::Sender<(String, Msg)>;

pub struct Engine {
    pub id: String,
    pub page: Page,

    pub running: Cell<Option<Kind>>,
    /// rclone's pid while a sync runs.
    pub pid: Arc<Mutex<Option<u32>>>,
    pub stats_text: RefCell<String>,
    /// "Step 1 of 3: …" during the first sync.
    pub step_text: RefCell<String>,
    /// Changes counted by the dry run, by `Change as usize`.
    pub check: Cell<[usize; 4]>,
    /// The files the dry run listed, for Show Files.
    pub check_files: RefCell<Vec<(String, Change)>>,
    pub last_sync: RefCell<Option<glib::DateTime>>,
    pub last_try: Cell<Option<Instant>>,
    pub dirty_since: Cell<Option<Instant>>,
    /// File events until then come from the sync that just ended.
    pub quiet_until: Cell<Instant>,
    pub problem: RefCell<Option<Outcome>>,
    watcher: RefCell<Option<watch::Watcher>>,
    remote_watcher: RefCell<Option<watch::DriveWatcher>>,
    remote_watch_tried: Cell<Option<Instant>>,
    /// Cloud changes seen while a sync runs, sorted out when it ends.
    pub remote_pending: RefCell<Vec<(String, bool)>>,
    /// Files changed here and in the cloud since the last sync, for the next quick sync.
    pub pending_up: RefCell<BTreeSet<String>>,
    pub pending_down: RefCell<BTreeSet<String>>,
    /// A change a quick sync can't carry (a big new folder, a failed quick sync): list everything.
    pub full_wanted: Cell<bool>,
    /// Folder events seen while a sync runs, and the files that sync downloaded (whose events
    /// are its own), sorted out when it ends.
    pub local_pending: RefCell<Vec<PathBuf>>,
    pub pulled: RefCell<BTreeSet<PathBuf>>,
    /// What the last sync changed in the cloud, so its own changes don't start another sync.
    pub pushed: RefCell<Vec<String>>,
}

impl Engine {
    pub fn new(account: &Account) -> Rc<Self> {
        let page = Page::new(account);
        page.reset_setup(account);
        Rc::new(Self {
            id: account.id.clone(),
            page,
            running: Cell::new(None),
            pid: Arc::default(),
            stats_text: RefCell::default(),
            step_text: RefCell::default(),
            check: Cell::new([0; 4]),
            check_files: RefCell::default(),
            last_sync: RefCell::new(None),
            last_try: Cell::new(None),
            dirty_since: Cell::new(None),
            quiet_until: Cell::new(Instant::now()),
            problem: RefCell::new(None),
            watcher: RefCell::new(None),
            remote_watcher: RefCell::new(None),
            remote_watch_tried: Cell::new(None),
            remote_pending: RefCell::new(Vec::new()),
            pending_up: RefCell::new(BTreeSet::new()),
            pending_down: RefCell::new(BTreeSet::new()),
            full_wanted: Cell::new(false),
            local_pending: RefCell::new(Vec::new()),
            pulled: RefCell::new(BTreeSet::new()),
            pushed: RefCell::new(Vec::new()),
        })
    }

    pub fn stop_watchers(&self) {
        self.watcher.replace(None);
        self.remote_watcher.replace(None);
    }

    /// Stops watching and interrupts a running sync. rclone stops cleanly on SIGINT, so bisync's
    /// next run picks up where this one stopped.
    pub fn stop(&self) {
        self.stop_watchers();
        if let Some(pid) = *self.pid.lock().unwrap() {
            let _ = std::process::Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .status();
        }
    }

    /// Starts the folder watcher and the cloud change feed, again if rclone stopped (at most
    /// once a minute).
    pub fn keep_watchers(&self, folder: &Path, remote: &str, tx: &Sender) {
        if self.watcher.borrow().is_none() {
            let (tx, id) = (tx.clone(), self.id.clone());
            match watch::watch(folder, move |paths| {
                let _ = tx.send_blocking((id.clone(), Msg::FileChanged(paths)));
            }) {
                Ok(w) => {
                    self.watcher.replace(Some(w));
                }
                Err(e) => eprintln!("cirrus: cannot watch {}: {e}", folder.display()),
            }
        }
        if self
            .remote_watcher
            .borrow()
            .as_ref()
            .is_some_and(watch::DriveWatcher::alive)
            || self
                .remote_watch_tried
                .get()
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.remote_watch_tried.set(Some(Instant::now()));
        let (tx, id) = (tx.clone(), self.id.clone());
        match watch::watch_drive(remote, move |path, file| {
            let _ = tx.send_blocking((id.clone(), Msg::RemoteChanged(path, file)));
        }) {
            Ok(w) => {
                self.remote_watcher.replace(Some(w));
            }
            Err(e) => eprintln!("cirrus: cannot watch {remote}: {e}"),
        }
    }

    /// Whether a cloud change is one the last sync made: a file it uploaded or removed there, or
    /// a folder holding one. The cloud reports those a poll interval later.
    fn ours(&self, path: &str) -> bool {
        let pushed = self.pushed.borrow();
        path.is_empty()
            || pushed
                .iter()
                .any(|p| p == path || p.strip_prefix(path).is_some_and(|rest| rest.starts_with('/')))
    }

    /// A path the folder watcher reported: a file to upload, or a new folder's files. Deletes
    /// and renames' old names wait for the next full sync.
    pub fn note_local(&self, folder: &Path, path: &Path) {
        let Ok(rel) = path.strip_prefix(folder) else { return };
        if path.is_file() {
            self.pending_up.borrow_mut().insert(rel.to_string_lossy().into_owned());
        } else if path.is_dir() {
            // A folder moved in arrives as one event, without its files.
            let mut files = Vec::new();
            if files_under(path, &mut files, 2000) {
                let mut up = self.pending_up.borrow_mut();
                for f in files {
                    if let Ok(r) = f.strip_prefix(folder) {
                        up.insert(r.to_string_lossy().into_owned());
                    }
                }
            } else {
                self.full_wanted.set(true);
            }
        }
    }

    /// A change the cloud reported. New and changed files download in the next quick sync;
    /// folders (a trashed folder, say) wait for the next full sync.
    pub fn note_remote(&self, path: String, file: bool) {
        if self.ours(&path) || !file {
            return;
        }
        self.pending_down.borrow_mut().insert(path);
        self.dirty_since.set(Some(Instant::now()));
    }
}

/// 12345678 as "12,345,678".
pub fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Elapsed seconds as "m:ss".
pub fn clock(secs: f64) -> String {
    let s = secs as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// A path for display, with the home folder as `~`.
pub fn pretty(p: &Path) -> String {
    match std::env::var_os("HOME").and_then(|h| p.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => p.display().to_string(),
    }
}

/// Collects the files under `dir`; false when there are more than `max`.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>, max: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if !files_under(&p, out, max) {
                return false;
            }
        } else {
            out.push(p);
            if out.len() > max {
                return false;
            }
        }
    }
    true
}

pub fn problem_title(o: &Outcome) -> &'static str {
    match o {
        Outcome::Done => "Up to Date",
        Outcome::NeedsResync(_) => "Sync Needs a Resync",
        Outcome::TooManyDeletes(_) => "Sync Stopped to Protect Your Files",
        Outcome::Failed(_) => "Sync Failed",
    }
}

/// What went wrong, for an account whose cloud side is called `cloud`.
pub fn message(o: &Outcome, cloud: &str) -> String {
    match o {
        Outcome::Done => String::new(),
        Outcome::TooManyDeletes(m) => too_many_deletes(m, cloud),
        Outcome::NeedsResync(_) => "Cirrus lost track of what changed since the last sync.".into(),
        Outcome::Failed(m) => {
            let m = m.trim_end_matches('.');
            format!("{m}.")
        }
    }
}

/// "Safety abort: too many deletes (>50%, 4 of 5) on Path1 ..." in plain words.
fn too_many_deletes(m: &str, cloud: &str) -> String {
    let count = m
        .split_once(", ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(n, _)| n.to_string());
    let side = if m.contains("on Path2") {
        format!("in your {cloud}")
    } else {
        "in this folder".into()
    };
    match count {
        Some(n) => format!("{n} files were deleted {side}. Cirrus stopped before deleting them on the other side."),
        None => format!("Many files were deleted {side}. Cirrus stopped before deleting them on the other side."),
    }
}

pub fn last_synced(t: &Option<glib::DateTime>) -> String {
    let Some(t) = t else {
        return "Waiting for the next sync".into();
    };
    let now = glib::DateTime::now_local().unwrap();
    let mins = now.difference(t).as_minutes();
    match mins {
        0 => "Last synced just now".into(),
        1 => "Last synced a minute ago".into(),
        2..60 => format!("Last synced {mins} minutes ago"),
        _ => format!("Last synced at {}", t.format("%H:%M").unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_numbers_and_times() {
        assert_eq!(super::num(0), "0");
        assert_eq!(super::num(46741), "46,741");
        assert_eq!(super::num(1234567), "1,234,567");
        assert_eq!(super::clock(77.9), "1:17");
    }

    #[test]
    fn explains_too_many_deletes() {
        let m = r#"Safety abort: too many deletes (>50%, 4 of 5) on Path1 "/x/". Run with --force if desired."#;
        assert_eq!(
            super::too_many_deletes(m, "Drive"),
            "4 of 5 files were deleted in this folder. Cirrus stopped before deleting them on the other side."
        );
        let m = r#"Safety abort: too many deletes (>50%, 4 of 5) on Path2 "od:". Run with --force if desired."#;
        assert!(super::too_many_deletes(m, "OneDrive").contains("deleted in your OneDrive."));
    }
}
