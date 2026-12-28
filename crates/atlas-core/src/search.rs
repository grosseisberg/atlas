//! Search engine.
//!
//! Typo-tolerant matching over a local index with weighted fields
//! (name > keywords > summary > developer/categories/ids > description),
//! plus ranking boosts for the user's preferred formats and popularity
//! (ADR-010). Packages the store does not show (disabled format, or an
//! unverified publisher with `only_verified`) do not count.
//!
//! All text is normalized (lowercase, diacritics folded) and split into
//! tokens. Unique tokens form a vocabulary; a query token is matched against
//! the vocabulary once (exact, prefix or within an edit distance), and each
//! app is then scored by looking up its field tokens.
//!
//! Relevance filtering (ADR-022): typo matches only count for a query token
//! that matches nothing exactly or as a prefix, packages without store
//! metadata ([`Package::bare`](crate::model::Package::bare)) only match by
//! name, and results scoring far below the best one are dropped.
//!
//! A query may start with a format filter (`apt:`, `rpm:`, `flatpak:`/`flp:`,
//! `snap:`/`snp:`, ADR-031): only apps the store shows in that format match,
//! and the format preference boost does not apply.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::config::{FormatsConfig, SearchConfig};
use crate::model::{App, PackageFormat};

/// Searchable fields, from most to least important.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Keywords,
    Summary,
    Meta,
    Description,
}

impl Field {
    const ALL: [Field; 5] = [
        Self::Name,
        Self::Keywords,
        Self::Summary,
        Self::Meta,
        Self::Description,
    ];

    fn weight(self) -> f32 {
        match self {
            Self::Name => 10.0,
            Self::Keywords => 5.0,
            Self::Summary => 3.0,
            Self::Meta => 2.0,
            Self::Description => 1.0,
        }
    }
}

/// Match quality of a query token against a vocabulary token.
const EXACT: f32 = 1.0;
const PREFIX: f32 = 0.75;
/// Quality of a fuzzy match with edit distance 1; each further edit costs [`FUZZY_STEP`].
const FUZZY: f32 = 0.6;
const FUZZY_STEP: f32 = 0.15;
/// Fuzzy match against the start of a longer token (last query token only).
const FUZZY_PREFIX: f32 = 0.45;

/// Extra text score when the whole query equals the app name.
const NAME_EXACT_BONUS: f32 = 10.0;
/// Extra text score when the app name starts with the whole query.
const NAME_PREFIX_BONUS: f32 = 4.0;

/// One search result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchHit {
    /// Index into the `apps` slice the index was built from.
    pub app: usize,
    pub score: f32,
}

/// A query split into its optional format filter and the text to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query<'a> {
    /// Only apps offered in this format match.
    pub format: Option<PackageFormat>,
    pub text: &'a str,
}

impl<'a> Query<'a> {
    /// Splits off a leading format filter (`apt:fastfetch`, `snp: spotify`).
    /// Unknown prefixes stay part of the text.
    pub fn parse(query: &'a str) -> Self {
        let trimmed = query.trim_start();
        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let format = match prefix.trim().to_lowercase().as_str() {
                "apt" => Some(PackageFormat::Apt),
                "rpm" | "dnf" => Some(PackageFormat::Rpm),
                "flatpak" | "flp" => Some(PackageFormat::Flatpak),
                "snap" | "snp" => Some(PackageFormat::Snap),
                _ => None,
            };
            if format.is_some() {
                return Self {
                    format,
                    text: rest.trim(),
                };
            }
        }
        Self {
            format: None,
            text: query.trim(),
        }
    }
}

/// Pre-processed data for one app.
#[derive(Debug)]
struct Entry {
    /// Token ids per field, deduplicated, indexed like [`Field::ALL`].
    fields: [Vec<u32>; 5],
    /// Normalized names without separators (app name, package names and
    /// short ids), for whole-query bonuses.
    compact_names: Vec<String>,
    /// Normalized name, used to break score ties.
    sort_name: String,
    /// Multiplier from format and popularity boosts.
    boost: f32,
    /// Multiplier from the popularity boost alone, for filtered queries.
    popularity_boost: f32,
    /// Formats the store shows for this app.
    formats: Vec<PackageFormat>,
    /// Every shown package is bare: only the name fields are searched.
    name_only: bool,
    /// Every package is hidden: only its full name finds the app.
    full_name_only: bool,
}

/// Working memory while building an index.
#[derive(Default)]
struct Seen {
    /// Number of the app being indexed, from 1.
    entry: u32,
    /// Per field, the last app each token was added for: a description
    /// repeats most of its words.
    last: [Vec<u32>; 5],
    /// Normalized text, reused.
    text: String,
}

/// In-memory search index over a list of apps.
#[derive(Debug)]
pub struct SearchIndex {
    vocab: Vec<Box<[char]>>,
    vocab_ids: HashMap<String, u32>,
    entries: Vec<Entry>,
    fuzzy_tolerance: u8,
    relevance_cutoff: f32,
}

impl SearchIndex {
    /// Builds an index over `apps`. Apps with no package in an enabled format
    /// are left out of the results. Boosts are computed from the given config,
    /// so the index must be rebuilt when it changes.
    pub fn build(apps: &[App], formats: &FormatsConfig, search: &SearchConfig) -> Self {
        let ranking = without_absent_native(apps, formats);
        let mut index = Self {
            vocab: Vec::new(),
            vocab_ids: HashMap::new(),
            entries: Vec::with_capacity(apps.len()),
            fuzzy_tolerance: search.fuzzy_tolerance,
            relevance_cutoff: search.relevance_cutoff.clamp(0.0, 1.0),
        };
        let mut seen = Seen::default();
        for app in apps {
            let entry = index.entry(app, &ranking, search, &mut seen);
            index.entries.push(entry);
        }
        index
    }

    /// Adds an app found later (`Backend::find`). Its number is the next one,
    /// as if it had been last in the `apps` of [`SearchIndex::build`].
    pub fn push(&mut self, app: &App, formats: &FormatsConfig, search: &SearchConfig) {
        let ranking = without_absent_native(std::slice::from_ref(app), formats);
        let entry = self.entry(app, &ranking, search, &mut Seen::default());
        self.entries.push(entry);
    }

    /// Number of indexed apps (including ones hidden by disabled formats).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns up to `limit` best matches, highest score first.
    /// A leading format filter is honoured (see [`Query::parse`]).
    /// Every query token must match somewhere in the app; the last token also
    /// matches as a prefix, so results appear while typing. Results whose
    /// text score is below the configured share of the best one are dropped.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let query = Query::parse(query);
        let tokens = tokenize(query.text);
        if tokens.is_empty() || limit == 0 {
            return Vec::new();
        }
        let compact_query: String = tokens.concat();
        let matches: Vec<Vec<f32>> = tokens
            .iter()
            .enumerate()
            .map(|(i, token)| self.match_vocab(token, i + 1 == tokens.len()))
            .collect();

        let scored: Vec<(SearchHit, f32)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| match query.format {
                Some(format) => entry.formats.contains(&format),
                None => !entry.formats.is_empty(),
            })
            .filter(|(_, entry)| {
                !entry.full_name_only || entry.compact_names.contains(&compact_query)
            })
            .filter_map(|(i, entry)| {
                let (relevance, bonus) = text_score(entry, &matches, &compact_query)?;
                let boost = match query.format {
                    Some(_) => entry.popularity_boost,
                    None => entry.boost,
                };
                let hit = SearchHit {
                    app: i,
                    score: (relevance + bonus) * boost,
                };
                Some((hit, relevance))
            })
            .collect();
        let best = scored.iter().map(|&(_, r)| r).fold(0.0f32, f32::max);
        let threshold = best * self.relevance_cutoff;
        let mut hits: Vec<SearchHit> = scored
            .into_iter()
            .filter(|&(_, relevance)| relevance >= threshold)
            .map(|(hit, _)| hit)
            .collect();

        let cmp = |a: &SearchHit, b: &SearchHit| self.compare(a, b);
        if hits.len() > limit {
            hits.select_nth_unstable_by(limit - 1, cmp);
            hits.truncate(limit);
        }
        hits.sort_unstable_by(cmp);
        hits
    }

    /// Orders hits by score, then shorter name, then name.
    fn compare(&self, a: &SearchHit, b: &SearchHit) -> Ordering {
        let (ea, eb) = (&self.entries[a.app], &self.entries[b.app]);
        b.score
            .total_cmp(&a.score)
            .then_with(|| ea.sort_name.len().cmp(&eb.sort_name.len()))
            .then_with(|| ea.sort_name.cmp(&eb.sort_name))
            .then_with(|| a.app.cmp(&b.app))
    }

    /// Quality of every vocabulary token for one query token (0.0 = no match).
    /// Typo matches are only tried when no token matches exactly or as a
    /// prefix: "gimp" must not find "simple", but "fierfox" finds "firefox".
    fn match_vocab(&self, query: &str, is_last: bool) -> Vec<f32> {
        let mut quality = vec![0.0f32; self.vocab.len()];
        let q: Vec<char> = query.chars().collect();
        let max_edits = allowed_edits(q.len(), self.fuzzy_tolerance);

        let mut found = false;
        if let Some(&id) = self.vocab_ids.get(query) {
            quality[id as usize] = EXACT;
            found = true;
        }
        for (id, token) in self.vocab.iter().enumerate() {
            if token.len() > q.len() && token.starts_with(&q) {
                quality[id] = PREFIX;
                found = true;
            }
        }
        if found || max_edits == 0 {
            return quality;
        }
        for (id, token) in self.vocab.iter().enumerate() {
            if token.len().abs_diff(q.len()) <= max_edits
                && let Some(d) = edit_distance(&q, token, max_edits)
            {
                quality[id] = FUZZY - FUZZY_STEP * (d.saturating_sub(1)) as f32;
                continue;
            }
            if is_last
                && token.len() > q.len()
                && edit_distance(&q, &token[..q.len()], max_edits).is_some()
            {
                quality[id] = FUZZY_PREFIX;
            }
        }
        quality
    }

    fn entry(
        &mut self,
        app: &App,
        formats: &FormatsConfig,
        search: &SearchConfig,
        seen: &mut Seen,
    ) -> Entry {
        let mut fields: [Vec<u32>; 5] = Default::default();
        seen.entry += 1;
        let mut add = |index: &mut Self, field: Field, text: &str| {
            let ids = &mut fields[field as usize];
            seen.text.clear();
            normalize_into(text, &mut seen.text);
            for token in tokens_of(&seen.text) {
                let id = index.token_id(token);
                let last = &mut seen.last[field as usize];
                if last.len() <= id as usize {
                    last.resize(id as usize + 1, 0);
                }
                if last[id as usize] != seen.entry {
                    last[id as usize] = seen.entry;
                    ids.push(id);
                }
            }
        };

        add(self, Field::Name, &app.name);
        let name_tokens = tokenize(&app.name);
        let compact_name = name_tokens.concat();
        if name_tokens.len() > 1 {
            // "Libre Office" also matches the query "libreoffice".
            add(self, Field::Name, &compact_name);
        }
        let mut compact_names = vec![compact_name];
        let mut add_compact = |text: &str| {
            let compact = tokenize(text).concat();
            if !compact.is_empty() && !compact_names.contains(&compact) {
                compact_names.push(compact);
            }
        };
        add(self, Field::Summary, &app.summary);
        for package in &app.packages {
            if package.name != app.name {
                add(self, Field::Name, &package.name);
            }
            // "gimp" is an exact match for "GNU Image Manipulation Program".
            add_compact(&package.name);
            for keyword in &package.keywords {
                add(self, Field::Keywords, keyword);
            }
            if package.summary != app.summary {
                add(self, Field::Summary, &package.summary);
            }
            add(self, Field::Meta, &package.id);
            // The last id segment is often the short name: `org.gimp.GIMP` → `gimp`.
            if let Some(short) = package.id.rsplit('.').next() {
                add(self, Field::Name, short);
                add_compact(short);
            }
            if let Some(developer) = &package.developer {
                add(self, Field::Meta, developer);
            }
            for category in &package.categories {
                add(self, Field::Meta, category);
            }
            add(self, Field::Description, &package.description);
        }

        let mut shown = app.packages.iter().filter(|p| formats.shows(p)).peekable();
        let name_only = shown.peek().is_some() && shown.all(|p| p.bare);
        let mut shown_formats: Vec<_> = app
            .packages
            .iter()
            .filter(|p| formats.shows(p))
            .map(|p| p.format)
            .collect();
        shown_formats.dedup();
        Entry {
            fields,
            sort_name: normalize(&app.name),
            compact_names,
            boost: boost(app, formats, search),
            popularity_boost: popularity_boost(app, formats, search),
            formats: shown_formats,
            name_only,
            full_name_only: app.packages.iter().all(|p| p.hidden),
        }
    }

    fn token_id(&mut self, token: &str) -> u32 {
        if let Some(&id) = self.vocab_ids.get(token) {
            return id;
        }
        // The vocabulary of real catalogs is far below u32::MAX.
        let id = self.vocab.len() as u32;
        self.vocab.push(token.chars().collect());
        self.vocab_ids.insert(token.to_owned(), id);
        id
    }
}

/// Relevance (sum of the best weighted match per query token) and the
/// whole-query name bonus, or `None` if a token matches nothing.
fn text_score(entry: &Entry, matches: &[Vec<f32>], compact_query: &str) -> Option<(f32, f32)> {
    let fields: &[Field] = if entry.name_only {
        &[Field::Name]
    } else {
        &Field::ALL
    };
    let mut total = 0.0;
    for quality in matches {
        let mut best = 0.0f32;
        for &field in fields {
            let weight = field.weight();
            if weight <= best {
                // Later fields cannot beat the current best.
                break;
            }
            for &id in &entry.fields[field as usize] {
                best = best.max(weight * quality[id as usize]);
            }
        }
        if best == 0.0 {
            return None;
        }
        total += best;
    }
    let names = &entry.compact_names;
    let bonus = if names.iter().any(|n| n == compact_query) {
        NAME_EXACT_BONUS
    } else if names.iter().any(|n| n.starts_with(compact_query)) {
        NAME_PREFIX_BONUS
    } else {
        0.0
    };
    Some((total, bonus))
}

/// `formats` without the distribution format this system does not have (RPM
/// on Debian, APT on Fedora), which would otherwise take a ranking slot.
fn without_absent_native(apps: &[App], formats: &FormatsConfig) -> FormatsConfig {
    let native = apps
        .iter()
        .flat_map(|a| &a.packages)
        .map(|p| p.format)
        .find(|f| f.is_native())
        .unwrap_or(PackageFormat::Apt);
    let mut formats = formats.clone();
    formats.priority.retain(|f| !f.is_native() || *f == native);
    formats
}

/// Ranking multiplier for an app; `0.0` when the store shows none of its packages.
fn boost(app: &App, formats: &FormatsConfig, search: &SearchConfig) -> f32 {
    let enabled: Vec<_> = app.packages.iter().filter(|p| formats.shows(p)).collect();
    let Some(best_rank) = enabled.iter().map(|p| formats.rank(p.format)).min() else {
        return 0.0;
    };

    // The most preferred format gets the full boost, the least preferred none.
    let slots = formats.enabled().count().saturating_sub(1).max(1);
    let position = formats
        .enabled()
        .position(|f| formats.rank(f) == best_rank)
        .unwrap_or(slots);
    let share = slots.saturating_sub(position) as f32 / slots as f32;
    let boost = 1.0 + (search.format_boost - 1.0).max(0.0) * share;
    boost * popularity_boost(app, formats, search)
}

/// Ranking multiplier from the popularity of the app's shown packages.
fn popularity_boost(app: &App, formats: &FormatsConfig, search: &SearchConfig) -> f32 {
    let popularity = app
        .packages
        .iter()
        .filter(|p| formats.shows(p))
        .filter_map(|p| p.popularity)
        .fold(0.0f32, f32::max)
        .clamp(0.0, 1.0);
    1.0 + search.popularity_weight.max(0.0) * popularity
}

/// Allowed edit distance for a query token of `len` characters.
fn allowed_edits(len: usize, tolerance: u8) -> usize {
    let cap = match len {
        0..=3 => 0,
        4..=7 => 1,
        _ => usize::MAX,
    };
    cap.min(tolerance as usize)
}

/// Optimal string alignment distance (Levenshtein plus adjacent
/// transpositions), or `None` if it exceeds `max`.
fn edit_distance(a: &[char], b: &[char], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let width = b.len() + 1;
    let mut prev2 = vec![0usize; width];
    let mut prev: Vec<usize> = (0..width).collect();
    let mut cur = vec![0usize; width];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut value = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = value.min(prev2[j - 2] + 1);
            }
            cur[j] = value;
            row_min = row_min.min(value);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    let distance = prev[b.len()];
    (distance <= max).then_some(distance)
}

/// Lowercases text and folds diacritics (`Ş` → `s`, `é` → `e`, `ß` → `ss`).
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    normalize_into(text, &mut out);
    out
}

/// Appends normalized `text` to `out`.
fn normalize_into(text: &str, out: &mut String) {
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        for lower in c.to_lowercase() {
            fold(lower, out);
        }
    }
}

/// The alphanumeric tokens of normalized text.
fn tokens_of(normalized: &str) -> impl Iterator<Item = &str> {
    normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
}

/// Splits normalized text into alphanumeric tokens.
pub fn tokenize(text: &str) -> Vec<String> {
    tokens_of(&normalize(text)).map(str::to_owned).collect()
}

/// Appends `c` (already lowercase) without its diacritics.
fn fold(c: char, out: &mut String) {
    let base = match c {
        // Combining marks, e.g. the dot left by lowercasing `İ`.
        '\u{0300}'..='\u{036f}' => return,
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => 's',
        'ţ' | 'ť' | 'ŧ' | 'ț' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        'ß' => {
            out.push_str("ss");
            return;
        }
        'æ' => {
            out.push_str("ae");
            return;
        }
        'œ' => {
            out.push_str("oe");
            return;
        }
        other => other,
    };
    out.push(base);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Package, PackageFormat};

    use PackageFormat::{Apt, Flatpak, Snap};

    fn app(format: PackageFormat, name: &str, summary: &str) -> App {
        let mut package = Package::new(format, name.to_lowercase(), name);
        package.summary = summary.into();
        App::from_package(package)
    }

    fn sample() -> Vec<App> {
        vec![
            app(Flatpak, "Firefox", "Fast, private web browser"),
            app(Flatpak, "Thunderbird", "Email and calendar client"),
            app(Snap, "Chromium", "Open source web browser"),
            app(Flatpak, "GIMP", "Image editor"),
            app(Flatpak, "LibreOffice", "Office suite"),
            app(Snap, "Fire Tools", "Utilities"),
            app(Flatpak, "Şarkı Çalar", "Müzik çalar"),
        ]
    }

    fn names(apps: &[App], hits: &[SearchHit]) -> Vec<String> {
        hits.iter().map(|h| apps[h.app].name.clone()).collect()
    }

    /// Flatpak and Snap only, so the sample's two formats get the full and no format boost.
    fn two_formats() -> FormatsConfig {
        FormatsConfig {
            disabled: vec![Apt],
            ..FormatsConfig::default()
        }
    }

    fn search(apps: &[App], query: &str) -> Vec<String> {
        let index = SearchIndex::build(apps, &two_formats(), &SearchConfig::default());
        names(apps, &index.search(query, 10))
    }

    #[test]
    fn normalize_folds_diacritics() {
        assert_eq!(normalize("Şarkı ÇALAR İzmir"), "sarki calar izmir");
        assert_eq!(normalize("Straße Café"), "strasse cafe");
        assert_eq!(
            tokenize("org.mozilla.Firefox"),
            ["org", "mozilla", "firefox"]
        );
    }

    #[test]
    fn edit_distance_bounds() {
        let d = |a: &str, b: &str, max| {
            let a: Vec<char> = a.chars().collect();
            let b: Vec<char> = b.chars().collect();
            edit_distance(&a, &b, max)
        };
        assert_eq!(d("firefox", "firefox", 2), Some(0));
        assert_eq!(d("fierfox", "firefox", 2), Some(1)); // transposition
        assert_eq!(d("firfox", "firefox", 2), Some(1));
        assert_eq!(d("frfx", "firefox", 2), None);
        assert_eq!(d("gimp", "gump", 0), None);
    }

    #[test]
    fn allowed_edits_by_length() {
        assert_eq!(allowed_edits(3, 2), 0);
        assert_eq!(allowed_edits(5, 2), 1);
        assert_eq!(allowed_edits(9, 2), 2);
        assert_eq!(allowed_edits(9, 0), 0);
    }

    #[test]
    fn exact_name_first() {
        assert_eq!(search(&sample(), "firefox")[0], "Firefox");
        assert_eq!(search(&sample(), "GIMP"), ["GIMP"]);
    }

    #[test]
    fn typos_are_tolerated() {
        assert_eq!(search(&sample(), "fierfox")[0], "Firefox");
        assert_eq!(search(&sample(), "thunderbrid")[0], "Thunderbird");
        // Short tokens must match exactly.
        assert!(search(&sample(), "gmp").is_empty());
    }

    #[test]
    fn last_token_matches_as_prefix() {
        assert_eq!(search(&sample(), "thund")[0], "Thunderbird");
        assert_eq!(search(&sample(), "fire"), ["Firefox", "Fire Tools"]);
        // Typo inside a partially typed word.
        assert_eq!(search(&sample(), "thudner")[0], "Thunderbird");
    }

    #[test]
    fn all_tokens_must_match() {
        assert_eq!(search(&sample(), "web browser"), ["Firefox", "Chromium"]);
        assert!(search(&sample(), "web editor").is_empty());
    }

    #[test]
    fn diacritics_are_ignored() {
        assert_eq!(search(&sample(), "sarki")[0], "Şarkı Çalar");
        assert_eq!(search(&sample(), "ŞARKI çalar")[0], "Şarkı Çalar");
    }

    #[test]
    fn compact_name_matches() {
        assert_eq!(search(&sample(), "libre office")[0], "LibreOffice");
        assert_eq!(search(&sample(), "firetools")[0], "Fire Tools");
    }

    #[test]
    fn last_id_segment_counts_as_name() {
        let mut gimp = Package::new(Flatpak, "org.gimp.GIMP", "GNU Image Manipulation Program");
        gimp.summary = "Create images and edit photographs".into();
        let apps = vec![
            app(Flatpak, "gImageReader", "OCR front-end"),
            App::from_package(gimp),
        ];
        assert_eq!(search(&apps, "gimp")[0], "GNU Image Manipulation Program");
    }

    #[test]
    fn name_beats_description() {
        let mut apps = sample();
        apps[1].packages[0].description = "Works well with Firefox".into();
        let config = SearchConfig {
            relevance_cutoff: 0.0,
            ..SearchConfig::default()
        };
        let index = SearchIndex::build(&apps, &two_formats(), &config);
        assert_eq!(
            names(&apps, &index.search("firefox", 10)),
            ["Firefox", "Thunderbird"]
        );
        // With the default cutoff the description-only match is hidden.
        assert_eq!(search(&apps, "firefox"), ["Firefox"]);
    }

    #[test]
    fn preferred_format_wins_ties() {
        let apps = vec![
            app(Flatpak, "Editor One", "Text editor"),
            app(Snap, "Editor Two", "Text editor"),
        ];
        let mut formats = FormatsConfig::default();
        assert_eq!(search(&apps, "text editor")[0], "Editor One");

        formats.priority = vec![Snap, Flatpak];
        let index = SearchIndex::build(&apps, &formats, &SearchConfig::default());
        assert_eq!(
            names(&apps, &index.search("text editor", 10))[0],
            "Editor Two"
        );
    }

    #[test]
    fn query_parses_format_prefix() {
        let parse = Query::parse;
        assert_eq!(parse("apt:fastfetch").format, Some(Apt));
        assert_eq!(parse("apt:fastfetch").text, "fastfetch");
        assert_eq!(parse("  FLP: gimp ").format, Some(Flatpak));
        assert_eq!(parse("  FLP: gimp ").text, "gimp");
        assert_eq!(parse("flatpak:gimp").format, Some(Flatpak));
        assert_eq!(parse("snp:x").format, Some(Snap));
        assert_eq!(parse("snap :x").format, Some(Snap));
        assert_eq!(parse("snap:").text, "");
        // Unknown prefixes are plain text.
        let plain = parse("c++: compiler");
        assert_eq!(plain.format, None);
        assert_eq!(plain.text, "c++: compiler");
        assert_eq!(parse("firefox").format, None);
    }

    #[test]
    fn format_filter_limits_results() {
        let apps = sample();
        assert_eq!(search(&apps, "snap:browser"), ["Chromium"]);
        assert_eq!(search(&apps, "snp:fire"), ["Fire Tools"]);
        assert_eq!(search(&apps, "flp:fire"), ["Firefox"]);
        assert!(search(&apps, "snap:").is_empty());
        // A disabled format finds nothing.
        assert!(search(&apps, "apt:firefox").is_empty());
    }

    #[test]
    fn format_filter_ignores_format_preference() {
        let mut flatpak = app(Flatpak, "Editor", "Text editor");
        flatpak
            .packages
            .push(Package::new(Snap, "editor", "Editor"));
        let apps = vec![flatpak, app(Snap, "Editor Pro", "Text editor")];
        let index = SearchIndex::build(&apps, &two_formats(), &SearchConfig::default());
        let hits = index.search("snap:text editor", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].score, hits[1].score);
    }

    #[test]
    fn popularity_boost() {
        let mut apps = vec![
            app(Flatpak, "Notes A", "Notes"),
            app(Flatpak, "Notes B", "Notes"),
        ];
        // Verified publishers are not ranked higher; they are filtered instead.
        apps[1].packages[0].verified = true;
        apps[0].packages[0].popularity = Some(1.0);
        let mut config = SearchConfig::default();
        let index = SearchIndex::build(&apps, &FormatsConfig::default(), &config);
        assert_eq!(names(&apps, &index.search("notes", 10))[0], "Notes A");

        config.popularity_weight = 0.0;
        let index = SearchIndex::build(&apps, &FormatsConfig::default(), &config);
        let hits = index.search("notes", 10);
        assert_eq!(hits[0].score, hits[1].score);
    }

    #[test]
    fn only_verified_hides_apps_without_a_shown_package() {
        let mut apps = vec![
            app(Flatpak, "Notes A", "Notes"),
            app(Flatpak, "Notes B", "Notes"),
        ];
        apps[1].packages[0].verified = true;
        let formats = FormatsConfig {
            only_verified: true,
            ..FormatsConfig::default()
        };
        let index = SearchIndex::build(&apps, &formats, &SearchConfig::default());
        assert_eq!(names(&apps, &index.search("notes", 10)), ["Notes B"]);
    }

    #[test]
    fn disabled_formats_are_hidden() {
        let formats = FormatsConfig {
            disabled: vec![Snap],
            ..FormatsConfig::default()
        };
        let apps = sample();
        let index = SearchIndex::build(&apps, &formats, &SearchConfig::default());
        assert_eq!(names(&apps, &index.search("fire", 10)), ["Firefox"]);
    }

    #[test]
    fn limit_and_empty_query() {
        let apps = sample();
        let index = SearchIndex::build(&apps, &two_formats(), &SearchConfig::default());
        assert!(index.search("  ", 10).is_empty());
        assert!(index.search("fire", 0).is_empty());
        assert_eq!(names(&apps, &index.search("fire", 1)), ["Firefox"]);
        assert_eq!(index.len(), apps.len());
    }

    #[test]
    fn package_name_counts_as_exact_name() {
        let mut gimp = Package::new(Flatpak, "org.gimp.GIMP", "GNU Image Manipulation Program");
        gimp.summary = "Image editor".into();
        let apps = vec![
            app(Flatpak, "Plugins GIMP", "Plugins"),
            App::from_package(gimp),
        ];
        assert_eq!(
            search(&apps, "gimp"),
            ["GNU Image Manipulation Program", "Plugins GIMP"]
        );
    }

    #[test]
    fn typos_only_count_without_exact_matches() {
        let apps = vec![
            app(Flatpak, "GIMP", "Image editor"),
            app(Flatpak, "Simple Notes", "Notes"),
            app(Flatpak, "Signal", "Private messenger"),
            app(Flatpak, "Signage Player", "Digital signage"),
        ];
        assert_eq!(search(&apps, "gimp"), ["GIMP"]);
        assert_eq!(search(&apps, "signal"), ["Signal"]);
        // No token is spelled "signl": typo matching still applies.
        assert_eq!(search(&apps, "signl")[0], "Signal");
    }

    #[test]
    fn weak_matches_are_hidden_next_to_strong_ones() {
        let mut apps = vec![
            app(Flatpak, "VLC", "Media player"),
            app(Flatpak, "Grid Player", "Play videos, like vlc"),
            app(Flatpak, "Streamer", "Streams video"),
        ];
        apps[2].packages[0].description = "Works with VLC".into();
        assert_eq!(search(&apps, "vlc"), ["VLC", "Grid Player"]);

        // Only description matches: nothing better exists, so they stay.
        assert_eq!(search(&apps, "works"), ["Streamer"]);

        let config = SearchConfig {
            relevance_cutoff: 0.0,
            ..SearchConfig::default()
        };
        let index = SearchIndex::build(&apps, &two_formats(), &config);
        assert_eq!(index.search("vlc", 10).len(), 3);
    }

    #[test]
    fn bare_packages_match_only_by_name() {
        let mut tool = Package::new(Apt, "jtdx", "jtdx");
        tool.summary = "Weak signal operating".into();
        tool.bare = true;
        let mut estimator = Package::new(Apt, "signal-estimator", "signal-estimator");
        estimator.bare = true;
        let mut apps = vec![
            App::from_package(tool),
            App::from_package(estimator),
            app(Flatpak, "Radio", "Weak signal decoder"),
        ];
        let config = SearchConfig {
            relevance_cutoff: 0.0,
            ..SearchConfig::default()
        };
        let index = SearchIndex::build(&apps, &FormatsConfig::default(), &config);
        assert_eq!(
            names(&apps, &index.search("signal", 10)),
            ["signal-estimator", "Radio"]
        );

        // Merged with a package that has metadata, the summary counts again.
        let flatpak = Package::new(Flatpak, "org.jtdx", "jtdx");
        apps[0].packages.push(flatpak);
        let index = SearchIndex::build(&apps, &FormatsConfig::default(), &config);
        assert_eq!(index.search("signal", 10).len(), 3);
    }

    #[test]
    fn hidden_packages_need_their_full_name() {
        let formats = FormatsConfig::default();
        let config = SearchConfig::default();
        let mut apps = vec![app(Flatpak, "Fuse", "Emulator")];
        let mut index = SearchIndex::build(&apps, &formats, &config);
        let mut library = Package::new(PackageFormat::Rpm, "fuse-libs", "fuse-libs");
        library.bare = true;
        library.hidden = true;
        apps.push(App::from_package(library));
        index.push(&apps[1], &formats, &config);
        assert_eq!(names(&apps, &index.search("fuse-libs", 10)), ["fuse-libs"]);
        assert_eq!(
            names(&apps, &index.search("rpm:fuse-libs", 10)),
            ["fuse-libs"]
        );
        assert_eq!(names(&apps, &index.search("fuse", 10)), ["Fuse"]);
        assert_eq!(names(&apps, &index.search("fuse-lib", 10)).len(), 0);
    }

    /// Synthetic benchmark over 10 000 apps. Run with
    /// `cargo test -p atlas-core --release -- --ignored --nocapture bench_synthetic`.
    #[test]
    #[ignore = "benchmark"]
    fn bench_synthetic() {
        const SYLLABLES: [&str; 16] = [
            "ka", "lo", "mi", "ter", "fox", "bra", "cel", "dun", "pix", "or", "sen", "vu", "gra",
            "ne", "tor", "lis",
        ];
        let mut seed = 0x2545_f491_u64;
        let mut word = || {
            let mut w = String::new();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                w.push_str(SYLLABLES[(seed % 16) as usize]);
            }
            w
        };
        let apps: Vec<App> = (0..10_000)
            .map(|i| {
                let mut package = Package::new(Flatpak, format!("app{i}"), word());
                package.summary = (0..6).map(|_| word()).collect::<Vec<_>>().join(" ");
                package.description = (0..60).map(|_| word()).collect::<Vec<_>>().join(" ");
                package.keywords = (0..4).map(|_| word()).collect();
                App::from_package(package)
            })
            .collect();

        let start = std::time::Instant::now();
        let index = SearchIndex::build(&apps, &FormatsConfig::default(), &SearchConfig::default());
        println!(
            "built {} apps / {} tokens in {:?}",
            index.len(),
            index.vocab.len(),
            start.elapsed()
        );
        for query in ["kalofox", "kalofxo", "terbra celdun", "k", "pixorsen vu"] {
            let start = std::time::Instant::now();
            let hits = index.search(query, 50);
            println!("{query:>14}: {} hits in {:?}", hits.len(), start.elapsed());
        }
    }

    /// Builds the index over the real catalogs and times some queries. Run with
    /// `cargo test -p atlas-core --release -- --ignored --nocapture live_search`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs flatpak, snapd and network access"]
    async fn live_search() {
        use crate::backends::{Backend, flatpak::FlatpakBackend, snap::SnapBackend};
        use crate::config::Config;
        use std::sync::Arc;

        let config = Config::default();
        let backends: Vec<Arc<dyn Backend>> = vec![
            Arc::new(FlatpakBackend::new(config.flatpak.clone())),
            Arc::new(SnapBackend::new(config.snap.clone())),
        ];
        let loaded = crate::catalog::load(&backends, &config.formats).await;

        let start = std::time::Instant::now();
        let index = SearchIndex::build(&loaded.apps, &config.formats, &config.search);
        println!(
            "built {} apps / {} tokens in {:?}",
            index.len(),
            index.vocab.len(),
            start.elapsed()
        );
        let mut slowest = std::time::Duration::ZERO;
        for query in [
            "firefox",
            "fierfox",
            "vlc",
            "telegram",
            "visual studio code",
            "obsidain",
            "photo editor",
            "spotify",
            "libreoffice",
            "g",
            "gim",
            "steam",
        ] {
            let start = std::time::Instant::now();
            let hits = index.search(query, 50);
            let took = start.elapsed();
            slowest = slowest.max(took);
            let top: Vec<String> = hits
                .iter()
                .take(5)
                .map(|h| {
                    let app = &loaded.apps[h.app];
                    let formats: Vec<_> = app.formats().map(|f| f.as_str()).collect();
                    format!("{} [{}] {:.1}", app.name, formats.join(","), h.score)
                })
                .collect();
            println!(
                "{query:>20} ({:>3} hits, {took:?}): {}",
                hits.len(),
                top.join(" | ")
            );
        }
        println!("slowest query: {slowest:?}");
    }
}
