//! Desktop entries for integrated AppImages.
//!
//! The entry shipped inside the AppImage is kept (names, translations, actions,
//! MIME types) and only the keys that point into the image are rewritten:
//! `Exec` runs the AppImage file, `Icon` points at the extracted icon and
//! `TryExec` is dropped. A missing `StartupWMClass` is filled in so the desktop
//! matches the app's windows to the entry even when its file name differs from
//! the app's own desktop id.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Key marking entries created by Atlas, holding the AppImage id.
pub const ID_KEY: &str = "X-Atlas-AppImage-Id";

/// File-system safe form of an id (`[A-Za-z0-9._-]`, other chars → `_`).
pub fn safe_name(id: &str) -> String {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Never produce hidden files, `.`/`..` or an empty name.
    if name.is_empty() || name.starts_with('.') {
        format!("_{name}")
    } else {
        name
    }
}

/// Desktop file name for an id: the app's own desktop id, `<id>.desktop`.
pub fn file_name(id: &str) -> String {
    format!("{}.desktop", safe_name(id))
}

/// Desktop file name used when another entry already has the app's desktop id
/// (e.g. the same app installed as a system package): `<id>.appimage.desktop`.
pub fn fallback_file_name(id: &str) -> String {
    format!("{}.appimage.desktop", safe_name(id))
}

/// What the user added to the start of an integrated app: arguments after the
/// program and environment variables, written into every `Exec` line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchOptions {
    /// Arguments as typed (shell-like quoting, see [`split_args`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    /// Variables in the order they were added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
}

impl LaunchOptions {
    pub fn is_empty(&self) -> bool {
        self.args.trim().is_empty() && self.env.is_empty()
    }

    /// Whether the arguments can be split and every variable name is valid.
    pub fn is_valid(&self) -> bool {
        split_args(&self.args).is_some() && self.env.iter().all(|(name, _)| valid_env_name(name))
    }

    /// `Exec` value: `env` with the variables (when any), the program, the
    /// user's arguments, then the arguments of the original entry.
    fn exec(&self, program: &str, original: &str) -> String {
        let mut parts = Vec::new();
        if !self.env.is_empty() {
            parts.push("env".to_owned());
            parts.extend(
                self.env
                    .iter()
                    .map(|(name, value)| quote_exec_arg(&format!("{name}={value}"))),
            );
        }
        parts.push(program.to_owned());
        parts.extend(
            split_args(&self.args)
                .unwrap_or_default()
                .iter()
                .map(|a| quote_exec_arg(a)),
        );
        if !original.is_empty() {
            parts.push(original.to_owned());
        }
        parts.join(" ")
    }
}

/// Splits command line arguments like a shell: whitespace separates, `'…'`
/// and `"…"` group, `\` escapes the next character. `None` when a quote is
/// not closed.
pub fn split_args(text: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\\' => {
                current.push(chars.next()?);
                started = true;
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => current.push(c),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => current.push(chars.next()?),
                        c => current.push(c),
                    }
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    Some(args)
}

/// Whether `name` can be an environment variable name (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn valid_env_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reads a `NAME=value` variable as typed; `None` without `=` or with an
/// invalid name.
pub fn parse_env(text: &str) -> Option<(String, String)> {
    let (name, value) = text.trim().split_once('=')?;
    let name = name.trim();
    valid_env_name(name).then(|| (name.to_owned(), value.to_owned()))
}

/// File name prefix used by Atlas up to v0.15 (`atlas-appimage-<id>.desktop`).
pub const LEGACY_PREFIX: &str = "atlas-appimage-";

/// A parsed desktop entry that preserves line order for rewriting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopFile {
    lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Group(String),
    Entry { key: String, value: String },
    Other(String),
}

impl DesktopFile {
    pub fn parse(text: &str) -> Self {
        let lines = text
            .lines()
            .map(|raw| {
                let trimmed = raw.trim();
                if trimmed.starts_with('[') && trimmed.ends_with(']') {
                    Line::Group(trimmed[1..trimmed.len() - 1].to_owned())
                } else if !trimmed.starts_with('#')
                    && let Some((key, value)) = raw.split_once('=')
                {
                    Line::Entry {
                        key: key.trim().to_owned(),
                        value: value.trim_start().to_owned(),
                    }
                } else {
                    Line::Other(raw.to_owned())
                }
            })
            .collect();
        Self { lines }
    }

    /// Raw (still escaped) value of `key` in the `[Desktop Entry]` group.
    pub fn get(&self, key: &str) -> Option<&str> {
        let mut in_main = false;
        for line in &self.lines {
            match line {
                Line::Group(name) => in_main = name == "Desktop Entry",
                Line::Entry { key: k, value } if in_main && k == key => {
                    return Some(value.as_str());
                }
                _ => {}
            }
        }
        None
    }

    /// Unescaped value of `key` in the `[Desktop Entry]` group.
    pub fn get_string(&self, key: &str) -> Option<String> {
        self.get(key).map(unescape_value)
    }

    /// `;`-separated list value of `key`.
    pub fn get_list(&self, key: &str) -> Vec<String> {
        self.get_string(key)
            .map(|v| {
                v.split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Renders the entry for installation: every `Exec` runs `appimage`,
    /// `Icon` points at `icon`, `TryExec` is removed and [`ID_KEY`] is added.
    ///
    /// Windows are matched to entries by their desktop file name, which the
    /// installed entry no longer has, so `StartupWMClass=wm_class` is added when
    /// the entry does not set it. Pass the name of the entry inside the image
    /// (without `.desktop`); apps use it as their window class or app id.
    /// `launch` is added to every `Exec` line.
    pub fn integrate(
        &self,
        id: &str,
        appimage: &Path,
        icon: Option<&Path>,
        wm_class: &str,
        launch: &LaunchOptions,
    ) -> String {
        let program = quote_exec_arg(&appimage.to_string_lossy());
        let mut out = String::new();
        let mut in_main = false;
        let mut seen_main = false;
        let mut id_line = format!("{ID_KEY}={}\n", escape_value(id));
        let wm_class = wm_class.trim();
        if self
            .get("StartupWMClass")
            .is_none_or(|v| v.trim().is_empty())
            && !wm_class.is_empty()
        {
            id_line.push_str(&format!("StartupWMClass={}\n", escape_value(wm_class)));
        }
        for line in &self.lines {
            match line {
                Line::Group(name) => {
                    in_main = name == "Desktop Entry";
                    out.push_str(&format!("[{name}]\n"));
                    if in_main && !seen_main {
                        out.push_str(&id_line);
                    }
                    seen_main |= in_main;
                }
                Line::Entry { key, value } => match key.as_str() {
                    "TryExec" if in_main => {}
                    "StartupWMClass" if in_main && value.trim().is_empty() => {}
                    k if k == ID_KEY => {}
                    "Exec" => {
                        let exec = launch.exec(&program, exec_args(value));
                        out.push_str(&format!("Exec={}\n", escape_value(&exec)));
                    }
                    "Icon" if in_main => {
                        let icon = icon
                            .map_or_else(|| value.clone(), |p| escape_value(&p.to_string_lossy()));
                        out.push_str(&format!("Icon={icon}\n"));
                    }
                    _ => out.push_str(&format!("{key}={value}\n")),
                },
                Line::Other(raw) => {
                    out.push_str(raw);
                    out.push('\n');
                }
            }
        }
        if !seen_main {
            // Not a usable entry; produce a minimal one.
            out = format!(
                "[Desktop Entry]\n{id_line}Type=Application\nName={}\nExec={}\n",
                escape_value(id),
                escape_value(&launch.exec(&program, "%U")),
            );
            if let Some(icon) = icon {
                out.push_str(&format!("Icon={}\n", escape_value(&icon.to_string_lossy())));
            }
        }
        out
    }
}

/// Arguments of an `Exec` value after the program (raw, still escaped).
fn exec_args(value: &str) -> &str {
    let value = value.trim_start();
    let rest = if let Some(quoted) = value.strip_prefix('"') {
        // Skip to the closing, unescaped quote.
        let mut escaped = false;
        let mut end = quoted.len();
        for (i, c) in quoted.char_indices() {
            match c {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => {
                    end = i + 1;
                    break;
                }
                _ => escaped = false,
            }
        }
        &quoted[end.min(quoted.len())..]
    } else {
        value.split_once(' ').map_or("", |(_, rest)| rest)
    };
    rest.trim()
}

/// Escapes a string value per the Desktop Entry spec.
fn escape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('s') => out.push(' '),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Quotes one `Exec` argument; `%` is doubled so it is not a field code.
fn quote_exec_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names() {
        assert_eq!(safe_name("org.example.App"), "org.example.App");
        assert_eq!(safe_name("Psi+"), "Psi_");
        assert_eq!(safe_name("../x"), "_.._x");
        assert_eq!(safe_name(""), "_");
        assert_eq!(file_name("fre:ac"), "fre_ac.desktop");
        assert_eq!(fallback_file_name("fre:ac"), "fre_ac.appimage.desktop");
    }

    const SOURCE: &str = "# comment\n[Desktop Entry]\nType=Application\nName=Cool App\n\
        Name[tr]=Havalı\nExec=cool %U\nTryExec=cool\nIcon=cool\nCategories=Utility;Graphics;\n\
        X-Atlas-AppImage-Id=spoofed\n\n[Desktop Action New]\nName=New\nExec=\"cool app\" --new %f\n";

    #[test]
    fn reads_values() {
        let file = DesktopFile::parse(SOURCE);
        assert_eq!(file.get("Name"), Some("Cool App"));
        assert_eq!(file.get("Name[tr]"), Some("Havalı"));
        assert_eq!(file.get_list("Categories"), ["Utility", "Graphics"]);
        assert_eq!(file.get("Missing"), None);
        // Keys of other groups are not visible.
        assert_eq!(
            DesktopFile::parse("[Desktop Action X]\nName=Y\n").get("Name"),
            None
        );
    }

    #[test]
    fn integrates_entry() {
        let file = DesktopFile::parse(SOURCE);
        let text = file.integrate(
            "org.example.Cool",
            Path::new("/home/u/My Apps/cool.AppImage"),
            Some(Path::new("/icons/cool.svg")),
            "cool",
            &LaunchOptions::default(),
        );
        assert_eq!(
            text,
            "# comment\n[Desktop Entry]\nX-Atlas-AppImage-Id=org.example.Cool\n\
             StartupWMClass=cool\nType=Application\nName=Cool App\nName[tr]=Havalı\n\
             Exec=\"/home/u/My Apps/cool.AppImage\" %U\nIcon=/icons/cool.svg\n\
             Categories=Utility;Graphics;\n\n[Desktop Action New]\nName=New\n\
             Exec=\"/home/u/My Apps/cool.AppImage\" --new %f\n"
        );
    }

    #[test]
    fn integrates_broken_entry() {
        let text = DesktopFile::parse("garbage").integrate(
            "x",
            Path::new("/a/x.AppImage"),
            None,
            "x",
            &LaunchOptions::default(),
        );
        assert!(text.starts_with(
            "[Desktop Entry]\nX-Atlas-AppImage-Id=x\nStartupWMClass=x\nType=Application\n"
        ));
        assert!(text.contains("Exec=\"/a/x.AppImage\" %U\n"));
    }

    #[test]
    fn keeps_own_window_class() {
        let file = DesktopFile::parse("[Desktop Entry]\nName=H\nStartupWMClass=Heroic\n");
        let text = file.integrate(
            "heroic",
            Path::new("/a/h.AppImage"),
            None,
            "heroic",
            &LaunchOptions::default(),
        );
        assert_eq!(text.matches("StartupWMClass").count(), 1);
        assert!(text.contains("StartupWMClass=Heroic\n"));

        // An empty value is replaced.
        let file = DesktopFile::parse("[Desktop Entry]\nName=H\nStartupWMClass=\n");
        let text = file.integrate(
            "h",
            Path::new("/a/h.AppImage"),
            None,
            "helium",
            &LaunchOptions::default(),
        );
        assert_eq!(text.matches("StartupWMClass").count(), 1);
        assert!(text.contains("StartupWMClass=helium\n"));
    }

    #[test]
    fn adds_launch_options() {
        let launch = LaunchOptions {
            args: r#"--ozone-platform=wayland --title "My 100%""#.into(),
            env: vec![("GDK_BACKEND".into(), "x11".into())],
        };
        assert!(launch.is_valid());
        let text = DesktopFile::parse(SOURCE).integrate(
            "cool",
            Path::new("/a/cool.AppImage"),
            None,
            "cool",
            &launch,
        );
        assert!(text.contains(
            "Exec=env \"GDK_BACKEND=x11\" \"/a/cool.AppImage\" \"--ozone-platform=wayland\" \"--title\" \"My 100%%\" %U\n"
        ));
        assert!(text.contains(
            "\"/a/cool.AppImage\" \"--ozone-platform=wayland\" \"--title\" \"My 100%%\" --new %f\n"
        ));
        let broken =
            DesktopFile::parse("garbage").integrate("x", Path::new("/x"), None, "x", &launch);
        assert!(
            broken.contains("Exec=env \"GDK_BACKEND=x11\" \"/x\" \"--ozone-platform=wayland\"")
        );
    }

    #[test]
    fn splits_arguments() {
        assert_eq!(split_args("  "), Some(vec![]));
        assert_eq!(
            split_args(r#"-a  "b c" 'd \e' f\ g """#).unwrap(),
            ["-a", "b c", "d \\e", "f g", ""]
        );
        assert_eq!(split_args("\"open"), None);
        assert_eq!(split_args("'open"), None);
        assert!(
            !LaunchOptions {
                args: "\"x".into(),
                env: vec![]
            }
            .is_valid()
        );
        assert!(
            !LaunchOptions {
                args: String::new(),
                env: vec![("1A".into(), String::new())]
            }
            .is_valid()
        );
    }

    #[test]
    fn parses_variables() {
        assert_eq!(
            parse_env(" GDK_BACKEND=x11 "),
            Some(("GDK_BACKEND".into(), "x11".into()))
        );
        assert_eq!(parse_env("A_1= a=b"), Some(("A_1".into(), " a=b".into())));
        assert_eq!(parse_env("EMPTY="), Some(("EMPTY".into(), String::new())));
        for bad in ["", "NOVALUE", "=x", "1A=x", "A B=x"] {
            assert_eq!(parse_env(bad), None, "{bad}");
        }
    }

    #[test]
    fn exec_arguments() {
        assert_eq!(exec_args("cool %U"), "%U");
        assert_eq!(exec_args("cool"), "");
        assert_eq!(exec_args(r#""a \"b\" c" --x"#), "--x");
    }

    #[test]
    fn quotes_exec_special_characters() {
        assert_eq!(quote_exec_arg("/a/$b`c\"d\\e%f"), r#""/a/\$b\`c\"d\\e%%f""#);
        assert_eq!(escape_value(&quote_exec_arg("/a\\b")), r#""/a\\\\b""#);
        assert_eq!(unescape_value(r"a\sb\\c\n"), "a b\\c\n");
    }
}
