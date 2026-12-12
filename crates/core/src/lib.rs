//! Cirrus without the UI: settings, the cloud accounts (rclone remotes) and two-way sync.

pub mod account;
pub mod config;
pub mod sync;
pub mod watch;

pub use config::Config;
