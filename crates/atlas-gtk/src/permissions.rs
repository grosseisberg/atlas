//! Rows of the "Permissions" group on the detail pages (ADR-040), shown the
//! way phones do: whether the app runs in a sandbox, one row per group that
//! matters (files, camera, microphone, …). The permissions every desktop app
//! has ([`Category::Basic`]) are not shown at all. Plain information in a
//! neutral tone; nothing is styled as a warning.

use atlas_core::i18n::gettext;
use atlas_core::permissions::{Category, Permissions, Sandbox};
use atlas_core::text::{group_subtitle, permission_title as category_title, sandbox_text};
use relm4::adw::{self, prelude::*};
use relm4::gtk;

fn sandbox_icon(sandbox: Sandbox) -> &'static str {
    if sandbox.is_sandboxed() {
        "changes-prevent-symbolic"
    } else {
        "changes-allow-symbolic"
    }
}

/// Symbolic icon of a permission group.
pub fn category_icon(category: Category) -> &'static str {
    match category {
        Category::Files => "folder-symbolic",
        Category::Camera => "camera-web-symbolic",
        Category::Microphone => "audio-input-microphone-symbolic",
        Category::Location => "location-services-active-symbolic",
        Category::Network => "network-transmit-receive-symbolic",
        Category::Devices => "media-removable-symbolic",
        Category::Personal => "dialog-password-symbolic",
        Category::System => "computer-symbolic",
        Category::Basic => "", // never shown
    }
}

fn icon(name: &str) -> gtk::Image {
    let image = gtk::Image::from_icon_name(name);
    image.add_css_class("dim-label");
    image
}

/// The sandbox row, then one row per notable group; the usual permissions
/// are left out.
pub fn rows(permissions: &Permissions) -> Vec<gtk::Widget> {
    let (title, subtitle) = sandbox_text(permissions);
    let sandbox = adw::ActionRow::builder()
        .title(title)
        .use_markup(false)
        .subtitle(subtitle)
        .build();
    sandbox.add_prefix(&icon(sandbox_icon(permissions.sandbox)));
    let mut rows: Vec<gtk::Widget> = vec![sandbox.upcast()];

    for (category, labels) in permissions.groups() {
        if category == Category::Basic {
            continue;
        }
        let row = adw::ActionRow::builder()
            .title(category_title(category))
            .use_markup(false)
            .build();
        let subtitle = group_subtitle(category, &labels);
        if !subtitle.is_empty() {
            row.set_subtitle(&subtitle);
        }
        row.add_prefix(&icon(category_icon(category)));
        rows.push(row.upcast());
    }
    rows
}

/// Placeholder row while the permissions are read.
pub fn loading_row() -> gtk::Widget {
    let row = adw::ActionRow::builder()
        .title(gettext("Checking permissions…"))
        .build();
    row.add_css_class("dim-label");
    row.add_suffix(&gtk::Spinner::builder().spinning(true).build());
    row.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::permissions::Permission;

    fn permissions(sandbox: Sandbox, categories: &[Category], listed: bool) -> Permissions {
        Permissions {
            sandbox,
            items: categories
                .iter()
                .map(|&category| Permission {
                    category,
                    label: "x".into(),
                })
                .collect(),
            listed,
        }
    }

    #[test]
    fn sandbox_texts() {
        let sandboxed = |categories, listed| {
            sandbox_text(&permissions(Sandbox::Sandboxed, categories, listed)).1
        };
        assert_eq!(
            sandboxed(&[Category::Camera, Category::Basic], true),
            "Can reach only what is listed"
        );
        assert_eq!(sandboxed(&[Category::Basic], true), "Needs no permissions");
        assert_eq!(sandboxed(&[], true), "Needs no permissions");
        assert_eq!(sandboxed(&[], false), "Its permissions could not be read");
        assert_eq!(sandbox_text(&Permissions::unsandboxed()).0, "Not sandboxed");
        assert!(
            sandbox_text(&permissions(Sandbox::Classic, &[], true))
                .1
                .starts_with("Classic snap")
        );
    }

    #[test]
    fn group_subtitles_skip_the_title() {
        assert_eq!(group_subtitle(Category::Camera, &["Camera"]), "");
        assert_eq!(
            group_subtitle(Category::Files, &["Home folder", "Removable drives"]),
            "Home folder, Removable drives"
        );
    }
}
