//! The window, the sync scheduler and the glue to the tray icon.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adw::prelude::*;
use cirrus_core::sync::{self, Change, Event, Outcome};
use cirrus_core::{Config, account, config, watch};
use gtk::{gio, glib};

use crate::tray::{self, Cmd};

const APP_ID: &str = "io.github.tuzkituan.cirrus";
/// Quiet time after a local change before syncing it.
const DEBOUNCE: Duration = Duration::from_secs(10);
const MAX_ACTIVITY: usize = 50;

const CSS: &str = "
.status-icon { color: alpha(currentColor, 0.5); }
.status-icon.busy { color: @accent_color; }
.status-icon.ok { color: @success_color; }
.status-icon.warn { color: @warning_color; }
.status-card { padding: 20px; }
.stat { padding: 10px 14px; border-radius: 10px; background: alpha(currentColor, 0.06); }
.stat-value { font-size: 1.15em; font-weight: 700; font-feature-settings: 'tnum'; }
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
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

enum Msg {
    FileChanged(Vec<PathBuf>),
    /// A file (true) or folder changed on Drive (path from the Drive root).
    DriveChanged(String, bool),
    Sync(Event),
    Done(Kind, Outcome),
}

pub fn run() -> glib::ExitCode {
    let background = std::env::args().any(|a| a == "--background");
    let app = adw::Application::builder().application_id(APP_ID).build();
    let ui: RefCell<Option<Rc<Ui>>> = RefCell::new(None);
    app.connect_activate(move |app| {
        if let Some(ui) = ui.borrow().as_ref() {
            ui.window.present();
            return;
        }
        let new = Ui::build(app);
        if !background || new.stack.visible_child_name().as_deref() != Some("main") {
            new.window.present();
        }
        *ui.borrow_mut() = Some(new);
    });
    // GApplication would reject --background; it is read above.
    app.run_with_args(&std::env::args().take(1).collect::<Vec<_>>())
}

/// Runs `work` on a thread and hands its result to `done` on the main loop.
fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            done(v);
        }
    });
}

struct Ui {
    app: adw::Application,
    window: adw::ApplicationWindow,
    stack: gtk::Stack,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    connect_btn: gtk::Button,
    client_id: adw::EntryRow,
    client_secret: adw::PasswordEntryRow,
    folder_row: adw::ActionRow,
    check_btn: gtk::Button,
    summary: gtk::Label,
    check_progress: gtk::ProgressBar,
    start_btn: gtk::Button,
    status_icon: gtk::Image,
    status_title: gtk::Label,
    status_detail: gtk::Label,
    progress: gtk::ProgressBar,
    sync_btn: gtk::Button,
    pause_btn: gtk::Button,
    open_btn: gtk::Button,
    tiles_box: gtk::Box,
    now_group: adw::PreferencesGroup,
    now_list: gtk::ListBox,
    /// The live numbers: (value, caption).
    tiles: [(gtk::Label, gtk::Label); 4],
    activity: gtk::ListBox,
    activity_len: Cell<usize>,

    cfg: RefCell<Config>,
    running: Cell<Option<Kind>>,
    /// rclone's pid while a sync runs.
    pid: Arc<Mutex<Option<u32>>>,
    stats_text: RefCell<String>,
    /// "Step 1 of 3: …" during the first sync.
    step_text: RefCell<String>,
    /// Changes counted by the dry run, by `Change as usize`.
    check: Cell<[usize; 4]>,
    /// The files the dry run listed, for Show Files.
    check_files: RefCell<Vec<(String, Change)>>,
    files_btn: gtk::Button,
    last_sync: RefCell<Option<glib::DateTime>>,
    last_try: Cell<Option<Instant>>,
    dirty_since: Cell<Option<Instant>>,
    /// File events until then come from the sync that just ended.
    quiet_until: Cell<Instant>,
    problem: RefCell<Option<Outcome>>,
    watcher: RefCell<Option<watch::Watcher>>,
    drive_watcher: RefCell<Option<watch::DriveWatcher>>,
    drive_watch_tried: Cell<Option<Instant>>,
    /// Drive changes seen while a sync runs, sorted out when it ends.
    drive_pending: RefCell<Vec<(String, bool)>>,
    /// Files changed here and on Drive since the last sync, for the next quick sync.
    pending_up: RefCell<BTreeSet<String>>,
    pending_down: RefCell<BTreeSet<String>>,
    /// A change a quick sync can't carry (a big new folder, a failed quick sync): list everything.
    full_wanted: Cell<bool>,
    /// Folder events seen while a sync runs, and the files that sync downloaded (whose events
    /// are its own), sorted out when it ends.
    local_pending: RefCell<Vec<PathBuf>>,
    pulled: RefCell<BTreeSet<PathBuf>>,
    /// What the last sync changed on Drive, so its own changes don't start another sync.
    pushed: RefCell<Vec<String>>,
    tx: async_channel::Sender<Msg>,
    tray: Option<tray::Icon>,
    tray_state: RefCell<(String, bool)>,
}

fn pill(label: &str, suggested: bool) -> gtk::Button {
    let b = gtk::Button::builder().label(label).halign(gtk::Align::Center).build();
    b.add_css_class("pill");
    if suggested {
        b.add_css_class("suggested-action");
    }
    b
}

fn label(text: &str, class: &str) -> gtk::Label {
    let l = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    if !class.is_empty() {
        l.add_css_class(class);
    }
    l
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build()
}

fn page_wide(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&adw::Clamp::builder().maximum_size(760).child(child).build())
        .build()
}

fn page(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&adw::Clamp::builder().maximum_size(560).child(child).build())
        .build()
}

impl Ui {
    fn build(app: &adw::Application) -> Rc<Self> {
        std::mem::forget(app.hold());
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        gtk::Window::set_default_icon_name(APP_ID);

        // rclone missing.
        let retry = pill("Try Again", true);
        let no_rclone = adw::StatusPage::builder()
            .icon_name("dialog-warning-symbolic")
            .title("rclone Is Needed")
            .description("Cirrus syncs through rclone. Install it, then try again:\n\n<tt>sudo pacman -S rclone</tt>")
            .child(&retry)
            .build();

        // Not signed in.
        let connect_btn = pill("Sign In with Google", true);
        let client_id = adw::EntryRow::builder().title("Client ID").build();
        let client_secret = adw::PasswordEntryRow::builder().title("Client secret").build();
        let own_client = adw::ExpanderRow::builder()
            .title("Use your own Google client")
            .subtitle("Avoids the rate limit of rclone's shared one")
            .build();
        own_client.add_row(&client_id);
        own_client.add_row(&client_secret);
        let client_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .margin_top(12)
            .build();
        client_list.add_css_class("boxed-list");
        client_list.append(&own_client);
        let client_help = gtk::Label::builder()
            .label(
                "Create one at <a href=\"https://console.cloud.google.com/apis/credentials\">Google Cloud \
                 Console</a>: enable the Google Drive API, then create an OAuth client of type Desktop app.",
            )
            .use_markup(true)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        client_help.add_css_class("dim-label");
        client_help.add_css_class("caption");
        let connect_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        connect_box.append(&connect_btn);
        connect_box.append(&client_list);
        connect_box.append(&client_help);
        let connect = adw::StatusPage::builder()
            .icon_name("weather-overcast-symbolic")
            .title("Sync Your Google Drive")
            .description("Sign in with your Google account. Your browser opens to finish signing in.")
            .child(&adw::Clamp::builder().maximum_size(420).child(&connect_box).build())
            .build();

        // Folder choice and the first sync.
        let folder_row = adw::ActionRow::builder()
            .title("Folder")
            .subtitle("None chosen")
            .build();
        let choose = gtk::Button::builder()
            .label("Choose…")
            .valign(gtk::Align::Center)
            .build();
        folder_row.add_suffix(&choose);
        let folder_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        folder_list.add_css_class("boxed-list");
        folder_list.append(&folder_row);
        let check_btn = pill("Check Changes", true);
        let summary = label("", "");
        let check_progress = gtk::ProgressBar::builder()
            .margin_start(48)
            .margin_end(48)
            .pulse_step(0.05)
            .visible(false)
            .build();
        let start_btn = pill("Start Syncing", true);
        start_btn.set_visible(false);
        let files_btn = gtk::Button::builder()
            .label("Show Files")
            .halign(gtk::Align::Center)
            .visible(false)
            .build();
        files_btn.add_css_class("flat");
        let setup = vbox(18);
        setup.append(&label("Choose the Folder to Sync", "title-1"));
        setup.append(&label(
            "Pick the folder that holds your Drive files. If Windows syncs one with the Google Drive app, \
             choose that same folder: files already there are not downloaded again.",
            "dim-label",
        ));
        setup.append(&folder_list);
        setup.append(&check_btn);
        setup.append(&check_progress);
        setup.append(&summary);
        setup.append(&start_btn);
        setup.append(&files_btn);

        // Main view: a status card (icon, state, Sync Now, progress, live numbers) and the activity.
        let status_icon = gtk::Image::builder().pixel_size(48).valign(gtk::Align::Center).build();
        status_icon.add_css_class("status-icon");
        let status_title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        status_title.add_css_class("title-2");
        let status_detail = gtk::Label::builder().xalign(0.0).wrap(true).build();
        status_detail.add_css_class("dim-label");
        let texts = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        texts.append(&status_title);
        texts.append(&status_detail);
        let sync_btn = pill("Sync Now", true);
        sync_btn.set_valign(gtk::Align::Center);
        let top = gtk::Box::builder().spacing(16).build();
        top.append(&status_icon);
        top.append(&texts);
        top.append(&sync_btn);
        let progress = gtk::ProgressBar::builder().pulse_step(0.05).build();
        let tiles_box = gtk::Box::builder().spacing(10).homogeneous(true).build();
        let tiles: [(gtk::Label, gtk::Label); 4] = std::array::from_fn(|_| {
            let value = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            value.add_css_class("stat-value");
            let caption = gtk::Label::builder().xalign(0.0).build();
            caption.add_css_class("caption");
            caption.add_css_class("dim-label");
            let tile = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .build();
            tile.add_css_class("stat");
            tile.append(&value);
            tile.append(&caption);
            tiles_box.append(&tile);
            (value, caption)
        });
        let now_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        now_list.add_css_class("boxed-list");
        let now_group = adw::PreferencesGroup::builder()
            .title("Now Transferring")
            .visible(false)
            .build();
        now_group.add(&now_list);
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(16)
            .build();
        card.add_css_class("card");
        card.add_css_class("status-card");
        card.append(&top);
        card.append(&progress);
        card.append(&tiles_box);
        card.append(&now_group);

        let pause_btn = gtk::Button::builder()
            .icon_name("media-playback-pause-symbolic")
            .tooltip_text("Pause Syncing")
            .build();
        let open_btn = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text("Open Folder")
            .build();
        let activity = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        activity.add_css_class("boxed-list");
        let empty = label("No changes synced yet", "dim-label");
        empty.set_margin_top(12);
        empty.set_margin_bottom(12);
        activity.set_placeholder(Some(&empty));
        let activity_group = adw::PreferencesGroup::builder().title("Recent Activity").build();
        activity_group.add(&activity);
        let main = vbox(24);
        main.append(&card);
        main.append(&activity_group);

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&no_rclone, Some("rclone"));
        stack.add_named(&connect, Some("connect"));
        stack.add_named(&page(&setup), Some("setup"));
        stack.add_named(&page_wide(&main), Some("main"));

        let menu = gio::Menu::new();
        menu.append(Some("Preferences"), Some("app.preferences"));
        menu.append(Some("About Cirrus"), Some("app.about"));
        menu.append(Some("Quit"), Some("app.quit"));
        let header = adw::HeaderBar::new();
        header.pack_start(&pause_btn);
        header.pack_start(&open_btn);
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .menu_model(&menu)
                .tooltip_text("Main Menu")
                .build(),
        );
        let banner = adw::Banner::new("");
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&toasts));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Cirrus")
            .default_width(780)
            .default_height(700)
            .hide_on_close(true)
            .content(&view)
            .build();

        let (tx, rx) = async_channel::unbounded();
        let (tray_tx, tray_rx) = async_channel::unbounded();
        let ui = Rc::new(Self {
            app: app.clone(),
            window,
            stack,
            toasts,
            banner,
            connect_btn,
            client_id,
            client_secret,
            folder_row,
            check_btn,
            summary,
            check_progress,
            start_btn,
            status_icon,
            status_title,
            status_detail,
            progress,
            sync_btn,
            pause_btn,
            open_btn: open_btn.clone(),
            tiles_box,
            now_group,
            now_list,
            tiles,
            activity,
            activity_len: Cell::new(0),
            cfg: RefCell::new(Config::load()),
            running: Cell::new(None),
            pid: Arc::default(),
            stats_text: RefCell::default(),
            step_text: RefCell::default(),
            check: Cell::new([0; 4]),
            check_files: RefCell::default(),
            files_btn,
            last_sync: RefCell::new(None),
            last_try: Cell::new(None),
            dirty_since: Cell::new(None),
            quiet_until: Cell::new(Instant::now()),
            problem: RefCell::new(None),
            watcher: RefCell::new(None),
            drive_watcher: RefCell::new(None),
            drive_watch_tried: Cell::new(None),
            drive_pending: RefCell::new(Vec::new()),
            pending_up: RefCell::new(BTreeSet::new()),
            pending_down: RefCell::new(BTreeSet::new()),
            full_wanted: Cell::new(false),
            local_pending: RefCell::new(Vec::new()),
            pulled: RefCell::new(BTreeSet::new()),
            pushed: RefCell::new(Vec::new()),
            tx,
            tray: tray::spawn(tray_tx),
            tray_state: RefCell::default(),
        });

        let weak = Rc::downgrade(&ui);
        let w = weak.clone();
        retry.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.route();
            }
        });
        let w = weak.clone();
        ui.connect_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.sign_in();
            }
        });
        let w = weak.clone();
        choose.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.choose_folder(|ui, path| ui.set_folder(path));
            }
        });
        let w = weak.clone();
        ui.check_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.start(Kind::Check);
            }
        });
        let w = weak.clone();
        ui.start_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.cfg.borrow_mut().first_sync_approved = true;
                ui.save();
                ui.start(Kind::First);
                ui.show_main();
            }
        });
        let w = weak.clone();
        ui.files_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.show_files();
            }
        });
        let w = weak.clone();
        ui.sync_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.sync_now();
            }
        });
        let w = weak.clone();
        ui.pause_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.toggle_pause();
            }
        });
        let w = weak.clone();
        open_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.open_folder();
            }
        });
        let w = weak.clone();
        ui.banner.connect_button_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                let kind = match &*ui.problem.borrow() {
                    Some(Outcome::NeedsResync(_)) => Kind::First,
                    _ => Kind::Force,
                };
                ui.problem.replace(None);
                ui.start(kind);
            }
        });

        let action = |name: &str, f: fn(&Rc<Ui>)| {
            let a = gio::SimpleAction::new(name, None);
            let w = weak.clone();
            a.connect_activate(move |_, _| {
                if let Some(ui) = w.upgrade() {
                    f(&ui);
                }
            });
            app.add_action(&a);
        };
        action("preferences", Ui::preferences);
        action("about", Ui::about);
        action("quit", Ui::quit);
        app.set_accels_for_action("app.quit", &["<Control>q"]);
        app.set_accels_for_action("window.close", &["<Control>w"]);

        let w = weak.clone();
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                let Some(ui) = w.upgrade() else { break };
                ui.on_msg(msg);
            }
        });
        let w = weak.clone();
        glib::spawn_future_local(async move {
            while let Ok(cmd) = tray_rx.recv().await {
                let Some(ui) = w.upgrade() else { break };
                match cmd {
                    Cmd::Show => ui.window.present(),
                    Cmd::SyncNow => ui.sync_now(),
                    Cmd::TogglePause => ui.toggle_pause(),
                    Cmd::OpenFolder => ui.open_folder(),
                    Cmd::Quit => ui.quit(),
                }
            }
        });
        let w = weak;
        glib::timeout_add_seconds_local(5, move || match w.upgrade() {
            Some(ui) => {
                ui.tick();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });

        ui.route();
        ui
    }

    /// Shows the page that fits where setup stands.
    fn route(self: &Rc<Self>) {
        if !account::rclone_installed() {
            self.stack.set_visible_child_name("rclone");
        } else if !account::is_connected() {
            self.stack.set_visible_child_name("connect");
        } else if self.folder().is_none() || !(self.cfg.borrow().initialized || self.cfg.borrow().first_sync_approved) {
            if self.folder().is_none()
                && let Some(p) = guess_folder()
            {
                self.cfg.borrow_mut().folder = Some(p);
            }
            self.folder_row
                .set_subtitle(&self.folder().as_deref().map(pretty).unwrap_or("None chosen".into()));
            self.check_btn.set_sensitive(self.folder().is_some());
            self.check_btn.set_label("Check Changes");
            self.summary.set_text("");
            self.start_btn.set_visible(false);
            self.stack.set_visible_child_name("setup");
        } else {
            self.show_main();
        }
        self.refresh();
    }

    fn show_main(self: &Rc<Self>) {
        self.stack.set_visible_child_name("main");
        self.tick();
    }

    fn folder(&self) -> Option<PathBuf> {
        self.cfg.borrow().folder.clone()
    }

    fn save(&self) {
        if let Err(e) = self.cfg.borrow().save() {
            self.toast(&format!("Could not save settings: {e}"));
        }
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn sign_in(self: &Rc<Self>) {
        self.connect_btn.set_sensitive(false);
        self.connect_btn.set_label("Waiting for the Browser…");
        let id = self.client_id.text().trim().to_string();
        let secret = self.client_secret.text().trim().to_string();
        let client = (!id.is_empty() && !secret.is_empty()).then_some((id, secret));
        let ui = self.clone();
        background(
            move || account::connect(client).map_err(|e| e.to_string()),
            move |res| {
                ui.connect_btn.set_sensitive(true);
                ui.connect_btn.set_label("Sign In with Google");
                match res {
                    Ok(()) => ui.route(),
                    Err(e) => ui.toast(&format!("Sign-in failed: {e}")),
                }
            },
        );
    }

    fn choose_folder(self: &Rc<Self>, then: impl Fn(&Rc<Self>, PathBuf) + 'static) {
        let dialog = gtk::FileDialog::builder()
            .title("Choose the Folder to Sync")
            .modal(true)
            .build();
        if let Some(p) = self.folder().filter(|p| p.is_dir()) {
            dialog.set_initial_folder(Some(&gio::File::for_path(p)));
        }
        let ui = self.clone();
        dialog.select_folder(Some(&self.window), None::<&gio::Cancellable>, move |res| {
            if let Some(path) = res.ok().and_then(|f| f.path()) {
                then(&ui, path);
            }
        });
    }

    /// A new folder needs a new first sync.
    fn set_folder(self: &Rc<Self>, path: PathBuf) {
        {
            let mut cfg = self.cfg.borrow_mut();
            if cfg.folder.as_ref() == Some(&path) && cfg.initialized {
                return;
            }
            cfg.folder = Some(path);
            cfg.initialized = false;
            cfg.first_sync_approved = false;
        }
        self.save();
        self.watcher.replace(None);
        self.drive_watcher.replace(None);
        self.problem.replace(None);
        self.route();
    }

    fn sync_now(self: &Rc<Self>) {
        if self.stack.visible_child_name().as_deref() != Some("main") {
            self.window.present();
            return;
        }
        let kind = if self.cfg.borrow().initialized {
            Kind::Normal
        } else {
            Kind::First
        };
        self.problem.replace(None);
        self.start(kind);
    }

    fn toggle_pause(self: &Rc<Self>) {
        let paused = !self.cfg.borrow().paused;
        self.cfg.borrow_mut().paused = paused;
        self.save();
        self.refresh();
    }

    fn open_folder(&self) {
        if let Some(p) = self.folder() {
            let uri = gio::File::for_path(p).uri();
            if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
                self.toast(&e.to_string());
            }
        }
    }

    fn quit(self: &Rc<Self>) {
        self.drive_watcher.replace(None);
        // rclone stops cleanly on SIGINT, so bisync's next run picks up where this one stopped.
        if let Some(pid) = *self.pid.lock().unwrap() {
            let _ = std::process::Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .status();
        }
        self.app.quit();
    }

    fn start(self: &Rc<Self>, kind: Kind) {
        if self.running.get().is_some() {
            return;
        }
        let Some(folder) = self.folder() else { return };
        let only = if kind == Kind::Quick {
            let up: Vec<String> = std::mem::take(&mut *self.pending_up.borrow_mut())
                .into_iter()
                .filter(|rel| folder.join(rel).is_file())
                .collect();
            let down: Vec<String> = std::mem::take(&mut *self.pending_down.borrow_mut())
                .into_iter()
                .collect();
            if up.is_empty() && down.is_empty() {
                return;
            }
            Some(sync::Only { up, down })
        } else {
            // A full sync carries every change.
            self.pending_up.borrow_mut().clear();
            self.pending_down.borrow_mut().clear();
            self.full_wanted.set(false);
            self.last_try.set(Some(Instant::now()));
            None
        };
        let opts = sync::Options {
            folder,
            remote: self.cfg.borrow().remote.clone(),
            resync: matches!(kind, Kind::Check | Kind::First),
            dry_run: kind == Kind::Check,
            force: kind == Kind::Force,
            only,
        };
        self.running.set(Some(kind));
        self.pushed.borrow_mut().clear();
        self.pulled.borrow_mut().clear();
        self.dirty_since.set(None);
        self.check.set([0; 4]);
        self.check_files.borrow_mut().clear();
        self.stats_text.replace(
            if kind == Kind::Quick {
                "Copying changed files…"
            } else {
                "Looking for changes…"
            }
            .into(),
        );
        self.step_text.replace(String::new());
        for (value, _) in &self.tiles {
            value.set_text("");
        }
        self.progress.set_fraction(0.0);
        if kind == Kind::Check {
            self.check_btn.set_sensitive(false);
            self.check_btn.set_label("Checking…");
            self.check_progress.set_fraction(0.0);
            self.check_progress.set_visible(true);
            self.summary
                .set_text("Comparing the folder with your Drive. This can take a few minutes.");
            self.start_btn.set_visible(false);
            self.files_btn.set_visible(false);
        }
        let tx = self.tx.clone();
        let pid = self.pid.clone();
        std::thread::spawn(move || {
            let out = sync::run(
                &opts,
                |p| *pid.lock().unwrap() = Some(p),
                |ev| {
                    let _ = tx.send_blocking(Msg::Sync(ev));
                },
            );
            *pid.lock().unwrap() = None;
            let _ = tx.send_blocking(Msg::Done(kind, out));
        });
        self.refresh();
    }

    fn on_msg(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::FileChanged(paths) => {
                if self.running.get().is_some() {
                    self.local_pending.borrow_mut().extend(paths);
                } else if Instant::now() >= self.quiet_until.get()
                    && let Some(folder) = self.folder()
                {
                    for p in paths {
                        self.note_local(&folder, &p);
                    }
                    self.dirty_since.set(Some(Instant::now()));
                }
            }
            Msg::DriveChanged(path, file) => {
                if self.running.get().is_some() {
                    self.drive_pending.borrow_mut().push((path, file));
                } else {
                    self.note_drive(path, file);
                }
            }
            Msg::Sync(Event::Stats(st)) => self.on_stats(&st),
            Msg::Sync(Event::Change { path, change }) => {
                if self.running.get() == Some(Kind::Check) {
                    let mut c = self.check.get();
                    c[change as usize] += 1;
                    self.check.set(c);
                    self.check_files.borrow_mut().push((path, change));
                } else {
                    if matches!(change, Change::Uploaded | Change::DeletedRemote) {
                        self.pushed.borrow_mut().push(path.clone());
                    } else if let Some(f) = self.folder().and_then(|f| on_disk(&f, &path)) {
                        self.pulled.borrow_mut().insert(f);
                    }
                    self.add_activity(&path, change);
                }
            }
            Msg::Sync(Event::Step { index, total, what }) => {
                self.step_text.replace(format!("Step {index} of {total}: {what}"));
                if self.running.get() != Some(Kind::Check) {
                    self.progress.set_fraction(0.0);
                    self.status_detail.set_text(&self.step_text.borrow());
                    self.stats_text.replace(self.step_text.borrow().clone());
                }
            }
            Msg::Sync(Event::Error(_)) => {}
            Msg::Done(kind, out) => {
                self.running.set(None);
                self.check_progress.set_visible(false);
                self.quiet_until.set(Instant::now() + Duration::from_secs(3));
                let pending = std::mem::take(&mut *self.drive_pending.borrow_mut());
                for (path, file) in pending {
                    self.note_drive(path, file);
                }
                let local = std::mem::take(&mut *self.local_pending.borrow_mut());
                if let Some(folder) = self.folder() {
                    let pulled = self.pulled.borrow().clone();
                    let mut any = false;
                    for p in local
                        .iter()
                        .filter(|p| !pulled.contains(*p) && !p.extension().is_some_and(|e| e == "partial"))
                    {
                        self.note_local(&folder, p);
                        any = true;
                    }
                    if any {
                        self.dirty_since.set(Some(Instant::now()));
                    }
                }
                if kind == Kind::Quick && !matches!(out, Outcome::Done) {
                    // Try again with a full sync, which also carries the files that failed.
                    self.full_wanted.set(true);
                    self.dirty_since.set(Some(Instant::now()));
                }
                match (kind, out) {
                    (Kind::Check, Outcome::Done) => self.show_check(),
                    (Kind::Check, o) => {
                        self.check_btn.set_sensitive(true);
                        self.check_btn.set_label("Check Again");
                        self.summary.set_text(&format!("The check failed: {}", message(&o)));
                    }
                    (_, Outcome::Done) => {
                        self.last_sync.replace(Some(glib::DateTime::now_local().unwrap()));
                        self.problem.replace(None);
                        if kind == Kind::First {
                            self.cfg.borrow_mut().initialized = true;
                            self.save();
                        }
                    }
                    (_, o) => {
                        let new = self.problem.borrow().as_ref() != Some(&o);
                        if new {
                            let n = gio::Notification::new(problem_title(&o));
                            n.set_body(Some(&message(&o)));
                            self.app.send_notification(Some("problem"), &n);
                        }
                        self.problem.replace(Some(o));
                    }
                }
                self.refresh();
            }
        }
    }

    fn on_stats(&self, st: &sync::Stats) {
        let elapsed = clock(st.elapsed_time);
        if self.running.get() == Some(Kind::Check) {
            // The total is unknown until both sides are listed.
            if st.total_checks > 0 {
                self.check_progress
                    .set_fraction(st.checks as f64 / st.total_checks as f64);
            } else {
                self.check_progress.pulse();
            }
            let [up, down, ..] = self.check.get();
            self.summary.set_text(&format!(
                "{}\nLooked at {} files and folders ({elapsed}). So far {} to download, {} to upload.",
                self.step_text.borrow(),
                num(st.listed),
                num(down as u64),
                num(up as u64)
            ));
            return;
        }
        let step = self.step_text.borrow().clone();
        let tiles: [(String, String); 4] = if st.total_transfers > 0 {
            self.progress
                .set_fraction(st.bytes as f64 / st.total_bytes.max(1) as f64);
            [
                (
                    format!("{} / {}", num(st.transfers), num(st.total_transfers)),
                    "Files".into(),
                ),
                (
                    glib::format_size(st.bytes).to_string(),
                    format!("of {}", glib::format_size(st.total_bytes)),
                ),
                (
                    if st.speed >= 1.0 {
                        format!("{}/s", glib::format_size(st.speed as u64))
                    } else {
                        "–".into()
                    },
                    "Speed".into(),
                ),
                (
                    st.eta.filter(|e| *e > 0.0).map_or("–".into(), short_duration),
                    "Time left".into(),
                ),
            ]
        } else {
            self.progress.pulse();
            [
                (num(st.listed), "Files and folders checked".into()),
                (elapsed, "Elapsed".into()),
                ("–".into(), "Speed".into()),
                ("–".into(), "Time left".into()),
            ]
        };
        self.show_transfers(&st.transferring);
        for ((value, caption), (v, c)) in self.tiles.iter().zip(tiles) {
            value.set_text(&v);
            caption.set_text(&c);
        }
        let text = match (step.is_empty(), st.total_transfers > 0) {
            (false, _) => step,
            (true, true) => "Transferring files".to_string(),
            (true, false) => "Looking for changes".to_string(),
        };
        self.status_detail.set_text(&text);
        self.stats_text.replace(text);
    }

    /// The files being copied right now, rebuilt on every stats line.
    fn show_transfers(&self, transfers: &[sync::Transfer]) {
        self.now_list.remove_all();
        self.now_group.set_visible(!transfers.is_empty());
        let up = self.step_text.borrow().contains("Uploading");
        for t in transfers {
            let mut sub = vec![
                format!("{}%", t.percentage),
                format!("{} of {}", glib::format_size(t.bytes), glib::format_size(t.size)),
            ];
            if t.speed >= 1.0 {
                sub.push(format!("{}/s", glib::format_size(t.speed as u64)));
            }
            let row = adw::ActionRow::builder()
                .title(&t.name)
                .title_lines(1)
                .use_markup(false)
                .subtitle(sub.join(" · "))
                .build();
            row.add_prefix(&gtk::Image::from_icon_name(if up {
                "send-to-symbolic"
            } else {
                "folder-download-symbolic"
            }));
            let bar = gtk::ProgressBar::builder()
                .fraction(f64::from(t.percentage.min(100)) / 100.0)
                .valign(gtk::Align::Center)
                .width_request(120)
                .build();
            row.add_suffix(&bar);
            self.now_list.append(&row);
        }
    }

    fn show_check(&self) {
        let [up, down, del_local, del_remote] = self.check.get();
        let mut parts = Vec::new();
        if down > 0 {
            parts.push(format!("download {down} files from Drive"));
        }
        if up > 0 {
            parts.push(format!("upload {up} files to Drive"));
        }
        if del_local + del_remote > 0 {
            parts.push(format!("delete {} files", del_local + del_remote));
        }
        let text = if parts.is_empty() {
            "The folder already matches your Drive.".to_string()
        } else {
            format!(
                "The first sync will {}. Nothing is deleted on either side.",
                parts.join(" and ")
            )
        };
        self.summary.set_text(&text);
        self.check_btn.set_sensitive(true);
        self.check_btn.set_label("Check Again");
        self.start_btn.set_visible(true);
        self.files_btn.set_visible(!self.check_files.borrow().is_empty());
    }

    /// The files the first sync will download and upload, as the check found them. Each opens in
    /// its usual app: the copy on this disk as it is, the Drive copy after downloading it to a cache.
    fn show_files(&self) {
        let files = self.check_files.borrow();
        let Some(folder) = self.folder() else { return };
        let remote = self.cfg.borrow().remote.clone();
        let toasts = adw::ToastOverlay::new();
        let content = vbox(18);
        for (title, kind) in [
            ("To download from Drive", Change::Downloaded),
            ("To upload to Drive", Change::Uploaded),
        ] {
            let mut paths: Vec<&str> = files
                .iter()
                .filter(|(_, c)| *c == kind)
                .map(|(p, _)| p.as_str())
                .collect();
            if paths.is_empty() {
                continue;
            }
            paths.sort_unstable();
            let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
            list.add_css_class("boxed-list");
            for path in paths {
                let local = folder.join(path);
                let row = adw::ActionRow::builder()
                    .title(path)
                    .title_lines(2)
                    .use_markup(false)
                    .build();
                // A download onto an existing file replaces an older copy; an upload may replace
                // an older Drive copy. Both copies can be opened to compare them.
                let on_disk = kind == Change::Uploaded || local.is_file();
                if kind == Change::Downloaded && on_disk {
                    row.set_subtitle("Replaces the older copy on this disk");
                }
                if on_disk {
                    let b = small_button("This Disk", "Open the copy on this disk");
                    let toasts = toasts.clone();
                    b.connect_clicked(move |_| open_file(&local, &toasts));
                    row.add_suffix(&b);
                }
                let b = small_button("Drive", "Download the Drive copy and open it");
                let (toasts, remote, rel) = (toasts.clone(), remote.clone(), path.to_string());
                b.connect_clicked(move |b| {
                    let dest = config::preview_dir().join(&rel);
                    let (remote, rel, b2, toasts) = (remote.clone(), rel.clone(), b.clone(), toasts.clone());
                    b.set_sensitive(false);
                    background(
                        {
                            let dest = dest.clone();
                            move || {
                                if let Some(dir) = dest.parent() {
                                    let _ = std::fs::create_dir_all(dir);
                                }
                                account::download_file(&remote, &rel, &dest).map_err(|e| e.to_string())
                            }
                        },
                        move |res| {
                            b2.set_sensitive(true);
                            match res {
                                Ok(()) => open_file(&dest, &toasts),
                                Err(e) => {
                                    toasts.add_toast(adw::Toast::new(&format!("Could not get it from Drive: {e}")))
                                }
                            }
                        },
                    );
                });
                row.add_suffix(&b);
                list.append(&row);
            }
            let group = adw::PreferencesGroup::builder()
                .title(format!("{title} ({})", list.observe_children().n_items()))
                .build();
            group.add(&list);
            content.append(&group);
        }
        toasts.set_child(Some(&page(&content)));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&toasts));
        let dialog = adw::Dialog::builder()
            .title("Files the First Sync Changes")
            .content_width(680)
            .content_height(680)
            .child(&view)
            .build();
        dialog.connect_closed(|_| {
            let _ = std::fs::remove_dir_all(config::preview_dir());
        });
        dialog.present(Some(&self.window));
    }

    fn add_activity(&self, path: &str, change: Change) {
        let (icon, what) = match change {
            Change::Uploaded => ("send-to-symbolic", "Uploaded"),
            Change::Downloaded => ("folder-download-symbolic", "Downloaded"),
            Change::DeletedLocal => ("user-trash-symbolic", "Removed from this computer"),
            Change::DeletedRemote => ("user-trash-symbolic", "Removed from Drive"),
        };
        let time = glib::DateTime::now_local()
            .ok()
            .and_then(|t| t.format("%H:%M").ok())
            .unwrap_or_default();
        let row = adw::ActionRow::builder()
            .title(path)
            .title_lines(1)
            .use_markup(false)
            .subtitle(format!("{what} · {time}"))
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        if matches!(change, Change::Uploaded | Change::Downloaded)
            && let Some(file) = self.folder().and_then(|f| on_disk(&f, path))
        {
            let show = gtk::Button::builder()
                .icon_name("folder-open-symbolic")
                .tooltip_text("Show in Folder")
                .valign(gtk::Align::Center)
                .build();
            show.add_css_class("flat");
            let (f, window) = (file.clone(), self.window.clone());
            show.connect_clicked(move |_| {
                gtk::FileLauncher::new(Some(&gio::File::for_path(&f))).open_containing_folder(
                    Some(&window),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            });
            let open = small_button("Open", "Open the file");
            let toasts = self.toasts.clone();
            open.connect_clicked(move |_| open_file(&file, &toasts));
            row.add_suffix(&open);
            row.add_suffix(&show);
        }
        self.activity.prepend(&row);
        if self.activity_len.get() == MAX_ACTIVITY {
            if let Some(last) = self.activity.row_at_index(MAX_ACTIVITY as i32) {
                self.activity.remove(&last);
            }
        } else {
            self.activity_len.set(self.activity_len.get() + 1);
        }
    }

    /// Whether a change on Drive is one the last sync made: a file it uploaded or removed there,
    /// or a folder holding one. Drive reports those a poll interval later.
    fn ours(&self, path: &str) -> bool {
        let pushed = self.pushed.borrow();
        path.is_empty()
            || pushed
                .iter()
                .any(|p| p == path || p.strip_prefix(path).is_some_and(|rest| rest.starts_with('/')))
    }

    /// A path the folder watcher reported: a file to upload, or a new folder's files. Deletes
    /// and renames' old names wait for the next full sync.
    fn note_local(&self, folder: &Path, path: &Path) {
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

    /// A change Drive reported. New and changed files download in the next quick sync;
    /// folders (a trashed folder, say) wait for the next full sync.
    fn note_drive(&self, path: String, file: bool) {
        if self.ours(&path) || !file {
            return;
        }
        self.pending_down.borrow_mut().insert(path);
        self.dirty_since.set(Some(Instant::now()));
    }

    /// Starts the Drive change feed, again if rclone stopped (at most once a minute).
    fn keep_drive_watcher(&self) {
        if self
            .drive_watcher
            .borrow()
            .as_ref()
            .is_some_and(watch::DriveWatcher::alive)
        {
            return;
        }
        if self
            .drive_watch_tried
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.drive_watch_tried.set(Some(Instant::now()));
        let tx = self.tx.clone();
        let remote = self.cfg.borrow().remote.clone();
        match watch::watch_drive(&remote, move |path, file| {
            let _ = tx.send_blocking(Msg::DriveChanged(path, file));
        }) {
            Ok(w) => {
                self.drive_watcher.replace(Some(w));
            }
            Err(e) => eprintln!("cirrus: cannot watch Drive: {e}"),
        }
    }

    /// Every few seconds: keep the watchers alive and start a sync when one is due.
    fn tick(self: &Rc<Self>) {
        if self.stack.visible_child_name().as_deref() != Some("main") {
            return;
        }
        let folder = self.folder();
        let exists = folder.as_deref().is_some_and(Path::is_dir);
        if !exists {
            self.watcher.replace(None);
        } else if self.watcher.borrow().is_none() {
            let tx = self.tx.clone();
            match watch::watch(folder.as_deref().unwrap(), move |paths| {
                let _ = tx.send_blocking(Msg::FileChanged(paths));
            }) {
                Ok(w) => {
                    self.watcher.replace(Some(w));
                }
                Err(e) => eprintln!("cirrus: cannot watch the folder: {e}"),
            }
        }
        if exists {
            self.keep_drive_watcher();
        }
        let cfg = self.cfg.borrow();
        let first = !cfg.initialized;
        let blocked = cfg.paused
            || !(cfg.initialized || cfg.first_sync_approved)
            || !exists
            || self.running.get().is_some()
            || matches!(
                *self.problem.borrow(),
                Some(Outcome::NeedsResync(_) | Outcome::TooManyDeletes(_))
            );
        let interval = Duration::from_secs(u64::from(cfg.interval_min.max(1)) * 60);
        drop(cfg);
        if !blocked {
            let changed = self.dirty_since.get().is_some_and(|t| t.elapsed() >= DEBOUNCE);
            let due = self.last_try.get().is_none_or(|t| t.elapsed() >= interval);
            // An unfinished first sync goes on as soon as nothing blocks it.
            // After a failed attempt it waits for the interval like any sync.
            if first {
                if self.last_try.get().is_none() || due {
                    self.start(Kind::First);
                    return;
                }
            } else if due || (changed && self.full_wanted.get()) {
                self.start(Kind::Normal);
                return;
            } else if changed {
                self.dirty_since.set(None);
                self.start(Kind::Quick);
                return;
            }
        }
        self.refresh();
    }

    /// Puts the current state on the main page, the banner and the tray.
    fn refresh(&self) {
        let cfg = self.cfg.borrow();
        let folder = cfg.folder.clone();
        let exists = folder.as_deref().is_some_and(Path::is_dir);
        let running = self.running.get();
        let problem = self.problem.borrow().clone();
        let (icon, title, detail) = match (running, &problem) {
            (Some(Kind::First), _) => (
                "view-refresh-symbolic",
                "Syncing for the First Time",
                self.stats_text.borrow().clone(),
            ),
            (Some(Kind::Check), _) => ("view-refresh-symbolic", "Checking Changes", String::new()),
            (Some(_), _) => ("view-refresh-symbolic", "Syncing", self.stats_text.borrow().clone()),
            (None, Some(o)) => (
                "dialog-warning-symbolic",
                problem_title(o),
                match o {
                    Outcome::Failed(_) => format!("{} Cirrus tries again in a few minutes.", message(o)),
                    _ => message(o),
                },
            ),
            (None, None) if !exists => (
                "drive-harddisk-symbolic",
                "Folder Not Available",
                format!(
                    "Connect or mount the disk that holds {}.",
                    folder.as_deref().map(pretty).unwrap_or_default()
                ),
            ),
            (None, None) if cfg.paused => (
                "media-playback-pause-symbolic",
                "Syncing Is Paused",
                last_synced(&self.last_sync.borrow()),
            ),
            (None, None) => (
                "object-select-symbolic",
                "Up to Date",
                last_synced(&self.last_sync.borrow()),
            ),
        };
        self.status_icon.set_icon_name(Some(icon));
        for class in ["busy", "ok", "warn"] {
            self.status_icon.remove_css_class(class);
        }
        self.status_icon.add_css_class(match icon {
            "view-refresh-symbolic" => "busy",
            "object-select-symbolic" => "ok",
            "dialog-warning-symbolic" => "warn",
            _ => "idle",
        });
        self.status_title.set_text(title);
        self.status_detail.set_text(&detail);
        let busy = running.is_some_and(|k| k != Kind::Check);
        self.progress.set_visible(busy);
        self.tiles_box.set_visible(busy);
        if !busy {
            self.now_group.set_visible(false);
            self.now_list.remove_all();
        }
        if busy && self.tiles[0].0.text().is_empty() {
            for ((value, caption), c) in
                self.tiles
                    .iter()
                    .zip(["Files and folders checked", "Elapsed", "Speed", "Time left"])
            {
                value.set_text("–");
                caption.set_text(c);
            }
        }
        self.sync_btn.set_sensitive(running.is_none() && exists);
        self.sync_btn
            .set_label(if running.is_some() { "Syncing…" } else { "Sync Now" });
        self.pause_btn.set_icon_name(if cfg.paused {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        self.pause_btn
            .set_tooltip_text(Some(if cfg.paused { "Resume Syncing" } else { "Pause Syncing" }));
        let on_main = self.stack.visible_child_name().as_deref() == Some("main");
        self.pause_btn.set_visible(on_main);
        self.open_btn.set_visible(on_main);

        match &problem {
            Some(Outcome::NeedsResync(_)) if running.is_none() => {
                self.banner
                    .set_title("Resync to start again. Files deleted since the last sync may come back.");
                self.banner.set_button_label(Some("Resync"));
                self.banner.set_revealed(true);
            }
            Some(Outcome::TooManyDeletes(_)) if running.is_none() => {
                self.banner
                    .set_title("If that was on purpose, sync anyway. Otherwise restore the files first.");
                self.banner.set_button_label(Some("Sync Anyway"));
                self.banner.set_revealed(true);
            }
            _ => self.banner.set_revealed(false),
        }

        if let Some(tray) = &self.tray {
            let (title, icon) = match icon {
                _ if self.stack.visible_child_name().as_deref() != Some("main") => {
                    ("Not set up yet", "weather-overcast-symbolic")
                }
                "object-select-symbolic" => (title, "weather-overcast-symbolic"),
                _ => (title, icon),
            };
            let state = (format!("{title}|{icon}"), cfg.paused);
            if *self.tray_state.borrow() != state {
                tray.set(title.to_string(), icon, cfg.paused);
                self.tray_state.replace(state);
            }
        }
    }

    fn preferences(self: &Rc<Self>) {
        if self.stack.visible_child_name().as_deref() != Some("main") {
            self.toast("Finish setting up first");
            return;
        }
        let cfg = self.cfg.borrow().clone();
        let dialog = adw::PreferencesDialog::new();
        let page = adw::PreferencesPage::new();

        let folder = adw::PreferencesGroup::builder().title("Folder").build();
        let row = adw::ActionRow::builder()
            .title("Synced folder")
            .subtitle(cfg.folder.as_deref().map(pretty).unwrap_or_default())
            .build();
        let change = gtk::Button::builder()
            .label("Change…")
            .valign(gtk::Align::Center)
            .build();
        row.add_suffix(&change);
        folder.add(&row);
        let ui = self.clone();
        let d = dialog.clone();
        change.connect_clicked(move |_| {
            let d = d.clone();
            ui.choose_folder(move |ui, path| {
                if ui.folder().as_ref() != Some(&path) {
                    d.close();
                    ui.set_folder(path);
                }
            });
        });
        page.add(&folder);

        let sync = adw::PreferencesGroup::builder().title("Syncing").build();
        let interval = adw::SpinRow::with_range(5.0, 720.0, 5.0);
        interval.set_title("Full check every");
        interval.set_subtitle("Minutes. Changes here or on Drive sync within a minute anyway.");
        interval.set_value(f64::from(cfg.interval_min));
        let ui = self.clone();
        interval.connect_value_notify(move |r| {
            ui.cfg.borrow_mut().interval_min = r.value() as u32;
            ui.save();
        });
        let login = adw::SwitchRow::builder()
            .title("Start at login")
            .subtitle("Sync in the background after you log in")
            .active(config::autostart_file().exists())
            .build();
        let ui = self.clone();
        login.connect_active_notify(move |r| {
            if let Err(e) = set_autostart(r.is_active()) {
                ui.toast(&format!("Could not change autostart: {e}"));
            }
        });
        sync.add(&interval);
        sync.add(&login);
        page.add(&sync);

        let account_group = adw::PreferencesGroup::builder().title("Google Account").build();
        let storage = adw::ActionRow::builder().title("Storage").subtitle("Loading…").build();
        let s = storage.clone();
        background(
            || account::quota().ok(),
            move |q| {
                s.set_subtitle(&match q {
                    Some(account::Quota { used, total: Some(t) }) => {
                        format!("{} of {} used", glib::format_size(used), glib::format_size(t))
                    }
                    Some(q) => format!("{} used", glib::format_size(q.used)),
                    None => "Not available offline".into(),
                })
            },
        );
        let disconnect = adw::ButtonRow::builder().title("Disconnect Account").build();
        disconnect.add_css_class("destructive-action");
        let ui = self.clone();
        let d = dialog.clone();
        disconnect.connect_activated(move |_| ui.confirm_disconnect(&d));
        account_group.add(&storage);
        account_group.add(&disconnect);
        page.add(&account_group);

        dialog.add(&page);
        dialog.present(Some(&self.window));
    }

    fn confirm_disconnect(self: &Rc<Self>, prefs: &adw::PreferencesDialog) {
        let alert = adw::AlertDialog::new(
            Some("Disconnect Google Account?"),
            Some("Syncing stops. Your files stay in the folder and on Drive."),
        );
        alert.add_responses(&[("cancel", "Cancel"), ("disconnect", "Disconnect")]);
        alert.set_response_appearance("disconnect", adw::ResponseAppearance::Destructive);
        let ui = self.clone();
        let p = prefs.clone();
        alert.connect_response(Some("disconnect"), move |_, _| {
            p.close();
            let ui = ui.clone();
            background(account::disconnect, move |_| {
                ui.cfg.borrow_mut().initialized = false;
                ui.cfg.borrow_mut().first_sync_approved = false;
                ui.save();
                ui.watcher.replace(None);
                ui.drive_watcher.replace(None);
                ui.problem.replace(None);
                ui.route();
            });
        });
        alert.present(Some(prefs.upcast_ref::<gtk::Widget>()));
    }

    fn about(self: &Rc<Self>) {
        adw::AboutDialog::builder()
            .application_name("Cirrus")
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .developer_name("Tuan Nguyen")
            .comments("Two-way Google Drive sync for GNOME, powered by rclone.")
            .license_type(gtk::License::MitX11)
            .build()
            .present(Some(&self.window));
    }
}

/// 12345678 as "12,345,678".
fn num(n: u64) -> String {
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
fn clock(secs: f64) -> String {
    let s = secs as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Time left, short enough for a stat tile.
fn short_duration(secs: f64) -> String {
    let m = (secs / 60.0).ceil() as u64;
    match m {
        0 | 1 => "< 1 min".into(),
        2..60 => format!("{m} min"),
        _ => format!("{} h {} min", m / 60, m % 60),
    }
}

fn small_button(label: &str, tooltip: &str) -> gtk::Button {
    let b = gtk::Button::builder()
        .label(label)
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .build();
    b.add_css_class("flat");
    b
}

/// A path for display, with the home folder as `~`.
fn pretty(p: &Path) -> String {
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

/// Where a synced file is on the disk. Names NTFS cannot hold are stored with fullwidth
/// lookalikes (`--local-encoding`), so try that spelling when the plain one is missing.
fn on_disk(folder: &Path, rel: &str) -> Option<PathBuf> {
    let plain = folder.join(rel);
    if plain.exists() {
        return Some(plain);
    }
    let encoded: String = rel
        .chars()
        .map(|c| match c {
            ':' | '?' | '*' | '<' | '>' | '"' | '|' | '\\' => char::from_u32(c as u32 + 0xFEE0).unwrap_or(c),
            c => c,
        })
        .collect();
    let encoded = folder.join(encoded);
    encoded.exists().then_some(encoded)
}

fn open_file(path: &Path, toasts: &adw::ToastOverlay) {
    let uri = gio::File::for_path(path).uri();
    if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
        toasts.add_toast(adw::Toast::new(&format!("Could not open it: {e}")));
    }
}

fn problem_title(o: &Outcome) -> &'static str {
    match o {
        Outcome::Done => "Up to Date",
        Outcome::NeedsResync(_) => "Sync Needs a Resync",
        Outcome::TooManyDeletes(_) => "Sync Stopped to Protect Your Files",
        Outcome::Failed(_) => "Sync Failed",
    }
}

fn message(o: &Outcome) -> String {
    match o {
        Outcome::Done => String::new(),
        Outcome::TooManyDeletes(m) => too_many_deletes(m),
        Outcome::NeedsResync(_) => "Cirrus lost track of what changed since the last sync.".into(),
        Outcome::Failed(m) => {
            let m = m.trim_end_matches('.');
            format!("{m}.")
        }
    }
}

/// "Safety abort: too many deletes (>50%, 4 of 5) on Path1 ..." in plain words.
fn too_many_deletes(m: &str) -> String {
    let count = m
        .split_once(", ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(n, _)| n.to_string());
    let side = if m.contains("on Path2") {
        "in your Drive"
    } else {
        "in this folder"
    };
    match count {
        Some(n) => format!("{n} files were deleted {side}. Cirrus stopped before deleting them on the other side."),
        None => format!("Many files were deleted {side}. Cirrus stopped before deleting them on the other side."),
    }
}

fn last_synced(t: &Option<glib::DateTime>) -> String {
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

/// A "Google Drive" folder on a mounted disk, as the Windows app leaves it.
fn guess_folder() -> Option<PathBuf> {
    let user = std::env::var("USER").ok()?;
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    std::fs::read_dir(format!("/run/media/{user}"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("Google Drive"))
        .chain([home.join("Google Drive")])
        .find(|p| p.is_dir())
}

fn set_autostart(on: bool) -> std::io::Result<()> {
    let file = config::autostart_file();
    if !on {
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe()?;
    std::fs::create_dir_all(file.parent().unwrap())?;
    std::fs::write(
        file,
        format!(
            "[Desktop Entry]\nType=Application\nName=Cirrus\nExec=\"{}\" --background\nIcon={APP_ID}\n\
             NoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
            exe.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_numbers_and_times() {
        assert_eq!(super::num(0), "0");
        assert_eq!(super::num(46741), "46,741");
        assert_eq!(super::num(1234567), "1,234,567");
        assert_eq!(super::clock(77.9), "1:17");

        assert_eq!(super::short_duration(30.0), "< 1 min");
        assert_eq!(super::short_duration(7500.0), "2 h 5 min");
    }

    #[test]
    fn explains_too_many_deletes() {
        let m = r#"Safety abort: too many deletes (>50%, 4 of 5) on Path1 "/x/". Run with --force if desired."#;
        assert_eq!(
            super::too_many_deletes(m),
            "4 of 5 files were deleted in this folder. Cirrus stopped before deleting them on the other side."
        );
    }
}
