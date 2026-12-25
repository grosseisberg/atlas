//! Development aid (feature `dev-screenshot`): renders the window to a PNG.

use std::time::Duration;

use atlas_core::model::{App, InstallState, PackageFormat};
use relm4::gtk::{self, glib, prelude::*};

/// Query to type before the screenshot, from `ATLAS_QUERY`.
pub fn query() -> Option<String> {
    std::env::var("ATLAS_QUERY").ok().filter(|q| !q.is_empty())
}

/// Whether to open the first result's detail page, from `ATLAS_DETAIL`.
/// A format name (`flatpak`, `snap`) also selects that format.
pub fn detail() -> Option<Option<PackageFormat>> {
    let value = std::env::var("ATLAS_DETAIL")
        .ok()
        .filter(|v| !v.is_empty())?;
    Some(
        PackageFormat::ALL
            .into_iter()
            .find(|f| f.as_str() == value.to_lowercase()),
    )
}

/// Whether to open the first AppImage's detail page (`ATLAS_DETAIL=appimage`
/// with `ATLAS_INSTALLED_PAGE`).
pub fn appimage_detail() -> bool {
    std::env::var("ATLAS_DETAIL").is_ok_and(|v| v.eq_ignore_ascii_case("appimage"))
}

/// Category page to open, from `ATLAS_CATEGORY` (e.g. `development`).
pub fn category() -> Option<atlas_core::discover::Category> {
    atlas_core::discover::Category::from_id(&std::env::var("ATLAS_CATEGORY").ok()?)
}

/// Whether to open the updates page, from `ATLAS_UPDATES_PAGE`.
pub fn updates() -> bool {
    std::env::var("ATLAS_UPDATES_PAGE").is_ok_and(|v| !v.is_empty())
}

/// Whether to open the installed page, from `ATLAS_INSTALLED_PAGE`.
pub fn installed() -> bool {
    std::env::var("ATLAS_INSTALLED_PAGE").is_ok_and(|v| !v.is_empty())
}

/// Marks the first `ATLAS_FAKE_UPDATES` installed packages as outdated, so
/// the updates page has something to show.
pub fn fake_updates(apps: &mut [App]) {
    let count: usize = std::env::var("ATLAS_FAKE_UPDATES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let installed = apps
        .iter_mut()
        .flat_map(|a| &mut a.packages)
        .filter(|p| p.state.is_installed());
    for package in installed.take(count) {
        let version = match &package.state {
            InstallState::Installed { version } => version.clone(),
            _ => None,
        };
        package.state = InstallState::UpdateAvailable {
            installed: version,
            available: Some("99.0".into()),
        };
    }
}

/// Whether to open the preferences, from `ATLAS_SETTINGS`.
pub fn settings() -> bool {
    std::env::var("ATLAS_SETTINGS").is_ok_and(|v| !v.is_empty())
}

/// Whether to show only the cached catalog, without loading the fresh one,
/// from `ATLAS_CACHE_ONLY`.
pub fn cache_only() -> bool {
    std::env::var("ATLAS_CACHE_ONLY").is_ok_and(|v| !v.is_empty())
}

/// Fake progress fraction to show on the detail page, from `ATLAS_PROGRESS`.
pub fn progress() -> Option<f32> {
    std::env::var("ATLAS_PROGRESS").ok()?.parse().ok()
}

/// If `ATLAS_SCREENSHOT` is set, saves `window` there after `delay` and quits.
pub fn schedule(window: &impl IsA<gtk::Widget>, delay: Duration) {
    let Ok(path) = std::env::var("ATLAS_SCREENSHOT") else {
        return;
    };
    // Page transitions stall while the window is in the background.
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_enable_animations(false);
    }
    let window = window.as_ref().clone();
    glib::timeout_add_local_once(delay, move || {
        if let Err(e) = save(&window, &path) {
            eprintln!("atlas: screenshot failed: {e}");
        }
        relm4::main_application().quit();
    });
}

fn save(widget: &gtk::Widget, path: &str) -> Result<(), String> {
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let (width, height) = (f64::from(widget.width()), f64::from(widget.height()));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, width, height);
    let node = snapshot.to_node().ok_or("nothing to render")?;
    let native = widget.native().ok_or("widget is not realized")?;
    let renderer = native.renderer().ok_or("no renderer")?;
    let texture = renderer.render_texture(&node, None);
    texture.save_to_png(path).map_err(|e| e.to_string())?;
    eprintln!("atlas: screenshot saved to {path}");
    Ok(())
}
