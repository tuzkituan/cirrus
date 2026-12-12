//! The window (a tab per account), the sync scheduler and the glue to
//! the tray icon.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use cirrus_core::config::{Account, Provider};
use cirrus_core::sync::{self, Change, Event, Outcome};
use cirrus_core::{Config, account, config};
use gtk::{gio, glib};

use crate::engine::{self, Engine, Kind, Msg, message, problem_title};
use crate::tray::{self, Cmd};

const APP_ID: &str = "io.github.tuzkituan.cirrus";
/// Quiet time after a local change before syncing it.
const DEBOUNCE: Duration = Duration::from_secs(10);

const CSS: &str = "
.status-icon { color: alpha(currentColor, 0.5); }
.status-icon.busy { color: @accent_color; }
.status-icon.ok { color: @success_color; }
.status-icon.warn { color: @warning_color; }
.status-card { padding: 20px; }
.stat { padding: 10px 14px; border-radius: 10px; background: alpha(currentColor, 0.06); }
.stat-value { font-size: 1.15em; font-weight: 700; font-feature-settings: 'tnum'; }
";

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
        if !background || !new.cfg.borrow().accounts.iter().any(Account::ready) {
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
    /// "rclone" (missing), "welcome" (no account yet) or "main" (the account tabs).
    stack: gtk::Stack,
    toasts: adw::ToastOverlay,
    /// One tab per account.
    tabs: adw::ViewStack,

    cfg: RefCell<Config>,
    /// One per account, in the order of `cfg.accounts` and of the tabs.
    engines: RefCell<Vec<Rc<Engine>>>,
    /// A sign-in is waiting for the browser.
    signing_in: Cell<bool>,
    add_dialog: RefCell<Option<adw::Dialog>>,
    tx: engine::Sender,
    tray: Option<tray::Icon>,
    tray_state: RefCell<tray::State>,
}

fn main_menu() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    menu.append(Some("Preferences"), Some("app.preferences"));
    menu.append(Some("About Cirrus"), Some("app.about"));
    menu.append(Some("Quit"), Some("app.quit"));
    gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text("Main Menu")
        .primary(true)
        .build()
}

/// A page with a plain header bar (and the main menu) above `child`.
fn with_header(child: &impl IsA<gtk::Widget>) -> adw::ToolbarView {
    let header = adw::HeaderBar::new();
    header.pack_end(&main_menu());
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(child));
    view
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

        let retry = gtk::Button::builder()
            .label("Try Again")
            .halign(gtk::Align::Center)
            .build();
        retry.add_css_class("pill");
        retry.add_css_class("suggested-action");
        let no_rclone = adw::StatusPage::builder()
            .icon_name("dialog-warning-symbolic")
            .title("rclone Is Needed")
            .description("Cirrus syncs through rclone. Install it, then try again:\n\n<tt>sudo pacman -S rclone</tt>")
            .child(&retry)
            .build();
        let welcome = adw::StatusPage::builder()
            .icon_name("weather-overcast-symbolic")
            .title("Sync Your Cloud Files")
            .description("Keep a folder on this computer in step with Google Drive or OneDrive.")
            .build();

        // The accounts as tabs: in the header, or at the bottom when the window is narrow.
        let tabs = adw::ViewStack::new();
        let switcher = adw::ViewSwitcher::builder()
            .stack(&tabs)
            .policy(adw::ViewSwitcherPolicy::Wide)
            .build();
        let switcher_bar = adw::ViewSwitcherBar::builder().stack(&tabs).build();
        let add_btn = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("Add Account")
            .build();
        let header = adw::HeaderBar::builder().title_widget(&switcher).build();
        header.pack_start(&add_btn);
        header.pack_end(&main_menu());
        let account_menu = gio::Menu::new();
        account_menu.append(Some("Open Folder"), Some("account.open-folder"));
        account_menu.append(Some("Account Settings"), Some("account.settings"));
        let danger = gio::Menu::new();
        danger.append(Some("Remove Account…"), Some("account.remove"));
        account_menu.append_section(None, &danger);
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("view-more-symbolic")
                .menu_model(&account_menu)
                .tooltip_text("Account Menu")
                .build(),
        );
        let main = adw::ToolbarView::new();
        main.add_top_bar(&header);
        main.set_content(Some(&tabs));
        main.add_bottom_bar(&switcher_bar);

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&with_header(&no_rclone), Some("rclone"));
        stack.add_named(&with_header(&welcome), Some("welcome"));
        stack.add_named(&main, Some("main"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Cirrus")
            .default_width(920)
            .default_height(680)
            .width_request(360)
            .height_request(400)
            .hide_on_close(true)
            .content(&toasts)
            .build();
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 680sp").unwrap());
        narrow.add_setter(
            &header,
            "title-widget",
            Some(&adw::WindowTitle::new("Cirrus", "").to_value()),
        );
        narrow.add_setter(&switcher_bar, "reveal", Some(&true.to_value()));
        window.add_breakpoint(narrow);

        let (tx, rx) = async_channel::unbounded();
        let (tray_tx, tray_rx) = async_channel::unbounded();
        let ui = Rc::new(Self {
            app: app.clone(),
            window,
            stack,
            toasts,
            tabs,
            cfg: RefCell::new(Config::load()),
            engines: RefCell::default(),
            signing_in: Cell::new(false),
            add_dialog: RefCell::new(None),
            tx,
            tray: tray::spawn(tray_tx),
            tray_state: RefCell::default(),
        });
        welcome.set_child(Some(
            &adw::Clamp::builder()
                .maximum_size(420)
                .child(&ui.sign_in_choices())
                .build(),
        ));

        let weak = Rc::downgrade(&ui);
        let w = weak.clone();
        retry.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.route();
            }
        });
        let w = weak.clone();
        add_btn.connect_clicked(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.add_account();
            }
        });
        let w = weak.clone();
        ui.tabs.connect_visible_child_notify(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.show_account();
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
        // The account menu acts on the account whose tab shows.
        let account_actions = gio::SimpleActionGroup::new();
        let account_action = |name: &str, f: fn(&Rc<Ui>, &str)| {
            let a = gio::SimpleAction::new(name, None);
            let w = weak.clone();
            a.connect_activate(move |_, _| {
                if let Some(ui) = w.upgrade()
                    && let Some(id) = ui.tabs.visible_child_name()
                {
                    f(&ui, &id);
                }
            });
            account_actions.add_action(&a);
        };
        account_action("open-folder", |ui, id| ui.open_folder(id));
        account_action("settings", |ui, id| ui.account_settings(id));
        account_action("remove", |ui, id| ui.confirm_remove(id, ui.window.upcast_ref()));
        ui.window.insert_action_group("account", Some(&account_actions));
        action("preferences", Ui::preferences);
        action("about", Ui::about);
        action("quit", Ui::quit);
        app.set_accels_for_action("app.quit", &["<Control>q"]);
        app.set_accels_for_action("window.close", &["<Control>w"]);

        let w = weak.clone();
        glib::spawn_future_local(async move {
            while let Ok((id, msg)) = rx.recv().await {
                let Some(ui) = w.upgrade() else { break };
                if let Some(e) = ui.engine(&id) {
                    ui.on_msg(&e, msg);
                }
            }
        });
        let w = weak.clone();
        glib::spawn_future_local(async move {
            while let Ok(cmd) = tray_rx.recv().await {
                let Some(ui) = w.upgrade() else { break };
                match cmd {
                    Cmd::Show => ui.window.present(),
                    Cmd::SyncNow => ui.sync_all(),
                    Cmd::TogglePause => ui.pause_all(),
                    Cmd::OpenFolder(id) => ui.open_folder(&id),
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

        let accounts = ui.cfg.borrow().accounts.clone();
        for a in &accounts {
            ui.add_engine(a);
        }
        ui.route();
        ui
    }

    /// A callback that finds the UI and the engine of account `id` again when it runs.
    fn with_engine(self: &Rc<Self>, id: &str, f: impl Fn(&Rc<Ui>, &Rc<Engine>) + 'static) -> impl Fn() + 'static {
        let (w, id) = (Rc::downgrade(self), id.to_string());
        move || {
            if let Some(ui) = w.upgrade()
                && let Some(e) = ui.engine(&id)
            {
                f(&ui, &e);
            }
        }
    }

    /// Makes the engine, page and tab of an account.
    fn add_engine(self: &Rc<Self>, a: &Account) {
        let e = Engine::new(a);
        let p = &e.page;
        let id = a.id.as_str();
        let click = |b: &gtk::Button, f: fn(&Rc<Ui>, &Rc<Engine>)| {
            let f = self.with_engine(id, f);
            b.connect_clicked(move |_| f());
        };
        click(&p.sync_btn, |ui, e| ui.sync_now(e));
        click(&p.open_btn, |ui, e| ui.open_folder(&e.id));
        click(&p.pause_btn, |ui, e| ui.toggle_pause(&e.id));
        click(&p.check_btn, |ui, e| ui.start(e, Kind::Check));
        click(&p.files_btn, |ui, e| ui.show_files(e));
        click(&p.choose_btn, |ui, e| {
            let id = e.id.clone();
            ui.choose_folder(&e.id, move |ui, path| ui.set_folder(&id, path));
        });
        click(&p.start_btn, |ui, e| {
            if let Some(a) = ui.cfg.borrow_mut().account_mut(&e.id) {
                a.first_sync_approved = true;
            }
            ui.save();
            ui.start(e, Kind::First);
        });
        let f = self.with_engine(id, |ui, e| {
            let kind = match e.problem.replace(None) {
                Some(Outcome::NeedsResync(_)) => Kind::First,
                _ => Kind::Force,
            };
            ui.start(e, kind);
        });
        p.banner.connect_button_clicked(move |_| f());
        let tab = self.tabs.add_titled(&p.root, Some(id), &a.name);
        p.tab.replace(Some(tab));
        self.engines.borrow_mut().push(e);
    }

    fn engine(&self, id: &str) -> Option<Rc<Engine>> {
        self.engines.borrow().iter().find(|e| e.id == id).cloned()
    }

    fn account(&self, id: &str) -> Option<Account> {
        self.cfg.borrow().account(id).cloned()
    }

    /// Shows the page that fits where setup stands.
    fn route(self: &Rc<Self>) {
        if !account::rclone_installed() {
            self.stack.set_visible_child_name("rclone");
        } else if self.cfg.borrow().accounts.is_empty() {
            self.stack.set_visible_child_name("welcome");
        } else {
            self.stack.set_visible_child_name("main");
            self.show_account();
        }
        self.tick();
    }

    fn select(&self, id: &str) {
        if let Some(e) = self.engine(id) {
            self.tabs.set_visible_child(&e.page.root);
        }
    }

    /// Loads the storage of the account whose tab shows, the first time it shows.
    fn show_account(self: &Rc<Self>) {
        let Some(id) = self.tabs.visible_child_name() else {
            return;
        };
        let Some(e) = self.engine(&id) else {
            return;
        };
        if !e.page.storage_loaded.replace(true) {
            let (id, e2) = (e.id.clone(), e.clone());
            background(
                move || account::quota(&id).ok(),
                move |q| match q {
                    Some(q) => e2.page.show_storage(q.used, q.total),
                    None => e2.page.storage_unavailable(),
                },
            );
        }
    }

    fn save(&self) {
        if let Err(e) = self.cfg.borrow().save() {
            self.toast(&format!("Could not save settings: {e}"));
        }
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// The two ways to add an account, for the welcome page and the Add Account dialog.
    fn sign_in_choices(self: &Rc<Self>) -> gtk::Box {
        let client_id = adw::EntryRow::builder().title("Client ID").build();
        let client_secret = adw::PasswordEntryRow::builder().title("Client secret").build();
        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        list.add_css_class("boxed-list");
        for (provider, subtitle) in [
            (Provider::Drive, "Sign in with your Google account"),
            (Provider::OneDrive, "Sign in with a Microsoft account, personal or work"),
        ] {
            let arrow = gtk::Image::from_icon_name("go-next-symbolic");
            let spinner = adw::Spinner::builder().visible(false).build();
            let row = adw::ActionRow::builder()
                .title(provider.name())
                .subtitle(subtitle)
                .activatable(true)
                .build();
            row.add_suffix(&spinner);
            row.add_suffix(&arrow);
            let (w, id, secret) = (Rc::downgrade(self), client_id.clone(), client_secret.clone());
            row.connect_activated(move |row| {
                let Some(ui) = w.upgrade() else { return };
                let client = (provider == Provider::Drive)
                    .then(|| {
                        let id = id.text().trim().to_string();
                        let secret = secret.text().trim().to_string();
                        (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
                    })
                    .flatten();
                ui.sign_in(provider, client, row, &arrow, &spinner, subtitle);
            });
            list.append(&row);
        }
        let own_client = adw::ExpanderRow::builder()
            .title("Use your own Google client")
            .subtitle("Avoids the rate limit of rclone's shared one")
            .build();
        own_client.add_row(&client_id);
        own_client.add_row(&client_secret);
        let client_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        client_list.add_css_class("boxed-list");
        client_list.set_margin_top(12);
        client_list.append(&own_client);
        let client_help = gtk::Label::builder()
            .label(
                "Create one at <a href=\"https://console.cloud.google.com/apis/credentials\">Google Cloud \
                 Console</a>: enable the Google Drive API, then create an OAuth client of type Desktop app.",
            )
            .use_markup(true)
            .wrap(true)
            .xalign(0.0)
            .margin_top(10)
            .margin_bottom(10)
            .margin_start(12)
            .margin_end(12)
            .build();
        client_help.add_css_class("dim-label");
        client_help.add_css_class("caption");
        own_client.add_row(
            &gtk::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .child(&client_help)
                .build(),
        );
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .valign(gtk::Align::Start)
            .build();
        column.append(&list);
        column.append(&client_list);
        column
    }

    fn add_account(self: &Rc<Self>) {
        let content = self.sign_in_choices();
        content.set_margin_top(12);
        content.set_margin_bottom(24);
        content.set_margin_start(24);
        content.set_margin_end(24);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&content));
        let dialog = adw::Dialog::builder()
            .title("Add Account")
            .content_width(460)
            .child(&view)
            .build();
        let w = Rc::downgrade(self);
        dialog.connect_closed(move |_| {
            if let Some(ui) = w.upgrade() {
                ui.add_dialog.replace(None);
            }
        });
        dialog.present(Some(&self.window));
        self.add_dialog.replace(Some(dialog));
    }

    fn sign_in(
        self: &Rc<Self>,
        provider: Provider,
        client: Option<(String, String)>,
        row: &adw::ActionRow,
        arrow: &gtk::Image,
        spinner: &adw::Spinner,
        subtitle: &'static str,
    ) {
        if self.signing_in.replace(true) {
            return;
        }
        row.set_subtitle("Waiting for the browser…");
        arrow.set_visible(false);
        spinner.set_visible(true);
        let (ui, row, arrow, spinner) = (self.clone(), row.clone(), arrow.clone(), spinner.clone());
        let cfg = self.cfg.borrow().clone();
        background(
            move || {
                let (id, name) = cfg.new_names(provider, &account::remotes());
                account::connect(&id, provider, client)
                    .map(|()| (id, name))
                    .map_err(|e| e.to_string())
            },
            move |res| {
                ui.signing_in.set(false);
                row.set_subtitle(subtitle);
                arrow.set_visible(true);
                spinner.set_visible(false);
                match res {
                    Ok((id, name)) => {
                        let mut a = Account::new(id.clone(), provider, name);
                        a.folder = guess_folder(provider, &ui.cfg.borrow());
                        ui.cfg.borrow_mut().accounts.push(a.clone());
                        ui.save();
                        ui.add_engine(&a);
                        if let Some(d) = ui.add_dialog.take() {
                            d.close();
                        }
                        ui.route();
                        ui.select(&id);
                    }
                    Err(e) => ui.toast(&format!("Sign-in failed: {e}")),
                }
            },
        );
    }

    fn choose_folder(self: &Rc<Self>, id: &str, then: impl Fn(&Rc<Self>, PathBuf) + 'static) {
        let dialog = gtk::FileDialog::builder()
            .title("Choose the Folder to Sync")
            .modal(true)
            .build();
        if let Some(p) = self.account(id).and_then(|a| a.folder).filter(|p| p.is_dir()) {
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
    fn set_folder(self: &Rc<Self>, id: &str, path: PathBuf) {
        if let Some(other) = self.cfg.borrow().folder_overlap(&path, id) {
            self.toast(&format!("{} already syncs that folder or one around it", other.name));
            return;
        }
        {
            let mut cfg = self.cfg.borrow_mut();
            let Some(a) = cfg.account_mut(id) else { return };
            if a.folder.as_ref() == Some(&path) && a.initialized {
                return;
            }
            a.folder = Some(path);
            a.initialized = false;
            a.first_sync_approved = false;
        }
        self.save();
        if let (Some(e), Some(a)) = (self.engine(id), self.account(id)) {
            e.stop_watchers();
            e.problem.replace(None);
            e.page.reset_setup(&a);
        }
        self.select(id);
        self.refresh();
    }

    fn sync_now(self: &Rc<Self>, e: &Rc<Engine>) {
        let Some(a) = self.account(&e.id).filter(Account::ready) else {
            return;
        };
        e.problem.replace(None);
        self.start(e, if a.initialized { Kind::Normal } else { Kind::First });
    }

    /// Sync Now from the tray: every account that is set up.
    fn sync_all(self: &Rc<Self>) {
        if !self.cfg.borrow().accounts.iter().any(Account::ready) {
            self.window.present();
        }
        let engines = self.engines.borrow().clone();
        for e in &engines {
            self.sync_now(e);
        }
    }

    fn toggle_pause(self: &Rc<Self>, id: &str) {
        if let Some(a) = self.cfg.borrow_mut().account_mut(id) {
            a.paused = !a.paused;
        }
        self.save();
        self.refresh();
    }

    /// The tray's pause: pauses every account unless all are paused, then resumes them all.
    fn pause_all(self: &Rc<Self>) {
        {
            let mut cfg = self.cfg.borrow_mut();
            let pause = cfg.accounts.iter().any(|a| !a.paused);
            for a in &mut cfg.accounts {
                a.paused = pause;
            }
        }
        self.save();
        self.refresh();
    }

    fn open_folder(&self, id: &str) {
        if let Some(p) = self.account(id).and_then(|a| a.folder) {
            let uri = gio::File::for_path(p).uri();
            if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
                self.toast(&e.to_string());
            }
        }
    }

    fn quit(self: &Rc<Self>) {
        for e in self.engines.borrow().iter() {
            e.stop();
        }
        self.app.quit();
    }

    fn start(self: &Rc<Self>, e: &Rc<Engine>, kind: Kind) {
        if e.running.get().is_some() {
            return;
        }
        let Some(a) = self.account(&e.id) else { return };
        let Some(folder) = a.folder.clone() else { return };
        let only = if kind == Kind::Quick {
            let up: Vec<String> = std::mem::take(&mut *e.pending_up.borrow_mut())
                .into_iter()
                .filter(|rel| folder.join(rel).is_file())
                .collect();
            let down: Vec<String> = std::mem::take(&mut *e.pending_down.borrow_mut()).into_iter().collect();
            if up.is_empty() && down.is_empty() {
                return;
            }
            Some(sync::Only { up, down })
        } else {
            // A full sync carries every change.
            e.pending_up.borrow_mut().clear();
            e.pending_down.borrow_mut().clear();
            e.full_wanted.set(false);
            e.last_try.set(Some(Instant::now()));
            None
        };
        let opts = sync::Options {
            folder,
            remote: a.remote.clone(),
            workdir: a.bisync_dir(),
            resync: matches!(kind, Kind::Check | Kind::First),
            dry_run: kind == Kind::Check,
            force: kind == Kind::Force,
            only,
        };
        e.running.set(Some(kind));
        e.pushed.borrow_mut().clear();
        e.pulled.borrow_mut().clear();
        e.dirty_since.set(None);
        e.check.set([0; 4]);
        e.check_files.borrow_mut().clear();
        e.stats_text.replace(
            if kind == Kind::Quick {
                "Copying changed files…"
            } else {
                "Looking for changes…"
            }
            .into(),
        );
        e.step_text.replace(String::new());
        for (value, _) in &e.page.tiles {
            value.set_text("");
        }
        e.page.progress.set_fraction(0.0);
        if kind == Kind::Check {
            e.page.checking(a.provider.cloud());
        }
        let tx = self.tx.clone();
        let pid = e.pid.clone();
        let id = e.id.clone();
        std::thread::spawn(move || {
            let out = sync::run(
                &opts,
                |p| *pid.lock().unwrap() = Some(p),
                |ev| {
                    let _ = tx.send_blocking((id.clone(), Msg::Sync(ev)));
                },
            );
            *pid.lock().unwrap() = None;
            let _ = tx.send_blocking((id, Msg::Done(kind, out)));
        });
        self.refresh();
    }

    fn on_msg(self: &Rc<Self>, e: &Rc<Engine>, msg: Msg) {
        let Some(a) = self.account(&e.id) else { return };
        let cloud = a.provider.cloud();
        match msg {
            Msg::FileChanged(paths) => {
                if e.running.get().is_some() {
                    e.local_pending.borrow_mut().extend(paths);
                } else if Instant::now() >= e.quiet_until.get()
                    && let Some(folder) = &a.folder
                {
                    for p in paths {
                        e.note_local(folder, &p);
                    }
                    e.dirty_since.set(Some(Instant::now()));
                }
            }
            Msg::RemoteChanged(path, file) => {
                if e.running.get().is_some() {
                    e.remote_pending.borrow_mut().push((path, file));
                } else {
                    e.note_remote(path, file);
                }
            }
            Msg::Sync(Event::Stats(st)) => {
                if e.running.get() == Some(Kind::Check) {
                    e.show_check_stats(&st, cloud);
                } else {
                    e.show_stats(&st);
                }
            }
            Msg::Sync(Event::Change { path, change }) => {
                if e.running.get() == Some(Kind::Check) {
                    let mut c = e.check.get();
                    c[change as usize] += 1;
                    e.check.set(c);
                    e.check_files.borrow_mut().push((path, change));
                } else {
                    if matches!(change, Change::Uploaded | Change::DeletedRemote) {
                        e.pushed.borrow_mut().push(path.clone());
                    } else if let Some(f) = a.folder.as_deref().and_then(|f| on_disk(f, &path)) {
                        e.pulled.borrow_mut().insert(f);
                    }
                    e.page
                        .add_activity(&a, &path, change, self.window.upcast_ref(), &self.toasts);
                }
            }
            Msg::Sync(Event::Step { index, total, what }) => {
                e.step_text.replace(format!("Step {index} of {total}: {what}"));
                if e.running.get() != Some(Kind::Check) {
                    e.page.progress.set_fraction(0.0);
                    e.page.status_detail.set_text(&e.step_text.borrow());
                    e.stats_text.replace(e.step_text.borrow().clone());
                }
            }
            Msg::Sync(Event::Error(_)) => {}
            Msg::Done(kind, out) => {
                e.running.set(None);
                e.quiet_until.set(Instant::now() + Duration::from_secs(3));
                let pending = std::mem::take(&mut *e.remote_pending.borrow_mut());
                for (path, file) in pending {
                    e.note_remote(path, file);
                }
                let local = std::mem::take(&mut *e.local_pending.borrow_mut());
                if let Some(folder) = &a.folder {
                    let pulled = e.pulled.borrow().clone();
                    let mut any = false;
                    for p in local
                        .iter()
                        .filter(|p| !pulled.contains(*p) && !p.extension().is_some_and(|e| e == "partial"))
                    {
                        e.note_local(folder, p);
                        any = true;
                    }
                    if any {
                        e.dirty_since.set(Some(Instant::now()));
                    }
                }
                if kind == Kind::Quick && !matches!(out, Outcome::Done) {
                    // Try again with a full sync, which also carries the files that failed.
                    e.full_wanted.set(true);
                    e.dirty_since.set(Some(Instant::now()));
                }
                match (kind, out) {
                    (Kind::Check, Outcome::Done) => e.show_check(cloud),
                    (Kind::Check, o) => e.check_failed(&o, cloud),
                    (_, Outcome::Done) => {
                        e.last_sync.replace(Some(glib::DateTime::now_local().unwrap()));
                        e.problem.replace(None);
                        if kind == Kind::First {
                            if let Some(a) = self.cfg.borrow_mut().account_mut(&e.id) {
                                a.initialized = true;
                            }
                            self.save();
                        }
                    }
                    (_, o) => {
                        let new = e.problem.borrow().as_ref() != Some(&o);
                        if new {
                            let n = gio::Notification::new(problem_title(&o));
                            n.set_body(Some(&format!("{}: {}", a.name, message(&o, cloud))));
                            self.app.send_notification(Some(&format!("problem-{}", e.id)), &n);
                        }
                        e.problem.replace(Some(o));
                    }
                }
                self.refresh();
            }
        }
    }

    /// The files the first sync will download and upload, as the check found them. Each opens in
    /// its usual app: the copy on this disk as it is, the cloud copy after downloading it to a cache.
    fn show_files(self: &Rc<Self>, e: &Rc<Engine>) {
        let Some(a) = self.account(&e.id) else { return };
        let Some(folder) = a.folder.clone() else { return };
        let cloud = a.provider.cloud();
        let files = e.check_files.borrow();
        let toasts = adw::ToastOverlay::new();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        for (title, kind) in [
            (format!("To download from {cloud}"), Change::Downloaded),
            (format!("To upload to {cloud}"), Change::Uploaded),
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
                // an older cloud copy. Both copies can be opened to compare them.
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
                let b = small_button(cloud, &format!("Download the {cloud} copy and open it"));
                let (toasts, remote, rel) = (toasts.clone(), a.remote.clone(), path.to_string());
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
                                    toasts.add_toast(adw::Toast::new(&format!("Could not get it from {cloud}: {e}")))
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
        toasts.set_child(Some(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&adw::Clamp::builder().maximum_size(560).child(&content).build())
                .build(),
        ));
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

    /// Every few seconds: keep the watchers alive and start the syncs that are due.
    fn tick(self: &Rc<Self>) {
        let engines = self.engines.borrow().clone();
        for e in &engines {
            self.tick_one(e);
        }
        self.refresh();
    }

    fn tick_one(self: &Rc<Self>, e: &Rc<Engine>) {
        let Some(a) = self.account(&e.id) else { return };
        let Some(folder) = a.folder.as_deref().filter(|_| a.ready()) else {
            e.stop_watchers();
            return;
        };
        if !folder.is_dir() {
            e.stop_watchers();
            return;
        }
        e.keep_watchers(folder, &a.remote, &self.tx);
        let blocked = a.paused
            || e.running.get().is_some()
            || matches!(
                *e.problem.borrow(),
                Some(Outcome::NeedsResync(_) | Outcome::TooManyDeletes(_))
            );
        if blocked {
            return;
        }
        let interval = Duration::from_secs(u64::from(a.interval_min.max(1)) * 60);
        let changed = e.dirty_since.get().is_some_and(|t| t.elapsed() >= DEBOUNCE);
        let due = e.last_try.get().is_none_or(|t| t.elapsed() >= interval);
        // An unfinished first sync goes on as soon as nothing blocks it.
        // After a failed attempt it waits for the interval like any sync.
        if !a.initialized {
            if e.last_try.get().is_none() || due {
                self.start(e, Kind::First);
            }
        } else if due || (changed && e.full_wanted.get()) {
            self.start(e, Kind::Normal);
        } else if changed {
            e.dirty_since.set(None);
            self.start(e, Kind::Quick);
        }
    }

    /// Puts the current state on every account's page and tab, and on the tray.
    fn refresh(&self) {
        let cfg = self.cfg.borrow().clone();
        let engines = self.engines.borrow().clone();
        // (account, icon, title) for each account that syncs.
        let mut states = Vec::new();
        for e in &engines {
            if let Some(a) = cfg.account(&e.id) {
                let (icon, title) = e.refresh(a);
                if a.ready() || e.running.get().is_some() {
                    states.push((a, icon, title));
                }
            }
        }
        if let Some(tray) = &self.tray {
            let state = tray_state(&states);
            if *self.tray_state.borrow() != state {
                tray.set(state.clone());
                self.tray_state.replace(state);
            }
        }
    }

    /// One account's settings: name, folder, full-check interval, removal.
    fn account_settings(self: &Rc<Self>, id: &str) {
        let Some(a) = self.account(id) else { return };
        let dialog = adw::PreferencesDialog::builder().title(&a.name).build();
        let page = adw::PreferencesPage::new();

        let general = adw::PreferencesGroup::builder().title("Account").build();
        let name = adw::EntryRow::builder()
            .title("Name")
            .text(&a.name)
            .show_apply_button(true)
            .build();
        let (ui, id2, d) = (self.clone(), id.to_string(), dialog.clone());
        name.connect_apply(move |row| {
            let text = row.text().trim().to_string();
            if text.is_empty() {
                row.set_text(&ui.account(&id2).map(|a| a.name).unwrap_or_default());
                return;
            }
            if let Some(a) = ui.cfg.borrow_mut().account_mut(&id2) {
                a.name.clone_from(&text);
            }
            ui.save();
            d.set_title(&text);
            ui.refresh();
        });
        general.add(&name);
        general.add(
            &adw::ActionRow::builder()
                .title("Service")
                .subtitle(a.provider.name())
                .build(),
        );
        let folder = adw::ActionRow::builder()
            .title("Synced folder")
            .subtitle(a.folder.as_deref().map(engine::pretty).unwrap_or("None chosen".into()))
            .build();
        let change = gtk::Button::builder()
            .label("Change…")
            .valign(gtk::Align::Center)
            .build();
        folder.add_suffix(&change);
        let (ui, id2, d) = (self.clone(), id.to_string(), dialog.clone());
        change.connect_clicked(move |_| {
            let (d, id3) = (d.clone(), id2.clone());
            ui.choose_folder(&id2, move |ui, path| {
                if ui.account(&id3).and_then(|a| a.folder).as_ref() != Some(&path) {
                    d.close();
                    ui.set_folder(&id3, path);
                }
            });
        });
        general.add(&folder);
        page.add(&general);

        let syncing = adw::PreferencesGroup::builder().title("Syncing").build();
        let interval = adw::SpinRow::with_range(5.0, 720.0, 5.0);
        interval.set_title("Full check every");
        interval.set_subtitle("Minutes. Changes here or in the cloud sync within a minute anyway.");
        interval.set_value(f64::from(a.interval_min));
        let (ui, id2) = (self.clone(), id.to_string());
        interval.connect_value_notify(move |r| {
            if let Some(a) = ui.cfg.borrow_mut().account_mut(&id2) {
                a.interval_min = r.value() as u32;
            }
            ui.save();
        });
        syncing.add(&interval);
        page.add(&syncing);

        let danger = adw::PreferencesGroup::new();
        let remove = adw::ButtonRow::builder().title("Remove Account…").build();
        remove.add_css_class("destructive-action");
        let (ui, id2, d) = (self.clone(), id.to_string(), dialog.clone());
        remove.connect_activated(move |_| ui.confirm_remove(&id2, d.upcast_ref()));
        danger.add(&remove);
        page.add(&danger);

        dialog.add(&page);
        dialog.present(Some(&self.window));
    }

    /// Settings of the app itself.
    fn preferences(self: &Rc<Self>) {
        let dialog = adw::PreferencesDialog::new();
        let page = adw::PreferencesPage::new();
        let group = adw::PreferencesGroup::builder()
            .title("General")
            .description("Pause, the full-check interval and the folder are set per account.")
            .build();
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
        group.add(&login);
        page.add(&group);
        dialog.add(&page);
        dialog.present(Some(&self.window));
    }

    /// Asks before removing an account; `parent` is the window or the settings dialog.
    fn confirm_remove(self: &Rc<Self>, id: &str, parent: &gtk::Widget) {
        let Some(a) = self.account(id) else { return };
        let alert = adw::AlertDialog::new(
            Some(&format!("Remove {}?", a.name)),
            Some(&format!(
                "Syncing of this account stops and Cirrus signs out of it. Your files stay in the folder and \
                 in {}.",
                a.provider.cloud()
            )),
        );
        alert.add_responses(&[("cancel", "Cancel"), ("remove", "Remove")]);
        alert.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        let ui = self.clone();
        let p = parent.clone();
        alert.connect_response(Some("remove"), move |_, _| {
            if let Some(d) = p.downcast_ref::<adw::Dialog>() {
                d.close();
            }
            ui.remove_account(&a);
        });
        alert.present(Some(parent));
    }

    fn remove_account(self: &Rc<Self>, a: &Account) {
        if let Some(e) = self.engine(&a.id) {
            e.stop();
            self.engines.borrow_mut().retain(|x| x.id != a.id);
            // Show another account first: removing the visible tab leaves the stack empty.
            let next = self.engines.borrow().first().map(|x| x.page.root.clone());
            if let Some(next) = next {
                self.tabs.set_visible_child(&next);
            }
            self.tabs.remove(&e.page.root);
        }
        self.cfg.borrow_mut().accounts.retain(|x| x.id != a.id);
        self.save();
        let a = a.clone();
        background(move || account::disconnect(&a), |()| {});
        self.route();
    }

    fn about(self: &Rc<Self>) {
        adw::AboutDialog::builder()
            .application_name("Cirrus")
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .developer_name("Tuan Nguyen")
            .comments("Two-way Google Drive and OneDrive sync for GNOME, powered by rclone.")
            .license_type(gtk::License::MitX11)
            .build()
            .present(Some(&self.window));
    }
}

/// The tray's summary of the accounts that sync: (account, card icon, card title) each.
/// The busiest state wins: syncing, then a problem, then a missing folder.
fn tray_state(states: &[(&Account, &'static str, &'static str)]) -> tray::State {
    let folders = states.iter().map(|(a, ..)| (a.id.clone(), a.name.clone())).collect();
    let paused = !states.is_empty() && states.iter().all(|(a, ..)| a.paused);
    let rank = |icon: &str| match icon {
        "view-refresh-symbolic" => 0,
        "dialog-warning-symbolic" => 1,
        "drive-harddisk-symbolic" => 2,
        _ => 3,
    };
    let (status, icon) = match states.iter().min_by_key(|(_, icon, _)| rank(icon)) {
        None => ("Not set up yet".to_string(), "weather-overcast-symbolic"),
        Some((a, icon, title)) => {
            let status = match (states.len(), rank(icon)) {
                (1, _) => (*title).to_string(),
                (_, 0) => format!("Syncing {}", a.name),
                (_, 3) if paused => "Syncing Is Paused".to_string(),
                (_, 3) => "Up to Date".to_string(),
                _ => format!("{}: {title}", a.name),
            };
            let icon = match *icon {
                "object-select-symbolic" | "drive-harddisk-symbolic" => "weather-overcast-symbolic",
                i => i,
            };
            (status, icon)
        }
    };
    tray::State {
        status,
        icon,
        paused,
        folders,
    }
}

pub fn small_button(label: &str, tooltip: &str) -> gtk::Button {
    let b = gtk::Button::builder()
        .label(label)
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .build();
    b.add_css_class("flat");
    b
}

/// Where a synced file is on the disk. Names NTFS cannot hold are stored with fullwidth
/// lookalikes (`--local-encoding`), so try that spelling when the plain one is missing.
pub fn on_disk(folder: &Path, rel: &str) -> Option<PathBuf> {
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

pub fn open_file(path: &Path, toasts: &adw::ToastOverlay) {
    let uri = gio::File::for_path(path).uri();
    if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
        toasts.add_toast(adw::Toast::new(&format!("Could not open it: {e}")));
    }
}

/// The folder the Windows app of `provider` leaves on a mounted disk or in home, unless another
/// account already syncs it.
fn guess_folder(provider: Provider, cfg: &Config) -> Option<PathBuf> {
    let user = std::env::var("USER").ok()?;
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let disks: Vec<PathBuf> = std::fs::read_dir(format!("/run/media/{user}"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    let candidates: Vec<PathBuf> = match provider {
        Provider::Drive => disks
            .iter()
            .map(|d| d.join("Google Drive"))
            .chain([home.join("Google Drive")])
            .collect(),
        // C:\Users\<name>\OneDrive
        Provider::OneDrive => disks
            .iter()
            .flat_map(|d| std::fs::read_dir(d.join("Users")).into_iter().flatten().flatten())
            .map(|u| u.path().join("OneDrive"))
            .chain([home.join("OneDrive")])
            .collect(),
    };
    candidates
        .into_iter()
        .find(|p| p.is_dir() && cfg.folder_overlap(p, "").is_none())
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
    use super::*;

    fn acc(id: &str, name: &str, paused: bool) -> Account {
        let mut a = Account::new(id.into(), Provider::Drive, name.into());
        a.folder = Some("/x".into());
        a.initialized = true;
        a.paused = paused;
        a
    }

    #[test]
    fn tray_sums_up_the_accounts() {
        let (g, o) = (acc("gdrive", "Google Drive", false), acc("onedrive", "OneDrive", true));
        let s = tray_state(&[]);
        assert_eq!(s.status, "Not set up yet");
        let s = tray_state(&[(&g, "object-select-symbolic", "Up to Date")]);
        assert_eq!((s.status.as_str(), s.icon), ("Up to Date", "weather-overcast-symbolic"));
        let s = tray_state(&[
            (&g, "dialog-warning-symbolic", "Sync Failed"),
            (&o, "view-refresh-symbolic", "Syncing"),
        ]);
        assert_eq!(
            (s.status.as_str(), s.icon),
            ("Syncing OneDrive", "view-refresh-symbolic")
        );
        let s = tray_state(&[
            (&g, "object-select-symbolic", "Up to Date"),
            (&o, "dialog-warning-symbolic", "Sync Failed"),
        ]);
        assert_eq!(s.status, "OneDrive: Sync Failed");
        assert_eq!(s.folders.len(), 2);
        assert!(!s.paused);
        let p = acc("gdrive", "Google Drive", true);
        let s = tray_state(&[
            (&p, "media-playback-pause-symbolic", "Syncing Is Paused"),
            (&o, "media-playback-pause-symbolic", "Syncing Is Paused"),
        ]);
        assert!(s.paused && s.status == "Syncing Is Paused");
    }
}
