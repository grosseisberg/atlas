//! Adding a `.deb` or `.rpm` file (ADR-042, ADR-053): the file chooser and the confirmation
//! dialog. Installing runs through the window's operation queue like any
//! install, with the file's path as the package id. From the moment it
//! is opened until it is installed, the file shows on the installed tab
//! (ADR-052).

use atlas_core::i18n::{gettext, tr};
use std::path::{Path, PathBuf};

use atlas_core::backends::package_file::FileInfo;
use atlas_core::backends::package_icon;
use atlas_core::model::PackageFormat;
use atlas_core::text::{package_file_body as confirm_body, package_title as title};
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk, gio};

use crate::icon;

/// A package file being added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub path: PathBuf,
    pub format: PackageFormat,
    /// The file name until the file is read, then the package name.
    pub name: String,
    pub stage: Stage,
    /// The app's icon, once found in the package.
    pub icon: Option<gdk::Texture>,
}

/// How far a [`Pending`] file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Read for its confirmation dialog.
    Reading,
    /// The confirmation dialog is open.
    Confirming,
    /// Confirmed: waiting in the operation queue or installing.
    Queued,
}

impl Pending {
    pub fn new(path: PathBuf, format: PackageFormat) -> Self {
        Self {
            name: crate::present::file_label(&path),
            path,
            format,
            stage: Stage::Reading,
            icon: None,
        }
    }

    /// Package id of the install job: the file's path.
    pub fn id(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

/// File name extension and MIME type of a distribution's package files.
fn file_type(format: PackageFormat) -> (&'static str, &'static str) {
    match format {
        PackageFormat::Rpm => ("rpm", "application/x-rpm"),
        _ => ("deb", "application/vnd.debian.binary-package"),
    }
}

/// The extension with its dot, as shown to the user.
pub fn extension(format: PackageFormat) -> String {
    format!(".{}", file_type(format).0)
}

/// Lets the user pick package files; `picked` gets the chosen paths.
pub fn choose(
    window: Option<&gtk::Window>,
    format: PackageFormat,
    picked: impl Fn(Vec<PathBuf>) + 'static,
) {
    let (suffix, mime) = file_type(format);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(gettext("Package Files")));
    filter.add_mime_type(mime);
    filter.add_suffix(suffix);
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let dialog = gtk::FileDialog::builder()
        .title(gettext("Install Package Files"))
        .modal(true)
        .filters(&filters)
        .default_filter(&filter)
        .build();
    dialog.open_multiple(window, gio::Cancellable::NONE, move |result| {
        let Ok(files) = result else {
            return;
        };
        let paths: Vec<PathBuf> = (0..files.n_items())
            .filter_map(|i| files.item(i)?.downcast::<gio::File>().ok()?.path())
            .collect();
        if !paths.is_empty() {
            picked(paths);
        }
    });
}

/// The icon of the app in the package file at `path`; `None` when it has none.
pub async fn load_icon(path: &Path, package: &str) -> Option<gdk::Texture> {
    let data = match package_icon::read(path, package).await {
        Ok(data) => data?,
        Err(e) => {
            eprintln!("atlas: reading the icon of {}: {e}", path.display());
            return None;
        }
    };
    relm4::spawn_blocking(move || icon::decode_bytes(&data.bytes, 2 * icon::PREVIEW_ICON_SIZE))
        .await
        .ok()
        .flatten()
}

/// Asks before installing; `answered` gets whether the user agreed.
pub fn confirm(
    window: Option<&gtk::Window>,
    info: &FileInfo,
    file: &Path,
    answered: impl Fn(bool) + 'static,
) {
    let dialog = adw::AlertDialog::new(
        Some(&tr!("Install {0}?", title(info))),
        Some(&confirm_body(info, file)),
    );
    dialog.add_responses(&[
        ("cancel", gettext("Cancel")),
        ("install", gettext("Install")),
    ]);
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| answered(response == "install"));
    dialog.present(window);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> FileInfo {
        FileInfo {
            name: "code".into(),
            version: "1.107.0".into(),
            summary: "Code editing. Redefined.".into(),
            description: String::new(),
            architecture: "amd64".into(),
            maintainer: Some("Microsoft Corporation".into()),
        }
    }

    #[test]
    fn extensions() {
        assert_eq!(extension(PackageFormat::Apt), ".deb");
        assert_eq!(extension(PackageFormat::Rpm), ".rpm");
    }

    #[test]
    fn dialog_texts() {
        assert_eq!(title(&info()), "code 1.107.0");
        let body = confirm_body(&info(), Path::new("/home/me/Downloads/code_amd64.deb"));
        assert!(body.starts_with("Code editing. Redefined.\n\nFile: code_amd64.deb\n"));
        assert!(body.contains("Maintainer: Microsoft Corporation"));
    }
}
