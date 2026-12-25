//! Which RPM packages the store shows without AppStream data.
//!
//! Fedora has ~70,000 packages and no sections to sort them by, so the name
//! and the summary decide. Programs, including command line tools, stay.

/// Updated packages that only take effect after a restart, like the ones
/// `dnf needs-restarting` checks.
const RESTART: &[&str] = &[
    "dbus-broker",
    "dbus-daemon",
    "glibc",
    "kernel",
    "kernel-core",
    "kernel-rt",
    "linux-firmware",
    "microcode_ctl",
    "openssl-libs",
    "systemd",
];

/// Name prefixes of library, binding and data package families.
const HIDDEN_PREFIXES: &[&str] = &[
    "R-",
    "aspell-",
    "compat-",
    "erlang-",
    "fedora-",
    "gap-pkg-",
    "ghc-",
    "ghc9",
    "glibc",
    "golang-",
    "google-noto-",
    "gstreamer1-",
    "hunspell-",
    "hyphen-",
    "ibus-table-",
    "java-",
    "kernel",
    "kf5-",
    "kf6-",
    "langpacks-",
    "lua-",
    "mingw",
    "mythes-",
    "nodejs-",
    "ocaml-",
    "octave-",
    "perl-",
    "php-",
    "plasma-",
    "pypy",
    "python-",
    "python3",
    "qt5-",
    "qt6-",
    "rubygem-",
    "rust-",
    "selinux-policy",
    "sugar-",
    "texlive-",
    "tesseract-langpack-",
    "xorg-x11-drv-",
];

/// Name suffixes of split-off parts of a program.
const HIDDEN_SUFFIXES: &[&str] = &[
    "-agents",
    "-api",
    "-common",
    "-completion",
    "-config",
    "-core-libs",
    "-data",
    "-debuginfo",
    "-debugsource",
    "-devel",
    "-doc",
    "-docs",
    "-examples",
    "-filesystem",
    "-firmware",
    "-fonts",
    "-headers",
    "-help",
    "-icon-theme",
    "-javadoc",
    "-lang",
    "-langpack",
    "-langpacks",
    "-lib",
    "-libs",
    "-license",
    "-locale",
    "-macros",
    "-module",
    "-modules",
    "-parent",
    "-plugin",
    "-plugins",
    "-repos",
    "-rpm-macros",
    "-selinux",
    "-sounds",
    "-src",
    "-static",
    "-test",
    "-tests",
    "-theme",
    "-themes",
    "-wallpapers",
    "-backgrounds",
];

/// Name parts of per-language and per-backend add-on packages.
const HIDDEN_INFIXES: &[&str] = &[
    "-backgrounds-",
    "-devel-",
    "-doc-",
    "-fonts-",
    "-help-",
    "-i18n-",
    "-langpack-",
    "-libs-",
    "-linux-gnu",
    "-plugin-",
    "-plugins-",
    "-static-",
    "-theme-",
];

/// Whether a package with this name and summary is a program to show.
pub fn is_app(name: &str, summary: &str) -> bool {
    if HIDDEN_PREFIXES.iter().any(|p| name.starts_with(p))
        || HIDDEN_SUFFIXES.iter().any(|s| name.ends_with(s))
        || HIDDEN_INFIXES.iter().any(|i| name.contains(i))
    {
        return false;
    }
    let summary = summary.to_lowercase();
    // `libreoffice-writer` and `libvirt-client` are programs, `libfoo` is not.
    if name.starts_with("lib") {
        return ["tool", "util", "program", "client", "command", "office"]
            .iter()
            .any(|word| summary.contains(word));
    }
    ![
        "bindings",
        "driver",
        "extension",
        "extension module",
        "header files",
        "language support",
        "libraries",
        "library",
        "meta package",
        "metapackage",
        "plugin",
        "plugins",
    ]
    .iter()
    .any(|word| ends_as_noun(&summary, word))
}

/// Whether `summary` describes the package as a `noun` ("JSON library",
/// "Library for X") rather than mentioning one ("Manage your music library
/// from the terminal").
fn ends_as_noun(summary: &str, noun: &str) -> bool {
    let summary = summary.trim_end_matches('.');
    summary.starts_with(noun)
        || summary.match_indices(noun).any(|(i, _)| {
            let rest = &summary[i + noun.len()..];
            rest.is_empty()
                || rest.starts_with(',')
                || [" for ", " in ", " that ", " to ", " with ", " written "]
                    .iter()
                    .any(|next| rest.starts_with(next))
        })
}

/// Whether updating the package `id` (`name;version;…`) needs a restart.
pub fn needs_restart(id: &str) -> bool {
    id.split(';').next().is_some_and(|n| RESTART.contains(&n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_programs() {
        for (name, summary) in [
            ("fastfetch", "Fast neofetch-like system information tool"),
            ("htop", "Interactive process viewer"),
            (
                "libreoffice-writer",
                "LibreOffice Word Processor Application",
            ),
            (
                "libvirt-client",
                "Client side utilities of the libvirt library",
            ),
            (
                "vim-enhanced",
                "A version of the VIM editor which includes recent enhancements",
            ),
            ("beets", "Music library manager and MusicBrainz tagger"),
        ] {
            assert!(is_app(name, summary), "{name}");
        }
    }

    #[test]
    fn hides_libraries_and_parts() {
        for (name, summary) in [
            (
                "openssl-libs",
                "A general purpose cryptography library with TLS",
            ),
            (
                "yyjson",
                "A high performance JSON library written in ANSI C",
            ),
            ("libdrm", "Direct Rendering Manager runtime"),
            ("gtk4-devel", "Development files for gtk4"),
            ("python3-requests", "HTTP library, written in Python"),
            ("kernel-core", "The Linux kernel"),
            ("gimp-help-de", "German help"),
            ("ruby-hivex", "Ruby bindings for hivex"),
        ] {
            assert!(!is_app(name, summary), "{name}");
        }
    }

    #[test]
    fn restart_packages() {
        assert!(needs_restart("kernel-core;7.3-1;x86_64;updates"));
        assert!(needs_restart("glibc;2.44-2;x86_64;updates"));
        assert!(!needs_restart("glibc-devel;2.44-2;x86_64;updates"));
    }
}
