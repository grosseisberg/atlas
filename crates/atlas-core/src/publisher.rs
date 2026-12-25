//! Every app of one publisher, for the publisher page (ADR-041).
//!
//! Stores spell the same publisher differently ("The GNOME Project" on one,
//! "GNOME" on another, "Foo Inc." and "Foo"), so names are compared by a
//! normalized key. APT packages without AppStream data carry the archive
//! as publisher ("Ubuntu", "Debian"): that is the distribution, not who made
//! the app, and would list thousands of packages, so it gets no page.

use crate::config::FormatsConfig;
use crate::model::{App, Package};

/// Words that only say what kind of body the publisher is; dropped at the
/// end (and "the" at the start) when comparing names.
const SUFFIXES: [&str; 21] = [
    "inc",
    "llc",
    "ltd",
    "limited",
    "gmbh",
    "corp",
    "corporation",
    "co",
    "project",
    "team",
    "developers",
    "devs",
    "contributors",
    "community",
    "ev",
    "sro",
    "ag",
    "sa",
    "bv",
    "ab",
    "pty",
];

/// Distributions named as publisher of their own packages.
const ARCHIVES: [&str; 3] = ["ubuntu", "debian", "fedora"];

/// Comparison key of a publisher name; `None` when nothing is left.
/// Spaces are dropped from the key, so "Keshav Bhatt" and "keshavbhatt"
/// match.
pub fn key(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    // Abbreviations written with dots ("e.V.", "s.r.o.") become one word.
    let mut words: Vec<String> = Vec::new();
    let mut letters = false;
    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let single = word.chars().count() == 1;
        match words.last_mut() {
            Some(last) if single && letters => last.push_str(word),
            _ => words.push(word.to_owned()),
        }
        letters = single;
    }
    if words.len() > 1 && words[0] == "the" {
        words.remove(0);
    }
    while words.len() > 1 && words.last().is_some_and(|w| SUFFIXES.contains(&w.as_str())) {
        words.pop();
    }
    (!words.is_empty()).then(|| words.concat())
}

/// Publisher key of a package, if it has a publisher page.
pub fn of(package: &Package) -> Option<String> {
    let key = key(package.developer.as_deref()?)?;
    let archive = package.format.is_native() && ARCHIVES.contains(&key.as_str());
    (!archive).then_some(key)
}

/// Indices of the apps with a shown package by the publisher `key`, the
/// most popular first, then by name.
pub fn apps(apps: &[App], key: &str, formats: &FormatsConfig) -> Vec<usize> {
    let mut found: Vec<(usize, f32, u64)> = apps
        .iter()
        .enumerate()
        .filter_map(|(index, app)| {
            let mine: Vec<&Package> = app
                .packages
                .iter()
                .filter(|p| formats.shows(p) && of(p).as_deref() == Some(key))
                .collect();
            if mine.is_empty() {
                return None;
            }
            let popularity = mine
                .iter()
                .filter_map(|p| p.popularity)
                .fold(0.0f32, f32::max);
            let installs = mine.iter().filter_map(|p| p.installs).max().unwrap_or(0);
            Some((index, popularity, installs))
        })
        .collect();
    found.sort_by(|a, b| {
        b.1.total_cmp(&a.1).then(b.2.cmp(&a.2)).then_with(|| {
            apps[a.0]
                .name
                .to_lowercase()
                .cmp(&apps[b.0].name.to_lowercase())
        })
    });
    found.into_iter().map(|(index, ..)| index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PackageFormat;

    fn package(format: PackageFormat, id: &str, developer: &str) -> Package {
        let mut p = Package::new(format, id, id);
        p.developer = Some(developer.to_owned());
        p
    }

    #[test]
    fn keys_ignore_spelling() {
        assert_eq!(key("The GNOME Project"), key("GNOME"));
        assert_eq!(key("Mozilla Inc."), key("mozilla"));
        assert_eq!(key("KDE e.V."), key("KDE"));
        assert_eq!(key("Foo Developers").as_deref(), Some("foo"));
        assert_eq!(key("JetBrains s.r.o."), key("JetBrains"));
        assert_eq!(key("Keshav Bhatt"), key("keshavbhatt"));
        assert_eq!(key("The Team").as_deref(), Some("team"));
        assert_eq!(key("  ").as_deref(), None);
        assert_ne!(key("Mozilla"), key("Mozilla Foundation"));
    }

    #[test]
    fn archives_have_no_page() {
        assert_eq!(of(&package(PackageFormat::Apt, "gimp", "Ubuntu")), None);
        assert_eq!(
            of(&package(PackageFormat::Apt, "x", "The GNOME Project")).as_deref(),
            Some("gnome")
        );
        assert_eq!(
            of(&package(PackageFormat::Snap, "x", "Ubuntu")).as_deref(),
            Some("ubuntu")
        );
        assert_eq!(of(&Package::new(PackageFormat::Snap, "x", "x")), None);
    }

    #[test]
    fn apps_of_a_publisher_most_popular_first() {
        let mut quiet = package(PackageFormat::Flatpak, "b.Quiet", "GNOME");
        quiet.popularity = Some(0.1);
        let mut popular = package(PackageFormat::Snap, "popular", "The GNOME Project");
        popular.popularity = Some(0.9);
        let other = package(PackageFormat::Flatpak, "c.Other", "KDE");
        let unrated = package(PackageFormat::Flatpak, "a.Unrated", "gnome");
        let list: Vec<App> = [quiet, popular, other, unrated]
            .into_iter()
            .map(App::from_package)
            .collect();
        let formats = FormatsConfig::default();
        assert_eq!(apps(&list, "gnome", &formats), [1, 0, 3]);
    }

    /// Largest publishers in the cached catalog:
    /// `cargo test -p atlas-core live_publishers -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a cached catalog"]
    fn live_publishers() {
        let cache = crate::cache::CatalogCache::new().expect("cache dir");
        let formats = FormatsConfig::default();
        let loaded = crate::catalog::load_cached(&cache, &formats).expect("cached catalog");
        let mut counts = std::collections::HashMap::<String, usize>::new();
        for app in &loaded.apps {
            let keys: std::collections::HashSet<String> =
                app.packages.iter().filter_map(of).collect();
            for key in keys {
                *counts.entry(key).or_default() += 1;
            }
        }
        let mut top: Vec<_> = counts.into_iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        println!("{:?}", &top[..25.min(top.len())]);
        let gnome = apps(&loaded.apps, "gnome", &formats);
        let names: Vec<&str> = gnome
            .iter()
            .take(15)
            .map(|&i| loaded.apps[i].name.as_str())
            .collect();
        println!("gnome: {} apps, first {names:?}", gnome.len());
    }
}
