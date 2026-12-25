//! DEP-11: the AppStream metadata Debian and Ubuntu publish next to their
//! package lists (`*_dep11_Components-<arch>.yml.gz`).
//!
//! The files are a stream of YAML documents written by appstream-generator.
//! Only the block subset of YAML it emits is understood: mappings, sequences,
//! plain / quoted scalars (also wrapped over several lines) and `|` / `>`
//! block scalars. That keeps Atlas free of a YAML dependency.

use std::path::{Path, PathBuf};

use crate::model::{self, Screenshot};

/// Metadata of one application component, keyed by its Debian package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Component {
    /// AppStream id, e.g. `org.gimp.GIMP` or `gimp.desktop`.
    pub id: String,
    pub package: String,
    pub name: String,
    pub summary: String,
    pub description: String,
    pub developer: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    /// Best cached icon file, if it exists on disk.
    pub icon: Option<PathBuf>,
    /// Icon name from the icon theme, used when there is no cached icon.
    pub stock_icon: Option<String>,
    /// Screenshots with absolute URLs, default first.
    pub screenshots: Vec<Screenshot>,
}

/// What the `File: DEP-11` header says about the components that follow.
#[derive(Debug, Default)]
struct Header {
    origin: String,
    /// Base URL of relative screenshot paths.
    media_base: Option<String>,
}

/// Reads the documents of one DEP-11 file in order: the header comes first
/// and applies to the components after it.
pub struct Parser<'a> {
    header: Header,
    icon_root: &'a Path,
}

impl<'a> Parser<'a> {
    /// `icon_root` is the directory of the icon cache.
    pub fn new(icon_root: &'a Path) -> Self {
        Self {
            header: Header::default(),
            icon_root,
        }
    }

    /// The component a document describes, if it is an app.
    pub fn document(&mut self, text: &str) -> Option<Component> {
        let node = parse_document(text);
        if let Some(file) = node.get("File") {
            if file.as_str() == Some("DEP-11") {
                self.header = Header {
                    origin: node.str("Origin").unwrap_or_default().to_owned(),
                    media_base: node
                        .str("MediaBaseUrl")
                        .filter(|url| url.starts_with("http"))
                        .map(|url| url.trim_end_matches('/').to_owned()),
                };
            }
            return None;
        }
        let kind = node.str("Type").unwrap_or_default();
        if !matches!(kind, "desktop-application" | "console-application") {
            return None;
        }
        component(&node, &self.header, self.icon_root)
    }
}

/// Every app of a DEP-11 text.
#[cfg(test)]
pub fn parse(text: &str, icon_root: &Path) -> Vec<Component> {
    let mut parser = Parser::new(icon_root);
    text.split("\n---")
        .filter_map(|document| parser.document(document))
        .collect()
}

fn component(node: &Node, header: &Header, icon_root: &Path) -> Option<Component> {
    let origin = header.origin.as_str();
    let package = node.str("Package")?.to_owned();
    let name = localized(node.get("Name"))?;
    let icon = node.get("Icon");
    let developer = node
        .get("Developer")
        .and_then(|d| localized(d.get("name")))
        .or_else(|| localized(node.get("DeveloperName")));
    Some(Component {
        id: node.str("ID")?.to_owned(),
        package,
        name,
        summary: localized(node.get("Summary")).unwrap_or_default(),
        description: localized(node.get("Description"))
            .map(|markup| markup_to_text(&markup))
            .unwrap_or_default(),
        developer,
        homepage: node
            .get("Url")
            .and_then(|u| u.str("homepage"))
            .map(str::to_owned),
        license: node.str("ProjectLicense").map(str::to_owned),
        categories: strings(node.get("Categories")),
        keywords: node
            .get("Keywords")
            .map(|k| strings(k.get("C").or_else(|| k.get("en"))))
            .unwrap_or_default(),
        icon: icon.and_then(|i| cached_icon(i, origin, icon_root)),
        stock_icon: icon.and_then(|i| i.str("stock")).map(str::to_owned),
        screenshots: screenshots(node.get("Screenshots"), header.media_base.as_deref()),
    })
}

/// Screenshots of a component, default first. Relative image paths are
/// resolved against `media_base`; without one they are unusable.
fn screenshots(node: Option<&Node>, media_base: Option<&str>) -> Vec<Screenshot> {
    let Some(Node::Seq(items)) = node else {
        return Vec::new();
    };
    let absolute = |url: &str| -> Option<String> {
        if url.starts_with("https://") || url.starts_with("http://") {
            Some(url.to_owned())
        } else {
            media_base.map(|base| format!("{base}/{}", url.trim_start_matches('/')))
        }
    };
    let mut list = Vec::new();
    let mut has_default = false;
    for item in items {
        let mut images: Vec<(u32, String)> = Vec::new();
        let sized = |image: &Node| -> Option<(u32, String)> {
            let width = image.str("width").and_then(|w| w.parse().ok()).unwrap_or(0);
            Some((width, absolute(image.str("url")?)?))
        };
        if let Some(Node::Seq(thumbnails)) = item.get("thumbnails") {
            images.extend(thumbnails.iter().filter_map(sized));
        }
        let source = item.get("source-image").and_then(sized);
        images.extend(source.clone());
        let Some(url) = model::best_screenshot_image(images.iter().map(|(w, u)| (*w, u.as_str())))
        else {
            continue;
        };
        let screenshot = Screenshot {
            url: url.to_owned(),
            caption: localized(item.get("caption")),
            source: source.map(|(_, s)| s).filter(|s| s != url),
        };
        if item.str("default") == Some("true") && !has_default {
            has_default = true;
            list.insert(0, screenshot);
        } else {
            list.push(screenshot);
        }
    }
    list.truncate(model::MAX_SCREENSHOTS);
    list
}

/// The untranslated (`C`) value of a localized field.
fn localized(node: Option<&Node>) -> Option<String> {
    let node = node?;
    node.str("C")
        .or_else(|| node.str("en"))
        .or_else(|| node.as_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn strings(node: Option<&Node>) -> Vec<String> {
    match node {
        Some(Node::Seq(items)) => items
            .iter()
            .filter_map(Node::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Largest cached icon (up to 128 px) that exists on disk.
fn cached_icon(icon: &Node, origin: &str, icon_root: &Path) -> Option<PathBuf> {
    let Some(Node::Seq(cached)) = icon.get("cached") else {
        return None;
    };
    let mut candidates: Vec<(u32, PathBuf)> = cached
        .iter()
        .filter_map(|entry| {
            let name = entry.str("name")?;
            let width: u32 = entry.str("width")?.parse().ok()?;
            let scale: u32 = entry.str("scale").and_then(|s| s.parse().ok()).unwrap_or(1);
            let dir = if scale > 1 {
                format!("{width}x{width}@{scale}")
            } else {
                format!("{width}x{width}")
            };
            Some((width * scale, icon_root.join(origin).join(dir).join(name)))
        })
        .filter(|(size, _)| *size <= 128)
        .collect();
    candidates.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    candidates
        .into_iter()
        .map(|(_, path)| path)
        .find(|path| path.is_file())
}

/// Converts AppStream description markup (`<p>`, `<ul>`, `<li>`, inline
/// `<em>` / `<code>`) to plain text: paragraphs separated by blank lines,
/// list items bulleted on their own lines.
pub fn markup_to_text(markup: &str) -> String {
    let mut blocks: Vec<(bool, String)> = Vec::new();
    let mut current = String::new();
    let mut item = false;
    let mut rest = markup;
    while let Some(start) = rest.find('<') {
        current.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = rest[start + 1..start + end].trim().to_ascii_lowercase();
        rest = &rest[start + end + 1..];
        let name = tag.trim_start_matches('/');
        let name = name.split_whitespace().next().unwrap_or_default();
        if matches!(name, "p" | "li" | "ul" | "ol") {
            push_block(&mut blocks, &mut current, item);
            item = name == "li" && !tag.starts_with('/');
        }
    }
    current.push_str(rest);
    push_block(&mut blocks, &mut current, item);

    let mut out = String::new();
    let mut previous_item = false;
    for (is_item, text) in blocks {
        if !out.is_empty() {
            out.push_str(if is_item && previous_item {
                "\n"
            } else {
                "\n\n"
            });
        }
        if is_item {
            out.push_str("• ");
        }
        out.push_str(&text);
        previous_item = is_item;
    }
    out
}

fn push_block(blocks: &mut Vec<(bool, String)>, current: &mut String, item: bool) {
    let text = decode_entities(&current.split_whitespace().collect::<Vec<_>>().join(" "));
    current.clear();
    if !text.is_empty() {
        blocks.push((item, text));
    }
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// A parsed YAML value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Scalar(String),
    Map(Vec<(String, Node)>),
    Seq(Vec<Node>),
}

impl Node {
    pub fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Self::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(s) => Some(s),
            _ => None,
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Node::as_str)
    }
}

/// A non-empty line: indentation and content.
type Line<'a> = (usize, &'a str);

/// Parses one YAML document of the supported subset.
pub fn parse_document(text: &str) -> Node {
    let mut lines: Vec<Line<'_>> = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#') && *l != "---")
        .map(|l| {
            let content = l.trim_start_matches(' ');
            (l.len() - content.len(), content.trim_end())
        })
        .collect();
    let mut i = 0;
    match lines.first() {
        Some(&(indent, _)) => parse_node(&mut lines, &mut i, indent),
        None => Node::Map(Vec::new()),
    }
}

fn is_seq_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

fn parse_node(lines: &mut [Line<'_>], i: &mut usize, indent: usize) -> Node {
    if *i < lines.len() && is_seq_item(lines[*i].1) {
        parse_seq(lines, i, indent)
    } else {
        parse_map(lines, i, indent)
    }
}

fn parse_seq(lines: &mut [Line<'_>], i: &mut usize, indent: usize) -> Node {
    let mut items = Vec::new();
    while *i < lines.len() && lines[*i].0 == indent && is_seq_item(lines[*i].1) {
        let content = lines[*i].1;
        let rest = content[1..].trim_start();
        if rest.is_empty() {
            *i += 1;
            match lines.get(*i) {
                Some(&(child, _)) if child > indent => items.push(parse_node(lines, i, child)),
                _ => items.push(Node::Scalar(String::new())),
            }
            continue;
        }
        let offset = indent + (content.len() - rest.len());
        if split_key(rest).is_some() || is_seq_item(rest) {
            // A mapping (or nested sequence) that starts on the item line.
            lines[*i] = (offset, rest);
            items.push(parse_node(lines, i, offset));
        } else {
            *i += 1;
            items.push(Node::Scalar(scalar_with_continuation(
                rest, lines, i, indent,
            )));
        }
    }
    Node::Seq(items)
}

fn parse_map(lines: &mut [Line<'_>], i: &mut usize, indent: usize) -> Node {
    let mut entries = Vec::new();
    while *i < lines.len() && lines[*i].0 == indent && !is_seq_item(lines[*i].1) {
        let Some((key, value)) = split_key(lines[*i].1) else {
            // Not a mapping entry: skip it rather than failing the whole file.
            *i += 1;
            continue;
        };
        *i += 1;
        let node = if value.is_empty() {
            match lines.get(*i) {
                Some(&(child, content))
                    if child > indent || (child == indent && is_seq_item(content)) =>
                {
                    parse_node(lines, i, child)
                }
                _ => Node::Scalar(String::new()),
            }
        } else if let Some(style) = block_style(value) {
            Node::Scalar(block_scalar(style, lines, i, indent))
        } else {
            Node::Scalar(scalar_with_continuation(value, lines, i, indent))
        };
        entries.push((key, node));
    }
    Node::Map(entries)
}

/// Splits `key: value` (or `key:`), honoring quoted keys.
fn split_key(content: &str) -> Option<(String, &str)> {
    if content.starts_with(['\'', '"']) {
        let quote = content.chars().next()?;
        let end = content[1..].find(quote)? + 1;
        let rest = content[end + 1..].strip_prefix(':')?;
        if !(rest.is_empty() || rest.starts_with(' ')) {
            return None;
        }
        return Some((unquote(&content[..=end]), rest.trim()));
    }
    let (key, value) = match content.find(": ") {
        Some(pos) => (&content[..pos], content[pos + 2..].trim()),
        None => (content.strip_suffix(':')?, ""),
    };
    if key.is_empty() || key.contains(' ') && key.starts_with(['[', '{']) {
        return None;
    }
    Some((key.to_owned(), value))
}

fn block_style(value: &str) -> Option<char> {
    let first = value.chars().next()?;
    let rest = &value[first.len_utf8()..];
    (matches!(first, '|' | '>')
        && rest
            .chars()
            .all(|c| matches!(c, '-' | '+') || c.is_ascii_digit()))
    .then_some(first)
}

fn block_scalar(style: char, lines: &[Line<'_>], i: &mut usize, indent: usize) -> String {
    let mut parts = Vec::new();
    while *i < lines.len() && lines[*i].0 > indent {
        parts.push(lines[*i].1);
        *i += 1;
    }
    parts.join(if style == '|' { "\n" } else { " " })
}

/// A plain or quoted scalar whose text may continue on more indented lines.
fn scalar_with_continuation(
    first: &str,
    lines: &[Line<'_>],
    i: &mut usize,
    indent: usize,
) -> String {
    let mut text = first.to_owned();
    while *i < lines.len() && lines[*i].0 > indent {
        text.push(' ');
        text.push_str(lines[*i].1);
        *i += 1;
    }
    unquote(&text)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let code: String = chars.by_ref().take(4).collect();
                    if let Some(c) = u32::from_str_radix(&code, 16).ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                Some(other) => out.push(other),
                None => {}
            }
        }
        return out;
    }
    value.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "---
File: DEP-11
Version: '1.0'
Origin: ubuntu-resolute-universe
MediaBaseUrl: https://media.example.org/resolute/
---
Type: desktop-application
ID: org.example.Tracker
Package: hivelytracker
Name:
  C: Hively Tracker
Summary:
  C: 'Tracker program for AHX/HVL, it''s fun'
Description:
  C: >-
    <p>This is a music tracker &amp; more.</p>

    <ul><li>Fast</li><li>Small</li></ul>
DeveloperName:
  C: Example Devs
Url:
  homepage: https://example.org/tracker
Categories:
- AudioVideo
- Audio
Keywords:
  C:
  - tracker
  - amiga
Icon:
  cached:
  - name: hivelytracker_hivelytracker.png
    width: 64
    height: 64
  - name: hivelytracker_hivelytracker.png
    width: 64
    height: 64
    scale: 2
  stock: hivelytracker
Screenshots:
- thumbnails:
  - url: org/example/image-2_624x527@1.png
    width: 624
    height: 527
  source-image:
    url: org/example/image-2_orig.png
    width: 740
    height: 625
- default: true
  caption:
    C: Main window
    tr: Ana pencere
  thumbnails:
  - url: org/example/image-1_1248x702@1.png
    width: 1248
    height: 702
  - url: org/example/image-1_224x189@1.png
    width: 224
    height: 189
  source-image:
    url: https://elsewhere.example.org/image-1_orig.png
    width: 2560
    height: 1440
- videos:
  - url: org/example/video.webm
---
Type: font
ID: com.example.font
Package: fonts-example
Name:
  C: Example font
";

    #[test]
    fn parses_application_components() {
        let dir = tempfile::tempdir().unwrap();
        let icon_dir = dir.path().join("ubuntu-resolute-universe/64x64@2");
        std::fs::create_dir_all(&icon_dir).unwrap();
        std::fs::write(icon_dir.join("hivelytracker_hivelytracker.png"), b"png").unwrap();

        let list = parse(SAMPLE, dir.path());
        assert_eq!(list.len(), 1, "fonts are skipped");
        let c = &list[0];
        assert_eq!(c.id, "org.example.Tracker");
        assert_eq!(c.package, "hivelytracker");
        assert_eq!(c.name, "Hively Tracker");
        assert_eq!(c.summary, "Tracker program for AHX/HVL, it's fun");
        assert_eq!(
            c.description,
            "This is a music tracker & more.\n\n• Fast\n• Small"
        );
        assert_eq!(c.developer.as_deref(), Some("Example Devs"));
        assert_eq!(c.homepage.as_deref(), Some("https://example.org/tracker"));
        assert_eq!(c.categories, ["AudioVideo", "Audio"]);
        assert_eq!(c.keywords, ["tracker", "amiga"]);
        assert_eq!(
            c.icon,
            Some(icon_dir.join("hivelytracker_hivelytracker.png"))
        );
        assert_eq!(c.stock_icon.as_deref(), Some("hivelytracker"));
        assert_eq!(
            c.screenshots,
            [
                Screenshot {
                    url: "https://media.example.org/resolute/org/example/image-1_1248x702@1.png"
                        .into(),
                    caption: Some("Main window".into()),
                    source: Some("https://elsewhere.example.org/image-1_orig.png".into()),
                },
                Screenshot {
                    url: "https://media.example.org/resolute/org/example/image-2_orig.png".into(),
                    caption: None,
                    source: None,
                },
            ]
        );
    }

    #[test]
    fn relative_screenshots_need_a_media_base() {
        let node = parse_document("Screenshots:\n- source-image:\n    url: a/b.png\n");
        assert!(screenshots(node.get("Screenshots"), None).is_empty());
    }

    #[test]
    fn wrapped_and_quoted_scalars() {
        let node = parse_document(
            "Summary:\n  C: a long plain\n    scalar text\nName: \"quoted \\\"x\\\" \\u00e9\"\nEmpty:\nNext: 1\n",
        );
        assert_eq!(
            node.get("Summary").and_then(|s| s.str("C")),
            Some("a long plain scalar text")
        );
        assert_eq!(node.str("Name"), Some("quoted \"x\" é"));
        assert_eq!(node.str("Empty"), Some(""));
        assert_eq!(node.str("Next"), Some("1"));
    }

    #[test]
    fn nested_sequences_of_mappings() {
        let node =
            parse_document("Releases:\n- version: '1.0'\n  type: stable\n- version: '0.9'\n");
        let Some(Node::Seq(items)) = node.get("Releases") else {
            panic!("expected a sequence");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].str("version"), Some("1.0"));
        assert_eq!(items[0].str("type"), Some("stable"));
        assert_eq!(items[1].str("version"), Some("0.9"));
    }

    #[test]
    fn markup() {
        assert_eq!(
            markup_to_text(
                "<p>One <em>two</em></p><p>Three</p><ol><li>a</li><li>b</li></ol><p>End</p>"
            ),
            "One two\n\nThree\n\n• a\n• b\n\nEnd"
        );
    }
}
