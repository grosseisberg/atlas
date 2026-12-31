//! Main window: Discover, Installed and Updates tabs under one header bar
//! (see ADR-032), a search bar, and navigation to app details.

use crate::background;
use atlas_core::i18n::{count_text, gettext, pgettext, tr};
use atlas_core::updates::{Checked, Identities};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use atlas_core::AtlasError;
use atlas_core::appimage::AppImageManager;
use atlas_core::backends::flatpak;
use atlas_core::backends::{Backend, Progress};
use atlas_core::cache::CatalogCache;
use atlas_core::catalog::{self, LoadError};
use atlas_core::config::{Config, ConfigChanges, Theme};
use atlas_core::discover::flathub::FlathubStats;
use atlas_core::discover::{Category, Discover};
use atlas_core::model::{App, InstallState, Package, PackageFormat, SystemUpdate, UnusedComponent};
use atlas_core::operation::{self, Operation};
use atlas_core::search::{Query, SearchIndex};
use atlas_core::store;
use atlas_core::timing;
use relm4::abstractions::Toaster;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk, gio};
use relm4::prelude::*;
use relm4::typed_view::list::TypedListView;

use crate::appimage_detail::{self, AppImageDetailPage};
use crate::appimages::{self, AppImagesSection};
use crate::category::{self, CategoryPage};
use crate::detail::{self, DetailPage, Running};
use crate::discover::{self as discover_view, DiscoverView};
use crate::installed::{self, InstalledPage};
use crate::package_file;
use crate::present::{self, DetailData, Page, ResultData};
use crate::queue::{Job, Queue};
use crate::result_row::ResultRow;
use crate::settings::{self, SettingsDialog};
use crate::updates::{self, Target, UpdatesPage};

/// Tag of the tabbed main page in the navigation view.
const MAIN_TAG: &str = "main";
/// Names of the tabs in the view stack.
const DISCOVER_TAB: &str = "discover";
const INSTALLED_TAB: &str = "installed";
const UPDATES_TAB: &str = "updates";
/// Results shown for one query.
const MAX_RESULTS: usize = 100;
/// Pause in typing before a package is looked for by its exact name.
const LOOK_UP_DELAY: std::time::Duration = std::time::Duration::from_millis(400);
/// Time to read that Atlas reopens itself.
const REOPEN_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// Wait before freed memory goes back to the system, so it does not slow
/// down showing the catalog.
const RELEASE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

thread_local! {
    /// Where files opened through the application go: the window's input once
    /// it exists, files received before that wait in the list.
    static OPENED: RefCell<(Option<relm4::Sender<Input>>, Vec<PathBuf>)> =
        const { RefCell::new((None, Vec::new())) };
}

/// Hands files opened through the application ("Open with", command line) to
/// the AppImage section.
pub fn open_files(files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    OPENED.with_borrow_mut(|(sender, waiting)| match sender {
        Some(sender) => sender.emit(Input::AddFiles(files)),
        None => waiting.extend(files),
    });
}

pub struct AppModel {
    config: Config,
    /// Location of `config.toml`; `None` when it cannot be determined.
    config_path: Option<PathBuf>,
    /// The config file has errors and the defaults are in use; the user is
    /// asked once before the preferences overwrite it.
    config_invalid: bool,
    /// Bumped for every catalog load or index rebuild; older results are dropped.
    generation: u64,
    apps: Vec<App>,
    index: Option<SearchIndex>,
    /// `apps` come from the cache and the fresh catalog is still loading.
    stale: bool,
    /// Where catalogs are saved; `None` when no cache directory is known.
    cache: Option<CatalogCache>,
    query: String,
    result_count: usize,
    results: TypedListView<ResultRow, gtk::NoSelection>,
    toaster: Toaster,
    navigation: adw::NavigationView,
    /// Discover, Installed and Updates.
    tabs: adw::ViewStack,
    detail: Controller<DetailPage>,
    appimages: Controller<AppImagesSection>,
    appimage_detail: Controller<AppImageDetailPage>,
    settings: Controller<SettingsDialog>,
    updates: Controller<UpdatesPage>,
    installed: Controller<InstalledPage>,
    /// Home screen content while the search entry is empty.
    discover_view: Controller<DiscoverView>,
    category: Controller<CategoryPage>,
    /// Discover rows of the current catalog.
    discover: Discover,
    /// List last shown on the category page; kept current while the page is
    /// closed too, which costs little.
    listing: Option<Listing>,
    /// Flathub statistics the catalog was loaded with.
    stats: Option<Arc<FlathubStats>>,
    /// Store packages with an update available.
    store_updates: usize,
    /// Pending system components and grouped package updates per store.
    system_updates: Vec<(PackageFormat, Vec<SystemUpdate>)>,
    /// Integrated AppImages with an update available.
    appimage_targets: Vec<Target>,
    /// Id of the AppImage being updated from the updates page.
    appimage_job: Option<String>,
    /// Operations waiting for their turn, "Update All" items among them.
    queue: Queue,
    /// The running job is an "Update All" item.
    running_batch: bool,
    /// Asks the running store operation to stop.
    cancel_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    backends: HashMap<PackageFormat, Arc<dyn Backend>>,
    /// App shown on the detail page, as an index into `apps`.
    shown_app: Option<usize>,
    /// The operation in progress and the name of its app.
    running: Option<(Running, String)>,
    /// Independent AppImage integrations, removals and source edits.
    file_jobs: usize,
    checking: bool,
    /// Flatpak runtimes nothing uses (ADR-034).
    unused: Vec<UnusedComponent>,
    /// The unused runtimes are being removed.
    cleaning: bool,
    /// Last progress of the running operation.
    running_progress: Option<Progress>,
    /// Flatpak lacks the configured Flathub remote: offer to add it.
    flathub_missing: bool,
    /// Package files being added, first opened first (ADR-052).
    package_files: Vec<package_file::Pending>,
    /// AppImages being added, from the AppImage section.
    adding_appimages: Vec<installed::Adding>,
    /// Files being added, last sent to the installed page.
    sent_adding: Vec<installed::Adding>,
    /// Atlas itself was updated: reopen it once nothing runs or waits.
    outdated: bool,
    /// The reopening is announced and about to happen.
    reopening: bool,
    /// Counts the catalogs shown: `apps` was replaced, not only changed.
    catalog: u64,
}

#[derive(Debug)]
pub enum Input {
    Search(String),
    /// Open the detail page of the result at this position.
    Open(u32),
    ShowAbout,
    /// Add the Flathub remote to Flatpak.
    AddFlathub,
    Toast(String),
    /// Show the installed tab and ask to add these files: AppImages, or
    /// Package files to install (ADR-042).
    AddFiles(Vec<PathBuf>),
    /// The "+" menu of the installed tab: pick files of this kind.
    AddFromFile(installed::FileKind),
    /// The confirmation of a package file was answered (package name, path).
    FileAnswered {
        name: String,
        path: PathBuf,
        accepted: bool,
    },
    /// AppImages being added, for the installed tab.
    AppImageAdding(Vec<installed::Adding>),
    /// New AppImage rows for the installed tab.
    AppImageRows(Option<Vec<appimages::Row>>),
    /// Show the AppImage at this index of the AppImage section.
    OpenAppImage(usize),
    /// Show the preferences (asks first if the config file has errors).
    ShowPreferences,
    /// Show the preferences without asking.
    OpenPreferences,
    /// A setting was changed in the preferences.
    ConfigChanged(Box<Config>),
    /// Run an operation requested on the detail page.
    Run {
        name: String,
        running: Running,
    },
    ShowUpdates,
    ShowInstalled,
    ScheduledCheck,
    FileStarted,
    FileFinished(String),
    /// Show the app at this index (discover card, category row).
    OpenApp(usize),
    /// Show every app of a category.
    ShowCategory(Category),
    /// Show every app of a publisher (name as shown, comparison key).
    ShowPublisher {
        name: String,
        key: String,
    },
    /// Show the app of a row on the installed or updates page.
    OpenTarget(Target),
    /// Update one item of the updates page.
    Update(Target),
    /// Cancel the running or waiting operation on a row or package.
    Cancel(Target),
    /// Look for the desktop entry that starts an installed package.
    FindLauncher {
        format: PackageFormat,
        id: String,
    },
    /// Read the sandbox state and permissions of a package.
    FindPermissions(detail::PermissionsKey),
    UpdateAll,
    /// Recheck enabled stores and AppImages without reloading catalogs.
    CheckUpdates,
    /// Ask before removing the unused runtimes.
    AskRemoveUnused,
    /// Remove the unused runtimes.
    RemoveUnused,
    AppImageUpdates(Vec<updates::Item>),
    AppImageUpdateProgress {
        id: String,
        text: String,
        fraction: Option<f32>,
    },
    AppImageUpdated {
        id: String,
        ok: bool,
        toast: String,
    },
    /// New contents for the AppImage detail page (`None`: the app is gone);
    /// `open` shows the page.
    AppImageDetail {
        data: Option<Box<appimage_detail::Data>>,
        open: bool,
    },
}

/// Outcome of the background catalog load.
#[derive(Debug)]
pub struct Catalog {
    apps: Vec<App>,
    index: SearchIndex,
    errors: Vec<LoadError>,
    /// Operations still running from before, e.g. an earlier Atlas run.
    pending: Vec<(PackageFormat, String, Operation)>,
    /// The config the index was built with.
    config: Config,
    /// Flathub statistics, already applied to `apps`.
    stats: Option<Arc<FlathubStats>>,
    /// Pending system component updates per store.
    system_updates: Vec<(PackageFormat, Vec<SystemUpdate>)>,
}

/// What the category page lists.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Listing {
    /// One discover category (ADR-027).
    Category(Category),
    /// Every app of a publisher (ADR-041).
    Publisher { name: String, key: String },
}

#[derive(Debug)]
pub enum Command {
    /// The cache was read (`None`: nothing cached); the number is its generation.
    Cached(u64, Option<Box<Catalog>>),
    /// A catalog load finished; the number is its generation.
    Loaded(u64, Box<Catalog>),
    /// A search index rebuild finished; the number is its generation.
    Indexed(u64, SearchIndex),
    Progress(Progress),
    /// The running operation finished.
    Finished(atlas_core::Result<()>),
    /// The backend could not cancel the running operation now.
    CancelRefused(AtlasError),
    /// A store's installed list was read again after an operation; the
    /// number is the catalog generation it belongs to.
    InstalledSynced(
        u64,
        PackageFormat,
        atlas_core::Result<atlas_core::backends::Inventory>,
    ),
    Checked(u64, Box<Checked>),
    CheckFinished(u64, Option<Identities>),
    /// Metadata the update check does not wait for was downloaded again.
    BackgroundMetadataRefreshed(PackageFormat, atlas_core::Result<()>),
    /// Unused runtimes were listed; `true` offers to remove them in a toast.
    Unused(Vec<UnusedComponent>, bool),
    /// Removing the unused runtimes finished.
    UnusedRemoved(atlas_core::Result<()>),
    /// Whether Flatpak lacks the configured Flathub remote.
    FlathubMissing(bool),
    /// Adding the Flathub remote finished.
    FlathubAdded(atlas_core::Result<()>),
    /// The search text stayed the same for a moment.
    QuerySettled(String),
    /// The package a query names exactly was looked for.
    Named(u64, Box<atlas_core::Result<Option<Package>>>),
    /// Time to reopen Atlas after its own update.
    Reopen,
    /// The desktop entry lookup of an installed package finished.
    Launcher(detail::Launcher),
    /// A package file was read for its confirmation dialog.
    FileInspected(
        PathBuf,
        Box<atlas_core::Result<atlas_core::backends::package_file::FileInfo>>,
    ),
    /// The icon in a package file was looked for.
    FileIcon(PathBuf, Option<gdk::Texture>),
    /// The permission lookup of a package finished.
    Permissions(
        detail::PermissionsKey,
        Option<atlas_core::permissions::Permissions>,
    ),
}

impl AppModel {
    fn page(&self) -> Page {
        let sources = self
            .backends
            .keys()
            .any(|format| self.config.formats.is_enabled(*format));
        Page::select(
            sources,
            self.index.is_some(),
            &self.query,
            self.result_count,
        )
    }

    fn refresh_results(&mut self) {
        self.results.clear();
        self.result_count = 0;
        let Some(index) = &self.index else {
            return;
        };
        let hits = index.search(&self.query, MAX_RESULTS);
        let formats = &self.config.formats;
        let filter = Query::parse(&self.query).format;
        self.results
            .extend_from_iter(hits.iter().map(|hit| ResultRow {
                app: hit.app,
                data: ResultData::from_app_for(&self.apps[hit.app], formats, filter),
            }));
        self.result_count = hits.len();
        if self.result_count > 0 {
            self.results
                .view
                .scroll_to(0, gtk::ListScrollFlags::NONE, None);
        }
    }

    /// Looks for the package the query names exactly once typing pauses: the
    /// catalog leaves out libraries and similar packages.
    fn look_up_query(&self, sender: &ComponentSender<Self>) {
        if self.unlisted_name().is_none() {
            return;
        }
        let query = self.query.clone();
        sender.oneshot_command(async move {
            tokio::time::sleep(LOOK_UP_DELAY).await;
            Command::QuerySettled(query)
        });
    }

    /// The query as a package name the catalog does not have, and the backend
    /// that may know it.
    fn unlisted_name(&self) -> Option<(String, Arc<dyn Backend>)> {
        if self.index.is_none() || self.stale {
            return None;
        }
        let format = atlas_core::backends::native_format()?;
        if !self.config.formats.is_enabled(format) {
            return None;
        }
        let query = Query::parse(&self.query);
        let name = catalog::unlisted_name(&self.apps, query, format)?;
        Some((name.to_owned(), self.backends.get(&format)?.clone()))
    }

    /// Adds a package found by its exact name to the catalog and the index.
    fn add_named(&mut self, package: Package) {
        let formats = &self.config.formats;
        let Some(index) = &mut self.index else {
            return;
        };
        let known = self
            .apps
            .iter()
            .flat_map(|a| &a.packages)
            .find(|p| p.format == package.format && p.id == package.id);
        match known {
            // An operation keeps the state itself.
            Some(p) if self.running.is_some() || p.state == package.state => return,
            Some(_) => {
                let (format, id) = (package.format, package.id);
                operation::set_state(&mut self.apps, format, &id, package.state);
            }
            None => {
                let app = App::from_package(package);
                index.push(&app, formats, &self.config.search);
                self.apps.push(app);
            }
        }
        self.refresh_results();
        self.refresh_detail();
    }

    fn open(&mut self, position: u32) {
        let Some(item) = self.results.get(position) else {
            return;
        };
        let index = item.borrow().app;
        // A search format filter also picks the format on the detail page.
        let format = Query::parse(&self.query).format;
        self.open_app_as(index, format);
    }

    /// Shows the app at `index` on the detail page, on top of the visible page.
    fn open_app(&mut self, index: usize) {
        self.open_app_as(index, None);
    }

    /// Like [`Self::open_app`], selecting `format` if offered.
    fn open_app_as(&mut self, index: usize, format: Option<PackageFormat>) {
        let Some(data) = self.detail_data(index) else {
            return;
        };
        self.shown_app = Some(index);
        self.detail.emit(detail::Input::Show {
            data: Box::new(data),
            format,
        });
        if visible_tag(&self.navigation).as_deref() != Some(detail::TAG) {
            self.navigation.push_by_tag(detail::TAG);
        }
    }

    /// Shows the app of a row on the installed or updates page; the detail
    /// page opens on top of that page and selects the row's format.
    fn open_target(&mut self, target: Target, root: &adw::ApplicationWindow) {
        let (format, id) = match target {
            Target::Store { format, id } => (format, id),
            Target::AppImage { .. } => {
                // AppImages are managed in their section of the installed tab.
                self.show_installed();
                return;
            }
            Target::System { format, id } => {
                if let Some(update) = self.system_update(format, &id) {
                    updates::show_packages(root, &update.packages);
                }
                return;
            }
        };
        let found = self
            .apps
            .iter()
            .position(|a| a.packages.iter().any(|p| p.format == format && p.id == id));
        let Some((index, data)) = found.and_then(|i| Some((i, self.detail_data(i)?))) else {
            self.toast(gettext("This app is no longer in the catalog"));
            return;
        };
        self.shown_app = Some(index);
        self.detail.emit(detail::Input::Show {
            data: Box::new(data),
            format: Some(format),
        });
        if visible_tag(&self.navigation).as_deref() != Some(detail::TAG) {
            self.navigation.push_by_tag(detail::TAG);
        }
    }

    fn detail_data(&self, index: usize) -> Option<DetailData> {
        let app = self.apps.get(index)?;
        Some(DetailData::from_app(app, &self.config.formats))
    }

    /// Queues `running` on a package of the app `name`; it starts at once
    /// when nothing else runs (ADR-035). `first` puts it in front.
    fn request(&mut self, name: String, running: Running, batch: bool, first: bool) -> bool {
        if !self.backends.contains_key(&running.format) {
            self.toast(&tr!("{0} support is unavailable", running.format));
            return false;
        }
        let target = self.update_target(&running);
        let job = Job::Store {
            running,
            name,
            target,
        };
        let current = self.running_target();
        self.queue.push(job, batch, first, current.as_ref())
    }

    /// Updates page row of the running job.
    fn running_target(&self) -> Option<Target> {
        match (&self.running, &self.appimage_job) {
            (Some((running, _)), _) => Some(self.update_target(running)),
            (None, Some(id)) => Some(Target::AppImage { id: id.clone() }),
            (None, None) => None,
        }
    }

    /// Starts waiting jobs until one runs. Waits while a job or the runtime
    /// cleanup runs, and while the catalog loads or comes from the cache
    /// (the installed state decides whether a job still makes sense).
    fn pump(&mut self, sender: &ComponentSender<Self>) {
        loop {
            if self.running.is_some()
                || self.file_jobs > 0
                || self.appimage_job.is_some()
                || self.cleaning
                || self.checking
                || self.stale
                || self.index.is_none()
            {
                return;
            }
            let Some((job, batch)) = self.queue.pop() else {
                if let Some(done) = self.queue.finish_batch(false) {
                    self.completed(&present::update_all_toast(done.updated, done.failed), true);
                }
                return;
            };
            self.running_batch = batch;
            if self.start_job(job, sender) {
                return;
            }
            self.running_batch = false;
        }
    }

    /// Starts `job`; `false` when it no longer applies (e.g. an earlier job
    /// installed the package already), which skips it.
    fn start_job(&mut self, job: Job, sender: &ComponentSender<Self>) -> bool {
        let (running, name) = match job {
            Job::AppImage { id } => {
                self.appimage_job = Some(id.clone());
                self.appimages.emit(appimages::Input::UpdateId(id));
                return true;
            }
            Job::Store { running, name, .. } => (running, name),
        };
        if !self.still_applies(&running) {
            eprintln!(
                "atlas: skipping {:?} {} {}, no longer applies",
                running.operation, running.format, running.id
            );
            return false;
        }
        let Some(backend) = self.backends.get(&running.format).cloned() else {
            return false;
        };
        let (operation, id) = (running.operation, running.id.clone());
        if operation == Operation::Update {
            self.updates
                .emit(updates::Input::Status(Some(updates::Status {
                    target: self.update_target(&running),
                    text: present::progress_text(operation, None),
                    fraction: None,
                    cancellable: true,
                })));
        }
        self.detail
            .emit(detail::Input::Running(Some(running.clone())));
        self.running = Some((running, name));
        self.running_progress = None;
        let (cancel_tx, cancel_rx) = tokio::sync::mpsc::unbounded_channel();
        self.cancel_tx = Some(cancel_tx);
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let result = operation
                        .run_cancellable(
                            backend.as_ref(),
                            &id,
                            |p| {
                                let _ = out.send(Command::Progress(p));
                            },
                            cancel_rx,
                            |e| {
                                let _ = out.send(Command::CancelRefused(e));
                            },
                        )
                        .await;
                    let _ = out.send(Command::Finished(result));
                })
                .drop_on_shutdown()
        });
        true
    }

    /// Whether `running` still fits the package's state: a system update is
    /// still listed, the package still offers the operation.
    fn still_applies(&self, running: &Running) -> bool {
        if self.system_update(running.format, &running.id).is_some() {
            return true;
        }
        // A package file is installed whatever is installed already: it may
        // be another version of an installed package (ADR-042).
        if running.format.is_native()
            && running.operation == Operation::Install
            && atlas_core::backends::package_file::is_path(&running.id)
        {
            return true;
        }
        self.apps
            .iter()
            .flat_map(|a| &a.packages)
            .find(|p| p.format == running.format && p.id == running.id)
            .is_some_and(|p| Operation::for_package(p).contains(&running.operation))
    }

    /// A job ended: counts it for "Update All" and starts the next.
    fn job_done(&mut self, ok: bool, sender: &ComponentSender<Self>) {
        if std::mem::take(&mut self.running_batch) {
            self.queue.record(ok);
        }
        self.pump(sender);
    }

    /// Cancels the running job if it is for `target`, else drops it from
    /// the queue. AppImage updates cannot be cancelled once running.
    fn cancel(&mut self, target: &Target) {
        let running_here = match (&self.running, target) {
            (Some((r, _)), Target::Store { format, id } | Target::System { format, id }) => {
                r.format == *format && r.id == *id
            }
            _ => false,
        };
        if running_here {
            if let Some(tx) = &self.cancel_tx {
                let _ = tx.send(());
            }
            return;
        }
        self.queue.remove(target);
    }

    /// Sends the installed page the files being added, if they changed:
    /// `.deb` files, then AppImages (ADR-052). A confirmed `.deb` file is
    /// dropped once it neither waits nor runs (installed, failed, cancelled).
    fn send_adding(&mut self) {
        let waiting = self.queue.targets();
        let running_id = self.running.as_ref().map(|(r, _)| r.id.clone());
        self.package_files.retain(|pending| {
            let target = file_target(pending);
            pending.stage != package_file::Stage::Queued
                || running_id.as_deref() == Some(pending.id().as_str())
                || waiting.contains(&target)
        });
        let debs = self.package_files.iter().map(|pending| {
            let running = running_id.as_deref() == Some(pending.id().as_str());
            let progress = self.running_progress.as_ref().filter(|_| running);
            let stage = match pending.stage {
                package_file::Stage::Reading => present::AddingStage::Reading,
                package_file::Stage::Confirming => present::AddingStage::Confirming,
                package_file::Stage::Queued if running => {
                    present::AddingStage::Installing(progress)
                }
                package_file::Stage::Queued => present::AddingStage::Waiting,
            };
            let queued = pending.stage == package_file::Stage::Queued;
            installed::Adding {
                file: pending.path.clone(),
                name: pending.name.clone(),
                icon: pending.icon.clone(),
                kind: pending.format.display_name(),
                text: present::adding_text(stage),
                fraction: progress.and_then(|p| p.fraction),
                cancel: queued.then(|| file_target(pending)),
                cancellable: !running || present::can_cancel(pending.format, progress),
            }
        });
        let adding: Vec<_> = debs.chain(self.adding_appimages.iter().cloned()).collect();
        if adding != self.sent_adding {
            self.sent_adding.clone_from(&adding);
            self.installed.emit(installed::Input::SetAdding(adding));
        }
    }

    /// Keep the same window and its controllers alive for the entire queue.
    fn sync_queue(&self, root: &adw::ApplicationWindow) {
        self.updates
            .emit(updates::Input::Waiting(self.queue.targets()));
        self.detail
            .emit(detail::Input::Queued(self.queue.runnings()));
        let busy = self.updating() || self.checking;
        if root.hides_on_close() != busy {
            root.set_hide_on_close(busy);
            if !busy && !root.is_visible() {
                // Let GIO deliver the last notification before the main loop
                // exits. A launch during this interval reuses this window.
                let window = root.downgrade();
                gtk::glib::timeout_add_local_once(background::DELIVERY_GRACE, move || {
                    if let Some(window) = window.upgrade()
                        && !window.is_visible()
                        && !window.hides_on_close()
                    {
                        window.close();
                    }
                });
            }
        }
    }

    /// Whether Atlas was updated and nothing would be interrupted by
    /// reopening it. A closed window stays closed.
    fn may_reopen(&self, root: &adw::ApplicationWindow) -> bool {
        self.outdated
            && root.is_visible()
            && !self.updating()
            && !self.checking
            && self.package_files.is_empty()
            && self.adding_appimages.is_empty()
    }

    /// Announces the reopening after Atlas' own update, then does it.
    fn reopen_when_idle(&mut self, root: &adw::ApplicationWindow, sender: &ComponentSender<Self>) {
        if self.reopening || !self.may_reopen(root) {
            return;
        }
        self.reopening = true;
        self.toast(gettext("Atlas was updated and reopens now"));
        sender.oneshot_command(async {
            tokio::time::sleep(REOPEN_DELAY).await;
            Command::Reopen
        });
    }

    /// Applies the outcome of the running operation.
    fn finish(&mut self, result: atlas_core::Result<()>, sender: &ComponentSender<Self>) {
        let Some((running, name)) = self.running.take() else {
            return;
        };
        self.detail.emit(detail::Input::Running(None));
        self.updates.emit(updates::Input::Status(None));
        self.cancel_tx = None;
        self.running_progress = None;
        let Running {
            format,
            id,
            operation,
        } = running;
        let (ok, cancelled) = match result {
            Ok(()) => (true, false),
            Err(AtlasError::Cancelled) => (false, true),
            Err(e) => {
                eprintln!("atlas: {operation:?} {format} {id}: {e}");
                (false, false)
            }
        };
        // Also after a failure: it may have changed something before failing.
        self.sync_installed(format, sender);
        if format == PackageFormat::Flatpak {
            // A removed app may leave its runtime unused.
            self.check_unused(operation == Operation::Remove && ok, sender);
        }
        if cancelled {
            self.toast(&present::cancelled_toast(operation, &name));
        } else if !self.running_batch {
            // "Update All" reports once at the end.
            self.completed(
                &present::operation_toast(operation, &name, ok),
                operation == Operation::Update,
            );
        }
        if !ok {
            return;
        }
        let state = self
            .apps
            .iter()
            .flat_map(|a| &a.packages)
            .find(|p| p.format == format && p.id == id)
            .map(|p| operation.resulting_state(p));
        let Some(state) = state else {
            return;
        };
        let Some(index) = operation::set_state(&mut self.apps, format, &id, state) else {
            return;
        };
        self.refresh_row(index);
        if self.config.formats.only_verified {
            // An unverified package is shown only while installed.
            self.rebuild_index(sender);
        }
        if self.shown_app == Some(index)
            && let Some(data) = self.detail_data(index)
        {
            self.detail.emit(detail::Input::Refresh(Box::new(data)));
        }
    }

    /// Attaches to the first operation left running from before, ahead of
    /// the queue; one operation runs at a time, so any others are only logged.
    fn resume(
        &mut self,
        pending: Vec<(PackageFormat, String, Operation)>,
        sender: &ComponentSender<Self>,
    ) {
        let mut pending = pending.into_iter();
        let Some((format, id, operation)) = pending.next() else {
            return;
        };
        for (format, id, operation) in pending {
            eprintln!("atlas: not following {operation:?} {format} {id}, still running");
        }
        let name = self
            .apps
            .iter()
            .find(|a| a.packages.iter().any(|p| p.format == format && p.id == id))
            .map_or_else(|| id.clone(), |a| a.name.clone());
        self.toast(&present::resume_toast(operation, &name));
        let running = Running {
            format,
            id,
            operation,
        };
        self.request(name, running, false, true);
        self.pump(sender);
    }

    /// Redraws the result row of the app at `index`, if it is listed.
    fn refresh_row(&mut self, index: usize) {
        let data = ResultData::from_app(&self.apps[index], &self.config.formats);
        if self.listing.is_some() {
            self.category
                .emit(category::Input::RefreshRow(index, data.clone()));
        }
        let Some(position) = self.results.find(|row| row.app == index) else {
            return;
        };
        self.results.remove(position);
        self.results
            .insert(position, ResultRow { app: index, data });
    }

    /// Rebuilds the discover rows from the catalog and refreshes the
    /// category page; nothing to show while the catalogs load.
    fn refresh_discover(&mut self) {
        self.discover = match &self.index {
            Some(_) => Discover::build(&self.apps, &self.config.formats, self.stats.as_deref()),
            None => Discover::default(),
        };
        let sections = present::discover_sections(&self.discover, &self.apps, &self.config.formats);
        self.discover_view.emit(discover_view::Input::Set(sections));
        self.send_listing();
    }

    /// Sends the category page the apps of the list it shows.
    fn send_listing(&self) {
        let Some(listing) = &self.listing else {
            return;
        };
        let formats = &self.config.formats;
        let (title, indices) = match listing {
            Listing::Category(category) => (
                category.display_name().to_owned(),
                self.discover.shelf(*category).to_vec(),
            ),
            Listing::Publisher { name, key } => (
                name.clone(),
                atlas_core::publisher::apps(&self.apps, key, formats),
            ),
        };
        let rows = indices
            .into_iter()
            .filter_map(|i| Some((i, ResultData::from_app(self.apps.get(i)?, formats))))
            .collect();
        self.category.emit(category::Input::Show { title, rows });
    }

    /// Shows `listing` on the category page, on top of the main page.
    fn show_listing(&mut self, listing: Listing) {
        self.listing = Some(listing);
        self.send_listing();
        if visible_tag(&self.navigation).as_deref() != Some(category::TAG) {
            self.navigation.pop_to_tag(MAIN_TAG);
            self.navigation.push_by_tag(category::TAG);
        }
    }

    /// Shows the tab named `name`, closing any page opened on top.
    fn show_tab(&self, name: &str) {
        if visible_tag(&self.navigation).as_deref() != Some(MAIN_TAG) {
            self.navigation.pop_to_tag(MAIN_TAG);
        }
        self.tabs.set_visible_child_name(name);
    }

    fn show_installed(&self) {
        if self.tabs.visible_child_name().as_deref() != Some(INSTALLED_TAB) {
            self.installed.emit(installed::Input::ScrollToTop);
        }
        self.show_tab(INSTALLED_TAB);
    }

    /// Sends the installed page the installed store apps; nothing while the
    /// catalogs load.
    fn send_installed(&self) {
        if self.index.is_none() {
            self.installed.emit(installed::Input::SetStore(None));
            return;
        }
        let items = catalog::installed(&self.apps, &self.config.formats)
            .into_iter()
            .map(|(index, package)| {
                let app = &self.apps[index];
                updates::Item {
                    target: Target::Store {
                        format: package.format,
                        id: package.id.clone(),
                    },
                    name: app.name.clone(),
                    icon: package
                        .icon
                        .clone()
                        .or_else(|| app.packages.iter().find_map(|p| p.icon.clone())),
                    kind: package.format.display_name(),
                    subtitle: present::installed_subtitle(&package.state),
                }
            })
            .collect();
        self.installed.emit(installed::Input::SetStore(Some(items)));
    }

    fn update_count(&self) -> usize {
        self.store_updates + self.system_targets().len() + self.appimage_targets.len()
    }

    /// System component rows of the updates page, one per component.
    fn system_targets(&self) -> Vec<Target> {
        self.system_updates
            .iter()
            .flat_map(|(format, list)| {
                list.iter().map(|u| Target::System {
                    format: *format,
                    id: u.update_id.clone(),
                })
            })
            .collect()
    }

    /// The system component with this update id.
    fn system_update(&self, format: PackageFormat, id: &str) -> Option<&SystemUpdate> {
        self.system_updates
            .iter()
            .filter(|(f, _)| *f == format)
            .flat_map(|(_, list)| list)
            .find(|u| u.update_id == id)
    }

    /// Row of the updates page an update operation belongs to.
    fn update_target(&self, running: &Running) -> Target {
        let (format, id) = (running.format, running.id.clone());
        if self.system_update(format, &id).is_some() {
            Target::System { format, id }
        } else {
            Target::Store { format, id }
        }
    }

    /// Sends the updates page the system component rows.
    fn send_system_updates(&self) {
        let items = self
            .system_updates
            .iter()
            .flat_map(|(format, list)| list.iter().map(move |u| (*format, u)))
            .map(|(format, update)| {
                let (name, subtitle, icon) = match format {
                    PackageFormat::Apt | PackageFormat::Rpm => (
                        gettext("System Updates").to_owned(),
                        count_text("{n} package", "{n} packages", update.packages.len() as u64),
                        SYSTEM_UPDATES_ICON,
                    ),
                    PackageFormat::Snap => (
                        update.id.clone(),
                        update.version.clone().unwrap_or_default(),
                        SNAP_CORE_ICON,
                    ),
                    PackageFormat::Flatpak => {
                        let (name, icon) = flatpak_runtime(&update.id);
                        (name.to_owned(), present::system_subtitle(update), icon)
                    }
                };
                updates::Item {
                    target: Target::System {
                        format,
                        id: update.update_id.clone(),
                    },
                    name,
                    subtitle,
                    icon: Some(atlas_core::model::Icon::Themed(icon.into())),
                    kind: format.display_name(),
                }
            })
            .collect();
        self.updates.emit(updates::Input::SetSystem(items));
    }

    /// Replaces the system component updates of `format`.
    fn set_system_updates(&mut self, format: PackageFormat, list: Vec<SystemUpdate>) {
        self.system_updates.retain(|(f, _)| *f != format);
        if !list.is_empty() {
            self.system_updates.push((format, list));
            self.system_updates.sort_by_key(|(f, _)| f.display_name());
        }
        self.send_system_updates();
    }

    /// Sends the updates page the store packages with an update; nothing
    /// while the catalogs load.
    fn send_store_updates(&mut self) {
        if self.index.is_none() {
            self.store_updates = 0;
            self.updates.emit(updates::Input::SetStore(None));
            return;
        }
        let items: Vec<_> = catalog::updates(&self.apps)
            .into_iter()
            .map(|(index, package)| {
                let app = &self.apps[index];
                let subtitle = match &package.state {
                    InstallState::UpdateAvailable {
                        installed,
                        available,
                    } => present::update_versions(installed.as_deref(), available.as_deref()),
                    _ => String::new(),
                };
                updates::Item {
                    target: Target::Store {
                        format: package.format,
                        id: package.id.clone(),
                    },
                    name: app.name.clone(),
                    icon: package
                        .icon
                        .clone()
                        .or_else(|| app.packages.iter().find_map(|p| p.icon.clone())),
                    kind: package.format.display_name(),
                    subtitle,
                }
            })
            .collect();
        self.store_updates = items.len();
        self.updates.emit(updates::Input::SetStore(Some(items)));
    }

    /// Refreshes both lists built from the catalog: updates and installed apps.
    fn send_lists(&mut self) {
        self.send_store_updates();
        self.send_installed();
    }

    /// Whether an operation runs or waits.
    fn updating(&self) -> bool {
        self.running.is_some()
            || self.file_jobs > 0
            || self.appimage_job.is_some()
            || self.cleaning
            || !self.queue.is_empty()
    }

    /// Whether "Check Again" must wait: something runs or waits, or the
    /// store updates come from the cache.
    fn updates_busy(&self) -> bool {
        self.updating() || self.stale || self.checking
    }

    fn check_updates(&mut self, sender: &ComponentSender<Self>, scheduled: bool) {
        if self.updates_busy() || (scheduled && !self.config.updates.automatic_check) {
            return;
        }
        let generation = self.generation;
        let formats = self.config.formats.clone();
        let backends: Vec<_> = self.backends.values().cloned().collect();
        let manager = create_appimage_manager(&self.config);
        self.checking = true;
        // Flatpak AppStream only updates descriptions. Keep it off the
        // critical path and avoid this extra download on timer runs.
        if !scheduled {
            for backend in &backends {
                let format = backend.format();
                if formats.is_enabled(format) && !backend.refresh_finds_updates() {
                    let backend = backend.clone();
                    sender.oneshot_command(async move {
                        let label = format!("{format} metadata refresh");
                        let result = timing::timed(label, backend.refresh_metadata(true)).await;
                        Command::BackgroundMetadataRefreshed(format, result)
                    });
                }
            }
        }
        self.appimages.emit(appimages::Input::Reload);
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let ids = atlas_core::updates::check(
                        backends,
                        &formats,
                        manager,
                        !scheduled,
                        |result| {
                            let _ = out.send(Command::Checked(generation, Box::new(result)));
                        },
                    )
                    .await;
                    let _ = out.send(Command::CheckFinished(generation, scheduled.then_some(ids)));
                })
                .drop_on_shutdown()
        });
    }

    fn apply_checked(&mut self, generation: u64, checked: Checked, sender: &ComponentSender<Self>) {
        if generation != self.generation {
            return;
        }
        match checked {
            Checked::Store {
                format,
                refreshed,
                installed,
                system,
            } => {
                self.updates.emit(updates::Input::Failure(
                    format.display_name(),
                    refreshed.is_err() || installed.is_err() || system.is_err(),
                ));
                self.report_refresh_failure(format, refreshed);
                match system {
                    Ok(list) if installed.is_ok() => self.set_system_updates(format, list),
                    Ok(_) => {}
                    Err(e) => eprintln!("atlas: {format} system updates: {e}"),
                }
                self.apply_installed(generation, format, installed, sender);
            }
            Checked::AppImages(Ok(found)) => {
                self.updates
                    .emit(updates::Input::Failure("AppImage", false));
                self.appimages.emit(appimages::Input::Checked(found));
            }
            Checked::AppImages(Err(e)) => {
                self.updates.emit(updates::Input::Failure("AppImage", true));
                eprintln!("atlas: AppImage update check: {e}");
            }
        }
    }

    /// Logs a failed metadata download and names the store in a toast.
    fn report_refresh_failure(&self, format: PackageFormat, result: atlas_core::Result<()>) {
        if let Err(error) = result {
            eprintln!("atlas: refreshing {format} metadata: {error}");
            self.toast(&present::metadata_refresh_toast(&[format]));
        }
    }

    /// Lists unused Flatpak runtimes in the background; `offer` shows a
    /// toast with a remove button when there are any.
    fn check_unused(&self, offer: bool, sender: &ComponentSender<Self>) {
        let Some(backend) = self.backends.get(&PackageFormat::Flatpak).cloned() else {
            return;
        };
        sender.oneshot_command(async move {
            let unused = backend.unused().await.unwrap_or_else(|e| {
                eprintln!("atlas: listing unused runtimes: {e}");
                Vec::new()
            });
            Command::Unused(unused, offer)
        });
    }

    /// On the first start after Atlas was updated, offers its release notes
    /// in a toast (ADR-050).
    fn announce_update(&self, sender: &ComponentSender<Self>) {
        let Some(file) = atlas_core::whats_new::state_file() else {
            return;
        };
        let ran_before = atlas_core::cache::root().is_ok_and(|root| root.is_dir());
        match atlas_core::whats_new::record_start(&file, atlas_core::VERSION, ran_before) {
            Ok(atlas_core::whats_new::Start::Updated(_)) if release_notes().is_some() => {
                let toast = adw::Toast::new(&tr!("Atlas was updated to {0}", atlas_core::VERSION));
                toast.set_button_label(Some(gettext("What’s New")));
                toast.set_timeout(10);
                let input = sender.input_sender().clone();
                toast.connect_button_clicked(move |_| input.emit(Input::ShowAbout));
                self.toaster.add_toast(toast);
            }
            Ok(_) => {}
            Err(e) => eprintln!("atlas: recording the version: {e}"),
        }
    }

    fn set_unused(
        &mut self,
        unused: Vec<UnusedComponent>,
        offer: bool,
        sender: &ComponentSender<Self>,
    ) {
        if offer && !unused.is_empty() {
            let toast = adw::Toast::new(&present::unused_toast(unused.len()));
            toast.set_button_label(Some(gettext("Remove")));
            let input = sender.input_sender().clone();
            toast.connect_button_clicked(move |_| input.emit(Input::RemoveUnused));
            self.toaster.add_toast(toast);
        }
        self.installed
            .emit(installed::Input::SetUnused(present::unused_summary(
                &unused,
            )));
        self.unused = unused;
    }

    /// Lists the unused runtimes in a dialog before removing them.
    fn ask_remove_unused(&self, root: &adw::ApplicationWindow, sender: &ComponentSender<Self>) {
        if self.unused.is_empty() {
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some(gettext("Remove Unused Runtimes?")),
            Some(&present::unused_list(&self.unused)),
        );
        dialog.add_responses(&[("cancel", gettext("Cancel")), ("remove", gettext("Remove"))]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let input = sender.input_sender().clone();
        dialog.connect_response(Some("remove"), move |_, _| input.emit(Input::RemoveUnused));
        dialog.present(Some(root));
    }

    /// Removes the unused runtimes in the background; one operation at a time.
    fn remove_unused(&mut self, sender: &ComponentSender<Self>) {
        if self.updating() {
            self.toast(gettext("Another operation is in progress"));
            return;
        }
        let Some(backend) = self.backends.get(&PackageFormat::Flatpak).cloned() else {
            return;
        };
        self.cleaning = true;
        sender
            .oneshot_command(async move { Command::UnusedRemoved(backend.remove_unused().await) });
    }

    /// Reads the installed list of `format` again in the background, to
    /// replace the state guessed after an operation with the real one.
    fn sync_installed(&self, format: PackageFormat, sender: &ComponentSender<Self>) {
        let Some(backend) = self.backends.get(&format).cloned() else {
            return;
        };
        let generation = self.generation;
        sender.oneshot_command(async move {
            Command::InstalledSynced(generation, format, backend.inventory().await)
        });
    }

    /// Applies an installed list read by [`Self::sync_installed`].
    fn apply_installed(
        &mut self,
        generation: u64,
        format: PackageFormat,
        result: atlas_core::Result<Vec<Package>>,
        sender: &ComponentSender<Self>,
    ) {
        // A newer operation on the store syncs again when it finishes.
        let running_here = self
            .running
            .as_ref()
            .is_some_and(|(r, _)| r.format == format);
        if generation != self.generation || running_here {
            return;
        }
        let installed = match result {
            Ok(list) => list,
            Err(e) => {
                eprintln!("atlas: rereading installed {format} packages: {e}");
                return;
            }
        };
        let changed = operation::sync_installed(&mut self.apps, format, installed);
        if changed.is_empty() {
            return;
        }
        for &index in &changed {
            self.refresh_row(index);
        }
        // Rebuilding bumps the generation. During a check defer it until
        // all stores have applied their results for this generation.
        if self.config.formats.only_verified && !self.checking {
            self.rebuild_index(sender);
        }
        self.refresh_detail();
        self.send_lists();
    }

    /// Marks the catalog as cached (`true`) or fresh.
    fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
        self.detail.emit(detail::Input::Stale(stale));
    }

    /// Queues the update of `target`.
    fn queue_update(&mut self, target: Target, batch: bool) {
        match target {
            Target::Store { format, id } => {
                let name = self
                    .apps
                    .iter()
                    .find(|a| a.packages.iter().any(|p| p.format == format && p.id == id))
                    .map_or_else(|| id.clone(), |a| a.name.clone());
                let running = Running {
                    format,
                    id,
                    operation: Operation::Update,
                };
                self.request(name, running, batch, false);
            }
            Target::System { format, id } => {
                let name = self.system_update(format, &id).map_or_else(
                    || id.clone(),
                    |u| {
                        if format.is_native() {
                            gettext("System Updates").to_owned()
                        } else {
                            u.id.clone()
                        }
                    },
                );
                let running = Running {
                    format,
                    id,
                    operation: Operation::Update,
                };
                self.request(name, running, batch, false);
            }
            Target::AppImage { id } => {
                let current = self.running_target();
                self.queue
                    .push(Job::AppImage { id }, batch, false, current.as_ref());
            }
        }
    }

    /// Updates one item requested on the updates page.
    fn update_one(&mut self, target: Target, sender: &ComponentSender<Self>) {
        self.queue_update(target, false);
        self.pump(sender);
    }

    /// Queue the grouped system transaction before individual apps.
    fn update_all(&mut self, sender: &ComponentSender<Self>) {
        let mut targets: Vec<Target> = catalog::updates(&self.apps)
            .into_iter()
            .map(|(_, p)| Target::Store {
                format: p.format,
                id: p.id.clone(),
            })
            .collect();
        let (apt, other): (Vec<_>, Vec<_>) = self
            .system_targets()
            .into_iter()
            .partition(Target::is_apt_group);
        targets.splice(..0, apt);
        targets.extend(other);
        targets.extend(self.appimage_targets.iter().cloned());
        for target in targets {
            self.queue_update(target, true);
        }
        self.pump(sender);
    }

    /// Re-sends the detail page its app, e.g. after the format priority changed.
    fn refresh_detail(&self) {
        if let Some(data) = self.shown_app.and_then(|i| self.detail_data(i)) {
            self.detail.emit(detail::Input::Refresh(Box::new(data)));
        }
    }

    fn show_preferences(&self, root: &adw::ApplicationWindow, sender: &ComponentSender<Self>) {
        if !self.config_invalid {
            self.settings.widget().present(Some(root));
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some(gettext("Config File Has Errors")),
            Some(gettext(
                "Atlas is using the default settings for now. Changing a setting here replaces the values in config.toml with the ones shown; comments are kept.",
            )),
        );
        dialog.add_responses(&[
            ("cancel", gettext("Cancel")),
            ("open", gettext("Open Preferences")),
        ]);
        dialog.set_default_response(Some("open"));
        dialog.set_close_response("cancel");
        let input = sender.input_sender().clone();
        dialog.connect_response(Some("open"), move |_, _| input.emit(Input::OpenPreferences));
        dialog.present(Some(root));
    }

    /// Validates, saves and applies a config changed in the preferences.
    fn apply_config(&mut self, mut config: Config, sender: &ComponentSender<Self>) {
        if let Err(e) = config.validate() {
            eprintln!("atlas: rejected setting: {e}");
            self.toast(gettext("This setting is not allowed"));
            self.settings
                .emit(settings::Input::Set(self.config.clone()));
            return;
        }
        let saved = self.config_path.as_ref().is_some_and(|path| {
            config
                .save_preserving(path)
                .inspect_err(|e| eprintln!("atlas: saving settings: {e}"))
                .is_ok()
        });
        if saved {
            self.config_invalid = false;
        } else {
            self.toast(gettext("Settings could not be saved"));
            // Both the next launch and the timer read the saved configuration.
            if config.appearance.language != self.config.appearance.language
                || config.notifications != self.config.notifications
                || config.updates != self.config.updates
            {
                config.notifications.clone_from(&self.config.notifications);
                config.updates.clone_from(&self.config.updates);
                config
                    .appearance
                    .language
                    .clone_from(&self.config.appearance.language);
                self.settings.emit(settings::Input::Set(config.clone()));
            }
        }
        if saved && self.config.background_checks() != config.background_checks() {
            background::configure_timer(config.background_checks());
        }
        if self.config.updates.automatic_check != config.updates.automatic_check {
            self.appimages.emit(appimages::Input::AutomaticCheck(
                config.updates.automatic_check,
            ));
        }
        let changes = ConfigChanges::between(&self.config, &config);
        self.config = config;
        apply_theme(self.config.appearance.theme);
        if changes.appimage {
            self.appimages
                .emit(appimages::Input::SetManager(create_appimage_manager(
                    &self.config,
                )));
        }
        if changes.catalog {
            self.reload_catalog(sender);
        } else if changes.index {
            self.rebuild_index(sender);
        }
    }

    /// Recreates the backends and loads every catalog again.
    fn reload_catalog(&mut self, sender: &ComponentSender<Self>) {
        self.generation += 1;
        self.index = None;
        self.set_stale(false);
        self.apps.clear();
        self.catalog += 1;
        self.system_updates.clear();
        self.send_system_updates();
        self.refresh_results();
        self.send_lists();
        self.refresh_discover();
        // Indices into the old catalog are meaningless now.
        self.shown_app = None;
        if matches!(
            visible_tag(&self.navigation).as_deref(),
            Some(detail::TAG | category::TAG)
        ) {
            self.navigation.pop_to_tag(MAIN_TAG);
        }
        let backends = store::create_backends(&self.config);
        // A running operation keeps its own handle on the old backend.
        self.backends = backends.iter().map(|b| (b.format(), b.clone())).collect();
        self.start_loading(backends, sender);
    }

    /// Finds out whether to offer setting up Flathub.
    fn check_flathub(&self, sender: &ComponentSender<Self>) {
        let enabled = self.config.formats.is_enabled(PackageFormat::Flatpak);
        let config = self.config.flatpak.clone();
        sender.oneshot_command(async move {
            Command::FlathubMissing(enabled && flatpak::flathub_missing(&config).await)
        });
    }

    /// Reads the cached catalog and loads the fresh one, both in the background.
    fn start_loading(&self, backends: Vec<Arc<dyn Backend>>, sender: &ComponentSender<Self>) {
        self.check_flathub(sender);
        let generation = self.generation;
        if let Some(cache) = self.cache.clone() {
            let config = self.config.clone();
            sender.oneshot_command(async move {
                Command::Cached(
                    generation,
                    load_cached_catalog(&cache, config).map(Box::new),
                )
            });
        }
        #[cfg(feature = "dev-screenshot")]
        if crate::screenshot::cache_only() {
            return;
        }
        let (config, cache) = (self.config.clone(), self.cache.clone());
        sender.oneshot_command(async move {
            let catalog = timing::timed("fresh load", load_catalog(backends, config, cache)).await;
            Command::Loaded(generation, Box::new(catalog))
        });
    }

    /// Index into the new `apps` of the app shown on the detail page, found
    /// by any of its packages in `old`.
    fn find_shown(&self, old: &[App]) -> Option<usize> {
        let shown = old.get(self.shown_app?)?;
        self.apps.iter().position(|app| {
            app.packages.iter().any(|p| {
                shown
                    .packages
                    .iter()
                    .any(|q| q.format == p.format && q.id == p.id)
            })
        })
    }

    /// Shows `apps` (cached or fresh) and keeps the detail page on its app.
    fn show_catalog(
        &mut self,
        apps: Vec<App>,
        index: SearchIndex,
        stats: Option<Arc<FlathubStats>>,
    ) {
        let old = std::mem::replace(&mut self.apps, apps);
        self.catalog += 1;
        self.index = Some(index);
        self.stats = stats;
        #[cfg(feature = "dev-screenshot")]
        crate::screenshot::fake_updates(&mut self.apps);
        self.shown_app = self.find_shown(&old);
        match self.shown_app {
            Some(_) => self.refresh_detail(),
            None => {
                if visible_tag(&self.navigation).as_deref() == Some(detail::TAG) {
                    self.navigation.pop_to_tag(MAIN_TAG);
                }
            }
        }
        self.refresh_results();
        self.refresh_discover();
        self.send_lists();
    }

    /// Rebuilds the search index in the background; the old one stays in use
    /// until then.
    fn rebuild_index(&mut self, sender: &ComponentSender<Self>) {
        if self.index.is_none() {
            // A catalog load is running; it rebuilds when its config is stale.
            return;
        }
        self.generation += 1;
        let (generation, apps, config) = (self.generation, self.apps.clone(), self.config.clone());
        sender.oneshot_command(async move {
            Command::Indexed(
                generation,
                SearchIndex::build(&apps, &config.formats, &config.search),
            )
        });
    }

    fn completed(&self, text: &str, update: bool) {
        let app = relm4::main_application();
        if app
            .active_window()
            .is_some_and(|w| w.is_visible() && w.is_active())
        {
            self.toast(text);
        } else if self.config.notifications.enabled {
            background::notify(app.upcast_ref(), None, text, update);
        }
    }

    fn toast(&self, title: &str) {
        // Titles name apps; what a package calls itself is never markup.
        let toast = adw::Toast::builder().use_markup(false).title(title);
        self.toaster.add_toast(toast.build());
    }
}

#[relm4::component(pub)]
impl Component for AppModel {
    type Init = ();
    type Input = Input;
    type Output = ();
    type CommandOutput = Command;

    view! {
        adw::ApplicationWindow {
            set_title: Some("Atlas"),
            set_default_size: (920, 720),
            // Newer libadwaita has this minimum itself; 1.5 warns when it is not set.
            set_width_request: 360,
            set_height_request: 200,
            set_maximized: true,

            #[local_ref]
            toast_overlay -> adw::ToastOverlay {
                #[wrap(Some)]
                #[local_ref]
                set_child = navigation -> adw::NavigationView {
                  add = &adw::NavigationPage {
                    set_tag: Some(MAIN_TAG),
                    set_title: "Atlas",

                    #[wrap(Some)]
                    set_child = &adw::ToolbarView {
                    #[name = "header"]
                    add_top_bar = &adw::HeaderBar {
                        #[name = "search_button"]
                        pack_start = &gtk::ToggleButton {
                            set_icon_name: "system-search-symbolic",
                            set_tooltip_text: Some(gettext("Search")),
                        },

                        #[wrap(Some)]
                        #[name = "switcher"]
                        set_title_widget = &adw::ViewSwitcher {
                            set_policy: adw::ViewSwitcherPolicy::Wide,
                            set_stack: Some(tabs),
                        },

                        pack_end = &gtk::MenuButton {
                            set_icon_name: "open-menu-symbolic",
                            set_tooltip_text: Some(gettext("Main Menu")),
                            set_primary: true,
                            set_menu_model: Some(&main_menu),
                        },

                        pack_end = &gtk::Spinner {
                            set_spinning: true,
                            set_tooltip_text: Some(gettext("Refreshing catalogs…")),
                            #[watch]
                            set_visible: model.stale,
                        },
                    },

                    add_top_bar = &adw::Banner {
                        #[watch]
                        set_revealed: model.flathub_missing,
                        set_title: gettext("Flathub, where most Flatpak apps come from, is not set up"),
                        set_button_label: Some(gettext("Set Up")),
                        connect_button_clicked => Input::AddFlathub,
                    },
                    #[name = "search_bar"]
                    add_top_bar = &gtk::SearchBar {
                        #[wrap(Some)]
                        set_child = &adw::Clamp {
                            set_maximum_size: 500,
                            set_hexpand: true,

                            #[wrap(Some)]
                            #[name = "search_entry"]
                            set_child = &gtk::SearchEntry {
                                set_placeholder_text: Some(gettext("Search apps")),
                                set_search_delay: 0,
                                connect_search_changed[sender] => move |entry| {
                                    sender.input(Input::Search(entry.text().into()));
                                },
                            },
                        },
                    },

                    #[wrap(Some)]
                    #[local_ref]
                    set_content = tabs -> adw::ViewStack {
                        add_titled_with_icon[Some(DISCOVER_TAB), gettext("Discover"), "go-home-symbolic"] = &gtk::Stack {
                            set_transition_type: gtk::StackTransitionType::Crossfade,

                            add_named[Some(Page::Loading.name())] = &adw::StatusPage {
                                set_title: gettext("Loading catalogs…"),
                                set_description: Some(&present::sources_text(&atlas_core::backends::usable_formats())),
                                #[wrap(Some)]
                                set_child = &gtk::Spinner {
                                    set_spinning: true,
                                    set_width_request: 48,
                                    set_height_request: 48,
                                },
                            },

                            add_named[Some(Page::NoSources.name())] = &adw::StatusPage {
                                set_icon_name: Some("package-x-generic-symbolic"),
                                set_title: gettext("No App Sources"),
                                #[watch]
                                set_description: Some(atlas_core::text::no_sources_text(!model.backends.is_empty())),
                            },

                            #[local_ref]
                            add_named[Some(Page::Welcome.name())] = discover_widget -> gtk::Stack {},

                            add_named[Some(Page::NoResults.name())] = &adw::StatusPage {
                                set_icon_name: Some("edit-find-symbolic"),
                                set_title: gettext("No Results Found"),
                                set_description: Some(gettext("Try a different search")),
                            },

                            add_named[Some(Page::Results.name())] = &gtk::ScrolledWindow {
                                set_hscrollbar_policy: gtk::PolicyType::Never,
                                #[wrap(Some)]
                                set_child = &adw::ClampScrollable {
                                    set_maximum_size: 820,
                                    #[wrap(Some)]
                                    #[local_ref]
                                    set_child = results_view -> gtk::ListView {
                                        add_css_class: "results",
                                    },
                                },
                            },

                            #[watch]
                            set_visible_child_name: model.page().name(),
                        },

                        #[local_ref]
                        add_titled_with_icon[Some(INSTALLED_TAB), pgettext("tab", "Installed"), "view-app-grid-symbolic"] = installed_widget -> gtk::Stack {},

                        #[local_ref]
                        add_titled_with_icon[Some(UPDATES_TAB), gettext("Updates"), "software-update-available-symbolic"] = updates_widget -> gtk::Stack {} -> updates_tab: adw::ViewStackPage {
                            #[watch]
                            set_badge_number: u32::try_from(model.update_count()).unwrap_or(u32::MAX),
                            #[watch]
                            set_needs_attention: model.update_count() > 0,
                        },
                    },

                    #[name = "switcher_bar"]
                    add_bottom_bar = &adw::ViewSwitcherBar {
                        set_stack: Some(tabs),
                    },
                    },
                  },
                },
            },
        }
    }

    fn init(_: (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let config_path = Config::default_path()
            .inspect_err(|e| eprintln!("atlas: {e}"))
            .ok();
        let (config, config_invalid) = match config_path.as_deref().map(Config::load_from) {
            Some(Ok(config)) => (config, false),
            Some(Err(e)) => {
                eprintln!("atlas: {e}");
                (Config::default(), true)
            }
            None => (Config::default(), false),
        };

        crate::i18n::init(&config.appearance.language);
        crate::i18n::init_toolkit(&config.appearance.language);
        apply_theme(config.appearance.theme);

        // The installed tab shows the AppImage section, so it comes first.
        let appimages = AppImagesSection::builder()
            .launch((
                create_appimage_manager(&config),
                config.updates.automatic_check,
            ))
            .forward(sender.input_sender(), |output| match output {
                appimages::Output::FileStarted => Input::FileStarted,
                appimages::Output::FileFinished(text) => Input::FileFinished(text),
                appimages::Output::Toast(text) => Input::Toast(text),
                appimages::Output::Updates(items) => Input::AppImageUpdates(items),
                appimages::Output::UpdateProgress { id, text, fraction } => {
                    Input::AppImageUpdateProgress { id, text, fraction }
                }
                appimages::Output::Updated { id, ok, toast } => {
                    Input::AppImageUpdated { id, ok, toast }
                }
                appimages::Output::Detail { data, open } => Input::AppImageDetail { data, open },
                appimages::Output::Rows(rows) => Input::AppImageRows(rows),
                appimages::Output::Adding(adding) => Input::AppImageAdding(adding),
            });
        let appimages_input = appimages.sender().clone();
        let appimage_detail = AppImageDetailPage::builder().launch(()).forward(
            &appimages_input,
            |output| match output {
                appimage_detail::Output::Act(action) => appimages::Input::Detail(action),
            },
        );
        let installed = InstalledPage::builder().launch(()).forward(
            sender.input_sender(),
            |output| match output {
                installed::Output::Open(target) => Input::OpenTarget(target),
                installed::Output::OpenAppImage(index) => Input::OpenAppImage(index),
                installed::Output::RemoveUnused => Input::AskRemoveUnused,
                installed::Output::Add(kind) => Input::AddFromFile(kind),
                installed::Output::Cancel(target) => Input::Cancel(target),
            },
        );

        let mut model = AppModel {
            config: config.clone(),
            config_path,
            config_invalid,
            generation: 0,
            apps: Vec::new(),
            index: None,
            stale: false,
            cache: CatalogCache::new()
                .inspect_err(|e| eprintln!("atlas: catalog cache: {e}"))
                .ok(),
            query: String::new(),
            result_count: 0,
            results: TypedListView::new(),
            toaster: Toaster::default(),
            navigation: adw::NavigationView::new(),
            tabs: adw::ViewStack::new(),
            detail: DetailPage::builder()
                .launch(())
                .forward(sender.input_sender(), |output| match output {
                    detail::Output::Run { name, running } => Input::Run { name, running },
                    detail::Output::Cancel(running) => Input::Cancel(Target::Store {
                        format: running.format,
                        id: running.id,
                    }),
                    detail::Output::FindLauncher { format, id } => {
                        Input::FindLauncher { format, id }
                    }
                    detail::Output::FindPermissions(key) => Input::FindPermissions(key),
                    detail::Output::ShowPublisher { name, key } => {
                        Input::ShowPublisher { name, key }
                    }
                }),
            appimages,
            appimage_detail,
            settings: SettingsDialog::builder().launch(config.clone()).forward(
                sender.input_sender(),
                |output| match output {
                    settings::Output::Changed(config) => Input::ConfigChanged(config),
                },
            ),
            updates: UpdatesPage::builder()
                .launch(())
                .forward(sender.input_sender(), |output| match output {
                    updates::Output::Open(target) => Input::OpenTarget(target),
                    updates::Output::Update(target) => Input::Update(target),
                    updates::Output::UpdateAll => Input::UpdateAll,
                    updates::Output::CheckAgain => Input::CheckUpdates,
                    updates::Output::Cancel(target) => Input::Cancel(target),
                }),
            installed,
            discover_view: DiscoverView::builder().launch(()).forward(
                sender.input_sender(),
                |output| match output {
                    discover_view::Output::Open(index) => Input::OpenApp(index),
                    discover_view::Output::ShowCategory(category) => Input::ShowCategory(category),
                },
            ),
            category: CategoryPage::builder()
                .launch(())
                .forward(sender.input_sender(), |output| match output {
                    category::Output::Open(index) => Input::OpenApp(index),
                }),
            discover: Discover::default(),
            listing: None,
            stats: None,
            store_updates: 0,
            system_updates: Vec::new(),
            appimage_targets: Vec::new(),
            appimage_job: None,
            queue: Queue::default(),
            running_batch: false,
            cancel_tx: None,
            backends: HashMap::new(),
            shown_app: None,
            running: None,
            file_jobs: 0,
            checking: false,
            unused: Vec::new(),
            cleaning: false,
            running_progress: None,
            package_files: Vec::new(),
            flathub_missing: false,
            adding_appimages: Vec::new(),
            sent_adding: Vec::new(),
            outdated: false,
            reopening: false,
            catalog: 0,
        };
        let backends = store::create_backends(&config);
        model.backends = backends.iter().map(|b| (b.format(), b.clone())).collect();

        let main_menu = gio::Menu::new();
        main_menu.append(Some(gettext("Preferences")), Some("app.preferences"));
        main_menu.append(Some(gettext("About Atlas")), Some("app.about"));
        let toast_overlay = model.toaster.overlay_widget();
        let results_view = &model.results.view;
        let navigation = &model.navigation;
        let tabs = &model.tabs;
        let discover_widget = model.discover_view.widget();
        let installed_widget = model.installed.widget();
        let updates_widget = model.updates.widget();
        let widgets = view_output!();

        navigation.add(model.detail.widget());
        navigation.add(model.appimage_detail.widget());
        navigation.add(model.category.widget());
        connect_search_bar(
            &widgets.search_bar,
            &widgets.search_button,
            &widgets.search_entry,
        );
        add_narrow_breakpoint(&root, &widgets.header, &widgets.switcher_bar);
        connect_tab_changes(tabs, model.appimages.sender());
        connect_discover_home(&widgets.switcher, &widgets.search_bar);
        connect_discover_home(&widgets.switcher_bar, &widgets.search_bar);
        connect_file_drop(&root, &sender);
        OPENED.with_borrow_mut(|(opened, waiting)| {
            *opened = Some(sender.input_sender().clone());
            if !waiting.is_empty() {
                sender.input(Input::AddFiles(std::mem::take(waiting)));
            }
        });
        results_view.set_single_click_activate(true);
        let input = sender.input_sender().clone();
        results_view.connect_activate(move |_, position| input.emit(Input::Open(position)));
        connect_key_capture(navigation, &widgets.search_bar, &root);
        if !config_invalid {
            background::configure_timer(config.background_checks());
        }
        register_actions(
            &sender,
            navigation,
            &widgets.search_bar,
            &widgets.search_entry,
        );
        if config_invalid {
            model.toast(gettext("Config file is invalid, using defaults"));
        }
        model.announce_update(&sender);

        model.start_loading(backends, &sender);
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Input, sender: ComponentSender<Self>, root: &Self::Root) {
        match message {
            Input::Search(query) => {
                if !query.is_empty() {
                    // Results are shown on the discover tab.
                    self.show_tab(DISCOVER_TAB);
                }
                self.query = query;
                self.refresh_results();
                self.look_up_query(&sender);
            }
            Input::Open(position) => self.open(position),
            Input::AddFlathub => {
                self.flathub_missing = false;
                self.toast(gettext("Setting up Flathub…"));
                let config = self.config.flatpak.clone();
                sender.oneshot_command(async move {
                    Command::FlathubAdded(flatpak::add_flathub(&config).await)
                });
            }
            Input::ShowAbout => about_dialog().present(Some(root)),
            Input::Toast(text) => self.toast(&text),
            Input::AddFiles(files) => {
                self.show_installed();
                let mut packages = Vec::new();
                let mut appimages = Vec::new();
                for file in files {
                    match atlas_core::backends::package_file::format_of(&file) {
                        Some(format) => packages.push((file, format)),
                        None => appimages.push(file),
                    }
                }
                if !appimages.is_empty() {
                    self.appimages.emit(appimages::Input::Add(appimages));
                }
                for (path, format) in packages {
                    if atlas_core::backends::native_format() != Some(format) {
                        self.toast(&tr!(
                            "{0} files cannot be installed on this system",
                            package_file::extension(format)
                        ));
                        continue;
                    }
                    if self.package_files.iter().any(|d| d.path == path) {
                        continue;
                    }
                    self.package_files
                        .push(package_file::Pending::new(path.clone(), format));
                    sender.oneshot_command(async move {
                        let info = atlas_core::backends::package_file::inspect(&path).await;
                        Command::FileInspected(path, Box::new(info))
                    });
                }
            }
            Input::AddFromFile(installed::FileKind::AppImage) => {
                self.appimages.emit(appimages::Input::Choose);
            }
            Input::AddFromFile(installed::FileKind::Package) => {
                let Some(format) = atlas_core::backends::native_format() else {
                    return;
                };
                let input = sender.input_sender().clone();
                package_file::choose(Some(root.upcast_ref()), format, move |files| {
                    input.emit(Input::AddFiles(files));
                });
            }
            Input::FileAnswered {
                name,
                path,
                accepted,
            } => {
                let format = atlas_core::backends::package_file::format_of(&path)
                    .unwrap_or(PackageFormat::Apt);
                let running = Running {
                    format,
                    id: path.to_string_lossy().into_owned(),
                    operation: Operation::Install,
                };
                let queued = accepted && self.request(name, running, false, false);
                match self.package_files.iter_mut().find(|d| d.path == path) {
                    Some(pending) if queued => pending.stage = package_file::Stage::Queued,
                    _ => self.package_files.retain(|d| d.path != path),
                }
                self.pump(&sender);
            }
            Input::AppImageAdding(adding) => self.adding_appimages = adding,
            Input::AppImageRows(rows) => {
                self.installed.emit(installed::Input::SetAppImages(rows));
            }
            Input::OpenAppImage(index) => {
                self.appimages.emit(appimages::Input::Open(index));
            }
            Input::ShowPreferences => self.show_preferences(root, &sender),
            Input::OpenPreferences => self.settings.widget().present(Some(root)),
            Input::ConfigChanged(config) => self.apply_config(*config, &sender),
            Input::Run { name, running } => {
                self.request(name, running, false, false);
                self.pump(&sender);
            }
            Input::Cancel(target) => self.cancel(&target),
            Input::FindLauncher { format, id } => {
                if let Some(backend) = self.backends.get(&format).cloned() {
                    sender.oneshot_command(async move {
                        let path = backend.launcher(&id).await;
                        Command::Launcher(detail::Launcher { format, id, path })
                    });
                }
            }
            Input::FindPermissions(key) => {
                if let Some(backend) = self.backends.get(&key.format).cloned() {
                    sender.oneshot_command(async move {
                        let result = backend
                            .permissions(&key.id, key.installed)
                            .await
                            .inspect_err(|e| eprintln!("atlas: reading permissions: {e}"))
                            .ok();
                        Command::Permissions(key, result)
                    });
                } else {
                    self.detail.emit(detail::Input::Permissions(key, None));
                }
            }
            Input::ShowUpdates => {
                self.show_tab(UPDATES_TAB);
                root.present();
            }
            Input::ShowInstalled => {
                self.show_installed();
                root.present();
            }
            Input::FileStarted => self.file_jobs += 1,
            Input::FileFinished(text) => {
                self.file_jobs = self.file_jobs.saturating_sub(1);
                self.completed(&text, false);
                self.pump(&sender);
            }
            Input::OpenApp(index) => self.open_app(index),
            Input::ShowCategory(category) => self.show_listing(Listing::Category(category)),
            Input::ShowPublisher { name, key } => {
                self.show_listing(Listing::Publisher { name, key });
            }
            Input::OpenTarget(target) => self.open_target(target, root),
            Input::Update(target) => self.update_one(target, &sender),
            Input::UpdateAll => self.update_all(&sender),
            Input::CheckUpdates => self.check_updates(&sender, false),
            Input::ScheduledCheck => self.check_updates(&sender, true),
            Input::AskRemoveUnused => self.ask_remove_unused(root, &sender),
            Input::RemoveUnused => self.remove_unused(&sender),
            Input::AppImageUpdates(items) => {
                self.appimage_targets = items.iter().map(|i| i.target.clone()).collect();
                self.updates.emit(updates::Input::SetAppImages(items));
            }
            Input::AppImageUpdateProgress { id, text, fraction } => {
                // Updates started in the AppImage section count as running too.
                if self.appimage_job.is_none() {
                    self.appimage_job = Some(id.clone());
                }
                if self.appimage_job.as_ref() == Some(&id) {
                    self.updates
                        .emit(updates::Input::Status(Some(updates::Status {
                            target: Target::AppImage { id },
                            text,
                            fraction,
                            cancellable: false,
                        })));
                }
            }
            Input::AppImageDetail { data, open } => {
                let on_page =
                    visible_tag(&self.navigation).as_deref() == Some(appimage_detail::TAG);
                match data {
                    Some(data) => {
                        self.appimage_detail
                            .emit(appimage_detail::Input::Show(data));
                        if open && !on_page {
                            self.navigation.push_by_tag(appimage_detail::TAG);
                        }
                    }
                    None if on_page => {
                        self.navigation.pop();
                    }
                    None => {}
                }
            }
            Input::AppImageUpdated { id, ok, toast } => {
                if !self.running_batch {
                    self.completed(&toast, true);
                }
                if self.appimage_job.as_ref() == Some(&id) {
                    self.appimage_job = None;
                    self.updates.emit(updates::Input::Status(None));
                    self.job_done(ok, &sender);
                }
            }
        }
        self.updates.emit(updates::Input::Busy(self.updates_busy()));
        self.updates.emit(updates::Input::Checking(self.checking));
        self.send_adding();
        self.sync_queue(root);
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Command,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match message {
            // Used only before the fresh catalog arrives.
            Command::Cached(generation, Some(catalog))
                if generation == self.generation && self.index.is_none() =>
            {
                let Catalog {
                    apps, index, stats, ..
                } = *catalog;
                self.set_stale(true);
                self.show_catalog(apps, index, stats);
                #[cfg(feature = "dev-screenshot")]
                if crate::screenshot::cache_only() {
                    self.screenshot_steps(widgets, &sender, root);
                }
            }
            Command::Cached(..) => {}
            Command::Loaded(generation, _) if generation != self.generation => {}
            Command::Loaded(_, catalog) => {
                let Catalog {
                    apps,
                    index,
                    errors,
                    pending,
                    config,
                    stats,
                    system_updates,
                } = *catalog;
                self.updates.emit(updates::Input::ClearFailures);
                for error in &errors {
                    if error.step != catalog::LoadStep::Catalog {
                        self.updates
                            .emit(updates::Input::Failure(error.format.display_name(), true));
                    }
                }
                self.system_updates = system_updates;
                self.send_system_updates();
                let now = std::time::SystemTime::now();
                for error in &errors {
                    eprintln!("atlas: {} {:?}: {}", error.format, error.step, error.error);
                    // The banner already says why there are no Flatpak apps.
                    let explained = self.flathub_missing
                        && error.format == PackageFormat::Flatpak
                        && error.step == catalog::LoadStep::Catalog;
                    if !explained {
                        self.toast(&present::load_error_toast(error, now));
                    }
                }
                self.set_stale(false);
                self.show_catalog(apps, index, stats);
                self.look_up_query(&sender);
                self.check_unused(false, &sender);
                if config.formats != self.config.formats || config.search != self.config.search {
                    // Settings changed while loading.
                    self.rebuild_index(&sender);
                }
                // After a reload the running operation may be among them.
                if self.running.is_none() {
                    self.resume(pending, &sender);
                }
                // Requests made while the catalog loaded can start now.
                self.pump(&sender);
                release_memory();
                #[cfg(feature = "dev-screenshot")]
                self.screenshot_steps(widgets, &sender, root);
            }
            Command::Indexed(generation, index) => {
                if generation == self.generation {
                    let mut index = index;
                    // Found by name while the index was built.
                    for app in self.apps.iter().skip(index.len()) {
                        index.push(app, &self.config.formats, &self.config.search);
                    }
                    self.index = Some(index);
                    self.refresh_results();
                    self.refresh_discover();
                    self.refresh_detail();
                    self.send_installed();
                }
                release_memory();
            }
            Command::Progress(progress) => {
                self.running_progress = Some(progress.clone());
                if let Some((running, _)) = &self.running
                    && running.operation == Operation::Update
                {
                    self.updates
                        .emit(updates::Input::Status(Some(updates::Status {
                            target: self.update_target(running),
                            text: present::progress_text(Operation::Update, Some(&progress)),
                            fraction: progress.fraction,
                            cancellable: present::can_cancel(running.format, Some(&progress)),
                        })));
                }
                self.detail.emit(detail::Input::Progress(progress));
            }
            Command::QuerySettled(query) => {
                if query == self.query
                    && let Some((name, backend)) = self.unlisted_name()
                {
                    let catalog = self.catalog;
                    sender.oneshot_command(async move {
                        Command::Named(catalog, Box::new(backend.find(&name).await))
                    });
                }
            }
            Command::Named(catalog, result) => match *result {
                Ok(Some(package)) if catalog == self.catalog => self.add_named(package),
                Ok(_) => {}
                Err(e) => eprintln!("atlas: looking for a package by name: {e}"),
            },
            Command::Reopen => {
                self.reopening = false;
                // Something may have started or the window closed meanwhile.
                if self.may_reopen(root) {
                    crate::reopen::request();
                    relm4::main_application().quit();
                }
            }
            Command::Finished(result) => {
                let ok = result.is_ok();
                self.outdated |= ok && crate::reopen::replaced();
                self.finish(result, &sender);
                self.send_lists();
                self.job_done(ok, &sender);
            }
            Command::CancelRefused(error) => {
                eprintln!("atlas: cancelling: {error}");
                self.toast(gettext("This step cannot be cancelled"));
            }
            Command::Unused(unused, offer) => self.set_unused(unused, offer, &sender),
            Command::UnusedRemoved(result) => {
                self.cleaning = false;
                match result {
                    Ok(()) => self.completed(gettext("Unused runtimes removed"), false),
                    Err(e) => {
                        eprintln!("atlas: removing unused runtimes: {e}");
                        self.completed(gettext("Unused runtimes could not be removed"), false);
                    }
                }
                self.check_unused(false, &sender);
                self.sync_installed(PackageFormat::Flatpak, &sender);
                self.pump(&sender);
            }
            Command::InstalledSynced(generation, format, result) => {
                if generation == self.generation
                    && self
                        .running
                        .as_ref()
                        .is_none_or(|(r, _)| r.format != format)
                {
                    let installed = result.map(|scan| {
                        self.updates.emit(updates::Input::Failure(
                            format.display_name(),
                            scan.system.is_err(),
                        ));
                        if let Ok(list) = scan.system {
                            self.set_system_updates(format, list);
                        }
                        scan.packages
                    });
                    if installed.is_err() {
                        self.updates
                            .emit(updates::Input::Failure(format.display_name(), true));
                    }
                    self.apply_installed(generation, format, installed, &sender);
                }
            }
            Command::FlathubMissing(missing) => self.flathub_missing = missing,
            Command::FlathubAdded(Ok(())) => {
                self.toast(gettext("Flathub is ready"));
                self.reload_catalog(&sender);
            }
            Command::FlathubAdded(Err(e)) => {
                eprintln!("atlas: adding Flathub: {e}");
                self.toast(gettext("Flathub could not be set up"));
                self.check_flathub(&sender);
            }
            Command::Launcher(launcher) => {
                self.detail.emit(detail::Input::Launcher(launcher));
            }
            Command::FileInspected(path, info) => match *info {
                Ok(info) => {
                    let name = info.name.clone();
                    let input = sender.input_sender().clone();
                    let file = path.clone();
                    package_file::confirm(Some(root.upcast_ref()), &info, &path, move |accepted| {
                        input.emit(Input::FileAnswered {
                            name: name.clone(),
                            path: file.clone(),
                            accepted,
                        });
                    });
                    if let Some(pending) = self.package_files.iter_mut().find(|d| d.path == path) {
                        pending.name.clone_from(&info.name);
                        pending.stage = package_file::Stage::Confirming;
                    }
                    // Unpacking a large package takes seconds; the dialog
                    // does not wait for it.
                    sender.oneshot_command(async move {
                        let icon = package_file::load_icon(&path, &info.name).await;
                        Command::FileIcon(path, icon)
                    });
                }
                Err(e) => {
                    self.package_files.retain(|d| d.path != path);
                    eprintln!("atlas: reading {}: {e}", path.display());
                    self.toast(&tr!(
                        "{0} is not a readable package",
                        present::file_label(&path)
                    ));
                }
            },
            Command::FileIcon(path, icon) => {
                let pending = self.package_files.iter_mut().find(|d| d.path == path);
                if let Some(pending) = pending {
                    pending.icon = icon;
                }
            }
            Command::Permissions(key, result) => {
                self.detail.emit(detail::Input::Permissions(key, result));
            }
            Command::Checked(generation, checked) => {
                self.apply_checked(generation, *checked, &sender)
            }
            Command::CheckFinished(generation, ids) => {
                self.checking = false;
                if let Some(ids) = ids
                    && generation == self.generation
                {
                    background::finish_check(
                        relm4::main_application().upcast_ref(),
                        &self.config,
                        ids,
                        root.is_visible() && root.is_active(),
                    );
                }
                if generation == self.generation && self.config.formats.only_verified {
                    self.rebuild_index(&sender);
                }
                self.pump(&sender);
            }
            Command::BackgroundMetadataRefreshed(format, result) => {
                self.report_refresh_failure(format, result);
            }
        }
        self.updates.emit(updates::Input::Busy(self.updates_busy()));
        self.updates.emit(updates::Input::Checking(self.checking));
        self.send_adding();
        self.sync_queue(root);
        self.reopen_when_idle(root, &sender);
        self.update_view(widgets, sender);
    }
}

#[cfg(feature = "dev-screenshot")]
impl AppModel {
    /// Opens the pages asked for by the screenshot variables, then saves the window.
    fn screenshot_steps(
        &self,
        widgets: &AppModelWidgets,
        sender: &ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        if crate::screenshot::updates() {
            sender.input(Input::ShowUpdates);
            if crate::screenshot::detail().is_some()
                && let Some(group) = self.system_targets().into_iter().find(Target::is_apt_group)
            {
                sender.input(Input::OpenTarget(group));
                crate::screenshot::schedule(root, std::time::Duration::from_secs(2));
                return;
            }
        }
        if crate::screenshot::installed() {
            sender.input(Input::ShowInstalled);
            if crate::screenshot::appimage_detail() {
                // The AppImage list loads in the background.
                let appimages = self.appimages.sender().clone();
                gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                    appimages.emit(appimages::Input::Open(0));
                });
                crate::screenshot::schedule(root, std::time::Duration::from_secs(4));
                return;
            }
            if crate::screenshot::detail().is_some()
                && let Some((_, package)) = catalog::installed(&self.apps, &self.config.formats)
                    .into_iter()
                    .find(|(_, p)| !p.format.is_native())
            {
                // Like a click on a row: the detail page opens on top.
                sender.input(Input::OpenTarget(Target::Store {
                    format: package.format,
                    id: package.id.clone(),
                }));
                crate::screenshot::schedule(root, std::time::Duration::from_secs(4));
                return;
            }
        }
        if let Some(category) = crate::screenshot::category() {
            sender.input(Input::ShowCategory(category));
        }
        if crate::screenshot::settings() {
            sender.input(Input::ShowPreferences);
        }
        if let Some(query) = crate::screenshot::query() {
            widgets.search_bar.set_search_mode(true);
            widgets.search_entry.set_text(&query);
        }
        if let Some(format) = crate::screenshot::detail() {
            // The search entry reports the query asynchronously.
            let input = sender.input_sender().clone();
            let detail = self.detail.sender().clone();
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
                input.emit(Input::Open(0));
                // After the page has received the app.
                gtk::glib::idle_add_local_once(move || {
                    if let Some(format) = format {
                        detail.emit(detail::Input::Select(format));
                    }
                    if let Some(fraction) = crate::screenshot::progress() {
                        detail.emit(detail::Input::FakeProgress(fraction));
                    }
                });
            });
        }
        crate::screenshot::schedule(root, std::time::Duration::from_secs(4));
    }
}

/// Ties the search bar to its header bar button and empties the entry when
/// the bar closes, so the discover tab shows its home content again.
fn connect_search_bar(bar: &gtk::SearchBar, button: &gtk::ToggleButton, entry: &gtk::SearchEntry) {
    bar.connect_entry(entry);
    bar.bind_property("search-mode-enabled", button, "active")
        .bidirectional()
        .sync_create()
        .build();
    let entry = entry.clone();
    bar.connect_search_mode_enabled_notify(move |bar| {
        if !bar.is_search_mode() {
            entry.set_text("");
        }
    });
}

/// On a narrow window the tabs move from the header bar to a bar at the
/// bottom; the header bar shows the window title instead.
fn add_narrow_breakpoint(
    window: &adw::ApplicationWindow,
    header: &adw::HeaderBar,
    switcher_bar: &adw::ViewSwitcherBar,
) {
    let condition = adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        550.0,
        adw::LengthUnit::Sp,
    );
    let breakpoint = adw::Breakpoint::new(condition);
    breakpoint.add_setter(switcher_bar, "reveal", Some(&true.to_value()));
    breakpoint.add_setter(
        header,
        "title-widget",
        Some(&None::<gtk::Widget>.to_value()),
    );
    window.add_breakpoint(breakpoint);
}

/// Opening the installed tab lists the AppImage folder again, which picks up
/// files copied there in the meantime.
fn connect_tab_changes(tabs: &adw::ViewStack, appimages: &relm4::Sender<appimages::Input>) {
    let appimages = appimages.clone();
    tabs.connect_visible_child_name_notify(move |tabs| {
        if tabs.visible_child_name().as_deref() == Some(INSTALLED_TAB) {
            appimages.emit(appimages::Input::Reload);
        }
    });
}

/// A click on the Discover tab, also when it is already shown with search
/// results, goes back to its home content: the search bar closes, which
/// clears the query. Searching itself switches to Discover without this.
fn connect_discover_home(switcher: &impl IsA<gtk::Widget>, search_bar: &gtk::SearchBar) {
    let gesture = gtk::GestureClick::new();
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let bar = search_bar.clone();
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        let picked = widget.pick(x, y, gtk::PickFlags::DEFAULT);
        if picked.as_ref().and_then(tab_button_index) == Some(0) {
            bar.set_search_mode(false);
        }
    });
    switcher.add_controller(gesture);
}

/// Position among the tab buttons of the switcher button holding `widget`;
/// the buttons follow the order of the tabs, Discover first.
fn tab_button_index(widget: &gtk::Widget) -> Option<usize> {
    let mut current = Some(widget.clone());
    let button = loop {
        let w = current?;
        if w.is::<gtk::ToggleButton>() {
            break w;
        }
        current = w.parent();
    };
    let mut index = 0;
    let mut sibling = button.prev_sibling();
    while let Some(w) = sibling {
        if w.is::<gtk::ToggleButton>() {
            index += 1;
        }
        sibling = w.prev_sibling();
    }
    Some(index)
}

/// Tag of the page on top. `NavigationView::visible_page_tag` needs libadwaita 1.7.
fn visible_tag(navigation: &adw::NavigationView) -> Option<gtk::glib::GString> {
    navigation.visible_page()?.tag()
}

/// Typing on the window opens the search bar, but only while the tabs are
/// visible; on the detail page it would change hidden results.
fn connect_key_capture(
    navigation: &adw::NavigationView,
    search_bar: &gtk::SearchBar,
    window: &adw::ApplicationWindow,
) {
    search_bar.set_key_capture_widget(Some(window));
    let bar = search_bar.clone();
    let window = window.downgrade();
    navigation.connect_visible_page_notify(move |navigation| {
        if visible_tag(navigation).as_deref() == Some(MAIN_TAG) {
            if let Some(window) = window.upgrade() {
                bar.set_key_capture_widget(Some(&window));
            }
        } else {
            bar.set_key_capture_widget(gtk::Widget::NONE);
        }
    });
}

/// Files dropped on the window are offered to the AppImage manager.
fn connect_file_drop(window: &adw::ApplicationWindow, sender: &ComponentSender<AppModel>) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let input = sender.input_sender().clone();
    target.connect_drop(move |_, value, _, _| {
        let Ok(list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let files: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
        if files.is_empty() {
            return false;
        }
        input.emit(Input::AddFiles(files));
        true
    });
    window.add_controller(target);
}

/// Application-wide actions and keyboard shortcuts.
fn register_actions(
    sender: &ComponentSender<AppModel>,
    navigation: &adw::NavigationView,
    search_bar: &gtk::SearchBar,
    search_entry: &gtk::SearchEntry,
) {
    let app = relm4::main_application();

    for (name, message) in [
        ("updates", (|| Input::ShowUpdates) as fn() -> Input),
        ("installed", || Input::ShowInstalled),
        ("scheduled-check", || Input::ScheduledCheck),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let input = sender.input_sender().clone();
        action.connect_activate(move |_, _| input.emit(message()));
        app.add_action(&action);
    }

    let about = gio::SimpleAction::new("about", None);
    let input = sender.input_sender().clone();
    about.connect_activate(move |_, _| input.emit(Input::ShowAbout));
    app.add_action(&about);

    let preferences = gio::SimpleAction::new("preferences", None);
    let input = sender.input_sender().clone();
    preferences.connect_activate(move |_, _| input.emit(Input::ShowPreferences));
    app.add_action(&preferences);
    app.set_accels_for_action("app.preferences", &["<Control>comma"]);

    let search = gio::SimpleAction::new("search", None);
    let (navigation, bar, entry) = (navigation.clone(), search_bar.clone(), search_entry.clone());
    search.connect_activate(move |_, _| {
        // The search bar belongs to the tabs page.
        navigation.pop_to_tag(MAIN_TAG);
        bar.set_search_mode(true);
        entry.grab_focus();
    });
    app.add_action(&search);
    app.set_accels_for_action("app.search", &["<Control>f"]);

    let quit = gio::SimpleAction::new("quit", None);
    let weak_app = app.downgrade();
    quit.connect_activate(move |_, _| {
        let Some(app) = weak_app.upgrade() else {
            return;
        };
        // Hide while work remains, including on Ctrl+Q.
        match app.active_window() {
            Some(window) => window.close(),
            None => app.quit(),
        }
    });
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
}

/// Icon of the APT and RPM "System Updates" row (bundled, see `data/icons`).
const SYSTEM_UPDATES_ICON: &str = "io.github.grosseisberg.Atlas.system-updates";
/// Icon of a snap system component (core, snapd, …).
const SNAP_CORE_ICON: &str = "io.github.grosseisberg.Atlas.snap-core";

/// Display name and icon of a Flatpak runtime: the well-known platforms get
/// a name, every runtime a coloured tile by its family.
fn flatpak_runtime(id: &str) -> (&str, &'static str) {
    let name = match id {
        "org.gnome.Platform" => "GNOME Platform",
        "org.freedesktop.Platform" => "Freedesktop Platform",
        "org.kde.Platform" => "KDE Platform",
        id => id,
    };
    let icon = if id.starts_with("org.gnome.") {
        "io.github.grosseisberg.Atlas.platform-gnome"
    } else if id.starts_with("org.freedesktop.") {
        "io.github.grosseisberg.Atlas.platform-freedesktop"
    } else {
        "io.github.grosseisberg.Atlas.platform-generic"
    };
    (name, icon)
}

fn about_dialog() -> adw::AboutDialog {
    let dialog = adw::AboutDialog::builder()
        .application_name("Atlas")
        .application_icon(crate::APP_ID)
        .version(atlas_core::VERSION)
        .comments(gettext(
            "A minimalist app store for Flatpak, Snap and your distribution's packages, with an AppImage manager",
        ))
        .website("https://github.com/grosseisberg/atlas")
        .issue_url("https://github.com/grosseisberg/atlas/issues")
        .developer_name("Grosseisberg")
        .copyright("© 2026–2027 Grosseisberg and Atlas contributors")
        .license_type(gtk::License::Gpl30)
        .build();
    // Only the packages carry this file; a source build has no such section.
    if Path::new(THIRD_PARTY_LICENSES).exists() {
        let link = format!("<a href=\"file://{THIRD_PARTY_LICENSES}\">{THIRD_PARTY_LICENSES}</a>");
        dialog.add_legal_section(
            gettext("Open Source Libraries"),
            None,
            gtk::License::Custom,
            Some(&tr!(
                "Atlas is built with open source libraries. Their licenses are in {0}",
                link
            )),
        );
    }
    if let Some(notes) = release_notes() {
        dialog.set_release_notes_version(atlas_core::VERSION);
        dialog.set_release_notes(&notes);
    }
    dialog
}

/// Written by `scripts/third-party-licenses.py` when a package is built.
const THIRD_PARTY_LICENSES: &str = "/usr/share/doc/atlas/third-party-licenses.txt";

/// The release notes of this version, from the bundled metainfo file.
fn release_notes() -> Option<String> {
    atlas_core::whats_new::release_notes(METAINFO, atlas_core::VERSION)
}

const METAINFO: &str = include_str!("../data/io.github.grosseisberg.Atlas.metainfo.xml");

/// Creates the AppImage manager; `None` (logged) when it cannot work.
pub(crate) fn create_appimage_manager(config: &Config) -> Option<Arc<AppImageManager>> {
    match AppImageManager::new(&config.appimage) {
        Ok(manager) => Some(Arc::new(manager)),
        Err(e) => {
            eprintln!("atlas: AppImage manager: {e}");
            None
        }
    }
}

/// Queue and cancel target of the install job of a package file.
fn file_target(pending: &package_file::Pending) -> Target {
    Target::Store {
        format: pending.format,
        id: pending.id(),
    }
}

/// Returns what a load left free to the system, once the lists built from
/// the new catalog have settled.
fn release_memory() {
    gtk::glib::timeout_add_local_once(RELEASE_DELAY, || {
        relm4::spawn_blocking(atlas_core::memory::release);
    });
}

/// Loads every backend and builds the search index (runs off the main thread).
async fn load_catalog(
    backends: Vec<Arc<dyn Backend>>,
    config: Config,
    cache: Option<CatalogCache>,
) -> Catalog {
    let (loaded, stats) = store::load(&backends, &config, cache.as_ref()).await;
    let index = timing::timed_sync("search index", || {
        SearchIndex::build(&loaded.apps, &config.formats, &config.search)
    });
    let mut pending = Vec::new();
    let mut system_updates = loaded.system_updates;
    system_updates.sort_by_key(|(format, _)| format.display_name());
    for backend in &backends {
        let format = backend.format();
        match timing::timed(format!("{format} pending"), backend.pending()).await {
            Ok(list) => pending.extend(list.into_iter().map(|(id, op)| (format, id, op))),
            Err(e) => eprintln!("atlas: {format} pending operations: {e}"),
        }
    }
    Catalog {
        apps: loaded.apps,
        index,
        errors: loaded.errors,
        pending,
        config,
        stats: stats.map(Arc::new),
        system_updates,
    }
}

/// Builds the catalog and search index from the cache, without asking any
/// backend; `None` when nothing is cached.
fn load_cached_catalog(cache: &CatalogCache, config: Config) -> Option<Catalog> {
    let (loaded, stats) = store::load_cached(cache, &config)?;
    let index = SearchIndex::build(&loaded.apps, &config.formats, &config.search);
    Some(Catalog {
        apps: loaded.apps,
        index,
        errors: Vec::new(),
        pending: Vec::new(),
        config,
        stats: stats.map(Arc::new),
        // Checked with the fresh catalog only.
        system_updates: Vec::new(),
    })
}

/// Sets the window color scheme; `System` follows the desktop preference.
fn apply_theme(theme: Theme) {
    let scheme = match theme {
        Theme::System => adw::ColorScheme::Default,
        Theme::Light => adw::ColorScheme::ForceLight,
        Theme::Dark => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(scheme);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every release ships its notes: add a `<release>` with a description to
    /// the metainfo file when bumping the version.
    #[test]
    fn this_version_has_release_notes() {
        assert!(
            release_notes().is_some(),
            "no notes for {}",
            atlas_core::VERSION
        );
    }

    #[test]
    fn flatpak_runtimes_get_a_name_and_a_tile() {
        assert_eq!(
            flatpak_runtime("org.gnome.Platform"),
            (
                "GNOME Platform",
                "io.github.grosseisberg.Atlas.platform-gnome"
            )
        );
        assert_eq!(
            flatpak_runtime("org.freedesktop.Platform.GL.default"),
            (
                "org.freedesktop.Platform.GL.default",
                "io.github.grosseisberg.Atlas.platform-freedesktop"
            )
        );
        assert_eq!(
            flatpak_runtime("org.kde.Platform").1,
            "io.github.grosseisberg.Atlas.platform-generic"
        );
    }

    /// Times a fresh load like the window does, with the real backends and
    /// catalog cache:
    /// `ATLAS_TIMING=1 cargo test -p atlas-gtk --release live_fresh_load -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs flatpak, snapd, APT and network access; writes the catalog cache"]
    async fn live_fresh_load() {
        let config = Config::default();
        let backends = store::create_backends(&config);
        let cache = CatalogCache::new().ok();
        let start = std::time::Instant::now();
        let catalog = load_catalog(backends, config, cache).await;
        println!("{} apps in {:?}", catalog.apps.len(), start.elapsed());
    }
}
