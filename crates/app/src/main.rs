mod engine;
mod page;
mod tray;
mod ui;

fn main() -> gtk::glib::ExitCode {
    ui::run()
}
