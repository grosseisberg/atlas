//! Which Debian packages the store shows.
//!
//! The archive holds ~100,000 binary packages, most of them libraries,
//! development files, documentation, translations or language bindings that
//! nobody installs from a store. Programs, including command line tools such
//! as `fastfetch`, stay.

/// Sections (without the `universe/` style component prefix) left out.
const HIDDEN_SECTIONS: &[&str] = &[
    "libs",
    "libdevel",
    "oldlibs",
    "doc",
    "debug",
    "kernel",
    "fonts",
    "translations",
    "localization",
    "introspection",
    "metapackages",
    "python",
    "perl",
    "ruby",
    "php",
    "java",
    "javascript",
    "haskell",
    "ocaml",
    "golang",
    "rust",
    "lisp",
    "gnu-r",
    "tex",
    "cli-mono",
    "zope",
    "debian-installer",
    "tasks",
];

/// Name prefixes of library, binding and data package families.
const HIDDEN_PREFIXES: &[&str] = &[
    "linux-",
    "language-pack-",
    "firmware-",
    "fonts-",
    "xfonts-",
    "ttf-",
    "otf-",
    "texlive-",
    "python3-",
    "python-",
    "golang-",
    "node-",
    "ruby-",
    "php-",
    "r-cran-",
    "r-bioc-",
    "librust-",
    "libghc-",
    "haskell-",
    "ocaml-",
    "lua-",
    "elpa-",
    "gir1.2-",
    "hunspell-",
    "myspell-",
    "aspell-",
    "hyphen-",
    "mythes-",
    "wamerican",
    "wbritish",
    "dict-",
    "tesseract-ocr-",
    "festvox-",
    "festlex-",
    "sphinx-",
    "sword-",
    "gccgo-",
    "gfortran-",
    "lib64",
    "lib32",
    "libx32",
];

/// Name suffixes of split-off parts of a program.
const HIDDEN_SUFFIXES: &[&str] = &[
    "-dev",
    "-dbg",
    "-dbgsym",
    "-doc",
    "-docs",
    "-data",
    "-common",
    "-examples",
    "-dkms",
    "-source",
    "-src",
    "-headers",
    "-tests",
    "-l10n",
    "-i18n",
    "-locales",
    "-cross",
    "-multilib",
    "-for-build",
    "-plugins",
    "-modules",
    "-module",
    "-wallpapers",
    "-keyring",
    "-dev-bin",
];

/// Name parts of per-language add-on packages (`libreoffice-l10n-de`).
const HIDDEN_INFIXES: &[&str] = &[
    "-l10n-",
    "-help-",
    "-langpack-",
    "-locale-",
    "-i18n-",
    "-linux-gnu",
    "-plugin-",
    "-module-",
    "-backend-",
];

/// Whether a package with this name, section and short description is a program to show.
pub fn is_app(name: &str, section: &str, summary: &str) -> bool {
    let section = section.rsplit('/').next().unwrap_or(section);
    if HIDDEN_SECTIONS.contains(&section) {
        return false;
    }
    // Shared libraries outside the library sections: `libfoo3`, `libfoo1t64`.
    if name.starts_with("lib")
        && (name.ends_with(|c: char| c.is_ascii_digit()) || name.ends_with("t64"))
    {
        return false;
    }
    if HIDDEN_PREFIXES.iter().any(|p| name.starts_with(p))
        || HIDDEN_SUFFIXES.iter().any(|s| name.ends_with(s))
        || HIDDEN_INFIXES.iter().any(|i| name.contains(i))
    {
        return false;
    }
    let summary = summary.to_lowercase();
    !(summary.contains("transitional") || summary.contains("dummy package"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_programs() {
        assert!(is_app("fastfetch", "universe/utils", "neofetch-like tool"));
        assert!(is_app("htop", "utils", "interactive processes viewer"));
        assert!(is_app("gimp", "graphics", "GNU Image Manipulation Program"));
        assert!(is_app(
            "libreoffice-writer",
            "editors",
            "office productivity suite"
        ));
        assert!(is_app(
            "libvirt-clients",
            "admin",
            "Programs for the libvirt library"
        ));
        assert!(is_app(
            "git",
            "vcs",
            "fast, scalable, distributed revision control"
        ));
    }

    #[test]
    fn hides_libraries_and_parts() {
        assert!(!is_app("libyyjson0", "universe/libs", "fast JSON library"));
        assert!(!is_app("libssl-dev", "libdevel", "SSL development files"));
        assert!(!is_app("libfoo3", "utils", "foo library"));
        assert!(!is_app("gimp-data", "graphics", "data files for GIMP"));
        assert!(!is_app(
            "python3-requests",
            "universe/python",
            "HTTP library"
        ));
        assert!(!is_app("python3-foo", "utils", "x"));
        assert!(!is_app("linux-image-6.0", "kernel", "Linux kernel image"));
        assert!(!is_app(
            "libreoffice-l10n-de",
            "localization",
            "German language package"
        ));
        assert!(!is_app("fonts-noto", "fonts", "Noto fonts"));
        assert!(!is_app("gcc-doc", "doc", "documentation"));
        assert!(!is_app("gcc-16-plugin-dev-i686-linux-gnu", "devel", "x"));
        assert!(!is_app("geany-plugin-sendmail", "devel", "x"));
        assert!(!is_app("dict-freedict-fra-spa", "text", "x"));
        assert!(!is_app("tesseract-ocr-fil", "graphics", "x"));
    }

    #[test]
    fn hides_transitional_packages() {
        assert!(!is_app(
            "firefox",
            "web",
            "Transitional package - firefox -> firefox snap"
        ));
        assert!(!is_app("old-tool", "utils", "dummy package for upgrades"));
    }
}
