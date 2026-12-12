//! Cloud accounts, each held as an rclone remote in Cirrus's own rclone config.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::config::{Account, Provider, rclone_conf};

pub fn rclone() -> Command {
    let mut cmd = Command::new("rclone");
    cmd.arg("--config").arg(rclone_conf());
    cmd
}

pub fn rclone_installed() -> bool {
    Command::new("rclone")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The remotes in Cirrus's rclone config.
pub fn remotes() -> Vec<String> {
    rclone()
        .arg("listremotes")
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim_end_matches(':').to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// The remote exists and holds a sign-in token.
pub fn is_connected(id: &str) -> bool {
    rclone().args(["config", "show", id]).output().is_ok_and(|o| {
        o.status.success()
            && String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.starts_with("token = "))
    })
}

/// Gives up on a sign-in left unfinished in the browser, so rclone does not hold its login port.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

/// Creates the remote `id`. rclone opens the browser to sign in and blocks until it is done.
/// `client` is the user's own OAuth client (id, secret). Without one rclone uses its shared
/// client, which Google rate-limits for sign-ins and traffic.
///
/// For OneDrive rclone then takes the account's own drive (personal or work), the default.
pub fn connect(id: &str, provider: Provider, client: Option<(String, String)>) -> anyhow::Result<()> {
    let mut cmd = rclone();
    cmd.args(["config", "create", id, provider.backend()]);
    if provider == Provider::Drive {
        cmd.arg("scope=drive");
    }
    if let Some((id, secret)) = client {
        cmd.arg(format!("client_id={id}"))
            .arg(format!("client_secret={secret}"));
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run rclone")?;
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if start.elapsed() > SIGN_IN_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let err = reader.join().unwrap_or_default();
    if status.is_some_and(|s| s.success()) && is_connected(id) {
        return Ok(());
    }
    // A refused sign-in still leaves the remote behind, without a token.
    let _ = rclone().args(["config", "delete", id]).output();
    if status.is_none() {
        bail!("it was not finished in the browser within 5 minutes");
    }
    bail!("{}", error_line(&err).unwrap_or("it did not finish".into()));
}

/// The line of rclone's output that names the error, without the timestamp.
fn error_line(out: &str) -> Option<String> {
    let line = out
        .lines()
        .find(|l| l.contains("rror:"))
        .or_else(|| out.lines().rfind(|l| !l.trim().is_empty()))?;
    let line = line.split_once("rror: ").map_or(line, |(_, rest)| rest);
    Some(line.trim().to_string())
}

/// Downloads one cloud file (`rel` under `remote`) to `dest`, to look at it without syncing.
pub fn download_file(remote: &str, rel: &str, dest: &std::path::Path) -> anyhow::Result<()> {
    let src = if remote.ends_with(':') || remote.ends_with('/') {
        format!("{remote}{rel}")
    } else {
        format!("{remote}/{rel}")
    };
    let out = rclone()
        .arg("copyto")
        .arg(&src)
        .arg(dest)
        .args(["--drive-skip-gdocs"])
        .output()
        .context("could not run rclone")?;
    if !out.status.success() {
        bail!(
            "{}",
            error_line(&String::from_utf8_lossy(&out.stderr)).unwrap_or_default()
        );
    }
    if !dest.exists() {
        bail!("it is not there");
    }
    Ok(())
}

/// Removes the remote and its sync state; the local folder and the cloud files are left alone.
pub fn disconnect(account: &Account) {
    let _ = rclone().args(["config", "delete", &account.id]).output();
    let _ = std::fs::remove_dir_all(account.bisync_dir());
}

pub struct Quota {
    pub used: u64,
    pub total: Option<u64>,
}

pub fn quota(id: &str) -> anyhow::Result<Quota> {
    let out = rclone().args(["about", &format!("{id}:"), "--json"]).output()?;
    if !out.status.success() {
        bail!("{}", last_line(&out.stderr).unwrap_or_default());
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    Ok(Quota {
        used: v["used"].as_u64().unwrap_or(0),
        total: v["total"].as_u64(),
    })
}

fn last_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    #[test]
    fn error_line_drops_the_timestamp() {
        let out = "2026/12/11 09:49:58 NOTICE: Make sure your Redirect URL is set\n\
                   Error: config failed to refresh token: bind: address already in use\nUsage:\n";
        assert_eq!(
            super::error_line(out).unwrap(),
            "config failed to refresh token: bind: address already in use"
        );
    }
}
