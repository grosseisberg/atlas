//! `atlas config`: reads and changes `config.toml` by key.

use atlas_core::cache::CatalogCache;
use atlas_core::config::{Config, ConfigChanges};
use atlas_core::i18n::tr;
use toml::Value;

use crate::term::{Style, cell};
use crate::{Cli, Failure, NOT_FOUND, Outcome};

impl Cli {
    pub fn settings(&self) -> Outcome {
        let table = table_of(&self.config)?;
        let words = &self.args.words;
        let Some(key) = words.first() else {
            let rows: Vec<_> = entries(&table)
                .into_iter()
                .map(|(key, value)| vec![cell(key, Style::Bold), cell(shown(value), Style::Plain)])
                .collect();
            self.term.print(&self.term.table(&rows));
            let path = Config::default_path()?;
            self.term.note(&atlas_core::text::home_relative(&path));
            return Ok(());
        };
        let current = find(&table, key)?;
        let Some(text) = words.get(1) else {
            self.term.line(&shown(current));
            return Ok(());
        };
        let new = changed(&self.config, key, text)?;
        new.save_preserving(&Config::default_path()?)?;
        if new.background_checks() != self.config.background_checks() {
            (self.host.background_checks)(new.background_checks());
        }
        if ConfigChanges::between(&self.config, &new).catalog {
            // The saved catalogs were loaded with the old sources.
            CatalogCache::new()?.expire();
        }
        let new_table = table_of(&new)?;
        self.term
            .done(&format!("{key} = {}", shown(find(&new_table, key)?)));
        Ok(())
    }
}

fn table_of(config: &Config) -> Result<toml::Table, Failure> {
    toml::Table::try_from(config).map_err(|e| Failure::error(e.to_string()))
}

fn entries(table: &toml::Table) -> Vec<(String, &Value)> {
    table
        .iter()
        .filter_map(|(section, keys)| Some((section, keys.as_table()?)))
        .flat_map(|(section, keys)| keys.iter().map(move |(k, v)| (format!("{section}.{k}"), v)))
        .collect()
}

fn find<'a>(table: &'a toml::Table, key: &str) -> Result<&'a Value, Failure> {
    let all = entries(table);
    all.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| *value)
        .ok_or_else(|| {
            let names: Vec<_> = all.iter().map(|(name, _)| name.as_str()).collect();
            Failure::new(
                NOT_FOUND,
                format!("{}\n{}", tr!("Unknown setting: {0}", key), names.join("\n")),
            )
        })
}

/// A value as the user would type it.
fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(shown).collect::<Vec<_>>().join(","),
        // Settings are `f32`; as `f64` they show digits nobody wrote.
        Value::Float(number) => (*number as f32).to_string(),
        other => other.to_string(),
    }
}

/// `config` with `key` set to `text`, checked like a config file.
fn changed(config: &Config, key: &str, text: &str) -> Result<Config, Failure> {
    let mut table = table_of(config)?;
    let old = find(&table, key)?;
    let bad = || Failure::error(tr!("{0} cannot be “{1}”", key, text));
    let value = match old {
        Value::String(_) => Value::String(text.to_owned()),
        Value::Boolean(_) => match text.to_lowercase().as_str() {
            "true" | "on" | "yes" => Value::Boolean(true),
            "false" | "off" | "no" => Value::Boolean(false),
            _ => return Err(bad()),
        },
        Value::Integer(_) => Value::Integer(text.parse().map_err(|_| bad())?),
        Value::Float(_) => Value::Float(text.parse().map_err(|_| bad())?),
        Value::Array(_) => Value::Array(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|item| Value::String(item.to_owned()))
                .collect(),
        ),
        _ => return Err(bad()),
    };
    if let Some((section, name)) = key.split_once('.')
        && let Some(keys) = table.get_mut(section).and_then(Value::as_table_mut)
    {
        keys.insert(name.to_owned(), value);
    }
    Config::from_toml_str(&table.to_string()).map_err(|error| {
        // The parser points into a file the user never sees; its last line
        // names what is allowed.
        let error = error.to_string();
        let reason = error.trim_end().lines().last().unwrap_or_default();
        Failure::error(format!("{}: {reason}", bad().message))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::model::PackageFormat;

    fn set(key: &str, text: &str) -> Result<Config, Failure> {
        changed(&Config::default(), key, text)
    }

    #[test]
    fn values_follow_the_type_of_the_setting() {
        let config = set("formats.priority", "snap, flatpak").unwrap();
        assert_eq!(config.formats.priority[0], PackageFormat::Snap);
        assert_eq!(config.formats.priority.len(), PackageFormat::ALL.len());
        assert!(
            set("formats.only_verified", "on")
                .unwrap()
                .formats
                .only_verified
        );
        let config = set("notifications.interval_hours", "12").unwrap();
        assert_eq!(config.notifications.interval_hours, 12);
        assert_eq!(
            set("search.format_boost", "2").unwrap().search.format_boost,
            2.0
        );
        assert!(
            set("formats.disabled", "")
                .unwrap()
                .formats
                .disabled
                .is_empty()
        );
        assert_eq!(
            set("appearance.language", "de")
                .unwrap()
                .appearance
                .language,
            "de"
        );
    }

    #[test]
    fn invalid_values_are_refused() {
        for (key, value) in [
            ("formats.only_verified", "maybe"),
            ("notifications.interval_hours", "7"),
            ("search.format_boost", "100"),
            ("snap.channel", "nightly"),
            ("formats.priority", "zip"),
        ] {
            assert!(set(key, value).is_err(), "{key}");
        }
        assert_eq!(set("formats.nothing", "1").unwrap_err().code, NOT_FOUND);
    }

    #[test]
    fn values_are_shown_as_typed() {
        let table = table_of(&Config::default()).unwrap();
        let text = |key| shown(find(&table, key).unwrap());
        assert_eq!(text("formats.priority"), "flatpak,snap,apt,rpm");
        assert_eq!(text("search.popularity_weight"), "0.3");
        assert_eq!(text("formats.only_verified"), "false");
    }
}
