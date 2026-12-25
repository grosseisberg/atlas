//! Local package files the user adds (ADR-042, ADR-053): what is in one, read
//! with `dpkg-deb` or `rpm`, before installing it through PackageKit
//! (`InstallFiles`).
//!
//! A queued install of a local file uses the file's absolute path as the
//! package id; [`is_path`] tells such ids apart from package names, which
//! never contain `/`.

use std::path::Path;

use tokio::process::Command;

use super::apt::control::{long_description, paragraphs};
use crate::error::{AtlasError, Result};
use crate::model::PackageFormat;

/// What a package file says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// Package name.
    pub name: String,
    pub version: String,
    /// First line of the description.
    pub summary: String,
    pub description: String,
    pub architecture: String,
    /// Maintainer (`.deb`) or vendor (`.rpm`), without the address.
    pub maintainer: Option<String>,
}

/// Format of the package file at `path`, by its extension.
pub fn format_of(path: &Path) -> Option<PackageFormat> {
    let extension = path.extension()?;
    [("deb", PackageFormat::Apt), ("rpm", PackageFormat::Rpm)]
        .into_iter()
        .find(|(name, _)| extension.eq_ignore_ascii_case(name))
        .map(|(_, format)| format)
}

/// Whether a package id is the path of a local package file.
pub fn is_path(id: &str) -> bool {
    id.starts_with('/') && format_of(Path::new(id)).is_some()
}

/// Reads what the package file at `path` says about itself.
pub async fn inspect(path: &Path) -> Result<FileInfo> {
    let format = format_of(path)
        .ok_or_else(|| AtlasError::Metadata(format!("{} is not a package file", path.display())))?;
    let (program, args): (_, &[&str]) = match format {
        PackageFormat::Rpm => ("rpm", &["-qp", "--queryformat", RPM_FORMAT, "--"]),
        _ => ("dpkg-deb", &["--field"]),
    };
    let output = Command::new(program)
        .args(args)
        .arg(path)
        .env("LC_ALL", "C.UTF-8")
        .output()
        .await
        .map_err(|e| AtlasError::io(program, e))?;
    if !output.status.success() {
        return Err(AtlasError::CommandFailed {
            command: format!("{program} {}", path.display()),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let info = match format {
        PackageFormat::Rpm => parse_rpm(&text),
        _ => parse_control(&text),
    };
    info.ok_or_else(|| AtlasError::Backend {
        format,
        message: format!("{} has no package name", path.display()),
    })
}

/// Fields [`parse_rpm`] reads; the description may span lines and is last.
const RPM_FORMAT: &str =
    "%{NAME}\\t%{VERSION}-%{RELEASE}\\t%{ARCH}\\t%{VENDOR}\\t%{SUMMARY}\\t%{DESCRIPTION}";

/// Parses what `rpm -qp` prints for [`RPM_FORMAT`].
fn parse_rpm(text: &str) -> Option<FileInfo> {
    let mut fields = text.splitn(6, '\t').map(str::trim);
    let mut next = || fields.next().unwrap_or_default().to_owned();
    let info = FileInfo {
        name: next(),
        version: next(),
        architecture: next(),
        maintainer: Some(next()).filter(|v| !v.is_empty() && v != "(none)"),
        summary: next(),
        description: next(),
    };
    (!info.name.is_empty()).then_some(info)
}

/// Parses the control paragraph `dpkg-deb --field` prints.
pub fn parse_control(text: &str) -> Option<FileInfo> {
    let paragraph = paragraphs(text).into_iter().next()?;
    let field = |name: &str| paragraph.get(name).unwrap_or_default().trim().to_owned();
    let name = field("Package");
    if name.is_empty() {
        return None;
    }
    let description = paragraph.get("Description").unwrap_or_default();
    let maintainer = field("Maintainer");
    let maintainer = maintainer
        .split('<')
        .next()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    Some(FileInfo {
        name,
        version: field("Version"),
        summary: description
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned(),
        description: long_description(description),
        architecture: field("Architecture"),
        maintainer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_paths() {
        assert!(is_path("/home/me/Downloads/code_1.0_amd64.deb"));
        assert!(is_path("/tmp/X.DEB"));
        assert!(is_path("/tmp/code-1.0.x86_64.rpm"));
        assert!(!is_path("fastfetch"));
        assert!(!is_path("code.deb"));
        assert_eq!(format_of(Path::new("/tmp/App.AppImage")), None);
        assert_eq!(
            format_of(Path::new("/tmp/code.RPM")),
            Some(PackageFormat::Rpm)
        );
    }

    #[test]
    fn rpm_fields() {
        let info = parse_rpm(
            "code\t1.107.0-1.el8\tx86_64\t(none)\tCode editing. Redefined.\tLine one\nline two",
        )
        .unwrap();
        assert_eq!(
            (info.name.as_str(), info.version.as_str()),
            ("code", "1.107.0-1.el8")
        );
        assert_eq!(info.maintainer, None);
        assert_eq!(info.description, "Line one\nline two");
        assert_eq!(parse_rpm(""), None);
    }

    #[test]
    fn control_fields() {
        let text = "Package: code\nVersion: 1.107.0-1765\nArchitecture: amd64\n\
            Maintainer: Microsoft Corporation <vscode-linux@microsoft.com>\n\
            Installed-Size: 412345\nDepends: libnss3 (>= 2:3.26)\n\
            Description: Code editing. Redefined.\n Visual Studio Code is a new choice of tool.\n .\n See https://code.visualstudio.com.\n";
        let info = parse_control(text).unwrap();
        assert_eq!(info.name, "code");
        assert_eq!(info.version, "1.107.0-1765");
        assert_eq!(info.architecture, "amd64");
        assert_eq!(info.summary, "Code editing. Redefined.");
        assert_eq!(
            info.description,
            "Visual Studio Code is a new choice of tool.\n\nSee https://code.visualstudio.com."
        );
        assert_eq!(info.maintainer.as_deref(), Some("Microsoft Corporation"));
        assert_eq!(parse_control("Version: 1\n"), None);
    }
}
