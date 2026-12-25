//! Commands, options and the parser of the command line.

use atlas_core::i18n::{gettext, tr};
use atlas_core::model::PackageFormat;

use crate::Failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Search,
    Show,
    Install,
    Remove,
    Update,
    List,
    Run,
    Discover,
    Clean,
    AppImage,
    Config,
    Help,
    Version,
}

/// An option a command can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opt {
    Flatpak,
    Snap,
    Apt,
    Rpm,
    AppImage,
    Yes,
    Check,
    Limit,
    KeepFile,
    Reset,
}

impl Opt {
    #[cfg(test)]
    const ALL: [Self; 10] = [
        Self::Flatpak,
        Self::Snap,
        Self::Apt,
        Self::Rpm,
        Self::AppImage,
        Self::Yes,
        Self::Check,
        Self::Limit,
        Self::KeepFile,
        Self::Reset,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Flatpak => "--flatpak",
            Self::Snap => "--snap",
            Self::Apt => "--apt",
            Self::Rpm => "--rpm",
            Self::AppImage => "--appimage",
            Self::Yes => "-y",
            Self::Check => "--check",
            Self::Limit => "-n",
            Self::KeepFile => "--keep-file",
            Self::Reset => "--reset",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::Flatpak | Self::Snap | Self::Apt | Self::Rpm => {
                gettext("Use only this package format")
            }
            Self::AppImage => gettext("Use only AppImages"),
            Self::Yes => gettext("Do not ask for confirmation"),
            Self::Check => gettext("Only list updates, install nothing"),
            Self::Limit => gettext("Show at most this many results"),
            Self::KeepFile => gettext("Keep the file of a removed AppImage"),
            Self::Reset => gettext("Go back to the default"),
        }
    }
}

/// What one command accepts.
pub struct Spec {
    pub command: Command,
    pub name: &'static str,
    /// Arguments as shown in the help.
    pub usage: &'static str,
    pub about: fn() -> &'static str,
    pub options: &'static [Opt],
    /// Fewest and most arguments.
    pub words: (usize, usize),
}

const MANY: usize = usize::MAX;

/// Every command, in the order the help lists them.
pub const COMMANDS: [Spec; 13] = [
    Spec {
        command: Command::Search,
        name: "search",
        usage: "<text>...",
        about: || gettext("Search the store"),
        options: &[Opt::Flatpak, Opt::Snap, Opt::Apt, Opt::Rpm, Opt::Limit],
        words: (1, MANY),
    },
    Spec {
        command: Command::Show,
        name: "show",
        usage: "<app>",
        about: || gettext("Show the details and permissions of an app"),
        options: &[Opt::Flatpak, Opt::Snap, Opt::Apt, Opt::Rpm, Opt::AppImage],
        words: (1, 1),
    },
    Spec {
        command: Command::Install,
        name: "install",
        usage: "<app|file>...",
        about: || gettext("Install apps, package files or AppImages"),
        options: &[Opt::Flatpak, Opt::Snap, Opt::Apt, Opt::Rpm, Opt::Yes],
        words: (1, MANY),
    },
    Spec {
        command: Command::Remove,
        name: "remove",
        usage: "<app>...",
        about: || gettext("Remove installed apps"),
        options: &[
            Opt::Flatpak,
            Opt::Snap,
            Opt::Apt,
            Opt::Rpm,
            Opt::AppImage,
            Opt::KeepFile,
            Opt::Yes,
        ],
        words: (1, MANY),
    },
    Spec {
        command: Command::Update,
        name: "update",
        usage: "[app|system]...",
        about: || gettext("Update everything, or only the named apps"),
        options: &[
            Opt::Flatpak,
            Opt::Snap,
            Opt::Apt,
            Opt::Rpm,
            Opt::AppImage,
            Opt::Check,
        ],
        words: (0, MANY),
    },
    Spec {
        command: Command::List,
        name: "list",
        usage: "",
        about: || gettext("List installed apps"),
        options: &[Opt::Flatpak, Opt::Snap, Opt::Apt, Opt::Rpm, Opt::AppImage],
        words: (0, 0),
    },
    Spec {
        command: Command::Run,
        name: "run",
        usage: "<app>",
        about: || gettext("Open an installed app"),
        options: &[Opt::Flatpak, Opt::Snap, Opt::Apt, Opt::Rpm, Opt::AppImage],
        words: (1, 1),
    },
    Spec {
        command: Command::Discover,
        name: "discover",
        usage: "[category]",
        about: || gettext("Show picks and popular apps, or a category"),
        options: &[Opt::Limit],
        words: (0, 1),
    },
    Spec {
        command: Command::Clean,
        name: "clean",
        usage: "",
        about: || gettext("Remove Flatpak runtimes nothing uses"),
        options: &[Opt::Yes],
        words: (0, 0),
    },
    Spec {
        command: Command::AppImage,
        name: "appimage",
        usage: "[source|args|env <app> [value]...]",
        about: || gettext("List AppImages, or set their update source and launch options"),
        options: &[Opt::Reset],
        words: (0, MANY),
    },
    Spec {
        command: Command::Config,
        name: "config",
        usage: "[key] [value]",
        about: || gettext("Show or change the settings"),
        options: &[],
        words: (0, 2),
    },
    Spec {
        command: Command::Help,
        name: "help",
        usage: "[command]",
        about: || gettext("Show this help"),
        options: &[],
        words: (0, 1),
    },
    Spec {
        command: Command::Version,
        name: "version",
        usage: "",
        about: || gettext("Show the version"),
        options: &[],
        words: (0, 0),
    },
];

pub fn spec(command: Command) -> &'static Spec {
    COMMANDS
        .iter()
        .find(|s| s.command == command)
        .unwrap_or(&COMMANDS[0])
}

pub fn by_name(name: &str) -> Option<&'static Spec> {
    COMMANDS.iter().find(|s| s.name == name)
}

/// Where the user wants an app from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Store(PackageFormat),
    AppImage,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub command: Command,
    /// `--help` was given with the command.
    pub help: bool,
    pub words: Vec<String>,
    pub source: Option<Source>,
    pub yes: bool,
    pub check: bool,
    pub limit: Option<usize>,
    pub keep_file: bool,
    pub reset: bool,
}

impl Args {
    pub fn new(command: Command) -> Self {
        Self {
            command,
            help: false,
            words: Vec::new(),
            source: None,
            yes: false,
            check: false,
            limit: None,
            keep_file: false,
            reset: false,
        }
    }

    /// The store format asked for, if any.
    pub fn format(&self) -> Option<PackageFormat> {
        match self.source {
            Some(Source::Store(format)) => Some(format),
            _ => None,
        }
    }
}

/// Parses the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Args, Failure> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(Args::new(Command::Help));
    };
    let spec = match first.as_str() {
        "-h" | "--help" => return Ok(Args::new(Command::Help)),
        "-V" | "--version" => return Ok(Args::new(Command::Version)),
        name => by_name(name).ok_or_else(|| unknown_command(name))?,
    };
    let mut out = Args::new(spec.command);
    let mut rest = rest.iter();
    let mut only_words = false;
    while let Some(arg) = rest.next() {
        if only_words || !arg.starts_with('-') || arg == "-" {
            out.words.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => {
                only_words = true;
                continue;
            }
            "-h" | "--help" => {
                out.help = true;
                continue;
            }
            _ => {}
        }
        let option = spec
            .options
            .iter()
            .copied()
            .find(|o| o.name() == arg)
            .ok_or_else(|| usage(spec, tr!("Unknown option: {0}", arg)))?;
        let source = match option {
            Opt::Flatpak => Some(Source::Store(PackageFormat::Flatpak)),
            Opt::Snap => Some(Source::Store(PackageFormat::Snap)),
            Opt::Apt => Some(Source::Store(PackageFormat::Apt)),
            Opt::Rpm => Some(Source::Store(PackageFormat::Rpm)),
            Opt::AppImage => Some(Source::AppImage),
            _ => None,
        };
        if source.is_some() {
            if out.source.is_some() && out.source != source {
                return Err(usage(spec, gettext("Choose only one format").to_owned()));
            }
            out.source = source;
        }
        match option {
            Opt::Yes => out.yes = true,
            Opt::Check => out.check = true,
            Opt::KeepFile => out.keep_file = true,
            Opt::Reset => out.reset = true,
            Opt::Limit => {
                let limit = rest.next().and_then(|v| v.parse().ok()).filter(|n| *n > 0);
                out.limit = Some(limit.ok_or_else(|| {
                    usage(spec, tr!("{0} needs a number above zero", option.name()))
                })?);
            }
            _ => {}
        }
    }
    if out.help {
        return Ok(out);
    }
    if out.words.len() < spec.words.0 {
        return Err(usage(spec, gettext("Something is missing").to_owned()));
    }
    if out.words.len() > spec.words.1 {
        let extra = &out.words[spec.words.1];
        return Err(usage(spec, tr!("Unexpected argument: {0}", extra)));
    }
    Ok(out)
}

/// `message` followed by how to call the command.
pub fn usage(spec: &Spec, message: String) -> Failure {
    let line = format!("atlas {} {}", spec.name, spec.usage);
    Failure::usage(format!("{message}\n{}", tr!("Usage: {0}", line.trim_end())))
}

fn unknown_command(name: &str) -> Failure {
    let mut message = tr!("Unknown command: {0}", name);
    let closest = COMMANDS
        .iter()
        .map(|s| (distance(name, s.name), s.name))
        .min()
        .filter(|(distance, _)| *distance <= 2);
    message.push('\n');
    message.push_str(&match closest {
        Some((_, candidate)) => tr!("Did you mean “{0}”?", format!("atlas {candidate}")),
        None => tr!("“{0}” lists every command", "atlas help"),
    });
    Failure::usage(message)
}

/// Edit distance, counting swapped neighbours as one edit.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
    for (i, row) in table.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in table[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let replace = table[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = replace.min(table[i - 1][j] + 1).min(table[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(table[i - 2][j - 2] + 1);
            }
            table[i][j] = best;
        }
    }
    table[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Args, Failure> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&args)
    }

    #[test]
    fn options_go_anywhere() {
        let args = parsed("install --snap firefox -y gimp").unwrap();
        assert_eq!(args.command, Command::Install);
        assert_eq!(args.words, ["firefox", "gimp"]);
        assert_eq!(args.format(), Some(PackageFormat::Snap));
        assert!(args.yes);
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parsed("--version").unwrap().command, Command::Version);
        assert_eq!(parsed("-h").unwrap().command, Command::Help);
        assert_eq!(parsed("").unwrap().command, Command::Help);
        // The missing argument does not matter when asking for help.
        assert!(parsed("install --help").unwrap().help);
    }

    /// One name per command and option, on purpose.
    #[test]
    fn there_are_no_second_names() {
        for line in [
            "find a",
            "info a",
            "uninstall a",
            "open a",
            "install a --yes",
        ] {
            assert_eq!(parsed(line).unwrap_err().code, crate::USAGE, "{line}");
        }
    }

    #[test]
    fn limits() {
        assert_eq!(parsed("search a -n 5").unwrap().limit, Some(5));
        for bad in ["search a -n", "search a -n 0", "search a -n x"] {
            assert_eq!(parsed(bad).unwrap_err().code, crate::USAGE, "{bad}");
        }
    }

    #[test]
    fn double_dash_ends_the_options() {
        let args = parsed("appimage args app -- --verbose -y").unwrap();
        assert_eq!(args.words, ["args", "app", "--verbose", "-y"]);
    }

    #[test]
    fn mistakes_are_usage_errors() {
        for bad in [
            "install",
            "list extra",
            "list -y",
            "install --snap --flatpak a",
            "instal firefox",
        ] {
            assert_eq!(parsed(bad).unwrap_err().code, crate::USAGE, "{bad}");
        }
    }

    #[test]
    fn typos_get_a_suggestion() {
        assert!(unknown_command("isntall").message.contains("atlas install"));
        assert!(unknown_command("serch").message.contains("atlas search"));
        assert!(unknown_command("firefox").message.contains("atlas help"));
    }

    /// The completions and the manual are written by hand.
    #[test]
    fn completions_and_manual_know_every_command_and_option() {
        let files = [
            ("bash", include_str!("../data/atlas.bash")),
            ("zsh", include_str!("../data/_atlas")),
            ("fish", include_str!("../data/atlas.fish")),
            ("man", include_str!("../data/atlas.1")),
        ];
        for (kind, text) in files {
            // The manual escapes hyphens.
            let text = text.replace("\\-", "-");
            for spec in &COMMANDS {
                assert!(text.contains(spec.name), "{kind}: {}", spec.name);
            }
            for option in Opt::ALL {
                let name = option.name().trim_start_matches('-');
                assert!(text.contains(name), "{kind}: {name}");
            }
        }
    }
}
