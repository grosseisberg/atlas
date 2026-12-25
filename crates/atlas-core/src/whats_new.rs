//! Atlas' own release notes (ADR-050): the notes of a version come from the
//! `<release>` entries of the metainfo file, and the last version that ran is
//! kept in `$XDG_STATE_HOME/atlas/last-version` so the first start after an
//! update can point to them.

use std::path::{Path, PathBuf};

/// The release notes of `version` in a metainfo file: the inner markup of the
/// release's `<description>` (AppStream subset: `<p>`, `<ul>`, `<li>`, …),
/// trimmed. `None` when the release or its description is missing.
pub fn release_notes(metainfo: &str, version: &str) -> Option<String> {
    let start = metainfo.find(&format!("<release version=\"{version}\""))?;
    let release = &metainfo[start..];
    let head_end = release.find('>')?;
    // `<release … />` has no description.
    if release[..head_end].ends_with('/') {
        return None;
    }
    let release = &release[..release.find("</release>")?];
    let open = release.find("<description>")? + "<description>".len();
    let close = release.find("</description>")?;
    let notes = release.get(open..close)?.trim();
    (!notes.is_empty()).then(|| notes.lines().map(str::trim).collect::<Vec<_>>().join("\n"))
}

/// How this start relates to the previous one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// Atlas never ran before.
    First,
    /// The same version ran last time.
    Same,
    /// Another version ran last time (`None`: unknown, from before this
    /// record existed).
    Updated(Option<String>),
}

/// `$XDG_STATE_HOME/atlas/last-version`, falling back to
/// `~/.local/state/atlas/last-version`.
pub fn state_file() -> Option<PathBuf> {
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    let state = env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(state.join("atlas/last-version"))
}

/// Compares `version` with the one recorded in `file` and records it.
/// Without a record, `ran_before` (e.g. a catalog cache exists) tells an
/// update from an earlier version apart from the very first start.
pub fn record_start(file: &Path, version: &str, ran_before: bool) -> std::io::Result<Start> {
    let last = match std::fs::read_to_string(file) {
        Ok(text) => Some(text.trim().to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let start = match last {
        Some(last) if last == version => return Ok(Start::Same),
        Some(last) => Start::Updated(Some(last)),
        None if ran_before => Start::Updated(None),
        None => Start::First,
    };
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, format!("{version}\n"))?;
    Ok(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    const METAINFO: &str = r#"<component>
  <releases>
    <release version="1.1.0" date="2026-12-24">
      <description>
        <p>New things:</p>
        <ul>
          <li>One</li>
        </ul>
      </description>
    </release>
    <release version="1.0.0" date="2026-12-20"/>
  </releases>
</component>"#;

    #[test]
    fn reads_the_notes_of_a_release() {
        assert_eq!(
            release_notes(METAINFO, "1.1.0").as_deref(),
            Some("<p>New things:</p>\n<ul>\n<li>One</li>\n</ul>")
        );
        assert_eq!(release_notes(METAINFO, "1.0.0"), None);
        assert_eq!(release_notes(METAINFO, "1.1"), None);
        assert_eq!(release_notes(METAINFO, "2.0.0"), None);
    }

    #[test]
    fn records_starts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("atlas/last-version");
        assert_eq!(record_start(&file, "1.0.0", false).unwrap(), Start::First);
        assert_eq!(record_start(&file, "1.0.0", true).unwrap(), Start::Same);
        assert_eq!(
            record_start(&file, "1.1.0", true).unwrap(),
            Start::Updated(Some("1.0.0".into()))
        );
        assert_eq!(record_start(&file, "1.1.0", false).unwrap(), Start::Same);

        let other = dir.path().join("other");
        assert_eq!(
            record_start(&other, "1.1.0", true).unwrap(),
            Start::Updated(None)
        );
    }
}
