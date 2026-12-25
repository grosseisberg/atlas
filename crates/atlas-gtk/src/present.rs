//! Toolkit-free presentation logic: turns core data into what the widgets show.

use atlas_core::i18n::{count_text, gettext, pgettext, tr};

use atlas_core::appimage::ManagedApp;
use atlas_core::backends::{Progress, ProgressStage};
use atlas_core::config::FormatsConfig;
use atlas_core::discover::{Category, Discover};
use atlas_core::model::{App, Icon, InstallState, Package, PackageFormat, Screenshot};
use atlas_core::operation::Operation;
use atlas_core::search::Query;
pub use atlas_core::text::{
    arch_name, arch_note, cancelled_toast, delta_toast, file_label, format_size, home_relative,
    integrate_body, load_error_toast, metadata_refresh_toast, newer_version_hint, operation_toast,
    progress_text, removal_impact_text, state_text, system_subtitle, unused_list, unused_summary,
    unused_toast, update_all_toast, update_versions, updated_toast, with_progress,
};

/// Data shown by one search result row.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultData {
    pub name: String,
    pub summary: String,
    /// Available formats, most preferred first.
    pub formats: Vec<PackageFormat>,
    pub installed: bool,
    pub icon: Option<Icon>,
    /// First image the detail page shows (see [`DetailData::screenshots`]),
    /// loaded early while the pointer rests on the row.
    pub screenshot: Option<Screenshot>,
}

impl ResultData {
    /// Builds row data for `app`, ordering formats by priority and leaving
    /// out packages the store does not show ([`FormatsConfig::shows`]).
    pub fn from_app(app: &App, formats: &FormatsConfig) -> Self {
        Self::from_app_for(app, formats, None)
    }

    /// Like [`Self::from_app`], but `first` (a search format filter) leads
    /// the formats when offered.
    pub fn from_app_for(app: &App, formats: &FormatsConfig, first: Option<PackageFormat>) -> Self {
        let mut packages = formats.offered(app);
        if let Some(first) = first {
            packages.sort_by_key(|p| p.format != first);
        }
        let icon = first_icon(&packages);
        Self {
            name: app.name.clone(),
            summary: app.summary.clone(),
            formats: packages.iter().map(|p| p.format).collect(),
            installed: packages.iter().any(|p| p.state.is_installed()),
            icon,
            screenshot: packages.iter().find_map(|p| p.screenshots.first()).cloned(),
        }
    }
}

/// The icon of the most preferred package that has one.
fn first_icon(packages: &[&Package]) -> Option<Icon> {
    packages.iter().find_map(|p| p.icon.clone())
}

/// Apps shown in each row of the discover page.
pub const DISCOVER_CARDS: usize = 6;

/// One row of the discover page.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverSection {
    pub title: &'static str,
    /// Set for category rows, which link to the whole category.
    pub category: Option<Category>,
    /// App index and card data, best first.
    pub cards: Vec<(usize, ResultData)>,
}

/// Rows of the discover page: editor picks, popular and trending apps, then
/// one row per category. Empty rows are left out.
pub fn discover_sections(
    discover: &Discover,
    apps: &[App],
    formats: &FormatsConfig,
) -> Vec<DiscoverSection> {
    // Each app is shown once, in the first row that has it.
    let mut shown = std::collections::HashSet::new();
    let mut cards = |list: &[usize]| -> Vec<(usize, ResultData)> {
        let picked: Vec<usize> = list
            .iter()
            .copied()
            .filter(|&i| i < apps.len() && !shown.contains(&i))
            .take(DISCOVER_CARDS)
            .collect();
        shown.extend(picked.iter().copied());
        picked
            .into_iter()
            .map(|i| (i, ResultData::from_app(&apps[i], formats)))
            .collect()
    };
    let showcase = [
        (gettext("Editors’ Picks"), &discover.picks),
        (gettext("Popular"), &discover.popular),
        (gettext("Trending"), &discover.trending),
    ]
    .map(|(title, list)| (title, None, list.as_slice()));
    let shelves = discover.shelves.iter().map(|shelf| {
        (
            shelf.category.display_name(),
            Some(shelf.category),
            &shelf.apps[..],
        )
    });
    showcase
        .into_iter()
        .chain(shelves)
        .map(|(title, category, list)| DiscoverSection {
            title,
            category,
            cards: cards(list),
        })
        .filter(|section| !section.cards.is_empty())
        .collect()
}

/// Symbolic icon of a discover category.
pub fn category_icon(category: Category) -> &'static str {
    match category {
        Category::AudioVideo => "applications-multimedia-symbolic",
        Category::Development => "applications-engineering-symbolic",
        Category::Education => "accessories-dictionary-symbolic",
        Category::Game => "input-gaming-symbolic",
        Category::Graphics => "applications-graphics-symbolic",
        Category::Network => "web-browser-symbolic",
        Category::Office => "x-office-document-symbolic",
        Category::Science => "applications-science-symbolic",
        Category::System => "applications-system-symbolic",
        Category::Utility => "applications-utilities-symbolic",
    }
}

/// Data shown by the app detail page.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailData {
    pub name: String,
    pub icon: Option<Icon>,
    /// Packages the store shows, most preferred first.
    pub packages: Vec<Package>,
}

impl DetailData {
    /// Builds detail data for `app`; see [`ResultData::from_app`] for the rules.
    pub fn from_app(app: &App, formats: &FormatsConfig) -> Self {
        let packages = formats.offered(app);
        Self {
            name: app.name.clone(),
            icon: first_icon(&packages),
            packages: packages.into_iter().cloned().collect(),
        }
    }

    /// Format selected when the page opens: the most preferred installed one,
    /// else the most preferred one (ADR-060).
    pub fn default_format(&self) -> Option<PackageFormat> {
        self.packages
            .iter()
            .find(|p| p.state.is_installed())
            .or_else(|| self.packages.first())
            .map(|p| p.format)
    }

    /// Offered formats, most preferred first.
    pub fn formats(&self) -> impl Iterator<Item = PackageFormat> + '_ {
        self.packages.iter().map(|p| p.format)
    }

    /// Package for `format`, if offered.
    pub fn package(&self, format: PackageFormat) -> Option<&Package> {
        self.packages.iter().find(|p| p.format == format)
    }

    /// A package of another format with a newer version than `selected`'s,
    /// shown as a hint and asked about before installing (ADR-030).
    pub fn newer_alternative(&self, selected: PackageFormat) -> Option<&Package> {
        atlas_core::version::newer_alternative(&self.packages, selected)
    }

    /// Screenshots of the `selected` package; when it has none, those of the
    /// first offered package that has some (it is the same app).
    pub fn screenshots(&self, selected: Option<PackageFormat>) -> &[Screenshot] {
        selected
            .and_then(|f| self.package(f))
            .map(|p| p.screenshots.as_slice())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.packages
                    .iter()
                    .map(|p| p.screenshots.as_slice())
                    .find(|s| !s.is_empty())
            })
            .unwrap_or_default()
    }
}

/// Button label of an operation.
pub fn operation_label(operation: Operation) -> &'static str {
    match operation {
        Operation::Install => gettext("Install"),
        Operation::Update => gettext("Update"),
        Operation::Remove => gettext("Remove"),
    }
}

/// Install and Update are the suggested (accented) actions.
pub fn is_suggested(operation: Operation) -> bool {
    matches!(operation, Operation::Install | Operation::Update)
}

/// What happens to a file being added (ADR-052).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AddingStage<'a> {
    /// Read for its confirmation dialog.
    Reading,
    /// The confirmation dialog is open.
    Confirming,
    /// Waits for its turn in the operation queue.
    Waiting,
    /// A `.deb` file is installed.
    Installing(Option<&'a Progress>),
    /// An AppImage is moved (or copied) into place and added to the menu.
    Adding(Option<&'a Progress>),
}

/// Status line of a file being added.
pub fn adding_text(stage: AddingStage<'_>) -> String {
    match stage {
        AddingStage::Reading => gettext("Reading…").to_owned(),
        AddingStage::Confirming => gettext("Waiting for confirmation…").to_owned(),
        AddingStage::Waiting => gettext("Waiting…").to_owned(),
        AddingStage::Installing(progress) => progress_text(Operation::Install, progress),
        AddingStage::Adding(progress) => with_progress(gettext("Adding"), progress),
    }
}

/// Toast shown when Atlas attaches to an operation started before it was opened.
pub fn resume_toast(operation: Operation, name: &str) -> String {
    match operation {
        Operation::Install => tr!("Installing {0} continues", name),
        Operation::Update => tr!("Updating {0} continues", name),
        Operation::Remove => tr!("Removing {0} continues", name),
    }
}

/// The package sources Atlas loads; `native` is the distribution's format.
pub fn sources_text(formats: &[PackageFormat]) -> String {
    match formats {
        [PackageFormat::Flatpak, PackageFormat::Snap, format] => {
            tr!("Flatpak, Snap and {0}", format)
        }
        [PackageFormat::Flatpak, PackageFormat::Snap] => gettext("Flatpak and Snap").to_owned(),
        _ => formats
            .iter()
            .map(|f| f.display_name())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Whether the running operation can be cancelled now: APT and RPM cannot
/// once packages are being changed (PackageKit refuses then), everything else can.
pub fn can_cancel(format: PackageFormat, progress: Option<&Progress>) -> bool {
    !(format.is_native()
        && progress.is_some_and(|p| {
            matches!(
                p.stage,
                ProgressStage::Installing | ProgressStage::Finishing
            )
        }))
}

/// Text on the detail page while the operation waits; `position` counts
/// from 1 (next to run).
pub fn queued_text(operation: Operation, position: usize) -> String {
    let verb = match operation {
        Operation::Install => pgettext("queue", "Install"),
        Operation::Update => pgettext("queue", "Update"),
        Operation::Remove => gettext("Removal"),
    };
    if position <= 1 {
        tr!("{0} waits for the running operation", verb)
    } else {
        tr!("{0} waits · {1} in line", verb, position)
    }
}

/// Body of the dialog shown before installing an outdated format.
pub fn newer_version_body(selected: &Package, newer: &Package) -> String {
    tr!(
        "{0} offers version {1}, {2} only {3}.",
        newer.format.display_name(),
        newer.version.as_deref().unwrap_or_default(),
        selected.format.display_name(),
        selected.version.as_deref().unwrap_or_default()
    )
}

/// A labelled value in the detail page's information list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub label: &'static str,
    pub value: String,
}

/// Information rows for a package; empty fields are left out.
pub fn facts(package: &Package) -> Vec<Fact> {
    let mut facts = Vec::new();
    let mut push = |label, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            facts.push(Fact { label, value });
        }
    };
    push(gettext("Version"), package.version.clone());
    push(gettext("License"), package.license.clone());
    push(
        gettext("Download Size"),
        package.download_size.map(format_size),
    );
    push(gettext("Categories"), Some(package.categories.join(", ")));
    push(gettext("Package"), Some(package.id.clone()));
    facts
}

/// Homepage link, if it is a web URL that is safe to open.
pub fn web_link(package: &Package) -> Option<&str> {
    let url = package.homepage.as_deref()?.trim();
    is_web_url(url).then_some(url)
}

pub fn is_web_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Which page of the main view is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// No package format is installed and switched on.
    NoSources,
    Loading,
    Welcome,
    NoResults,
    Results,
}

impl Page {
    /// Picks the page from the usable formats, the loading state, the query
    /// and the result count.
    pub fn select(sources: bool, loaded: bool, query: &str, results: usize) -> Self {
        if !sources {
            Self::NoSources
        } else if !loaded {
            Self::Loading
        } else if Query::parse(query).text.is_empty() {
            Self::Welcome
        } else if results == 0 {
            Self::NoResults
        } else {
            Self::Results
        }
    }

    /// Child name in the view stack.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoSources => "no-sources",
            Self::Loading => "loading",
            Self::Welcome => "welcome",
            Self::NoResults => "no-results",
            Self::Results => "results",
        }
    }
}

/// Second line of an AppImage row: version, size and state.
/// `update` is `Some` when an update is available, with its version if known.
pub fn appimage_subtitle(
    app: &ManagedApp,
    update: Option<Option<&str>>,
    busy: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    match (app.version.as_deref(), update.flatten()) {
        (Some(old), Some(new)) if old != new => parts.push(format!("{old} → {new}")),
        (Some(old), _) => parts.push(old.to_owned()),
        (None, _) => {}
    }
    parts.push(format_size(app.size));
    let state = match busy {
        Some(status) => Some(status.to_owned()),
        None if update.is_some() => Some(gettext("Update available").to_owned()),
        None if app.id.is_none() && app.external => {
            Some(gettext("Added by another app").to_owned())
        }
        None if app.id.is_none() => Some(gettext("Not in the app menu").to_owned()),
        None => None,
    };
    parts.extend(state);
    parts.join(" · ")
}

/// Title and subtitle of the row that tells what the update information
/// inside an AppImage points to.
pub fn builtin_update_row(info: Option<&str>) -> (String, &'static str) {
    let pick = gettext("Choose GitHub or a direct address to get updates");
    let parts: Vec<&str> = info.unwrap_or_default().split('|').collect();
    match parts.as_slice() {
        ["gh-releases-zsync", owner, repo, ..] => (
            format!("GitHub · {owner}/{repo}"),
            gettext("Added to the file by the developer"),
        ),
        ["zsync", url] => (
            url.split('/').nth(2).unwrap_or(url).to_owned(),
            gettext("Added to the file by the developer"),
        ),
        [kind, ..] if !kind.is_empty() => (tr!("{0} (not supported)", kind), pick),
        _ => (gettext("No update information").to_owned(), pick),
    }
}

/// Subtitle of the environment variables row.
pub fn env_count(count: usize) -> String {
    if count == 0 {
        gettext("None").into()
    } else {
        count_text("{n} variable", "{n} variables", count as u64)
    }
}

/// Status text while an AppImage update runs.
pub fn appimage_progress(progress: &Progress) -> String {
    progress_text(Operation::Update, Some(progress))
}

/// Second line of a row on the installed page: the installed version, and
/// whether an update is available.
pub fn installed_subtitle(state: &InstallState) -> String {
    match state {
        InstallState::NotInstalled => String::new(),
        InstallState::Installed { version } => version.clone().unwrap_or_default(),
        InstallState::UpdateAvailable {
            installed: Some(v), ..
        } => tr!("{0} · Update available", v),
        InstallState::UpdateAvailable {
            installed: None, ..
        } => gettext("Update available").to_owned(),
    }
}

/// Heading of the app list on the installed tab.
pub fn apps_heading(count: usize) -> String {
    match count {
        0 => gettext("Apps").to_owned(),
        n => tr!("Apps ({0})", n),
    }
}

/// Description of the "everything is up to date" page.
pub fn up_to_date_description(checking: bool) -> &'static str {
    if checking {
        gettext("Checking for updates…")
    } else {
        gettext("Apps, system components and your AppImages")
    }
}

/// Heading above the lists of the updates tab.
pub fn updates_heading(count: usize) -> String {
    count_text(
        "{n} Update Available",
        "{n} Updates Available",
        count as u64,
    )
}

/// Progress of one image download of a screenshot page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Load {
    #[default]
    Idle,
    Loading,
    Done,
}

/// What a screenshot page should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotStep {
    /// Load the detail page sized image.
    Small,
    /// Load the original image.
    Original,
    /// Wait for the running load.
    Busy,
    /// Everything wanted is loaded (or failed).
    Ready,
}

/// Loading state of a screenshot page: the detail page sized image always
/// comes first (it is usually cached), the original only for the current page
/// of the full-size viewer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenshotLoad {
    pub small: Load,
    pub original: Load,
    /// The screenshot has an original different from the small image.
    pub has_original: bool,
    /// The page is, or was, the current page of the viewer.
    pub want_original: bool,
    /// An image is on screen.
    pub shown: bool,
}

impl ScreenshotLoad {
    pub fn next(&self) -> ScreenshotStep {
        match self.small {
            Load::Idle => ScreenshotStep::Small,
            Load::Loading => ScreenshotStep::Busy,
            Load::Done if !(self.want_original && self.has_original) => ScreenshotStep::Ready,
            Load::Done => match self.original {
                Load::Idle => ScreenshotStep::Original,
                Load::Loading => ScreenshotStep::Busy,
                Load::Done => ScreenshotStep::Ready,
            },
        }
    }

    /// No image could be shown and none is on its way.
    pub fn failed(&self) -> bool {
        !self.shown && self.next() == ScreenshotStep::Ready
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_subtitle_lists_runtimes() {
        let update = |branch: &str, version: Option<&str>| atlas_core::model::SystemUpdate {
            update_id: String::new(),
            packages: vec![],
            id: "org.gnome.Platform".into(),
            branch: branch.into(),
            version: version.map(str::to_owned),
        };
        assert_eq!(super::system_subtitle(&update("50", None)), "Runtime 50");
        assert_eq!(
            super::system_subtitle(&update("26.08", Some("1.100.1"))),
            "Runtime 26.08 · 1.100.1"
        );
        assert_eq!(super::system_subtitle(&update("", None)), "Runtime");
    }

    use super::*;
    use atlas_core::AtlasError;
    use atlas_core::appimage::{Preview, UpdateStats};
    use atlas_core::catalog::{LoadError, LoadStep};
    use atlas_core::model::UnusedComponent;
    use atlas_core::text::age_text;
    use std::path::Path;
    use std::time::Duration;
    use std::time::SystemTime;

    use PackageFormat::{Flatpak, Snap};

    fn app(formats: &[PackageFormat]) -> App {
        let mut packages = formats.iter().map(|f| {
            let mut p = Package::new(*f, f.as_str(), "Editor");
            p.icon = Some(Icon::Themed(f.as_str().into()));
            p
        });
        let mut app = App::from_package(packages.next().unwrap());
        app.packages.extend(packages);
        app
    }

    /// Snap preferred, Flatpak the only enabled format.
    fn flatpak_only() -> FormatsConfig {
        FormatsConfig {
            priority: vec![Snap, Flatpak],
            disabled: vec![Snap],
            only_verified: false,
        }
    }

    fn snap_first() -> FormatsConfig {
        FormatsConfig {
            priority: vec![Snap, Flatpak],
            ..FormatsConfig::default()
        }
    }

    #[test]
    fn discover_sections_skip_empty_rows_and_limit_cards() {
        use atlas_core::discover::Shelf;
        let apps: Vec<App> = (0..8).map(|_| app(&[Flatpak])).collect();
        let discover = Discover {
            picks: vec![1],
            popular: (0..8).collect(),
            trending: vec![1],
            shelves: vec![Shelf {
                category: Category::Game,
                apps: vec![1, 99, 7],
            }],
        };
        let sections = discover_sections(&discover, &apps, &FormatsConfig::default());
        let titles: Vec<_> = sections.iter().map(|s| s.title).collect();
        assert_eq!(titles, ["Editors’ Picks", "Popular", "Games"]);
        let ids = |i: usize| -> Vec<usize> { sections[i].cards.iter().map(|(a, _)| *a).collect() };
        // Each app appears once; the picked app is left out of later rows.
        assert_eq!(ids(1), [0, 2, 3, 4, 5, 6]);
        assert_eq!(sections[1].category, None);
        // Shown apps and indices outside the app list are skipped.
        assert_eq!(ids(2), [7]);
        assert_eq!(sections[2].category, Some(Category::Game));
    }

    #[test]
    fn formats_follow_priority_and_skip_disabled() {
        let app = app(&[Flatpak, Snap]);
        let data = ResultData::from_app(&app, &flatpak_only());
        assert_eq!(data.formats, [Flatpak]);
        assert_eq!(data.icon, Some(Icon::Themed("flatpak".into())));
        assert!(!data.installed);
    }

    #[test]
    fn installed_format_is_selected_before_the_preferred_one() {
        let installed = || InstallState::Installed { version: None };
        let mut app = app(&[Flatpak, Snap]);
        let default = |app: &App, formats: FormatsConfig| {
            DetailData::from_app(app, &formats).default_format()
        };
        assert_eq!(default(&app, snap_first()), Some(Snap));

        app.packages[0].state = installed();
        let data = DetailData::from_app(&app, &snap_first());
        assert_eq!(data.default_format(), Some(Flatpak));
        // The order of the format buttons stays the configured one.
        assert_eq!(data.formats().collect::<Vec<_>>(), [Snap, Flatpak]);

        app.packages[1].state = installed();
        assert_eq!(default(&app, snap_first()), Some(Snap));

        // A disabled format is not selected, even if it is installed.
        app.packages[0].state = InstallState::NotInstalled;
        assert_eq!(default(&app, flatpak_only()), Some(Flatpak));
    }

    #[test]
    fn only_verified_keeps_verified_and_installed_packages() {
        let mut app = app(&[Flatpak, Snap]);
        app.packages[1].verified = true;
        let formats = FormatsConfig {
            only_verified: true,
            ..FormatsConfig::default()
        };
        let data = DetailData::from_app(&app, &formats);
        assert_eq!(data.formats().collect::<Vec<_>>(), [Snap]);
        assert_eq!(data.default_format(), Some(Snap));

        app.packages[0].state = InstallState::Installed { version: None };
        let data = ResultData::from_app(&app, &formats);
        assert_eq!(data.formats, [Flatpak, Snap]);
    }

    #[test]
    fn icon_falls_back_and_installed_is_detected() {
        let mut app = app(&[Flatpak, Snap]);
        app.packages[1].icon = None;
        app.packages[0].state = InstallState::Installed { version: None };
        let data = ResultData::from_app(&app, &snap_first());
        assert_eq!(data.icon, Some(Icon::Themed("flatpak".into())));
        assert!(data.installed);
    }

    #[test]
    fn format_filter_leads_the_row() {
        let app = app(&[Flatpak, Snap]);
        let data = ResultData::from_app_for(&app, &FormatsConfig::default(), Some(Snap));
        assert_eq!(data.formats, [Snap, Flatpak]);
        let data =
            ResultData::from_app_for(&app, &FormatsConfig::default(), Some(PackageFormat::Apt));
        assert_eq!(data.formats, [Flatpak, Snap]);
    }

    #[test]
    fn page_selection() {
        assert_eq!(Page::select(false, true, "fire", 3), Page::NoSources);
        assert_eq!(Page::select(true, false, "fire", 3), Page::Loading);
        assert_eq!(Page::select(true, true, "  ", 3), Page::Welcome);
        assert_eq!(Page::select(true, true, "apt: ", 0), Page::Welcome);
        assert_eq!(Page::select(true, true, "fire", 0), Page::NoResults);
        assert_eq!(Page::select(true, true, "fire", 3), Page::Results);
    }

    #[test]
    fn updated_toasts() {
        assert_eq!(
            updated_toast("Cool", Some("1.3")),
            "Cool was updated to 1.3"
        );
        assert_eq!(updated_toast("Cool", None), "Cool was updated");
        let stats = |downloaded, reused| UpdateStats { downloaded, reused };
        assert_eq!(
            delta_toast("Cool was updated".into(), &stats(5_000_000, 0)),
            "Cool was updated"
        );
        assert_eq!(
            delta_toast("Cool was updated".into(), &stats(2_500_000, 2_500_000)),
            format!(
                "Cool was updated · {} downloaded, {} reused",
                format_size(2_500_000),
                format_size(2_500_000)
            )
        );
    }

    #[test]
    fn sources() {
        use PackageFormat::{Apt, Flatpak};
        assert_eq!(sources_text(&[Flatpak, Snap, Apt]), "Flatpak, Snap and APT");
        assert_eq!(sources_text(&[Flatpak, Snap]), "Flatpak and Snap");
        assert_eq!(sources_text(&[Snap, Apt]), "Snap, APT");
        assert_eq!(sources_text(&[Apt]), "APT");
    }

    #[test]
    fn error_toasts() {
        let error = LoadError {
            format: Snap,
            step: LoadStep::Catalog,
            error: AtlasError::BackendUnavailable(Snap),
            cached: None,
        };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            load_error_toast(&error, now),
            "Snap catalog could not be loaded"
        );
        let error = LoadError {
            cached: Some(now - Duration::from_secs(3 * 3_600 + 5)),
            ..error
        };
        assert_eq!(
            load_error_toast(&error, now),
            "Snap catalog could not be loaded, showing the copy from 3 hours ago"
        );
    }

    #[test]
    fn ages() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let ago = |secs| age_text(now - Duration::from_secs(secs), now);
        assert_eq!(ago(10), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(59 * 60), "59 minutes ago");
        assert_eq!(ago(3_600), "1 hour ago");
        assert_eq!(ago(2 * 86_400 + 7), "2 days ago");
        // A clock that went backwards is not "in the future".
        assert_eq!(age_text(now + Duration::from_secs(99), now), "just now");
    }

    fn managed(id: Option<&str>, external: bool) -> ManagedApp {
        ManagedApp {
            id: id.map(Into::into),
            name: "Cool".into(),
            summary: String::new(),
            version: Some("1.2".into()),
            file: "/home/u/AppImages/cool.AppImage".into(),
            icon: None,
            desktop_file: None,
            size: 2_500_000,
            updatable: true,
            builtin_update: None,
            update_source: None,
            external,
            arch: Some("x86_64".into()),
            launch: Default::default(),
        }
    }

    #[test]
    fn architectures() {
        assert_eq!(arch_name("aarch64"), "ARM64");
        assert_eq!(arch_name("arm"), "ARM (32-bit)");
        assert_eq!(arch_note(None), None);
        assert_eq!(arch_note(Some(std::env::consts::ARCH)), None);
        let other = if std::env::consts::ARCH == "aarch64" {
            "x86_64"
        } else {
            "aarch64"
        };
        let note = arch_note(Some(other)).unwrap();
        assert!(
            note.starts_with(&format!("Made for {} computers", arch_name(other))),
            "{note}"
        );
        assert_eq!(env_count(0), "None");
        assert_eq!(env_count(2), "2 variables");
    }

    #[test]
    fn builtin_update_rows() {
        let pick = "Choose GitHub or a direct address to get updates";
        assert_eq!(
            builtin_update_row(None),
            ("No update information".into(), pick)
        );
        assert_eq!(
            builtin_update_row(Some("gh-releases-zsync|jane|cool|latest|*.zsync")),
            (
                "GitHub · jane/cool".into(),
                "Added to the file by the developer"
            )
        );
        assert_eq!(
            builtin_update_row(Some("zsync|https://dl.x.org/a.zsync")).0,
            "dl.x.org"
        );
        assert_eq!(
            builtin_update_row(Some("pling-v1-zsync|1|x")),
            ("pling-v1-zsync (not supported)".into(), pick)
        );
    }

    #[test]
    fn appimage_subtitles() {
        let size = format_size(2_500_000);
        let integrated = managed(Some("cool"), false);
        assert_eq!(
            appimage_subtitle(&integrated, None, None),
            format!("1.2 · {size}")
        );
        assert_eq!(
            appimage_subtitle(&integrated, Some(None), None),
            format!("1.2 · {size} · Update available")
        );
        assert_eq!(
            appimage_subtitle(&integrated, Some(Some("1.3")), None),
            format!("1.2 → 1.3 · {size} · Update available")
        );
        assert_eq!(
            appimage_subtitle(&integrated, Some(Some("1.3")), Some("Downloading… 5%")),
            format!("1.2 → 1.3 · {size} · Downloading… 5%")
        );
        assert!(
            appimage_subtitle(&managed(None, true), None, None).ends_with("Added by another app")
        );
        let mut loose = managed(None, false);
        loose.version = None;
        assert_eq!(
            appimage_subtitle(&loose, None, None),
            format!("{size} · Not in the app menu")
        );
    }

    #[test]
    fn integrate_texts() {
        let preview = Preview {
            file: "/tmp/cool.AppImage".into(),
            id: "cool".into(),
            name: "Cool".into(),
            summary: "Does cool things".into(),
            version: Some("2.0".into()),
            icon: None,
            size: 1000,
            updatable: false,
            replaces: true,
            limited: false,
            arch: Some(std::env::consts::ARCH.into()),
        };
        assert!(integrate_body(&preview, "~/AppImages", true).contains("\n\nIt will be added"));
        let body = integrate_body(&preview, "~/AppImages", false);
        assert!(
            body.starts_with("Does cool things\nVersion 2.0 · "),
            "{body}"
        );
        assert!(body.contains("moved to ~/AppImages"));
        assert!(body.contains("replaces the version"));
        assert!(body.contains("cannot update it"));
        assert!(!body.contains("file name is used"));
        assert_eq!(file_label(Path::new("/a/b/x.AppImage")), "x.AppImage");
    }

    #[test]
    fn detail_orders_packages_and_picks_default() {
        let app = app(&[Flatpak, Snap]);
        let data = DetailData::from_app(&app, &flatpak_only());
        assert_eq!(data.formats().collect::<Vec<_>>(), [Flatpak]);
        assert_eq!(data.default_format(), Some(Flatpak));
        assert_eq!(data.icon, Some(Icon::Themed("flatpak".into())));
        assert!(data.package(Snap).is_none());
        assert_eq!(data.package(Flatpak).map(|p| p.format), Some(Flatpak));
    }

    #[test]
    fn detail_without_enabled_formats() {
        let data = DetailData::from_app(&app(&[Snap]), &flatpak_only());
        assert_eq!(data.default_format(), None);
        assert_eq!(data.name, "Editor");
    }

    #[test]
    fn operation_labels() {
        assert_eq!(operation_label(Operation::Update), "Update");
        assert!(is_suggested(Operation::Install) && !is_suggested(Operation::Remove));
        assert_eq!(
            operation_toast(Operation::Remove, "Firefox", false),
            "Firefox could not be removed"
        );
    }

    #[test]
    fn unused_texts() {
        let platform = UnusedComponent {
            id: "org.gnome.Platform".into(),
            branch: "49".into(),
            size: Some(1_100_000_000),
        };
        let theme = UnusedComponent {
            id: "org.gtk.Gtk3theme.Yaru".into(),
            branch: String::new(),
            size: None,
        };
        assert_eq!(unused_summary(&[]), None);
        assert_eq!(
            unused_summary(std::slice::from_ref(&theme)).as_deref(),
            Some("1 runtime")
        );
        assert_eq!(
            unused_summary(&[platform.clone(), theme.clone()]).as_deref(),
            Some("2 runtimes · 1.1 GB")
        );
        assert_eq!(unused_toast(2), "2 unused runtimes are left");
        assert_eq!(
            unused_list(&[platform, theme]),
            "org.gnome.Platform 49 (1.1 GB)\norg.gtk.Gtk3theme.Yaru"
        );
    }

    #[test]
    fn cancelling_texts() {
        let installing = Progress {
            stage: ProgressStage::Installing,
            fraction: None,
            bytes: None,
            message: None,
        };
        assert!(!can_cancel(PackageFormat::Apt, Some(&installing)));
        assert!(can_cancel(PackageFormat::Apt, None));
        assert!(can_cancel(PackageFormat::Snap, Some(&installing)));
        assert_eq!(
            cancelled_toast(Operation::Install, "GIMP"),
            "Installing GIMP was cancelled"
        );
        assert_eq!(
            queued_text(Operation::Install, 1),
            "Install waits for the running operation"
        );
        assert_eq!(
            queued_text(Operation::Remove, 3),
            "Removal waits · 3 in line"
        );
    }

    #[test]
    fn metadata_refresh_toasts() {
        assert_eq!(
            metadata_refresh_toast(&[PackageFormat::Apt]),
            "Could not refresh APT package lists"
        );
        assert_eq!(
            metadata_refresh_toast(&[PackageFormat::Flatpak, PackageFormat::Apt]),
            "Could not refresh Flatpak and APT package lists"
        );
    }

    #[test]
    fn progress_texts() {
        let at = |stage, fraction| Progress {
            stage,
            fraction,
            bytes: None,
            message: None,
        };
        assert_eq!(progress_text(Operation::Install, None), "Preparing…");
        assert_eq!(
            progress_text(
                Operation::Install,
                Some(&at(ProgressStage::Downloading, Some(0.424)))
            ),
            "Downloading… 42%"
        );
        assert_eq!(
            progress_text(
                Operation::Update,
                Some(&at(ProgressStage::Installing, None))
            ),
            "Updating…"
        );
        assert_eq!(
            progress_text(
                Operation::Install,
                Some(&at(ProgressStage::Finishing, Some(1.5)))
            ),
            "Finishing… 100%"
        );
        assert_eq!(progress_text(Operation::Remove, None), "Removing…");
        assert_eq!(adding_text(AddingStage::Reading), "Reading…");
        assert_eq!(adding_text(AddingStage::Adding(None)), "Adding…");
        let copy = Progress {
            stage: ProgressStage::Installing,
            fraction: Some(0.5),
            bytes: Some((50 << 20, 100 << 20)),
            message: None,
        };
        assert_eq!(
            adding_text(AddingStage::Adding(Some(&copy))),
            format!(
                "Adding… 50% · {} of {}",
                format_size(50 << 20),
                format_size(100 << 20)
            )
        );
        assert_eq!(
            adding_text(AddingStage::Installing(Some(&copy))),
            progress_text(Operation::Install, Some(&copy))
        );
        let download = Progress {
            bytes: Some((230_100_000, 470_000_000)),
            ..at(ProgressStage::Downloading, Some(0.49))
        };
        assert_eq!(
            progress_text(Operation::Install, Some(&download)),
            "Downloading… 49% · 230.1 MB of 470.0 MB"
        );
        assert_eq!(
            resume_toast(Operation::Install, "Foo"),
            "Installing Foo continues"
        );
    }

    #[test]
    fn removal_impact_lists_extra_packages() {
        assert_eq!(removal_impact_text("Base.", &[]), "Base.");
        let one = removal_impact_text("Base.", &["a".to_owned()]);
        assert_eq!(
            one,
            "Base.\n\nThis package depends on it and will be removed too: a"
        );
        let many: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
        assert!(removal_impact_text("Base.", &many).ends_with("p7 and 2 more"));
    }

    #[test]
    fn newer_version_texts() {
        let mut snap = Package::new(Snap, "app", "App");
        snap.version = Some("7.0".into());
        let mut flatpak = Package::new(Flatpak, "org.app", "App");
        flatpak.version = Some("10.0".into());
        let data = DetailData {
            name: "App".into(),
            icon: None,
            packages: vec![snap.clone(), flatpak.clone()],
        };
        let newer = data.newer_alternative(Snap).expect("Flatpak is newer");
        assert_eq!(newer.format, Flatpak);
        assert!(data.newer_alternative(Flatpak).is_none());
        assert_eq!(
            newer_version_hint(&snap, newer),
            "Flatpak 10.0 is newer than Snap 7.0"
        );
        assert_eq!(
            newer_version_body(&snap, newer),
            "Flatpak offers version 10.0, Snap only 7.0."
        );
    }

    #[test]
    fn state_texts() {
        let v = |s: &str| Some(s.to_owned());
        assert_eq!(state_text(&InstallState::NotInstalled), "Not installed");
        assert_eq!(
            state_text(&InstallState::Installed { version: v("1.2") }),
            "Installed · 1.2"
        );
        assert_eq!(
            state_text(&InstallState::UpdateAvailable {
                installed: v("1.0"),
                available: v("1.1"),
            }),
            "Update available · 1.0 → 1.1"
        );
        assert_eq!(
            state_text(&InstallState::UpdateAvailable {
                installed: v("1.0"),
                available: None,
            }),
            "Update available"
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1500), "1.5 kB");
        assert_eq!(format_size(48_200_000), "48.2 MB");
        assert_eq!(format_size(999_960), "1.0 MB");
        assert_eq!(format_size(2_000_000_000_000_000), "2000.0 TB");
    }

    #[test]
    fn facts_skip_empty_fields() {
        let mut p = Package::new(Snap, "firefox", "Firefox");
        p.version = Some("120.0".into());
        p.license = Some(" ".into());
        p.download_size = Some(48_200_000);
        p.categories = vec!["Network".into(), "WebBrowser".into()];
        let facts = facts(&p);
        let pairs: Vec<_> = facts.iter().map(|f| (f.label, f.value.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("Version", "120.0"),
                ("Download Size", "48.2 MB"),
                ("Categories", "Network, WebBrowser"),
                ("Package", "firefox"),
            ]
        );
    }

    #[test]
    fn only_web_links_are_opened() {
        let mut p = Package::new(Snap, "x", "X");
        assert_eq!(web_link(&p), None);
        p.homepage = Some(" https://example.org ".into());
        assert_eq!(web_link(&p), Some("https://example.org"));
        p.homepage = Some("file:///etc/passwd".into());
        assert_eq!(web_link(&p), None);
    }

    #[test]
    fn update_version_text() {
        assert_eq!(update_versions(Some("1.2"), Some("1.3")), "1.2 → 1.3");
        assert_eq!(update_versions(Some("1.3"), Some("1.3")), "1.3");
        assert_eq!(update_versions(None, Some("1.3")), "1.3");
        assert_eq!(update_versions(Some("1.2"), None), "1.2");
        assert_eq!(update_versions(None, None), "");
    }

    #[test]
    fn installed_subtitles() {
        let installed = |version: Option<&str>| InstallState::Installed {
            version: version.map(Into::into),
        };
        assert_eq!(installed_subtitle(&installed(Some("1.2"))), "1.2");
        assert_eq!(installed_subtitle(&installed(None)), "");
        let outdated = |version: Option<&str>| InstallState::UpdateAvailable {
            installed: version.map(Into::into),
            available: Some("1.3".into()),
        };
        assert_eq!(
            installed_subtitle(&outdated(Some("1.2"))),
            "1.2 · Update available"
        );
        assert_eq!(installed_subtitle(&outdated(None)), "Update available");
    }

    #[test]
    fn update_all_texts() {
        assert_eq!(apps_heading(0), "Apps");
        assert_eq!(apps_heading(2), "Apps (2)");
        assert_eq!(updates_heading(1), "1 Update Available");
        assert_eq!(updates_heading(3), "3 Updates Available");
        assert_eq!(update_all_toast(1, 0), "1 app updated");
        assert_eq!(update_all_toast(3, 0), "3 apps updated");
        assert_eq!(update_all_toast(0, 2), "2 apps could not be updated");
        assert_eq!(update_all_toast(2, 1), "2 apps updated, 1 failed");
    }

    #[test]
    fn screenshots_fall_back_to_another_format() {
        let shot = |url: &str| Screenshot {
            url: url.into(),
            caption: None,
            source: None,
        };
        let mut flatpak = Package::new(PackageFormat::Flatpak, "a", "A");
        flatpak.screenshots = vec![shot("f")];
        let snap = Package::new(PackageFormat::Snap, "a", "A");
        let data = DetailData {
            name: "A".into(),
            icon: None,
            packages: vec![snap, flatpak],
        };
        assert_eq!(data.screenshots(Some(PackageFormat::Snap)), [shot("f")]);
        assert_eq!(data.screenshots(None), [shot("f")]);
        let empty = DetailData {
            packages: vec![Package::new(PackageFormat::Apt, "a", "A")],
            ..data
        };
        assert!(empty.screenshots(Some(PackageFormat::Apt)).is_empty());
    }

    #[test]
    fn screenshot_load_order() {
        let mut load = ScreenshotLoad {
            has_original: true,
            ..ScreenshotLoad::default()
        };
        // Detail page: only the small image.
        assert_eq!(load.next(), ScreenshotStep::Small);
        load.small = Load::Loading;
        assert_eq!(load.next(), ScreenshotStep::Busy);
        load.small = Load::Done;
        load.shown = true;
        assert_eq!(load.next(), ScreenshotStep::Ready);
        // Viewer: the original after the small image.
        load.want_original = true;
        assert_eq!(load.next(), ScreenshotStep::Original);
        load.original = Load::Loading;
        assert_eq!(load.next(), ScreenshotStep::Busy);
        load.original = Load::Done;
        assert_eq!(load.next(), ScreenshotStep::Ready);
        assert!(
            !load.failed(),
            "the small image stays when the original fails"
        );
    }

    #[test]
    fn screenshot_failure_waits_for_the_original() {
        let mut load = ScreenshotLoad {
            small: Load::Done,
            has_original: true,
            want_original: true,
            ..ScreenshotLoad::default()
        };
        assert!(!load.failed(), "the original may still arrive");
        load.original = Load::Done;
        assert!(load.failed());
        let without = ScreenshotLoad {
            small: Load::Done,
            want_original: true,
            ..ScreenshotLoad::default()
        };
        assert!(without.failed());
    }
}
