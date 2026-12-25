//! Screenshots: the carousel on the detail page and the shared strip it and
//! the full-size viewer ([`crate::viewer`]) are built from.
//!
//! Screenshots are downloaded only when their page is shown or next in line,
//! so opening an app costs one or two images, not all of them.

use atlas_core::i18n::gettext;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use atlas_core::icons::{IconCache, SCREENSHOT_MAX_AGE};
use atlas_core::model::Screenshot;
use relm4::adw::{self, prelude::*};
use relm4::gtk::{self, gdk, glib};

use crate::present::{Load, ScreenshotLoad, ScreenshotStep};
use crate::textures::Textures;

/// Height of the detail page carousel in logical pixels.
const HEIGHT: i32 = 360;
/// Largest decoded size on the detail page: twice the shown size, for HiDPI screens.
const THUMB_SIZE: (i32, i32) = (1344, HEIGHT * 2);

thread_local! {
    static CACHE: Option<Arc<IconCache>> = match IconCache::screenshots() {
        Ok(cache) => {
            let cache = Arc::new(cache);
            let pruned = Arc::clone(&cache);
            relm4::spawn_blocking(move || pruned.prune(SCREENSHOT_MAX_AGE, u64::MAX));
            Some(cache)
        }
        Err(e) => {
            eprintln!("atlas: screenshots disabled: {e}");
            None
        }
    };
}

/// Runs once a page has loaded what it needs (e.g. preloads its neighbours).
type Then = Box<dyn FnOnce()>;

/// One screenshot page.
struct Page {
    screenshot: Screenshot,
    /// Largest decoded size in pixels.
    max: (i32, i32),
    stack: gtk::Stack,
    picture: gtk::Picture,
    state: Cell<ScreenshotLoad>,
    then: RefCell<Option<Then>>,
    /// Cleared when the page leaves its strip: pending loads stop there.
    alive: Cell<bool>,
}

impl Page {
    fn new(screenshot: &Screenshot, max: (i32, i32), full: bool) -> Rc<Self> {
        let stack = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        stack.add_named(&spinner, Some("loading"));
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .alternative_text(
                screenshot
                    .caption
                    .as_deref()
                    .unwrap_or(gettext("Screenshot")),
            )
            .build();
        stack.add_named(&picture, Some("image"));
        let missing = gtk::Image::builder()
            .icon_name("image-missing-symbolic")
            .pixel_size(48)
            .tooltip_text(gettext("Screenshot could not be loaded"))
            .css_classes(["dim-label"])
            .build();
        stack.add_named(&missing, Some("missing"));
        stack.set_visible_child_name("loading");
        Rc::new(Self {
            screenshot: screenshot.clone(),
            max,
            stack,
            picture,
            state: Cell::new(ScreenshotLoad {
                has_original: full && screenshot.source.is_some(),
                ..ScreenshotLoad::default()
            }),
            then: RefCell::default(),
            alive: Cell::new(true),
        })
    }

    /// Asks for the page's image (and its original, if `original`); `then`
    /// runs when that is done, replacing an earlier hook.
    fn request(self: &Rc<Self>, original: bool, then: Option<Then>) {
        if original {
            let mut state = self.state.get();
            state.want_original = true;
            self.state.set(state);
        }
        self.then.replace(then);
        self.advance();
    }

    /// Stops pending work; hooks may hold other pages.
    fn retire(&self) {
        self.alive.set(false);
        self.then.take();
    }

    /// Starts the next load the page needs, or runs its hook when done.
    fn advance(self: &Rc<Self>) {
        if !self.alive.get() {
            return;
        }
        let mut state = self.state.get();
        let (url, original) = match state.next() {
            ScreenshotStep::Busy => return,
            ScreenshotStep::Ready => {
                if let Some(then) = self.then.take() {
                    then();
                }
                return;
            }
            ScreenshotStep::Small => {
                state.small = Load::Loading;
                (self.screenshot.url.clone(), false)
            }
            ScreenshotStep::Original => {
                state.original = Load::Loading;
                (self.screenshot.full_url().to_owned(), true)
            }
        };
        self.state.set(state);
        let page = Rc::clone(self);
        fetch_texture(url, self.max, move |texture| {
            let mut state = page.state.get();
            if original {
                state.original = Load::Done;
            } else {
                state.small = Load::Done;
            }
            if let Some(texture) = texture {
                page.picture.set_paintable(Some(&texture));
                page.stack.set_visible_child_name("image");
                state.shown = true;
            }
            page.state.set(state);
            if state.failed() {
                page.stack.set_visible_child_name("missing");
            }
            page.advance();
        });
    }
}

/// Decoded screenshots kept in memory (least recently used dropped first) up to this
/// many bytes, so going back to an app shows its images at once.
const MEMORY_BUDGET: usize = 96 * 1024 * 1024;

/// An image URL and the size it was decoded to fit.
type Key = (String, (i32, i32));
type Waiter = Box<dyn FnOnce(Option<gdk::Texture>)>;

thread_local! {
    static TEXTURES: RefCell<Textures<Key>> = RefCell::new(Textures::new(MEMORY_BUDGET));
    /// Loads in progress and who waits for them.
    static LOADING: RefCell<HashMap<Key, Vec<Waiter>>> = RefCell::default();
}

/// Calls `done` with the screenshot at `url` decoded to fit `max`: at once
/// when it is in memory, otherwise when it has loaded. Requests for an image
/// already loading share that load.
fn fetch_texture(url: String, max: (i32, i32), done: impl FnOnce(Option<gdk::Texture>) + 'static) {
    let key = (url, max);
    if let Some(texture) = TEXTURES.with_borrow_mut(|t| t.get(&key)) {
        done(Some(texture));
        return;
    }
    let first = LOADING.with_borrow_mut(|loading| match loading.entry(key.clone()) {
        Entry::Occupied(mut waiting) => {
            waiting.get_mut().push(Box::new(done));
            false
        }
        Entry::Vacant(slot) => {
            slot.insert(vec![Box::new(done)]);
            true
        }
    });
    if !first {
        return;
    }
    let cache = CACHE.with(Clone::clone);
    glib::spawn_future_local(async move {
        let texture = match cache {
            Some(cache) => relm4::spawn(load(cache, key.0.clone(), key.1))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if let Some(texture) = &texture {
            TEXTURES.with_borrow_mut(|t| t.put(key.clone(), texture.clone()));
        }
        let waiters = LOADING
            .with_borrow_mut(|loading| loading.remove(&key))
            .unwrap_or_default();
        for waiter in waiters {
            waiter(texture.clone());
        }
    });
}

/// How long the pointer rests on a result before its first screenshot
/// loads; passing over results on the way elsewhere loads nothing.
const PREFETCH_DELAY: Duration = Duration::from_millis(150);

/// Loads `screenshot` (the first image the detail page will show) once the
/// pointer has rested on `widget` for [`PREFETCH_DELAY`], so the page usually
/// opens with it ready. `screenshot` may change as list rows are recycled.
pub fn prefetch_on_hover(
    widget: &impl IsA<gtk::Widget>,
    screenshot: &Rc<RefCell<Option<Screenshot>>>,
) {
    let timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let motion = gtk::EventControllerMotion::new();
    {
        let (timer, screenshot) = (Rc::clone(&timer), Rc::clone(screenshot));
        motion.connect_enter(move |_, _, _| {
            let screenshot = Rc::clone(&screenshot);
            let fired = Rc::clone(&timer);
            let id = glib::timeout_add_local_once(PREFETCH_DELAY, move || {
                fired.replace(None);
                if let Some(screenshot) = screenshot.borrow().as_ref() {
                    fetch_texture(screenshot.url.clone(), THUMB_SIZE, |_| {});
                }
            });
            if let Some(old) = timer.replace(Some(id)) {
                old.remove();
            }
        });
    }
    motion.connect_leave(move |_| {
        if let Some(id) = timer.take() {
            id.remove();
        }
    });
    widget.add_controller(motion);
}

/// Downloads (or takes from the disk cache) and decodes a screenshot.
async fn load(cache: Arc<IconCache>, url: String, max: (i32, i32)) -> Option<gdk::Texture> {
    let path = match cache.fetch(&url).await {
        Ok(path) => path,
        Err(e) => {
            eprintln!("atlas: {e}");
            return None;
        }
    };
    relm4::spawn_blocking(move || crate::icon::decode_cached(&path, max.0, max.1, false))
        .await
        .ok()
        .flatten()
}

/// A carousel of screenshots with previous/next buttons, page dots and the
/// caption of the current page.
pub struct Strip {
    /// Carousel with the navigation buttons on top.
    pub overlay: gtk::Overlay,
    pub dots: adw::CarouselIndicatorDots,
    pub caption: gtk::Label,
    carousel: adw::Carousel,
    previous: gtk::Button,
    next: gtk::Button,
    pages: Rc<RefCell<Vec<Rc<Page>>>>,
    max: (i32, i32),
    full: bool,
    /// Called with the page index when a page is clicked.
    on_click: Option<Rc<dyn Fn(usize)>>,
}

impl Strip {
    /// A strip decoding images to fit `max` pixels; `full` loads originals.
    pub fn new(max: (i32, i32), full: bool, on_click: Option<Rc<dyn Fn(usize)>>) -> Self {
        let carousel = adw::Carousel::builder()
            // On the detail page the wheel must scroll the page.
            .allow_scroll_wheel(full)
            .spacing(12)
            .hexpand(true)
            .vexpand(true)
            .build();
        let previous = nav_button(
            "go-previous-symbolic",
            gettext("Previous screenshot"),
            gtk::Align::Start,
        );
        let next = nav_button(
            "go-next-symbolic",
            gettext("Next screenshot"),
            gtk::Align::End,
        );
        let overlay = gtk::Overlay::builder()
            .overflow(gtk::Overflow::Hidden)
            .child(&carousel)
            .build();
        overlay.add_overlay(&previous);
        overlay.add_overlay(&next);
        let dots = adw::CarouselIndicatorDots::builder()
            .carousel(&carousel)
            .build();
        let caption = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();

        let strip = Self {
            overlay,
            dots,
            caption,
            carousel,
            previous,
            next,
            pages: Rc::default(),
            max,
            full,
            on_click,
        };
        strip.connect();
        strip
    }

    fn connect(&self) {
        let carousel = self.carousel.clone();
        self.previous.connect_clicked(move |_| step(&carousel, -1));
        let carousel = self.carousel.clone();
        self.next.connect_clicked(move |_| step(&carousel, 1));

        let pages = Rc::clone(&self.pages);
        let previous = self.previous.clone();
        let next = self.next.clone();
        let caption = self.caption.clone();
        let full = self.full;
        self.carousel.connect_page_changed(move |_, index| {
            sync(
                &pages.borrow(),
                index as usize,
                full,
                &previous,
                &next,
                &caption,
            );
        });
    }

    /// The shown screenshots.
    pub fn screenshots(&self) -> Vec<Screenshot> {
        self.pages
            .borrow()
            .iter()
            .map(|p| p.screenshot.clone())
            .collect()
    }

    /// Shows `screenshots`, starting to load page `start`; kept as is when
    /// they did not change. Returns whether the strip was rebuilt.
    pub fn set(&self, screenshots: &[Screenshot], start: usize) -> bool {
        let same = {
            let pages = self.pages.borrow();
            pages.len() == screenshots.len()
                && pages
                    .iter()
                    .zip(screenshots)
                    .all(|(p, s)| p.screenshot == *s)
        };
        if same {
            return false;
        }
        for page in self.pages.borrow_mut().drain(..) {
            page.retire();
            self.carousel.remove(&page.stack);
        }
        let pages: Vec<Rc<Page>> = screenshots
            .iter()
            .map(|s| Page::new(s, self.max, self.full))
            .collect();
        for (index, page) in pages.iter().enumerate() {
            self.carousel.append(&page.stack);
            if let Some(on_click) = &self.on_click {
                page.stack.set_cursor_from_name(Some("zoom-in"));
                page.stack
                    .set_tooltip_text(Some(gettext("Click to enlarge")));
                let click = gtk::GestureClick::new();
                let on_click = Rc::clone(on_click);
                click.connect_released(move |gesture, presses, _, _| {
                    if presses == 1 {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        on_click(index);
                    }
                });
                page.stack.add_controller(click);
            }
        }
        self.pages.replace(pages);

        let several = screenshots.len() > 1;
        self.dots.set_visible(several);
        self.previous.set_visible(several);
        self.next.set_visible(several);
        self.sync_at(start.min(screenshots.len().saturating_sub(1)));
        true
    }

    /// Jumps to page `index` without animation.
    pub fn jump(&self, index: usize) {
        let Ok(index) = u32::try_from(index) else {
            return;
        };
        if index < self.carousel.n_pages() {
            self.carousel
                .scroll_to(&self.carousel.nth_page(index), false);
            self.sync_at(index as usize);
        }
    }

    /// Scrolls by `delta` pages.
    pub fn step(&self, delta: i32) {
        step(&self.carousel, delta);
    }

    fn sync_at(&self, index: usize) {
        sync(
            &self.pages.borrow(),
            index,
            self.full,
            &self.previous,
            &self.next,
            &self.caption,
        );
    }
}

impl Drop for Strip {
    fn drop(&mut self) {
        // A closed viewer must not keep downloading.
        for page in self.pages.borrow().iter() {
            page.retire();
        }
    }
}

/// The screenshot section of the detail page; a click opens the viewer.
pub struct Gallery {
    root: gtk::Box,
    strip: Rc<RefCell<Option<Strip>>>,
}

impl Gallery {
    pub fn new() -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .visible(false)
            .build();
        // The click handler needs the strip it belongs to.
        let cell: Rc<RefCell<Option<Strip>>> = Rc::default();
        let weak_cell = Rc::downgrade(&cell);
        let weak_root = root.downgrade();
        let on_click: Rc<dyn Fn(usize)> = Rc::new(move |index| {
            let (Some(cell), Some(root)) = (weak_cell.upgrade(), weak_root.upgrade()) else {
                return;
            };
            let screenshots = match cell.borrow().as_ref() {
                Some(strip) => strip.screenshots(),
                None => return,
            };
            crate::viewer::open(&root, screenshots, index);
        });
        let strip = Strip::new(THUMB_SIZE, false, Some(on_click));
        strip.overlay.set_height_request(HEIGHT);
        strip.overlay.add_css_class("screenshots");
        root.append(&strip.overlay);
        root.append(&strip.dots);
        root.append(&strip.caption);
        cell.replace(Some(strip));
        Self { root, strip: cell }
    }

    /// The widget to place on the page.
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Shows `screenshots`; hidden when there are none.
    pub fn show(&self, screenshots: &[Screenshot]) {
        if let Some(strip) = self.strip.borrow().as_ref() {
            strip.set(screenshots, 0);
        }
        self.root.set_visible(!screenshots.is_empty());
    }
}

/// Loads the shown page and its neighbours and updates the controls for
/// page `index`.
fn sync(
    pages: &[Rc<Page>],
    index: usize,
    full: bool,
    previous: &gtk::Button,
    next: &gtk::Button,
    caption: &gtk::Label,
) {
    // The shown page first (in the viewer with its original), so it does
    // not share the bandwidth; then the small images of its neighbours.
    if let Some(page) = pages.get(index) {
        let neighbours: Vec<Rc<Page>> = [index.checked_add(1), index.checked_sub(1)]
            .into_iter()
            .flatten()
            .filter_map(|i| pages.get(i).cloned())
            .collect();
        page.request(
            full,
            Some(Box::new(move || {
                for neighbour in &neighbours {
                    neighbour.request(false, None);
                }
            })),
        );
    }
    previous.set_sensitive(index > 0);
    next.set_sensitive(index + 1 < pages.len());
    let text = pages
        .get(index)
        .and_then(|p| p.screenshot.caption.as_deref())
        .unwrap_or("");
    caption.set_label(text);
    caption.set_visible(!text.is_empty());
}

/// Scrolls the carousel by `delta` pages, staying within its bounds.
fn step(carousel: &adw::Carousel, delta: i32) {
    let count = carousel.n_pages();
    if count == 0 {
        return;
    }
    let current = carousel.position().round() as i64;
    let target = (current + i64::from(delta)).clamp(0, i64::from(count) - 1);
    carousel.scroll_to(&carousel.nth_page(target as u32), true);
}

fn nav_button(icon: &str, tooltip: &str, halign: gtk::Align) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .halign(halign)
        .valign(gtk::Align::Center)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["circular", "osd"])
        .build()
}
