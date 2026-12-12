//! An account's page (setup or status, its activity), shown in its own tab.

use std::cell::{Cell, RefCell};
use std::path::Path;

use adw::prelude::*;
use cirrus_core::config::{Account, Provider};
use cirrus_core::sync::{self, Change, Outcome};
use gtk::{gio, glib};

use crate::engine::{Engine, Kind, clock, last_synced, message, num, pretty, problem_title};

const MAX_ACTIVITY: usize = 50;

pub struct Page {
    /// The content of the split view while this account is selected.
    /// The account's tab content: its banner above the setup or status page.
    pub root: gtk::Box,
    /// Its tab, once the window has added `root` to its view stack.
    pub tab: RefCell<Option<adw::ViewStackPage>>,
    pub pause_btn: gtk::Button,
    pub banner: adw::Banner,
    /// "setup" until the first sync is approved, then "status".
    stack: gtk::Stack,

    // Setup: folder, check, first sync.
    setup_text: gtk::Label,
    pub folder_choice: adw::ActionRow,
    pub choose_btn: gtk::Button,
    pub check_btn: gtk::Button,
    pub check_progress: gtk::ProgressBar,
    pub summary: gtk::Label,
    pub start_btn: gtk::Button,
    pub files_btn: gtk::Button,

    // Status.
    status_icon: gtk::Image,
    status_title: gtk::Label,
    pub status_detail: gtk::Label,
    pub progress: gtk::ProgressBar,
    pub sync_btn: gtk::Button,
    /// Four in a row, or two by two when the page is narrow.
    tiles_box: gtk::FlowBox,
    now_group: adw::PreferencesGroup,
    now_list: gtk::ListBox,
    /// The live numbers: (value, caption).
    pub tiles: [(gtk::Label, gtk::Label); 4],
    folder_row: adw::ActionRow,
    pub open_btn: gtk::Button,
    storage_row: adw::ActionRow,
    storage_bar: gtk::LevelBar,
    pub storage_loaded: Cell<bool>,
    activity: gtk::ListBox,
    activity_len: Cell<usize>,
}

fn pill(label: &str) -> gtk::Button {
    let b = gtk::Button::builder().label(label).halign(gtk::Align::Center).build();
    b.add_css_class("pill");
    b.add_css_class("suggested-action");
    b
}

fn centered(text: &str, class: &str) -> gtk::Label {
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

fn column(spacing: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build()
}

fn scrolled(child: &impl IsA<gtk::Widget>, width: i32) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&adw::Clamp::builder().maximum_size(width).child(child).build())
        .build()
}

fn boxed_list() -> gtk::ListBox {
    let l = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
    l.add_css_class("boxed-list");
    l
}

impl Page {
    pub fn new(account: &Account) -> Self {
        // Setup.
        let setup_text = centered("", "dim-label");
        let choose_btn = gtk::Button::builder()
            .label("Choose…")
            .valign(gtk::Align::Center)
            .build();
        let folder_choice = adw::ActionRow::builder().title("Folder").build();
        folder_choice.add_suffix(&choose_btn);
        let folder_list = boxed_list();
        folder_list.append(&folder_choice);
        let check_btn = pill("Check Changes");
        let summary = centered("", "");
        let check_progress = gtk::ProgressBar::builder()
            .margin_start(48)
            .margin_end(48)
            .pulse_step(0.05)
            .visible(false)
            .build();
        let start_btn = pill("Start Syncing");
        start_btn.set_visible(false);
        let files_btn = gtk::Button::builder()
            .label("Show Files")
            .halign(gtk::Align::Center)
            .visible(false)
            .build();
        files_btn.add_css_class("flat");
        let setup = column(18);
        setup.append(&centered("Choose the Folder to Sync", "title-1"));
        setup.append(&setup_text);
        setup.append(&folder_list);
        setup.append(&check_btn);
        setup.append(&check_progress);
        setup.append(&summary);
        setup.append(&start_btn);
        setup.append(&files_btn);

        // Status card: icon, state, Sync Now, progress, live numbers, files in flight.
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
        let sync_btn = pill("Sync Now");
        sync_btn.set_valign(gtk::Align::Center);
        let pause_btn = gtk::Button::builder()
            .icon_name("media-playback-pause-symbolic")
            .tooltip_text("Pause Syncing")
            .valign(gtk::Align::Center)
            .build();
        pause_btn.add_css_class("circular");
        let top = gtk::Box::builder().spacing(16).build();
        top.append(&status_icon);
        top.append(&texts);
        top.append(&pause_btn);
        top.append(&sync_btn);
        let progress = gtk::ProgressBar::builder().pulse_step(0.05).build();
        let tiles_box = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(1)
            .max_children_per_line(2)
            .column_spacing(10)
            .row_spacing(10)
            .build();
        // Tiles go in pairs, so they wrap to two by two and never three and one.
        let pairs: [gtk::Box; 2] = std::array::from_fn(|_| gtk::Box::builder().spacing(10).homogeneous(true).build());
        for pair in &pairs {
            tiles_box.append(&gtk::FlowBoxChild::builder().child(pair).focusable(false).build());
        }
        let mut n = 0;
        let tiles: [(gtk::Label, gtk::Label); 4] = std::array::from_fn(|_| {
            let value = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            value.add_css_class("stat-value");
            let caption = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            caption.add_css_class("caption");
            caption.add_css_class("dim-label");
            let tile = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .build();
            tile.add_css_class("stat");
            tile.append(&value);
            tile.append(&caption);
            pairs[n / 2].append(&tile);
            n += 1;
            (value, caption)
        });
        let now_list = boxed_list();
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

        // The account: its folder and storage.
        let open_btn = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text("Open Folder")
            .valign(gtk::Align::Center)
            .build();
        open_btn.add_css_class("flat");
        let folder_row = adw::ActionRow::builder()
            .title("Folder")
            .subtitle_selectable(true)
            .build();
        folder_row.add_suffix(&open_btn);
        let storage_bar = gtk::LevelBar::builder()
            .valign(gtk::Align::Center)
            .width_request(140)
            .visible(false)
            .build();
        // Plain accent fill: the default offsets color a nearly full bar like a full one.
        for name in ["low", "high", "full"] {
            storage_bar.remove_offset_value(Some(name));
        }
        let storage_row = adw::ActionRow::builder().title("Storage").subtitle("Loading…").build();
        storage_row.add_suffix(&storage_bar);
        let account_group = adw::PreferencesGroup::builder()
            .title("Account")
            .description(account.provider.name())
            .build();
        account_group.add(&folder_row);
        account_group.add(&storage_row);

        let activity = boxed_list();
        let empty = centered("No changes synced yet", "dim-label");
        empty.set_margin_top(12);
        empty.set_margin_bottom(12);
        activity.set_placeholder(Some(&empty));
        let activity_group = adw::PreferencesGroup::builder().title("Recent Activity").build();
        activity_group.add(&activity);

        let status = column(24);
        status.append(&card);
        status.append(&account_group);
        status.append(&activity_group);

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&scrolled(&setup, 560), Some("setup"));
        stack.add_named(&scrolled(&status, 720), Some("status"));

        let banner = adw::Banner::new("");
        let root = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
        root.append(&banner);
        root.append(&stack);

        Self {
            root,
            tab: RefCell::new(None),
            pause_btn,
            banner,
            stack,
            setup_text,
            folder_choice,
            choose_btn,
            check_btn,
            check_progress,
            summary,
            start_btn,
            files_btn,
            status_icon,
            status_title,
            status_detail,
            progress,
            sync_btn,
            tiles_box,
            now_group,
            now_list,
            tiles,
            folder_row,
            open_btn,
            storage_row,
            storage_bar,
            storage_loaded: Cell::new(false),
            activity,
            activity_len: Cell::new(0),
        }
    }

    /// The setup page as it is before a check: the folder chosen (or not), nothing found yet.
    pub fn reset_setup(&self, account: &Account) {
        let app = match account.provider {
            Provider::Drive => "Google Drive app",
            Provider::OneDrive => "OneDrive app",
        };
        self.setup_text.set_text(&format!(
            "Pick the folder that holds your {} files. If Windows syncs one with the {app}, choose that same \
             folder: files already there are not downloaded again.",
            account.provider.cloud()
        ));
        self.folder_choice
            .set_subtitle(&account.folder.as_deref().map(pretty).unwrap_or("None chosen".into()));
        self.check_btn.set_sensitive(account.folder.is_some());
        self.check_btn.set_label("Check Changes");
        self.check_progress.set_visible(false);
        self.summary.set_text("");
        self.start_btn.set_visible(false);
        self.files_btn.set_visible(false);
    }

    /// The setup page while the dry run of the first sync runs.
    pub fn checking(&self, cloud: &str) {
        self.check_btn.set_sensitive(false);
        self.check_btn.set_label("Checking…");
        self.check_progress.set_fraction(0.0);
        self.check_progress.set_visible(true);
        self.summary.set_text(&format!(
            "Comparing the folder with your {cloud}. This can take a few minutes."
        ));
        self.start_btn.set_visible(false);
        self.files_btn.set_visible(false);
    }

    pub fn show_storage(&self, used: u64, total: Option<u64>) {
        match total.filter(|t| *t > 0) {
            Some(t) => {
                self.storage_row
                    .set_subtitle(&format!("{} of {} used", glib::format_size(used), glib::format_size(t)));
                self.storage_bar.set_value(used as f64 / t as f64);
                self.storage_bar.set_visible(true);
            }
            None => self
                .storage_row
                .set_subtitle(&format!("{} used", glib::format_size(used))),
        }
    }

    pub fn storage_unavailable(&self) {
        self.storage_row.set_subtitle("Not available offline");
        self.storage_loaded.set(false);
    }

    pub fn add_activity(
        &self,
        a: &Account,
        path: &str,
        change: Change,
        window: &gtk::Window,
        toasts: &adw::ToastOverlay,
    ) {
        let removed = format!("Removed from {}", a.provider.cloud());
        let (icon, what) = match change {
            Change::Uploaded => ("send-to-symbolic", "Uploaded"),
            Change::Downloaded => ("folder-download-symbolic", "Downloaded"),
            Change::DeletedLocal => ("user-trash-symbolic", "Removed from this computer"),
            Change::DeletedRemote => ("user-trash-symbolic", removed.as_str()),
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
            && let Some(file) = a.folder.as_deref().and_then(|f| crate::ui::on_disk(f, path))
        {
            let show = gtk::Button::builder()
                .icon_name("folder-open-symbolic")
                .tooltip_text("Show in Folder")
                .valign(gtk::Align::Center)
                .build();
            show.add_css_class("flat");
            let (f, window) = (file.clone(), window.clone());
            show.connect_clicked(move |_| {
                gtk::FileLauncher::new(Some(&gio::File::for_path(&f))).open_containing_folder(
                    Some(&window),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            });
            let open = crate::ui::small_button("Open", "Open the file");
            let toasts = toasts.clone();
            open.connect_clicked(move |_| crate::ui::open_file(&file, &toasts));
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

    /// The files being copied right now, rebuilt on every stats line.
    fn show_transfers(&self, transfers: &[sync::Transfer], up: bool) {
        self.now_list.remove_all();
        self.now_group.set_visible(!transfers.is_empty());
        for t in transfers {
            let mut sub = vec![
                format!("{}%", t.percentage),
                format!("{} of {}", glib::format_size(t.bytes), glib::format_size(t.size)),
            ];
            if t.speed >= 1.0 {
                sub.push(format!("{}/s", glib::format_size(t.speed as u64)));
            }
            let row = adw::ActionRow::builder()
                .title(t.file_name())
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
}

impl Engine {
    /// Live numbers of a check, on the setup page.
    pub fn show_check_stats(&self, st: &sync::Stats, cloud: &str) {
        let p = &self.page;
        // The total is unknown until both sides are listed.
        if st.total_checks > 0 {
            p.check_progress.set_fraction(st.checks as f64 / st.total_checks as f64);
        } else {
            p.check_progress.pulse();
        }
        let [up, down, ..] = self.check.get();
        p.summary.set_text(&format!(
            "{}\nLooked at {} files and folders here and in {cloud} ({}). So far {} to download, {} to upload.",
            self.step_text.borrow(),
            num(st.listed),
            clock(st.elapsed_time),
            num(down as u64),
            num(up as u64)
        ));
    }

    /// What the check found, and the button to start.
    pub fn show_check(&self, cloud: &str) {
        let p = &self.page;
        let [up, down, del_local, del_remote] = self.check.get();
        let mut parts = Vec::new();
        if down > 0 {
            parts.push(format!("download {} from {cloud}", files(down)));
        }
        if up > 0 {
            parts.push(format!("upload {} to {cloud}", files(up)));
        }
        if del_local + del_remote > 0 {
            parts.push(format!("delete {}", files(del_local + del_remote)));
        }
        let text = if parts.is_empty() {
            format!("The folder already matches your {cloud}.")
        } else {
            format!(
                "The first sync will {}. Nothing is deleted on either side.",
                parts.join(" and ")
            )
        };
        p.check_progress.set_visible(false);
        p.summary.set_text(&text);
        p.check_btn.set_sensitive(true);
        p.check_btn.set_label("Check Again");
        p.start_btn.set_visible(true);
        p.files_btn.set_visible(!self.check_files.borrow().is_empty());
    }

    pub fn check_failed(&self, o: &Outcome, cloud: &str) {
        let p = &self.page;
        p.check_progress.set_visible(false);
        p.check_btn.set_sensitive(true);
        p.check_btn.set_label("Check Again");
        p.summary.set_text(&format!("The check failed: {}", message(o, cloud)));
    }

    /// The live numbers of a sync (not a check).
    pub fn show_stats(&self, st: &sync::Stats) {
        let p = &self.page;
        let elapsed = clock(st.elapsed_time);
        let step = self.step_text.borrow().clone();
        let tiles: [(String, String); 4] = if st.total_transfers > 0 {
            p.progress.set_fraction(st.bytes as f64 / st.total_bytes.max(1) as f64);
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
            p.progress.pulse();
            [
                (num(st.listed), "Files and folders checked".into()),
                (elapsed, "Elapsed".into()),
                ("–".into(), "Speed".into()),
                ("–".into(), "Time left".into()),
            ]
        };
        p.show_transfers(&st.transferring, step.contains("Uploading"));
        for ((value, caption), (v, c)) in p.tiles.iter().zip(tiles) {
            value.set_text(&v);
            caption.set_text(&c);
        }
        let text = match (step.is_empty(), st.total_transfers > 0) {
            (false, _) => step,
            (true, true) => "Transferring files".to_string(),
            (true, false) => "Looking for changes".to_string(),
        };
        p.status_detail.set_text(&text);
        self.stats_text.replace(text);
    }

    /// Puts the account's state on its page, banner and tab, and returns it as (icon, title) for
    /// the tray.
    pub fn refresh(&self, account: &Account) -> (&'static str, &'static str) {
        let p = &self.page;
        let folder = account.folder.as_deref();
        let exists = folder.is_some_and(Path::is_dir);
        let running = self.running.get();
        let problem = self.problem.borrow().clone();
        let cloud = account.provider.cloud();
        let paused = account.paused;
        let (icon, title, detail) = match (running, &problem) {
            (Some(Kind::First), _) => (
                "view-refresh-symbolic",
                "Syncing for the First Time",
                self.stats_text.borrow().clone(),
            ),
            (Some(Kind::Check), _) => (
                "view-refresh-symbolic",
                "Checking Changes",
                format!("Comparing the folder with your {cloud}"),
            ),
            (Some(_), _) => ("view-refresh-symbolic", "Syncing", self.stats_text.borrow().clone()),
            _ if !account.ready() => (
                "folder-symbolic",
                "Not Set Up",
                format!("Choose a folder to keep in sync with {cloud}."),
            ),
            (None, Some(o)) => (
                "dialog-warning-symbolic",
                problem_title(o),
                match o {
                    Outcome::Failed(_) => format!("{} Cirrus tries again in a few minutes.", message(o, cloud)),
                    _ => message(o, cloud),
                },
            ),
            (None, None) if !exists => (
                "drive-harddisk-symbolic",
                "Folder Not Available",
                format!(
                    "Connect or mount the disk that holds {}.",
                    folder.map(pretty).unwrap_or_default()
                ),
            ),
            (None, None) if paused => (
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
        let class = match icon {
            "view-refresh-symbolic" => "busy",
            "object-select-symbolic" => "ok",
            "dialog-warning-symbolic" => "warn",
            _ => "idle",
        };
        p.status_icon.set_icon_name(Some(icon));
        for c in ["busy", "ok", "warn", "idle"] {
            p.status_icon.remove_css_class(c);
        }
        p.status_icon.add_css_class(class);
        if let Some(tab) = p.tab.borrow().as_ref() {
            tab.set_title(Some(&account.name));
            tab.set_icon_name(Some(icon));
            tab.set_needs_attention(running.is_none() && problem.is_some());
        }

        // A check runs on the setup page; once the first sync is approved the status page shows.
        p.stack
            .set_visible_child_name(if account.ready() { "status" } else { "setup" });
        p.status_title.set_text(title);
        p.status_detail.set_text(&detail);
        let busy = running.is_some_and(|k| k != Kind::Check);
        p.progress.set_visible(busy);
        p.tiles_box.set_visible(busy);
        if !busy {
            p.now_group.set_visible(false);
            p.now_list.remove_all();
        }
        if busy && p.tiles[0].0.text().is_empty() {
            for ((value, caption), c) in
                p.tiles
                    .iter()
                    .zip(["Files and folders checked", "Elapsed", "Speed", "Time left"])
            {
                value.set_text("–");
                caption.set_text(c);
            }
        }
        p.sync_btn.set_sensitive(running.is_none() && exists);
        p.sync_btn
            .set_label(if running.is_some() { "Syncing…" } else { "Sync Now" });
        p.folder_row.set_subtitle(&folder.map(pretty).unwrap_or_default());
        p.open_btn.set_sensitive(exists);

        p.pause_btn.set_visible(account.ready());
        p.pause_btn.set_icon_name(if paused {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        p.pause_btn
            .set_tooltip_text(Some(if paused { "Resume Syncing" } else { "Pause Syncing" }));

        match &problem {
            Some(Outcome::NeedsResync(_)) if running.is_none() => {
                p.banner
                    .set_title("Resync to start again. Files deleted since the last sync may come back.");
                p.banner.set_button_label(Some("Resync"));
                p.banner.set_revealed(true);
            }
            Some(Outcome::TooManyDeletes(_)) if running.is_none() => {
                p.banner
                    .set_title("If that was on purpose, sync anyway. Otherwise restore the files first.");
                p.banner.set_button_label(Some("Sync Anyway"));
                p.banner.set_revealed(true);
            }
            _ => p.banner.set_revealed(false),
        }
        (icon, title)
    }
}

/// "1 file", "12 files".
fn files(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{} files", num(n as u64))
    }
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

#[cfg(test)]
mod tests {
    #[test]
    fn formats_time_left() {
        assert_eq!(super::short_duration(30.0), "< 1 min");
        assert_eq!(super::short_duration(7500.0), "2 h 5 min");
    }

    #[test]
    fn counts_files() {
        assert_eq!(super::files(1), "1 file");
        assert_eq!(super::files(1200), "1,200 files");
    }
}
