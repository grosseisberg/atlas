//! App icons: themed names, local files and remote URLs loaded in the background.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use atlas_core::icons::{ICON_MAX_AGE, ICON_MAX_TOTAL, IconCache};
use atlas_core::model::Icon;
use relm4::gtk::{self, gdk, gdk_pixbuf, gio, glib, prelude::*};

use crate::textures::Textures;

/// Shown while loading and when an app has no usable icon.
pub const FALLBACK_ICON: &str = "application-x-executable";
/// Decoded icons kept in memory (least recently used dropped first) up to
/// this many bytes: about 800 search results.
const MEMORY_BUDGET: usize = 32 * 1024 * 1024;
/// Wait before old icons are deleted from the disk cache.
const PRUNE_DELAY: std::time::Duration = std::time::Duration::from_secs(10);
/// Icon size in the dialogs that confirm adding a file.
pub const PREVIEW_ICON_SIZE: i32 = 96;

/// Icon an image currently waits for; recycled or reused images must not get
/// a stale icon when an older load finishes late.
pub type Pending = Rc<RefCell<Option<String>>>;

/// Decoded icons by size and source, shared by all images.
struct IconStore {
    cache: Option<Arc<IconCache>>,
    textures: Textures<String>,
    /// Icons that could not be loaded; not tried again.
    failed: HashSet<String>,
}

thread_local! {
    static ICONS: RefCell<IconStore> = RefCell::new(IconStore {
        cache: match IconCache::new() {
            Ok(cache) => {
                let cache = Arc::new(cache);
                let pruned = Arc::clone(&cache);
                // Later: the icons shown first are marked as used by then.
                glib::timeout_add_local_once(PRUNE_DELAY, move || {
                    relm4::spawn_blocking(move || pruned.prune(ICON_MAX_AGE, ICON_MAX_TOTAL));
                });
                Some(cache)
            }
            Err(e) => {
                eprintln!("atlas: remote icons disabled: {e}");
                None
            }
        },
        textures: Textures::new(MEMORY_BUDGET),
        failed: HashSet::new(),
    });
}

enum Source {
    Local(PathBuf),
    Remote(String),
}

/// Shows `icon` in `image` at `size` logical pixels. Files are decoded at twice
/// that size for HiDPI screens.
pub fn show(image: &gtk::Image, pending: &Pending, icon: Option<&Icon>, size: i32) {
    pending.replace(None);
    image.set_pixel_size(size);
    let decode_size = size * 2;
    let (source_key, source) = match icon {
        Some(Icon::Themed(name)) => {
            let theme = gtk::IconTheme::for_display(&image.display());
            let name = if theme.has_icon(name) {
                name.as_str()
            } else {
                FALLBACK_ICON
            };
            image.set_icon_name(Some(name));
            return;
        }
        Some(Icon::Local(path)) => (path.display().to_string(), Source::Local(path.clone())),
        Some(Icon::Remote(url)) => (url.clone(), Source::Remote(url.clone())),
        None => {
            image.set_icon_name(Some(FALLBACK_ICON));
            return;
        }
    };
    let key = format!("{decode_size}:{source_key}");

    let (known, failed, cache) = ICONS.with_borrow_mut(|s| {
        let known = s.textures.get(&key);
        (known, s.failed.contains(&key), s.cache.clone())
    });
    if let Some(texture) = known {
        image.set_paintable(Some(&texture));
        return;
    }
    image.set_icon_name(Some(FALLBACK_ICON));
    if failed {
        return;
    }

    pending.replace(Some(key.clone()));
    let image = image.downgrade();
    let pending = Rc::clone(pending);
    glib::spawn_future_local(async move {
        let texture = relm4::spawn(load(source, cache, decode_size))
            .await
            .ok()
            .flatten();
        ICONS.with_borrow_mut(|s| match &texture {
            Some(texture) => s.textures.put(key.clone(), texture.clone()),
            None => {
                s.failed.insert(key.clone());
            }
        });
        let still_wanted = pending.borrow().as_deref() == Some(key.as_str());
        if let (true, Some(image), Some(texture)) = (still_wanted, image.upgrade(), texture) {
            image.set_paintable(Some(&texture));
        }
    });
}

/// Fetches (if remote) and decodes an icon off the main thread.
async fn load(source: Source, cache: Option<Arc<IconCache>>, size: i32) -> Option<gdk::Texture> {
    let remote = matches!(source, Source::Remote(_));
    let path = match source {
        Source::Local(path) => path,
        Source::Remote(url) => match cache?.fetch(&url).await {
            Ok(path) => path,
            Err(e) => {
                eprintln!("atlas: {e}");
                return None;
            }
        },
    };
    relm4::spawn_blocking(move || {
        if remote {
            decode_cached(&path, size, size, true)
        } else {
            decode(&path, size, size)
        }
    })
    .await
    .ok()
    .flatten()
}

/// Decodes an image file scaled to fit `width` × `height`, keeping its
/// aspect ratio. Blocking.
pub fn decode(path: &Path, width: i32, height: i32) -> Option<gdk::Texture> {
    let pixbuf = gdk_pixbuf::Pixbuf::from_file_at_scale(path, width, height, true).ok()?;
    texture(&pixbuf)
}

/// Decodes an image held in memory scaled to fit a square of `size` pixels,
/// so small vector images stay sharp. Blocking.
pub fn decode_bytes(bytes: &[u8], size: i32) -> Option<gdk::Texture> {
    let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from(bytes));
    let pixbuf =
        gdk_pixbuf::Pixbuf::from_stream_at_scale(&stream, size, size, true, gio::Cancellable::NONE)
            .ok()?;
    texture(&pixbuf)
}

/// Like [`decode`], for a file in an image cache; `grow` allows scaling a
/// small image up. A source much larger than the result (a 1024 px icon, a
/// 4K screenshot) is scaled once and the copy kept beside it, so later loads
/// read a small file. Blocking.
pub fn decode_cached(path: &Path, width: i32, height: i32, grow: bool) -> Option<gdk::Texture> {
    // Vector images render sharp at any size; only bitmaps get a copy.
    if path.extension().is_some_and(|e| e == "svg") {
        return decode(path, width, height);
    }
    let scaled = scaled_path(path, width, height);
    if let Ok(pixbuf) = gdk_pixbuf::Pixbuf::from_file(&scaled) {
        return texture(&pixbuf);
    }
    let full = gdk_pixbuf::Pixbuf::from_file(path).ok()?;
    let source = (full.width(), full.height());
    let size = fit(source, (width, height), grow);
    if size == source {
        return texture(&full);
    }
    let pixbuf = full.scale_simple(size.0, size.1, gdk_pixbuf::InterpType::Bilinear)?;
    let result = texture(&pixbuf);
    if worth_scaling(source, size) {
        // Encoding must not delay the image: hand the pixels to another thread.
        let (bytes, alpha) = (pixbuf.read_pixel_bytes(), pixbuf.has_alpha());
        let stride = pixbuf.rowstride();
        relm4::spawn_blocking(move || {
            let pixbuf = gdk_pixbuf::Pixbuf::from_bytes(
                &bytes,
                gdk_pixbuf::Colorspace::Rgb,
                alpha,
                8,
                size.0,
                size.1,
                stride,
            );
            save_scaled(&pixbuf, &scaled);
        });
    }
    result
}

/// Size of `source` scaled to fit `bounds`, keeping its aspect ratio; it
/// only grows when `grow` is set.
fn fit(source: (i32, i32), bounds: (i32, i32), grow: bool) -> (i32, i32) {
    let (w, h) = (f64::from(source.0.max(1)), f64::from(source.1.max(1)));
    let scale = (f64::from(bounds.0) / w).min(f64::from(bounds.1) / h);
    if scale >= 1.0 && !grow {
        return source;
    }
    // Rounded and at least 1, so the casts cannot overflow.
    let side = |v: f64| (v * scale).round().max(1.0) as i32;
    (side(w), side(h))
}

/// Where the scaled copy of `path` for a `width` × `height` box is kept.
/// The cache prunes it like any other file.
fn scaled_path(path: &Path, width: i32, height: i32) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{width}x{height}.scaled"));
    path.with_file_name(name)
}

/// A scaled copy pays off when the source has at least twice the pixels.
fn worth_scaling(source: (i32, i32), scaled: (i32, i32)) -> bool {
    let area = |(w, h): (i32, i32)| i64::from(w) * i64::from(h);
    area(source) >= 2 * area(scaled)
}

/// Writes a scaled copy: JPEG when it is opaque (screenshots), PNG otherwise.
/// Written to a temporary file and renamed, so readers never see half a file.
fn save_scaled(pixbuf: &gdk_pixbuf::Pixbuf, path: &Path) {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".part{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let saved = if is_opaque(pixbuf) {
        // The JPEG encoder takes no alpha channel.
        without_alpha(pixbuf).and_then(|rgb| {
            rgb.savev(&tmp, "jpeg", &[("quality", "92")])
                .map_err(|e| e.to_string())
        })
    } else {
        pixbuf
            .savev(&tmp, "png", &[("compression", "3")])
            .map_err(|e| e.to_string())
    };
    if let Err(e) = saved.and_then(|()| std::fs::rename(&tmp, path).map_err(|e| e.to_string())) {
        eprintln!("atlas: saving {}: {e}", path.display());
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Copy of `pixbuf` without its alpha channel.
fn without_alpha(pixbuf: &gdk_pixbuf::Pixbuf) -> Result<gdk_pixbuf::Pixbuf, String> {
    if !pixbuf.has_alpha() {
        return Ok(pixbuf.clone());
    }
    let invalid = || "invalid image size".to_owned();
    let width = usize::try_from(pixbuf.width()).map_err(|_| invalid())?;
    let stride = usize::try_from(pixbuf.rowstride()).map_err(|_| invalid())?;
    let channels = usize::try_from(pixbuf.n_channels()).map_err(|_| invalid())?;
    let bytes = pixbuf.read_pixel_bytes();
    let rgb: Vec<u8> = bytes
        .chunks(stride)
        .flat_map(|row| {
            row.chunks_exact(channels)
                .take(width)
                .flat_map(|px| px.iter().take(3).copied())
        })
        .collect();
    let rgb_stride = i32::try_from(width * 3).map_err(|_| invalid())?;
    Ok(gdk_pixbuf::Pixbuf::from_bytes(
        &glib::Bytes::from_owned(rgb),
        gdk_pixbuf::Colorspace::Rgb,
        false,
        8,
        pixbuf.width(),
        pixbuf.height(),
        rgb_stride,
    ))
}

/// Whether every pixel is fully opaque.
fn is_opaque(pixbuf: &gdk_pixbuf::Pixbuf) -> bool {
    if !pixbuf.has_alpha() {
        return true;
    }
    let (Ok(width), Ok(stride)) = (
        usize::try_from(pixbuf.width()),
        usize::try_from(pixbuf.rowstride()),
    ) else {
        return false;
    };
    let channels = usize::try_from(pixbuf.n_channels()).unwrap_or(4);
    let bytes = pixbuf.read_pixel_bytes();
    bytes.chunks(stride).all(|row| {
        row.iter()
            .take(width * channels)
            .skip(channels - 1)
            .step_by(channels)
            .all(|&alpha| alpha == u8::MAX)
    })
}

fn texture(pixbuf: &gdk_pixbuf::Pixbuf) -> Option<gdk::Texture> {
    let format = if pixbuf.has_alpha() {
        gdk::MemoryFormat::R8g8b8a8
    } else {
        gdk::MemoryFormat::R8g8b8
    };
    let stride = usize::try_from(pixbuf.rowstride()).ok()?;
    let texture = gdk::MemoryTexture::new(
        pixbuf.width(),
        pixbuf.height(),
        format,
        &pixbuf.read_pixel_bytes(),
        stride,
    );
    Some(texture.upcast())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixbuf(alpha: u8) -> gdk_pixbuf::Pixbuf {
        let pixbuf =
            gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 64, 48).expect("pixbuf");
        pixbuf.fill(0x3366_9900 | u32::from(alpha));
        pixbuf
    }

    #[test]
    fn small_vector_images_are_decoded_large() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'>\
            <rect width='16' height='16' fill='red'/></svg>";
        let texture = decode_bytes(svg, 192).unwrap();
        assert_eq!((texture.width(), texture.height()), (192, 192));
        assert!(decode_bytes(b"not an image", 192).is_none());
    }

    #[test]
    fn only_much_larger_sources_get_a_scaled_copy() {
        assert!(worth_scaling((1024, 1024), (128, 128)));
        assert!(worth_scaling((2356, 1626), (1043, 720)));
        assert!(!worth_scaling((160, 160), (128, 128)));
        assert!(!worth_scaling((128, 128), (128, 128)));
    }

    #[test]
    fn fitting_keeps_the_aspect_ratio() {
        assert_eq!(fit((2356, 1626), (1344, 720), false), (1043, 720));
        assert_eq!(fit((1024, 1024), (96, 96), true), (96, 96));
        assert_eq!(fit((32, 16), (96, 96), true), (96, 48));
        assert_eq!(fit((640, 400), (1344, 720), false), (640, 400));
    }

    #[test]
    fn scaled_copy_sits_beside_the_source() {
        let path = scaled_path(Path::new("/c/0123.png"), 128, 128);
        assert_eq!(path, Path::new("/c/0123.png.128x128.scaled"));
    }

    #[test]
    fn opacity_is_detected_from_the_alpha_channel() {
        assert!(is_opaque(&pixbuf(u8::MAX)));
        assert!(!is_opaque(&pixbuf(0x80)));
    }

    #[test]
    fn scaled_copy_is_written_and_read_back() {
        let dir = std::env::temp_dir().join(format!("atlas-scaled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let source = dir.join("source.png");
        let big = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 512, 512)
            .expect("pixbuf");
        big.fill(0x1122_33ff);
        big.savev(&source, "png", &[]).expect("save source");

        let scaled = scaled_path(&source, 128, 128);
        let first = decode_cached(&source, 128, 128, false).expect("decode");
        assert_eq!((first.width(), first.height()), (128, 128));
        // The copy is written in the background.
        for _ in 0..200 {
            if scaled.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let copy = gdk_pixbuf::Pixbuf::from_file(&scaled).expect("read copy");
        assert_eq!((copy.width(), copy.height()), (128, 128));
        // Opaque images become JPEG.
        let bytes = std::fs::read(&scaled).expect("bytes");
        assert_eq!(&bytes[..2], &[0xff, 0xd8]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
