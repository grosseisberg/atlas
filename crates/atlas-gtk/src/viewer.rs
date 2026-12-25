//! Full-size screenshot viewer, opened by clicking a screenshot on the
//! detail page.

use atlas_core::i18n::gettext;
use std::rc::Rc;

use atlas_core::model::Screenshot;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk, glib};

use crate::gallery::Strip;

/// Share of the window the viewer covers.
const WINDOW_SHARE: f64 = 0.92;
/// Size used when the window size is unknown.
const FALLBACK_SIZE: (i32, i32) = (1200, 800);
/// Upper bound of the decoded size in pixels (4K).
const MAX_DECODE: (i32, i32) = (3840, 2400);

/// Opens the viewer over the window of `parent`, showing page `index`.
pub fn open(parent: &impl IsA<gtk::Widget>, screenshots: Vec<Screenshot>, index: usize) {
    if screenshots.is_empty() {
        return;
    }
    let window = parent.root().and_downcast::<gtk::Window>();
    let (width, height) = window
        .as_ref()
        .map(|w| (w.width(), w.height()))
        .filter(|(w, h)| *w > 0 && *h > 0)
        .unwrap_or(FALLBACK_SIZE);
    let width = (f64::from(width) * WINDOW_SHARE) as i32;
    let height = (f64::from(height) * WINDOW_SHARE) as i32;
    let scale = parent.as_ref().scale_factor().max(1);
    let max = (
        (width * scale).min(MAX_DECODE.0),
        (height * scale).min(MAX_DECODE.1),
    );

    let strip = Rc::new(Strip::new(max, true, None));
    strip.set(&screenshots, index);
    strip.overlay.set_margin_start(12);
    strip.overlay.set_margin_end(12);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_bottom(12)
        .build();
    content.append(&strip.overlay);
    content.append(&strip.caption);
    content.append(&strip.dots);

    let header = adw::HeaderBar::builder()
        .show_title(false)
        .css_classes(["flat"])
        .build();
    let view = adw::ToolbarView::builder().content(&content).build();
    view.add_top_bar(&header);

    let dialog = adw::Dialog::builder()
        .title(gettext("Screenshots"))
        .content_width(width)
        .content_height(height)
        .child(&view)
        .build();

    // Arrow keys switch pages even while a navigation button has focus.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let keys_strip = Rc::clone(&strip);
    keys.connect_key_pressed(move |_, key, _, _| match key {
        gdk::Key::Left | gdk::Key::KP_Left => {
            keys_strip.step(-1);
            glib::Propagation::Stop
        }
        gdk::Key::Right | gdk::Key::KP_Right => {
            keys_strip.step(1);
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    dialog.add_controller(keys);

    dialog.present(window.as_ref());
    // The carousel can only scroll once it has a size.
    strip.jump(index);
    glib::idle_add_local_once(move || strip.jump(index));
}
