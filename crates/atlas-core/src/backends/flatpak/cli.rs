//! Parsers for `flatpak` command output. Commands run with `LC_ALL=C`,
//! so the English messages below are stable.

use std::collections::HashMap;

use crate::backends::{Progress, ProgressStage};
use crate::model::SystemUpdate;

/// Columns requested from `flatpak list`, in order.
pub const LIST_COLUMNS: &str = "application,name,version,origin,installation";

/// Columns requested from `flatpak remote-ls --updates`, in order.
pub const UPDATE_COLUMNS: &str = "application,version,ref";

/// One row of `flatpak list --app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledRef {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub origin: String,
    /// `user`, `system` or a custom installation name.
    pub installation: String,
}

fn field(fields: &[&str], index: usize) -> String {
    fields
        .get(index)
        .map(|f| f.trim().to_owned())
        .unwrap_or_default()
}

fn optional(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

/// Parses `flatpak list --app --columns=<LIST_COLUMNS>` output.
pub fn parse_installed(stdout: &str) -> Vec<InstalledRef> {
    stdout
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let id = field(&fields, 0);
            if id.is_empty() {
                return None;
            }
            let name = optional(field(&fields, 1)).unwrap_or_else(|| id.clone());
            Some(InstalledRef {
                id,
                name,
                version: optional(field(&fields, 2)),
                origin: field(&fields, 3),
                installation: field(&fields, 4),
            })
        })
        .collect()
}

/// Pending updates from `flatpak remote-ls --updates --columns=<UPDATE_COLUMNS>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Updates {
    /// App id to the version offered.
    pub apps: HashMap<String, Option<String>>,
    /// Runtimes and extensions, once per ref, in listed order; `update_id`
    /// is the full ref.
    pub runtimes: Vec<SystemUpdate>,
}

/// Parses `flatpak remote-ls --updates --columns=<UPDATE_COLUMNS>` output.
/// Rows without a ref (older output) count as apps.
pub fn parse_updates(stdout: &str) -> Updates {
    let mut updates = Updates::default();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let id = field(&fields, 0);
        if id.is_empty() {
            continue;
        }
        let version = optional(field(&fields, 1));
        let reference = field(&fields, 2);
        updates.add(id, version, reference);
    }
    updates
}

/// Full ref to the version offered, from the same output as
/// [`parse_updates`]. Rows without a version are left out.
pub fn parse_update_versions(stdout: &str) -> HashMap<String, String> {
    stdout
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            Some((optional(field(&fields, 2))?, optional(field(&fields, 1))?))
        })
        .collect()
}

impl Updates {
    pub(super) fn add(&mut self, id: String, version: Option<String>, reference: String) {
        if !reference.starts_with("runtime/") {
            self.apps.insert(id, version);
        } else if !self.runtimes.iter().any(|r| r.update_id == reference) {
            let branch = reference.rsplit('/').next().unwrap_or_default().to_owned();
            self.runtimes.push(SystemUpdate {
                update_id: reference.clone(),
                packages: vec![],
                id,
                branch,
                version,
            });
        }
    }
}

/// Parses `flatpak list --runtime --columns=ref,installation` output into
/// (ref without the `runtime/` prefix, installation) pairs.
pub fn parse_runtime_installations(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let reference = field(&fields, 0);
            let installation = field(&fields, 1);
            (!reference.is_empty() && !installation.is_empty()).then_some((reference, installation))
        })
        .collect()
}

/// Parses what `flatpak uninstall --unused` lists before asking to proceed
/// (answered "no" by the closed stdin) into (id, branch) pairs. Rows look
/// like `" 1.\t   \torg.gnome.Platform\t49\tr"`; pinned runtimes, listed
/// in an indented block above, are not rows.
pub fn parse_unused(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').map(str::trim);
            let index = fields.next()?;
            let number = index.strip_suffix('.')?;
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut rest = fields.filter(|f| !f.is_empty());
            let (id, branch, op) = (rest.next()?, rest.next()?, rest.next()?);
            (op == "r").then(|| (id.to_owned(), branch.to_owned()))
        })
        .collect()
}

/// Parses `flatpak list --runtime --columns=application,branch,size`
/// output into ((id, branch), bytes); a runtime installed twice counts once
/// per installation.
pub fn parse_runtime_sizes(stdout: &str) -> HashMap<(String, String), u64> {
    let mut sizes = HashMap::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let (id, branch) = (field(&fields, 0), field(&fields, 1));
        if let Some(size) = fields.get(2).and_then(|s| parse_size(s)) {
            *sizes.entry((id, branch)).or_insert(0) += size;
        }
    }
    sizes
}

/// Parses a size as GLib prints it (`671.2 MB`, `744 bytes`, decimal units,
/// a no-break space before the unit).
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| c.is_whitespace())?;
    let (number, unit) = (&text[..split], text[split..].trim());
    let number: f64 = number.parse().ok()?;
    let factor = match unit {
        "bytes" | "byte" | "B" => 1.0,
        "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    // Sizes are far below u64::MAX; the cast saturates anyway.
    Some((number * factor).round() as u64)
}

/// Full runtime refs grouped by the installations they are installed
/// in (a ref installed in two is updated in both), in a stable order: user
/// first (no authorization needed), then system, then custom ones by name.
/// Refs found in no installation fall back to `system`.
pub fn group_by_installation(
    refs: &[&str],
    installed: &[(String, String)],
) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let mut add = |installation: &str, reference: &str| match groups
        .iter_mut()
        .find(|(i, _)| i == installation)
    {
        Some((_, refs)) => refs.push(reference.to_owned()),
        None => groups.push((installation.to_owned(), vec![reference.to_owned()])),
    };
    for full in refs {
        let short = full.strip_prefix("runtime/").unwrap_or(full);
        let mut found = false;
        for (reference, installation) in installed {
            if reference == short {
                add(installation, full);
                found = true;
            }
        }
        if !found {
            add("system", full);
        }
    }
    let rank = |i: &str| match i {
        "user" => 0,
        "system" => 1,
        _ => 2,
    };
    groups.sort_by(|(a, _), (b, _)| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    groups
}

/// Progress of part `index` of `total` sequential parts, as a share of the
/// whole: part 2 of 2 at 50% is 75%. An unknown fraction after the first
/// part stays at the share already done, so the bar does not vanish between
/// parts.
pub fn scale_progress(mut progress: Progress, index: usize, total: usize) -> Progress {
    if total > 1 {
        let done = index as f32 / total as f32;
        progress.fraction = match progress.fraction {
            Some(f) => Some(done + f.clamp(0.0, 1.0) / total as f32),
            None if index > 0 => Some(done),
            None => None,
        };
    }
    progress
}

/// Removes terminal escape sequences (colors, cursor movement, line
/// clearing) that flatpak prints when its output is a terminal.
pub fn strip_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates up to a final byte @..~.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ST.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            // Two-character sequences such as ESC 7 / ESC 8.
            _ => {}
        }
    }
    out
}

/// Parses one progress line printed by `flatpak install/update`, e.g.
/// `Installing 1/2… ████████▌ 45%  1.2 MB/s  00:12`.
///
/// For multi-step transactions the fraction covers the whole transaction:
/// step 2 of 4 at 50% reports `0.375`.
pub fn parse_progress(line: &str) -> Option<Progress> {
    let line = line.trim();
    let (stage, rest) = ["Installing", "Updating", "Uninstalling"]
        .iter()
        .find_map(|verb| line.strip_prefix(verb))
        .map(|rest| (ProgressStage::Installing, rest))
        .or_else(|| {
            line.strip_prefix("Downloading")
                .map(|rest| (ProgressStage::Downloading, rest))
        })?;

    let percent = rest
        .split_whitespace()
        .rev()
        .find_map(|token| token.strip_suffix('%')?.parse::<f32>().ok())?;
    let step_fraction = (percent / 100.0).clamp(0.0, 1.0);

    let fraction = match parse_step(rest) {
        Some((step, total)) => (step as f32 - 1.0 + step_fraction) / total as f32,
        None => step_fraction,
    };

    Some(Progress {
        stage,
        fraction: Some(fraction.clamp(0.0, 1.0)),
        bytes: None,
        message: Some(line.to_owned()),
    })
}

/// Finds the `N/M` step counter right after the verb.
fn parse_step(rest: &str) -> Option<(u32, u32)> {
    let token = rest.split_whitespace().next()?;
    let token = token.trim_end_matches(|c: char| !c.is_ascii_digit());
    let (step, total) = token.split_once('/')?;
    let (step, total) = (step.parse::<u32>().ok()?, total.parse::<u32>().ok()?);
    (step >= 1 && step <= total).then_some((step, total))
}

/// Whether a failed command's stderr says the ref does not exist.
pub fn is_not_found(stderr: &str) -> bool {
    const MARKERS: [&str; 4] = [
        "not installed",
        "Nothing matches",
        "No remote refs found",
        "No ref chosen",
    ];
    MARKERS.iter().any(|m| stderr.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_rows() {
        let out = "com.brave.Browser\tBrave\t1.100.62\tflathub\tsystem\n\
                   com.hypixel.HytaleLauncher\tHytale\t\thytale-origin\tuser\n\
                   \n";
        let rows = parse_installed(out);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            InstalledRef {
                id: "com.brave.Browser".into(),
                name: "Brave".into(),
                version: Some("1.100.62".into()),
                origin: "flathub".into(),
                installation: "system".into(),
            }
        );
        assert_eq!(rows[1].version, None);
        assert_eq!(rows[1].installation, "user");
    }

    #[test]
    fn installed_row_with_missing_columns_uses_id_as_name() {
        let rows = parse_installed("org.example.App\n");
        assert_eq!(rows[0].name, "org.example.App");
        assert_eq!(rows[0].origin, "");
    }

    #[test]
    fn update_rows() {
        let updates = parse_updates("com.brave.Browser\t1.101.66\norg.example.App\t\n");
        assert_eq!(
            updates.apps["com.brave.Browser"].as_deref(),
            Some("1.101.66")
        );
        assert_eq!(updates.apps["org.example.App"], None);
        assert!(updates.runtimes.is_empty());
    }

    #[test]
    fn runtime_updates_are_split_from_apps() {
        let out = "org.gnome.Platform\t\truntime/org.gnome.Platform/x86_64/50\n\
                   org.freedesktop.Sdk.Extension.rust-stable\t1.100.1\t\
                   runtime/org.freedesktop.Sdk.Extension.rust-stable/x86_64/26.08\n\
                   io.example.App\t0.38.1\tapp/io.example.App/x86_64/master\n\
                   org.gnome.Platform\t\truntime/org.gnome.Platform/x86_64/50\n";
        let updates = parse_updates(out);
        assert_eq!(updates.apps.len(), 1);
        assert_eq!(updates.apps["io.example.App"].as_deref(), Some("0.38.1"));
        assert_eq!(updates.runtimes.len(), 2, "duplicate refs are listed once");
        let platform = &updates.runtimes[0];
        assert_eq!(platform.update_id, "runtime/org.gnome.Platform/x86_64/50");
        assert_eq!(platform.id, "org.gnome.Platform");
        assert_eq!(platform.branch, "50");
        assert_eq!(platform.version, None);
        assert_eq!(updates.runtimes[1].version.as_deref(), Some("1.100.1"));
    }

    #[test]
    fn update_versions_are_found_by_ref() {
        let versions = parse_update_versions(
            "md.obsidian.Obsidian\t1.16.2\tapp/md.obsidian.Obsidian/x86_64/stable\n\
             org.gnome.Platform\t\truntime/org.gnome.Platform/x86_64/50\n\
             org.example.Old\t1.0\n",
        );
        assert_eq!(versions.len(), 1);
        assert_eq!(versions["app/md.obsidian.Obsidian/x86_64/stable"], "1.16.2");
    }

    #[test]
    fn runtimes_are_grouped_by_installation() {
        let runtimes = [
            "runtime/org.gnome.Platform/x86_64/50",
            "runtime/org.gnome.Sdk/x86_64/51",
            "runtime/org.example.Gone/x86_64/1",
            "runtime/org.example.Both/x86_64/2",
        ];
        let installed = parse_runtime_installations(
            "org.gnome.Platform/x86_64/50\tsystem\n\
             org.gnome.Sdk/x86_64/51\tuser\n\
             org.example.Both/x86_64/2\tuser\n\
             org.example.Both/x86_64/2\tsystem\n",
        );
        let groups = group_by_installation(&runtimes, &installed);
        assert_eq!(
            groups,
            [
                (
                    "user".to_owned(),
                    vec![
                        "runtime/org.gnome.Sdk/x86_64/51".to_owned(),
                        "runtime/org.example.Both/x86_64/2".to_owned(),
                    ]
                ),
                (
                    "system".to_owned(),
                    vec![
                        "runtime/org.gnome.Platform/x86_64/50".to_owned(),
                        "runtime/org.example.Gone/x86_64/1".to_owned(),
                        "runtime/org.example.Both/x86_64/2".to_owned(),
                    ]
                ),
            ]
        );
    }

    #[test]
    fn progress_spreads_over_parts() {
        let at = |fraction| Progress {
            stage: ProgressStage::Installing,
            fraction,
            bytes: None,
            message: None,
        };
        assert_eq!(scale_progress(at(Some(0.5)), 1, 2).fraction, Some(0.75));
        assert_eq!(scale_progress(at(Some(1.0)), 0, 2).fraction, Some(0.5));
        assert_eq!(scale_progress(at(Some(0.4)), 0, 1).fraction, Some(0.4));
        assert_eq!(scale_progress(at(None), 1, 2).fraction, Some(0.5));
        assert_eq!(scale_progress(at(None), 0, 2).fraction, None);
    }

    #[test]
    fn escapes_are_stripped() {
        let line = "\x1b[KUpdating 1/1\u{2026} \x1b[1m\u{2588}\u{2588}\x1b[0m  45%\x1b]0;t\x07";
        let clean = strip_escapes(line);
        assert_eq!(clean, "Updating 1/1\u{2026} \u{2588}\u{2588}  45%");
        let p = parse_progress(&clean).unwrap();
        assert_eq!(p.fraction, Some(0.45));
        assert_eq!(strip_escapes("plain"), "plain");
    }

    #[test]
    fn progress_single_step() {
        let p = parse_progress("Installing… ██████████▌ 50%  1.2 MB/s  00:12").unwrap();
        assert_eq!(p.stage, ProgressStage::Installing);
        assert_eq!(p.fraction, Some(0.5));
    }

    #[test]
    fn progress_multi_step() {
        let p = parse_progress("Updating 2/4… ████ 50%  3.4 MB/s  00:01").unwrap();
        assert_eq!(p.fraction, Some(0.375));
        let p = parse_progress("Installing 1/1... 100%").unwrap();
        assert_eq!(p.fraction, Some(1.0));
    }

    #[test]
    fn progress_ignores_other_lines() {
        assert_eq!(parse_progress("Looking for matches…"), None);
        assert_eq!(parse_progress("Installing 1/2…"), None);
        assert_eq!(parse_progress(""), None);
    }

    #[test]
    fn unused_rows() {
        let stdout = "\nThese runtimes in installation 'user' are pinned and won't be removed; see flatpak-pin(1):\n  runtime/org.gnome.Sdk/x86_64/51\n\n\n 1.\t   \torg.freedesktop.Platform.openh264\t2.2.0\tr\n 2.\t   \torg.gnome.Platform\t49\tr\n\nProceed with these changes to the user installation? [Y/n]: n\n";
        assert_eq!(
            parse_unused(stdout),
            [
                (
                    "org.freedesktop.Platform.openh264".to_owned(),
                    "2.2.0".to_owned()
                ),
                ("org.gnome.Platform".to_owned(), "49".to_owned()),
            ]
        );
        assert!(parse_unused("Nothing unused to uninstall\n").is_empty());
    }

    #[test]
    fn runtime_sizes() {
        let stdout = "org.gnome.Platform\t49\t1.1\u{a0}GB\norg.gtk.Gtk3theme.Yaru\t3.22\t744.4\u{a0}kB\norg.gtk.Gtk3theme.Yaru\t3.22\t744.4\u{a0}kB\nbroken\t1\t?\n";
        let sizes = parse_runtime_sizes(stdout);
        assert_eq!(
            sizes[&("org.gnome.Platform".into(), "49".into())],
            1_100_000_000
        );
        assert_eq!(
            sizes[&("org.gtk.Gtk3theme.Yaru".into(), "3.22".into())],
            1_488_800
        );
        assert!(!sizes.contains_key(&("broken".into(), "1".into())));
        assert_eq!(parse_size("512 bytes"), Some(512));
        assert_eq!(parse_size("2.0 MB"), Some(2_000_000));
        assert_eq!(parse_size("12"), None);
    }

    #[test]
    fn not_found_detection() {
        assert!(is_not_found(
            "error: org.foo.Bar/*unspecified*/* not installed"
        ));
        assert!(is_not_found(
            "error: Nothing matches org.foo.Bar in remote flathub"
        ));
        assert!(!is_not_found("error: Unable to connect"));
    }
}
