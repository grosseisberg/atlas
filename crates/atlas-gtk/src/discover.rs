//! Discover view (ADR-027): the home screen while the search entry is empty.
//! Category buttons, then rows of app cards: editor picks, popular and
//! trending apps, and the best apps of every category.
//!
//! The view only shows what it is given; the window builds the rows.

use std::cell::RefCell;
use std::rc::Rc;

use atlas_core::discover::Category;
use atlas_core::i18n::gettext;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, pango};
use relm4::prelude::*;

use crate::icon;
use crate::present::{self, DiscoverSection, ResultData};

/// Icon size on the app cards.
const CARD_ICON_SIZE: i32 = 56;

pub struct DiscoverView {
    sections: Vec<DiscoverSection>,
    icon_pendings: Vec<icon::Pending>,
}

#[derive(Debug)]
pub enum Input {
    /// New rows; empty shows the plain search prompt.
    Set(Vec<DiscoverSection>),
}

#[derive(Debug)]
pub enum Output {
    /// A card was clicked: show the app at this index.
    Open(usize),
    /// A category button or "See All" was clicked.
    ShowCategory(Category),
}

impl DiscoverView {
    fn rebuild(&mut self, widgets: &DiscoverViewWidgets, sender: &ComponentSender<Self>) {
        let content = &widgets.content;
        while let Some(child) = content.first_child() {
            content.remove(&child);
        }
        self.icon_pendings.clear();
        widgets
            .stack
            .set_visible_child_name(if self.sections.is_empty() {
                "empty"
            } else {
                "content"
            });
        if self.sections.is_empty() {
            return;
        }

        let categories: Vec<Category> = self.sections.iter().filter_map(|s| s.category).collect();
        content.append(&category_buttons(&categories, sender));
        for section in &self.sections {
            content.append(&section_header(section, sender));
            let grid = card_grid();
            for (index, data) in &section.cards {
                let (card, pending) = card(*index, data, sender);
                grid.insert(&card, -1);
                self.icon_pendings.push(pending);
            }
            content.append(&grid);
        }
        // New rows start at the top; after the layout, which may move the
        // view while the old rows go away.
        let adjustment = widgets.scroller.vadjustment();
        gtk::glib::idle_add_local_once(move || adjustment.set_value(0.0));
    }
}

/// Buttons leading to every category that has apps.
fn category_buttons(
    categories: &[Category],
    sender: &ComponentSender<DiscoverView>,
) -> gtk::FlowBox {
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(true)
        .min_children_per_line(2)
        .max_children_per_line(5)
        .row_spacing(8)
        .column_spacing(8)
        .build();
    for &category in categories {
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.append(&gtk::Image::from_icon_name(present::category_icon(
            category,
        )));
        let label = gtk::Label::new(Some(category.display_name()));
        label.set_ellipsize(pango::EllipsizeMode::End);
        content.append(&label);
        let button = gtk::Button::builder()
            .child(&content)
            .tooltip_text(category.display_name())
            .css_classes(["card", "category-button"])
            .build();
        let output = sender.output_sender().clone();
        button.connect_clicked(move |_| output.emit(Output::ShowCategory(category)));
        flow.insert(&button, -1);
    }
    flow
}

/// Title of a row, with "See All" for categories.
fn section_header(section: &DiscoverSection, sender: &ComponentSender<DiscoverView>) -> gtk::Box {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header.add_css_class("discover-header");
    let title = gtk::Label::new(Some(section.title));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.add_css_class("title-3");
    header.append(&title);
    if let Some(category) = section.category {
        let more = gtk::Button::builder()
            .label(gettext("See All"))
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        let output = sender.output_sender().clone();
        more.connect_clicked(move |_| output.emit(Output::ShowCategory(category)));
        header.append(&more);
    }
    header
}

fn card_grid() -> gtk::FlowBox {
    gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(true)
        .min_children_per_line(1)
        .max_children_per_line(3)
        .row_spacing(12)
        .column_spacing(12)
        .build()
}

/// A clickable card: icon, name and summary.
fn card(
    index: usize,
    data: &ResultData,
    sender: &ComponentSender<DiscoverView>,
) -> (gtk::Button, icon::Pending) {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    let image = gtk::Image::new();
    image.add_css_class("icon-dropshadow");
    image.set_valign(gtk::Align::Center);
    let pending = icon::Pending::default();
    icon::show(&image, &pending, data.icon.as_ref(), CARD_ICON_SIZE);
    content.append(&image);

    let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
    text.set_valign(gtk::Align::Center);
    text.set_hexpand(true);
    let name = gtk::Label::new(Some(&data.name));
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    name.add_css_class("heading");
    let summary = gtk::Label::new(Some(&data.summary));
    summary.set_xalign(0.0);
    summary.set_wrap(true);
    summary.set_lines(2);
    summary.set_ellipsize(pango::EllipsizeMode::End);
    summary.set_width_chars(16);
    summary.set_max_width_chars(28);
    summary.add_css_class("dim-label");
    summary.add_css_class("caption");
    text.append(&name);
    text.append(&summary);
    content.append(&text);
    if data.installed {
        let installed = gtk::Image::from_icon_name("object-select-symbolic");
        installed.set_tooltip_text(Some(gettext("Installed")));
        installed.add_css_class("success");
        installed.set_valign(gtk::Align::Start);
        content.append(&installed);
    }

    let button = gtk::Button::builder()
        .child(&content)
        .tooltip_text(&data.name)
        .css_classes(["card", "app-card"])
        .build();
    let output = sender.output_sender().clone();
    button.connect_clicked(move |_| output.emit(Output::Open(index)));
    let screenshot = Rc::new(RefCell::new(data.screenshot.clone()));
    crate::gallery::prefetch_on_hover(&button, &screenshot);
    (button, pending)
}

#[relm4::component(pub)]
impl Component for DiscoverView {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        #[name = "stack"]
        gtk::Stack {
            set_transition_type: gtk::StackTransitionType::Crossfade,

            add_named[Some("empty")] = &adw::StatusPage {
                set_icon_name: Some("system-search-symbolic"),
                set_title: gettext("Search Apps"),
            },

            #[name = "scroller"]
            add_named[Some("content")] = &gtk::ScrolledWindow {
                set_hscrollbar_policy: gtk::PolicyType::Never,
                #[wrap(Some)]
                set_child = &adw::Clamp {
                    set_maximum_size: 1080,
                    set_tightening_threshold: 720,
                    set_margin_top: 18,
                    set_margin_bottom: 24,
                    set_margin_start: 18,
                    set_margin_end: 18,
                    #[wrap(Some)]
                    #[name = "content"]
                    set_child = &gtk::Box {
                        set_orientation: gtk::Orientation::Vertical,
                        set_spacing: 12,
                        set_valign: gtk::Align::Start,
                    },
                },
            },
        }
    }

    fn init((): (), root: Self::Root, _sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = DiscoverView {
            sections: Vec::new(),
            icon_pendings: Vec::new(),
        };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Input,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match message {
            Input::Set(sections) if sections == self.sections => return,
            Input::Set(sections) => self.sections = sections,
        }
        self.rebuild(widgets, &sender);
        self.update_view(widgets, sender);
    }
}
