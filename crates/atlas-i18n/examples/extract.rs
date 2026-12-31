//! Regenerate po/atlas.pot from the Rust files in po/POTFILES.in.
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use rspolib::{POEntry, POFile};
use std::{error::Error, fs, path::Path};

fn literal(token: TokenTree) -> Option<String> {
    syn::parse2::<syn::LitStr>(token.into())
        .ok()
        .map(|lit| lit.value())
}

fn message(name: &str, group: &Group) -> Option<POEntry> {
    let mut args = group.stream().into_iter();
    let first = literal(args.next()?)?;
    let mut entry = POEntry::default();
    if matches!(name, "pgettext" | "count_text") {
        if !matches!(args.next(), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
            return None;
        }
        let second = literal(args.next()?)?;
        if name == "pgettext" {
            entry.msgctxt = Some(first);
            entry.msgid = second;
        } else {
            entry.msgid = first;
            entry.msgid_plural = Some(second);
            entry.msgstr_plural = vec![String::new(); 2];
        }
    } else {
        entry.msgid = first;
    }
    Some(entry)
}

fn record(entries: &mut Vec<POEntry>, mut item: POEntry, file: &str, line: usize) {
    let location = (file.to_owned(), line.to_string());
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.msgid == item.msgid && e.msgctxt == item.msgctxt)
    {
        if !existing.occurrences.contains(&location) {
            existing.occurrences.push(location);
        }
    } else {
        item.occurrences.push(location);
        entries.push(item);
    }
}

// Walk token groups, including the contents of Relm4 view macros. Comments and
// string contents cannot be mistaken for calls. Skip inline unit test modules.
fn collect(file: &str, stream: TokenStream, entries: &mut Vec<POEntry>) {
    use TokenTree::{Group, Ident, Punct};
    let tokens: Vec<_> = stream.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        let Group(group) = token else { continue };
        let call = match &tokens[..i] {
            [.., Ident(keyword), Ident(name)] if keyword == "mod" && name == "tests" => continue,
            [.., Ident(name), Punct(bang)] if name == "tr" && bang.as_char() == '!' => Some(name),
            [.., Ident(name)]
                if group.delimiter() == Delimiter::Parenthesis
                    && (name == "gettext" || name == "pgettext" || name == "count_text") =>
            {
                Some(name)
            }
            _ => None,
        };
        if let Some(name) = call {
            if let Some(item) = message(&name.to_string(), group) {
                record(entries, item, file, name.span().start().line);
            }
        }
        collect(file, group.stream(), entries);
    }
}

fn render(entries: Vec<POEntry>) -> String {
    let mut pot = POFile::new(Default::default());
    pot.header = Some(
        "Translations template for Atlas.\nCopyright (C) 2026-2027 Atlas contributors\nDistributed under the same license as Atlas.".into(),
    );
    pot.metadata = [
        (
            "Project-Id-Version",
            concat!("Atlas ", env!("CARGO_PKG_VERSION")),
        ),
        (
            "Report-Msgid-Bugs-To",
            concat!(env!("CARGO_PKG_REPOSITORY"), "/issues"),
        ),
        ("MIME-Version", "1.0"),
        ("Content-Type", "text/plain; charset=utf-8"),
        ("Content-Transfer-Encoding", "8bit"),
        ("Generated-By", "atlas-i18n"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .into();
    let mut output = pot.to_string();
    for mut entry in entries {
        output.push('\n');
        // rspolib 0.2 repeats the first references when wrapping long lists.
        // Write each reference separately and let the library escape the fields.
        for (file, line) in entry.occurrences.drain(..) {
            output.push_str(&format!("#: {file}:{line}\n"));
        }
        output.push_str(&entry.to_string_with_wrapwidth(100));
    }
    output
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut entries = Vec::new();
    for file in fs::read_to_string(root.join("po/POTFILES.in"))?.lines() {
        let source = fs::read_to_string(root.join(file))?;
        let tokens = source.parse().map_err(|e| format!("{file}: {e}"))?;
        collect(file, tokens, &mut entries);
    }
    fs::write(root.join("po/atlas.pot"), render(entries))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_nested_calls_and_locations_but_skips_tests_and_comments() {
        let source = r##"view! { gettext("Open"); tr!("Add {0}", name); }
            // gettext("Comment")
            let example = "gettext(\"Example\")";
            #[cfg(test)] mod tests { gettext("Test"); }
            gettext("Open");
            pgettext("button", r#"Open"#);
            count_text("{n} file\n", "{n} files\n", count);
        "##;
        let mut entries = Vec::new();
        collect(
            "crates/atlas-core/src/permissions.rs",
            source.parse().unwrap(),
            &mut entries,
        );
        let entries = rspolib::pofile(render(entries).into_bytes())
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].msgid, "Open");
        assert_eq!(entries[0].occurrences[0].1, "1");
        assert_eq!(entries[0].occurrences[1].1, "5");
        assert_eq!(entries[1].msgid, "Add {0}");
        assert_eq!(entries[2].msgctxt.as_deref(), Some("button"));
        assert_eq!(entries[3].msgid_plural.as_deref(), Some("{n} files\n"));
    }
}
