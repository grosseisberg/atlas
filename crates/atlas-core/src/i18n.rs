//! Shared translation of user-facing labels, including permission descriptions.
//! The frontend supplies a catalog once, before creating widgets or workers.

pub use gettext::Catalog;
use std::sync::OnceLock;

static CATALOG: OnceLock<Catalog> = OnceLock::new();

pub fn set_catalog(catalog: Catalog) {
    let _ = CATALOG.set(catalog);
}

fn catalog() -> &'static Catalog {
    static ENGLISH: std::sync::LazyLock<Catalog> = std::sync::LazyLock::new(Catalog::empty);
    CATALOG.get().unwrap_or_else(|| &ENGLISH)
}

pub fn gettext(message: &str) -> &str {
    catalog().gettext(message)
}

pub fn pgettext(context: &'static str, message: &'static str) -> &'static str {
    catalog().pgettext(context, message)
}

pub fn count_text(one: &str, many: &str, count: u64) -> String {
    catalog()
        .ngettext(one, many, count)
        .replace("{n}", &count.to_string())
}

/// Substitute numbered placeholders once. App names and paths may themselves
/// contain braces, and translations can reorder arguments.
pub fn interpolate(template: &str, args: &[&dyn std::fmt::Display]) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        result.push_str(before);
        if let Some((value, tail)) = after
            .split_once('}')
            .and_then(|(key, tail)| Some((args.get(key.parse::<usize>().ok()?)?, tail)))
        {
            let _ = write!(result, "{value}");
            rest = tail;
        } else {
            result.push('{');
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

/// Format a translated message with numbered arguments.
#[macro_export]
macro_rules! tr {
    ($message:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::interpolate($crate::i18n::gettext($message), &[$(&$arg),+])
    };
}
pub use crate::tr;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placeholders_are_reordered_without_recursing() {
        assert_eq!(interpolate("{1} {0}", &[&42, &"App {0}"]), "App {0} 42");
    }
}
