//! The top bar icon (StatusNotifierItem; GNOME shows it with the AppIndicator extension).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, StandardItem};

#[derive(Debug, Clone, Copy)]
pub enum Cmd {
    Show,
    SyncNow,
    TogglePause,
    OpenFolder,
    Quit,
}

pub struct Tray {
    pub status: String,
    pub icon: &'static str,
    pub paused: bool,
    tx: async_channel::Sender<Cmd>,
}

impl Tray {
    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send_blocking(cmd);
    }
}

/// The running icon.
pub struct Icon {
    handle: Handle<Tray>,
    generation: Arc<AtomicU64>,
}

impl Icon {
    /// Shows a new state after a short pause, and only the last of several quick changes: the
    /// AppIndicator extension can miss an icon change that follows another within milliseconds.
    pub fn set(&self, status: String, icon: &'static str, paused: bool) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let latest = self.generation.clone();
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            if latest.load(Ordering::SeqCst) == generation {
                handle.update(move |t| {
                    t.status = status;
                    t.icon = icon;
                    t.paused = paused;
                });
            }
        });
    }
}

/// Starts the icon; None when the desktop has no tray to show it in.
pub fn spawn(tx: async_channel::Sender<Cmd>) -> Option<Icon> {
    let tray = Tray {
        status: String::new(),
        icon: "weather-overcast-symbolic",
        paused: false,
        tx,
    };
    let handle = tray.spawn().map_err(|e| eprintln!("cirrus: no tray icon: {e}")).ok()?;
    Some(Icon {
        handle,
        generation: Arc::default(),
    })
}

fn item(label: &str, cmd: Cmd) -> MenuItem<Tray> {
    StandardItem {
        label: label.into(),
        activate: Box::new(move |t: &mut Tray| t.send(cmd)),
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "cirrus".into()
    }

    fn title(&self) -> String {
        "Cirrus".into()
    }

    fn icon_name(&self) -> String {
        self.icon.into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Cirrus".into(),
            description: self.status.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Cmd::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: self.status.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Sync Now", Cmd::SyncNow),
            item(
                if self.paused { "Resume Syncing" } else { "Pause Syncing" },
                Cmd::TogglePause,
            ),
            item("Open Folder", Cmd::OpenFolder),
            MenuItem::Separator,
            item("Show Cirrus", Cmd::Show),
            item("Quit", Cmd::Quit),
        ]
    }
}
