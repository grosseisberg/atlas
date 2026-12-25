//! AppImages of the installed tab (see ADR-032, ADR-042): integrated
//! AppImages, files waiting to be added, adding through a file chooser,
//! drag and drop or "Open with". The section draws nothing itself: it sends
//! its rows to the installed page, which lists them with the store apps,
//! and runs the actions of the AppImage detail page (ADR-037).

use atlas_core::i18n::{gettext, tr};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use atlas_core::appimage::{
    AppImageManager, AvailableUpdate, LaunchOptions, ManagedApp, Preview, Repaired,
};
use atlas_core::backends::Progress;
use atlas_core::model::Icon;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk, gio, glib};
use relm4::prelude::*;

use crate::appimage_detail::{self, Action};
use crate::icon;
use crate::installed;
use crate::present::{self, AddingStage};
use crate::updates::{self, Target};

/// An AppImage row of the installed page.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// Position in the section's list, for [`Input::Open`].
    pub index: usize,
    pub name: String,
    pub icon: Option<Icon>,
    pub subtitle: String,
}

/// A confirmed file being added to the app menu.
struct Integrating {
    file: PathBuf,
    name: String,
    icon: Option<gdk::Texture>,
    /// Copy progress, when the file is copied to another file system.
    progress: Option<Progress>,
    /// Finished; the row stays until the list shows the app.
    done: bool,
}

/// The app shown on the detail page: by id once integrated, else by file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    Id(String),
    File(PathBuf),
}

pub struct AppImagesSection {
    manager: Option<Arc<AppImageManager>>,
    /// Look for updates on startup and after a new manager; otherwise only
    /// the user's "Check Again" (through the shared check) does.
    automatic_check: bool,
    apps: Vec<ManagedApp>,
    /// Ids of integrated apps with an update, and the new version if known.
    updates: HashMap<String, Option<String>>,
    loaded: bool,
    /// File of the app with an operation running, and its status text.
    busy: Option<(PathBuf, String)>,
    /// Id of the app whose update runs.
    updating: Option<String>,
    /// Files waiting for confirmation, shown one after another.
    queue: VecDeque<PathBuf>,
    /// A confirmation dialog (or the inspection before it) is open.
    confirming: bool,
    /// Name and icon of the first queued file once read, while its
    /// confirmation dialog is open.
    asking: Option<(String, Option<gdk::Texture>)>,
    /// Confirmed files being added, in the order they were confirmed.
    integrating: Vec<Integrating>,
    /// Files being added, last sent to the installed page.
    sent_adding: Vec<installed::Adding>,
    /// Rows last sent to the installed page.
    sent: Option<Vec<Row>>,
    /// App on the detail page, if one was opened.
    shown: Option<Shown>,
}

#[derive(Debug)]
pub enum Input {
    /// Results from the shared store and AppImage check.
    Checked(Vec<AvailableUpdate>),
    /// Reload the list only.
    Reload,
    /// Use another manager (the install folder changed in the settings).
    SetManager(Option<Arc<AppImageManager>>),
    /// The "check for updates automatically" setting changed.
    AutomaticCheck(bool),
    /// Pick files with the file chooser.
    Choose,
    /// Ask to add these files (file chooser, drag and drop, "Open with").
    Add(Vec<PathBuf>),
    /// The confirmation for the first queued file was answered.
    Confirmed(PathBuf, bool),
    /// A row was clicked: show the app on the detail page.
    Open(usize),
    /// An action on the detail page.
    Detail(Action),
    Launch(usize),
    ShowInFolder(usize),
    Update(usize),
    /// Update the integrated app with this id (from the updates page).
    UpdateId(String),
    /// Integrate a file that is listed but not integrated by Atlas.
    Integrate(usize),
    /// Remove the menu entry and keep the file.
    Unintegrate(usize),
    /// Ask before deleting the app and its file.
    Delete(usize),
    DeleteConfirmed(usize),
    /// Use this update source for the app at the index.
    SetUpdateSource(usize, String),
    SetLaunch(usize, LaunchOptions),
}

#[derive(Debug)]
pub enum Output {
    FileStarted,
    FileFinished(String),
    Toast(String),
    /// Rows for the installed page; `None` while the list loads.
    Rows(Option<Vec<Row>>),
    /// Files being added, for the top of the installed page (ADR-052).
    Adding(Vec<installed::Adding>),
    /// Integrated apps with an update available, for the updates page.
    Updates(Vec<updates::Item>),
    /// Status text and fraction of the running update.
    UpdateProgress {
        id: String,
        text: String,
        fraction: Option<f32>,
    },
    /// An update finished; the toast text depends on the outcome.
    Updated {
        id: String,
        ok: bool,
        toast: String,
    },
    /// New contents for the detail page (`None`: the app is gone). `open`
    /// asks to show the page.
    Detail {
        data: Option<Box<appimage_detail::Data>>,
        open: bool,
    },
}

#[derive(Debug)]
pub enum Command {
    Listed(atlas_core::Result<Vec<ManagedApp>>),
    /// Entries written by an older Atlas were rewritten (ids).
    Repaired(atlas_core::Result<Vec<Repaired>>),
    Updates(atlas_core::Result<Vec<AvailableUpdate>>),
    Inspected(PathBuf, Box<atlas_core::Result<Preview>>),
    Progress(Progress),
    /// Copy progress of a confirmed file being added.
    AddProgress(PathBuf, Progress),
    /// A file operation independent of the current update.
    FileDone {
        ok_toast: String,
        error_toast: String,
        result: atlas_core::Result<()>,
    },
    Done {
        ok_toast: String,
        error_toast: String,
        result: atlas_core::Result<()>,
    },
    /// `file` was integrated (or not); the detail page follows it to its id.
    Integrated {
        file: PathBuf,
        ok_toast: String,
        error_toast: String,
        result: atlas_core::Result<String>,
    },
}

impl AppImagesSection {
    fn window() -> Option<gtk::Window> {
        relm4::main_application().active_window()
    }

    fn start_busy(
        &mut self,
        index: usize,
        status: &str,
    ) -> Option<(Arc<AppImageManager>, ManagedApp)> {
        if self.busy.is_some() {
            return None;
        }
        let manager = self.manager.clone()?;
        let app = self.apps.get(index)?.clone();
        self.busy = Some((app.file.clone(), status.to_owned()));
        Some((manager, app))
    }

    /// Rewrites menu entries left by older Atlas versions in the background.
    fn repair(&self, sender: &ComponentSender<Self>) {
        if let Some(manager) = self.manager.clone() {
            sender.oneshot_command(async move { Command::Repaired(manager.repair().await) });
        }
    }

    fn reload(&mut self, sender: &ComponentSender<Self>, check_updates: bool) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let lister = manager.clone();
        sender.oneshot_command(async move { Command::Listed(lister.list().await) });
        if check_updates {
            sender.oneshot_command(async move { Command::Updates(manager.check_updates().await) });
        }
    }

    /// Inspects the next queued file unless a confirmation is open.
    fn next_confirmation(&mut self, sender: &ComponentSender<Self>) {
        if self.confirming {
            return;
        }
        let (Some(manager), Some(file)) = (self.manager.clone(), self.queue.front().cloned())
        else {
            return;
        };
        self.confirming = true;
        sender.oneshot_command(async move {
            let preview = manager.inspect(&file).await;
            Command::Inspected(file, Box::new(preview))
        });
    }

    fn confirm(&mut self, preview: Preview, sender: &ComponentSender<Self>) {
        let dir = self.manager.as_ref().map(|m| m.install_dir().to_path_buf());
        let in_place = dir.is_some() && preview.file.parent() == dir.as_deref();
        let install_dir = dir
            .as_deref()
            .map(present::home_relative)
            .unwrap_or_default();
        let dialog = adw::AlertDialog::new(
            Some(&tr!("Add {0}?", preview.name)),
            Some(&present::integrate_body(&preview, &install_dir, in_place)),
        );
        let image = gtk::Image::new();
        image.set_pixel_size(icon::PREVIEW_ICON_SIZE);
        let texture = preview
            .icon
            .as_ref()
            .and_then(|i| icon::decode_bytes(&i.bytes, 2 * icon::PREVIEW_ICON_SIZE));
        match &texture {
            Some(texture) => image.set_paintable(Some(texture)),
            None => image.set_icon_name(Some(icon::FALLBACK_ICON)),
        }
        self.asking = Some((preview.name.clone(), texture));
        dialog.set_extra_child(Some(&image));
        dialog.add_responses(&[
            ("cancel", gettext("Cancel")),
            ("add", gettext("Add to App Menu")),
        ]);
        dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("add"));
        dialog.set_close_response("cancel");
        let input = sender.input_sender().clone();
        let file = preview.file.clone();
        dialog.connect_response(None, move |_, response| {
            input.emit(Input::Confirmed(file.clone(), response == "add"));
        });
        dialog.present(Self::window().as_ref());
    }

    fn ask_delete(&self, index: usize, sender: &ComponentSender<Self>) {
        let Some(app) = self.apps.get(index) else {
            return;
        };
        let dialog = adw::AlertDialog::new(
            Some(&tr!("Delete {0}?", app.name)),
            Some(&tr!(
                "{0} will be removed from the app menu and its file deleted.",
                app.name
            )),
        );
        dialog.add_responses(&[("cancel", gettext("Cancel")), ("delete", gettext("Delete"))]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let input = sender.input_sender().clone();
        dialog.connect_response(Some("delete"), move |_, _| {
            input.emit(Input::DeleteConfirmed(index));
        });
        dialog.present(Self::window().as_ref());
    }

    fn choose(sender: &ComponentSender<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("AppImages"));
        filter.add_mime_type("application/vnd.appimage");
        filter.add_mime_type("application/x-iso9660-appimage");
        filter.add_suffix("AppImage");
        filter.add_suffix("appimage");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Add AppImages"))
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let input = sender.input_sender().clone();
        dialog.open_multiple(
            Self::window().as_ref(),
            gio::Cancellable::NONE,
            move |result| {
                let Ok(files) = result else {
                    return;
                };
                let paths: Vec<PathBuf> = (0..files.n_items())
                    .filter_map(|i| files.item(i)?.downcast::<gio::File>().ok()?.path())
                    .collect();
                input.emit(Input::Add(paths));
            },
        );
    }

    fn file_done(
        &mut self,
        sender: &ComponentSender<Self>,
        ok: String,
        error: String,
        result: atlas_core::Result<()>,
    ) {
        if self.updating.is_none() {
            self.busy = None;
        }
        let text = match result {
            Ok(()) => ok,
            Err(e) => {
                eprintln!("atlas: {error}: {e}");
                error
            }
        };
        let _ = sender.output(Output::FileFinished(text));
        self.reload(sender, true);
    }

    /// Runs `work` in the background and reports the outcome as a toast.
    fn spawn<F>(sender: &ComponentSender<Self>, ok_toast: String, error_toast: String, work: F)
    where
        F: Future<Output = atlas_core::Result<()>> + Send + 'static,
    {
        let _ = sender.output(Output::FileStarted);
        sender.oneshot_command(async move {
            Command::FileDone {
                ok_toast,
                error_toast,
                result: work.await,
            }
        });
    }

    /// Starts updating the app at `index`; `false` when it cannot start.
    fn update(&mut self, index: usize, sender: &ComponentSender<Self>) -> bool {
        if self.apps.get(index).is_none_or(|a| a.id.is_none()) {
            return false;
        }
        let Some((manager, app)) = self.start_busy(index, gettext("Preparing…")) else {
            return false;
        };
        let Some(id) = app.id.clone() else {
            return false;
        };
        self.updating = Some(id.clone());
        let _ = sender.output(Output::UpdateProgress {
            id: id.clone(),
            text: gettext("Preparing…").into(),
            fraction: None,
        });
        let name = app.name.clone();
        let ok_toast = present::updated_toast(&name, self.new_version(&id));
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let progress_out = out.clone();
                    let forward = async move {
                        while let Some(p) = rx.recv().await {
                            let _ = progress_out.send(Command::Progress(p));
                        }
                    };
                    let (result, ()) = tokio::join!(manager.update(&id, tx), forward);
                    let ok_toast = match &result {
                        Ok(Some(stats)) => present::delta_toast(ok_toast, stats),
                        _ => ok_toast,
                    };
                    let _ = out.send(Command::Done {
                        ok_toast,
                        error_toast: tr!("{0} could not be updated", name),
                        result: result.map(drop),
                    });
                })
                .drop_on_shutdown()
        });
        true
    }

    /// Version of the update available for `id`, if known.
    fn new_version(&self, id: &str) -> Option<&str> {
        self.updates.get(id).and_then(Option::as_deref)
    }

    /// Tells the updates page which integrated apps have an update.
    fn send_updates(&self, sender: &ComponentSender<Self>) {
        let items = self
            .apps
            .iter()
            .filter_map(|app| {
                let id = app
                    .id
                    .as_ref()
                    .filter(|id| self.updates.contains_key(*id))?;
                Some(updates::Item {
                    target: Target::AppImage { id: id.clone() },
                    name: app.name.clone(),
                    icon: app.icon.clone().map(Icon::Local),
                    kind: "AppImage",
                    subtitle: present::update_versions(
                        app.version.as_deref(),
                        self.new_version(id),
                    ),
                })
            })
            .collect();
        let _ = sender.output(Output::Updates(items));
    }

    /// Sends the installed page the files being added, if they changed:
    /// confirmed ones first, then those still to be confirmed.
    fn send_adding(&mut self, sender: &ComponentSender<Self>) {
        let integrating = self.integrating.iter().map(|job| installed::Adding {
            file: job.file.clone(),
            name: job.name.clone(),
            icon: job.icon.clone(),
            kind: "AppImage",
            text: present::adding_text(AddingStage::Adding(job.progress.as_ref())),
            fraction: job.progress.as_ref().and_then(|p| p.fraction),
            cancel: None,
            cancellable: false,
        });
        let queued = self.queue.iter().enumerate().map(|(i, file)| {
            let asking = self.asking.as_ref().filter(|_| i == 0);
            let stage = match (i, asking) {
                (0, Some(_)) => AddingStage::Confirming,
                (0, None) if self.confirming => AddingStage::Reading,
                _ => AddingStage::Waiting,
            };
            installed::Adding {
                file: file.clone(),
                name: asking.map_or_else(|| present::file_label(file), |(name, _)| name.clone()),
                icon: asking.and_then(|(_, icon)| icon.clone()),
                kind: "AppImage",
                text: present::adding_text(stage),
                fraction: None,
                cancel: None,
                cancellable: false,
            }
        });
        let adding: Vec<_> = integrating.chain(queued).collect();
        if adding != self.sent_adding {
            self.sent_adding.clone_from(&adding);
            let _ = sender.output(Output::Adding(adding));
        }
    }

    /// Sends the installed page the rows, if they changed.
    fn send_rows(&mut self, sender: &ComponentSender<Self>) {
        let rows = self.loaded.then(|| {
            self.apps
                .iter()
                .enumerate()
                .map(|(index, app)| {
                    let update = app.id.as_ref().and_then(|id| self.updates.get(id));
                    Row {
                        index,
                        name: app.name.clone(),
                        icon: app.icon.clone().map(Icon::Local),
                        subtitle: present::appimage_subtitle(
                            app,
                            update.map(Option::as_deref),
                            self.status_of(app),
                        ),
                    }
                })
                .collect()
        });
        if rows != self.sent {
            self.sent.clone_from(&rows);
            let _ = sender.output(Output::Rows(rows));
        }
    }

    /// Status text of the operation running on `app`, if any.
    fn status_of(&self, app: &ManagedApp) -> Option<&str> {
        self.busy
            .as_ref()
            .filter(|(file, _)| *file == app.file)
            .map(|(_, text)| text.as_str())
    }

    fn shown_index(&self) -> Option<usize> {
        let shown = self.shown.as_ref()?;
        self.apps.iter().position(|app| match shown {
            Shown::Id(id) => app.id.as_ref() == Some(id),
            Shown::File(file) => app.id.is_none() && app.file == *file,
        })
    }

    /// Sends the shown app to the detail page.
    fn send_detail(&self, sender: &ComponentSender<Self>, open: bool) {
        if self.shown.is_none() || !self.loaded {
            return;
        }
        let data = self
            .shown_index()
            .and_then(|i| self.apps.get(i))
            .map(|app| {
                Box::new(appimage_detail::Data {
                    app: app.clone(),
                    update: app.id.as_ref().and_then(|id| self.updates.get(id)).cloned(),
                    status: self.status_of(app).map(str::to_owned),
                    busy: self.busy.is_some(),
                })
            });
        let _ = sender.output(Output::Detail { data, open });
    }

    /// Runs a detail page action on the shown app.
    fn detail_action(&mut self, action: Action, sender: &ComponentSender<Self>) {
        let Some(index) = self.shown_index() else {
            return;
        };
        let input = match action {
            Action::Launch => Input::Launch(index),
            Action::Update => Input::Update(index),
            Action::ShowInFolder => Input::ShowInFolder(index),
            Action::Integrate => Input::Integrate(index),
            Action::Unintegrate => Input::Unintegrate(index),
            Action::Delete => Input::Delete(index),
            Action::SetUpdateSource(text) => Input::SetUpdateSource(index, text),
            Action::SetLaunch(launch) => Input::SetLaunch(index, launch),
        };
        sender.input(input);
    }
}

#[relm4::component(pub)]
impl Component for AppImagesSection {
    /// The manager and whether updates are checked automatically.
    type Init = (Option<Arc<AppImageManager>>, bool);
    type Input = Input;
    type Output = Output;
    type CommandOutput = Command;

    view! {
        // Nothing to show: the installed page lists the rows.
        gtk::Box {
            set_visible: false,
        }
    }

    fn init(
        (manager, automatic_check): Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let mut model = AppImagesSection {
            manager,
            automatic_check,
            apps: Vec::new(),
            updates: HashMap::new(),
            loaded: false,
            busy: None,
            updating: None,
            queue: VecDeque::new(),
            confirming: false,
            asking: None,
            integrating: Vec::new(),
            sent_adding: Vec::new(),
            sent: None,
            shown: None,
        };
        let widgets = view_output!();
        model.repair(&sender);
        // The updates page needs the list and, unless the user checks by
        // hand, the update check from the start.
        model.reload(&sender, automatic_check);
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
            Input::Checked(found) => {
                self.updates = found.into_iter().map(|u| (u.id, u.version)).collect();
                self.send_updates(&sender);
            }
            Input::Reload => self.reload(&sender, false),
            Input::SetManager(manager) => {
                self.manager = manager;
                self.apps.clear();
                self.updates.clear();
                self.loaded = false;
                self.repair(&sender);
                self.reload(&sender, self.automatic_check);
                self.send_updates(&sender);
            }
            Input::AutomaticCheck(on) => self.automatic_check = on,
            Input::Choose => Self::choose(&sender),
            Input::Add(files) => {
                if self.manager.is_none() {
                    let _ = sender.output(Output::Toast(
                        gettext("AppImage support is unavailable").into(),
                    ));
                } else {
                    self.queue.extend(files);
                    self.next_confirmation(&sender);
                }
            }
            Input::Confirmed(file, accepted) => {
                self.confirming = false;
                self.queue.pop_front();
                let asked = self.asking.take();
                if accepted && let Some(manager) = self.manager.clone() {
                    let _ = sender.output(Output::FileStarted);
                    let (name, icon) = asked.unwrap_or_else(|| (present::file_label(&file), None));
                    self.integrating.push(Integrating {
                        file: file.clone(),
                        name: name.clone(),
                        icon,
                        progress: None,
                        done: false,
                    });
                    sender.command(move |out, shutdown| {
                        shutdown
                            .register(async move {
                                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                                let progress_out = out.clone();
                                let source = file.clone();
                                let forward = async move {
                                    while let Some(p) = rx.recv().await {
                                        let _ = progress_out
                                            .send(Command::AddProgress(source.clone(), p));
                                    }
                                };
                                let integrate = async move {
                                    let result = manager.integrate_reporting(&file, &tx).await;
                                    // Lets `forward` end.
                                    drop(tx);
                                    (result, file)
                                };
                                let ((result, file), ()) = tokio::join!(integrate, forward);
                                let _ = out.send(Command::Integrated {
                                    result,
                                    file,
                                    ok_toast: tr!("{0} was added to the app menu", name),
                                    error_toast: tr!("{0} could not be added", name),
                                });
                            })
                            .drop_on_shutdown()
                    });
                }
                self.next_confirmation(&sender);
            }
            Input::Open(index) => {
                if let Some(app) = self.apps.get(index) {
                    self.shown = Some(match &app.id {
                        Some(id) => Shown::Id(id.clone()),
                        None => Shown::File(app.file.clone()),
                    });
                    self.send_detail(&sender, true);
                }
                return;
            }
            Input::Detail(action) => {
                self.detail_action(action, &sender);
                return;
            }
            Input::SetUpdateSource(index, text) => {
                let (Some(manager), Some(app)) = (self.manager.clone(), self.apps.get(index))
                else {
                    return;
                };
                let Some(id) = app.id.clone() else {
                    return;
                };
                let ok_toast = if text.trim().is_empty() {
                    tr!(
                        "{0} gets updates from the developer’s information again",
                        app.name
                    )
                } else {
                    tr!("Update source of {0} was saved", app.name)
                };
                Self::spawn(
                    &sender,
                    ok_toast,
                    gettext("The update source could not be saved").into(),
                    async move { manager.set_update_source(&id, &text).await },
                );
            }
            Input::SetLaunch(index, launch) => {
                let (Some(manager), Some(app)) = (self.manager.clone(), self.apps.get(index))
                else {
                    return;
                };
                let Some(id) = app.id.clone() else {
                    return;
                };
                Self::spawn(
                    &sender,
                    tr!("Launch options of {0} were saved", app.name),
                    gettext("The launch options could not be saved").into(),
                    async move { manager.set_launch_options(&id, launch).await },
                );
            }
            Input::Launch(index) => {
                if let Some(app) = self.apps.get(index) {
                    launch(app, &sender);
                }
            }
            Input::ShowInFolder(index) => {
                if let Some(app) = self.apps.get(index) {
                    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&app.file)));
                    launcher.open_containing_folder(
                        Self::window().as_ref(),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                }
            }
            Input::Integrate(index) => {
                if let Some(app) = self.apps.get(index) {
                    self.queue.push_back(app.file.clone());
                    self.next_confirmation(&sender);
                }
            }
            Input::Update(index) => {
                self.update(index, &sender);
            }
            Input::UpdateId(id) => {
                let index = self.apps.iter().position(|a| a.id.as_ref() == Some(&id));
                if !index.is_some_and(|i| self.update(i, &sender)) {
                    let _ = sender.output(Output::Updated {
                        id,
                        ok: false,
                        toast: gettext("The AppImage could not be updated now").into(),
                    });
                }
            }
            Input::Unintegrate(index) => {
                let Some((manager, app)) = self.start_busy(index, gettext("Removing…")) else {
                    return;
                };
                let Some(id) = app.id.clone() else {
                    return;
                };
                Self::spawn(
                    &sender,
                    tr!("{0} was removed from the app menu", app.name),
                    tr!("{0} could not be removed", app.name),
                    async move { manager.remove(&id, true).await },
                );
            }
            Input::Delete(index) => self.ask_delete(index, &sender),
            Input::DeleteConfirmed(index) => {
                let Some((manager, app)) = self.start_busy(index, gettext("Deleting…")) else {
                    return;
                };
                let name = app.name.clone();
                Self::spawn(
                    &sender,
                    tr!("{0} was deleted", name),
                    tr!("{0} could not be deleted", name),
                    async move {
                        match &app.id {
                            Some(id) => manager.remove(id, false).await,
                            None => manager.delete_file(&app.file).await,
                        }
                    },
                );
            }
        }
        self.send_rows(&sender);
        self.send_adding(&sender);
        self.send_detail(&sender, false);
        self.update_view(widgets, sender);
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Command,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match message {
            Command::Listed(result) => {
                self.loaded = true;
                self.integrating.retain(|job| !job.done);
                match result {
                    Ok(apps) => self.apps = apps,
                    Err(e) => {
                        eprintln!("atlas: AppImages: {e}");
                        let _ = sender.output(Output::Toast(
                            gettext("AppImages could not be listed").into(),
                        ));
                    }
                }
                self.send_updates(&sender);
            }
            Command::Repaired(result) => match result {
                Ok(repaired) => {
                    follow_renamed_favorites(&repaired);
                    if !repaired.is_empty() && self.loaded {
                        self.reload(&sender, false);
                    }
                }
                Err(e) => eprintln!("atlas: AppImages: {e}"),
            },
            Command::Updates(result) => {
                match result {
                    Ok(found) => {
                        self.updates = found.into_iter().map(|u| (u.id, u.version)).collect();
                    }
                    Err(e) => eprintln!("atlas: AppImage update check: {e}"),
                }
                self.send_updates(&sender);
            }
            Command::Inspected(file, preview) => match *preview {
                Ok(preview) => self.confirm(preview, &sender),
                Err(e) => {
                    eprintln!("atlas: {}: {e}", file.display());
                    let _ = sender.output(Output::Toast(tr!(
                        "{0} is not a usable AppImage",
                        present::file_label(&file)
                    )));
                    self.confirming = false;
                    self.queue.pop_front();
                    self.next_confirmation(&sender);
                }
            },
            Command::AddProgress(file, progress) => {
                if let Some(job) = self.integrating.iter_mut().find(|j| j.file == file) {
                    job.progress = Some(progress);
                }
            }
            Command::Progress(progress) => {
                if let Some((_, status)) = &mut self.busy {
                    *status = present::appimage_progress(&progress);
                    if let Some(id) = &self.updating {
                        let _ = sender.output(Output::UpdateProgress {
                            id: id.clone(),
                            text: status.clone(),
                            fraction: progress.fraction,
                        });
                    }
                }
            }
            Command::Integrated {
                file,
                ok_toast,
                error_toast,
                result,
            } => {
                if let Some(job) = self.integrating.iter_mut().find(|j| j.file == file) {
                    job.done = true;
                }
                if let Ok(id) = &result
                    && self.shown == Some(Shown::File(file))
                {
                    self.shown = Some(Shown::Id(id.clone()));
                }
                self.file_done(&sender, ok_toast, error_toast, result.map(drop));
            }
            Command::FileDone {
                ok_toast,
                error_toast,
                result,
            } => {
                self.file_done(&sender, ok_toast, error_toast, result);
            }
            Command::Done {
                ok_toast,
                error_toast,
                result,
            } => {
                self.busy = None;
                let ok = result.is_ok();
                let toast = match result {
                    Ok(()) => ok_toast,
                    Err(e) => {
                        eprintln!("atlas: {error_toast}: {e}");
                        error_toast
                    }
                };
                let output = match self.updating.take() {
                    Some(id) => {
                        if ok {
                            // Off the list until the next check confirms it.
                            self.updates.remove(&id);
                            self.send_updates(&sender);
                        }
                        Output::Updated { id, ok, toast }
                    }
                    None => Output::Toast(toast),
                };
                let _ = sender.output(output);
                // The file may have been replaced: check updates again.
                self.reload(&sender, true);
            }
        }
        self.send_rows(&sender);
        self.send_adding(&sender);
        self.send_detail(&sender, false);
        self.update_view(widgets, sender);
    }
}

/// Starts the AppImage file (through GIO, for startup notification).
fn launch(app: &ManagedApp, sender: &ComponentSender<AppImagesSection>) {
    // The menu entry carries the user's arguments and variables.
    if let (Some(_), Some(entry)) = (&app.id, &app.desktop_file) {
        if !crate::launch::desktop_entry(entry) {
            let _ = sender.output(Output::Toast(tr!("{0} could not be started", app.name)));
        }
        return;
    }
    let command = glib::shell_quote(&app.file);
    let result = gio::AppInfo::create_from_commandline(
        command.to_string_lossy().as_ref(),
        Some(&app.name),
        gio::AppInfoCreateFlags::NONE,
    )
    .and_then(|info| info.launch(&[], Some(&crate::launch::context())));
    if let Err(e) = result {
        eprintln!("atlas: launching {}: {e}", app.file.display());
        let _ = sender.output(Output::Toast(tr!("{0} could not be started", app.name)));
    }
}

/// Keeps GNOME dock favorites pointing at AppImage entries whose desktop file
/// was renamed by a repair. Does nothing outside GNOME Shell.
fn follow_renamed_favorites(repaired: &[Repaired]) {
    const SCHEMA: &str = "org.gnome.shell";
    const KEY: &str = "favorite-apps";
    let renames: Vec<_> = repaired.iter().filter_map(|r| r.renamed.as_ref()).collect();
    if renames.is_empty() {
        return;
    }
    let has_key = gio::SettingsSchemaSource::default()
        .and_then(|source| source.lookup(SCHEMA, true))
        .is_some_and(|schema| schema.has_key(KEY));
    if !has_key {
        return;
    }
    let settings = gio::Settings::new(SCHEMA);
    let old = settings.strv(KEY);
    let new: Vec<String> = old
        .iter()
        .map(|fav| {
            renames
                .iter()
                .find(|(from, _)| fav.as_str() == from)
                .map_or_else(|| fav.to_string(), |(_, to)| to.clone())
        })
        .collect();
    if new
        .iter()
        .map(String::as_str)
        .ne(old.iter().map(|f| f.as_str()))
    {
        let new: Vec<&str> = new.iter().map(String::as_str).collect();
        if let Err(e) = settings.set_strv(KEY, new.as_slice()) {
            eprintln!("atlas: cannot update dock favorites: {e}");
        }
    }
}
