//! Parsers for Debian control data: `Packages`, `Translation-*`,
//! `InRelease` and `/var/lib/dpkg/status` all use the deb822 format.

use std::cmp::Ordering;

/// One deb822 paragraph: field names and values in file order. Continuation
/// lines are joined to the value with `\n`, keeping their leading space.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Paragraph<'a> {
    fields: Vec<(&'a str, String)>,
}

impl<'a> Paragraph<'a> {
    /// Value of a field, compared case-insensitively.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Splits deb822 text into paragraphs. PGP armor of `InRelease` files is skipped.
pub fn paragraphs(text: &str) -> Vec<Paragraph<'_>> {
    let mut result = Vec::new();
    let mut current = Paragraph::default();
    let mut in_signature = false;
    for line in text.lines() {
        if line.starts_with("-----BEGIN PGP SIGNATURE") {
            in_signature = true;
            continue;
        }
        if line.starts_with("-----END PGP SIGNATURE") {
            in_signature = false;
            continue;
        }
        if in_signature || line.starts_with("-----BEGIN PGP SIGNED") || line.starts_with("Hash:") {
            continue;
        }
        if line.trim().is_empty() {
            if !current.fields.is_empty() {
                result.push(std::mem::take(&mut current));
            }
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = current.fields.last_mut() {
                value.push('\n');
                value.push_str(line);
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            current.fields.push((key.trim(), value.trim().to_owned()));
        }
    }
    if !current.fields.is_empty() {
        result.push(current);
    }
    result
}

/// Turns a long Debian description (continuation lines, ` .` for empty lines)
/// into plain paragraphs separated by blank lines. The first line, the
/// synopsis, is dropped.
pub fn long_description(value: &str) -> String {
    let mut out = String::new();
    let mut verbatim = false;
    for line in value.lines().skip(1) {
        let line = line.strip_prefix(' ').unwrap_or(line);
        if line.trim() == "." {
            out.push_str("\n\n");
            verbatim = false;
            continue;
        }
        // Lines indented by two or more spaces are shown verbatim (lists, code).
        let indented = line.starts_with(' ');
        if !out.is_empty() && !out.ends_with('\n') {
            out.push(if indented || verbatim { '\n' } else { ' ' });
        }
        verbatim = indented;
        out.push_str(line.trim_end());
    }
    out.trim().to_owned()
}

/// Compares two Debian version strings (`[epoch:]upstream[-revision]`) the way dpkg does.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (epoch_a, rest_a) = split_epoch(a);
    let (epoch_b, rest_b) = split_epoch(b);
    epoch_a.cmp(&epoch_b).then_with(|| {
        let (up_a, rev_a) = rest_a.rsplit_once('-').unwrap_or((rest_a, "0"));
        let (up_b, rev_b) = rest_b.rsplit_once('-').unwrap_or((rest_b, "0"));
        compare_part(up_a, up_b).then_with(|| compare_part(rev_a, rev_b))
    })
}

fn split_epoch(version: &str) -> (u64, &str) {
    match version.split_once(':') {
        Some((epoch, rest)) if epoch.bytes().all(|b| b.is_ascii_digit()) => {
            (epoch.parse().unwrap_or(0), rest)
        }
        _ => (0, version),
    }
}

/// Sort weight of a non-digit character: `~` sorts before everything (even
/// the end of the string), letters before other characters.
fn char_order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(c) => i32::from(c) + 256,
    }
}

fn compare_part(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while !a.is_empty() || !b.is_empty() {
        // Non-digit prefix, character by character.
        loop {
            let ca = a.first().copied().filter(|c| !c.is_ascii_digit());
            let cb = b.first().copied().filter(|c| !c.is_ascii_digit());
            if ca.is_none() && cb.is_none() {
                break;
            }
            let order = char_order(ca).cmp(&char_order(cb));
            if order != Ordering::Equal {
                return order;
            }
            a = &a[1..];
            b = &b[1..];
        }
        // Digit run, numerically.
        let digits_a = a.iter().take_while(|c| c.is_ascii_digit()).count();
        let digits_b = b.iter().take_while(|c| c.is_ascii_digit()).count();
        let num_a = trim_zeros(&a[..digits_a]);
        let num_b = trim_zeros(&b[..digits_b]);
        let order = num_a.len().cmp(&num_b.len()).then_with(|| num_a.cmp(num_b));
        if order != Ordering::Equal {
            return order;
        }
        a = &a[digits_a..];
        b = &b[digits_b..];
    }
    Ordering::Equal
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits.iter().take_while(|&&c| c == b'0').count();
    &digits[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paragraphs_with_continuations() {
        let text = "Package: a\nDescription: short\n line one\n .\n line two\n\n\nPackage: b\n";
        let list = paragraphs(text);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].get("package"), Some("a"));
        assert_eq!(
            list[0].get("Description"),
            Some("short\n line one\n .\n line two")
        );
        assert_eq!(list[1].get("Package"), Some("b"));
    }

    #[test]
    fn skips_pgp_armor() {
        let text = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\nOrigin: Ubuntu\n\
                    Suite: resolute\n-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----\n";
        let list = paragraphs(text);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("Origin"), Some("Ubuntu"));
        assert_eq!(list[0].get("Suite"), Some("resolute"));
    }

    #[test]
    fn long_descriptions() {
        let value =
            "short\n Fastfetch is a tool\n for fetching.\n .\n Features:\n  - fast\n  - pretty";
        assert_eq!(
            long_description(value),
            "Fastfetch is a tool for fetching.\n\nFeatures:\n - fast\n - pretty"
        );
    }

    #[test]
    fn version_ordering() {
        use Ordering::*;
        let cases = [
            ("1.0", "1.0", Equal),
            ("1.0", "1.1", Less),
            ("1.10", "1.9", Greater),
            ("1.0~rc1", "1.0", Less),
            ("1.0", "1.0+dfsg", Less),
            ("1:0.9", "2.0", Greater),
            ("2.57.1+dfsg-1ubuntu1", "2.57.1+dfsg-1", Greater),
            ("1.0-1", "1.0-1ubuntu0.1", Less),
            ("1.0a", "1.0+", Less),
            ("1.001", "1.1", Equal),
            ("1.0-2", "1.0-10", Less),
        ];
        for (a, b, expected) in cases {
            assert_eq!(compare_versions(a, b), expected, "{a} vs {b}");
            assert_eq!(compare_versions(b, a), expected.reverse(), "{b} vs {a}");
        }
    }
}
