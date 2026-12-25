//! Updates tab: installed Flatpak / Snap apps, system components (Flatpak
//! runtimes, one row each) and AppImages with an update
//! available, updated one at a time or all in a row (see ADR-018, ADR-029).
//!
//! The page only shows what it is given; the window runs the updates.

use atlas_core::i18n::{gettext, tr};
use atlas_core::model::{Icon, PackageFormat};
use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;
use std::collections::BTreeSet;

use crate::icon;
use crate::present;

const ROW_ICON_SIZE: i32 = 32;

/// What an update applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A Flatpak or Snap package.
    Store { format: PackageFormat, id: String },
    /// A system component (Flatpak runtime), by its update id.
    System { format: PackageFormat, id: String },
    /// An AppImage integrated by Atlas, by its id.
    AppImage { id: String },
}

impl Target {
    pub fn is_apt_group(&self) -> bool {
        matches!(
            self,
            Self::System {
                format: PackageFormat::Apt,
                ..
            }
        )
    }
}

/// One row of the page (also used by the installed page).
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub target: Target,
    pub name: String,
    pub icon: Option<Icon>,
    /// Format shown in the badge.
    pub kind: &'static str,
    /// Second line: the version change here, e.g. `1.2 → 1.3`, the installed
    /// version on the installed page; may be empty.
    pub subtitle: String,
}

/// Progress of the item being updated.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub target: Target,
    pub text: String,
    /// Share done, when the backend reports one.
    pub fraction: Option<f32>,
    /// Whether the update can be cancelled now.
    pub cancellable: bool,
}

/// A shown row and the widgets changed while it updates.
struct Row {
    target: Target,
    row: adw::ActionRow,
    /// Progress widgets of the running item: the bar for a known fraction,
    /// the spinner otherwise; only one is visible.
    progress: Option<(gtk::ProgressBar, gtk::Spinner)>,
    /// Cancel button of the running item.
    cancel: Option<gtk::Button>,
}

pub struct UpdatesPage {
    /// Store updates; `None` while the catalogs load.
    store: Option<Vec<Item>>,
    /// System component rows, one per component.
    system: Vec<Item>,
    appimages: Vec<Item>,
    /// Something runs or the catalogs load: "Check Again" has to wait.
    busy: bool,
    /// "Check Again" runs; the shown rows stay until it is done.
    checking: bool,
    /// The item being updated.
    status: Option<Status>,
    /// Items queued by "Update All" that have not started yet.
    waiting: Vec<Target>,
    icon_pendings: Vec<icon::Pending>,
    /// Shown rows, to change the progress without rebuilding the list.
    rows: Vec<Row>,
    restart: bool,
    failures: BTreeSet<&'static str>,
}

#[derive(Debug)]
pub enum Input {
    /// New store updates; `None` while the catalogs load.
    SetStore(Option<Vec<Item>>),
    SetSystem(Vec<Item>),
    Failure(&'static str, bool),
    ClearFailures,
    SetAppImages(Vec<Item>),
    Busy(bool),
    /// Whether "Check Again" runs.
    Checking(bool),
    Status(Option<Status>),
    Waiting(Vec<Target>),
}

#[derive(Debug)]
pub enum Output {
    /// A row was clicked: show the app.
    Open(Target),
    Update(Target),
    UpdateAll,
    CheckAgain,
    /// Cancel the running or waiting update of this row.
    Cancel(Target),
}

impl UpdatesPage {
    fn count(&self) -> usize {
        self.store.as_ref().map_or(0, Vec::len) + self.system.len() + self.appimages.len()
    }

    /// Shows new progress of the running item without rebuilding the list;
    /// `false` when another item started. Keeping the row lets it be clicked
    /// while the progress changes (PackageKit switches between a percentage
    /// and "unknown" all the time).
    fn update_in_place(&self, status: &Status) -> bool {
        if self
            .status
            .as_ref()
            .is_none_or(|old| old.target != status.target)
        {
            return false;
        }
        let Some(row) = self.rows.iter().find(|r| r.target == status.target) else {
            return false;
        };
        let Some((bar, spinner)) = &row.progress else {
            return false;
        };
        row.row.set_subtitle(&status.text);
        show_fraction(bar, spinner, status.fraction);
        if let Some(cancel) = &row.cancel {
            cancel.set_sensitive(status.cancellable);
        }
        true
    }

    fn rebuild(&mut self, widgets: &UpdatesPageWidgets, sender: &ComponentSender<Self>) {
        while let Some(child) = widgets.sections.first_child() {
            widgets.sections.remove(&child);
        }
        self.icon_pendings.clear();
        self.rows.clear();
        let store = self.store.as_deref().unwrap_or_default();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("boxed-list");
        let items = self
            .system
            .iter()
            .filter(|i| i.target.is_apt_group())
            .chain(store)
            .chain(self.system.iter().filter(|i| !i.target.is_apt_group()))
            .chain(&self.appimages);
        for item in items {
            let (row, pending) = self.row(item, sender);
            list.append(&row.row);
            self.icon_pendings.push(pending);
            self.rows.push(row);
        }
        widgets.sections.append(&list);
        let page = if self.store.is_none() {
            "loading"
        } else if self.count() > 0 {
            "list"
        } else {
            "empty"
        };
        widgets.stack.set_visible_child_name(page);
    }

    fn notice(&self) -> String {
        let mut lines = Vec::new();
        if !self.failures.is_empty() {
            lines.push(self.failure_message());
        }
        if self.restart {
            lines.push(gettext("Restart your computer to finish installing updates").to_owned());
        }
        lines.join("\n")
    }

    fn failure_message(&self) -> String {
        tr!(
            "Could not check updates for {0}",
            self.failures.iter().copied().collect::<Vec<_>>().join(", ")
        )
    }

    fn row(&self, item: &Item, sender: &ComponentSender<Self>) -> (Row, icon::Pending) {
        let status = self.status.as_ref().filter(|s| s.target == item.target);
        let waiting = status.is_none() && self.waiting.contains(&item.target);
        // System components have no page of their own to open.
        let opens = item.target.is_apt_group() || !matches!(item.target, Target::System { .. });
        let row = adw::ActionRow::builder()
            .title(item.name.as_str())
            .title_lines(1)
            .subtitle_lines(2)
            .use_markup(false)
            .activatable(opens)
            .build();
        if opens {
            let output = sender.output_sender().clone();
            let target = item.target.clone();
            row.connect_activated(move |_| output.emit(Output::Open(target.clone())));
        }
        let subtitle = match status {
            Some(status) => status.text.as_str(),
            None if waiting => gettext("Waiting…"),
            None => &item.subtitle,
        };
        if !subtitle.is_empty() {
            row.set_subtitle(subtitle);
        }

        let image = gtk::Image::new();
        let pending = icon::Pending::default();
        icon::show(&image, &pending, item.icon.as_ref(), ROW_ICON_SIZE);
        row.add_prefix(&image);

        let badge = gtk::Label::new(Some(item.kind));
        badge.add_css_class("format-badge");
        badge.set_valign(gtk::Align::Center);
        if item.target.is_apt_group() {
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        }
        row.add_suffix(&badge);

        let mut progress = None;
        let mut cancel = None;
        if let Some(status) = status {
            let bar = gtk::ProgressBar::new();
            bar.set_valign(gtk::Align::Center);
            bar.set_size_request(120, -1);
            row.add_suffix(&bar);
            let spinner = gtk::Spinner::builder().spinning(true).build();
            spinner.set_valign(gtk::Align::Center);
            spinner.set_size_request(24, 24);
            row.add_suffix(&spinner);
            show_fraction(&bar, &spinner, status.fraction);
            progress = Some((bar, spinner));
            // AppImage updates cannot be cancelled.
            if !matches!(item.target, Target::AppImage { .. }) {
                let button = cancel_button(&item.target, sender);
                button.set_sensitive(status.cancellable);
                row.add_suffix(&button);
                cancel = Some(button);
            }
        } else if waiting {
            row.add_suffix(&cancel_button(&item.target, sender));
        } else {
            let button = gtk::Button::with_label(gettext("Update"));
            button.set_valign(gtk::Align::Center);
            let output = sender.output_sender().clone();
            let target = item.target.clone();
            button.connect_clicked(move |_| output.emit(Output::Update(target.clone())));
            row.add_suffix(&button);
        }
        let row = Row {
            target: item.target.clone(),
            row,
            progress,
            cancel,
        };
        (row, pending)
    }
}

/// Round button that cancels the update of `target`.
fn cancel_button(target: &Target, sender: &ComponentSender<UpdatesPage>) -> gtk::Button {
    let button = gtk::Button::from_icon_name("window-close-symbolic");
    button.set_valign(gtk::Align::Center);
    button.set_tooltip_text(Some(gettext("Cancel")));
    button.add_css_class("flat");
    button.add_css_class("circular");
    let output = sender.output_sender().clone();
    let target = target.clone();
    button.connect_clicked(move |_| output.emit(Output::Cancel(target.clone())));
    button
}

/// Shows `fraction` on the bar, or the spinner when it is unknown.
fn show_fraction(bar: &gtk::ProgressBar, spinner: &gtk::Spinner, fraction: Option<f32>) {
    if let Some(fraction) = fraction {
        bar.set_fraction(f64::from(fraction.clamp(0.0, 1.0)));
    }
    bar.set_visible(fraction.is_some());
    spinner.set_visible(fraction.is_none());
}

#[relm4::component(pub)]
impl Component for UpdatesPage {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        #[name = "stack"]
        gtk::Stack {
            set_transition_type: gtk::StackTransitionType::Crossfade,

            add_named[Some("loading")] = &adw::StatusPage {
                set_title: gettext("Checking for updates…"),
                #[wrap(Some)]
                set_child = &gtk::Spinner {
                    set_spinning: true,
                    set_width_request: 48,
                    set_height_request: 48,
                },
            },

            add_named[Some("empty")] = &adw::StatusPage {
                #[watch]
                set_icon_name: Some(if model.failures.is_empty() {"object-select-symbolic"} else {"dialog-warning-symbolic"}),
                #[watch]
                set_title: if model.checking {gettext("Checking for updates…")} else if !model.failures.is_empty() {gettext("Update Check Incomplete")} else if model.restart {gettext("Restart Required")} else {gettext("Everything Is Up to Date")},
                #[watch]
                set_description: Some(&if model.failures.is_empty() && !model.restart {present::up_to_date_description(model.checking).to_owned()} else {model.notice()}),
                #[wrap(Some)]
                set_child = &gtk::Button {
                    #[watch]
                    set_label: if model.checking { gettext("Checking…") } else { gettext("Check Again") },
                    set_halign: gtk::Align::Center,
                    add_css_class: "pill",
                    #[watch]
                    set_sensitive: !model.busy,
                    connect_clicked[sender] => move |_| {
                        let _ = sender.output(Output::CheckAgain);
                    },
                },
            },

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
                        set_spacing: 18,
                        set_valign: gtk::Align::Start,

                        gtk::Box {
                            set_spacing: 6,

                            gtk::Label {
                                set_hexpand: true,
                                set_xalign: 0.0,
                                add_css_class: "title-2",
                                #[watch]
                                set_label: &present::updates_heading(model.count()),
                            },
                            gtk::Spinner {
                                set_spinning: true,
                                set_tooltip_text: Some(gettext("Checking for updates…")),
                                set_valign: gtk::Align::Center,
                                set_margin_start: 8,
                                set_margin_end: 8,
                                #[watch]
                                set_visible: model.checking,
                            },
                            gtk::Button {
                                set_icon_name: "view-refresh-symbolic",
                                set_tooltip_text: Some(gettext("Check Again")),
                                set_valign: gtk::Align::Center,
                                add_css_class: "flat",
                                #[watch]
                                set_visible: !model.checking,
                                #[watch]
                                set_sensitive: !model.busy,
                                connect_clicked[sender] => move |_| {
                                    let _ = sender.output(Output::CheckAgain);
                                },
                            },
                            gtk::Button {
                                set_label: gettext("Update All"),
                                set_valign: gtk::Align::Center,
                                add_css_class: "suggested-action",
                                connect_clicked[sender] => move |_| {
                                    let _ = sender.output(Output::UpdateAll);
                                },
                            },
                        },

                        gtk::Label {
                            set_wrap: true,
                            set_xalign: 0.0,
                            add_css_class: "warning",
                            #[watch]
                            set_visible: model.restart || !model.failures.is_empty(),
                            #[watch]
                            set_label: &model.notice(),
                        },
                        #[name = "sections"]
                        gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,
                            set_spacing: 12,
                        },
                    },
                },
            },
        }
    }

    fn init((): (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = UpdatesPage {
            store: None,
            system: Vec::new(),
            appimages: Vec::new(),
            busy: false,
            checking: false,
            status: None,
            waiting: Vec::new(),
            icon_pendings: Vec::new(),
            rows: Vec::new(),
            restart: false,
            failures: BTreeSet::new(),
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
            Input::ClearFailures => self.failures.clear(),
            Input::Failure(name, failed) => {
                if failed {
                    self.failures.insert(name);
                } else {
                    self.failures.remove(name);
                }
                self.update_view(widgets, sender);
                return;
            }
            Input::SetStore(items) => self.store = items,
            Input::SetSystem(items) => {
                self.system = items;
                self.restart = atlas_core::backends::restart_required();
            }
            Input::SetAppImages(items) => self.appimages = items,
            Input::Busy(busy) if busy == self.busy => return,
            Input::Busy(busy) => {
                // Only "Check Again" depends on it; the rows stay.
                self.busy = busy;
                self.update_view(widgets, sender);
                return;
            }
            Input::Checking(checking) if checking == self.checking => return,
            Input::Checking(checking) => {
                self.checking = checking;
                self.update_view(widgets, sender);
                return;
            }
            Input::Status(status) if status == self.status => return,
            Input::Status(Some(status)) if self.update_in_place(&status) => {
                self.status = Some(status);
                return;
            }
            Input::Status(status) => self.status = status,
            Input::Waiting(waiting) if waiting == self.waiting => return,
            Input::Waiting(waiting) => self.waiting = waiting,
        }
        self.rebuild(widgets, &sender);
        self.update_view(widgets, sender);
    }
}

/// Show all architectures and the exact versions in the APT transaction.
pub fn show_packages(
    parent: &impl IsA<gtk::Widget>,
    packages: &[atlas_core::model::PackageChange],
) {
    if packages.is_empty() {
        return;
    }
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .margin_start(16)
        .margin_end(16)
        .margin_top(12)
        .margin_bottom(16)
        .valign(gtk::Align::Start)
        .build();
    for package in packages {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(&package.name)
            .subtitle(present::update_versions(
                package.installed.as_deref(),
                Some(&package.available),
            ))
            .build();
        let badge = gtk::Label::new(Some(&package.arch));
        badge.add_css_class("format-badge");
        badge.set_valign(gtk::Align::Center);
        row.add_suffix(&badge);
        list.append(&row);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list)
        .build();
    let view = adw::ToolbarView::builder().content(&scroll).build();
    view.add_top_bar(&adw::HeaderBar::new());
    let dialog = adw::Dialog::builder()
        .title(gettext("System Updates"))
        .content_width(520)
        .content_height(86 + 56 * packages.len().min(9) as i32)
        .child(&view)
        .build();
    dialog.present(Some(parent));
}
