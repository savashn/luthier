//! Command-line surface.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Package manager for FOSS Linux audio software.
#[derive(Debug, Parser)]
#[command(
    name = "luthier",
    version,
    about = "Package manager for open-source audio plugins and libraries",
    after_help = EXIT_CODES,
    disable_help_subcommand = true
)]
pub struct Cli {
  #[command(flatten)]
  pub global: GlobalArgs,

  #[command(subcommand)]
  pub command: Command,
}

/// Documented alongside `docs/EXIT_CODES.md` so scripts can rely on them (§34).
const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  generic error
  2  invalid arguments
  3  package not found
  4  verification failure
  5  installation failure
  6  dependency resolution failure";

#[derive(Debug, Args, Clone)]
pub struct GlobalArgs {
  /// Increase log detail. Repeat for more (-v debug, -vv trace).
  #[arg(short, long, global = true, action = clap::ArgAction::Count)]
  pub verbose: u8,

  /// Suppress progress and non-essential output.
  #[arg(short, long, global = true, conflicts_with = "verbose")]
  pub quiet: bool,

  /// Emit machine-readable JSON instead of a table.
  #[arg(long, global = true)]
  pub json: bool,

  /// Assume yes for confirmation prompts.
  #[arg(short = 'y', long, global = true)]
  pub yes: bool,

  /// Never access the network; use cached data only.
  #[arg(long, global = true)]
  pub offline: bool,

  /// Read manifests from this directory instead of the fixed sources.
  ///
  /// For developing extras against a checkout of `extras/`. Hidden: Luthier
  /// reads the Open Audio Stack registry and extras, its own list, and nothing else.
  #[arg(long, global = true, value_name = "DIR", hide = true)]
  pub registry_path: Option<PathBuf>,

  /// Confine every path to this directory. For testing and sandboxing.
  #[arg(long, global = true, value_name = "DIR")]
  pub root: Option<PathBuf>,

  /// Ignore plugins installed outside Luthier.
  ///
  /// Dependency resolution normally counts an `external` package as
  /// satisfied when the distribution provides it. This resolves as though
  /// the machine were bare, which is what makes a result reproducible
  /// somewhere else.
  #[arg(long, global = true)]
  pub no_system_plugins: bool,

  /// Take `<DIR>/clap`, `<DIR>/vst3` and `<DIR>/lv2` as the only system
  /// plugin directories.
  ///
  /// Hidden: for the suite, which needs a distribution's plugins without
  /// reading the machine's own, as `CLAP_PATH` and `VST3_PATH` only add to.
  #[arg(
    long,
    global = true,
    value_name = "DIR",
    hide = true,
    conflicts_with = "no_system_plugins"
  )]
  pub system_plugins_in: Option<PathBuf>,

  /// Where the latest Luthier release is described, in place of GitHub's API.
  ///
  /// Hidden: for the suite, which serves a release over `file://` so that
  /// neither `update` nor `upgrade --self` reaches GitHub.
  #[arg(long, global = true, value_name = "URL", hide = true)]
  pub releases_api: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
  /// Find packages by name, category or description.
  Search {
    /// What to look for. Omit to list everything.
    #[arg(default_value = "")]
    query: String,

    /// Only packages offering one of these formats here: clap, vst3, lv2,
    /// library. Separated by commas or given again.
    #[arg(long = "format", value_name = "FORMATS")]
    format: Vec<String>,

    /// Only these categories, as `luthier info` names them (instrument,
    /// effect, ...). Separated by commas or given again.
    #[arg(long = "category", value_name = "CATEGORIES")]
    category: Vec<String>,

    /// Only these kinds: plugin, library, pack, external.
    #[arg(long = "kind", value_name = "KINDS")]
    kind: Vec<String>,

    /// Only what is installed.
    #[arg(long, conflicts_with = "not_installed")]
    installed: bool,

    /// Only what is not installed.
    #[arg(long)]
    not_installed: bool,
  },

  /// Show everything known about a package.
  Info { package: String },

  /// Download, verify and install packages and their dependencies.
  Install {
    #[arg(required = true)]
    packages: Vec<String>,

    /// Install only these plugin formats: clap, vst3, lv2, separated by
    /// commas or given again. Without it, Luthier asks at a terminal which
    /// formats to install, and otherwise installs every format a package
    /// offers, or those `luthier formats set` chose.
    #[arg(long = "format", value_name = "FORMATS")]
    format: Vec<String>,

    /// Reinstall even if already at the selected version.
    #[arg(long)]
    force: bool,

    /// Go on past a package that fails to install, listing at the end what
    /// failed and why. What needs a package that failed is not tried.
    #[arg(long)]
    keep_going: bool,
  },

  /// Remove packages, deleting only files Luthier installed.
  Remove {
    #[arg(required = true)]
    packages: Vec<String>,

    /// Remove only these plugin formats; the package stays installed in the
    /// rest. Without it, Luthier asks at a terminal when a package is
    /// installed in more than one format, and otherwise removes it whole.
    #[arg(long = "format", value_name = "FORMATS")]
    format: Vec<String>,

    /// Remove even if another installed package still needs it.
    #[arg(long)]
    force: bool,
  },

  /// List installed packages, or where the named ones are installed.
  ///
  /// Named packages print one path per file or bundle installed, and
  /// nothing else, so the output can be handed to another program.
  List {
    /// Print where these packages' files are instead.
    packages: Vec<String>,

    /// Also show plugins present but not installed by Luthier.
    #[arg(long, conflicts_with = "packages")]
    unmanaged: bool,
  },

  /// Fetch the latest package lists, and say what can be upgraded.
  ///
  /// Installs nothing; `luthier upgrade` does. Commands that read the
  /// package lists already fetch them once a day on their own.
  Update,

  /// List installed packages that have a newer release. Changes nothing.
  Outdated,

  /// Upgrade the named packages, or every installed package.
  ///
  /// Dependencies come along to their newest compatible release. A pinned
  /// package stays where it is, and is reported.
  Upgrade {
    /// Leave empty to upgrade everything installed.
    packages: Vec<String>,

    /// Upgrade Luthier itself instead, the way it was installed: a binary
    /// from the install script or the tarball is replaced where it is, the
    /// .deb or .rpm through apt, dnf or zypper, and one from Nix or another
    /// package manager is left to it.
    #[arg(long = "self", conflicts_with = "packages")]
    luthier: bool,

    /// Go on past a package that fails to upgrade, listing at the end what
    /// failed and why. What needs a package that failed is not tried.
    #[arg(long, conflicts_with = "luthier")]
    keep_going: bool,
  },

  /// Check installed files still match what was recorded.
  Verify {
    /// Leave empty to verify everything.
    packages: Vec<String>,
  },

  /// Write what is installed to a file, to reinstall it elsewhere.
  ///
  /// The file pins the exact version of every package, so importing it on
  /// another machine reproduces the same set rather than whatever is newest.
  Export {
    /// Write here instead of standard output.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// Record package names without versions.
    ///
    /// Produces a file that installs the current release of each package
    /// on whatever machine reads it. Portable between registry states,
    /// but not reproducible.
    #[arg(long)]
    loose: bool,
  },

  /// Install everything an exported file describes.
  Import {
    /// The file to read, or `-` for standard input.
    file: PathBuf,
    /// Also remove every installed package the file neither names nor
    /// needs, so the installation ends up exactly as the file describes.
    #[arg(long)]
    prune: bool,

    /// Go on past a package that fails to install, listing at the end what
    /// failed and why. What needs a package that failed is not tried, and
    /// `--prune` removes nothing while anything failed.
    #[arg(long)]
    keep_going: bool,
  },

  /// Remove packages installed as dependencies that nothing needs any more.
  Autoremove {
    /// Show what would be removed without removing anything.
    #[arg(long)]
    dry_run: bool,
  },

  /// Inspect and prune the downloaded-artifact cache.
  Cache {
    #[command(subcommand)]
    command: CacheCommand,
  },

  /// Choose which disk downloads, sample libraries and plugins go to.
  ///
  /// `plugins` moves every format beneath one directory; `clap`, `vst3`
  /// and `lv2` give one format a directory of its own, wherever the rest
  /// are.
  ///
  /// Each is a directory you create yourself, for instance on an external
  /// disk. While that disk is not mounted, anything that would write to it
  /// is refused rather than written to the disk underneath.
  Location {
    #[command(subcommand)]
    command: Option<LocationCommand>,
  },

  /// Choose which plugin formats are installed when none is asked for.
  ///
  /// Without a choice, a package is installed in every format it offers.
  /// A package installed with `--format`, or after answering which formats,
  /// keeps that choice when it is upgraded.
  Formats {
    #[command(subcommand)]
    command: Option<FormatsCommand>,
  },

  /// Show where packages are read from.
  ///
  /// In the order they are consulted: extras, Luthier's own list, then the
  /// Open Audio Stack registry.
  Sources,

  /// Hold a package at a version so upgrades skip it.
  Pin {
    package: String,
    /// Defaults to the installed version.
    version: Option<String>,
  },

  /// Allow a pinned package to be upgraded again.
  Unpin { package: String },

  /// Print a shell completion script.
  ///
  /// Completes commands, subcommands and flags. Package names are not
  /// completed: that would mean reading the registry index on every keypress.
  ///
  ///     luthier completions zsh > ~/.zfunc/_luthier
  Completions { shell: clap_complete::Shell },

  /// Print the man page, in roff, on standard output.
  ///
  ///     luthier man > /usr/share/man/man1/luthier.1
  #[command(hide = true)]
  Man,
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
  /// Show what the cache holds and what still needs it.
  List,

  /// Delete cached artifacts no installed package recorded.
  Clean {
    /// Report what would go without deleting anything.
    #[arg(long)]
    dry_run: bool,
  },
}

#[derive(Debug, Subcommand)]
pub enum LocationCommand {
  /// Show where each part lives. The default.
  Show,

  /// Put one part in a directory of your choosing from now on.
  ///
  /// Nothing already installed is moved. Packages installed in the current
  /// location must be removed first, and installed again afterwards.
  Set {
    #[arg(value_parser = LOCATION_KINDS)]
    kind: String,
    /// An existing directory, given as an absolute path.
    dir: PathBuf,
  },

  /// Put one part back in its default place.
  Reset {
    #[arg(value_parser = LOCATION_KINDS)]
    kind: String,
  },

  /// Print the exports that let hosts find plugins in a chosen location.
  ///
  /// Hosts search ~/.clap, ~/.vst3 and ~/.lv2 by themselves; anywhere else
  /// has to be on CLAP_PATH, VST3_PATH and LV2_PATH:
  ///
  ///     eval "$(luthier location search-path)"
  SearchPath,
}

/// What `location set` and `location reset` accept.
const LOCATION_KINDS: [&str; 6] = ["cache", "libraries", "plugins", "clap", "vst3", "lv2"];

#[derive(Debug, Subcommand)]
pub enum FormatsCommand {
  /// Show the formats installed when none is asked for. The default.
  Show,

  /// Install only these formats when none is asked for.
  Set {
    /// clap, vst3, lv2: separated by commas or spaces.
    #[arg(required = true)]
    formats: Vec<String>,
  },

  /// Install every format a package offers when none is asked for.
  Reset,
}
