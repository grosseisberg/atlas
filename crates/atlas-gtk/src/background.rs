//! Desktop notification delivery and the systemd user timer (ADR-044).
use std::collections::HashMap;
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_core::cache;
use atlas_core::config::Config;
use atlas_core::i18n::count_text;
use atlas_core::updates::{self, Checked, Identities};
use relm4::gtk::{gio, glib, prelude::*};

use crate::APP_ID;

pub const DELIVERY_GRACE: Duration = Duration::from_millis(500);
const TIMER: &str = "atlas-update-check.timer";
const INTERVAL: u64 = 6 * 3600;

/// Only the packaged application manages the packaged timer. Development
/// builds, screenshots and custom configurations must leave it alone.
pub fn configure_timer(enabled: bool) {
    std::thread::spawn(move || set_timer(enabled));
}

/// Like [`configure_timer`], waiting until it is done.
pub fn set_timer(enabled: bool) {
    if cfg!(feature = "dev-screenshot")
        || std::env::var_os(atlas_core::config::CONFIG_ENV).is_some()
        || !std::env::current_exe().is_ok_and(|p| p == std::path::Path::new("/usr/bin/atlas"))
    {
        return;
    }
    let status = std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", "--quiet", TIMER])
        .status();
    if status.is_ok_and(|s| s.success() == enabled) {
        return;
    }
    let action = if enabled { "enable" } else { "disable" };
    if !std::process::Command::new("systemctl")
        .args(["--user", action, "--now", TIMER])
        .status()
        .is_ok_and(|s| s.success())
    {
        eprintln!("atlas: could not {action} {TIMER}");
    }
}

pub fn notify(app: &gio::Application, id: Option<&str>, text: &str, updates: bool) {
    let n = gio::Notification::new("Atlas");
    n.set_body(Some(text));
    n.set_icon(&gio::ThemedIcon::new(APP_ID));
    n.set_default_action(if updates {
        "app.updates"
    } else {
        "app.installed"
    });
    app.send_notification(id, &n);
}

fn slot() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / INTERVAL
}

fn due(now: u64, last: Option<u64>, hours: u16) -> bool {
    last.is_none_or(|last| now < last || now - last >= u64::from(hours) / 6)
}

fn state_path() -> Option<std::path::PathBuf> {
    cache::root().ok().map(|dir| dir.join("update-check"))
}

fn previous() -> (Option<u64>, Identities) {
    let Some(text) = state_path().and_then(|path| fs::read_to_string(path).ok()) else {
        return Default::default();
    };
    decode(&text)
}

fn decode(text: &str) -> (Option<u64>, Identities) {
    let mut lines = text.lines();
    (
        lines.next().and_then(|s| s.parse().ok()),
        lines
            .filter_map(|line| line.split_once('\t'))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    )
}

fn has_new(ids: &Identities, seen: &Identities) -> bool {
    ids.iter()
        .any(|(key, version)| seen.get(key) != Some(version))
}

/// Only a new package or version warrants another notification. Removing
/// an update from the list (or a store temporarily failing) is silent.
pub fn finish_check(app: &gio::Application, config: &Config, ids: Identities, active: bool) {
    let prefs = &config.notifications;
    if !prefs.enabled {
        return;
    }
    let (_, mut seen) = previous();
    if !active && has_new(&ids, &seen) {
        let text = count_text(
            "{n} update available",
            "{n} updates available",
            ids.len() as u64,
        );
        notify(app, Some("updates"), &text, true);
    }
    if ids.is_empty() {
        app.withdraw_notification("updates");
    }
    // Keep only the latest known version per target. Unknown versions
    // are still stable when a store is unreachable for one check.
    seen.extend(ids);
    if let Some(path) = state_path()
        && let Some(dir) = path.parent()
    {
        let state = format!(
            "{}\n{}",
            slot(),
            seen.into_iter()
                .map(|(key, version)| format!("{key}\t{version}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        if let Err(e) = fs::create_dir_all(dir).and_then(|()| fs::write(path, state)) {
            eprintln!("atlas: saving update check: {e}");
        }
    }
}

/// Prefer the existing window so it also receives the refreshed rows.
/// NO_AUTO_START keeps a timer from starting the graphical application.
fn delegate(bus: &gio::DBusConnection) -> bool {
    let args = (
        "scheduled-check",
        Vec::<glib::Variant>::new(),
        HashMap::<String, glib::Variant>::new(),
    );
    bus.call_sync(
        Some(APP_ID),
        "/io/github/grosseisberg/Atlas",
        "org.freedesktop.Application",
        "ActivateAction",
        Some(&args.to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        5000,
        gio::Cancellable::NONE,
    )
    .is_ok()
}

/// Headless timer entry point. Never claim the GUI's unique bus name.
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::load()?;
    if !config.background_checks()
        || !due(slot(), previous().0, config.notifications.interval_hours)
    {
        return Ok(());
    }
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    if delegate(&bus) {
        return Ok(());
    }
    crate::i18n::init(&config.appearance.language);
    let backends = atlas_core::store::create_backends(&config);
    let manager = crate::app::create_appimage_manager(&config);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ids = runtime.block_on(updates::check(
        backends,
        &config.formats,
        manager,
        false,
        |result| match result {
            Checked::Store {
                format,
                refreshed,
                installed,
                system,
            } => {
                for e in [refreshed.err(), installed.err(), system.err()]
                    .into_iter()
                    .flatten()
                {
                    eprintln!("atlas: {format} update check: {e}");
                }
            }
            Checked::AppImages(Err(e)) => eprintln!("atlas: AppImage update check: {e}"),
            Checked::AppImages(Ok(_)) => {}
        },
    ));
    let app = gio::Application::new(Some(APP_ID), gio::ApplicationFlags::NON_UNIQUE);
    app.register(gio::Cancellable::NONE)?;
    finish_check(&app, &config, ids, false);
    // Allow GIO's asynchronous notification backend to reach the session bus.
    glib::MainContext::default().block_on(glib::timeout_future(DELIVERY_GRACE));
    bus.flush_sync(gio::Cancellable::NONE)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_new_targets_and_changed_versions_trigger_notifications() {
        let (last, seen) = decode("31\nfoo\t1\nbar\t2");
        assert_eq!(last, Some(31));
        assert!(!has_new(&seen, &seen));
        assert!(!has_new(&Identities::new(), &seen));
        let mut next = seen.clone();
        next.remove("bar");
        assert!(!has_new(&next, &seen));
        next.insert("foo".into(), "2".into());
        assert!(has_new(&next, &seen));
        next.insert("foo".into(), "1".into());
        next.insert("baz".into(), "1".into());
        assert!(has_new(&next, &seen));
    }

    #[test]
    fn frequency_and_clock_changes() {
        assert!(due(1, None, 24));
        assert!(due(4, Some(3), 6));
        assert!(!due(4, Some(3), 12));
        assert!(due(5, Some(3), 12));
        assert!(!due(6, Some(3), 24));
        assert!(due(7, Some(3), 24));
        assert!(!due(30, Some(3), 168));
        assert!(due(31, Some(3), 168));
        assert!(due(2, Some(3), 24));
    }
}
