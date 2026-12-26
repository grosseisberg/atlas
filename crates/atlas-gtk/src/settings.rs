//! Preferences dialog for the user-facing part of `config.toml` (ADR-016).
//!
//! Language, theme, package choices and the notification switch are shown.
//! Other keys (search tuning, update check interval, Flatpak scope and
//! remotes, Snap channel, AppImage folder) stay in the file for advanced users. The dialog keeps a copy of the config for its widgets.
//! Every change is sent to the window as a whole new config, which validates,
//! saves and applies it; if that fails, the window sends the old config back
//! with [`Input::Set`].

use atlas_core::auto_update;
use atlas_core::backends::{is_present, native_format, usable_formats};
use atlas_core::config::{Config, Theme};
use atlas_core::i18n::gettext;
use atlas_core::model::PackageFormat;
use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;

pub struct SettingsDialog {
    config: Config,
    /// Applies to the whole computer, so it is not part of the config
    /// (ADR-068).
    automatic_install: bool,
    /// The password dialog is open.
    changing_install: bool,
}

#[derive(Debug)]
pub enum Input {
    /// Show these values (after a reset or a rejected change).
    Set(Config),
    FormatEnabled(PackageFormat, bool),
    PreferFormat(u32),
    OnlyVerified(bool),
    Theme(u32),
    Language(u32),
    Notifications(bool),
    AutomaticCheck(bool),
    AutomaticInstall(bool),
    /// Ask before resetting every setting.
    Reset,
    ResetConfirmed,
}

#[derive(Debug)]
pub enum Output {
    Changed(Box<Config>),
}

impl SettingsDialog {
    fn enabled(&self, format: PackageFormat) -> bool {
        self.config.formats.is_enabled(format)
    }

    /// A format switch can only be turned off while another format stays on,
    /// and does nothing while its tool is missing.
    fn can_toggle(&self, format: PackageFormat) -> bool {
        is_present(format) && (!self.enabled(format) || self.usable_count() > 1)
    }

    /// Number of formats that are on and exist on this system.
    fn usable_count(&self) -> usize {
        usable_formats()
            .into_iter()
            .filter(|f| self.enabled(*f))
            .count()
    }

    /// Index of the most preferred format in [`usable_formats`].
    fn preferred_index(&self) -> u32 {
        let usable = usable_formats();
        let first = self
            .config
            .formats
            .enabled()
            .find(|f| usable.contains(f))
            .unwrap_or(PackageFormat::Flatpak);
        usable
            .iter()
            .position(|f| *f == first)
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(0)
    }

    /// Index of the configured theme in [`Theme::ALL`].
    fn theme_index(&self) -> u32 {
        Theme::ALL
            .iter()
            .position(|t| *t == self.config.appearance.theme)
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(0)
    }

    fn confirm_reset(root: &adw::PreferencesDialog, sender: &ComponentSender<Self>) {
        let dialog = adw::AlertDialog::new(
            Some(gettext("Reset Settings?")),
            Some(gettext("All settings return to their default values.")),
        );
        dialog.add_responses(&[("cancel", gettext("Cancel")), ("reset", gettext("Reset"))]);
        dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let input = sender.input_sender().clone();
        dialog.connect_response(Some("reset"), move |_, _| {
            input.emit(Input::ResetConfirmed);
        });
        dialog.present(Some(root));
    }

    /// Turning it on or off needs an administrator; the switch shows what
    /// came of it.
    fn set_automatic_install(&mut self, on: bool, sender: &ComponentSender<Self>) {
        if self.changing_install || on == auto_update::is_enabled() {
            return;
        }
        self.automatic_install = on;
        self.changing_install = true;
        sender.spawn_oneshot_command(move || {
            if let Err(e) = auto_update::set_enabled(on) {
                eprintln!("atlas: automatic updates: {e}");
            }
        });
    }

    /// Applies `change` to a copy of the config and reports it.
    fn change(&mut self, sender: &ComponentSender<Self>, change: impl FnOnce(&mut Config)) {
        let mut config = self.config.clone();
        change(&mut config);
        if config != self.config {
            self.config = config.clone();
            let _ = sender.output(Output::Changed(Box::new(config)));
        }
    }
}

/// The distribution's own format (its row is hidden when there is none).
fn native() -> PackageFormat {
    native_format().unwrap_or(PackageFormat::Apt)
}

#[relm4::component(pub)]
impl Component for SettingsDialog {
    type Init = Config;
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        adw::PreferencesDialog {
            set_title: gettext("Preferences"),
            set_content_width: 560,

            add = &adw::PreferencesPage {
                add = &adw::PreferencesGroup {
                    set_title: gettext("Appearance"),

                    add = &adw::ComboRow {
                        set_title: gettext("Language"),
                        set_subtitle: gettext("Changes take effect when you restart Atlas"),
                        set_model: Some(&gtk::StringList::new(
                            &crate::i18n::languages().map(|(_, label)| label).collect::<Vec<_>>(),
                        )),
                        #[watch]
                        #[block_signal(language_handler)]
                        set_selected: crate::i18n::language_index(&model.config.appearance.language),
                        connect_selected_notify[sender] => move |row| {
                            sender.input(Input::Language(row.selected()));
                        } @language_handler,
                    },
                    add = &adw::ComboRow {
                        set_title: gettext("Theme"),
                        set_subtitle: gettext("System follows the desktop's light or dark style"),
                        set_model: Some(&gtk::StringList::new(
                            &Theme::ALL.map(Theme::display_name),
                        )),
                        #[watch]
                        #[block_signal(theme_handler)]
                        set_selected: model.theme_index(),
                        connect_selected_notify[sender] => move |row| {
                            sender.input(Input::Theme(row.selected()));
                        } @theme_handler,
                    },
                },

                add = &adw::PreferencesGroup {
                    set_title: gettext("Packages"),
                    set_description: Some(gettext("Which packages the store shows")),

                    add = &adw::SwitchRow {
                        set_title: "Flatpak",
                        set_subtitle: if is_present(PackageFormat::Flatpak) {
                            ""
                        } else {
                            gettext("Needs Flatpak, which is not installed")
                        },
                        #[watch]
                        #[block_signal(flatpak_handler)]
                        set_active: model.enabled(PackageFormat::Flatpak),
                        #[watch]
                        set_sensitive: model.can_toggle(PackageFormat::Flatpak),
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::FormatEnabled(PackageFormat::Flatpak, row.is_active()));
                        } @flatpak_handler,
                    },
                    add = &adw::SwitchRow {
                        set_title: "Snap",
                        set_subtitle: if is_present(PackageFormat::Snap) {
                            ""
                        } else {
                            gettext("Needs snapd, which is not installed")
                        },
                        #[watch]
                        #[block_signal(snap_handler)]
                        set_active: model.enabled(PackageFormat::Snap),
                        #[watch]
                        set_sensitive: model.can_toggle(PackageFormat::Snap),
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::FormatEnabled(PackageFormat::Snap, row.is_active()));
                        } @snap_handler,
                    },
                    add = &adw::SwitchRow {
                        set_visible: native_format().is_some(),
                        set_title: native().display_name(),
                        #[watch]
                        #[block_signal(native_handler)]
                        set_active: model.enabled(native()),
                        #[watch]
                        set_sensitive: model.can_toggle(native()),
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::FormatEnabled(native(), row.is_active()));
                        } @native_handler,
                    },
                    add = &adw::ComboRow {
                        set_title: gettext("Preferred Format"),
                        set_subtitle: gettext("Ranked higher, and selected first unless another format is installed"),
                        set_model: Some(&gtk::StringList::new(
                            &usable_formats()
                                .into_iter()
                                .map(PackageFormat::display_name)
                                .collect::<Vec<_>>(),
                        )),
                        #[watch]
                        #[block_signal(prefer_handler)]
                        set_selected: model.preferred_index(),
                        #[watch]
                        set_sensitive: model.usable_count() > 1,
                        connect_selected_notify[sender] => move |row| {
                            sender.input(Input::PreferFormat(row.selected()));
                        } @prefer_handler,
                    },
                    add = &adw::SwitchRow {
                        set_title: gettext("Only Verified Publishers"),
                        set_subtitle: gettext("Hide apps whose publisher is not verified by Flathub or the Snap Store, or that do not come from your distribution; installed apps stay visible"),
                        #[watch]
                        #[block_signal(verified_handler)]
                        set_active: model.config.formats.only_verified,
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::OnlyVerified(row.is_active()));
                        } @verified_handler,
                    },
                },

                add = &adw::PreferencesGroup {
                    add = &adw::SwitchRow {
                        set_title: gettext("Check for Updates Automatically"),
                        set_subtitle: gettext("At startup and in the background"),
                        #[watch]
                        #[block_signal(automatic_check_handler)]
                        set_active: model.config.updates.automatic_check,
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::AutomaticCheck(row.is_active()));
                        } @automatic_check_handler,
                    },
                    add = &adw::SwitchRow {
                        set_visible: auto_update::is_available(),
                        set_title: gettext("Install Updates Automatically"),
                        set_subtitle: gettext("Quietly in the background, for everyone who uses this computer; you are told when it is done"),
                        #[watch]
                        #[block_signal(automatic_install_handler)]
                        set_active: model.automatic_install,
                        #[watch]
                        set_sensitive: !model.changing_install,
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::AutomaticInstall(row.is_active()));
                        } @automatic_install_handler,
                    },
                    add = &adw::SwitchRow {
                        set_title: gettext("Allow Notifications"),
                        #[watch]
                        #[block_signal(notifications_handler)]
                        set_active: model.config.notifications.enabled,
                        connect_active_notify[sender] => move |row| {
                            sender.input(Input::Notifications(row.is_active()));
                        } @notifications_handler,
                    },
                },

                add = &adw::PreferencesGroup {
                    add = &adw::ActionRow {
                        set_title: gettext("Reset to Defaults"),
                        set_activatable: true,
                        add_css_class: "error",
                        connect_activated => Input::Reset,
                    },
                },
            },
        }
    }

    fn init(
        config: Config,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let model = SettingsDialog {
            config,
            automatic_install: auto_update::is_enabled(),
            changing_install: false,
        };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Input, sender: ComponentSender<Self>, root: &Self::Root) {
        match message {
            Input::Notifications(on) => self.change(&sender, |c| c.notifications.enabled = on),
            Input::AutomaticCheck(on) => {
                self.change(&sender, |c| c.updates.automatic_check = on);
            }
            Input::AutomaticInstall(on) => self.set_automatic_install(on, &sender),
            Input::Set(config) => self.config = config,
            Input::FormatEnabled(format, enabled) => {
                self.change(&sender, |c| c.formats.set_enabled(format, enabled));
            }
            Input::PreferFormat(index) => {
                if let Some(format) = usable_formats().get(index as usize).copied() {
                    self.change(&sender, |c| c.formats.prefer(format));
                }
            }
            Input::OnlyVerified(on) => self.change(&sender, |c| c.formats.only_verified = on),
            Input::Language(index) => {
                if let Some((code, _)) = crate::i18n::languages().nth(index as usize) {
                    self.change(&sender, |c| c.appearance.language = code.to_owned());
                }
            }
            Input::Theme(index) => {
                if let Some(theme) = Theme::ALL.get(index as usize).copied() {
                    self.change(&sender, |c| c.appearance.theme = theme);
                }
            }
            Input::Reset => Self::confirm_reset(root, &sender),
            Input::ResetConfirmed => {
                self.change(&sender, |c| *c = Config::default());
                self.set_automatic_install(false, &sender);
            }
        }
    }

    /// The password dialog was answered.
    fn update_cmd(&mut self, (): (), _: ComponentSender<Self>, _: &Self::Root) {
        self.changing_install = false;
        self.automatic_install = auto_update::is_enabled();
        crate::background::configure_timer(self.config.background_checks());
    }
}
