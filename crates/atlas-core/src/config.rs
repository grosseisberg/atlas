//! User configuration loaded from `~/.config/atlas/config.toml`.
//!
//! Every field has a default, so a missing file or a partial file is valid.
//! After parsing, the config is normalized and validated (see [`Config::validate`]).

use crate::i18n::gettext;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item};

use crate::error::{AtlasError, Result};
use crate::model::{App, Package, PackageFormat};

/// Environment variable that overrides the config file location.
pub const CONFIG_ENV: &str = "ATLAS_CONFIG";

/// Keys of earlier versions that are dropped when the file is saved.
/// `search.prefer_verified` / `search.verified_boost` became
/// `formats.only_verified` in v0.13.0.
/// `notifications.operations` / `updates` / `automatic_checks` became the
/// single `notifications.enabled` switch.
/// `snap.self_updates` existed only in v0.58.0 (ADR-063).
const LEGACY_KEYS: [(&str, &str); 6] = [
    ("search", "prefer_verified"),
    ("search", "verified_boost"),
    ("notifications", "operations"),
    ("notifications", "updates"),
    ("notifications", "automatic_checks"),
    ("snap", "self_updates"),
];

/// Commented template written on first run. Must parse to [`Config::default`].
pub const DEFAULT_TEMPLATE: &str = r#"# Atlas configuration
# Delete a line to fall back to its default value.

[formats]
# Formats listed first are ranked higher in search results.
# Formats left out are appended at the end automatically.
priority = ["flatpak", "snap", "apt", "rpm"]
# Formats that are never shown, e.g. ["snap"].
disabled = []
# Show only packages from verified publishers (installed packages stay visible).
only_verified = false

[search]
# How strongly format priority affects ranking (1.0 = no effect, max 10.0).
format_boost = 1.5
# Number of typos tolerated in a query (0 = exact matching, max 3).
fuzzy_tolerance = 2
# Weight of popularity in ranking (0.0 - 1.0).
popularity_weight = 0.3
# Hide results scoring below this share of the best match (0.0 = show all, max 1.0).
relevance_cutoff = 0.3

[flatpak]
# "system" installs for all users (like GNOME Software); "user" installs only for you.
scope = "system"
remotes = ["flathub"]

[snap]
# One of "stable", "candidate", "beta", "edge".
channel = "stable"

[appimage]
# Where the AppImage manager keeps integrated AppImages. "~" expands to the home directory.
install_dir = "~/AppImages"

[updates]
# Look for updates by itself: at startup and in the background.
# "false" leaves checking to you. Installing them automatically is a choice for
# the whole computer and is made in the preferences, not here.
automatic_check = true

[notifications]
# Desktop notifications for finished operations and available updates.
# The background update check runs only while these and automatic checks are on.
enabled = true
# How often the background check runs: 6, 12, 24 or 168 (weekly).
interval_hours = 24

[appearance]
# Interface language: "system", "en" or a language code from po/LINGUAS.
language = "system"
# "system" follows the desktop's light/dark setting; "light" or "dark" forces one.
theme = "system"
"#;

/// Root configuration.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub formats: FormatsConfig,
    pub search: SearchConfig,
    pub flatpak: FlatpakConfig,
    pub snap: SnapConfig,
    pub appimage: AppImageConfig,
    pub appearance: AppearanceConfig,
    pub updates: UpdatesConfig,
    pub notifications: NotificationConfig,
}

impl Config {
    /// Whether the systemd timer runs: its check exists only to notify, so
    /// it needs both automatic checks and notifications.
    pub fn background_checks(&self) -> bool {
        self.updates.automatic_check && self.notifications.enabled
    }
}

/// Update checking. Installing updates automatically is not a setting of one
/// user, see [`crate::auto_update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// Check at startup and on the background schedule. When off, updates
    /// are only looked for when the user asks.
    pub automatic_check: bool,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            automatic_check: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawNotificationConfig")]
pub struct NotificationConfig {
    /// Operation and update notifications, and the background check that
    /// exists only to deliver the latter.
    pub enabled: bool,
    pub interval_hours: u16,
}

/// What older files may say: any legacy switch turned off keeps
/// notifications off.
#[derive(Deserialize)]
#[serde(default)]
struct RawNotificationConfig {
    enabled: Option<bool>,
    operations: Option<bool>,
    updates: Option<bool>,
    automatic_checks: Option<bool>,
    interval_hours: u16,
}

impl Default for RawNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            operations: None,
            updates: None,
            automatic_checks: None,
            interval_hours: NotificationConfig::default().interval_hours,
        }
    }
}

impl From<RawNotificationConfig> for NotificationConfig {
    fn from(raw: RawNotificationConfig) -> Self {
        let legacy = [raw.operations, raw.updates, raw.automatic_checks];
        Self {
            enabled: raw
                .enabled
                .unwrap_or_else(|| !legacy.contains(&Some(false))),
            interval_hours: raw.interval_hours,
        }
    }
}

impl NotificationConfig {
    pub const INTERVALS: [u16; 4] = [6, 12, 24, 168];
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_hours: 24,
        }
    }
}

/// Format preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatsConfig {
    /// Formats in order of preference; always contains every format after validation.
    #[serde(deserialize_with = "store_formats")]
    pub priority: Vec<PackageFormat>,
    /// Formats hidden from the store.
    #[serde(deserialize_with = "store_formats")]
    pub disabled: Vec<PackageFormat>,
    /// Hide packages of unverified publishers, unless they are installed.
    pub only_verified: bool,
}

impl Default for FormatsConfig {
    fn default() -> Self {
        Self {
            priority: PackageFormat::ALL.to_vec(),
            disabled: Vec::new(),
            only_verified: false,
        }
    }
}

impl FormatsConfig {
    /// Whether a format is shown at all.
    pub fn is_enabled(&self, format: PackageFormat) -> bool {
        !self.disabled.contains(&format)
    }

    /// Whether the store shows `package`: its format is enabled and, with
    /// `only_verified`, its publisher is verified or it is installed (so it
    /// can still be updated and removed).
    pub fn shows(&self, package: &Package) -> bool {
        self.is_enabled(package.format)
            && (!self.only_verified || package.verified || package.state.is_installed())
    }

    /// Packages of `app` the store shows, most preferred first.
    pub fn offered<'a>(&self, app: &'a App) -> Vec<&'a Package> {
        let mut packages: Vec<_> = app.packages.iter().filter(|p| self.shows(p)).collect();
        packages.sort_by_key(|p| self.rank(p.format));
        packages
    }

    /// Position of a format in the priority list (0 = most preferred).
    pub fn rank(&self, format: PackageFormat) -> usize {
        self.priority
            .iter()
            .position(|f| *f == format)
            .unwrap_or(self.priority.len())
    }

    /// Moves `format` to the front of the priority list.
    pub fn prefer(&mut self, format: PackageFormat) {
        self.priority.retain(|f| *f != format);
        self.priority.insert(0, format);
    }

    /// Shows or hides a format.
    pub fn set_enabled(&mut self, format: PackageFormat, enabled: bool) {
        self.disabled.retain(|f| *f != format);
        if !enabled {
            self.disabled.push(format);
            self.disabled.sort();
        }
    }

    /// Enabled formats in priority order.
    pub fn enabled(&self) -> impl Iterator<Item = PackageFormat> + '_ {
        self.priority
            .iter()
            .copied()
            .filter(|f| self.is_enabled(*f))
    }
}

/// Format names accepted in `[formats]`. `appimage` was a store format before
/// v0.11 and is ignored so older config files keep working.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum FormatName {
    Flatpak,
    Snap,
    Apt,
    Rpm,
    AppImage,
}

fn store_formats<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<PackageFormat>, D::Error> {
    let names = Vec::<FormatName>::deserialize(deserializer)?;
    Ok(names
        .into_iter()
        .filter_map(|name| match name {
            FormatName::Flatpak => Some(PackageFormat::Flatpak),
            FormatName::Snap => Some(PackageFormat::Snap),
            FormatName::Apt => Some(PackageFormat::Apt),
            FormatName::Rpm => Some(PackageFormat::Rpm),
            FormatName::AppImage => None,
        })
        .collect())
}

/// Search ranking knobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    pub format_boost: f32,
    pub fuzzy_tolerance: u8,
    pub popularity_weight: f32,
    /// Results whose text score is below this share of the best result's are
    /// hidden (0.0 shows every match).
    pub relevance_cutoff: f32,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            format_boost: 1.5,
            fuzzy_tolerance: 2,
            popularity_weight: 0.3,
            relevance_cutoff: 0.3,
        }
    }
}

/// Flatpak installation scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlatpakScope {
    User,
    #[default]
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlatpakConfig {
    pub scope: FlatpakScope,
    pub remotes: Vec<String>,
}

impl Default for FlatpakConfig {
    fn default() -> Self {
        Self {
            scope: FlatpakScope::System,
            remotes: vec!["flathub".to_owned()],
        }
    }
}

/// Snap release channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapChannel {
    #[default]
    Stable,
    Candidate,
    Beta,
    Edge,
}

impl SnapChannel {
    /// Channel name as understood by snapd.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Candidate => "candidate",
            Self::Beta => "beta",
            Self::Edge => "edge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapConfig {
    pub channel: SnapChannel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppImageConfig {
    pub install_dir: String,
}

impl Default for AppImageConfig {
    fn default() -> Self {
        Self {
            install_dir: "~/AppImages".to_owned(),
        }
    }
}

impl AppImageConfig {
    /// Install directory with a leading `~` expanded to `home`.
    pub fn resolved_install_dir(&self, home: &Path) -> PathBuf {
        if self.install_dir == "~" {
            home.to_path_buf()
        } else if let Some(rest) = self.install_dir.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(&self.install_dir)
        }
    }

    /// Stores `dir` as the install directory, written as `~/…` when it is
    /// inside `home` so the config stays portable.
    pub fn set_install_dir(&mut self, dir: &Path, home: &Path) {
        self.install_dir = match dir.strip_prefix(home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => dir.display().to_string(),
        };
    }
}

/// Color scheme of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the desktop's light/dark preference.
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    /// Every theme, in the order the preferences list them.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::System => gettext("System"),
            Self::Light => gettext("Light"),
            Self::Dark => gettext("Dark"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub theme: Theme,
    pub language: String,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            language: "system".into(),
        }
    }
}

/// What has to be redone after the config changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigChanges {
    /// Backends must be recreated and catalogs loaded again (backend settings
    /// changed, or a format that was not loaded is now enabled).
    pub catalog: bool,
    /// The search index must be rebuilt (ranking or format settings changed).
    pub index: bool,
    /// The AppImage manager must be recreated.
    pub appimage: bool,
}

impl ConfigChanges {
    pub fn between(old: &Config, new: &Config) -> Self {
        let newly_enabled = new.formats.enabled().any(|f| !old.formats.is_enabled(f));
        Self {
            catalog: old.flatpak != new.flatpak || old.snap != new.snap || newly_enabled,
            index: old.formats != new.formats || old.search != new.search,
            appimage: old.appimage != new.appimage,
        }
    }
}

impl Config {
    /// Default config file location:
    /// `$ATLAS_CONFIG`, else `$XDG_CONFIG_HOME/atlas/config.toml`,
    /// else `$HOME/.config/atlas/config.toml`.
    pub fn default_path() -> Result<PathBuf> {
        resolve_path(|key| std::env::var(key).ok()).ok_or_else(|| {
            AtlasError::Config("cannot determine config location: HOME is not set".into())
        })
    }

    /// Loads the config from [`Config::default_path`].
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::default_path()?)
    }

    /// Loads the config from `path`. If the file does not exist, the commented
    /// default template is written there and the defaults are returned.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            write_file(path, DEFAULT_TEMPLATE)?;
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path).map_err(|e| AtlasError::io(path, e))?;
        Self::from_toml_str(&text).map_err(|err| match err {
            AtlasError::Config(msg) => AtlasError::Config(format!("{}: {msg}", path.display())),
            other => other,
        })
    }

    /// Parses, normalizes and validates a config from TOML text.
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let mut config: Self =
            toml::from_str(text).map_err(|e| AtlasError::Config(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Writes the config to `path` as TOML, creating parent directories.
    /// Replaces the whole file; see [`Config::save_preserving`] to keep comments.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).map_err(|e| AtlasError::Config(e.to_string()))?;
        write_file(path, &text)
    }

    /// Writes the config to `path`, changing only the values that differ from
    /// what the file currently says (ADR-016). Comments, key order, unknown keys
    /// and lines left out on purpose stay as they are. A missing file starts
    /// from [`DEFAULT_TEMPLATE`]; so does a file that is not valid TOML.
    pub fn save_preserving(&self, path: &Path) -> Result<()> {
        let existing = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DEFAULT_TEMPLATE.to_owned(),
            Err(e) => return Err(AtlasError::io(path, e)),
        };
        write_file(path, &self.merge_into(&existing)?)
    }

    /// Returns `existing` (TOML text) with this config's values merged in; see
    /// [`Config::save_preserving`].
    pub fn merge_into(&self, existing: &str) -> Result<String> {
        let mut doc = existing
            .parse::<DocumentMut>()
            .or_else(|_| DEFAULT_TEMPLATE.parse::<DocumentMut>())
            .map_err(|e| AtlasError::Config(e.to_string()))?;
        for (section, key) in LEGACY_KEYS {
            if let Some(table) = doc.get_mut(section).and_then(Item::as_table_like_mut) {
                table.remove(key);
            }
        }
        // What the file means without its legacy keys; an invalid file means
        // nothing, so every value is written.
        let old = Self::from_toml_str(existing)
            .and_then(|_| Self::from_toml_str(&doc.to_string()))
            .ok()
            .map(|c| c.to_table())
            .transpose()?;
        for (section, keys) in self.to_table()? {
            let toml::Value::Table(keys) = keys else {
                continue;
            };
            let old_keys = old
                .as_ref()
                .and_then(|t| t.get(&section))
                .and_then(toml::Value::as_table);
            for (key, value) in keys {
                if old_keys.and_then(|t| t.get(&key)) == Some(&value) {
                    continue;
                }
                let table = doc
                    .as_table_mut()
                    .entry(&section)
                    .or_insert_with(|| Item::Table(toml_edit::Table::new()));
                if table.as_table_like().is_none() {
                    *table = Item::Table(toml_edit::Table::new());
                }
                let Some(table) = table.as_table_like_mut() else {
                    continue;
                };
                let mut new_value = edit_value(&value)?;
                // Replace the value in place: comments above a line belong to
                // its key, trailing comments to the value's decor.
                if let Some(old_value) = table.get_mut(&key).and_then(Item::as_value_mut) {
                    *new_value.decor_mut() = old_value.decor().clone();
                    *old_value = new_value;
                } else {
                    table.insert(&key, Item::Value(new_value));
                }
            }
        }
        Ok(doc.to_string())
    }

    fn to_table(&self) -> Result<toml::Table> {
        toml::Table::try_from(self).map_err(|e| AtlasError::Config(e.to_string()))
    }

    /// Normalizes and validates the config:
    /// - duplicate formats in `formats.priority` are rejected,
    /// - formats missing from `formats.priority` are appended in default order,
    /// - at least one format must stay enabled,
    /// - numeric values must be within their documented ranges.
    pub fn validate(&mut self) -> Result<()> {
        if !NotificationConfig::INTERVALS.contains(&self.notifications.interval_hours) {
            return Err(invalid(
                "notifications.interval_hours must be 6, 12, 24 or 168".into(),
            ));
        }
        let priority = &mut self.formats.priority;
        for (i, format) in priority.iter().enumerate() {
            if priority[..i].contains(format) {
                return Err(invalid(format!(
                    "formats.priority lists \"{}\" more than once",
                    format.as_str()
                )));
            }
        }
        for format in PackageFormat::ALL {
            if !priority.contains(&format) {
                priority.push(format);
            }
        }
        self.formats.disabled.sort();
        self.formats.disabled.dedup();
        // Not `usable_formats`: removing Flatpak or snapd must not turn a
        // valid file into an invalid one.
        let supported = crate::backends::supported_formats();
        if !self.formats.enabled().any(|f| supported.contains(&f)) {
            return Err(invalid(
                "formats.disabled must leave at least one format enabled".into(),
            ));
        }

        let s = &self.search;
        check_range("search.format_boost", s.format_boost, 1.0, 10.0)?;
        check_range("search.popularity_weight", s.popularity_weight, 0.0, 1.0)?;
        check_range("search.relevance_cutoff", s.relevance_cutoff, 0.0, 1.0)?;
        if s.fuzzy_tolerance > 3 {
            return Err(invalid(format!(
                "search.fuzzy_tolerance must be between 0 and 3, got {}",
                s.fuzzy_tolerance
            )));
        }

        if self.formats.is_enabled(PackageFormat::Flatpak) && self.flatpak.remotes.is_empty() {
            return Err(invalid(
                "flatpak.remotes must not be empty while Flatpak is enabled".into(),
            ));
        }
        if self.appimage.install_dir.trim().is_empty() {
            return Err(invalid("appimage.install_dir must not be empty".into()));
        }
        Ok(())
    }
}

/// Resolves the config path from environment lookups (injected for testability).
fn resolve_path(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let non_empty = |key: &str| env(key).filter(|v| !v.is_empty());
    if let Some(path) = non_empty(CONFIG_ENV) {
        return Some(PathBuf::from(path));
    }
    let base = non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("atlas").join("config.toml"))
}

/// Converts a serialized config value for `toml_edit`. Every float in the
/// config is an `f32`, so floats are written with `f32` precision
/// (`1.2`, not `1.2000000476837158`).
fn edit_value(value: &toml::Value) -> Result<toml_edit::Value> {
    Ok(match value {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => {
            let short: f64 = (*f as f32).to_string().parse().unwrap_or(*f);
            short.into()
        }
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Array(items) => {
            let items = items.iter().map(edit_value).collect::<Result<Vec<_>>>()?;
            toml_edit::Value::Array(items.into_iter().collect())
        }
        other => other
            .to_string()
            .parse()
            .map_err(|e: toml_edit::TomlError| AtlasError::Config(e.to_string()))?,
    })
}

/// Writes `text` to `path` through a temporary file, so a crash never leaves
/// a half-written config behind.
fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| AtlasError::io(parent, e))?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    fs::write(&temp, text).map_err(|e| AtlasError::io(&temp, e))?;
    fs::rename(&temp, path).map_err(|e| AtlasError::io(path, e))
}

fn invalid(message: String) -> AtlasError {
    AtlasError::Config(message)
}

fn check_range(name: &str, value: f32, min: f32, max: f32) -> Result<()> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(invalid(format!(
            "{name} must be between {min} and {max}, got {value}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PackageFormat::*;

    fn err_message(text: &str) -> String {
        match Config::from_toml_str(text) {
            Err(AtlasError::Config(msg)) => msg,
            other => panic!("expected config error, got {other:?}"),
        }
    }

    #[test]
    fn new_installs_prefer_flatpak() {
        let template = Config::from_toml_str(DEFAULT_TEMPLATE).unwrap();
        for config in [Config::default(), template] {
            assert_eq!(config.formats.priority.first(), Some(&Flatpak));
            assert_eq!(config.formats.rank(Flatpak), 0);
        }
    }

    #[test]
    fn automatic_update_checks() {
        let config = Config::default();
        assert!(config.updates.automatic_check);
        assert!(config.background_checks());

        let manual = Config::from_toml_str("[updates]\nautomatic_check = false").unwrap();
        assert!(!manual.updates.automatic_check);
        assert!(!manual.background_checks());
        // Notifications stay on: only checking is left to the user.
        assert!(manual.notifications.enabled);

        let quiet = Config::from_toml_str("[notifications]\nenabled = false").unwrap();
        assert!(quiet.updates.automatic_check);
        assert!(!quiet.background_checks());
    }

    #[test]
    fn automatic_check_round_trips_without_touching_other_lines() {
        let mut config = Config::from_toml_str(DEFAULT_TEMPLATE).unwrap();
        config.updates.automatic_check = false;
        let text = config.merge_into(DEFAULT_TEMPLATE).unwrap();
        assert_eq!(
            text,
            DEFAULT_TEMPLATE.replace("automatic_check = true", "automatic_check = false")
        );
        assert_eq!(Config::from_toml_str(&text).unwrap(), config);

        // Older files without [updates] get the section on the first change.
        let old = "[formats]\npriority = [\"snap\", \"flatpak\"]\n";
        let mut config = Config::from_toml_str(old).unwrap();
        config.updates.automatic_check = false;
        let text = config.merge_into(old).unwrap();
        assert!(
            text.contains("[updates]\nautomatic_check = false"),
            "{text}"
        );
        assert!(
            text.contains("priority = [\"snap\", \"flatpak\"]"),
            "{text}"
        );
    }

    #[test]
    fn template_matches_defaults() {
        assert_eq!(
            Config::from_toml_str(DEFAULT_TEMPLATE).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn notification_preferences_round_trip_without_reloading() {
        let config =
            Config::from_toml_str("[notifications]\ninterval_hours=168\nenabled=false").unwrap();
        assert!(!config.notifications.enabled);
        assert_eq!(config.notifications.interval_hours, 168);
        let text = config.merge_into("# old config\n").unwrap();
        assert_eq!(Config::from_toml_str(&text).unwrap(), config);
        assert_eq!(
            ConfigChanges::between(&Config::default(), &config),
            ConfigChanges::default()
        );
        assert!(err_message("[notifications]\ninterval_hours=0").contains("interval_hours"));
    }

    #[test]
    fn language_round_trips_without_reloading_catalogs() {
        let old = "[appearance]\ntheme = \"dark\" # keep\n";
        let config = Config::from_toml_str(old).unwrap();
        assert_eq!(config.appearance.language, "system");
        let mut spanish = config.clone();
        spanish.appearance.language = "es".into();
        let text = spanish.merge_into(old).unwrap();
        assert!(text.contains("# keep"));
        assert_eq!(Config::from_toml_str(&text).unwrap(), spanish);
        assert_eq!(
            ConfigChanges::between(&config, &spanish),
            ConfigChanges::default()
        );
        let reset = config.merge_into(&text).unwrap();
        assert_eq!(Config::from_toml_str(&reset).unwrap(), config);
    }

    #[test]
    fn theme_defaults_to_system_and_parses() {
        assert_eq!(Config::default().appearance.theme, Theme::System);
        let config = Config::from_toml_str("[appearance]\ntheme = \"dark\"\n").unwrap();
        assert_eq!(config.appearance.theme, Theme::Dark);
        assert!(Config::from_toml_str("[appearance]\ntheme = \"blue\"\n").is_err());
    }

    #[test]
    fn theme_change_needs_no_reload() {
        let mut new = Config::default();
        new.appearance.theme = Theme::Light;
        assert_eq!(
            ConfigChanges::between(&Config::default(), &new),
            ConfigChanges::default()
        );
    }

    #[test]
    fn merge_adds_appearance_to_older_files() {
        let mut config = Config::default();
        config.appearance.theme = Theme::Dark;
        let merged = config
            .merge_into("[search]\nfuzzy_tolerance = 2\n")
            .unwrap();
        assert_eq!(Config::from_toml_str(&merged).unwrap(), config);
        assert!(merged.contains("[appearance]"));
    }

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(Config::from_toml_str("").unwrap(), Config::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let config = Config::from_toml_str("[search]\nfuzzy_tolerance = 1\n").unwrap();
        assert_eq!(config.search.fuzzy_tolerance, 1);
        assert_eq!(
            config.search.format_boost,
            SearchConfig::default().format_boost
        );
        assert_eq!(config.formats, FormatsConfig::default());
    }

    #[test]
    fn missing_formats_are_appended_to_priority() {
        let config = Config::from_toml_str("[formats]\npriority = [\"snap\"]\n").unwrap();
        assert_eq!(config.formats.priority, vec![Snap, Flatpak, Apt, Rpm]);
        assert_eq!(config.formats.rank(Snap), 0);
    }

    #[test]
    fn duplicate_priority_is_rejected() {
        let msg = err_message("[formats]\npriority = [\"snap\", \"snap\"]\n");
        assert!(msg.contains("more than once"), "{msg}");
    }

    #[test]
    fn disabling_everything_is_rejected() {
        let msg = err_message("[formats]\ndisabled = [\"flatpak\", \"snap\", \"apt\", \"rpm\"]\n");
        assert!(msg.contains("at least one format"), "{msg}");
    }

    #[test]
    fn disabled_formats_are_skipped() {
        let config = Config::from_toml_str("[formats]\ndisabled = [\"snap\"]\n").unwrap();
        assert_eq!(
            config.formats.enabled().collect::<Vec<_>>(),
            vec![Flatpak, Apt, Rpm]
        );
    }

    #[test]
    fn legacy_appimage_format_is_ignored() {
        let config = Config::from_toml_str(
            "[formats]\npriority = [\"appimage\", \"snap\"]\ndisabled = [\"appimage\"]\n",
        )
        .unwrap();
        assert_eq!(config.formats.priority, vec![Snap, Flatpak, Apt, Rpm]);
        assert!(config.formats.disabled.is_empty());
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        assert!(err_message("[search]\npopularity_weight = 1.5\n").contains("popularity_weight"));
        assert!(err_message("[search]\nformat_boost = 0.5\n").contains("format_boost"));
        assert!(err_message("[search]\nfuzzy_tolerance = 9\n").contains("fuzzy_tolerance"));
        assert!(err_message("[search]\nrelevance_cutoff = 1.5\n").contains("relevance_cutoff"));
    }

    #[test]
    fn unknown_format_reports_location() {
        let msg = err_message("[formats]\npriority = [\"deb\"]\n");
        assert!(msg.contains("line 2"), "{msg}");
    }

    #[test]
    fn empty_remotes_allowed_only_when_flatpak_disabled() {
        assert!(err_message("[flatpak]\nremotes = []\n").contains("flatpak.remotes"));
        Config::from_toml_str("[formats]\ndisabled = [\"flatpak\"]\n[flatpak]\nremotes = []\n")
            .unwrap();
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.toml");
        let mut config = Config::default();
        config.formats.priority = vec![Snap, Flatpak, Apt, Rpm];
        config.flatpak.scope = FlatpakScope::User;
        config.snap.channel = SnapChannel::Beta;
        config.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), config);
    }

    #[test]
    fn missing_file_writes_template() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atlas/config.toml");
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), DEFAULT_TEMPLATE);
    }

    #[test]
    fn load_error_includes_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[search]\nfuzzy_tolerance = 9\n").unwrap();
        let err = Config::load_from(&path).unwrap_err().to_string();
        assert!(err.contains("config.toml"), "{err}");
    }

    #[test]
    fn path_resolution_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            resolve_path(env(&[(CONFIG_ENV, "/tmp/a.toml"), ("HOME", "/home/u")])),
            Some(PathBuf::from("/tmp/a.toml"))
        );
        assert_eq!(
            resolve_path(env(&[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/home/u")])),
            Some(PathBuf::from("/xdg/atlas/config.toml"))
        );
        assert_eq!(
            resolve_path(env(&[("XDG_CONFIG_HOME", ""), ("HOME", "/home/u")])),
            Some(PathBuf::from("/home/u/.config/atlas/config.toml"))
        );
        assert_eq!(resolve_path(env(&[])), None);
    }

    #[test]
    fn install_dir_tilde_expansion() {
        let home = Path::new("/home/u");
        let mut c = AppImageConfig::default();
        assert_eq!(
            c.resolved_install_dir(home),
            PathBuf::from("/home/u/AppImages")
        );
        c.install_dir = "/opt/apps".into();
        assert_eq!(c.resolved_install_dir(home), PathBuf::from("/opt/apps"));
    }

    #[test]
    fn merge_keeps_template_comments_and_changes_only_edited_values() {
        let mut config = Config::default();
        config.search.format_boost = 2.5;
        config.formats.prefer(Snap);
        let text = config.merge_into(DEFAULT_TEMPLATE).unwrap();
        assert!(text.contains("# Atlas configuration"));
        assert!(text.contains("# How strongly format priority affects ranking"));
        // Comments above an edited line stay.
        assert!(text.contains("# Formats listed first are ranked higher"));
        assert!(text.contains("format_boost = 2.5\n"));
        assert!(text.contains("priority = [\"snap\", \"flatpak\", \"apt\", \"rpm\"]\n"));
        // Untouched values keep their original text.
        assert!(text.contains("fuzzy_tolerance = 2\n"));
        assert_eq!(Config::from_toml_str(&text).unwrap(), config);
    }

    #[test]
    fn merge_unchanged_config_is_identity() {
        let text = Config::default().merge_into(DEFAULT_TEMPLATE).unwrap();
        assert_eq!(text, DEFAULT_TEMPLATE);
        let partial = "# mine\n[snap]\nchannel = \"beta\" # testing\n";
        let config = Config::from_toml_str(partial).unwrap();
        assert_eq!(config.merge_into(partial).unwrap(), partial);
    }

    #[test]
    fn merge_keeps_trailing_comments_and_unknown_keys() {
        let existing = "[snap]\nchannel = \"beta\" # testing\nfuture_key = 1\n";
        let mut config = Config::from_toml_str(existing).unwrap();
        config.snap.channel = SnapChannel::Edge;
        let text = config.merge_into(existing).unwrap();
        assert_eq!(
            text,
            "[snap]\nchannel = \"edge\" # testing\nfuture_key = 1\n"
        );
    }

    #[test]
    fn merge_adds_missing_sections_and_keys() {
        let mut config = Config::default();
        config.flatpak.scope = FlatpakScope::User;
        config.search.fuzzy_tolerance = 1;
        let text = config.merge_into("[search]\nformat_boost = 1.5\n").unwrap();
        assert!(text.contains("fuzzy_tolerance = 1"));
        assert!(text.contains("[flatpak]\nscope = \"user\""));
        // Defaults that did not change are not spelled out.
        assert!(!text.contains("channel"));
        assert_eq!(Config::from_toml_str(&text).unwrap(), config);
    }

    #[test]
    fn merge_writes_f32_values_short() {
        let mut config = Config::default();
        config.search.format_boost = 1.1;
        config.search.popularity_weight = 0.35;
        let text = config.merge_into("").unwrap();
        assert!(text.contains("format_boost = 1.1\n"), "{text}");
        assert!(text.contains("popularity_weight = 0.35\n"), "{text}");
    }

    #[test]
    fn merge_replaces_invalid_values_and_broken_files() {
        let invalid = "# keep me\n[search]\nfuzzy_tolerance = 9\n";
        let text = Config::default().merge_into(invalid).unwrap();
        assert!(text.starts_with("# keep me\n"));
        assert!(text.contains("fuzzy_tolerance = 2"));
        assert_eq!(Config::from_toml_str(&text).unwrap(), Config::default());

        let broken = Config::default().merge_into("[search\n").unwrap();
        assert_eq!(broken, DEFAULT_TEMPLATE);
    }

    #[test]
    fn save_preserving_creates_and_updates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let mut config = Config::default();
        config.snap.channel = SnapChannel::Candidate;
        config.save_preserving(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Atlas configuration"));
        assert!(text.contains("channel = \"candidate\""));
        assert_eq!(Config::load_from(&path).unwrap(), config);
        assert!(!dir.path().join("sub").join("config.toml.tmp").exists());
    }

    #[test]
    fn prefer_and_set_enabled() {
        let mut formats = FormatsConfig::default();
        formats.prefer(Snap);
        assert_eq!(formats.priority, vec![Snap, Flatpak, Apt, Rpm]);
        formats.prefer(Snap);
        assert_eq!(formats.priority, vec![Snap, Flatpak, Apt, Rpm]);
        formats.set_enabled(Flatpak, false);
        formats.set_enabled(Flatpak, false);
        assert_eq!(formats.disabled, vec![Flatpak]);
        formats.set_enabled(Flatpak, true);
        assert!(formats.disabled.is_empty());
    }

    #[test]
    fn install_dir_is_stored_relative_to_home() {
        let home = Path::new("/home/me");
        let mut config = AppImageConfig::default();
        config.set_install_dir(Path::new("/home/me/Apps/AppImages"), home);
        assert_eq!(config.install_dir, "~/Apps/AppImages");
        config.set_install_dir(home, home);
        assert_eq!(config.install_dir, "~");
        config.set_install_dir(Path::new("/opt/apps"), home);
        assert_eq!(config.install_dir, "/opt/apps");
        // Not a path prefix match on characters.
        config.set_install_dir(Path::new("/home/meow"), home);
        assert_eq!(config.install_dir, "/home/meow");
    }

    #[test]
    fn changes_between_configs() {
        let old = Config::default();
        assert_eq!(ConfigChanges::between(&old, &old), ConfigChanges::default());

        let mut new = old.clone();
        new.search.format_boost = 3.0;
        new.formats.prefer(Snap);
        let changes = ConfigChanges::between(&old, &new);
        assert!(changes.index && !changes.catalog && !changes.appimage);

        let mut hidden = old.clone();
        hidden.formats.set_enabled(Snap, false);
        let changes = ConfigChanges::between(&old, &hidden);
        assert!(changes.index && !changes.catalog);
        // Showing it again needs its catalog, which was never loaded.
        let changes = ConfigChanges::between(&hidden, &old);
        assert!(changes.index && changes.catalog);

        let mut channel = old.clone();
        channel.snap.channel = SnapChannel::Beta;
        assert!(ConfigChanges::between(&old, &channel).catalog);

        let mut dir = old.clone();
        dir.appimage.install_dir = "~/Apps".into();
        let changes = ConfigChanges::between(&old, &dir);
        assert!(changes.appimage && !changes.index && !changes.catalog);
    }

    #[test]
    fn legacy_notification_switches_fold_into_enabled() {
        let parse = |text: &str| Config::from_toml_str(text).unwrap().notifications.enabled;
        assert!(parse("[notifications]\noperations=true\nupdates=true"));
        assert!(!parse("[notifications]\nupdates=false"));
        assert!(!parse("[notifications]\nautomatic_checks=false"));
        assert!(parse("[notifications]\nenabled=true\noperations=false"));
        let old = "[notifications]\noperations = false\nupdates = true\n";
        let config = Config::from_toml_str(old).unwrap();
        let text = config.merge_into(old).unwrap();
        assert!(!text.contains("operations"), "{text}");
        assert!(!text.contains("updates"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
        assert_eq!(Config::from_toml_str(&text).unwrap(), config);
    }

    #[test]
    fn legacy_snap_updates_key_is_ignored_and_dropped_on_save() {
        let text = "[snap]\nchannel = \"beta\"\nself_updates = true\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let config = Config::from_toml_str(text).unwrap();
        assert_eq!(config.snap.channel, SnapChannel::Beta);
        config.save_preserving(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("self_updates"), "{saved}");
        assert!(saved.contains("channel = \"beta\""), "{saved}");
    }

    #[test]
    fn legacy_verified_keys_are_ignored_and_dropped_on_save() {
        let old = "[search]\n# Rank verified higher.\nprefer_verified = true\n\
                   verified_boost = 1.2\nformat_boost = 2.0\n";
        let config = Config::from_toml_str(old).unwrap();
        assert!(!config.formats.only_verified);
        let text = config.merge_into(old).unwrap();
        assert!(!text.contains("prefer_verified"), "{text}");
        assert!(!text.contains("verified_boost"), "{text}");
        assert!(text.contains("format_boost = 2.0"));
    }

    #[test]
    fn only_verified_hides_unverified_packages_unless_installed() {
        use crate::model::InstallState;
        let mut formats = FormatsConfig::default();
        let mut package = Package::new(Flatpak, "dev.zed.Zed", "Zed");
        assert!(formats.shows(&package));
        formats.only_verified = true;
        assert!(!formats.shows(&package));
        package.state = InstallState::Installed { version: None };
        assert!(formats.shows(&package));
        package.state = InstallState::NotInstalled;
        package.verified = true;
        assert!(formats.shows(&package));
        formats.set_enabled(Flatpak, false);
        assert!(!formats.shows(&package));
    }
}
