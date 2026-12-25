//! Build the embedded gettext catalogs and language menu for atlas-gtk.
use rspolib::{POFile, SaveAsMOFile, pofile};
use std::{collections::HashSet, error::Error, fs, path::Path};

/// Keep repetitions, but allow a translation to reorder the arguments.
fn placeholders(text: &str) -> Vec<&str> {
    let mut keys: Vec<_> = text
        .split('{')
        .skip(1)
        .filter_map(|s| s.split_once('}').map(|(key, _)| key))
        .collect();
    keys.sort_unstable();
    keys
}

fn validate<'a>(code: &str, catalog: &'a POFile) -> Result<&'a str, String> {
    if catalog.metadata.get("Language").map(String::as_str) != Some(code) {
        return Err(format!("expected Language: {code}"));
    }
    let name = catalog
        .metadata
        .get("X-Atlas-Language-Name")
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing X-Atlas-Language-Name")?;
    for entry in &catalog.entries {
        if entry.obsolete || entry.fuzzy() {
            continue;
        }
        let expected = placeholders(&entry.msgid);
        for text in entry.msgstr.iter().chain(&entry.msgstr_plural) {
            if !text.is_empty() && placeholders(text) != expected {
                return Err(format!("invalid placeholders for {:?}", entry.msgid));
            }
        }
    }
    Ok(name)
}

/// Generate only under Cargo's output directory, in LINGUAS order.
pub fn compile(po: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    let languages = fs::read_to_string(po.join("LINGUAS"))?;
    let mut seen = HashSet::new();
    let mut rows = String::from("&[\n");
    for code in languages.split_whitespace() {
        if !code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') || !seen.insert(code) {
            return Err(format!("invalid or duplicate language code: {code}").into());
        }
        let path = po.join(format!("{code}.po"));
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let catalog = pofile(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = validate(code, &catalog).map_err(|e| format!("{}: {e}", path.display()))?;
        catalog.save_as_mofile(out.join(format!("{code}.mo")))?;
        rows.push_str(&format!(
            "({code:?}, {name:?}, include_bytes!(\"{code}.mo\")),\n"
        ));
    }
    rows.push_str("]\n");
    fs::write(out.join("languages.rs"), rows)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspolib::AsBytes;

    const HEADER: &str = r#"msgid ""
msgstr ""
"Language: fr\n"
"X-Atlas-Language-Name: Français\n"
"Plural-Forms: nplurals=2; plural=(n > 1);\n"

"#;

    #[test]
    fn checks_repeated_arguments_and_every_plural_form() {
        let input = r#"msgid "{0} {0} {1}"
msgstr "{1} {0} {0}"

msgid "{n} file"
msgid_plural "{n} files"
msgstr[0] "{n} fichier"
msgstr[1] "{n} fichiers"
"#;
        let mut catalog = pofile(format!("{HEADER}{input}").into_bytes()).unwrap();
        assert_eq!(validate("fr", &catalog).unwrap(), "Français");
        catalog.entries[1].msgstr_plural[1] = "fichiers".into();
        assert!(validate("fr", &catalog).is_err());
        catalog.entries[1].flags.push("fuzzy".into());
        assert!(validate("fr", &catalog).is_ok());
        catalog.entries[0].msgstr = Some("{1} {0}".into());
        assert!(validate("fr", &catalog).is_err());
    }

    #[test]
    fn fuzzy_and_empty_entries_fall_back_to_english() {
        let input = r#"#, fuzzy
msgid "Open {0}"
msgstr "Ouvrir"

msgid "Close"
msgstr ""

msgid "File"
msgstr "Fichier"
"#;
        let catalog = pofile(format!("{HEADER}{input}").into_bytes()).unwrap();
        assert!(validate("fr", &catalog).is_ok());
        let mo = gettext::Catalog::parse(catalog.as_bytes().as_ref()).unwrap();
        assert_eq!(mo.gettext("Open {0}"), "Open {0}");
        assert_eq!(mo.gettext("Close"), "Close");
        assert_eq!(mo.gettext("File"), "Fichier");
    }
}
