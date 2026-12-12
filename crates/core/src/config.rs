//! Settings in ~/.config/cirrus/config.toml and the folders Cirrus keeps its state in.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Drive,
    OneDrive,
}

impl Provider {
    /// The rclone backend.
    pub fn backend(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::OneDrive => "onedrive",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Drive => "Google Drive",
            Self::OneDrive => "OneDrive",
        }
    }

    /// The cloud side in sentences: "on Drive", "on OneDrive".
    pub fn cloud(self) -> &'static str {
        match self {
            Self::Drive => "Drive",
            Self::OneDrive => "OneDrive",
        }
    }

    /// The first account's rclone remote; later ones get a number.
    fn remote_name(self) -> &'static str {
        match self {
            Self::Drive => "gdrive",
            Self::OneDrive => "onedrive",
        }
    }
}

/// One cloud account and the local folder kept in sync with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    /// The rclone remote in Cirrus's rclone.conf, which also names its sync state folder.
    pub id: String,
    pub provider: Provider,
    /// Shown in the window: the provider's name, numbered when there are several.
    pub name: String,
    pub folder: Option<PathBuf>,
    /// The rclone path the folder mirrors: the whole drive unless changed by hand (for tests).
    pub remote: String,
    /// The first full sync (bisync --resync) of `folder` has finished.
    #[serde(default)]
    pub initialized: bool,
    /// The user started the first sync of `folder`: an unfinished one resumes on its own.
    #[serde(default)]
    pub first_sync_approved: bool,
    #[serde(default)]
    pub paused: bool,
    /// Minutes between full checks (bisync); changes found by the watchers sync sooner.
    #[serde(default = "default_interval")]
    pub interval_min: u32,
}

fn default_interval() -> u32 {
    60
}

impl Account {
    pub fn new(id: String, provider: Provider, name: String) -> Self {
        Self {
            remote: format!("{id}:"),
            id,
            provider,
            name,
            folder: None,
            initialized: false,
            first_sync_approved: false,
            paused: false,
            interval_min: default_interval(),
        }
    }

    /// A folder is chosen and its first sync started: it syncs on its own from now on.
    pub fn ready(&self) -> bool {
        self.folder.is_some() && (self.initialized || self.first_sync_approved)
    }

    /// Where bisync keeps this account's listings between runs.
    pub fn bisync_dir(&self) -> PathBuf {
        bisync_dir().join(&self.id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "account")]
    pub accounts: Vec<Account>,
    /// Settings of Cirrus 0.1, which synced one Google account: read once to make it an account.
    #[serde(skip_serializing)]
    interval_min: Option<u32>,
    #[serde(skip_serializing)]
    paused: bool,
    #[serde(skip_serializing)]
    folder: Option<PathBuf>,
    #[serde(skip_serializing)]
    remote: Option<String>,
    #[serde(skip_serializing)]
    initialized: bool,
    #[serde(skip_serializing)]
    first_sync_approved: bool,
}

impl Config {
    pub fn load() -> Self {
        let mut cfg: Self = std::fs::read_to_string(config_dir().join("config.toml"))
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default();
        let conf = std::fs::read_to_string(rclone_conf()).unwrap_or_default();
        if cfg.migrate(&conf) {
            move_legacy_state(&bisync_dir(), "gdrive");
            let _ = cfg.save();
        }
        cfg
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("config.toml"), toml::to_string(self)?)?;
        Ok(())
    }

    /// Turns a 0.1 setup (one Google account, the remote `gdrive`) into the first account.
    fn migrate(&mut self, rclone_conf: &str) -> bool {
        let signed_in = rclone_conf.lines().any(|l| l.trim() == "[gdrive]");
        if !self.accounts.is_empty() || !(signed_in || self.folder.is_some()) {
            return false;
        }
        let mut a = Account::new("gdrive".into(), Provider::Drive, Provider::Drive.name().into());
        a.folder = self.folder.take();
        a.remote = self.remote.take().unwrap_or(a.remote);
        a.initialized = self.initialized;
        a.first_sync_approved = self.first_sync_approved;
        a.paused = self.paused;
        a.interval_min = self.interval_min.unwrap_or(a.interval_min);
        self.accounts.push(a);
        true
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn account_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    /// A new account's remote name and display name, unused by any account or by `taken` (the
    /// remotes already in rclone.conf).
    pub fn new_names(&self, provider: Provider, taken: &[String]) -> (String, String) {
        let n = (1..)
            .find(|n| {
                let id = numbered(provider.remote_name(), *n, "");
                !taken.contains(&id) && self.account(&id).is_none()
            })
            .unwrap();
        let same = self.accounts.iter().filter(|a| a.provider == provider).count();
        let name = numbered(provider.name(), same + 1, " ");
        (numbered(provider.remote_name(), n, ""), name)
    }

    /// The account whose folder is `folder`, holds it, or sits inside it: two syncs of the same
    /// files would fight.
    pub fn folder_overlap(&self, folder: &Path, except: &str) -> Option<&Account> {
        self.accounts.iter().filter(|a| a.id != except).find(|a| {
            a.folder
                .as_deref()
                .is_some_and(|f| f.starts_with(folder) || folder.starts_with(f))
        })
    }
}

fn numbered(base: &str, n: usize, sep: &str) -> String {
    if n == 1 { base.into() } else { format!("{base}{sep}{n}") }
}

/// 0.1 kept the one account's listings straight in `bisync`: move them into its own folder.
fn move_legacy_state(bisync: &Path, id: &str) {
    if !bisync.is_dir() || bisync.join(id).exists() {
        return;
    }
    let old = bisync.with_file_name("bisync.0.1");
    if std::fs::rename(bisync, &old).is_ok() && std::fs::create_dir_all(bisync).is_ok() {
        let _ = std::fs::rename(&old, bisync.join(id));
    }
    for f in ["quick-up.lst", "quick-down.lst"] {
        let _ = std::fs::remove_file(bisync.with_file_name(f));
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("cirrus")
}

/// rclone's own config, separate from any the user keeps in ~/.config/rclone.
pub fn rclone_conf() -> PathBuf {
    config_dir().join("rclone.conf")
}

/// Holds each account's bisync listings, in a folder named after the account.
pub fn bisync_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("cirrus").join("bisync")
}

/// Cloud files downloaded to preview them before the first sync.
pub fn preview_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("cirrus").join("preview")
}

pub fn autostart_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
        .join("autostart")
        .join("io.github.tuzkituan.cirrus.desktop")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_the_one_google_account() {
        let old = "folder = \"/data/Google Drive\"\nremote = \"gdrive:\"\ninterval_min = 30\n\
                   paused = true\ninitialized = true\nfirst_sync_approved = true\n";
        let mut cfg: Config = toml::from_str(old).unwrap();
        assert!(cfg.migrate("[gdrive]\ntype = drive\n"));
        let a = &cfg.accounts[0];
        assert_eq!(
            (a.id.as_str(), a.provider, a.remote.as_str()),
            ("gdrive", Provider::Drive, "gdrive:")
        );
        assert_eq!(a.folder.as_deref(), Some(Path::new("/data/Google Drive")));
        assert!(a.initialized && a.first_sync_approved && a.paused);
        assert_eq!(a.interval_min, 30);

        let saved = toml::to_string(&cfg).unwrap();
        assert!(saved.starts_with("[[account]]"), "{saved}");
        let mut again: Config = toml::from_str(&saved).unwrap();
        assert!(!again.migrate("[gdrive]\n"));
        assert_eq!(again.accounts.len(), 1);
        assert!(again.accounts[0].paused && again.accounts[0].interval_min == 30);
    }

    #[test]
    fn signed_in_without_a_folder_still_migrates() {
        let mut cfg = Config::default();
        assert!(cfg.migrate("[gdrive]\n"));
        assert!(cfg.accounts[0].folder.is_none() && !cfg.accounts[0].ready());
        assert!(!cfg.accounts[0].paused && cfg.accounts[0].interval_min == 60);
        assert!(!Config::default().migrate(""));
    }

    #[test]
    fn moves_the_old_listings_into_the_account() {
        let state = std::env::temp_dir().join(format!("cirrus-test-{}", std::process::id()));
        let bisync = state.join("bisync");
        std::fs::create_dir_all(&bisync).unwrap();
        std::fs::write(bisync.join("a..gdrive_.path1.lst"), "x").unwrap();
        std::fs::write(state.join("quick-up.lst"), "x").unwrap();
        move_legacy_state(&bisync, "gdrive");
        assert!(bisync.join("gdrive/a..gdrive_.path1.lst").is_file());
        assert!(!state.join("quick-up.lst").exists() && !state.join("bisync.0.1").exists());
        // Already moved: left alone.
        move_legacy_state(&bisync, "gdrive");
        assert!(bisync.join("gdrive/a..gdrive_.path1.lst").is_file());
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn names_new_accounts() {
        let mut cfg = Config::default();
        assert_eq!(
            cfg.new_names(Provider::OneDrive, &[]),
            ("onedrive".into(), "OneDrive".into())
        );
        cfg.migrate("[gdrive]\n");
        assert_eq!(
            cfg.new_names(Provider::Drive, &["gdrive2".into()]),
            ("gdrive3".into(), "Google Drive 2".into())
        );
    }

    #[test]
    fn finds_overlapping_folders() {
        let mut cfg = Config::default();
        cfg.migrate("[gdrive]\n");
        cfg.accounts[0].folder = Some("/data/Drive".into());
        assert!(cfg.folder_overlap(Path::new("/data/Drive"), "x").is_some());
        assert!(cfg.folder_overlap(Path::new("/data/Drive/Work"), "x").is_some());
        assert!(cfg.folder_overlap(Path::new("/data"), "x").is_some());
        assert!(cfg.folder_overlap(Path::new("/data/Drive2"), "x").is_none());
        assert!(cfg.folder_overlap(Path::new("/data/Drive"), "gdrive").is_none());
    }
}
