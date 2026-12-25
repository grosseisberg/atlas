//! What the `rpm` tool and DNF's state file say about installed packages.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;

use tokio::process::Command;

use super::OFFICIAL_VENDORS;
use crate::error::{AtlasError, Result};

/// Fields of a [`Record`], separated by tabs. The epoch is written the way
/// PackageKit writes it.
const RECORD_FORMAT: &str = "%{NAME}\\t%|EPOCH?{%{EPOCH}:}|%{VERSION}-%{RELEASE}\\t%{ARCH}\\t%{VENDOR}\\t%{URL}\\t%{LICENSE}\\t%{SUMMARY}\\n";

/// An installed package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub vendor: Option<String>,
    pub url: Option<String>,
    pub license: Option<String>,
    pub summary: String,
}

impl Record {
    pub fn is_official(&self) -> bool {
        self.vendor
            .as_deref()
            .is_some_and(|v| OFFICIAL_VENDORS.contains(&v))
    }

    /// Built for this machine's main architecture (not `i686` on `x86_64`).
    pub fn is_native(&self) -> bool {
        self.arch == "noarch" || self.arch == std::env::consts::ARCH
    }
}

/// Every installed package.
pub(super) async fn installed() -> Result<Vec<Record>> {
    Ok(parse_records(
        &run(&["-qa", "--queryformat", RECORD_FORMAT]).await?,
    ))
}

/// Desktop entries and metainfo files of every installed package.
pub(super) async fn app_files() -> Result<HashMap<String, Vec<String>>> {
    Ok(parse_app_files(
        &run(&["-qa", "--queryformat", "[%{=NAME}\\t%{FILENAMES}\\n]"]).await?,
    ))
}

/// Files of the installed package `name`.
pub(super) async fn files_of(name: &str) -> Result<Vec<String>> {
    let text = run(&["-q", "--list", "--", name]).await?;
    Ok(text.lines().map(str::to_owned).collect())
}

pub(super) fn parse_records(text: &str) -> Vec<Record> {
    let field = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value != "(none)").then(|| value.to_owned())
    };
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(7, '\t');
            let mut next = || parts.next();
            Some(Record {
                name: next()?.to_owned(),
                version: next()?.to_owned(),
                arch: next()?.to_owned(),
                vendor: field(next()?),
                url: field(next()?),
                license: field(next()?),
                summary: next()?.to_owned(),
            })
        })
        // Imported signing keys are listed like packages.
        .filter(|r| r.name != "gpg-pubkey")
        .collect()
}

pub(super) fn parse_app_files(text: &str) -> HashMap<String, Vec<String>> {
    let mut files: HashMap<String, Vec<String>> = HashMap::new();
    for (name, path) in text.lines().filter_map(|l| l.split_once('\t')) {
        if crate::backends::local::is_app_file(path) {
            files
                .entry(name.to_owned())
                .or_default()
                .push(path.to_owned());
        }
    }
    files
}

/// Names of the packages the user asked for, from DNF's `packages.toml`
/// (`"name.arch" = {reason = "User"}`). Unknown content yields none.
pub(super) fn user_installed(text: &str) -> HashSet<String> {
    let Ok(state) = text.parse::<toml::Table>() else {
        return HashSet::new();
    };
    state
        .get("packages")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.get("reason").and_then(toml::Value::as_str) == Some("User"))
        .filter_map(|(key, _)| Some(key.rsplit_once('.')?.0.to_owned()))
        .collect()
}

async fn run(args: &[&str]) -> Result<String> {
    let output = Command::new("rpm")
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| AtlasError::io("rpm", e))?;
    if !output.status.success() {
        return Err(AtlasError::CommandFailed {
            command: format!("rpm {}", args.first().copied().unwrap_or_default()),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
