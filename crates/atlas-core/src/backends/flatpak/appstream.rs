//! Streaming parser for AppStream catalog XML as shipped by Flatpak remotes.
//!
//! Only untranslated text is kept for now; elements carrying `xml:lang` are skipped.
//! Only `desktop-application` (and the legacy `desktop`) components are returned.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::QName;

use crate::error::{AtlasError, Result};
use crate::model::{self, Icon, Package, PackageFormat, Screenshot};

/// Custom key Flathub uses to mark verified publishers.
const VERIFIED_KEY: &str = "flathub::verification::verified";

/// Cached icon sizes shipped next to the catalog, largest first.
const CACHED_ICON_SIZES: [u32; 2] = [128, 64];

/// Loads a catalog file (`appstream.xml` or `appstream.xml.gz`).
/// `icon_root` is the directory holding cached icons (`<root>/128x128/...`).
pub fn load_file(path: &Path, icon_root: Option<&Path>) -> Result<Vec<Package>> {
    let file = File::open(path).map_err(|e| AtlasError::io(path, e))?;
    let gzipped = path.extension().is_some_and(|ext| ext == "gz");
    let result = if gzipped {
        parse(BufReader::new(GzDecoder::new(file)), icon_root)
    } else {
        parse(BufReader::new(file), icon_root)
    };
    result.map_err(|err| match err {
        AtlasError::Metadata(msg) => AtlasError::Metadata(format!("{}: {msg}", path.display())),
        other => other,
    })
}

/// Parses AppStream catalog XML into packages.
pub fn parse<R: BufRead>(input: R, icon_root: Option<&Path>) -> Result<Vec<Package>> {
    let mut parser = Parser::new(input);
    let mut packages = Vec::new();
    loop {
        match parser.next()? {
            Node::Open { name, attrs } if name == b"component" => {
                if matches!(attrs.get(b"type"), Some("desktop-application" | "desktop")) {
                    if let Some(package) = parser.component(icon_root)? {
                        packages.push(package);
                    }
                } else {
                    parser.skip(&name)?;
                }
            }
            Node::Eof => return Ok(packages),
            // Descend into the `<components>` root; ignore everything else.
            _ => {}
        }
    }
}

/// Loads the AppStream data a distribution installs (`fedora.xml.gz`): the
/// graphical and console apps that name the package they are in, which
/// becomes the package id. `icons` holds one directory per data origin.
pub fn load_system_file(path: &Path, icons: &Path, format: PackageFormat) -> Result<Vec<Package>> {
    let file = File::open(path).map_err(|e| AtlasError::io(path, e))?;
    let result = if path.extension().is_some_and(|ext| ext == "gz") {
        parse_system(BufReader::new(GzDecoder::new(file)), icons, format)
    } else {
        parse_system(BufReader::new(file), icons, format)
    };
    result.map_err(|err| match err {
        AtlasError::Metadata(msg) => AtlasError::Metadata(format!("{}: {msg}", path.display())),
        other => other,
    })
}

/// Parses distribution AppStream XML, see [`load_system_file`].
pub fn parse_system<R: BufRead>(
    input: R,
    icons: &Path,
    format: PackageFormat,
) -> Result<Vec<Package>> {
    let mut parser = Parser::new(input);
    let mut packages = Vec::new();
    let mut icon_root = None;
    loop {
        match parser.next()? {
            Node::Open { name, attrs } if name == b"components" => {
                icon_root = attrs
                    .get(b"origin")
                    .filter(|o| !o.is_empty() && !o.contains('/') && *o != "..")
                    .map(|origin| icons.join(origin));
            }
            Node::Open { name, attrs } if name == b"component" => {
                let app = matches!(
                    attrs.get(b"type"),
                    Some("desktop-application" | "desktop" | "console-application")
                );
                if !app {
                    parser.skip(&name)?;
                    continue;
                }
                parser.pkgname = None;
                let component = parser.component(icon_root.as_deref())?;
                if let (Some(mut package), Some(id)) = (component, parser.pkgname.take()) {
                    package.id = id;
                    package.format = format;
                    // Upstream's release, not the packaged one.
                    package.version = None;
                    packages.push(package);
                }
            }
            Node::Eof => return Ok(packages),
            _ => {}
        }
    }
}

/// Attributes of an element, decoded.
#[derive(Debug, Default)]
struct Attrs(Vec<(Vec<u8>, String)>);

impl Attrs {
    fn get(&self, key: &[u8]) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Whether the element is a translation (has a non-empty `xml:lang`).
    fn is_translated(&self) -> bool {
        self.get(b"xml:lang").is_some_and(|lang| !lang.is_empty())
    }
}

/// An owned XML event, simplified to what the parser needs.
#[derive(Debug)]
enum Node {
    Open { name: Vec<u8>, attrs: Attrs },
    Leaf { name: Vec<u8>, attrs: Attrs },
    Close { name: Vec<u8> },
    Text(String),
    Eof,
}

/// A text block inside a description.
struct Block {
    text: String,
    item: bool,
}

#[derive(Debug)]
struct IconCandidate {
    kind: String,
    width: u32,
    scale: u32,
    value: String,
}

struct Parser<R> {
    reader: Reader<R>,
    buf: Vec<u8>,
    /// `<pkgname>` of the last component read.
    pkgname: Option<String>,
}

impl<R: BufRead> Parser<R> {
    fn new(input: R) -> Self {
        Self {
            reader: Reader::from_reader(input),
            buf: Vec::with_capacity(4096),
            pkgname: None,
        }
    }

    fn error(&self, err: impl std::fmt::Display) -> AtlasError {
        xml_error(&self.reader, err)
    }

    fn next(&mut self) -> Result<Node> {
        self.buf.clear();
        let event = match self.reader.read_event_into(&mut self.buf) {
            Ok(event) => event,
            Err(err) => return Err(xml_error(&self.reader, err)),
        };
        let node = match event {
            Event::Start(e) => {
                let attrs = read_attrs(&e).map_err(|err| xml_error(&self.reader, err))?;
                Node::Open {
                    name: e.local_name().as_ref().to_vec(),
                    attrs,
                }
            }
            Event::Empty(e) => {
                let attrs = read_attrs(&e).map_err(|err| xml_error(&self.reader, err))?;
                Node::Leaf {
                    name: e.local_name().as_ref().to_vec(),
                    attrs,
                }
            }
            Event::End(e) => Node::Close {
                name: e.local_name().as_ref().to_vec(),
            },
            Event::Text(e) => Node::Text(
                e.xml10_content()
                    .map_err(|err| xml_error(&self.reader, err))?
                    .into_owned(),
            ),
            Event::CData(e) => Node::Text(
                e.decode()
                    .map_err(|err| xml_error(&self.reader, err))?
                    .into_owned(),
            ),
            Event::GeneralRef(e) => {
                let text = match e
                    .resolve_char_ref()
                    .map_err(|err| xml_error(&self.reader, err))?
                {
                    Some(ch) => ch.to_string(),
                    None => {
                        let entity = e.decode().map_err(|err| xml_error(&self.reader, err))?;
                        quick_xml::escape::resolve_predefined_entity(&entity)
                            .map_or_else(|| format!("&{entity};"), str::to_owned)
                    }
                };
                Node::Text(text)
            }
            Event::Eof => Node::Eof,
            // Comments, declarations, processing instructions, doctype.
            _ => Node::Text(String::new()),
        };
        Ok(node)
    }

    /// Skips the rest of an element whose start tag was just read.
    fn skip(&mut self, name: &[u8]) -> Result<()> {
        self.buf.clear();
        match self.reader.read_to_end_into(QName(name), &mut self.buf) {
            Ok(_) => Ok(()),
            Err(err) => Err(self.error(err)),
        }
    }

    fn unexpected_eof(&self) -> AtlasError {
        self.error("unexpected end of file")
    }

    /// Reads the content of the current element as text blocks; `<p>` and `<li>`
    /// start new blocks, translated children are skipped.
    fn blocks(&mut self) -> Result<Vec<Block>> {
        let mut blocks = Vec::new();
        let mut current = String::new();
        let mut item = false;
        let mut depth = 0usize;
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if attrs.is_translated() {
                        self.skip(&name)?;
                        continue;
                    }
                    if name == b"p" || name == b"li" {
                        push_block(&mut blocks, &mut current, item);
                        item = name == b"li";
                    }
                    depth += 1;
                }
                Node::Close { name } => {
                    if depth == 0 {
                        push_block(&mut blocks, &mut current, item);
                        return Ok(blocks);
                    }
                    depth -= 1;
                    if name == b"p" || name == b"li" {
                        push_block(&mut blocks, &mut current, item);
                        item = false;
                    }
                }
                Node::Text(text) => current.push_str(&text),
                Node::Leaf { .. } => {}
                Node::Eof => return Err(self.unexpected_eof()),
            }
        }
    }

    /// Reads the content of the current element as one line of text.
    fn text(&mut self) -> Result<String> {
        let blocks = self.blocks()?;
        Ok(blocks
            .into_iter()
            .map(|b| b.text)
            .collect::<Vec<_>>()
            .join(" "))
    }

    /// Reads the current element as a formatted description: paragraphs are
    /// separated by blank lines, list items are bulleted on their own lines.
    fn description(&mut self) -> Result<String> {
        let mut out = String::new();
        let mut prev_item = false;
        for (i, block) in self.blocks()?.into_iter().enumerate() {
            if i > 0 {
                out.push_str(if prev_item && block.item {
                    "\n"
                } else {
                    "\n\n"
                });
            }
            if block.item {
                out.push_str("• ");
            }
            out.push_str(&block.text);
            prev_item = block.item;
        }
        Ok(out)
    }

    /// Collects the untranslated text of every `<item>` child.
    fn list(&mut self, item: &[u8]) -> Result<Vec<String>> {
        let mut values = Vec::new();
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if name == item && !attrs.is_translated() {
                        let value = self.text()?;
                        if !value.is_empty() {
                            values.push(value);
                        }
                    } else {
                        self.skip(&name)?;
                    }
                }
                Node::Close { .. } => return Ok(values),
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Leaf { .. } | Node::Text(_) => {}
            }
        }
    }

    /// Version of the first `<release>` (AppStream lists newest first).
    fn first_release(&mut self) -> Result<Option<String>> {
        let mut version = None;
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if version.is_none() && name == b"release" {
                        version = attrs.get(b"version").map(str::to_owned);
                    }
                    self.skip(&name)?;
                }
                Node::Leaf { name, attrs } => {
                    if version.is_none() && name == b"release" {
                        version = attrs.get(b"version").map(str::to_owned);
                    }
                }
                Node::Close { .. } => return Ok(version),
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Text(_) => {}
            }
        }
    }

    /// Whether `<custom>` marks the publisher as verified.
    fn verified(&mut self) -> Result<bool> {
        let mut verified = false;
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if name == b"value" && attrs.get(b"key") == Some(VERIFIED_KEY) {
                        verified = self.text()? == "true";
                    } else {
                        self.skip(&name)?;
                    }
                }
                Node::Close { .. } => return Ok(verified),
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Leaf { .. } | Node::Text(_) => {}
            }
        }
    }

    /// Screenshots in `<screenshots>`, the default one first.
    fn screenshots(&mut self) -> Result<Vec<Screenshot>> {
        let mut screenshots = Vec::new();
        let mut has_default = false;
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if name != b"screenshot" || attrs.is_translated() {
                        self.skip(&name)?;
                        continue;
                    }
                    let default = attrs.get(b"type") == Some("default");
                    if let Some(screenshot) = self.screenshot()? {
                        if default && !has_default {
                            has_default = true;
                            screenshots.insert(0, screenshot);
                        } else {
                            screenshots.push(screenshot);
                        }
                    }
                }
                Node::Close { .. } => break,
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Leaf { .. } | Node::Text(_) => {}
            }
        }
        screenshots.truncate(model::MAX_SCREENSHOTS);
        Ok(screenshots)
    }

    /// One `<screenshot>`: its caption and best image. Videos are skipped.
    fn screenshot(&mut self) -> Result<Option<Screenshot>> {
        let mut caption = None;
        let mut images: Vec<(u32, String)> = Vec::new();
        let mut source = None;
        loop {
            match self.next()? {
                Node::Open { name, attrs } => {
                    if attrs.is_translated() {
                        self.skip(&name)?;
                        continue;
                    }
                    match name.as_slice() {
                        b"caption" => caption = non_empty(self.text()?),
                        b"image" => {
                            let width = parse_u32(attrs.get(b"width")).unwrap_or(0);
                            // Images without a type are originals (metainfo files).
                            let original = attrs.get(b"type").is_none_or(|t| t == "source");
                            let url = self.text()?;
                            if url.starts_with("https://") || url.starts_with("http://") {
                                if original && source.is_none() {
                                    source = Some(url.clone());
                                }
                                images.push((width, url));
                            }
                        }
                        _ => self.skip(&name)?,
                    }
                }
                Node::Close { .. } => break,
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Leaf { .. } | Node::Text(_) => {}
            }
        }
        let url = model::best_screenshot_image(images.iter().map(|(w, u)| (*w, u.as_str())));
        Ok(url.map(|url| Screenshot {
            url: url.to_owned(),
            caption,
            source: source.filter(|s| s != url),
        }))
    }

    /// Parses one component whose start tag was just read.
    fn component(&mut self, icon_root: Option<&Path>) -> Result<Option<Package>> {
        let mut id = String::new();
        let mut bundle = None;
        let mut name = String::new();
        let mut summary = String::new();
        let mut description = String::new();
        let mut license = None;
        let mut developer = None;
        let mut homepage = None;
        let mut categories = Vec::new();
        let mut keywords = Vec::new();
        let mut version = None;
        let mut verified = false;
        let mut icons = Vec::new();
        let mut screenshots = Vec::new();

        loop {
            let (tag, attrs) = match self.next()? {
                Node::Open { name, attrs } => (name, attrs),
                Node::Close { .. } => break,
                Node::Eof => return Err(self.unexpected_eof()),
                Node::Leaf { .. } | Node::Text(_) => continue,
            };
            if attrs.is_translated() {
                self.skip(&tag)?;
                continue;
            }
            match tag.as_slice() {
                b"id" => id = self.text()?,
                b"pkgname" => self.pkgname = non_empty(self.text()?),
                b"name" => name = self.text()?,
                b"summary" => summary = self.text()?,
                b"description" => description = self.description()?,
                b"project_license" => license = non_empty(self.text()?),
                b"developer" => {
                    if let Some(dev) = self.list(b"name")?.into_iter().next() {
                        developer = Some(dev);
                    }
                }
                // Legacy element; `<developer>` wins when both are present.
                b"developer_name" => {
                    let dev = self.text()?;
                    if developer.is_none() {
                        developer = non_empty(dev);
                    }
                }
                b"url" if attrs.get(b"type") == Some("homepage") => {
                    homepage = non_empty(self.text()?);
                }
                b"categories" => categories = self.list(b"category")?,
                b"keywords" => keywords = self.list(b"keyword")?,
                b"releases" => version = self.first_release()?,
                b"custom" => verified |= self.verified()?,
                b"screenshots" => screenshots = self.screenshots()?,
                b"icon" => icons.push(IconCandidate {
                    kind: attrs.get(b"type").unwrap_or_default().to_owned(),
                    width: parse_u32(attrs.get(b"width")).unwrap_or(0),
                    scale: parse_u32(attrs.get(b"scale")).unwrap_or(1),
                    value: self.text()?,
                }),
                b"bundle" if attrs.get(b"type") == Some("flatpak") => {
                    bundle = bundle_app_id(&self.text()?);
                }
                _ => self.skip(&tag)?,
            }
        }

        // The bundle ref is what `flatpak install` expects; `<id>` may carry a
        // legacy `.desktop` suffix.
        let id = match bundle {
            Some(bundle) => bundle,
            None => id.strip_suffix(".desktop").unwrap_or(&id).to_owned(),
        };
        if id.is_empty() || name.is_empty() {
            return Ok(None);
        }

        let mut package = Package::new(PackageFormat::Flatpak, id, name);
        package.summary = summary;
        package.description = description;
        package.icon = pick_icon(&icons, icon_root);
        package.version = version;
        package.developer = developer;
        package.verified = verified;
        package.license = license;
        package.homepage = homepage;
        package.categories = categories;
        package.keywords = keywords;
        package.screenshots = screenshots;
        Ok(Some(package))
    }
}

fn xml_error<R>(reader: &Reader<R>, err: impl std::fmt::Display) -> AtlasError {
    AtlasError::Metadata(format!(
        "invalid XML near byte {}: {err}",
        reader.buffer_position()
    ))
}

fn read_attrs(e: &quick_xml::events::BytesStart<'_>) -> std::result::Result<Attrs, String> {
    let mut attrs = Vec::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|err| err.to_string())?;
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| err.to_string())?;
        attrs.push((attr.key.as_ref().to_vec(), value.into_owned()));
    }
    Ok(Attrs(attrs))
}

/// Pushes `current` as a block after collapsing whitespace; empty text is dropped.
fn push_block(blocks: &mut Vec<Block>, current: &mut String, item: bool) {
    let text = current.split_whitespace().collect::<Vec<_>>().join(" ");
    current.clear();
    if !text.is_empty() {
        blocks.push(Block { text, item });
    }
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn parse_u32(value: Option<&str>) -> Option<u32> {
    value.and_then(|v| v.parse().ok())
}

/// Extracts the app id from a bundle ref such as `app/org.gnome.Maps/x86_64/stable`.
fn bundle_app_id(bundle: &str) -> Option<String> {
    let mut parts = bundle.split('/');
    match (parts.next(), parts.next()) {
        (Some("app"), Some(id)) if !id.is_empty() => Some(id.to_owned()),
        _ => None,
    }
}

/// Picks the best icon: a cached file, then a remote URL, then a theme icon.
fn pick_icon(candidates: &[IconCandidate], icon_root: Option<&Path>) -> Option<Icon> {
    if let Some(root) = icon_root {
        for size in CACHED_ICON_SIZES {
            if let Some(icon) = candidates
                .iter()
                .find(|c| c.kind == "cached" && c.width == size && c.scale == 1)
            {
                let path: PathBuf = root.join(format!("{size}x{size}")).join(&icon.value);
                return Some(Icon::Local(path));
            }
        }
    }
    if let Some(icon) = candidates
        .iter()
        .filter(|c| c.kind == "remote")
        .max_by_key(|c| c.width * c.scale)
    {
        return Some(Icon::Remote(icon.value.clone()));
    }
    candidates.iter().find_map(|c| match c.kind.as_str() {
        "stock" => Some(Icon::Themed(c.value.clone())),
        "local" => Some(Icon::Local(PathBuf::from(&c.value))),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flatpak">
  <component type="desktop-application">
    <id>org.example.Editor</id>
    <name>Editor</name>
    <name xml:lang="tr">Düzenleyici</name>
    <summary>Edit text &amp; code</summary>
    <summary xml:lang="tr">Metin düzenle</summary>
    <project_license>GPL-3.0-or-later</project_license>
    <description>
      <p>A fast
         editor.</p>
      <p xml:lang="tr">Hızlı bir düzenleyici.</p>
      <p>Features</p>
      <ul>
        <li>Syntax highlighting</li>
        <li>Tabs &#x26; splits</li>
      </ul>
      <p>Enjoy.</p>
    </description>
    <description xml:lang="pl"><p>Szybki edytor.</p></description>
    <developer><name>Example Team</name></developer>
    <icon type="stock">org.example.Editor</icon>
    <icon height="64" type="cached" width="64">org.example.Editor.png</icon>
    <icon height="128" scale="2" type="cached" width="128">org.example.Editor.png</icon>
    <icon height="128" type="cached" width="128">org.example.Editor.png</icon>
    <icon height="128" type="remote" width="128">https://example.org/128.png</icon>
    <url type="bugtracker">https://example.org/bugs</url>
    <url type="homepage">https://example.org</url>
    <categories><category>Development</category><category>TextEditor</category></categories>
    <keywords><keyword>code</keyword><keyword xml:lang="tr">kod</keyword></keywords>
    <screenshots>
      <screenshot>
        <caption>Second</caption>
        <image type="source" width="960">https://example.org/2_orig.png</image>
        <image type="thumbnail" width="752">https://example.org/2_752.png</image>
        <image type="thumbnail" width="224">https://example.org/2_224.png</image>
      </screenshot>
      <screenshot type="default">
        <caption>Main window</caption>
        <caption xml:lang="tr">Ana pencere</caption>
        <image type="source" width="3000">https://example.org/1_orig.png</image>
        <image type="thumbnail" width="1248">https://example.org/1_1248.png</image>
        <image type="thumbnail" xml:lang="tr" width="1248">https://example.org/tr.png</image>
      </screenshot>
      <screenshot type="default"><video>https://example.org/v.webm</video></screenshot>
      <screenshot><image>https://example.org/3.png</image></screenshot>
      <screenshot><image>relative/4.png</image></screenshot>
    </screenshots>
    <releases>
      <release timestamp="200" version="2.0"><description><p>New</p></description></release>
      <release timestamp="100" version="1.0"/>
    </releases>
    <content_rating type="oars-1.1"/>
    <custom>
      <value key="flathub::verification::method">website</value>
      <value key="flathub::verification::verified">true</value>
    </custom>
    <bundle type="flatpak" runtime="org.gnome.Platform/x86_64/49">app/org.example.Editor/x86_64/stable</bundle>
  </component>
  <component type="runtime">
    <id>org.gnome.Platform</id>
    <name>GNOME Platform</name>
  </component>
  <component type="desktop">
    <id>org.example.Legacy.desktop</id>
    <name>Legacy</name>
    <developer_name>Old Dev</developer_name>
    <icon type="remote" width="64">https://example.org/64.png</icon>
    <icon type="remote" width="128">https://example.org/128.png</icon>
    <releases type="external" url="https://example.org/releases.xml"/>
  </component>
  <component type="desktop-application">
    <id>org.example.NoName</id>
  </component>
</components>
"#;

    fn sample(icon_root: Option<&Path>) -> Vec<Package> {
        parse(SAMPLE.as_bytes(), icon_root).unwrap()
    }

    #[test]
    fn keeps_only_named_desktop_apps() {
        let ids: Vec<_> = sample(None).into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["org.example.Editor", "org.example.Legacy"]);
    }

    #[test]
    fn reads_untranslated_fields() {
        let editor = &sample(None)[0];
        assert_eq!(editor.format, PackageFormat::Flatpak);
        assert_eq!(editor.name, "Editor");
        assert_eq!(editor.summary, "Edit text & code");
        assert_eq!(editor.license.as_deref(), Some("GPL-3.0-or-later"));
        assert_eq!(editor.developer.as_deref(), Some("Example Team"));
        assert_eq!(editor.homepage.as_deref(), Some("https://example.org"));
        assert_eq!(editor.categories, ["Development", "TextEditor"]);
        assert_eq!(editor.keywords, ["code"]);
        assert_eq!(editor.version.as_deref(), Some("2.0"));
        assert!(editor.verified);
    }

    #[test]
    fn formats_description() {
        assert_eq!(
            sample(None)[0].description,
            "A fast editor.\n\nFeatures\n\n• Syntax highlighting\n• Tabs & splits\n\nEnjoy."
        );
    }

    #[test]
    fn prefers_cached_icon_when_root_known() {
        let root = Path::new("/icons");
        assert_eq!(
            sample(Some(root))[0].icon,
            Some(Icon::Local(PathBuf::from(
                "/icons/128x128/org.example.Editor.png"
            )))
        );
        assert_eq!(
            sample(None)[0].icon,
            Some(Icon::Remote("https://example.org/128.png".into()))
        );
    }

    #[test]
    fn legacy_component() {
        let legacy = &sample(None)[1];
        assert_eq!(legacy.developer.as_deref(), Some("Old Dev"));
        assert_eq!(legacy.version, None);
        assert!(!legacy.verified);
        assert_eq!(
            legacy.icon,
            Some(Icon::Remote("https://example.org/128.png".into()))
        );
    }

    #[test]
    fn malformed_xml_is_an_error() {
        let err = parse(
            "<components><component type=\"desktop\"><id>x</name>".as_bytes(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, AtlasError::Metadata(_)), "{err}");
    }

    #[test]
    fn truncated_xml_is_an_error() {
        let err = parse(
            "<components><component type=\"desktop\"><id>x</id>".as_bytes(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, AtlasError::Metadata(_)), "{err}");
    }

    #[test]
    fn reads_gzip_files() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("appstream.xml.gz");
        let mut gz = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        gz.write_all(SAMPLE.as_bytes()).unwrap();
        gz.finish().unwrap();
        assert_eq!(load_file(&path, None).unwrap(), sample(None));
    }

    #[test]
    fn reads_screenshots_default_first() {
        let shot = |url: &str, caption: Option<&str>, source: Option<&str>| Screenshot {
            url: url.into(),
            caption: caption.map(Into::into),
            source: source.map(Into::into),
        };
        assert_eq!(
            sample(None)[0].screenshots,
            [
                shot(
                    "https://example.org/1_1248.png",
                    Some("Main window"),
                    Some("https://example.org/1_orig.png")
                ),
                shot("https://example.org/2_orig.png", Some("Second"), None),
                shot("https://example.org/3.png", None, None),
            ]
        );
        assert_eq!(
            sample(None)[0].screenshots[0].full_url(),
            "https://example.org/1_orig.png"
        );
        assert_eq!(
            sample(None)[0].screenshots[1].full_url(),
            "https://example.org/2_orig.png"
        );
        assert!(sample(None)[1].screenshots.is_empty());
    }
}
