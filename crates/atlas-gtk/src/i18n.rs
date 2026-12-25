//! Language selection is fixed for the lifetime of the widget tree.
use atlas_core::i18n::{Catalog, gettext, set_catalog};

const CATALOGS: &[(&str, &str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/languages.rs"));

fn resolve(locale: &str) -> Option<&'static str> {
    let code = locale.split(['.', '@']).next()?.replace('-', "_");
    let base = code.split('_').next()?;
    if matches!(base, "en" | "C" | "POSIX") {
        return Some("en");
    }
    CATALOGS
        .iter()
        .find(|c| c.0 == code)
        .or_else(|| CATALOGS.iter().find(|c| c.0 == base))
        .map(|c| c.0)
}

/// The language Atlas shows for the `appearance.language` setting.
fn selected(preference: &str) -> Option<&'static str> {
    if preference == "system" {
        relm4::gtk::glib::language_names()
            .iter()
            .find_map(|s| resolve(s))
    } else {
        resolve(preference)
    }
}

pub fn init(preference: &str) {
    let code = selected(preference);
    if let Some((_, _, bytes)) = CATALOGS.iter().find(|c| Some(c.0) == code) {
        match Catalog::parse(*bytes) {
            Ok(catalog) => set_catalog(catalog),
            Err(error) => eprintln!("atlas: cannot load translations: {error}"),
        }
    }
}

/// Makes the texts of GTK and libadwaita follow the language of Atlas instead of the
/// system's (ADR-061). Call it on the main thread after GTK has started, which sets the
/// system locale, and before building widgets.
pub fn init_toolkit(preference: &str) {
    let system = relm4::gtk::glib::language_names();
    let system = system.first().map_or("C", |s| s.as_str());
    let has_language_list = std::env::var_os("LANGUAGE").is_some_and(|v| !v.is_empty());
    let code = selected(preference).unwrap_or("en");
    let Some(locale) = toolkit_locale(system, code, has_language_list) else {
        return;
    };
    // The variant locale is only there when the system has it generated.
    if !set_message_locale(&locale) {
        set_message_locale("C");
    }
}

/// The message locale the toolkit needs to show `code`; `None` keeps the system's.
fn toolkit_locale(system: &str, code: &str, has_language_list: bool) -> Option<String> {
    if resolve(system) == Some(code) {
        return None;
    }
    // gettext prefers `LANGUAGE` to any locale but "C", which means untranslated.
    if code == "en" || has_language_list {
        return Some("C".to_owned());
    }
    Some(if code.contains('_') {
        format!("{code}.UTF-8")
    } else {
        format!("{code}_{}.UTF-8", code.to_uppercase())
    })
}

/// Changes the language of messages for this process only: unlike an environment
/// variable, apps started from Atlas do not inherit it. Dates and numbers stay.
fn set_message_locale(locale: &str) -> bool {
    let Ok(locale) = std::ffi::CString::new(locale) else {
        return false;
    };
    // SAFETY: the string is valid and NUL-terminated; the main thread calls this while
    // the window is being set up, as GTK itself does when it starts.
    unsafe { !libc::setlocale(libc::LC_MESSAGES, locale.as_ptr()).is_null() }
}

pub fn language_index(preference: &str) -> u32 {
    if preference == "system" {
        return 0;
    }
    let code = resolve(preference).unwrap_or("en");
    languages().position(|(id, _)| id == code).unwrap_or(1) as u32
}

pub fn languages() -> impl Iterator<Item = (&'static str, &'static str)> {
    [("system", gettext("System Default")), ("en", "English")]
        .into_iter()
        .chain(CATALOGS.iter().map(|c| (c.0, c.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regional_variants_and_fallbacks() {
        assert_eq!(resolve("es_MX.UTF-8"), Some("es"));
        assert_eq!(resolve("es-ES"), Some("es"));
        assert_eq!(resolve("en_US"), Some("en"));
        assert_eq!(resolve("C.UTF-8"), Some("en"));
        assert_eq!(resolve("unknown"), None);
        assert_eq!(language_index("system"), 0);
        assert_eq!(language_index("unknown"), language_index("en"));
        assert_eq!(language_index("es_MX"), language_index("es"));
    }

    #[test]
    fn toolkit_follows_the_language_of_atlas() {
        // The same language: the system locale stays, with its regional variant.
        assert_eq!(toolkit_locale("de_AT.UTF-8", "de", false), None);
        assert_eq!(toolkit_locale("en_GB.UTF-8", "en", true), None);
        assert_eq!(toolkit_locale("C", "en", false), None);
        // A system language without a catalog, or English chosen in the settings.
        assert_eq!(toolkit_locale("nl_NL", "en", false).as_deref(), Some("C"));
        assert_eq!(toolkit_locale("de_DE", "en", true).as_deref(), Some("C"));
        // Another language chosen in the settings.
        let german = toolkit_locale("fr_FR", "de", false);
        assert_eq!(german.as_deref(), Some("de_DE.UTF-8"));
        assert_eq!(toolkit_locale("fr_FR", "de", true).as_deref(), Some("C"));
    }

    #[test]
    fn regional_locales_select_the_embedded_language() {
        for (locale, code, name, tab, one, many) in [
            (
                "de_DE.UTF-8",
                "de",
                "Deutsch",
                "Installiert",
                "{n} Paket",
                "{n} Pakete",
            ),
            (
                "fr-CA",
                "fr",
                "Français",
                "Installées",
                "{n} paquet",
                "{n} paquets",
            ),
            (
                "it_IT",
                "it",
                "Italiano",
                "Installate",
                "{n} pacchetto",
                "{n} pacchetti",
            ),
            (
                "pt_PT",
                "pt",
                "Português",
                "Instaladas",
                "{n} pacote",
                "{n} pacotes",
            ),
        ] {
            let index = language_index(locale) as usize;
            assert_eq!(languages().nth(index), Some((code, name)));
            let bytes = CATALOGS.iter().find(|c| c.0 == code).unwrap().2;
            let catalog = Catalog::parse(bytes).unwrap();
            assert_eq!(catalog.pgettext("tab", "Installed"), tab);
            let packages = |n| catalog.ngettext("{n} package", "{n} packages", n);
            assert_eq!(packages(0), if code == "fr" { one } else { many });
            assert_eq!(packages(1), one);
            assert_eq!(packages(2), many);
        }
        assert_eq!(resolve("pt-BR"), Some("pt"));
    }

    #[test]
    fn spanish_catalog_is_embedded_with_context_and_plurals() {
        assert!(languages().any(|entry| entry == ("es", "Español")));
        let bytes = CATALOGS.iter().find(|c| c.0 == "es").unwrap().2;
        let catalog = Catalog::parse(bytes).unwrap();
        assert_eq!(catalog.gettext("Installed"), "Instalada");
        assert_eq!(catalog.pgettext("tab", "Installed"), "Instaladas");
        assert_eq!(catalog.gettext("Missing message"), "Missing message");
        let apps = |n| catalog.ngettext("{n} app updated", "{n} apps updated", n);
        assert_eq!(apps(1), "Se actualizó {n} aplicación");
        assert_eq!(apps(2), "Se actualizaron {n} aplicaciones");
    }
}
