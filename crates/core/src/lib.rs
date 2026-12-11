//! Cirrus without the UI: settings, the Google account (an rclone remote) and two-way sync.

pub mod account;
pub mod config;
pub mod sync;
pub mod watch;

pub use config::Config;
