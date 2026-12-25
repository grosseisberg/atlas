//! Discover page (ADR-027): categories, editor picks, popular and trending
//! apps, all derived from store data. Atlas keeps no hand-made lists.
//!
//! Store categories (freedesktop categories from AppStream, Snap Store
//! sections) are mapped to Flathub's ten main categories. Rows are ranked by
//! fusing each store's popularity order: Flathub installs and Debian popcon
//! users ([`Package::installs`]) and the Snap Store's section order
//! ([`Package::store_rank`]). Editor picks ([`Package::featured`]), a verified
//! publisher, screenshots and the number of formats only break ties.

pub mod flathub;
pub mod popcon;

use crate::i18n::gettext;
use std::collections::HashMap;

use crate::config::FormatsConfig;
use crate::model::{App, Package, PackageFormat};

use flathub::FlathubStats;

/// Apps in each showcase row (picks, popular, trending).
pub const SHOWCASE_SIZE: usize = 12;

/// A main category of the discover page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    AudioVideo,
    Development,
    Education,
    Game,
    Graphics,
    Network,
    Office,
    Science,
    System,
    Utility,
}

impl Category {
    /// Every category, in display order.
    pub const ALL: [Category; 10] = [
        Self::Office,
        Self::Graphics,
        Self::AudioVideo,
        Self::Network,
        Self::Development,
        Self::Game,
        Self::Education,
        Self::Science,
        Self::System,
        Self::Utility,
    ];

    /// Human-readable name for the UI.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::AudioVideo => gettext("Audio & Video"),
            Self::Development => gettext("Developer Tools"),
            Self::Education => gettext("Education"),
            Self::Game => gettext("Games"),
            Self::Graphics => gettext("Graphics & Photography"),
            Self::Network => gettext("Internet"),
            Self::Office => gettext("Productivity"),
            Self::Science => gettext("Science"),
            Self::System => gettext("System"),
            Self::Utility => gettext("Utilities"),
        }
    }

    /// Lowercase identifier (Flathub's main category name).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AudioVideo => "audiovideo",
            Self::Development => "development",
            Self::Education => "education",
            Self::Game => "game",
            Self::Graphics => "graphics",
            Self::Network => "network",
            Self::Office => "office",
            Self::Science => "science",
            Self::System => "system",
            Self::Utility => "utility",
        }
    }

    /// The category with this [`Category::as_str`] identifier.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == id)
    }

    /// Main categories of a store category: a freedesktop category
    /// (`Development`, `IDE`) or a Snap Store section (`photo-and-video`).
    pub fn of(category: &str) -> &'static [Category] {
        use Category::*;
        match category {
            // Freedesktop main and common additional categories.
            "AudioVideo" | "Audio" | "Video" | "Music" | "Player" | "Recorder" | "Midi"
            | "Mixer" | "Sequencer" | "Tuner" | "TV" | "AudioVideoEditing" => &[AudioVideo],
            "Development" | "IDE" | "Debugger" | "RevisionControl" | "GUIDesigner"
            | "Profiling" | "Translation" | "WebDevelopment" | "Building" => &[Development],
            "Education" | "Languages" | "Literature" => &[Education],
            "Game" | "ActionGame" | "AdventureGame" | "ArcadeGame" | "BoardGame" | "BlocksGame"
            | "CardGame" | "KidsGame" | "LogicGame" | "RolePlaying" | "Shooter" | "Simulation"
            | "SportsGame" | "StrategyGame" | "Emulator" => &[Game],
            "Graphics" | "2DGraphics" | "3DGraphics" | "VectorGraphics" | "RasterGraphics"
            | "Photography" | "Scanning" | "OCR" => &[Graphics],
            "Network" | "WebBrowser" | "Email" | "Chat" | "InstantMessaging" | "IRCClient"
            | "Feed" | "FileTransfer" | "P2P" | "News" | "VideoConference" | "Telephony" => {
                &[Network]
            }
            "Office" | "WordProcessor" | "Spreadsheet" | "Presentation" | "Calendar"
            | "ContactManagement" | "Finance" | "ProjectManagement" | "Dictionary" => &[Office],
            "Science" | "Math" | "Astronomy" | "Chemistry" | "Biology" | "Physics"
            | "Engineering" | "Electronics" | "Geography" | "DataVisualization" => &[Science],
            "System" | "Settings" | "Monitor" | "Security" | "PackageManager"
            | "TerminalEmulator" | "FileManager" | "HardwareSettings" => &[System],
            "Utility" | "TextEditor" | "Archiving" | "Compression" | "Calculator" | "Clock"
            | "Accessibility" | "FileTools" => &[Utility],
            // Snap Store sections.
            "art-and-design" => &[Graphics],
            "books-and-reference" => &[Education],
            "development" => &[Development],
            // "server-and-cloud" and "devices-and-iot" hold services
            // (microk8s, mosquitto), not desktop apps: no category.
            "personalisation" | "security" => &[System],
            "education" => &[Education],
            "entertainment" | "music-and-audio" => &[AudioVideo],
            "finance" | "productivity" => &[Office],
            "games" => &[Game],
            "health-and-fitness" | "utilities" => &[Utility],
            "news-and-weather" | "social" => &[Network],
            "photo-and-video" => &[Graphics, AudioVideo],
            "science" => &[Science],
            _ => &[],
        }
    }
}

/// Main categories of `app`, from the packages the store shows, in
/// [`Category`] order. Like Flathub, freedesktop main categories win: a game
/// that is also a `PackageManager` is only a game. Additional categories
/// count when no main one is given, and Snap Store sections, which are
/// chosen more loosely, only when the AppStream data has no category.
pub fn categories(app: &App, formats: &FormatsConfig) -> Vec<Category> {
    let shown: Vec<&Package> = app.packages.iter().filter(|p| formats.shows(p)).collect();
    let appstream: Vec<&str> = shown
        .iter()
        .filter(|p| p.format != PackageFormat::Snap)
        .flat_map(|p| p.categories.iter().map(String::as_str))
        .collect();
    let mapped = |names: &[&str]| -> Vec<Category> {
        names
            .iter()
            .flat_map(|c| Category::of(c).iter().copied())
            .collect()
    };
    let mut found: Vec<Category> = appstream.iter().filter_map(|c| main_category(c)).collect();
    if found.is_empty() {
        found = mapped(&appstream);
    }
    if found.is_empty() {
        let sections: Vec<&str> = shown
            .iter()
            .filter(|p| p.format == PackageFormat::Snap)
            .flat_map(|p| p.categories.iter().map(String::as_str))
            .collect();
        found = mapped(&sections);
    }
    found.sort();
    found.dedup();
    found
}

/// The category of a freedesktop main category.
fn main_category(name: &str) -> Option<Category> {
    Some(match name {
        "AudioVideo" | "Audio" | "Video" => Category::AudioVideo,
        "Development" => Category::Development,
        "Education" => Category::Education,
        "Game" => Category::Game,
        "Graphics" => Category::Graphics,
        "Network" => Category::Network,
        "Office" => Category::Office,
        "Science" => Category::Science,
        "System" => Category::System,
        "Utility" => Category::Utility,
        _ => return None,
    })
}

/// One category and its apps, best first.
#[derive(Debug, Clone, PartialEq)]
pub struct Shelf {
    pub category: Category,
    /// Indices into the app list.
    pub apps: Vec<usize>,
}

/// Content of the discover page; app lists are indices into the app list
/// it was built from, best first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Discover {
    /// Picked by the stores' editors.
    pub picks: Vec<usize>,
    /// Most installed.
    pub popular: Vec<usize>,
    /// Trending on Flathub.
    pub trending: Vec<usize>,
    /// Categories in [`Category::ALL`] order; empty ones are left out.
    pub shelves: Vec<Shelf>,
}

/// Weight of each store's order in the fused ranking. Debian's contest
/// counts what desktops install by default, so it weighs less.
fn source_weight(format: PackageFormat) -> f32 {
    match format {
        PackageFormat::Flatpak | PackageFormat::Snap => 1.0,
        PackageFormat::Apt | PackageFormat::Rpm => 0.6,
    }
}

/// Damping of reciprocal rank fusion: the first place in a store's order
/// scores `1 / FUSION_K`, the tenth `1 / (FUSION_K + 9)`.
const FUSION_K: f32 = 10.0;

/// A store's popularity signal for one package.
#[derive(Debug, Clone, Copy)]
enum Signal {
    /// Users: more is better.
    Installs(u64),
    /// Position in the store's order: lower is better.
    Rank(u32),
}

impl Signal {
    /// Sort key: best first.
    fn key(self) -> (u64, u64) {
        match self {
            Self::Installs(n) => (0, u64::MAX - n),
            Self::Rank(r) => (1, u64::from(r)),
        }
    }
}

/// What the ranking needs to know about an app.
struct Candidate {
    index: usize,
    /// Popularity signal per format.
    signals: Vec<(PackageFormat, Signal)>,
    /// Tie-breaker for apps equally popular (usually: without any signal).
    quality: f32,
    featured: bool,
    showcase: bool,
    name: String,
}

/// Orders `list` best first by reciprocal rank fusion (ADR-027): each store
/// ranks the apps it has a signal for, and an app scores
/// `weight / (FUSION_K + position)` per store. Stores are never compared
/// directly, and an app popular in several stores rises above one popular
/// in only one. Ties go to quality, then to the name.
fn fuse(list: &mut Vec<&Candidate>) {
    let mut scores = vec![0.0f32; list.len()];
    for format in PackageFormat::ALL {
        let mut ranked: Vec<(usize, Signal)> = list
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                c.signals
                    .iter()
                    .find(|(f, _)| *f == format)
                    .map(|(_, signal)| (i, *signal))
            })
            .collect();
        ranked.sort_by_key(|(i, signal)| (signal.key(), list[*i].index));
        for (position, (i, _)) in ranked.into_iter().enumerate() {
            scores[i] += source_weight(format) / (FUSION_K + position as f32);
        }
    }
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by(|&a, &b| {
        let (ca, cb) = (list[a], list[b]);
        scores[b]
            .total_cmp(&scores[a])
            .then_with(|| cb.quality.total_cmp(&ca.quality))
            .then_with(|| ca.name.cmp(&cb.name))
            .then_with(|| ca.index.cmp(&cb.index))
    });
    *list = order.into_iter().map(|i| list[i]).collect();
}

impl Discover {
    /// Builds the page from `apps`. Only apps the store shows with a
    /// summary and an icon are listed; showcase rows also need screenshots.
    /// `stats` gives the order of the trending row.
    pub fn build(apps: &[App], formats: &FormatsConfig, stats: Option<&FlathubStats>) -> Self {
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut shelves: HashMap<Category, Vec<usize>> = HashMap::new();
        for (index, app) in apps.iter().enumerate() {
            let Some(candidate) = candidate(index, app, formats) else {
                continue;
            };
            for category in categories(app, formats) {
                shelves.entry(category).or_default().push(candidates.len());
            }
            candidates.push(candidate);
        }
        let indices = |list: Vec<&Candidate>| list.into_iter().map(|c| c.index).collect();

        // Every app ranked against every other: the order of the showcase rows.
        let mut all: Vec<&Candidate> = candidates.iter().collect();
        fuse(&mut all);
        let showcase = |keep: &dyn Fn(&Candidate) -> bool| -> Vec<usize> {
            all.iter()
                .filter(|c| c.showcase && keep(c))
                .take(SHOWCASE_SIZE)
                .map(|c| c.index)
                .collect()
        };
        let picks = showcase(&|c| c.featured);
        let popular = showcase(&|c| !c.signals.is_empty());

        let trending = stats.map_or_else(Vec::new, |stats| {
            let by_id: HashMap<&str, &Candidate> = candidates
                .iter()
                .filter(|c| c.showcase)
                .flat_map(|c| {
                    apps[c.index]
                        .packages
                        .iter()
                        .filter(|p| p.format == PackageFormat::Flatpak && formats.shows(p))
                        .map(move |p| (p.id.as_str(), c))
                })
                .collect();
            stats
                .trending
                .iter()
                .filter_map(|id| by_id.get(id.as_str()).map(|c| c.index))
                .take(SHOWCASE_SIZE)
                .collect()
        });

        // Each category is ranked on its own: a store's order counts only
        // among the apps of that category.
        let shelves = Category::ALL
            .into_iter()
            .filter_map(|category| {
                let members = shelves.remove(&category)?;
                let mut list: Vec<&Candidate> = members.iter().map(|&i| &candidates[i]).collect();
                fuse(&mut list);
                Some(Shelf {
                    category,
                    apps: indices(list),
                })
            })
            .collect();

        Self {
            picks,
            popular,
            trending,
            shelves,
        }
    }

    /// Apps of `category`, best first; empty when it has none.
    pub fn shelf(&self, category: Category) -> &[usize] {
        self.shelves
            .iter()
            .find(|s| s.category == category)
            .map_or(&[], |s| &s.apps)
    }

    /// Whether there is nothing to show.
    pub fn is_empty(&self) -> bool {
        self.picks.is_empty()
            && self.popular.is_empty()
            && self.trending.is_empty()
            && self.shelves.is_empty()
    }
}

/// Ranking data for `app`, or `None` when the discover page leaves it out.
fn candidate(index: usize, app: &App, formats: &FormatsConfig) -> Option<Candidate> {
    let shown: Vec<&Package> = app
        .packages
        .iter()
        .filter(|p| formats.shows(p) && !p.bare && !p.system)
        .collect();
    if shown.is_empty() || app.summary.trim().is_empty() || shown.iter().all(|p| p.icon.is_none()) {
        return None;
    }
    // Popularity belongs to the app, not to the package offered: a hidden
    // package (unverified, disabled format) still shows how much the app is
    // used. Which packages are offered is decided by `shown` alone.
    let signals = app
        .packages
        .iter()
        .filter_map(|p| {
            let signal = match (p.installs, p.store_rank) {
                (Some(n), _) if n > 0 => Signal::Installs(n),
                (_, Some(rank)) => Signal::Rank(rank),
                _ => return None,
            };
            Some((p.format, signal))
        })
        .collect();
    let featured = shown.iter().any(|p| p.featured);
    let verified = shown.iter().any(|p| p.verified);
    let screenshots = shown.iter().any(|p| !p.screenshots.is_empty());
    let quality = if featured { 0.2 } else { 0.0 }
        + if verified { 0.15 } else { 0.0 }
        + if screenshots { 0.1 } else { 0.0 }
        + 0.05 * (shown.len() - 1) as f32;
    Some(Candidate {
        index,
        signals,
        quality,
        featured,
        showcase: screenshots,
        name: app.name.to_lowercase(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Icon, Screenshot};

    fn package(format: PackageFormat, id: &str, categories: &[&str]) -> Package {
        let mut package = Package::new(format, id, id);
        package.summary = format!("{id} app");
        package.icon = Some(Icon::Themed(id.into()));
        package.categories = categories.iter().map(|c| (*c).to_owned()).collect();
        package.screenshots = vec![Screenshot {
            url: "https://x/s.png".into(),
            caption: None,
            source: None,
        }];
        package
    }

    fn app(package: Package) -> App {
        App::from_package(package)
    }

    #[test]
    fn store_categories_map_to_main_categories() {
        assert_eq!(Category::of("IDE"), [Category::Development]);
        assert_eq!(Category::of("development"), [Category::Development]);
        assert_eq!(
            Category::of("photo-and-video"),
            [Category::Graphics, Category::AudioVideo]
        );
        assert!(Category::of("GTK").is_empty());
        assert!(Category::of("server-and-cloud").is_empty());
        for category in Category::ALL {
            assert_eq!(Category::from_id(category.as_str()), Some(category));
        }
    }

    #[test]
    fn main_categories_win() {
        let formats = FormatsConfig::default();
        let categories_of = |packages: Vec<Package>| {
            let mut iter = packages.into_iter();
            let mut app = app(iter.next().unwrap());
            app.packages.extend(iter);
            categories(&app, &formats)
        };
        let steam = package(PackageFormat::Flatpak, "steam", &["Game", "PackageManager"]);
        assert_eq!(categories_of(vec![steam]), [Category::Game]);
        let ide = package(PackageFormat::Apt, "ide", &["IDE", "GTK"]);
        assert_eq!(categories_of(vec![ide]), [Category::Development]);
        // Snap sections only count without AppStream categories.
        let flatpak = package(PackageFormat::Flatpak, "a", &["Utility", "Science"]);
        let snap = package(PackageFormat::Snap, "a", &["development"]);
        assert_eq!(
            categories_of(vec![flatpak, snap.clone()]),
            [Category::Science, Category::Utility]
        );
        let untagged = package(PackageFormat::Flatpak, "a", &["GTK"]);
        assert_eq!(categories_of(vec![untagged, snap]), [Category::Development]);
    }

    #[test]
    fn shelves_rank_by_popularity_and_quality() {
        let mut popular = package(PackageFormat::Flatpak, "popular", &["Development"]);
        popular.installs = Some(5000);
        let mut verified = package(PackageFormat::Flatpak, "verified", &["Development"]);
        verified.verified = true;
        let plain = package(PackageFormat::Flatpak, "plain", &["Development"]);
        let mut no_icon = package(PackageFormat::Flatpak, "noicon", &["Development"]);
        no_icon.icon = None;
        let mut bare = package(PackageFormat::Apt, "bare", &["Development"]);
        bare.bare = true;
        let apps = vec![
            app(plain),
            app(no_icon),
            app(verified),
            app(bare),
            app(popular),
        ];
        let discover = Discover::build(&apps, &FormatsConfig::default(), None);
        assert_eq!(discover.shelf(Category::Development), [4, 2, 0]);
        assert_eq!(discover.shelves.len(), 1);
        assert!(discover.shelf(Category::Game).is_empty());
    }

    #[test]
    fn stores_are_fused_by_rank() {
        let dev = |format, id: &str| package(format, id, &["Development", "development"]);
        let mut a = dev(PackageFormat::Flatpak, "a");
        a.installs = Some(1000);
        let mut b = dev(PackageFormat::Snap, "b");
        b.store_rank = Some(0);
        // Second in two stores beats first in one.
        let mut c_flatpak = dev(PackageFormat::Flatpak, "c");
        c_flatpak.installs = Some(500);
        let mut c_snap = dev(PackageFormat::Snap, "c");
        c_snap.store_rank = Some(1);
        let mut c = app(c_flatpak);
        c.packages.push(c_snap);
        // Debian's contest weighs less, however large the number.
        let mut d = dev(PackageFormat::Apt, "d");
        d.installs = Some(99_999);
        let mut e = dev(PackageFormat::Flatpak, "e");
        e.verified = true;
        let apps = vec![app(e), app(d), c, app(b), app(a)];
        let discover = Discover::build(&apps, &FormatsConfig::default(), None);
        assert_eq!(discover.shelf(Category::Development), [2, 4, 3, 1, 0]);
        assert_eq!(&discover.popular[..], [2, 4, 3, 1]);
    }

    #[test]
    fn showcase_rows() {
        let mut picked = package(PackageFormat::Snap, "picked", &["games"]);
        picked.featured = true;
        let mut no_shots = package(PackageFormat::Flatpak, "noshots", &["Game"]);
        no_shots.featured = true;
        no_shots.installs = Some(1000);
        no_shots.screenshots.clear();
        let mut big = package(PackageFormat::Flatpak, "big", &["Game"]);
        big.installs = Some(800);
        let mut small = package(PackageFormat::Flatpak, "small", &["Game"]);
        small.installs = Some(300);
        let apps = vec![app(picked), app(no_shots), app(small), app(big)];
        let stats = FlathubStats::new(
            HashMap::new(),
            vec![
                "small".into(),
                "missing".into(),
                "noshots".into(),
                "big".into(),
            ],
            Vec::new(),
        );
        let discover = Discover::build(&apps, &FormatsConfig::default(), Some(&stats));
        assert_eq!(discover.picks, [0]);
        assert_eq!(discover.popular, [3, 2]);
        assert_eq!(discover.trending, [2, 3]);
        // Without screenshots an app still has its category.
        assert_eq!(discover.shelf(Category::Game), [1, 3, 2, 0]);
    }

    #[test]
    fn hidden_packages_still_rank_their_app() {
        let formats = FormatsConfig {
            only_verified: true,
            ..FormatsConfig::default()
        };
        // Zed: an unverified Flatpak with many installs, a verified snap.
        let mut flatpak = package(PackageFormat::Flatpak, "zed", &["Development"]);
        flatpak.installs = Some(9000);
        let mut snap = package(PackageFormat::Snap, "zed", &["development"]);
        snap.verified = true;
        snap.store_rank = Some(20);
        let mut zed = app(flatpak);
        zed.packages.push(snap);
        let mut other = package(PackageFormat::Snap, "other", &["development"]);
        other.verified = true;
        other.store_rank = Some(5);
        let apps = vec![app(other), zed];
        let discover = Discover::build(&apps, &formats, None);
        assert_eq!(discover.shelf(Category::Development), [1, 0]);
    }

    #[test]
    fn hidden_formats_do_not_count() {
        let mut formats = FormatsConfig::default();
        formats.set_enabled(PackageFormat::Snap, false);
        let apps = vec![app(package(PackageFormat::Snap, "s", &["games"]))];
        assert!(Discover::build(&apps, &formats, None).is_empty());

        let formats = FormatsConfig {
            only_verified: true,
            ..FormatsConfig::default()
        };
        let mut verified = package(PackageFormat::Flatpak, "v", &["Game"]);
        verified.verified = true;
        let apps = vec![
            app(package(PackageFormat::Flatpak, "u", &["Game"])),
            app(verified),
        ];
        assert_eq!(
            Discover::build(&apps, &formats, None).shelf(Category::Game),
            [1]
        );
    }
}
