//! The app icon inside a `.deb` or `.rpm` file, shown while the file is added
//! (ADR-055).
//!
//! `dpkg-deb` or `rpm2cpio` unpacks the files to a pipe, which is read in
//! memory: nothing is written to disk and nothing from the package runs.

use std::collections::HashMap;
use std::io::{self, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};

use super::local::visible_entry;
use super::package_file::format_of;
use crate::appimage::IconData;
use crate::appimage::bundle::{resolve_link, sniff_image};
use crate::error::{AtlasError, Result};
use crate::model::PackageFormat;

/// Largest desktop entry or icon read.
const MAX_FILE: u64 = 8 * 1024 * 1024;
/// Most bytes kept from one pass; what does not fit is read by a further one.
const MAX_KEPT: u64 = 32 * 1024 * 1024;
/// Most files and links remembered from one pass.
const MAX_ENTRIES: usize = 20_000;
/// Longest file name accepted in a cpio archive.
const MAX_NAME: u64 = 4096;
/// Passes over a package: the usual places, then an icon elsewhere (`/opt`),
/// then the target of a link there.
const MAX_PASSES: usize = 3;
/// Links followed before giving up.
const MAX_LINKS: usize = 8;

const DESKTOP_DIR: &str = "/usr/share/applications/";
const ICONS_DIR: &str = "/usr/share/icons/";
const PIXMAPS_DIR: &str = "/usr/share/pixmaps/";

/// The icon of the app in the package file at `path`. `package` is the
/// package's name, which picks between several desktop entries. `None` when
/// the package has no app or no icon, as with command line tools.
pub async fn read(path: &Path, package: &str) -> Result<Option<IconData>> {
    let (path, package) = (path.to_path_buf(), package.to_owned());
    tokio::task::spawn_blocking(move || read_blocking(&path, &package))
        .await
        .map_err(|e| AtlasError::Metadata(format!("background task failed: {e}")))?
}

fn read_blocking(path: &Path, package: &str) -> Result<Option<IconData>> {
    let rpm = format_of(path) == Some(PackageFormat::Rpm);
    find(package, |files| {
        let (program, args): (_, &[&str]) = if rpm {
            ("rpm2cpio", &[])
        } else {
            ("dpkg-deb", &["--fsys-tarfile"])
        };
        let mut child = Command::new(program)
            .args(args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Unpacker)
            .map_err(|e| AtlasError::io(program, e))?;
        let Some(output) = child.0.stdout.take() else {
            return Ok(());
        };
        let output = BufReader::new(output);
        if rpm {
            read_cpio(output, files)
        } else {
            read_tar(output, files)
        }
        .map_err(|e| AtlasError::io(path, e))
    })
}

/// A running unpacker, stopped when it is no longer read.
struct Unpacker(Child);

impl Drop for Unpacker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What is known about a file in the package.
#[derive(Debug)]
enum Entry {
    Data(Vec<u8>),
    /// Seen, but not kept.
    Skipped,
    Link(PathBuf),
}

/// Files collected from the package, by absolute path.
#[derive(Debug, Default)]
struct Files {
    entries: HashMap<String, Entry>,
    /// A file outside the usual places to read in this pass.
    wanted: Option<String>,
    kept: u64,
}

impl Files {
    fn wants(&self, path: &str) -> bool {
        self.wanted.as_deref() == Some(path)
            || (self.wanted.is_none()
                && ((path.starts_with(DESKTOP_DIR) && path.ends_with(".desktop"))
                    || path.starts_with(ICONS_DIR)
                    || path.starts_with(PIXMAPS_DIR)))
    }

    fn add_file(&mut self, path: String, size: u64, data: &mut impl Read) -> io::Result<()> {
        if !self.wants(&path) {
            return Ok(());
        }
        let wanted = self.wanted.is_some();
        let entry = if size <= MAX_FILE && (wanted || self.kept + size <= MAX_KEPT) {
            let mut bytes = Vec::new();
            data.take(size).read_to_end(&mut bytes)?;
            self.kept += size;
            Entry::Data(bytes)
        } else {
            Entry::Skipped
        };
        self.insert(path, entry);
        Ok(())
    }

    /// Links are remembered everywhere: an icon may lead through them.
    fn add_link(&mut self, path: String, target: PathBuf) {
        self.insert(path, Entry::Link(target));
    }

    fn insert(&mut self, path: String, entry: Entry) {
        if self.entries.len() < MAX_ENTRIES || self.wanted.as_ref() == Some(&path) {
            self.entries.insert(path, entry);
        }
    }

    /// Follows links from `path` to a file.
    fn target(&self, path: &str) -> Option<String> {
        let mut path = path.to_owned();
        for _ in 0..MAX_LINKS {
            let Some(Entry::Link(link)) = self.entries.get(&path) else {
                return Some(path);
            };
            path = plain_path(&resolve_link(Path::new(&path), link)?)?;
        }
        None
    }

    /// `Icon=` values of the apps, the one named like `package` first.
    fn icon_names(&self, package: &str) -> Vec<String> {
        let mut apps: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                let id = path.strip_prefix(DESKTOP_DIR)?.strip_suffix(".desktop")?;
                let Entry::Data(bytes) = entry else {
                    return None;
                };
                let icon = visible_entry(&String::from_utf8_lossy(bytes))?.get_string("Icon")?;
                let last = id.rsplit('.').next().unwrap_or(id);
                let other =
                    !id.eq_ignore_ascii_case(package) && !last.eq_ignore_ascii_case(package);
                (!icon.is_empty()).then(|| ((other, id.len(), id.to_owned()), icon))
            })
            .collect();
        apps.sort();
        apps.into_iter().map(|(_, icon)| icon).collect()
    }

    /// Files that may be the icon `name`, best first.
    fn candidates(&self, name: &str) -> Vec<String> {
        if name.starts_with('/') {
            return plain_path(Path::new(name)).into_iter().collect();
        }
        let mut found: Vec<_> = self
            .entries
            .keys()
            .filter_map(|path| Some((icon_rank(path, name)?, path.clone())))
            .collect();
        found.sort();
        found.into_iter().map(|(_, path)| path).collect()
    }
}

/// Finds the icon; `pass` reads the package's files into [`Files`].
fn find(package: &str, pass: impl Fn(&mut Files) -> Result<()>) -> Result<Option<IconData>> {
    let mut files = Files::default();
    pass(&mut files)?;
    let candidates: Vec<String> = files
        .icon_names(package)
        .iter()
        .flat_map(|name| files.candidates(name))
        .collect();
    let mut passes = 1;
    for candidate in candidates {
        while let Some(path) = files.target(&candidate) {
            if let Some(Entry::Data(bytes)) = files.entries.get(&path) {
                if let Some(extension) = sniff_image(bytes) {
                    return Ok(Some(IconData {
                        bytes: bytes.clone(),
                        extension,
                    }));
                }
                break;
            }
            if passes == MAX_PASSES || files.wanted.as_ref() == Some(&path) {
                break;
            }
            passes += 1;
            files.wanted = Some(path);
            pass(&mut files)?;
        }
    }
    Ok(None)
}

/// How well the file at `path` suits as the app icon `name`, lowest first;
/// `None` when it is another file. Prefers the `hicolor` theme, then vector
/// images, then large ones; `pixmaps` come last.
pub(crate) fn icon_rank(path: &str, name: &str) -> Option<(u8, u32)> {
    let (_, file) = path.rsplit_once('/')?;
    let stem = file.rsplit_once('.').map_or(file, |(stem, ext)| {
        if matches!(ext, "svg" | "png" | "xpm") {
            stem
        } else {
            file
        }
    });
    // Some entries name the file with its extension.
    if name.is_empty() || (stem != name && file != name) {
        return None;
    }
    if path.starts_with(PIXMAPS_DIR) {
        return Some((3, 0));
    }
    let Some((theme, rest)) = path.strip_prefix(ICONS_DIR)?.split_once('/') else {
        return Some((2, 0));
    };
    if rest.split('/').any(|part| part == "symbolic") {
        return None;
    }
    let size = rest
        .split('/')
        .find_map(|part| part.split('x').next()?.parse::<u32>().ok());
    let rank = match size {
        None => 0,
        // Larger than ever shown: slower to decode, no better.
        Some(size) if size > 512 => size,
        Some(size) => 513 - size,
    };
    Some((u8::from(theme != "hicolor"), rank))
}

/// `path` as an absolute path without `.`; `None` when it contains `..` or
/// is not UTF-8.
pub(crate) fn plain_path(path: &Path) -> Option<String> {
    let mut out = String::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                out.push('/');
                out.push_str(part.to_str()?);
            }
            Component::RootDir | Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

fn read_tar(input: impl Read, files: &mut Files) -> io::Result<()> {
    let mut archive = tar::Archive::new(input);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let Some(path) = plain_path(&entry.path()?) else {
            continue;
        };
        let kind = entry.header().entry_type();
        if kind.is_file() {
            let size = entry.size();
            files.add_file(path, size, &mut entry)?;
        } else if let Some(target) = entry.link_name()? {
            // Hard links name a path in the archive, not one beside the link.
            let target = if kind.is_hard_link() {
                Path::new("/").join(target)
            } else {
                target.into_owned()
            };
            files.add_link(path, target);
        }
    }
    Ok(())
}

/// Reads the "newc" cpio archive `rpm2cpio` writes.
fn read_cpio(mut input: impl Read, files: &mut Files) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid cpio archive");
    loop {
        let mut header = [0u8; 110];
        input.read_exact(&mut header)?;
        if !matches!(&header[..6], b"070701" | b"070702") {
            return Err(invalid());
        }
        let field = |index: usize| {
            let start = 6 + index * 8;
            std::str::from_utf8(&header[start..start + 8])
                .ok()
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .ok_or_else(invalid)
        };
        let (mode, size, name_size) = (field(1)?, field(6)?, field(11)?);
        if name_size > MAX_NAME {
            return Err(invalid());
        }
        let mut name = Vec::new();
        (&mut input).take(name_size).read_to_end(&mut name)?;
        skip(&mut input, padding(110 + name_size))?;
        let name = String::from_utf8_lossy(&name);
        let name = name.trim_end_matches('\0');
        if name == "TRAILER!!!" {
            return Ok(());
        }
        let mut data = (&mut input).take(size);
        if let Some(path) = plain_path(Path::new(name)) {
            match mode & 0o170_000 {
                0o100_000 => files.add_file(path, size, &mut data)?,
                0o120_000 if size <= MAX_NAME => {
                    let mut target = String::new();
                    data.read_to_string(&mut target)?;
                    files.add_link(path, target.into());
                }
                _ => {}
            }
        }
        let rest = data.limit();
        skip(&mut input, rest + padding(size))?;
    }
}

/// Bytes that fill `length` up to a multiple of four.
fn padding(length: u64) -> u64 {
    length.wrapping_neg() % 4
}

fn skip(input: &mut impl Read, count: u64) -> io::Result<()> {
    let skipped = io::copy(&mut input.take(count), &mut io::sink())?;
    if skipped == count {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const PNG: &str = "\u{0}png";

    /// Bytes standing in for a PNG that ends in `mark`.
    fn png(mark: &str) -> Vec<u8> {
        [b"\x89PNG\r\n\x1a\n", mark.as_bytes()].concat()
    }

    enum Item<'a> {
        File(&'a str, Vec<u8>),
        Link(&'a str, &'a str),
    }
    use Item::{File, Link};

    fn desktop(path: &str, body: &str) -> (String, Vec<u8>) {
        (
            format!("./usr/share/applications/{path}"),
            format!("[Desktop Entry]\nType=Application\nName=X\nExec=x\n{body}").into_bytes(),
        )
    }

    fn tar_of(items: &[Item]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for item in items {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            match item {
                File(path, data) => {
                    header.set_size(data.len() as u64);
                    builder.append_data(&mut header, path, &data[..]).unwrap();
                }
                Link(path, target) => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    builder.append_link(&mut header, path, target).unwrap();
                }
            }
        }
        builder.into_inner().unwrap()
    }

    fn cpio_of(items: &[Item]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut add = |name: &str, mode: u32, data: &[u8]| {
            let mut fields = [0usize; 13];
            fields[1] = mode as usize;
            fields[6] = data.len();
            fields[11] = name.len() + 1;
            out.extend(b"070701");
            for field in fields {
                out.extend(format!("{field:08X}").bytes());
            }
            out.extend(name.bytes());
            out.push(0);
            out.resize(out.len().next_multiple_of(4), 0);
            out.extend(data);
            out.resize(out.len().next_multiple_of(4), 0);
        };
        for item in items {
            match item {
                File(path, data) => add(path, 0o100_644, data),
                Link(path, target) => add(path, 0o120_777, target.as_bytes()),
            }
        }
        add("TRAILER!!!", 0, b"");
        out
    }

    /// The icon found in both archive kinds, and the passes it took.
    fn icon(package: &str, items: &[Item]) -> (Option<Vec<u8>>, usize) {
        let (tar, cpio) = (tar_of(items), cpio_of(items));
        let run = |rpm: bool| {
            let passes = Cell::new(0);
            let found = find(package, |files| {
                passes.set(passes.get() + 1);
                if rpm {
                    read_cpio(&cpio[..], files)
                } else {
                    read_tar(&tar[..], files)
                }
                .map_err(|e| AtlasError::io("test", e))
            });
            (found.unwrap().map(|i| i.bytes), passes.get())
        };
        let result = run(false);
        assert_eq!(result, run(true));
        result
    }

    #[test]
    fn themed_icon_of_the_main_app() {
        let (handler, handler_text) = desktop("code-url.desktop", "NoDisplay=true\nIcon=url\n");
        let (other, other_text) = desktop("a.desktop", "Icon=other\n");
        let (code, code_text) = desktop("code.desktop", "Icon=code\n");
        let items = [
            File("./usr/share/icons/hicolor/48x48/apps/code.png", png("48")),
            File(
                "./usr/share/icons/hicolor/256x256/apps/code.png",
                png("256"),
            ),
            File(
                "./usr/share/icons/hicolor/48x48/apps/other.png",
                png("other"),
            ),
            File("./usr/share/pixmaps/url.png", png("url")),
            File(&handler, handler_text),
            File(&other, other_text),
            File(&code, code_text),
        ];
        assert_eq!(icon("code", &items), (Some(png("256")), 1));
        assert_eq!(icon("unrelated", &items), (Some(png("other")), 1));
    }

    #[test]
    fn icons_elsewhere_take_another_pass() {
        let (path, text) = desktop("tool.desktop", "Icon=/opt/Tool/icon.png\n");
        let items = [File("./opt/Tool/icon.png", png("opt")), File(&path, text)];
        assert_eq!(icon("tool", &items), (Some(png("opt")), 2));

        let (path, text) = desktop("tool.desktop", "Icon=tool\n");
        let items = [
            File("./opt/tool/logo.png", png("linked")),
            Link("./usr/share/pixmaps/tool.png", "../../../opt/tool/logo.png"),
            File(&path, text),
        ];
        assert_eq!(icon("tool", &items), (Some(png("linked")), 2));
    }

    #[test]
    fn packages_without_an_icon() {
        assert_eq!(
            icon("x", &[File("./usr/bin/x", b"abc".to_vec())]),
            (None, 1)
        );
        let (path, text) = desktop("x.desktop", "Icon=x\n");
        let items = [
            File(&path, text),
            File("./usr/share/pixmaps/x.png", PNG.into()),
        ];
        assert_eq!(icon("x", &items), (None, 1));
        // Loops and links out of the package end the search.
        let (path, text) = desktop("x.desktop", "Icon=x\n");
        let items = [
            File(&path, text),
            Link("./usr/share/pixmaps/x.png", "x.png"),
            Link("./usr/share/pixmaps/x.svg", "../../../../../etc/x.svg"),
        ];
        assert_eq!(icon("x", &items), (None, 1));
    }

    #[test]
    fn damaged_archives_are_errors() {
        let cpio = cpio_of(&[File("./usr/share/pixmaps/x.png", png("x"))]);
        assert!(read_cpio(&cpio[..130], &mut Files::default()).is_err());
        assert!(read_cpio(&b"not an archive"[..], &mut Files::default()).is_err());
    }

    #[test]
    fn ranks() {
        let rank = |path: &str| icon_rank(&format!("/usr/share/{path}"), "a.b");
        let order = [
            "icons/hicolor/scalable/apps/a.b.svg",
            "icons/hicolor/512x512/apps/a.b.png",
            "icons/hicolor/48x48/apps/a.b.png",
            "icons/hicolor/1024x1024/apps/a.b.png",
            "icons/Papirus/scalable/apps/a.b.svg",
            "icons/a.b.png",
            "pixmaps/a.b.xpm",
        ];
        let ranks: Vec<_> = order.map(|p| rank(p).unwrap()).into();
        assert!(ranks.is_sorted(), "{ranks:?}");
        assert_eq!(rank("icons/hicolor/symbolic/apps/a.b.svg"), None);
        assert_eq!(rank("pixmaps/a.png"), None);
        assert_eq!(icon_rank("/usr/share/pixmaps/a.png", "a.png"), Some((3, 0)));
    }

    /// `ATLAS_PACKAGE=<file> cargo test -p atlas-core -- --ignored --nocapture live_package_icon`
    #[tokio::test]
    #[ignore = "needs a real package file"]
    async fn live_package_icon() {
        let Ok(file) = std::env::var("ATLAS_PACKAGE") else {
            eprintln!("set ATLAS_PACKAGE");
            return;
        };
        let start = std::time::Instant::now();
        let icon = read(Path::new(&file), "").await.unwrap();
        println!(
            "{file}: {:?} ({:?})",
            icon.map(|i| (i.extension, i.bytes.len())),
            start.elapsed()
        );
    }
}
