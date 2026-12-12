//! One two-way sync run: `rclone bisync` with its JSON log parsed into events.

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;

use crate::account::rclone;
use crate::config::bisync_dir;

/// The file the Windows OneDrive app marks its folder with.
pub(crate) const ONEDRIVE_MARKER: &str = ".849C9593-D756-4E56-8D6E-42412F2A707B";

/// Files the Windows Drive and OneDrive apps and Office leave in the folder, and Google Docs,
/// which are not real files: never synced in either direction.
pub const EXCLUDES: &[&str] = &[
    "desktop.ini",
    ONEDRIVE_MARKER,
    "*.gdoc",
    "*.gsheet",
    "*.gslides",
    "*.gdraw",
    "*.gform",
    "*.gmap",
    "*.gsite",
    "*.gjam",
    "*.gscript",
    ".tmp.drivedownload/**",
    ".tmp.driveupload/**",
    "~$*",
    ".~lock.*#",
    "Thumbs.db",
];

/// Whether a path (relative, `/`-separated) falls under `EXCLUDES`. Quick syncs filter their file
/// lists with this, since rclone takes no `--exclude` alongside `--files-from-raw`.
pub fn excluded(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    name == "desktop.ini"
        || name == "Thumbs.db"
        || name == ONEDRIVE_MARKER
        || [
            "gdoc", "gsheet", "gslides", "gdraw", "gform", "gmap", "gsite", "gjam", "gscript",
        ]
        .contains(&ext)
        || rel
            .split('/')
            .any(|c| c == ".tmp.drivedownload" || c == ".tmp.driveupload")
        || name.starts_with("~$")
        || (name.starts_with(".~lock.") && name.ends_with('#'))
}

pub struct Options {
    pub folder: PathBuf,
    pub remote: String,
    /// This account's bisync state (`Account::bisync_dir`).
    pub workdir: PathBuf,
    /// Rebuild bisync's listings from scratch: the first run, or after a critical error.
    pub resync: bool,
    pub dry_run: bool,
    /// Go on past the "too many deletes" safety check.
    pub force: bool,
    /// Copy just these files, newer wins, instead of a full bisync that lists everything.
    pub only: Option<Only>,
}

/// Files known to have changed (from the folder watcher and the cloud's change feed), relative to
/// the folder and the cloud root.
#[derive(Debug, Clone, Default)]
pub struct Only {
    pub up: Vec<String>,
    pub down: Vec<String>,
}

/// The file lists a quick sync hands rclone (`--files-from-raw`).
fn only_list(workdir: &Path, up: bool) -> PathBuf {
    workdir.join(if up { "quick-up.lst" } else { "quick-down.lst" })
}

/// Flags every rclone run takes.
fn common(a: &mut Vec<OsString>) {
    common_flags(a);
    for e in EXCLUDES {
        a.push("--exclude".into());
        a.push((*e).into());
    }
}

/// `common` without the excludes.
fn common_flags(a: &mut Vec<OsString>) {
    // Store names NTFS cannot hold (`:` `?` `*` and the like, trailing dots and spaces) with
    // lookalike Unicode characters, as rclone does on Windows, so the folder can sit on a disk
    // Windows also uses.
    a.push("--local-encoding".into());
    a.push(
        "Slash,LtGt,DoubleQuote,Colon,Question,Asterisk,Pipe,BackSlash,Ctl,RightSpace,RightPeriod,InvalidUtf8,Dot"
            .into(),
    );
    for s in [
        "--drive-skip-gdocs",
        "--fast-list",
        "--create-empty-src-dirs",
        "--use-json-log",
        "--stats",
        "1s",
    ] {
        a.push(s.into());
    }
    for s in ["--color", "NEVER", "-v"] {
        a.push(s.into());
    }
}

/// The rclone runs, in order, for one sync.
///
/// A normal run is one `bisync`. The first run (`resync`) is two one-way copies that keep the
/// newer copy of each file, then a `bisync --resync` that only records both sides. Files of the
/// same size count as the same there: the Windows app re-dates the files it uploads, so dates
/// differ for many identical files, and comparing their contents means reading every byte of the
/// folder. Later runs compare each side with its own last listing, so dates no longer matter.
pub fn steps(o: &Options) -> Vec<Vec<OsString>> {
    let local: OsString = o.folder.clone().into();
    let remote: OsString = o.remote.clone().into();
    let mut steps = Vec::new();
    if let Some(only) = &o.only {
        for (up, files, src, dst) in [(true, &only.up, &local, &remote), (false, &only.down, &remote, &local)] {
            if files.is_empty() {
                continue;
            }
            let mut a: Vec<OsString> = vec![
                "copy".into(),
                src.clone(),
                dst.clone(),
                "--files-from-raw".into(),
                only_list(&o.workdir, up).into(),
                "--update".into(),
                // Look up only the listed files, not the whole destination.
                "--no-traverse".into(),
            ];
            common_flags(&mut a);
            steps.push(a);
        }
        return steps;
    }
    if o.resync {
        for (src, dst) in [(&remote, &local), (&local, &remote)] {
            let mut a: Vec<OsString> = vec![
                "copy".into(),
                src.clone(),
                dst.clone(),
                "--update".into(),
                "--size-only".into(),
            ];
            common(&mut a);
            if o.dry_run {
                a.push("--dry-run".into());
            }
            steps.push(a);
        }
        if o.dry_run {
            return steps;
        }
    }
    let mut a: Vec<OsString> = vec![
        "bisync".into(),
        local,
        remote,
        "--workdir".into(),
        o.workdir.clone().into(),
    ];
    for s in [
        // Don't read every local file to hash it on each run (hundreds of GB on a big Drive).
        "--no-slow-hash",
        // The first sync matches files by size, and the Windows Drive app re-dates its uploads, so
        // the two sides' dates differ. Each side's changes are still found against its own last
        // listing; only the cross-check of the two listings, which would fail every run, is off.
        "--check-sync=false",
        "--conflict-resolve",
        "newer",
        "--conflict-loser",
        "num",
        "--resilient",
        "--recover",
        "--max-lock",
        "2m",
    ] {
        a.push(s.into());
    }
    common(&mut a);
    if o.resync {
        a.push("--resync".into());
        a.push("--size-only".into());
    }
    if o.dry_run {
        a.push("--dry-run".into());
    }
    if o.force {
        a.push("--force".into());
    }
    steps.push(a);
    steps
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Uploaded,
    Downloaded,
    DeletedLocal,
    DeletedRemote,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Stats(Stats),
    /// A run made of several rclone runs (the first sync) starts its `index`th (from 1).
    Step {
        index: usize,
        total: usize,
        what: &'static str,
    },
    /// A file changed, or with --dry-run would change.
    Change {
        path: String,
        change: Change,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done,
    /// bisync lost track and needs --resync, which the user must approve: it can bring back
    /// files deleted on one side.
    NeedsResync(String),
    /// More than half of one side would be deleted.
    TooManyDeletes(String),
    Failed(String),
}

#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    level: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    object: String,
    #[serde(default, rename = "objectType")]
    object_type: String,
    stats: Option<Stats>,
}

/// rclone's running totals, logged every second.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Stats {
    pub bytes: u64,
    pub total_bytes: u64,
    pub transfers: u64,
    pub total_transfers: u64,
    /// Files and folders listed on both sides so far; the only progress while bisync lists.
    pub listed: u64,
    pub checks: u64,
    pub total_checks: u64,
    /// Seconds since rclone started.
    pub elapsed_time: f64,
    /// Bytes per second.
    pub speed: f64,
    /// Seconds left for the transfers, when rclone can tell.
    pub eta: Option<f64>,
    /// The files being copied right now.
    pub transferring: Vec<Transfer>,
}

/// One file being copied.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Transfer {
    pub name: String,
    pub size: u64,
    pub bytes: u64,
    pub percentage: u32,
    /// Bytes per second.
    pub speed: f64,
}

impl Transfer {
    /// The file's name, without the `.<hash>.partial` rclone adds while it downloads.
    pub fn file_name(&self) -> &str {
        self.name
            .strip_suffix(".partial")
            .and_then(|n| n.rsplit_once('.'))
            .filter(|(_, hash)| hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .map_or(&self.name, |(n, _)| n)
    }
}

pub fn parse_line(line: &str) -> Option<Event> {
    let l: Line = serde_json::from_str(line).ok()?;
    if let Some(s) = l.stats {
        return Some(Event::Stats(s));
    }
    if l.level == "error" || l.level == "critical" {
        let msg = if l.object.is_empty() {
            l.msg
        } else {
            format!("{}: {}", l.object, l.msg)
        };
        return Some(Event::Error(msg.trim().to_string()));
    }
    // The logged object is the source of a copy and the target of a delete.
    let local = l.object_type.contains("local.");
    let msg = l.msg.as_str();
    let change = if msg.starts_with("Copied") || msg.starts_with("Skipped copy as --dry-run") {
        if local { Change::Uploaded } else { Change::Downloaded }
    } else if msg.starts_with("Deleted") || msg.starts_with("Skipped delete as --dry-run") {
        if local {
            Change::DeletedLocal
        } else {
            Change::DeletedRemote
        }
    } else {
        return None;
    };
    if l.object.is_empty() || l.object_type.is_empty() {
        return None;
    }
    Some(Event::Change { path: l.object, change })
}

fn outcome(errors: &[String]) -> Outcome {
    // First line of the first error that says what went wrong.
    let find = |pat: &str| {
        errors
            .iter()
            .find(|e| e.contains(pat))
            .map(|e| e.lines().next().unwrap_or_default().trim().to_string())
    };
    if let Some(m) = find("too many deletes") {
        Outcome::TooManyDeletes(m)
    } else if let Some(m) = find("Must run --resync").or_else(|| find("cannot find prior Path1 or Path2 listings")) {
        Outcome::NeedsResync(m)
    } else {
        let last = errors.iter().rev().find(|e| !e.starts_with("Bisync aborted"));
        Outcome::Failed(
            last.or(errors.last())
                .map(|e| e.lines().next().unwrap_or_default().trim().to_string())
                .unwrap_or_else(|| "rclone failed".into()),
        )
    }
}

/// Runs the sync to the end. `on_spawn` gets each rclone's pid, so the caller can interrupt it.
pub fn run(o: &Options, mut on_spawn: impl FnMut(u32), mut on_event: impl FnMut(Event)) -> Outcome {
    if !Path::new(&o.folder).is_dir() {
        return Outcome::Failed(format!("{} is not there", o.folder.display()));
    }
    if let Err(e) = std::fs::create_dir_all(&o.workdir) {
        return Outcome::Failed(e.to_string());
    }
    let mut log = open_log();
    if let Some(only) = &o.only {
        for (up, files) in [(true, &only.up), (false, &only.down)] {
            let files: Vec<&str> = files.iter().map(String::as_str).filter(|f| !excluded(f)).collect();
            if let Err(e) = std::fs::write(only_list(&o.workdir, up), files.join("\n")) {
                return Outcome::Failed(e.to_string());
            }
        }
    }
    let steps = steps(o);
    let quick: Vec<&str> = o
        .only
        .iter()
        .flat_map(|only| {
            [
                (&only.up, "Uploading changed files"),
                (&only.down, "Downloading changed files"),
            ]
            .into_iter()
            .filter(|(f, _)| !f.is_empty())
            .map(|(_, n)| n)
        })
        .collect();
    let names: &[&str] = match (o.resync, o.dry_run) {
        _ if o.only.is_some() => &quick,
        (true, true) => &["Looking at what to download", "Looking at what to upload"],
        (true, false) => &[
            "Downloading new and newer files",
            "Uploading new and newer files",
            "Saving the sync state",
        ],
        _ => &[],
    };
    for (i, args) in steps.iter().enumerate() {
        if let Some(what) = names.get(i) {
            on_event(Event::Step {
                index: i + 1,
                total: steps.len(),
                what,
            });
        }
        if let Some(f) = log.as_mut() {
            let _ = writeln!(
                f,
                "\n=== {} rclone {}",
                now(),
                args.join(" ".as_ref()).to_string_lossy()
            );
        }
        let out = run_one(args, &mut log, &mut on_spawn, &mut on_event);
        if let Some(f) = log.as_mut() {
            let _ = writeln!(f, "=== {} {out:?}", now());
        }
        if out != Outcome::Done {
            return out;
        }
    }
    Outcome::Done
}

/// A plain-text rclone line without its `2026/12/11 11:25:53 CRITICAL: ` prefix.
fn plain_message(line: &str) -> String {
    let rest = line
        .splitn(3, ' ')
        .nth(2)
        .filter(|_| line.as_bytes().get(4) == Some(&b'/'));
    let msg = rest.and_then(|r| r.split_once(": ").map(|(_, m)| m)).unwrap_or(line);
    let mut c = msg.trim().chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Where every run's rclone messages go (not the per-second stats), to find out why one failed.
pub fn log_file() -> PathBuf {
    bisync_dir().with_file_name("sync.log")
}

/// Appends to the log, moving it to `sync.log.old` once it passes 5 MB.
fn open_log() -> Option<File> {
    let path = log_file();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5_000_000) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    File::options().create(true).append(true).open(path).ok()
}

fn now() -> String {
    std::process::Command::new("date")
        .arg("+%F %T")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn run_one(
    args: &[OsString],
    log: &mut Option<File>,
    on_spawn: &mut impl FnMut(u32),
    on_event: &mut impl FnMut(Event),
) -> Outcome {
    let mut child = match rclone()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("could not run rclone: {e}")),
    };
    on_spawn(child.id());
    let mut errors = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let parsed = parse_line(&line);
            // Changes, errors and warnings: the per-file info lines of a big resync run to tens of MB.
            if let Some(f) = log.as_mut()
                && (matches!(parsed, Some(Event::Change { .. } | Event::Error(_)))
                    || !line.starts_with('{')
                    || line.contains(r#""level":"warning""#)
                    || line.contains(r#""level":"notice""#))
            {
                let _ = writeln!(f, "{line}");
            }
            match parsed {
                Some(Event::Error(e)) => {
                    errors.push(e.clone());
                    on_event(Event::Error(e));
                }
                Some(ev) => on_event(ev),
                // Plain text: rclone failed before its JSON logger started.
                None if !line.starts_with('{') && !line.trim().is_empty() => errors.push(plain_message(&line)),
                None => {}
            }
        }
    }
    match child.wait() {
        Ok(s) if s.success() => Outcome::Done,
        Ok(_) => outcome(&errors),
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(resync: bool, dry_run: bool) -> Options {
        Options {
            folder: "/data/Drive".into(),
            remote: "gdrive:".into(),
            workdir: "/state/bisync/gdrive".into(),
            resync,
            dry_run,
            force: false,
            only: None,
        }
    }

    #[test]
    fn quick_sync_copies_only_the_listed_files() {
        let o = Options {
            only: Some(Only {
                up: vec![],
                down: vec!["a/b.txt".into()],
            }),
            ..opts(false, false)
        };
        let s = steps(&o);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0][1], "gdrive:");
        assert!(has(&s[0], "--files-from-raw") && has(&s[0], "--update") && has(&s[0], "--no-traverse"));
        assert!(!has(&s[0], "bisync") && !has(&s[0], "--exclude"));
    }

    #[test]
    fn plain_lines_lose_the_timestamp() {
        assert_eq!(
            plain_message("2026/12/11 11:25:53 CRITICAL: failed to do it: because"),
            "Failed to do it: because"
        );
        assert_eq!(plain_message("Usage: rclone"), "Usage: rclone");
    }

    #[test]
    fn excludes_what_the_windows_app_leaves() {
        for p in [
            "a/desktop.ini",
            "Doc.gdoc",
            ".849C9593-D756-4E56-8D6E-42412F2A707B",
            "x/.tmp.drivedownload/1",
            "~$report.docx",
            "d/.~lock.a.odt#",
        ] {
            assert!(excluded(p), "{p}");
        }
        for p in ["a/report.docx", "photo.jpg", "gdoc.txt", "notes.gdocx"] {
            assert!(!excluded(p), "{p}");
        }
    }

    fn has(a: &[OsString], s: &str) -> bool {
        a.iter().any(|x| x == s)
    }

    #[test]
    fn normal_run_is_one_bisync() {
        let s = steps(&opts(false, false));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0][..3], ["bisync", "/data/Drive", "gdrive:"].map(OsString::from));
        assert!(has(&s[0], "--no-slow-hash") && !has(&s[0], "--resync") && !has(&s[0], "--size-only"));
        assert!(has(&s[0], "--check-sync=false"));
        let w = s[0].iter().position(|x| x == "--workdir").unwrap();
        assert_eq!(s[0][w + 1], "/state/bisync/gdrive");
        let i = s[0].iter().position(|x| x == "*.gdoc").unwrap();
        assert_eq!(s[0][i - 1], "--exclude");
    }

    #[test]
    fn first_run_copies_newer_both_ways_then_records() {
        let s = steps(&opts(true, false));
        assert_eq!(s.len(), 3);
        assert_eq!(s[0][..3], ["copy", "gdrive:", "/data/Drive"].map(OsString::from));
        assert_eq!(s[1][..3], ["copy", "/data/Drive", "gdrive:"].map(OsString::from));
        for c in &s[..2] {
            assert!(has(c, "--update") && has(c, "--size-only") && has(c, "--exclude"));
        }
        assert!(has(&s[2], "--resync") && has(&s[2], "--size-only"));
    }

    #[test]
    fn first_run_check_is_the_copies_dry() {
        let s = steps(&opts(true, true));
        assert_eq!(s.len(), 2);
        assert!(s.iter().all(|c| c[0] == "copy" && has(c, "--dry-run")));
    }

    #[test]
    fn parses_stats() {
        let l = r#"{"level":"info","msg":"stats","stats":{"bytes":10,"totalBytes":40,"transfers":1,"totalTransfers":4,"listed":900,"elapsedTime":2.5,"eta":3,"transferring":[{"bytes":5,"eta":1,"group":"g","name":"a/b.mp4","percentage":50,"size":10,"speed":2.5,"speedAvg":2}]},"time":"x"}"#;
        assert_eq!(
            parse_line(l),
            Some(Event::Stats(Stats {
                bytes: 10,
                total_bytes: 40,
                transfers: 1,
                total_transfers: 4,
                listed: 900,
                elapsed_time: 2.5,
                eta: Some(3.0),
                transferring: vec![Transfer {
                    name: "a/b.mp4".into(),
                    size: 10,
                    bytes: 5,
                    percentage: 50,
                    speed: 2.5
                }],
                ..Default::default()
            }))
        );
    }

    #[test]
    fn parses_changes_by_side() {
        let up = r#"{"level":"info","msg":"Copied (new)","object":"a/b.txt","objectType":"*local.Object"}"#;
        let down =
            r#"{"level":"info","msg":"Copied (replaced existing)","object":"c.pdf","objectType":"*drive.Object"}"#;
        let del = r#"{"level":"info","msg":"Deleted","object":"d","objectType":"*local.Object"}"#;
        let dry = r#"{"level":"notice","msg":"Skipped copy as --dry-run is set (size 1Ki)","object":"e","objectType":"*drive.Object"}"#;
        let ch = |l| match parse_line(l) {
            Some(Event::Change { change, .. }) => change,
            other => panic!("{other:?}"),
        };
        assert_eq!(ch(up), Change::Uploaded);
        assert_eq!(ch(down), Change::Downloaded);
        assert_eq!(ch(del), Change::DeletedLocal);
        assert_eq!(ch(dry), Change::Downloaded);
        assert_eq!(parse_line(r#"{"level":"info","msg":"Bisync starting"}"#), None);
    }

    #[test]
    fn classifies_failures() {
        let e = |s: &str| vec![s.to_string()];
        assert!(matches!(
            outcome(&e("Bisync aborted. Must run --resync to recover.")),
            Outcome::NeedsResync(_)
        ));
        assert!(matches!(
            outcome(&e("Safety abort: too many deletes (>50%, 9 of 10) on Path1")),
            Outcome::TooManyDeletes(_)
        ));
        assert!(matches!(outcome(&e("couldn't connect")), Outcome::Failed(_)));
        let lost = vec![
            "Bisync critical error: cannot find prior Path1 or Path2 listings, likely due to critical error on prior run \nTip: x".to_string(),
            "Bisync aborted. Error is retryable without --resync due to --resilient mode.".to_string(),
        ];
        assert_eq!(
            outcome(&lost),
            Outcome::NeedsResync(
                "Bisync critical error: cannot find prior Path1 or Path2 listings, likely due to critical error on prior run".into()
            )
        );
        let retry = vec![
            "a.txt: failed to copy: timeout".to_string(),
            "Bisync aborted. Error is retryable without --resync due to --resilient mode.".to_string(),
        ];
        assert_eq!(
            outcome(&retry),
            Outcome::Failed("a.txt: failed to copy: timeout".into())
        );
    }

    #[test]
    fn hides_the_partial_suffix() {
        let t = |name: &str| Transfer {
            name: name.into(),
            ..Default::default()
        };
        assert_eq!(t("a/big.bin.42a0d81b.partial").file_name(), "a/big.bin");
        assert_eq!(t("a/big.bin").file_name(), "a/big.bin");
        assert_eq!(t("notes.partial").file_name(), "notes.partial");
    }
}
