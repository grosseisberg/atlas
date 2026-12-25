//! Render untrusted package descriptions as selectable GtkLabel markup.

use std::fmt::Write;

use linkify::{LinkFinder, LinkKind};
use pulldown_cmark::{Event, Parser, Tag, TagEnd, TextMergeStream};
use relm4::gtk::glib::markup_escape_text as escape;

use crate::present::is_web_url;

fn append_text(out: &mut String, text: &str) {
    for span in LinkFinder::new().spans(text) {
        let value = escape(span.as_str());
        if span.kind() == Some(&LinkKind::Url) && is_web_url(span.as_str()) {
            let _ = write!(out, "<a href=\"{value}\">{value}</a>");
        } else {
            out.push_str(&value);
        }
    }
}

pub fn markup(source: &str) -> String {
    use Event::{End, Start};

    let mut out = String::with_capacity(source.len());
    let mut lists = Vec::new();
    let mut code = false;
    let mut link = None;
    let mut formatted = false;
    for event in TextMergeStream::new(Parser::new(source)) {
        match event {
            Start(Tag::Paragraph | Tag::HtmlBlock) => continue,
            End(TagEnd::Paragraph | TagEnd::HtmlBlock) => {
                out.push_str("\n\n");
                continue;
            }
            Event::Text(text) => {
                if code || link.is_some() {
                    out.push_str(&escape(&text));
                } else {
                    append_text(&mut out, &text);
                }
                continue;
            }
            Event::Html(text) | Event::InlineHtml(text) => {
                out.push_str(&escape(&text));
                continue;
            }
            Event::SoftBreak => {
                out.push('\n');
                continue;
            }
            Event::HardBreak => out.push('\n'),
            Start(Tag::Strong) => out.push_str("<b>"),
            End(TagEnd::Strong) => out.push_str("</b>"),
            Start(Tag::Emphasis) => out.push_str("<i>"),
            End(TagEnd::Emphasis) => out.push_str("</i>"),
            Start(Tag::Heading { .. }) => out.push_str("<big><b>"),
            End(TagEnd::Heading(_)) => out.push_str("</b></big>\n\n"),
            Start(Tag::BlockQuote(_)) => out.push_str("│ "),
            Event::Code(text) => {
                let _ = write!(out, "<tt>{}</tt>", escape(&text));
            }
            Start(Tag::CodeBlock(_)) => {
                code = true;
                out.push_str("<tt>");
            }
            End(TagEnd::CodeBlock) => {
                code = false;
                if out.ends_with('\n') {
                    out.pop();
                }
                out.push_str("</tt>\n\n");
            }
            Start(Tag::List(number)) => {
                if !lists.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                lists.push(number);
            }
            Start(Tag::Item) => {
                out.push_str(&"  ".repeat(lists.len().saturating_sub(1).min(8)));
                if let Some(Some(n)) = lists.last_mut() {
                    let _ = write!(out, "{n}. ");
                    *n += 1;
                } else {
                    out.push_str("• ");
                }
            }
            End(TagEnd::Item) => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            End(TagEnd::List(_)) => {
                lists.pop();
                if lists.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
            }
            Start(Tag::Link { dest_url, .. }) => {
                link = Some(is_web_url(&dest_url));
                if link == Some(true) {
                    let _ = write!(out, "<a href=\"{}\">", escape(&dest_url));
                }
            }
            End(TagEnd::Link) => {
                if link.take() == Some(true) {
                    out.push_str("</a>");
                }
            }
            Event::Rule => out.push_str("———\n\n"),
            // Keep image alt text without fetching remote content.
            Start(Tag::Image { .. }) => {}
            _ => continue,
        }
        formatted = true;
    }

    // Preserve literal entities, escapes and spacing in plain descriptions.
    if !formatted {
        out.clear();
        append_text(&mut out, source);
        return out;
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_description() {
        let source = "**Note: Install Signal first.**\n\n- Say anything\n- Go fast\n\n**Minimize to tray**\n\nSet to `false`.\n\n    snap set signal-desktop tray-icon=true\n\nIssues: https://github.com/snapcrafters/signal-desktop/issues";
        let url = "https://github.com/snapcrafters/signal-desktop/issues";
        assert_eq!(
            markup(source),
            format!(
                "<b>Note: Install Signal first.</b>\n\n• Say anything\n• Go fast\n\n<b>Minimize to tray</b>\n\nSet to <tt>false</tt>.\n\n<tt>snap set signal-desktop tray-icon=true</tt>\n\nIssues: <a href=\"{url}\">{url}</a>"
            )
        );
    }

    #[test]
    fn plain_text_keeps_spacing_entities_and_escapes() {
        let source = "A & B < 3\n  foo_bar_baz  &amp;\n\n\nC:\\*";
        assert_eq!(markup(source), escape(source).as_str());
        assert_eq!(markup(""), "");
    }

    #[test]
    fn heading_emphasis_and_nested_lists() {
        assert_eq!(
            markup("## *Features*\n\n3. Three\n   - **Nested**\n4. Four"),
            "<big><b><i>Features</i></b></big>\n\n3. Three\n  • <b>Nested</b>\n4. Four"
        );
    }

    #[test]
    fn code_stays_literal_and_inert() {
        let source = "```sh\n**bold** <tag> https://example.org\n```";
        assert_eq!(
            markup(source),
            "<tt>**bold** &lt;tag&gt; https://example.org</tt>"
        );
        assert_eq!(markup("    echo hello"), "<tt>echo hello</tt>");
    }

    #[test]
    fn images_only_show_alt_text() {
        assert_eq!(markup("![Example](https://example.org/picture)"), "Example");
    }

    #[test]
    fn only_web_links_are_active_and_markup_is_escaped() {
        let source = "[**A & B**](https://example.org/?x=1&y=2) [local](file:///tmp/test) [run](javascript:alert) <b>raw</b>";
        assert_eq!(
            markup(source),
            "<a href=\"https://example.org/?x=1&amp;y=2\"><b>A &amp; B</b></a> local run &lt;b&gt;raw&lt;/b&gt;"
        );
        assert_eq!(
            markup("<https://example.org>"),
            "<a href=\"https://example.org\">https://example.org</a>"
        );
    }
}
