//! The top bar icon (StatusNotifierItem; GNOME shows it with the AppIndicator extension).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, StandardItem, SubMenu};

#[derive(Debug, Clone)]
pub enum Cmd {
    Show,
    SyncNow,
    TogglePause,
    /// The folder of the account with this id.
    OpenFolder(String),
    Quit,
}

/// What the icon shows: the state of every account, summed up.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub status: String,
    pub icon: &'static str,
    /// Every account is paused.
    pub paused: bool,
    /// The accounts whose folder can be opened: (id, name).
    pub folders: Vec<(String, String)>,
}

pub struct Tray {
    state: State,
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
    pub fn set(&self, state: State) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let latest = self.generation.clone();
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            if latest.load(Ordering::SeqCst) == generation {
                handle.update(move |t| t.state = state);
            }
        });
    }
}

/// Starts the icon; None when the desktop has no tray to show it in.
pub fn spawn(tx: async_channel::Sender<Cmd>) -> Option<Icon> {
    let tray = Tray {
        state: State {
            icon: "weather-overcast-symbolic",
            ..State::default()
        },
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
        activate: Box::new(move |t: &mut Tray| t.send(cmd.clone())),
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
        self.state.icon.into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Cirrus".into(),
            description: self.state.status.clone(),
            ..Default::default()
        }
    }

    // Without an Activate method the AppIndicator extension opens the menu at once instead of
    // waiting out the double-click interval; "Show Cirrus" opens the window.
    const MENU_ON_ACTIVATE: bool = true;

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = &self.state;
        let open = match s.folders.as_slice() {
            [] => None,
            [(id, _)] => Some(item("Open Folder", Cmd::OpenFolder(id.clone()))),
            many => Some(
                SubMenu {
                    label: "Open Folder".into(),
                    submenu: many
                        .iter()
                        .map(|(id, name)| item(name, Cmd::OpenFolder(id.clone())))
                        .collect(),
                    ..Default::default()
                }
                .into(),
            ),
        };
        let mut menu = vec![
            StandardItem {
                label: s.status.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Sync Now", Cmd::SyncNow),
            item(
                match (s.paused, s.folders.len() > 1) {
                    (true, true) => "Resume All",
                    (false, true) => "Pause All",
                    (true, false) => "Resume Syncing",
                    (false, false) => "Pause Syncing",
                },
                Cmd::TogglePause,
            ),
        ];
        menu.extend(open);
        menu.extend([
            MenuItem::Separator,
            item("Show Cirrus", Cmd::Show),
            item("Quit", Cmd::Quit),
        ]);
        menu
    }
}
