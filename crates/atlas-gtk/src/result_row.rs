//! One row of the search results list.

use atlas_core::i18n::gettext;
use std::cell::RefCell;
use std::rc::Rc;

use atlas_core::model::Screenshot;
use relm4::gtk::{self, pango, prelude::*};
use relm4::typed_view::list::RelmListItem;

use crate::icon::{self, FALLBACK_ICON};
use crate::present::ResultData;

/// Displayed icon size in logical pixels.
const ICON_SIZE: i32 = 48;

/// A search result: index into the app list plus what the row shows.
#[derive(Debug)]
pub struct ResultRow {
    pub app: usize,
    pub data: ResultData,
}

#[derive(Debug)]
pub struct RowWidgets {
    icon: gtk::Image,
    name: gtk::Label,
    summary: gtk::Label,
    badges: [gtk::Label; 3],
    installed: gtk::Image,
    icon_key: icon::Pending,
    /// Screenshot of the bound result, for [`crate::gallery::prefetch_on_hover`].
    screenshot: Rc<RefCell<Option<Screenshot>>>,
}

impl RelmListItem for ResultRow {
    type Root = gtk::Box;
    type Widgets = RowWidgets;

    fn setup(_item: &gtk::ListItem) -> (gtk::Box, RowWidgets) {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        root.add_css_class("result-row");

        let icon = gtk::Image::from_icon_name(FALLBACK_ICON);
        icon.set_pixel_size(ICON_SIZE);
        icon.add_css_class("icon-dropshadow");

        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let label = |class: &str| {
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.set_ellipsize(pango::EllipsizeMode::End);
            label.set_single_line_mode(true);
            label.add_css_class(class);
            label
        };
        let name = label("heading");
        let summary = label("dim-label");
        text.append(&name);
        text.append(&summary);

        let badge_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        badge_box.set_valign(gtk::Align::Center);
        let badges = [(); 3].map(|()| {
            let badge = gtk::Label::new(None);
            badge.add_css_class("format-badge");
            badge_box.append(&badge);
            badge
        });

        let installed = gtk::Image::from_icon_name("object-select-symbolic");
        installed.set_tooltip_text(Some(gettext("Installed")));
        installed.add_css_class("success");
        installed.set_valign(gtk::Align::Center);

        root.append(&icon);
        root.append(&text);
        root.append(&badge_box);
        root.append(&installed);

        let screenshot = Rc::default();
        crate::gallery::prefetch_on_hover(&root, &screenshot);
        let widgets = RowWidgets {
            icon,
            name,
            summary,
            badges,
            installed,
            icon_key: icon::Pending::default(),
            screenshot,
        };
        (root, widgets)
    }

    fn bind(&mut self, widgets: &mut RowWidgets, _root: &mut gtk::Box) {
        let data = &self.data;
        widgets.name.set_label(&data.name);
        widgets.summary.set_label(&data.summary);
        widgets.summary.set_visible(!data.summary.is_empty());
        for (i, badge) in widgets.badges.iter().enumerate() {
            match data.formats.get(i) {
                Some(format) => {
                    badge.set_label(format.display_name());
                    badge.set_visible(true);
                    if i == 0 {
                        badge.add_css_class("preferred");
                    } else {
                        badge.remove_css_class("preferred");
                    }
                }
                None => badge.set_visible(false),
            }
        }
        widgets.installed.set_visible(data.installed);
        widgets.screenshot.replace(data.screenshot.clone());
        icon::show(
            &widgets.icon,
            &widgets.icon_key,
            data.icon.as_ref(),
            ICON_SIZE,
        );
    }

    fn unbind(&mut self, widgets: &mut RowWidgets, _root: &mut gtk::Box) {
        widgets.icon_key.replace(None);
        widgets.screenshot.replace(None);
    }
}
