//! Reads the metadata of an AppImage file.
//!
//! The desktop entry and icon are taken from the SquashFS image embedded after
//! the ELF runtime (see [`super::elf`]) without executing anything. Other image
//! formats (DwarFS, used by uruntime) cannot be read directly; for DwarFS the
//! system's `dwarfsextract`, if installed, extracts just the desktop entry and
//! icon into a temporary directory, which runs nothing from the file. Without
//! it the AppImage's own runtime does the same (`--appimage-extract PATTERN`).
//! That runs code from the file, so [`inspect`] never does it; only
//! [`inspect_trusted`] may, for files the user agreed to add (ADR-058).

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use backhand::{FilesystemReader, InnerNode, SquashfsFileReader};

use crate::appimage::desktop::DesktopFile;
use crate::appimage::{elf, invalid};
use crate::backends::package_icon::{icon_rank, plain_path};
use crate::error::{AtlasError, Result};

/// The runtime part of an AppImage is small; anything larger is rejected.
const MAX_RUNTIME_SIZE: u64 = 16 * 1024 * 1024;
/// Upper bound for files read from the image (desktop entry, icon).
const MAX_EMBEDDED_FILE: usize = 8 * 1024 * 1024;
/// Symlinks followed inside the image before giving up.
const MAX_SYMLINK_DEPTH: usize = 8;
/// How long the AppImage runtime may take to extract a few files.
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);

/// Metadata extracted from an AppImage.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// Name of the desktop file inside the image, e.g. `org.example.App.desktop`.
    pub desktop_name: String,
    pub desktop: DesktopFile,
    pub icon: Option<IconData>,
    pub update_info: Option<String>,
    /// The embedded image could not be read (e.g. DwarFS instead of SquashFS),
    /// so the desktop entry was made up from the file name.
    pub limited: bool,
}

/// An icon image read from the AppImage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconData {
    pub bytes: Vec<u8>,
    /// `png`, `svg` or `xpm`.
    pub extension: &'static str,
}

impl Bundle {
    /// Stable identifier: the desktop file name without `.desktop`.
    pub fn id(&self) -> &str {
        self.desktop_name
            .strip_suffix(".desktop")
            .unwrap_or(&self.desktop_name)
    }
}

/// Reads the desktop entry, icon and update information of the AppImage at `path`
/// without running anything from it. This is blocking I/O; call it from a
/// blocking task.
pub fn inspect(path: &Path) -> Result<Bundle> {
    read(path, false)
}

/// Like [`inspect`], but images Atlas cannot read may be extracted by the
/// file's own runtime. Only for files the user agreed to add.
pub fn inspect_trusted(path: &Path) -> Result<Bundle> {
    read(path, true)
}

fn read(path: &Path, may_run: bool) -> Result<Bundle> {
    let mut file = File::open(path).map_err(|e| AtlasError::io(path, e))?;
    let (runtime, type2) = read_runtime(&mut file, path)?;
    let mut magic = [0u8; 4];
    file.seek(SeekFrom::Start(runtime.payload_offset))
        .and_then(|_| file.read_exact(&mut magic))
        .map_err(|_| invalid("not an AppImage (no embedded image)"))?;
    if &magic != b"hsqs" {
        return if type2 {
            let dwarfs = (&magic == b"DWAR")
                .then(|| find_program("dwarfsextract"))
                .flatten()
                .and_then(|tool| {
                    extract_with_dwarfs(&tool, path, runtime.payload_offset, &runtime.update_info)
                });
            Ok(dwarfs
                .or_else(|| {
                    may_run
                        .then(|| extract_with_runtime(path, runtime.update_info.clone()))
                        .flatten()
                })
                .unwrap_or_else(|| limited_bundle(path, runtime.update_info)))
        } else {
            Err(invalid("not an AppImage (no SquashFS image)"))
        };
    }

    let reader = BufReader::new(file);
    let fs = FilesystemReader::from_reader_with_offset(reader, runtime.payload_offset)
        .map_err(|e| invalid(format!("cannot read the embedded image: {e}")))?;

    // The top-level desktop entry is often a symlink into usr/share/applications.
    let (desktop_name, text) = fs
        .files()
        .filter(|n| {
            is_top_level(&n.fullpath)
                && n.fullpath.extension().is_some_and(|e| e == "desktop")
                && matches!(n.inner, InnerNode::File(_) | InnerNode::Symlink(_))
        })
        .find_map(|n| {
            let name = n.fullpath.file_name()?.to_string_lossy().into_owned();
            let text = String::from_utf8(read_path(&fs, &n.fullpath, 0)?).ok()?;
            Some((name, text))
        })
        .ok_or_else(|| invalid("the AppImage contains no desktop entry"))?;
    let desktop = DesktopFile::parse(&text);

    let icon = find_icon(&fs, desktop.get("Icon"));
    Ok(Bundle {
        desktop_name,
        desktop,
        icon,
        update_info: runtime.update_info,
        limited: false,
    })
}

/// Metadata for an AppImage whose image cannot be read: the name comes from
/// the file name and there is no icon.
fn limited_bundle(path: &Path, update_info: Option<String>) -> Bundle {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "AppImage".to_owned());
    let name = stem.replace(['\n', '\r'], " ");
    Bundle {
        desktop_name: format!("{}.desktop", stem.to_lowercase()),
        desktop: DesktopFile::parse(&format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=AppRun %U\nTerminal=false\n"
        )),
        icon: None,
        update_info,
        limited: true,
    }
}

/// Lets the AppImage runtime extract the top-level desktop entry and icon into
/// a temporary directory and reads them from there. `None` when the runtime
/// cannot do it (not executable, no pattern support, timeout, no entry).
fn extract_with_runtime(path: &Path, update_info: Option<String>) -> Option<Bundle> {
    let dir = TempDir::new().ok()?;
    let root = dir.path().join("squashfs-root");
    extract_files(&root, update_info, |pattern| {
        let mut command = Command::new(path);
        command
            .arg("--appimage-extract")
            .arg(pattern)
            .current_dir(dir.path());
        run_bounded(command)
    })
}

/// Lets `dwarfsextract` (the DwarFS tool, at `tool`) extract the top-level
/// desktop entry and icon of the DwarFS image at `offset` in `path`. Nothing
/// from the AppImage is executed. `None` when the tool fails (e.g. a version
/// without `--pattern`).
fn extract_with_dwarfs(
    tool: &Path,
    path: &Path,
    offset: u64,
    update_info: &Option<String>,
) -> Option<Bundle> {
    let dir = TempDir::new().ok()?;
    extract_files(dir.path(), update_info.clone(), |pattern| {
        let mut command = Command::new(tool);
        command
            .arg(format!("--input={}", path.display()))
            .arg(format!("--output={}", dir.path().display()))
            .arg(format!("--image-offset={offset}"))
            .arg(format!("--pattern={pattern}"))
            .current_dir(dir.path());
        run_bounded(command)
    })
}

/// The executable `name` in one of the `PATH` directories.
fn find_program(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Reads the desktop entry and icon that `extract(pattern)` writes to `root`.
fn extract_files(
    root: &Path,
    update_info: Option<String>,
    extract: impl Fn(&str) -> Option<()>,
) -> Option<Bundle> {
    extract("*.desktop")?;
    let (desktop_name, text) = top_level_files(root)
        .into_iter()
        .filter(|(name, _)| name.ends_with(".desktop"))
        .find_map(|(name, file)| Some((name, String::from_utf8(read_local(&file)?).ok()?)))?;
    let desktop = DesktopFile::parse(&text);

    let mut icon = None;
    if extract(".DirIcon").is_some() {
        icon = linked_icon(root, Path::new("/.DirIcon"), &extract);
    }
    if icon.is_none()
        && let Some(name) = desktop.get("Icon").filter(|n| is_plain_name(n))
    {
        if extract(&format!("{name}.*")).is_some() {
            icon = ["svg", "png", "xpm"].iter().find_map(|ext| {
                linked_icon(root, &PathBuf::from(format!("/{name}.{ext}")), &extract)
            });
        }
        if icon.is_none() {
            icon = theme_icon(root, name, &extract);
        }
    }
    Some(Bundle {
        desktop_name,
        desktop,
        icon,
        update_info,
        limited: false,
    })
}

/// Runs an extraction command without input or output, bounded by
/// [`EXTRACT_TIMEOUT`]; `None` unless it succeeds.
fn run_bounded(mut command: Command) -> Option<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + EXTRACT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Regular files directly inside `dir`, sorted by name (symlinks are skipped).
fn top_level_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    out.sort();
    out
}

/// Reads an extracted regular file (not a symlink) of bounded size.
fn read_local(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_EMBEDDED_FILE as u64 {
        return None;
    }
    std::fs::read(path).ok()
}

fn local_icon(path: &Path) -> Option<IconData> {
    let bytes = read_local(path)?;
    let extension = sniff_image(&bytes)?;
    Some(IconData { bytes, extension })
}

/// Reads the extracted icon at `path` (absolute inside the image). When it is
/// a symlink, its target is extracted too and followed inside the image.
fn linked_icon(
    root: &Path,
    path: &Path,
    extract: &impl Fn(&str) -> Option<()>,
) -> Option<IconData> {
    let mut path = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_DEPTH {
        let inside = path.strip_prefix("/").ok()?.to_path_buf();
        let local = root.join(&inside);
        // A linked directory could lead out of the extracted files.
        let parent = local.parent()?.canonicalize().ok()?;
        if !parent.starts_with(root.canonicalize().ok()?) {
            return None;
        }
        let Ok(target) = std::fs::read_link(&local) else {
            return local_icon(&local);
        };
        path = resolve_link(&path, &target)?;
        let pattern = path.strip_prefix("/").ok()?.to_str()?.to_owned();
        if !pattern.split('/').all(is_plain_name) {
            return None;
        }
        extract(&pattern)?;
    }
    None
}

/// Extracts the icon `name` from the image's icon theme, for images without
/// an icon at the top level.
fn theme_icon(root: &Path, name: &str, extract: &impl Fn(&str) -> Option<()>) -> Option<IconData> {
    for pattern in ["usr/share/icons/hicolor/*/apps", "usr/share/pixmaps"] {
        // Tools differ in whether a pattern without a match is an error.
        let _ = extract(&format!("{pattern}/{name}.*"));
    }
    let mut dirs = vec![PathBuf::from("/usr/share/pixmaps")];
    if let Ok(sizes) = std::fs::read_dir(root.join("usr/share/icons/hicolor")) {
        dirs.extend(sizes.flatten().map(|size| {
            Path::new("/usr/share/icons/hicolor")
                .join(size.file_name())
                .join("apps")
        }));
    }
    let mut found: Vec<_> = dirs
        .iter()
        .flat_map(|dir| ["svg", "png", "xpm"].map(|ext| dir.join(format!("{name}.{ext}"))))
        .filter_map(|path| Some((icon_rank(path.to_str()?, name)?, path)))
        .collect();
    found.sort();
    found
        .iter()
        .find_map(|(_, path)| linked_icon(root, path, extract))
}

/// An icon name usable as an extraction pattern and file name.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

/// A uniquely named directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "atlas-appimage-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Reads and parses the ELF runtime at the start of the file. The flag tells
/// whether the header carries the type 2 AppImage magic.
fn read_runtime(file: &mut File, path: &Path) -> Result<(elf::Runtime, bool)> {
    let mut header = [0u8; 64];
    file.read_exact(&mut header)
        .map_err(|_| invalid("file is too small to be an AppImage"))?;
    let end = elf::payload_offset(&header)?;
    if end > MAX_RUNTIME_SIZE {
        return Err(invalid("ELF runtime is unexpectedly large"));
    }
    let mut data = vec![0u8; end as usize];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut data))
        .map_err(|e| AtlasError::io(path, e))?;
    Ok((elf::parse(&data)?, &header[8..11] == b"AI\x02"))
}

fn is_top_level(path: &Path) -> bool {
    let mut normal = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)));
    normal.next().is_some() && normal.next().is_none()
}

fn read_file(fs: &FilesystemReader<'_>, file: &SquashfsFileReader) -> Result<Vec<u8>> {
    if file.file_len() > MAX_EMBEDDED_FILE {
        return Err(invalid("embedded file is too large"));
    }
    let mut out = Vec::with_capacity(file.file_len());
    fs.file(file)
        .reader()
        .read_to_end(&mut out)
        .map_err(|e| invalid(format!("cannot read from the embedded image: {e}")))?;
    Ok(out)
}

/// Looks for `.DirIcon`, then `<Icon>.{svg,png,xpm}` at the top level, then
/// for the icon in the image's icon theme.
fn find_icon(fs: &FilesystemReader<'_>, icon_key: Option<&str>) -> Option<IconData> {
    let mut candidates = vec![PathBuf::from("/.DirIcon")];
    if let Some(name) = icon_key.filter(|n| !n.contains('/')) {
        for ext in ["svg", "png", "xpm"] {
            candidates.push(PathBuf::from(format!("/{name}.{ext}")));
        }
        let mut themed: Vec<_> = fs
            .files()
            .filter_map(|n| {
                let path = plain_path(&n.fullpath)?;
                Some((icon_rank(&path, name)?, n.fullpath.clone()))
            })
            .collect();
        themed.sort();
        candidates.extend(themed.into_iter().map(|(_, path)| path));
    }
    candidates.iter().find_map(|path| {
        let bytes = read_path(fs, path, 0)?;
        let extension = sniff_image(&bytes)?;
        Some(IconData { bytes, extension })
    })
}

/// Reads a regular file by absolute path inside the image, following symlinks.
fn read_path(fs: &FilesystemReader<'_>, path: &Path, depth: usize) -> Option<Vec<u8>> {
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    let node = fs.files().find(|n| n.fullpath == path)?;
    match &node.inner {
        InnerNode::File(file) => read_file(fs, file).ok(),
        InnerNode::Symlink(link) => {
            let target = resolve_link(path, &link.link)?;
            read_path(fs, &target, depth + 1)
        }
        _ => None,
    }
}

/// Resolves a symlink target against the link's directory, staying inside the image.
pub(crate) fn resolve_link(link: &Path, target: &Path) -> Option<PathBuf> {
    let base = if target.is_absolute() {
        PathBuf::from("/")
    } else {
        link.parent()?.to_path_buf()
    };
    let mut parts: Vec<std::ffi::OsString> = base
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_owned()),
            _ => None,
        })
        .collect();
    for component in target.components() {
        match component {
            Component::Normal(p) => parts.push(p.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            _ => {}
        }
    }
    let mut out = PathBuf::from("/");
    out.extend(parts);
    Some(out)
}

/// Detects the image type from its content.
pub(crate) fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"/* XPM */") {
        Some("xpm")
    } else {
        is_svg(&String::from_utf8_lossy(bytes)).then_some("svg")
    }
}

/// Whether the first element is `<svg`, after an XML declaration, comments
/// (often a long license) and a document type.
fn is_svg(text: &str) -> bool {
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        let end = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<?") {
            "?>"
        } else if rest.starts_with("<!") {
            // A document type may declare entities between brackets.
            match (rest.find('['), rest.find('>')) {
                (Some(open), Some(close)) if open < close => "]>",
                _ => ">",
            }
        } else {
            return rest.starts_with("<svg");
        };
        match rest.split_once(end) {
            Some((_, after)) => rest = after.trim_start(),
            None => return false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::appimage::elf::tests::fake_runtime;

    /// Builds an AppImage-like file (fake runtime + real SquashFS via `mksquashfs`).
    /// Returns `None` when `mksquashfs` is not installed.
    pub(crate) fn build(
        dir: &Path,
        name: &str,
        update_info: Option<&str>,
        version: &str,
    ) -> Option<PathBuf> {
        let root = dir.join(format!("{name}-root"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("usr/share/icons")).unwrap();
        std::fs::create_dir_all(root.join("usr/share/applications")).unwrap();
        std::os::unix::fs::symlink(
            "usr/share/applications/org.example.Cool.desktop",
            root.join("org.example.Cool.desktop"),
        )
        .unwrap();
        std::fs::write(
            root.join("usr/share/applications/org.example.Cool.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Cool App\nComment=Does cool things\n\
                 Exec=cool %U\nTryExec=cool\nIcon=cool\nCategories=Utility;\n\
                 X-AppImage-Version={version}\n\n[Desktop Action New]\nName=New\nExec=cool --new\n"
            ),
        )
        .unwrap();
        std::fs::write(root.join("usr/share/icons/cool.svg"), "<svg xmlns='x'/>").unwrap();
        std::os::unix::fs::symlink("usr/share/icons/cool.svg", root.join(".DirIcon")).unwrap();
        let image = dir.join(format!("{name}.squashfs"));
        let _ = std::fs::remove_file(&image);
        let status = std::process::Command::new("mksquashfs")
            .arg(&root)
            .arg(&image)
            .args(["-quiet", "-no-progress", "-comp", "gzip", "-all-root"])
            .stdout(std::process::Stdio::null())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        let mut bytes = fake_runtime(update_info);
        bytes.extend(std::fs::read(&image).unwrap());
        let out = dir.join(format!("{name}.AppImage"));
        std::fs::write(&out, bytes).unwrap();
        Some(out)
    }

    #[test]
    fn inspects_desktop_icon_and_update_info() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = build(dir.path(), "Cool", Some("zsync|https://x/y.zsync"), "1.2") else {
            eprintln!("mksquashfs missing; skipping");
            return;
        };
        let bundle = inspect(&path).unwrap();
        assert_eq!(bundle.id(), "org.example.Cool");
        assert_eq!(bundle.desktop.get("Name"), Some("Cool App"));
        assert_eq!(bundle.desktop.get("X-AppImage-Version"), Some("1.2"));
        let icon = bundle.icon.unwrap();
        assert_eq!(icon.extension, "svg");
        assert_eq!(
            bundle.update_info.as_deref(),
            Some("zsync|https://x/y.zsync")
        );
    }

    #[test]
    fn icon_only_in_the_theme_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        for (size, mark) in [("48x48", "small"), ("256x256", "large")] {
            let apps = root.join(format!("usr/share/icons/hicolor/{size}/apps"));
            std::fs::create_dir_all(&apps).unwrap();
            let png = [b"\x89PNG\r\n\x1a\n", mark.as_bytes()].concat();
            std::fs::write(apps.join("cool.png"), png).unwrap();
        }
        std::fs::write(
            root.join("cool.desktop"),
            "[Desktop Entry]\nName=Cool\nIcon=cool\n",
        )
        .unwrap();
        let image = dir.path().join("image");
        let built = std::process::Command::new("mksquashfs")
            .args([&root, &image])
            .args(["-quiet", "-no-progress", "-comp", "gzip"])
            .stdout(Stdio::null())
            .status();
        if !built.is_ok_and(|s| s.success()) {
            eprintln!("mksquashfs missing; skipping");
            return;
        }
        let mut bytes = fake_runtime(None);
        bytes.extend(std::fs::read(&image).unwrap());
        let path = dir.path().join("Cool.AppImage");
        std::fs::write(&path, bytes).unwrap();
        assert!(
            inspect(&path)
                .unwrap()
                .icon
                .unwrap()
                .bytes
                .ends_with(b"large")
        );
    }

    #[test]
    fn falls_back_for_unknown_images() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = fake_runtime(Some("zsync|https://x/y.zsync"));
        bytes[8..11].copy_from_slice(b"AI\x02");
        bytes.extend_from_slice(b"DWARFS\x02\x05 payload");
        let path = dir.path().join("GOverlay.AppImage");
        std::fs::write(&path, &bytes).unwrap();
        let bundle = inspect(&path).unwrap();
        assert!(bundle.limited);
        assert_eq!(bundle.id(), "goverlay");
        assert_eq!(bundle.desktop.get("Name"), Some("GOverlay"));
        assert_eq!(bundle.icon, None);
        assert_eq!(
            bundle.update_info.as_deref(),
            Some("zsync|https://x/y.zsync")
        );

        // Without the AppImage magic an unknown payload is rejected.
        bytes[8..11].copy_from_slice(b"\0\0\0");
        std::fs::write(&path, &bytes).unwrap();
        assert!(inspect(&path).is_err());
    }

    /// Executable AppImages of an unknown image format run only once trusted.
    #[test]
    fn inspecting_runs_nothing_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (source, path) = (dir.path().join("a.c"), dir.path().join("Cool.AppImage"));
        let marker = dir.path().join("ran");
        std::fs::write(
            &source,
            format!(
                "#include <stdio.h>\nint main(void) {{ fopen(\"{}\", \"w\"); return 1; }}\n",
                marker.display()
            ),
        )
        .unwrap();
        let built = Command::new("cc").arg("-o").args([&path, &source]).status();
        if !built.is_ok_and(|s| s.success()) {
            eprintln!("cc missing; skipping");
            return;
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8..11].copy_from_slice(b"AI\x02");
        let end = elf::payload_offset(&bytes).unwrap() as usize;
        bytes.truncate(end);
        bytes.extend_from_slice(b"XXXX payload");
        // Written in place: the file stays executable.
        std::fs::write(&path, bytes).unwrap();

        assert!(inspect(&path).unwrap().limited);
        assert!(!marker.exists(), "inspecting ran the file");
        assert!(inspect_trusted(&path).unwrap().limited);
        assert!(marker.exists(), "the runtime is asked once trusted");
    }

    #[test]
    fn reads_dwarfs_images_with_dwarfsextract() {
        let dir = tempfile::tempdir().unwrap();
        // Stands in for dwarfsextract: writes what each pattern asks for and
        // records its arguments.
        let tool = dir.path().join("dwarfsextract");
        let log = dir.path().join("args.log");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nout=''; pat=''\n\
                 for a; do case \"$a\" in --output=*) out=${{a#--output=}};; \
                 --pattern=*) pat=${{a#--pattern=}};; esac; done\n\
                 case \"$pat\" in\n\
                 '*.desktop') printf '[Desktop Entry]\\nName=Cool Dwarf\\nIcon=cool\\n' > \"$out/cool.desktop\";;\n\
                 '.DirIcon') exit 1;;\n\
                 'cool.*') printf '\\211PNG\\r\\n\\032\\nrest' > \"$out/cool.png\";;\n\
                 esac\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let image = dir.path().join("Cool.AppImage");
        std::fs::write(&image, b"not executed").unwrap();

        let bundle = extract_with_dwarfs(&tool, &image, 4096, &Some("zsync|u".into())).unwrap();
        assert!(!bundle.limited);
        assert_eq!(bundle.id(), "cool");
        assert_eq!(bundle.desktop.get("Name"), Some("Cool Dwarf"));
        assert_eq!(bundle.icon.unwrap().extension, "png");
        assert_eq!(bundle.update_info.as_deref(), Some("zsync|u"));
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains(&format!("--input={}", image.display())));
        assert!(args.contains("--image-offset=4096"));
        assert_eq!(args.lines().count(), 3, "{args}");

        // A tool that fails leaves the other ways to the caller.
        std::fs::write(&tool, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(extract_with_dwarfs(&tool, &image, 4096, &None).is_none());
    }

    #[test]
    fn svg_is_recognised_after_a_long_prolog() {
        let license = "x".repeat(4000);
        let svg = format!(
            "\u{feff}<?xml version='1.0'?>\n<!-- {license} -->\n\
             <!DOCTYPE svg [ <!ENTITY a 'b'> ]>\n<svg/>"
        );
        assert_eq!(sniff_image(svg.as_bytes()), Some("svg"));
        assert_eq!(sniff_image(b"<!DOCTYPE html><html><svg/></html>"), None);
        assert_eq!(sniff_image(b"<!-- never closed <svg/>"), None);
    }

    /// Stands in for an extraction tool: "extracts" by making every file in
    /// `image` that `pattern` names appear below `root`.
    fn fake_extract(image: &Path, root: &Path, pattern: &str) -> Option<()> {
        std::process::Command::new("sh")
            .arg("-c")
            .arg("cd \"$1\" && cp -P --parents $3 \"$2\" 2>/dev/null")
            .args(["sh".as_ref(), image.as_os_str(), root.as_os_str()])
            .arg(pattern)
            .status()
            .ok()?
            .success()
            .then_some(())
    }

    #[test]
    fn extracted_icons_follow_links_and_use_the_theme() {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        let apps = image.join("usr/share/icons/hicolor/128x128/apps");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            image.join("cool.desktop"),
            "[Desktop Entry]\nName=Cool\nIcon=cool\n",
        )
        .unwrap();
        std::fs::write(apps.join("cool.png"), PNG).unwrap();
        let read = |name: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            extract_files(&root, None, |p| fake_extract(&image, &root, p))
                .unwrap()
                .icon
        };
        assert_eq!(read("theme").unwrap().extension, "png");

        let link = image.join(".DirIcon");
        std::fs::remove_file(image.join("cool.desktop")).unwrap();
        std::fs::write(image.join("cool.desktop"), "[Desktop Entry]\nName=Cool\n").unwrap();
        std::os::unix::fs::symlink("usr/share/icons/hicolor/128x128/apps/cool.png", &link).unwrap();
        assert_eq!(read("link").unwrap().bytes, PNG);

        // Links never lead out of the image.
        std::fs::remove_file(&link).unwrap();
        std::fs::write(dir.path().join("secret.png"), PNG).unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret.png"), &link).unwrap();
        assert_eq!(read("outside"), None);
    }

    #[test]
    fn reads_only_regular_extracted_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.desktop"), "[Desktop Entry]\n").unwrap();
        std::fs::write(dir.path().join(".DirIcon"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.path().join("a.desktop")).unwrap();
        let names: Vec<String> = top_level_files(dir.path())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, [".DirIcon", "b.desktop"]);
        assert_eq!(read_local(&dir.path().join("a.desktop")), None);
        assert_eq!(
            local_icon(&dir.path().join(".DirIcon")).unwrap().extension,
            "png"
        );
    }

    #[test]
    fn plain_icon_names() {
        assert!(is_plain_name("io.github.benjamimgois.goverlay"));
        assert!(!is_plain_name("*"));
        assert!(!is_plain_name("../x"));
        assert!(!is_plain_name(".hidden"));
        assert!(!is_plain_name(""));
    }

    #[test]
    fn rejects_non_appimages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.AppImage");
        std::fs::write(
            &path,
            b"<html>not an appimage</html> padding padding padding padding",
        )
        .unwrap();
        assert!(inspect(&path).is_err());
    }

    /// Inspects real AppImages without changing them. Run with
    /// `ATLAS_APPIMAGES=<dir> cargo test -p atlas-core -- --ignored --nocapture live_inspect`.
    #[test]
    #[ignore = "needs real AppImage files"]
    fn live_inspect() {
        let Ok(dir) = std::env::var("ATLAS_APPIMAGES") else {
            eprintln!("set ATLAS_APPIMAGES");
            return;
        };
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let start = std::time::Instant::now();
            match inspect(&path) {
                Ok(b) => println!(
                    "{}: id={} name={:?} version={:?} icon={:?} update={:?} ({:?})",
                    path.display(),
                    b.id(),
                    b.desktop.get("Name"),
                    b.desktop.get("X-AppImage-Version"),
                    b.icon.as_ref().map(|i| (i.extension, i.bytes.len())),
                    b.update_info,
                    start.elapsed()
                ),
                Err(e) => println!("{}: ERROR {e}", path.display()),
            }
        }
    }

    #[test]
    fn resolves_links_inside_image() {
        let link = Path::new("/.DirIcon");
        assert_eq!(
            resolve_link(link, Path::new("usr/share/icons/a.png")),
            Some(PathBuf::from("/usr/share/icons/a.png"))
        );
        assert_eq!(
            resolve_link(Path::new("/a/b"), Path::new("../c")),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(resolve_link(link, Path::new("../../etc/passwd")), None);
    }
}
