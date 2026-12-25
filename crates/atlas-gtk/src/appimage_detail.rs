//! Detail page of an AppImage: the actions that used to sit on its row in the
//! installed tab, file details, where updates come from and how the app is
//! started (ADR-049).
//!
//! The page only shows what the AppImage section gives it; actions go back to
//! the section, which runs them.

use atlas_core::appimage::desktop::{parse_env, split_args};
use atlas_core::appimage::update::SourceKind;
use atlas_core::appimage::{LaunchOptions, ManagedApp};
use atlas_core::i18n::gettext;
use atlas_core::model::Icon;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, pango};
use relm4::prelude::*;

use crate::icon;
use crate::present;

/// Tag of the page in the navigation view.
pub const TAG: &str = "appimage";

const ICON_SIZE: i32 = 128;

/// Update sources in the order of the "Source" row.
const KINDS: [SourceKind; 3] = [SourceKind::Builtin, SourceKind::GitHub, SourceKind::Address];

fn kind_index(kind: SourceKind) -> u32 {
    KINDS.iter().position(|k| *k == kind).unwrap_or(0) as u32
}

/// What the page shows.
#[derive(Debug, Clone)]
pub struct Data {
    pub app: ManagedApp,
    /// `Some` when an update is available, with the new version if known.
    pub update: Option<Option<String>>,
    /// Status of an operation running on this app.
    pub status: Option<String>,
    /// An operation runs on some AppImage: actions wait.
    pub busy: bool,
}

/// Something the user asked for on the page.
#[derive(Debug, Clone)]
pub enum Action {
    Launch,
    Update,
    ShowInFolder,
    /// Add to the app menu (or take over from another app).
    Integrate,
    /// Remove the menu entry and keep the file.
    Unintegrate,
    /// Ask before deleting the app and its file.
    Delete,
    /// Use this update source, in its stored form (empty: the file's own
    /// update information).
    SetUpdateSource(String),
    /// Use these arguments and environment variables when the app starts.
    SetLaunch(LaunchOptions),
}

/// A launch field the user filled in wrongly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchError {
    Args,
    Env,
}

pub struct AppImageDetailPage {
    data: Option<Data>,
    icon_pending: icon::Pending,
    /// App and source the update fields were last set for; they are left
    /// alone otherwise so a refresh does not undo a choice or typing.
    entry_for: Option<(Option<String>, Option<String>)>,
    /// Source picked in the "Source" row (not saved yet for GitHub and
    /// direct addresses until the field is applied).
    kind: SourceKind,
    /// The text in the source field does not fit the picked kind.
    invalid: bool,
    /// App and launch options the launch fields were last set for.
    launch_for: Option<(Option<String>, LaunchOptions)>,
    launch_error: Option<LaunchError>,
    /// Rows of the environment variables, rebuilt with the options.
    env_rows: Vec<adw::ActionRow>,
    /// Last row of the environment variables: adds one.
    env_add: adw::EntryRow,
}

#[derive(Debug)]
pub enum Input {
    Show(Box<Data>),
    Act(Action),
    /// The user picked a source in the "Source" row (index into [`KINDS`]).
    Kind(u32),
    /// The user applied the source field.
    ApplySource,
    /// The source field changed.
    SourceEdited,
    /// The user applied the arguments field.
    ApplyArgs,
    /// The user applied the "add variable" field.
    AddEnv,
    /// The user removed the variable at this index.
    RemoveEnv(usize),
    /// A launch field changed.
    LaunchEdited,
}

#[derive(Debug)]
pub enum Output {
    Act(Action),
}

impl AppImageDetailPage {
    fn app(&self) -> Option<&ManagedApp> {
        self.data.as_ref().map(|d| &d.app)
    }

    fn name(&self) -> &str {
        self.app().map_or("", |a| a.name.as_str())
    }

    fn subtitle(&self) -> String {
        self.data
            .as_ref()
            .map(|d| {
                let update = d.update.as_ref().map(Option::as_deref);
                present::appimage_subtitle(&d.app, update, d.status.as_deref())
            })
            .unwrap_or_default()
    }

    fn summary(&self) -> &str {
        self.app().map_or("", |a| a.summary.as_str())
    }

    fn integrated(&self) -> bool {
        self.app().is_some_and(|a| a.id.is_some())
    }

    fn busy(&self) -> bool {
        self.data.as_ref().is_some_and(|d| d.busy)
    }

    fn arch_note(&self) -> Option<String> {
        present::arch_note(self.app().and_then(|a| a.arch.as_deref()))
    }

    fn arch(&self) -> Option<String> {
        self.app()
            .and_then(|a| a.arch.as_deref())
            .map(present::arch_name)
    }

    fn launch(&self) -> LaunchOptions {
        self.app().map(|a| a.launch.clone()).unwrap_or_default()
    }

    /// Text under the launch group: an example, or what is wrong.
    fn launch_hint(&self) -> &'static str {
        match self.launch_error {
            None => gettext(
                "Used when the app starts from the app menu or from Atlas. Example arguments: --ozone-platform=wayland",
            ),
            Some(LaunchError::Args) => {
                gettext("A quote is not closed. Put arguments with spaces in quotes.")
            }
            Some(LaunchError::Env) => gettext(
                "Write the variable as NAME=value. Names use letters, digits and _ and do not start with a digit.",
            ),
        }
    }

    /// Saves these launch options.
    fn save_launch(&self, launch: LaunchOptions, sender: &ComponentSender<Self>) {
        let _ = sender.output(Output::Act(Action::SetLaunch(launch)));
    }

    /// Shows the launch options of the app unless they are already shown.
    fn show_launch(&mut self, widgets: &AppImageDetailPageWidgets, sender: &ComponentSender<Self>) {
        let Some(app) = self.app() else {
            return;
        };
        let launch = app.launch.clone();
        let launch_for = Some((app.id.clone(), launch.clone()));
        if self.launch_for == launch_for {
            return;
        }
        widgets.args.set_text(&launch.args);
        self.env_add.set_text("");
        for row in self.env_rows.drain(..) {
            widgets.env.remove(&row);
        }
        widgets.env.remove(&self.env_add);
        for (index, (name, value)) in launch.env.iter().enumerate() {
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(name)
                .subtitle(value)
                .subtitle_selectable(true)
                .build();
            let remove = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text(gettext("Remove"))
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let input = sender.input_sender().clone();
            remove.connect_clicked(move |_| input.emit(Input::RemoveEnv(index)));
            row.add_suffix(&remove);
            widgets.env.add_row(&row);
            self.env_rows.push(row);
        }
        widgets.env.add_row(&self.env_add);
        widgets
            .env
            .set_subtitle(&present::env_count(launch.env.len()));
        self.launch_error = None;
        self.launch_for = launch_for;
    }

    fn builtin_row(&self) -> (String, &'static str) {
        present::builtin_update_row(self.app().and_then(|a| a.builtin_update.as_deref()))
    }

    fn source_title(&self) -> &'static str {
        match self.kind {
            SourceKind::Address => gettext(".zsync Address"),
            _ => gettext("Repository (owner/repo)"),
        }
    }

    /// Text under the update group: how the picked source works, or what is
    /// wrong with the field.
    fn source_hint(&self) -> &'static str {
        match (self.kind, self.invalid) {
            (SourceKind::Builtin, _) => "",
            (SourceKind::GitHub, false) => {
                gettext("The AppImage of the repository’s newest release is downloaded.")
            }
            (SourceKind::GitHub, true) => {
                gettext("Enter the repository as owner/repo or its GitHub address.")
            }
            (SourceKind::Address, false) => gettext(
                "Address of the .zsync file the developer publishes next to the AppImage; only the changed parts are downloaded.",
            ),
            (SourceKind::Address, true) => {
                gettext("Enter the address of a .zsync file, starting with https://.")
            }
        }
    }

    fn rebuild(&mut self, widgets: &AppImageDetailPageWidgets, sender: &ComponentSender<Self>) {
        while let Some(child) = widgets.actions.first_child() {
            widgets.actions.remove(&child);
        }
        let Some(data) = &self.data else {
            return;
        };
        let app = &data.app;
        icon::show(
            &widgets.icon,
            &self.icon_pending,
            app.icon.clone().map(Icon::Local).as_ref(),
            ICON_SIZE,
        );

        let mut buttons: Vec<(&str, Action, Option<&str>)> = Vec::new();
        if app.id.is_some() {
            let has_update = data.update.is_some();
            if has_update {
                buttons.push((gettext("Update"), Action::Update, Some("suggested-action")));
            }
            let open_style = (!has_update).then_some("suggested-action");
            buttons.push((gettext("Open"), Action::Launch, open_style));
            buttons.push((gettext("Remove from App Menu"), Action::Unintegrate, None));
            buttons.push((
                gettext("Delete"),
                Action::Delete,
                Some("destructive-action"),
            ));
        } else if app.external {
            buttons.push((
                gettext("Take Over"),
                Action::Integrate,
                Some("suggested-action"),
            ));
        } else {
            buttons.push((
                gettext("Add to App Menu"),
                Action::Integrate,
                Some("suggested-action"),
            ));
            buttons.push((
                gettext("Delete"),
                Action::Delete,
                Some("destructive-action"),
            ));
        }
        for (label, action, style) in buttons {
            let button = gtk::Button::with_label(label);
            button.add_css_class("pill");
            if let Some(style) = style {
                button.add_css_class(style);
            }
            if app.external && matches!(action, Action::Integrate) {
                button.set_tooltip_text(Some(gettext(
                    "Let Atlas manage it; the menu entry made by the other app is replaced",
                )));
            }
            // Opening works while something else runs.
            button.set_sensitive(!data.busy || matches!(action, Action::Launch));
            let input = sender.input_sender().clone();
            button.connect_clicked(move |_| input.emit(Input::Act(action.clone())));
            widgets.actions.append(&button);
        }

        widgets
            .version
            .set_subtitle(app.version.as_deref().unwrap_or(gettext("Unknown")));
        widgets.size.set_subtitle(&present::format_size(app.size));
        widgets
            .file
            .set_subtitle(&present::home_relative(&app.file));
        let entry_for = Some((app.id.clone(), app.update_source.clone()));
        if self.entry_for != entry_for {
            let (kind, text) = SourceKind::of_stored(app.update_source.as_deref());
            self.kind = kind;
            self.invalid = false;
            widgets.kind.set_selected(kind_index(kind));
            widgets.source.set_text(&text);
            self.entry_for = entry_for;
        }
        widgets.arch.set_subtitle(&self.arch().unwrap_or_default());
        self.show_launch(widgets, sender);
    }

    /// Switches the source; picking the file's own information saves it at
    /// once, the others wait for the field.
    fn pick_kind(
        &mut self,
        kind: SourceKind,
        widgets: &AppImageDetailPageWidgets,
        sender: &ComponentSender<Self>,
    ) {
        if kind == self.kind {
            return;
        }
        self.kind = kind;
        self.invalid = false;
        let Some(stored) = self.app().map(|a| a.update_source.clone()) else {
            return;
        };
        if kind == SourceKind::Builtin {
            if stored.is_some() {
                let _ = sender.output(Output::Act(Action::SetUpdateSource(String::new())));
            }
            return;
        }
        let (stored_kind, text) = SourceKind::of_stored(stored.as_deref());
        widgets
            .source
            .set_text(if stored_kind == kind { &text } else { "" });
        widgets.source.grab_focus();
    }
}

#[relm4::component(pub)]
impl Component for AppImageDetailPage {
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

                                    gtk::Label {
                                        add_css_class: "caption",
                                        add_css_class: "dim-label",
                                        set_xalign: 0.0,
                                        set_wrap: true,
                                        #[watch]
                                        set_label: &model.subtitle(),
                                    },
                                },
                            },

                            gtk::Box {
                                set_spacing: 12,

                                gtk::Label {
                                    set_label: "AppImage",
                                    add_css_class: "format-badge",
                                    add_css_class: "preferred",
                                    set_valign: gtk::Align::Center,
                                },

                                gtk::Box {
                                    set_hexpand: true,
                                },

                                #[name = "actions"]
                                gtk::Box {
                                    set_spacing: 6,
                                    set_valign: gtk::Align::Center,
                                },
                            },

                            gtk::Label {
                                add_css_class: "title-4",
                                set_xalign: 0.0,
                                set_wrap: true,
                                set_wrap_mode: pango::WrapMode::WordChar,
                                #[watch]
                                set_visible: !model.summary().is_empty(),
                                #[watch]
                                set_label: model.summary(),
                            },

                            gtk::Box {
                                set_spacing: 6,
                                #[watch]
                                set_visible: model.arch_note().is_some(),

                                gtk::Image {
                                    set_icon_name: Some("dialog-information-symbolic"),
                                    set_valign: gtk::Align::Start,
                                    add_css_class: "dim-label",
                                },
                                gtk::Label {
                                    add_css_class: "dim-label",
                                    set_xalign: 0.0,
                                    set_wrap: true,
                                    #[watch]
                                    set_label: &model.arch_note().unwrap_or_default(),
                                },
                            },

                            adw::PreferencesGroup {
                                set_title: gettext("Details"),

                                #[name = "version"]
                                add = &adw::ActionRow {
                                    set_title: gettext("Version"),
                                    set_use_markup: false,
                                    set_subtitle_selectable: true,
                                    add_css_class: "property",
                                },
                                #[name = "size"]
                                add = &adw::ActionRow {
                                    set_title: gettext("Size"),
                                    add_css_class: "property",
                                },
                                #[name = "arch"]
                                add = &adw::ActionRow {
                                    set_title: gettext("Architecture"),
                                    add_css_class: "property",
                                    #[watch]
                                    set_visible: model.arch().is_some(),
                                },
                                #[name = "file"]
                                add = &adw::ActionRow {
                                    set_title: gettext("File"),
                                    set_use_markup: false,
                                    set_subtitle_selectable: true,
                                    add_css_class: "property",
                                    add_suffix = &gtk::Button {
                                        set_icon_name: "folder-open-symbolic",
                                        set_tooltip_text: Some(gettext("Show in Folder")),
                                        set_valign: gtk::Align::Center,
                                        add_css_class: "flat",
                                        connect_clicked => Input::Act(Action::ShowInFolder),
                                    },
                                },
                            },

                            gtk::Box {
                                set_orientation: gtk::Orientation::Vertical,
                                set_spacing: 12,
                                #[watch]
                                set_visible: model.integrated(),

                                adw::PreferencesGroup {
                                    set_title: gettext("Updates"),
                                    set_description: Some(gettext("Where Atlas looks for new versions of this app")),

                                    #[name = "kind"]
                                    add = &adw::ComboRow {
                                        set_title: gettext("Source"),
                                        set_model: Some(&gtk::StringList::new(&[
                                            gettext("From the Developer"),
                                            "GitHub",
                                            gettext("Direct Address"),
                                        ])),
                                        #[watch]
                                        set_sensitive: !model.busy(),
                                        connect_selected_notify[sender] => move |row| {
                                            sender.input(Input::Kind(row.selected()));
                                        },
                                    },

                                    add = &adw::ActionRow {
                                        set_use_markup: false,
                                        #[watch]
                                        set_visible: model.kind == SourceKind::Builtin,
                                        #[watch]
                                        set_title: &model.builtin_row().0,
                                        #[watch]
                                        set_subtitle: model.builtin_row().1,
                                    },

                                    #[name = "source"]
                                    add = &adw::EntryRow {
                                        set_show_apply_button: true,
                                        #[watch]
                                        set_visible: model.kind != SourceKind::Builtin,
                                        #[watch]
                                        set_title: model.source_title(),
                                        #[watch]
                                        set_sensitive: !model.busy(),
                                        connect_apply => Input::ApplySource,
                                        connect_changed => Input::SourceEdited,
                                    },
                                },

                                gtk::Label {
                                    add_css_class: "caption",
                                    set_xalign: 0.0,
                                    set_wrap: true,
                                    set_margin_start: 12,
                                    set_margin_end: 12,
                                    #[watch]
                                    set_visible: !model.source_hint().is_empty(),
                                    #[watch]
                                    set_label: model.source_hint(),
                                    #[watch]
                                    set_css_classes: if model.invalid { &["caption", "error"] } else { &["caption", "dim-label"] },
                                },
                            },

                            gtk::Box {
                                set_orientation: gtk::Orientation::Vertical,
                                set_spacing: 12,
                                #[watch]
                                set_visible: model.integrated(),

                                adw::PreferencesGroup {
                                    set_title: gettext("Launch"),

                                    #[name = "args"]
                                    add = &adw::EntryRow {
                                        set_title: gettext("Command Line Arguments"),
                                        set_show_apply_button: true,
                                        #[watch]
                                        set_sensitive: !model.busy(),
                                        connect_apply => Input::ApplyArgs,
                                        connect_changed => Input::LaunchEdited,
                                    },

                                    #[name = "env"]
                                    add = &adw::ExpanderRow {
                                        set_title: gettext("Environment Variables"),
                                        #[watch]
                                        set_sensitive: !model.busy(),
                                    },
                                },

                                gtk::Label {
                                    set_xalign: 0.0,
                                    set_wrap: true,
                                    set_margin_start: 12,
                                    set_margin_end: 12,
                                    #[watch]
                                    set_label: model.launch_hint(),
                                    #[watch]
                                    set_css_classes: if model.launch_error.is_some() { &["caption", "error"] } else { &["caption", "dim-label"] },
                                },
                            },

                            #[name = "permissions"]
                            adw::PreferencesGroup {
                                set_title: gettext("Permissions"),
                            },
                        },
                    },
                },
            },
        }
    }

    fn init(_: (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = AppImageDetailPage {
            data: None,
            icon_pending: icon::Pending::default(),
            entry_for: None,
            kind: SourceKind::Builtin,
            invalid: false,
            launch_for: None,
            launch_error: None,
            env_rows: Vec::new(),
            env_add: adw::EntryRow::builder()
                .title(gettext("Add Variable (NAME=value)"))
                .show_apply_button(true)
                .build(),
        };
        let widgets = view_output!();
        let env_input = sender.input_sender().clone();
        model
            .env_add
            .connect_apply(move |_| env_input.emit(Input::AddEnv));
        let env_input = sender.input_sender().clone();
        model
            .env_add
            .connect_changed(move |_| env_input.emit(Input::LaunchEdited));
        widgets.env.add_row(&model.env_add);
        // AppImages bring no sandbox of their own (ADR-040).
        for row in crate::permissions::rows(&atlas_core::permissions::Permissions::unsandboxed()) {
            widgets.permissions.add(&row);
        }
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
            Input::Show(data) => {
                if self.app().map(|a| &a.file) != Some(&data.app.file) {
                    self.entry_for = None;
                }
                self.data = Some(*data);
                self.rebuild(widgets, &sender);
            }
            Input::Act(action) => {
                let _ = sender.output(Output::Act(action));
            }
            Input::Kind(index) => {
                let kind = KINDS
                    .get(index as usize)
                    .copied()
                    .unwrap_or(SourceKind::Builtin);
                self.pick_kind(kind, widgets, &sender);
            }
            Input::ApplySource => match self.kind.stored(&widgets.source.text()) {
                Some(stored) => {
                    let _ = sender.output(Output::Act(Action::SetUpdateSource(stored)));
                }
                None => self.invalid = true,
            },
            Input::SourceEdited => self.invalid = false,
            Input::ApplyArgs => {
                let args = widgets.args.text().to_string();
                if split_args(&args).is_some() {
                    let launch = LaunchOptions {
                        args,
                        ..self.launch()
                    };
                    self.save_launch(launch, &sender);
                } else {
                    self.launch_error = Some(LaunchError::Args);
                }
            }
            Input::AddEnv => match parse_env(&self.env_add.text()) {
                Some((name, value)) => {
                    let mut launch = self.launch();
                    match launch.env.iter_mut().find(|(n, _)| *n == name) {
                        Some(entry) => entry.1 = value,
                        None => launch.env.push((name, value)),
                    }
                    self.save_launch(launch, &sender);
                }
                None => self.launch_error = Some(LaunchError::Env),
            },
            Input::RemoveEnv(index) => {
                let mut launch = self.launch();
                if index < launch.env.len() {
                    launch.env.remove(index);
                    self.save_launch(launch, &sender);
                }
            }
            Input::LaunchEdited => self.launch_error = None,
        }
        if self.invalid {
            widgets.source.add_css_class("error");
        } else {
            widgets.source.remove_css_class("error");
        }
        self.update_view(widgets, sender);
    }
}
