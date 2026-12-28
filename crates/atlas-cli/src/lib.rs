//! The command line of Atlas (ADR-054): everything the store does, without
//! the window. `atlas` with a command ends up here before GTK starts.
//!
//! Standard output carries the answer, standard error everything else, so
//! output can be piped.

mod appimage;
mod args;
mod change;
mod help;
mod jobs;
mod query;
mod resolve;
mod settings;
mod term;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use atlas_core::AtlasError;
use atlas_core::appimage::{AppImageManager, ManagedApp};
use atlas_core::backends::Backend;
use atlas_core::cache::CatalogCache;
use atlas_core::catalog::{self, Loaded};
use atlas_core::config::Config;
use atlas_core::discover::flathub::FlathubStats;
use atlas_core::i18n::{gettext, tr};
use atlas_core::model::{App, PackageFormat};
use atlas_core::search::Query;
use atlas_core::store;

use args::{Args, Command, Source};
use term::Term;

/// Exit codes, documented in `atlas(1)`.
const FAILED: u8 = 1;
const USAGE: u8 = 2;
const NOT_FOUND: u8 = 3;
const CANCELLED: u8 = 130;

/// Catalogs older than this are loaded again.
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// What the program around the command line has to provide.
#[derive(Clone, Copy)]
pub struct Host {
    /// Starts the app of a desktop entry; `false` when it could not.
    pub launch: fn(&Path) -> bool,
    /// Turns the background update check on or off.
    pub background_checks: fn(bool),
}

/// Why a command did not succeed. An empty message prints nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub code: u8,
    pub message: String,
}

impl Failure {
    fn new(code: u8, message: String) -> Self {
        Self { code, message }
    }

    fn error(message: String) -> Self {
        Self::new(FAILED, message)
    }

    fn usage(message: String) -> Self {
        Self::new(USAGE, message)
    }

    /// The user said no.
    fn declined() -> Self {
        Self::new(FAILED, gettext("Nothing was changed").to_owned())
    }
}

impl From<AtlasError> for Failure {
    fn from(error: AtlasError) -> Self {
        let code = match error {
            AtlasError::NotFound { .. } => NOT_FOUND,
            AtlasError::Cancelled => CANCELLED,
            _ => FAILED,
        };
        Self::new(code, error.to_string())
    }
}

type Outcome = Result<(), Failure>;

/// Whether `args` (without the program name) are for the command line. Files
/// to open and the options of a desktop-started application are not.
pub fn wants(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        None => false,
        Some(first) if first.starts_with("--gapplication") => false,
        Some(first) if first.starts_with('-') => true,
        Some(first) if args::by_name(first).is_some() => true,
        Some(first) => !first.contains('/') && !Path::new(first).exists(),
    }
}

/// Runs the command in `args` and returns the exit code. `config` is what
/// loading the settings gave.
pub fn run(args: &[String], config: atlas_core::Result<Config>, host: Host) -> u8 {
    let term = Term::detect();
    let result = args::parse(args).and_then(|args| match args.command {
        _ if args.help => {
            term.print(&help::command(&term, args::spec(args.command)));
            Ok(())
        }
        Command::Help => show_help(&term, &args),
        Command::Version => {
            term.line(&format!("Atlas {}", atlas_core::VERSION));
            Ok(())
        }
        _ => {
            let app = Cli {
                term,
                config: config?,
                host,
                args,
            };
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| Failure::error(e.to_string()))?
                .block_on(app.run())
        }
    });
    match result {
        Ok(()) => 0,
        Err(failure) => {
            if !failure.message.is_empty() {
                term.problem(&failure.message);
            }
            failure.code
        }
    }
}

fn show_help(term: &Term, args: &Args) -> Outcome {
    match args.words.first() {
        None => term.print(&help::overview(term)),
        Some(name) => match args::by_name(name) {
            Some(spec) => term.print(&help::command(term, spec)),
            None => {
                return Err(Failure::usage(tr!("Unknown command: {0}", name)));
            }
        },
    }
    Ok(())
}

/// One run of a command.
pub(crate) struct Cli {
    term: Term,
    config: Config,
    host: Host,
    args: Args,
}

impl Cli {
    async fn run(&self) -> Outcome {
        self.check_format()?;
        match self.args.command {
            Command::Search => self.search().await,
            Command::Show => self.show().await,
            Command::List => self.list().await,
            Command::Discover => self.discover().await,
            Command::Install => self.install().await,
            Command::Remove => self.remove().await,
            Command::Update => self.update().await,
            Command::Clean => self.clean().await,
            Command::Run => self.open().await,
            Command::AppImage => self.appimage().await,
            Command::Config => self.settings(),
            Command::Help | Command::Version => Ok(()),
        }
    }

    /// A format asked for must exist here and be switched on.
    fn check_format(&self) -> Outcome {
        let Some(format) = self.args.format() else {
            return Ok(());
        };
        if !atlas_core::backends::usable_formats().contains(&format) {
            return Err(AtlasError::BackendUnavailable(format).into());
        }
        if !self.config.formats.is_enabled(format) {
            return Err(Failure::error(tr!(
                "{0} is switched off in the settings (formats.disabled)",
                format
            )));
        }
        Ok(())
    }

    /// Backends of the enabled formats, only the one asked for if any.
    fn backends(&self) -> Vec<Arc<dyn Backend>> {
        let mut backends = store::create_backends(&self.config);
        backends.retain(|b| {
            self.config.formats.is_enabled(b.format())
                && match self.args.source {
                    None => true,
                    Some(source) => source == Source::Store(b.format()),
                }
        });
        backends
    }

    /// The store: apps with their installed state. Works from the cached
    /// catalogs, so only the first call in a day takes a moment.
    async fn load(&self) -> Result<(Loaded, Option<FlathubStats>), Failure> {
        let cache = CatalogCache::new()?;
        self.term.status(gettext("Loading apps…"));
        // Always every format: an app is merged from all of them.
        let backends = store::create_backends(&self.config);
        if !backends
            .iter()
            .any(|b| self.config.formats.is_enabled(b.format()))
        {
            self.term
                .note(atlas_core::text::no_sources_text(!backends.is_empty()));
        }
        let (loaded, stats) = store::load_quick(&backends, &self.config, &cache, MAX_AGE).await;
        self.term.clear_status();
        for error in &loaded.errors {
            let text = atlas_core::text::load_error_toast(error, std::time::SystemTime::now());
            self.term.note(&text);
        }
        Ok((loaded, stats))
    }

    /// Like [`Self::load`], and also has the distribution's packages with
    /// exactly these names, which the catalog leaves out if they are no apps.
    async fn load_with(&self, names: &[String]) -> Result<Loaded, Failure> {
        let (mut loaded, _) = self.load().await?;
        let format = atlas_core::backends::native_format()
            .filter(|f| self.config.formats.is_enabled(*f))
            .filter(|f| self.args.format().is_none_or(|wanted| wanted == *f));
        let Some(format) = format else {
            return Ok(loaded);
        };
        let backend = backend_for(&store::create_backends(&self.config), format)?;
        for name in names {
            let query = Query {
                format: None,
                text: name,
            };
            if catalog::unlisted_name(&loaded.apps, query, format).is_none() {
                continue;
            }
            match backend.find(name).await {
                Ok(Some(package)) => loaded.apps.push(App::from_package(package)),
                Ok(None) => {}
                Err(e) => self.term.note(&e.to_string()),
            }
        }
        Ok(loaded)
    }

    fn manager(&self) -> Result<Arc<AppImageManager>, Failure> {
        Ok(Arc::new(AppImageManager::new(&self.config.appimage)?))
    }

    /// AppImages, unless a store format was asked for.
    async fn appimages(&self) -> Result<Vec<ManagedApp>, Failure> {
        if self.args.format().is_some() {
            return Ok(Vec::new());
        }
        Ok(self.manager()?.list().await?)
    }

    /// Whether questions make sense.
    fn asks(&self) -> bool {
        !self.args.yes && self.term.interactive
    }

    /// Asks before changing something; `-y` agrees in advance.
    fn confirm(&self, question: &str, default: bool) -> Outcome {
        if self.args.yes {
            return Ok(());
        }
        if !self.term.interactive {
            return Err(Failure::error(tr!(
                "Cannot ask for confirmation here; add {0} to agree",
                "-y"
            )));
        }
        if self.term.confirm(question, default) {
            Ok(())
        } else {
            Err(Failure::declined())
        }
    }

    fn not_in_store(&self, loaded: &Loaded, term: &str) -> Failure {
        let message = if resolve::hidden_as_unverified(&loaded.apps, &self.config, term) {
            tr!(
                "{0} is hidden because its publisher is not verified (formats.only_verified)",
                term
            )
        } else {
            tr!("No app found for “{0}”", term)
        };
        Failure::new(NOT_FOUND, message)
    }
}

fn not_installed(term: &str) -> Failure {
    Failure::new(NOT_FOUND, tr!("{0} is not installed", term))
}

/// Whether removing or updating goes through the distribution's packages.
fn backend_for(
    backends: &[Arc<dyn Backend>],
    format: PackageFormat,
) -> Result<Arc<dyn Backend>, Failure> {
    backends
        .iter()
        .find(|b| b.format() == format)
        .cloned()
        .ok_or_else(|| AtlasError::BackendUnavailable(format).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(line: &str) -> bool {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        wants(&args)
    }

    #[test]
    fn commands_stay_in_the_terminal() {
        assert!(wanted("search firefox"));
        assert!(wanted("remove firefox"));
        assert!(wanted("--version"));
        // A typo gets an answer instead of a window.
        assert!(wanted("instal firefox"));
    }

    #[test]
    fn files_and_the_desktop_open_the_window() {
        assert!(!wanted(""));
        assert!(!wanted("--gapplication-service"));
        assert!(!wanted("/tmp/a.AppImage"));
        assert!(!wanted("./a.deb"));
        assert!(!wanted("file:///tmp/a.deb"));
        // A file in the current directory.
        assert!(!wanted("Cargo.toml"));
    }

    #[test]
    fn errors_have_their_own_codes() {
        let code = |e: AtlasError| Failure::from(e).code;
        assert_eq!(code(AtlasError::Cancelled), CANCELLED);
        assert_eq!(code(AtlasError::Network("x".into())), FAILED);
    }
}
