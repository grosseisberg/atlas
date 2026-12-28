//! Atlas desktop application entry point.

mod app;
mod appimage_detail;
mod appimages;
mod background;
mod category;
mod description;
mod detail;
mod discover;
mod gallery;
mod i18n;
mod icon;
mod installed;
mod launch;
mod package_file;
mod permissions;
mod present;
mod queue;
mod reopen;
mod result_row;
#[cfg(feature = "dev-screenshot")]
mod screenshot;
mod settings;
mod textures;
mod updates;
mod viewer;

use relm4::RelmApp;

/// Application id (reverse DNS of the project home).
pub(crate) const APP_ID: &str = "io.github.grosseisberg.Atlas";

// GTK 4.14 (Ubuntu 24.04) has no CSS variables and no `color-mix()`.
const CSS: &str = "
.result-row {
    padding: 8px 10px;
}
.publisher {
    padding: 2px 6px;
    margin-left: -6px;
    min-height: 0;
}
.format-badge {
    font-size: 0.8em;
    font-weight: 600;
    padding: 2px 9px;
    border-radius: 999px;
    background-color: alpha(currentColor, 0.08);
}
.format-badge.preferred {
    color: @accent_color;
    background-color: alpha(@accent_bg_color, 0.18);
}
.update-badge {
    font-size: 0.65em;
    font-weight: 700;
    min-width: 8px;
    padding: 0 4px;
    margin: -5px -7px 0 0;
    border-radius: 999px;
    color: @accent_fg_color;
    background-color: @accent_bg_color;
}
listview.results {
    background: none;
    padding: 12px 0;
}
listview.results > row {
    border-radius: 12px;
    margin: 2px 12px;
}
.app-card {
    padding: 14px;
}
.category-button {
    padding: 10px 14px;
}
.discover-header {
    margin-top: 18px;
}
.screenshots {
    border-radius: 12px;
    background-color: alpha(currentColor, 0.05);
}
";

fn main() {
    if std::env::var_os("ATLAS_SCHEDULED_CHECK").is_some() {
        if let Err(e) = background::run() {
            eprintln!("atlas: scheduled check: {e}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::var_os("ATLAS_MAINTENANCE").is_some() {
        if let Err(e) = background::maintain() {
            eprintln!("atlas: maintenance: {e}");
            std::process::exit(1);
        }
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if atlas_cli::wants(&args) {
        std::process::exit(command_line(&args).into());
    }
    use relm4::gtk::{gio, prelude::*};

    reopen::remember();
    let app = RelmApp::new(APP_ID).with_args(std::env::args().collect());
    let application = relm4::main_application();
    // Files passed on the command line or through "Open with" (AppImages).
    let mut flags = application.flags() | gio::ApplicationFlags::HANDLES_OPEN;
    // Screenshot runs must not hand over to an Atlas window that is already open.
    if cfg!(feature = "dev-screenshot") {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    application.set_flags(flags);
    application.connect_activate(|application| {
        if let Some(window) = application.active_window() {
            window.present();
        }
    });
    application.connect_open(|application, files, _| {
        app::open_files(files.iter().filter_map(|f| f.path()).collect());
        if let Some(window) = application.active_window() {
            window.present();
        }
    });
    relm4::set_global_css(CSS);
    #[cfg(debug_assertions)]
    register_source_icons();
    relm4::gtk::Window::set_default_icon_name(APP_ID);
    app.run::<app::AppModel>(());
    reopen::run_if_requested();
}

/// Runs a command without starting GTK (ADR-054).
fn command_line(args: &[String]) -> u8 {
    let config = atlas_core::config::Config::load();
    let language = config.as_ref().map(|c| c.appearance.language.as_str());
    i18n::init(language.unwrap_or("system"));
    let host = atlas_cli::Host {
        launch: launch::without_display,
        background_checks: background::set_timer,
    };
    atlas_cli::run(args, config, host)
}

/// Makes the bundled icons available while Atlas runs from the source tree. An
/// installed Atlas finds them in the system icon theme instead; release builds
/// must not look into a directory of the build machine.
#[cfg(debug_assertions)]
fn register_source_icons() {
    use relm4::gtk::{self, gdk};

    let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons"));
    if dir.is_dir()
        && let Some(display) = gdk::Display::default()
    {
        gtk::IconTheme::for_display(&display).add_search_path(dir);
    }
}
