//! App detail page with a format selector.

use atlas_core::i18n::{gettext, tr};
use std::path::PathBuf;
use std::time::Duration;

use atlas_core::backends::Progress;
use atlas_core::model::{Package, PackageFormat};
use atlas_core::operation::Operation;
use atlas_core::permissions::Permissions;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, glib, pango};
use relm4::prelude::*;

use crate::gallery::Gallery;
use crate::icon;
use crate::present::{self, DetailData};

/// Mark of verified publishers. Bundled: Adwaita has no `emblem-ok-symbolic`.
const VERIFIED_ICON: &str = "io.github.grosseisberg.Atlas.verified-symbolic";

/// Tag of the page in the navigation view.
pub const TAG: &str = "detail";
/// Displayed icon size in logical pixels.
const ICON_SIZE: i32 = 128;
/// Interval of the progress bar animation when the completion is unknown.
const PULSE_INTERVAL: Duration = Duration::from_millis(120);
/// How long the open button says "Opening…" after starting an app.
const OPENING_FEEDBACK: Duration = Duration::from_secs(3);

/// The operation currently running anywhere in the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub format: PackageFormat,
    pub id: String,
    pub operation: Operation,
}

pub struct DetailPage {
    data: Option<DetailData>,
    selected: Option<PackageFormat>,
    /// Buttons of the format selector, for the shown app.
    format_buttons: Vec<(PackageFormat, gtk::ToggleButton)>,
    icon_pending: icon::Pending,
    /// Rows added to the information group for the current package.
    fact_rows: Vec<adw::ActionRow>,
    gallery: Gallery,
    running: Option<Running>,
    /// Operations waiting for their turn, next first (ADR-035).
    queued: Vec<Running>,
    /// The shown data comes from the cache and may be outdated; requested
    /// actions wait for the fresh catalog.
    stale: bool,
    /// Latest progress report of the running operation.
    progress: Option<Progress>,
    /// Progress bar animation while the completion is unknown.
    pulse: Option<glib::SourceId>,
    /// Desktop entry that starts the installed package it was found for.
    launcher: Option<Launcher>,
    /// Permissions of the selected package, once asked for.
    permissions: Option<FoundPermissions>,
    /// Rows of the permissions group for the current package.
    permission_rows: Vec<gtk::Widget>,
}

/// Which package's permissions are meant: installed and store copies differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionsKey {
    pub format: PackageFormat,
    pub id: String,
    pub installed: bool,
}

/// Permissions read for a package; `result` is `None` while the lookup runs
/// or when it failed.
#[derive(Debug, Clone)]
pub struct FoundPermissions {
    pub key: PermissionsKey,
    pub result: Option<Permissions>,
    pub done: bool,
}

/// Desktop entry found for an installed package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launcher {
    pub format: PackageFormat,
    pub id: String,
    /// `None`: the package starts nothing from the app menu.
    pub path: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Input {
    /// Show an app, selecting `format` if offered, else its default format
    /// ([`DetailData::default_format`]). The format comes with the app: a
    /// separate `Select` right after would race the format switcher's own
    /// notifications and bounce forever.
    Show {
        data: Box<DetailData>,
        format: Option<PackageFormat>,
    },
    /// Replace the shown app's data, keeping the selected format if offered.
    Refresh(Box<DetailData>),
    /// Screenshot aid: select one of the offered formats.
    #[cfg(feature = "dev-screenshot")]
    Select(PackageFormat),
    /// The format switcher changed. Its state is read when the message is
    /// handled, not when it was sent: switcher notifications caused by
    /// rebuilding it arrive late and must not undo a newer selection.
    Toggled,
    /// An action button was clicked.
    Request(Operation),
    /// Install the package of `format` (the newer one offered in the
    /// outdated-version dialog), selecting it first.
    InstallFormat(PackageFormat),
    /// The running operation changed (`None` when it finished).
    Running(Option<Running>),
    /// The waiting operations changed.
    Queued(Vec<Running>),
    /// The cancel button next to the progress was clicked.
    CancelClicked,
    /// The desktop entry lookup asked for by [`Output::FindLauncher`] finished.
    Launcher(Launcher),
    /// The permission lookup asked for by [`Output::FindPermissions`]
    /// finished (`None`: it failed).
    Permissions(PermissionsKey, Option<Permissions>),
    /// The publisher name was clicked.
    PublisherClicked,
    /// The open button was clicked.
    OpenClicked,
    /// The open button's "Opening…" time is over.
    Opened,
    /// Whether the data is from the cache and still being refreshed.
    Stale(bool),
    /// Progress of the running operation.
    Progress(Progress),
    /// Screenshot aid: show the progress area at this fraction without
    /// running anything.
    #[cfg(feature = "dev-screenshot")]
    FakeProgress(f32),
}

#[derive(Debug)]
pub enum Output {
    /// Run `operation` on a package of the app `name`.
    Run { name: String, running: Running },
    /// Cancel the running or waiting operation on this package.
    Cancel(Running),
    /// Look for the desktop entry that starts this installed package.
    FindLauncher { format: PackageFormat, id: String },
    /// Read the sandbox state and permissions of this package.
    FindPermissions(PermissionsKey),
    /// Show every app of this publisher (name as shown, comparison key).
    ShowPublisher { name: String, key: String },
}

impl DetailPage {
    fn package(&self) -> Option<&Package> {
        self.data.as_ref()?.package(self.selected?)
    }

    fn name(&self) -> &str {
        self.data.as_ref().map_or("", |d| d.name.as_str())
    }

    fn developer(&self) -> &str {
        self.package()
            .and_then(|p| p.developer.as_deref())
            .unwrap_or("")
    }

    /// Publisher key of the selected package, if it has a publisher page.
    fn publisher_key(&self) -> Option<String> {
        self.package().and_then(atlas_core::publisher::of)
    }

    fn verified(&self) -> bool {
        self.package().is_some_and(|p| p.verified)
    }

    fn state_text(&self) -> String {
        self.package()
            .map(|p| present::state_text(&p.state))
            .unwrap_or_default()
    }

    fn summary(&self) -> &str {
        self.package()
            .map(|p| p.summary.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| self.data.as_ref().map(|d| d.name.as_str()))
            .unwrap_or("")
    }

    /// Description, unless it only repeats the summary.
    fn description(&self) -> &str {
        self.package()
            .map(|p| p.description.trim_end())
            .filter(|d| d.trim_start() != self.summary().trim())
            .unwrap_or("")
    }

    /// Action buttons stay enabled: a request made while another operation
    /// runs, or while the installed state is checked, waits in the queue.
    fn set_action_state(&self, button: &impl IsA<gtk::Widget>) {
        button.set_sensitive(true);
        button.set_tooltip_text(
            self.stale
                .then_some(gettext("Starts once the installed apps are checked")),
        );
    }

    /// Updates the existing action buttons; not rebuilt, because removing the
    /// focused (clicked) button upsets GTK.
    fn sync_actions(&self, widgets: &DetailPageWidgets) {
        let mut child = widgets.actions.first_child();
        while let Some(button) = child {
            self.set_action_state(&button);
            child = button.next_sibling();
        }
    }

    /// Whether the selected package is an installed system one, without a
    /// Remove button.
    fn is_system_app(&self) -> bool {
        self.package()
            .is_some_and(|p| p.system && p.state.is_installed())
    }

    /// Desktop entry of the selected package, if it is installed and has one.
    fn launcher_here(&self) -> Option<&PathBuf> {
        let package = self.package().filter(|p| p.state.is_installed())?;
        self.launcher
            .as_ref()
            .filter(|l| l.format == package.format && l.id == package.id)?
            .path
            .as_ref()
    }

    /// Asks for the desktop entry of the selected package once it is
    /// installed, unless it was looked up already.
    fn find_launcher(&self, sender: &ComponentSender<Self>) {
        let Some(package) = self.package().filter(|p| p.state.is_installed()) else {
            return;
        };
        let looked_up = self
            .launcher
            .as_ref()
            .is_some_and(|l| l.format == package.format && l.id == package.id);
        if !looked_up {
            let _ = sender.output(Output::FindLauncher {
                format: package.format,
                id: package.id.clone(),
            });
        }
    }

    /// Asks for the permissions of the selected package unless they are
    /// known or being read already.
    fn find_permissions(&mut self, sender: &ComponentSender<Self>) {
        let Some(package) = self.package() else {
            return;
        };
        let key = PermissionsKey {
            format: package.format,
            id: package.id.clone(),
            installed: package.state.is_installed(),
        };
        if self.permissions.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        self.permissions = Some(FoundPermissions {
            key: key.clone(),
            result: None,
            done: false,
        });
        let _ = sender.output(Output::FindPermissions(key));
    }

    /// Fills the permissions group: a spinner while reading, the rows when
    /// known, hidden when the lookup failed.
    fn sync_permissions(&mut self, widgets: &DetailPageWidgets) {
        for row in self.permission_rows.drain(..) {
            widgets.permissions.remove(&row);
        }
        let rows = match &self.permissions {
            Some(FoundPermissions {
                result: Some(found),
                ..
            }) => crate::permissions::rows(found),
            Some(FoundPermissions { done: false, .. }) => {
                vec![crate::permissions::loading_row()]
            }
            _ => Vec::new(),
        };
        for row in &rows {
            widgets.permissions.add(row);
        }
        widgets.permissions.set_visible(!rows.is_empty());
        self.permission_rows = rows;
    }

    /// Shows the open button when the selected package can be started;
    /// suggested unless an update is the action to take.
    fn sync_open(&self, widgets: &DetailPageWidgets) {
        widgets.open.set_visible(self.launcher_here().is_some());
        let update = self
            .package()
            .is_some_and(|p| Operation::for_package(p).contains(&Operation::Update));
        if update {
            widgets.open.remove_css_class("suggested-action");
        } else {
            widgets.open.add_css_class("suggested-action");
        }
    }

    /// Whether the running operation belongs to the selected package.
    fn running_here(&self) -> Option<&Running> {
        let package = self.package()?;
        self.running
            .as_ref()
            .filter(|r| r.format == package.format && r.id == package.id)
    }

    /// The selected package's waiting operation and its place in line
    /// (1 = next).
    fn queued_here(&self) -> Option<(&Running, usize)> {
        let package = self.package()?;
        self.queued
            .iter()
            .enumerate()
            .find(|(_, r)| r.format == package.format && r.id == package.id)
            .map(|(i, r)| (r, i + 1))
    }

    /// Shows the progress area instead of the action buttons while the
    /// selected package has an operation running or waiting.
    fn sync_progress(&mut self, widgets: &DetailPageWidgets) {
        let operation = self.running_here().map(|r| r.operation);
        let queued = self
            .queued_here()
            .map(|(r, position)| (r.operation, position));
        let busy = operation.is_some() || queued.is_some();
        widgets.buttons.set_visible(!busy);
        widgets.progress_box.set_visible(busy);
        widgets.progress_bar.set_visible(operation.is_some());
        let fraction = self.progress.as_ref().and_then(|p| p.fraction);
        let Some(operation) = operation else {
            self.stop_pulse();
            if let Some((operation, position)) = queued {
                widgets
                    .progress_label
                    .set_label(&present::queued_text(operation, position));
                widgets.cancel.set_sensitive(true);
                widgets.cancel.set_tooltip_text(Some(gettext("Cancel")));
            }
            return;
        };
        let format = self.package().map(|p| p.format);
        let cancellable = format.is_some_and(|f| present::can_cancel(f, self.progress.as_ref()));
        widgets.cancel.set_sensitive(cancellable);
        widgets.cancel.set_tooltip_text(Some(if cancellable {
            gettext("Cancel")
        } else {
            gettext("Can’t be cancelled at this stage")
        }));
        widgets
            .progress_label
            .set_label(&present::progress_text(operation, self.progress.as_ref()));
        match fraction {
            Some(f) => {
                self.stop_pulse();
                widgets
                    .progress_bar
                    .set_fraction(f64::from(f.clamp(0.0, 1.0)));
            }
            None if self.pulse.is_none() => {
                let bar = widgets.progress_bar.clone();
                self.pulse = Some(glib::timeout_add_local(PULSE_INTERVAL, move || {
                    bar.pulse();
                    glib::ControlFlow::Continue
                }));
            }
            None => {}
        }
    }

    fn stop_pulse(&mut self) {
        if let Some(source) = self.pulse.take() {
            source.remove();
        }
    }

    /// Asks the app to run `operation` on the selected package; removing
    /// asks for confirmation first.
    fn request(
        &self,
        operation: Operation,
        sender: &ComponentSender<Self>,
        root: &adw::NavigationPage,
    ) {
        let Some(package) = self.package() else {
            return;
        };
        let output = Output::Run {
            name: self.name().to_owned(),
            running: Running {
                format: package.format,
                id: package.id.clone(),
                operation,
            },
        };
        if operation == Operation::Install
            && let Some(newer) = self
                .data
                .as_ref()
                .and_then(|d| d.newer_alternative(package.format))
        {
            confirm_outdated_install(package, newer, output, sender, root);
            return;
        }
        if operation != Operation::Remove {
            let _ = sender.output(output);
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some(&tr!("Remove {0}?", self.name())),
            Some(&tr!(
                "The {0} package will be uninstalled.",
                package.format.display_name()
            )),
        );
        dialog.add_responses(&[("cancel", gettext("Cancel")), ("remove", gettext("Remove"))]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let sender = sender.clone();
        let output = std::cell::Cell::new(Some(output));
        dialog.connect_response(Some("remove"), move |_, _| {
            if let Some(output) = output.take() {
                let _ = sender.output(output);
            }
        });
        if package.format.is_native() {
            check_removal_impact(&dialog, package.format, package.id.clone());
        }
        dialog.present(Some(root));
    }

    /// Hint shown when another format offers a newer version than the
    /// selected, not yet installed package.
    fn newer_hint(&self) -> Option<String> {
        let package = self.package()?;
        if package.state.is_installed() {
            return None;
        }
        let newer = self.data.as_ref()?.newer_alternative(package.format)?;
        Some(present::newer_version_hint(package, newer))
    }

    /// Rebuilds the format selector for a newly shown app.
    fn rebuild_formats(&mut self, widgets: &DetailPageWidgets, sender: &ComponentSender<Self>) {
        let group = &widgets.formats;
        for (_, button) in self.format_buttons.drain(..) {
            group.remove(&button);
        }
        let Some(data) = &self.data else {
            return;
        };
        for format in data.formats() {
            let button = gtk::ToggleButton::with_label(format.display_name());
            if let Some((_, first)) = self.format_buttons.first() {
                button.set_group(Some(first));
            }
            button.set_active(self.selected == Some(format));
            let input = sender.input_sender().clone();
            button.connect_toggled(move |button| {
                if button.is_active() {
                    input.emit(Input::Toggled);
                }
            });
            group.append(&button);
            self.format_buttons.push((format, button));
        }
        let count = data.packages.len();
        group.set_visible(count > 1);
        widgets.single_format.set_visible(count == 1);
        if let Some(format) = data.default_format() {
            widgets.single_format.set_label(format.display_name());
        }
    }

    /// Selects `format` if offered and not selected already.
    fn select(
        &mut self,
        format: PackageFormat,
        widgets: &DetailPageWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let offered = self
            .data
            .as_ref()
            .is_some_and(|d| d.package(format).is_some());
        if !offered || self.selected == Some(format) {
            return;
        }
        self.selected = Some(format);
        if let Some((_, button)) = self.format_buttons.iter().find(|(f, _)| *f == format) {
            button.set_active(true);
        }
        self.rebuild_package(widgets, sender);
        self.sync_progress(widgets);
    }

    /// Rebuilds the parts that depend on the selected package.
    fn rebuild_package(&mut self, widgets: &DetailPageWidgets, sender: &ComponentSender<Self>) {
        while let Some(child) = widgets.actions.first_child() {
            widgets.actions.remove(&child);
        }
        for row in self.fact_rows.drain(..) {
            widgets.facts.remove(&row);
        }
        if let Some(data) = &self.data {
            self.gallery.show(data.screenshots(self.selected));
        }
        let description = self.description();
        widgets.description.set_visible(!description.is_empty());
        widgets
            .description
            .set_markup(&crate::description::markup(description));

        self.find_permissions(sender);
        self.sync_permissions(widgets);
        let Some(package) = self.package() else {
            widgets.facts.set_visible(false);
            self.sync_open(widgets);
            return;
        };
        self.find_launcher(sender);
        self.sync_open(widgets);

        for operation in Operation::for_package(package) {
            let button = gtk::Button::with_label(present::operation_label(operation));
            button.add_css_class("pill");
            if present::is_suggested(operation) {
                button.add_css_class("suggested-action");
            }
            self.set_action_state(&button);
            let input = sender.input_sender().clone();
            button.connect_clicked(move |_| input.emit(Input::Request(operation)));
            widgets.actions.append(&button);
        }

        let mut rows = Vec::new();
        for fact in present::facts(package) {
            let row = adw::ActionRow::builder()
                .title(fact.label)
                .use_markup(false)
                .subtitle(&fact.value)
                .subtitle_selectable(true)
                .build();
            row.add_css_class("property");
            rows.push(row);
        }
        if let Some(url) = present::web_link(package) {
            let row = adw::ActionRow::builder()
                .title(gettext("Homepage"))
                .use_markup(false)
                .subtitle(url)
                .activatable(true)
                .tooltip_text(gettext("Open in browser"))
                .build();
            row.add_css_class("property");
            row.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
            let url = url.to_owned();
            row.connect_activated(move |row| {
                let window = row.root().and_downcast::<gtk::Window>();
                gtk::UriLauncher::new(&url).launch(
                    window.as_ref(),
                    gtk::gio::Cancellable::NONE,
                    |result| {
                        if let Err(e) = result {
                            eprintln!("atlas: could not open link: {e}");
                        }
                    },
                );
            });
            rows.push(row);
        }
        for row in &rows {
            widgets.facts.add(row);
        }
        widgets.facts.set_visible(!rows.is_empty());
        self.fact_rows = rows;
    }
}

#[relm4::component(pub)]
impl Component for DetailPage {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        adw::NavigationPage {
            set_tag: Some(TAG),
            #[watch]
            set_title: model.name(),

            #[wrap(Some)]
            set_child = &adw::ToolbarView {
                add_top_bar = &adw::HeaderBar {},

                #[wrap(Some)]
                #[name = "scroller"]
                set_content = &gtk::ScrolledWindow {
                    set_hscrollbar_policy: gtk::PolicyType::Never,

                    #[wrap(Some)]
                    set_child = &adw::Clamp {
                        set_maximum_size: 720,

                        #[wrap(Some)]
                        set_child = &gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,
                            set_spacing: 24,
                            set_margin_all: 24,

                            gtk::Box {
                                set_spacing: 24,

                                #[name = "icon"]
                                gtk::Image {
                                    set_pixel_size: ICON_SIZE,
                                    add_css_class: "icon-dropshadow",
                                },

                                gtk::Box {
                                    set_orientation: gtk::Orientation::Vertical,
                                    set_spacing: 6,
                                    set_valign: gtk::Align::Center,
                                    set_hexpand: true,

                                    gtk::Label {
                                        add_css_class: "title-1",
                                        set_xalign: 0.0,
                                        set_wrap: true,
                                        set_wrap_mode: pango::WrapMode::WordChar,
                                        #[watch]
                                        set_label: model.name(),
                                    },

                                    gtk::Box {
                                        set_spacing: 6,
                                        #[watch]
                                        set_visible: !model.developer().is_empty(),

                                        gtk::Button {
                                            add_css_class: "flat",
                                            add_css_class: "publisher",
                                            set_tooltip_text: Some(gettext("More apps from this publisher")),
                                            #[watch]
                                            set_visible: model.publisher_key().is_some(),
                                            connect_clicked => Input::PublisherClicked,

                                            #[wrap(Some)]
                                            set_child = &gtk::Box {
                                                set_spacing: 4,

                                                gtk::Label {
                                                    add_css_class: "dim-label",
                                                    set_xalign: 0.0,
                                                    set_ellipsize: pango::EllipsizeMode::End,
                                                    #[watch]
                                                    set_label: model.developer(),
                                                },
                                                gtk::Image {
                                                    set_icon_name: Some("go-next-symbolic"),
                                                    set_pixel_size: 12,
                                                    add_css_class: "dim-label",
                                                },
                                            },
                                        },
                                        gtk::Label {
                                            add_css_class: "dim-label",
                                            set_xalign: 0.0,
                                            set_ellipsize: pango::EllipsizeMode::End,
                                            #[watch]
                                            set_visible: model.publisher_key().is_none(),
                                            #[watch]
                                            set_label: model.developer(),
                                        },
                                        gtk::Image {
                                            set_icon_name: Some(VERIFIED_ICON),
                                            set_tooltip_text: Some(gettext("Verified publisher")),
                                            add_css_class: "accent",
                                            #[watch]
                                            set_visible: model.verified(),
                                        },
                                    },

                                    gtk::Label {
                                        add_css_class: "caption",
                                        add_css_class: "dim-label",
                                        set_xalign: 0.0,
                                        #[watch]
                                        set_label: &model.state_text(),
                                    },
                                },
                            },

                            gtk::Box {
                                set_spacing: 12,

                                #[name = "formats"]
                                gtk::Box {
                                    add_css_class: "linked",
                                    set_valign: gtk::Align::Center,
                                    set_tooltip_text: Some(gettext("Package format")),
                                },

                                #[name = "single_format"]
                                gtk::Label {
                                    add_css_class: "format-badge",
                                    add_css_class: "preferred",
                                    set_valign: gtk::Align::Center,
                                },

                                gtk::Box {
                                    set_hexpand: true,
                                },

                                #[name = "buttons"]
                                gtk::Box {
                                    set_spacing: 6,
                                    set_valign: gtk::Align::Center,

                                    #[name = "open"]
                                    gtk::Button {
                                        set_label: gettext("Open"),
                                        add_css_class: "pill",
                                        set_visible: false,
                                        connect_clicked => Input::OpenClicked,
                                    },

                                    #[name = "actions"]
                                    gtk::Box {
                                        set_spacing: 6,
                                    },

                                    // In the place of Remove (ADR-056).
                                    gtk::MenuButton {
                                        set_icon_name: "dialog-information-symbolic",
                                        set_tooltip_text: Some(gettext("Why it cannot be removed")),
                                        set_valign: gtk::Align::Center,
                                        add_css_class: "flat",
                                        add_css_class: "circular",
                                        #[watch]
                                        set_visible: model.is_system_app(),

                                        #[wrap(Some)]
                                        set_popover = &gtk::Popover {
                                            #[wrap(Some)]
                                            set_child = &gtk::Label {
                                                set_margin_all: 12,
                                                set_wrap: true,
                                                set_max_width_chars: 36,
                                                set_label: &gettext("This is a system app, so it cannot be removed."),
                                            },
                                        },
                                    },
                                },

                                #[name = "progress_box"]
                                gtk::Box {
                                    set_spacing: 6,
                                    set_valign: gtk::Align::Center,
                                    set_visible: false,

                                    gtk::Box {
                                        set_orientation: gtk::Orientation::Vertical,
                                        set_spacing: 6,
                                        set_valign: gtk::Align::Center,

                                        #[name = "progress_label"]
                                        gtk::Label {
                                            add_css_class: "caption",
                                            add_css_class: "numeric",
                                            set_xalign: 1.0,
                                        },

                                        #[name = "progress_bar"]
                                        gtk::ProgressBar {
                                            set_width_request: 200,
                                            set_pulse_step: 0.1,
                                        },
                                    },

                                    #[name = "cancel"]
                                    gtk::Button {
                                        set_icon_name: "window-close-symbolic",
                                        set_tooltip_text: Some(gettext("Cancel")),
                                        set_valign: gtk::Align::Center,
                                        add_css_class: "flat",
                                        add_css_class: "circular",
                                        connect_clicked => Input::CancelClicked,
                                    },
                                },
                            },

                            gtk::Box {
                                set_spacing: 6,
                                #[watch]
                                set_visible: model.newer_hint().is_some(),

                                gtk::Image {
                                    set_icon_name: Some("dialog-information-symbolic"),
                                    add_css_class: "warning",
                                },
                                gtk::Label {
                                    add_css_class: "caption",
                                    add_css_class: "warning",
                                    set_xalign: 0.0,
                                    set_wrap: true,
                                    #[watch]
                                    set_label: &model.newer_hint().unwrap_or_default(),
                                },
                            },

                            #[local_ref]
                            gallery_widget -> gtk::Box {},

                            gtk::Label {
                                add_css_class: "title-4",
                                set_xalign: 0.0,
                                set_wrap: true,
                                set_wrap_mode: pango::WrapMode::WordChar,
                                #[watch]
                                set_label: model.summary(),
                            },

                            #[name = "description"]
                            gtk::Label {
                                add_css_class: "body",
                                set_xalign: 0.0,
                                set_wrap: true,
                                set_wrap_mode: pango::WrapMode::WordChar,
                                set_selectable: true,
                                set_visible: false,
                            },

                            #[name = "facts"]
                            adw::PreferencesGroup {
                                set_title: gettext("Details"),
                            },

                            #[name = "permissions"]
                            adw::PreferencesGroup {
                                set_title: gettext("Permissions"),
                                set_visible: false,
                            },
                        },
                    },
                },
            },
        }
    }

    fn init(_: (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = DetailPage {
            data: None,
            selected: None,
            format_buttons: Vec::new(),
            icon_pending: icon::Pending::default(),
            fact_rows: Vec::new(),
            gallery: Gallery::new(),
            running: None,
            queued: Vec::new(),
            stale: false,
            progress: None,
            pulse: None,
            launcher: None,
            permissions: None,
            permission_rows: Vec::new(),
        };
        let gallery_widget = model.gallery.widget().clone();
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match message {
            Input::Show { data, format } => {
                self.selected = format
                    .filter(|f| data.package(*f).is_some())
                    .or_else(|| data.default_format());
                icon::show(
                    &widgets.icon,
                    &self.icon_pending,
                    data.icon.as_ref(),
                    ICON_SIZE,
                );
                self.data = Some(*data);
                self.rebuild_formats(widgets, &sender);
                self.rebuild_package(widgets, &sender);
                self.sync_progress(widgets);
                widgets.scroller.vadjustment().set_value(0.0);
            }
            Input::Refresh(data) => {
                let keep = self.selected.filter(|f| data.package(*f).is_some());
                self.selected = keep.or_else(|| data.default_format());
                self.data = Some(*data);
                self.rebuild_formats(widgets, &sender);
                self.rebuild_package(widgets, &sender);
                self.sync_progress(widgets);
            }
            Input::Toggled => {
                let active = self.format_buttons.iter().find(|(_, b)| b.is_active());
                if let Some(format) = active.map(|(format, _)| *format) {
                    self.select(format, widgets, &sender);
                }
            }
            #[cfg(feature = "dev-screenshot")]
            Input::Select(format) => self.select(format, widgets, &sender),
            Input::Request(operation) => self.request(operation, &sender, root),
            Input::InstallFormat(format) => {
                self.select(format, widgets, &sender);
                if self.selected == Some(format)
                    && let Some(package) = self.package()
                {
                    let _ = sender.output(Output::Run {
                        name: self.name().to_owned(),
                        running: Running {
                            format,
                            id: package.id.clone(),
                            operation: Operation::Install,
                        },
                    });
                }
            }
            Input::Running(running) => {
                if running.is_none() {
                    // What an operation changed may change what starts the app.
                    self.launcher = None;
                    self.sync_open(widgets);
                    self.find_launcher(&sender);
                }
                self.running = running;
                self.progress = None;
                self.sync_actions(widgets);
                self.sync_progress(widgets);
            }
            Input::Launcher(launcher) => {
                self.launcher = Some(launcher);
                self.sync_open(widgets);
            }
            Input::Permissions(key, result) => {
                if let Some(found) = self.permissions.as_mut().filter(|p| p.key == key) {
                    found.result = result;
                    found.done = true;
                    self.sync_permissions(widgets);
                }
            }
            Input::PublisherClicked => {
                if let Some(key) = self.publisher_key() {
                    let _ = sender.output(Output::ShowPublisher {
                        name: self.developer().to_owned(),
                        key,
                    });
                }
            }
            Input::OpenClicked => {
                if let Some(path) = self.launcher_here()
                    && crate::launch::desktop_entry(path)
                {
                    // Apps take a moment to show a window; say it started.
                    widgets.open.set_label(gettext("Opening…"));
                    widgets.open.set_sensitive(false);
                    let input = sender.input_sender().clone();
                    glib::timeout_add_local_once(OPENING_FEEDBACK, move || {
                        input.emit(Input::Opened);
                    });
                }
            }
            Input::Opened => {
                widgets.open.set_label(gettext("Open"));
                widgets.open.set_sensitive(true);
            }
            Input::CancelClicked => {
                let target = self
                    .running_here()
                    .or_else(|| self.queued_here().map(|(r, _)| r))
                    .cloned();
                if let Some(running) = target {
                    let _ = sender.output(Output::Cancel(running));
                }
            }
            Input::Queued(queued) if queued == self.queued => {}
            Input::Queued(queued) => {
                self.queued = queued;
                self.sync_progress(widgets);
            }
            Input::Stale(stale) => {
                self.stale = stale;
                self.sync_actions(widgets);
            }
            Input::Progress(progress) => {
                self.progress = Some(progress);
                self.sync_progress(widgets);
            }
            #[cfg(feature = "dev-screenshot")]
            Input::FakeProgress(fraction) => {
                if let Some(package) = self.package() {
                    self.running = Some(Running {
                        format: package.format,
                        id: package.id.clone(),
                        operation: Operation::Install,
                    });
                    self.progress = Some(Progress {
                        stage: atlas_core::backends::ProgressStage::Downloading,
                        fraction: Some(fraction),
                        bytes: Some(((fraction * 470e6) as u64, 470_000_000)),
                        message: None,
                    });
                    self.rebuild_package(widgets, &sender);
                    self.sync_progress(widgets);
                }
            }
        }
        self.update_view(widgets, sender);
    }
}

/// Asks before installing `selected` while `newer` offers a newer version:
/// installing the newer format is the default, the outdated one stays
/// possible.
fn confirm_outdated_install(
    selected: &Package,
    newer: &Package,
    output: Output,
    sender: &ComponentSender<DetailPage>,
    root: &adw::NavigationPage,
) {
    let dialog = adw::AlertDialog::new(
        Some(gettext("A newer version is available")),
        Some(&present::newer_version_body(selected, newer)),
    );
    let anyway = tr!("Install {0} Anyway", selected.format.display_name());
    let newer_label = tr!("Install {0}", newer.format.display_name());
    dialog.add_responses(&[
        ("cancel", gettext("Cancel")),
        ("anyway", anyway.as_str()),
        ("newer", newer_label.as_str()),
    ]);
    dialog.set_response_appearance("newer", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("newer"));
    dialog.set_close_response("cancel");
    let output = std::cell::Cell::new(Some(output));
    let newer_format = newer.format;
    let sender = sender.clone();
    dialog.connect_response(None, move |_, response| match response {
        "anyway" => {
            if let Some(output) = output.take() {
                let _ = sender.output(output);
            }
        }
        "newer" => sender.input(Input::InstallFormat(newer_format)),
        _ => {}
    });
    dialog.present(Some(root));
}

/// Lists the other packages a distribution package's removal takes with it in the confirmation
/// dialog; Remove stays disabled until the check has finished.
fn check_removal_impact(dialog: &adw::AlertDialog, format: PackageFormat, id: String) {
    let base = dialog.body();
    dialog.set_body(&tr!(
        "{0}\n\nChecking which other packages are affected…",
        base
    ));
    dialog.set_response_enabled("remove", false);
    let dialog = dialog.downgrade();
    glib::spawn_future_local(async move {
        let result =
            relm4::spawn(async move { atlas_core::backends::removal_impact(format, &id).await })
                .await;
        let Some(dialog) = dialog.upgrade() else {
            return;
        };
        let body = match result {
            Ok(Ok(names)) => present::removal_impact_text(&base, &names),
            Ok(Err(e)) => {
                eprintln!("atlas: checking {format} removal: {e}");
                base.to_string()
            }
            Err(e) => {
                eprintln!("atlas: checking {format} removal: {e}");
                base.to_string()
            }
        };
        dialog.set_body(&body);
        dialog.set_response_enabled("remove", true);
    });
}
