//! Installed tab: one "Apps" list of everything on this computer — Flatpak,
//! Snap, APT and RPM apps (ADR-024) and AppImages (ADR-042) — by name. Clicking a
//! row shows the app; the "+" button adds an AppImage or a package file.
//!
//! Files being added show at the top with their progress, from the moment
//! they are opened until they are listed (ADR-052). Unused Flatpak runtimes,
//! if any, get a cleanup row at the bottom (ADR-034).
//!
//! The page only shows what it is given; the window builds the store list
//! and the AppImage section sends its rows.

use atlas_core::backends::native_format;
use atlas_core::i18n::{gettext, tr};
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk};
use relm4::prelude::*;
use std::path::PathBuf;

use crate::appimages;
use crate::icon;
use crate::package_file;
use crate::present;
use crate::updates::{Item, Target};

const ROW_ICON_SIZE: i32 = 32;

pub struct InstalledPage {
    /// Installed store apps; `None` while the catalogs load.
    store: Option<Vec<Item>>,
    /// AppImages; `None` while they are listed.
    appimages: Option<Vec<appimages::Row>>,
    /// Summary of the unused runtimes; `None` hides the cleanup row.
    unused: Option<String>,
    icon_pendings: Vec<icon::Pending>,
    /// Files being added, first opened first.
    adding: Vec<Adding>,
    /// Shown rows of `adding`, to change their progress in place.
    adding_rows: Vec<AddingRow>,
}

/// A file being added: read for its confirmation, waiting for its turn or
/// being installed (ADR-052).
#[derive(Debug, Clone, PartialEq)]
pub struct Adding {
    pub file: PathBuf,
    /// The file name until the file is read, then the app's name.
    pub name: String,
    pub icon: Option<gdk::Texture>,
    /// Format shown in the badge.
    pub kind: &'static str,
    pub text: String,
    /// Share done, when known; a spinner shows otherwise.
    pub fraction: Option<f32>,
    /// Cancels the install (`.deb` files once confirmed).
    pub cancel: Option<Target>,
    /// Whether cancelling is possible now.
    pub cancellable: bool,
}

impl Adding {
    /// Whether `other` can be shown by updating this one's row in place.
    fn same_row(&self, other: &Self) -> bool {
        self.file == other.file
            && self.name == other.name
            && self.icon == other.icon
            && self.kind == other.kind
            && self.cancel == other.cancel
    }
}

/// The widgets of a shown [`Adding`] that change while it runs.
struct AddingRow {
    row: adw::ActionRow,
    bar: gtk::ProgressBar,
    spinner: gtk::Spinner,
    cancel: Option<gtk::Button>,
}

/// Title of the "+" menu entry for package files.
fn package_entry() -> String {
    let extension = native_format().map(package_file::extension);
    tr!("Package File ({0})", extension.unwrap_or_default())
}

/// Shown while nothing is installed.
fn placeholder() -> String {
    match native_format() {
        Some(format) => tr!(
            "Use the + button to add an AppImage or a {0} file, or drop one on the window",
            package_file::extension(format)
        ),
        None => {
            gettext("Use the + button to add an AppImage, or drop one on the window").to_owned()
        }
    }
}

/// Kind of file the "+" button adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    AppImage,
    /// A `.deb` or `.rpm` file, whichever the system uses.
    Package,
}

#[derive(Debug)]
pub enum Input {
    /// New store apps; `None` while the catalogs load.
    SetStore(Option<Vec<Item>>),
    /// New AppImage rows; `None` while they are listed.
    SetAppImages(Option<Vec<appimages::Row>>),
    /// Summary of the unused runtimes (`None`: there are none).
    SetUnused(Option<String>),
    /// Files being added.
    SetAdding(Vec<Adding>),
    /// The tab is opened: start at the top.
    ScrollToTop,
    /// An entry of the "+" menu was chosen.
    Add(FileKind),
}

#[derive(Debug)]
pub enum Output {
    /// A store app row was clicked: show the app.
    Open(Target),
    /// An AppImage row was clicked: show it (index in the AppImage section).
    OpenAppImage(usize),
    /// Remove the unused runtimes (after asking).
    RemoveUnused,
    /// Pick files of this kind to add.
    Add(FileKind),
    /// Cancel adding a file.
    Cancel(Target),
}

/// What a row opens.
#[derive(Debug, Clone)]
enum Opens {
    Store(Target),
    AppImage(usize),
}

/// One row before it is built, for sorting both kinds together.
struct Entry<'a> {
    name: &'a str,
    icon: Option<&'a atlas_core::model::Icon>,
    kind: &'static str,
    subtitle: &'a str,
    opens: Opens,
}

impl InstalledPage {
    fn entries(&self) -> Vec<Entry<'_>> {
        let store = self.store.iter().flatten().map(|item| Entry {
            name: &item.name,
            icon: item.icon.as_ref(),
            kind: item.kind,
            subtitle: &item.subtitle,
            opens: Opens::Store(item.target.clone()),
        });
        let appimages = self.appimages.iter().flatten().map(|row| Entry {
            name: &row.name,
            icon: row.icon.as_ref(),
            kind: "AppImage",
            subtitle: &row.subtitle,
            opens: Opens::AppImage(row.index),
        });
        let mut entries: Vec<Entry<'_>> = store.chain(appimages).collect();
        entries.sort_by_cached_key(|e| (e.name.to_lowercase(), e.kind));
        entries
    }

    fn rebuild(&mut self, widgets: &InstalledPageWidgets, sender: &ComponentSender<Self>) {
        while let Some(child) = widgets.list.first_child() {
            widgets.list.remove(&child);
        }
        let entries = self.entries();
        widgets
            .heading
            .set_label(&present::apps_heading(entries.len()));
        let mut pendings = Vec::with_capacity(entries.len());
        for entry in entries {
            let (row, pending) = row(entry, sender);
            widgets.list.append(&row);
            pendings.push(pending);
        }
        self.icon_pendings = pendings;
        self.show_page(widgets);
    }

    /// The list once the store apps are known or a file is being added.
    fn show_page(&self, widgets: &InstalledPageWidgets) {
        // The hint of the empty list is not needed while a file is added.
        let listed = self.store.iter().flatten().next().is_some()
            || self.appimages.iter().flatten().next().is_some();
        widgets.list.set_visible(listed || self.adding.is_empty());
        let page = if self.store.is_none() && self.adding.is_empty() {
            "loading"
        } else {
            "list"
        };
        widgets.stack.set_visible_child_name(page);
    }

    /// Shows `adding`, changing the shown rows in place when only their
    /// progress changed.
    fn set_adding(
        &mut self,
        adding: Vec<Adding>,
        widgets: &InstalledPageWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let in_place = adding.len() == self.adding.len()
            && adding.iter().zip(&self.adding).all(|(a, b)| a.same_row(b));
        if !in_place {
            while let Some(child) = widgets.adding_list.first_child() {
                widgets.adding_list.remove(&child);
            }
            self.adding_rows = adding
                .iter()
                .map(|item| {
                    let row = adding_row(item, sender);
                    widgets.adding_list.append(&row.row);
                    row
                })
                .collect();
        }
        for (item, row) in adding.iter().zip(&self.adding_rows) {
            row.row.set_subtitle(&item.text);
            show_fraction(&row.bar, &row.spinner, item.fraction);
            if let Some(button) = &row.cancel {
                button.set_sensitive(item.cancellable);
            }
        }
        widgets.adding_list.set_visible(!adding.is_empty());
        self.adding = adding;
        self.show_page(widgets);
    }
}

/// Builds the row of a file being added; its progress is set by the caller.
fn adding_row(item: &Adding, sender: &ComponentSender<InstalledPage>) -> AddingRow {
    let row = adw::ActionRow::builder()
        .title(item.name.as_str())
        .title_lines(1)
        .subtitle_lines(1)
        .use_markup(false)
        .build();
    let image = gtk::Image::new();
    image.set_pixel_size(ROW_ICON_SIZE);
    match &item.icon {
        Some(texture) => image.set_paintable(Some(texture)),
        None => image.set_icon_name(Some(icon::FALLBACK_ICON)),
    }
    row.add_prefix(&image);

    let badge = gtk::Label::new(Some(item.kind));
    badge.add_css_class("format-badge");
    badge.set_valign(gtk::Align::Center);
    row.add_suffix(&badge);
    let bar = gtk::ProgressBar::new();
    bar.set_valign(gtk::Align::Center);
    bar.set_size_request(120, -1);
    row.add_suffix(&bar);
    let spinner = gtk::Spinner::builder().spinning(true).build();
    spinner.set_valign(gtk::Align::Center);
    spinner.set_size_request(24, 24);
    row.add_suffix(&spinner);
    let cancel = item.cancel.clone().map(|target| {
        let button = gtk::Button::from_icon_name("window-close-symbolic");
        button.set_valign(gtk::Align::Center);
        button.set_tooltip_text(Some(gettext("Cancel")));
        button.add_css_class("flat");
        button.add_css_class("circular");
        let output = sender.output_sender().clone();
        button.connect_clicked(move |_| output.emit(Output::Cancel(target.clone())));
        row.add_suffix(&button);
        button
    });
    AddingRow {
        row,
        bar,
        spinner,
        cancel,
    }
}

/// Shows `fraction` on the bar, or the spinner when it is unknown.
fn show_fraction(bar: &gtk::ProgressBar, spinner: &gtk::Spinner, fraction: Option<f32>) {
    if let Some(fraction) = fraction {
        bar.set_fraction(f64::from(fraction.clamp(0.0, 1.0)));
    }
    bar.set_visible(fraction.is_some());
    spinner.set_visible(fraction.is_none());
}

fn row(
    entry: Entry<'_>,
    sender: &ComponentSender<InstalledPage>,
) -> (adw::ActionRow, icon::Pending) {
    let row = adw::ActionRow::builder()
        .title(entry.name)
        .title_lines(1)
        .use_markup(false)
        .activatable(true)
        .build();
    if !entry.subtitle.is_empty() {
        row.set_subtitle(entry.subtitle);
    }
    let output = sender.output_sender().clone();
    let opens = entry.opens;
    row.connect_activated(move |_| {
        output.emit(match &opens {
            Opens::Store(target) => Output::Open(target.clone()),
            Opens::AppImage(index) => Output::OpenAppImage(*index),
        });
    });

    let image = gtk::Image::new();
    let pending = icon::Pending::default();
    icon::show(&image, &pending, entry.icon, ROW_ICON_SIZE);
    row.add_prefix(&image);

    let badge = gtk::Label::new(Some(entry.kind));
    badge.add_css_class("format-badge");
    badge.set_valign(gtk::Align::Center);
    row.add_suffix(&badge);

    let arrow = gtk::Image::from_icon_name("go-next-symbolic");
    arrow.add_css_class("dim-label");
    row.add_suffix(&arrow);
    (row, pending)
}

/// An entry of the "+" menu: a title and what it adds.
fn menu_entry(title: &str, detail: &str) -> gtk::Box {
    let entry = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let title = gtk::Label::new(Some(title));
    title.set_xalign(0.0);
    let detail = gtk::Label::new(Some(detail));
    detail.set_xalign(0.0);
    detail.add_css_class("caption");
    detail.add_css_class("dim-label");
    entry.append(&title);
    entry.append(&detail);
    entry
}

#[relm4::component(pub)]
impl Component for InstalledPage {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        #[name = "stack"]
        gtk::Stack {
            set_transition_type: gtk::StackTransitionType::Crossfade,

            add_named[Some("loading")] = &adw::StatusPage {
                set_title: gettext("Loading installed apps…"),
                #[wrap(Some)]
                set_child = &gtk::Spinner {
                    set_spinning: true,
                    set_width_request: 48,
                    set_height_request: 48,
                },
            },

            #[name = "scroller"]
            add_named[Some("list")] = &gtk::ScrolledWindow {
                set_hscrollbar_policy: gtk::PolicyType::Never,
                #[wrap(Some)]
                set_child = &adw::Clamp {
                    set_maximum_size: 720,
                    set_margin_top: 18,
                    set_margin_bottom: 18,
                    set_margin_start: 12,
                    set_margin_end: 12,

                    #[wrap(Some)]
                    set_child = &gtk::Box {
                        set_orientation: gtk::Orientation::Vertical,
                        set_spacing: 24,
                        set_valign: gtk::Align::Start,

                        gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,
                            set_spacing: 12,

                            gtk::Box {
                                set_spacing: 6,

                                #[name = "heading"]
                                gtk::Label {
                                    set_hexpand: true,
                                    set_xalign: 0.0,
                                    add_css_class: "heading",
                                },
                                gtk::MenuButton {
                                    set_icon_name: "list-add-symbolic",
                                    set_tooltip_text: Some(gettext("Add an App From a File…")),
                                    set_valign: gtk::Align::Center,
                                    add_css_class: "flat",

                                    #[wrap(Some)]
                                    #[name = "add_popover"]
                                    set_popover = &gtk::Popover {
                                        #[wrap(Some)]
                                        set_child = &gtk::Box {
                                            set_orientation: gtk::Orientation::Vertical,

                                            gtk::Button {
                                                add_css_class: "flat",
                                                set_child: Some(&menu_entry(
                                                    "AppImage",
                                                    gettext("Add it to the app menu"),
                                                )),
                                                connect_clicked => Input::Add(FileKind::AppImage),
                                            },
                                            gtk::Button {
                                                set_visible: native_format().is_some(),
                                                add_css_class: "flat",
                                                set_child: Some(&menu_entry(
                                                    &package_entry(),
                                                    gettext("Install it with its dependencies"),
                                                )),
                                                connect_clicked => Input::Add(FileKind::Package),
                                            },
                                        },
                                    },
                                },
                            },

                            #[name = "adding_list"]
                            gtk::ListBox {
                                set_selection_mode: gtk::SelectionMode::None,
                                add_css_class: "boxed-list",
                                set_visible: false,
                            },

                            #[name = "list"]
                            gtk::ListBox {
                                set_selection_mode: gtk::SelectionMode::None,
                                add_css_class: "boxed-list",

                                #[wrap(Some)]
                                set_placeholder = &gtk::Label {
                                    set_label: &placeholder(),
                                    set_wrap: true,
                                    set_justify: gtk::Justification::Center,
                                    set_margin_top: 18,
                                    set_margin_bottom: 18,
                                    set_margin_start: 12,
                                    set_margin_end: 12,
                                    add_css_class: "dim-label",
                                },
                            },
                        },

                        gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,
                            set_spacing: 12,
                            #[watch]
                            set_visible: model.unused.is_some(),

                            gtk::Label {
                                set_label: gettext("Cleanup"),
                                set_xalign: 0.0,
                                add_css_class: "heading",
                            },
                            gtk::ListBox {
                                set_selection_mode: gtk::SelectionMode::None,
                                add_css_class: "boxed-list",

                                adw::ActionRow {
                                    set_title: gettext("Unused Runtimes"),
                                    #[watch]
                                    set_subtitle: model.unused.as_deref().unwrap_or_default(),
                                    add_suffix = &gtk::Button {
                                        set_label: gettext("Remove"),
                                        set_valign: gtk::Align::Center,
                                        connect_clicked[sender] => move |_| {
                                            let _ = sender.output(Output::RemoveUnused);
                                        },
                                    },
                                },
                            },
                        },
                    },
                },
            },
        }
    }

    fn init(_: (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = InstalledPage {
            store: None,
            appimages: None,
            unused: None,
            icon_pendings: Vec::new(),
            adding: Vec::new(),
            adding_rows: Vec::new(),
        };
        let widgets = view_output!();
        widgets.heading.set_label(&present::apps_heading(0));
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
            Input::ScrollToTop => {
                widgets.scroller.vadjustment().set_value(0.0);
                return;
            }
            Input::Add(kind) => {
                widgets.add_popover.popdown();
                let _ = sender.output(Output::Add(kind));
                return;
            }
            Input::SetStore(items) if items == self.store => return,
            Input::SetStore(items) => self.store = items,
            Input::SetAppImages(rows) if rows == self.appimages => return,
            Input::SetAppImages(rows) => self.appimages = rows,
            Input::SetAdding(adding) => {
                if adding != self.adding {
                    self.set_adding(adding, widgets, &sender);
                }
                return;
            }
            Input::SetUnused(unused) => {
                self.unused = unused;
                self.update_view(widgets, sender);
                return;
            }
        }
        self.rebuild(widgets, &sender);
        self.update_view(widgets, sender);
    }
}
