# Translating Atlas

English is the source language. Cargo builds the catalogs with the Rust
`atlas-i18n` crate. A gettext editor is useful for translation work and
is optional for building Atlas.

## Add a language

1. Create a UTF-8 PO file from `po/atlas.pot` in a gettext editor. Use the
   locale code as the file name, for example `po/nl.po` for Dutch.
2. Check the language code and plural rule in the PO header. Add the native
   language name exactly as it should appear in Preferences. For Dutch the
   header includes these lines inside the initial empty message.

   ```po
   "Language: nl\n"
   "X-Atlas-Language-Name: Nederlands\n"
   "Plural-Forms: nplurals=2; plural=(n != 1);\n"
   ```

3. Translate each message, keeping numbered placeholders such as `{0}` and
   the count placeholder `{n}` in every form. Arguments may be reordered.
   Preserve leading spaces and newlines where messages are joined.
4. Add the code on its own line in `po/LINGUAS` and run `cargo build -p atlas-gtk`.
   The build validates the translations, compiles each PO into an MO under
   Cargo's output directory and embeds it with the native name. Missing and
   fuzzy translations fall back to English.
5. Choose the new language in Preferences and reopen Atlas.

## Update messages

Use `gettext("…")` for static labels, `pgettext("context", "…")` for ambiguous
labels, `tr!("Install {0}", name)` for numbered arguments and
`count_text("{n} app", "{n} apps", count)` for plural forms. Use Rust string
literals. List new source files in `po/POTFILES.in`. From the repository root,
format the Rust code before regenerating source references.

```sh
cargo fmt
cargo run -p atlas-i18n --example extract
```

Update existing catalogs from `po/atlas.pot` in a gettext editor, review fuzzy
entries and keep the custom language name header. Run `cargo build -p atlas-gtk`
to check the catalogs and `cargo test -p atlas-i18n` to test the tools.
